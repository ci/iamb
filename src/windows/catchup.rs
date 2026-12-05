//! The `:catchup` window, which shows unread messages from every room.
//!
//! Messages stay in the window after being marked as read (dimmed) until it's refreshed, so that
//! the cursor doesn't jump around while reading through them.
use std::collections::{BTreeMap, HashMap, HashSet};

use modalkit::actions::{EditAction, EditorActions, HistoryAction};
use modalkit_ratatui::list::{ListCursor, ListItem, ListState};

use crate::base::{CatchUpScope, RoomNeeds};
use crate::catchup::{ReadPoint, save_folds, unread_messages};
use crate::prelude::*;
use crate::windows::list_previews::{self, PreviewItem};

/// How long to wait between requests to load older messages for a room.
const LOAD_DEBOUNCE: Duration = Duration::from_secs(2);

/// How many times to load older messages for a room while looking for its read point, or for
/// history that a sync skipped over.
const LOAD_ATTEMPTS: u8 = 30;

/// How long to wait before asking again for the messages that others replied to.
const REPLY_FETCH_DEBOUNCE: Duration = Duration::from_secs(5);

/// Whether a room might have unread messages that aren't loaded, and so aren't shown.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Missing {
    /// Everything since the user stopped reading is loaded.
    #[default]
    Nothing,
    /// Older messages are being loaded.
    Loading,
    /// Older messages still weren't all there after loading a lot of them.
    GaveUp,
}

pub type CatchUpListState = ListState<CatchUpItem, IambInfo>;

/// The room heading shown above its messages.
#[derive(Clone, Debug, PartialEq)]
pub struct CatchUpSection {
    room_id: OwnedRoomId,
    title: String,
    unread: usize,
    missing: Missing,
}

impl CatchUpSection {
    fn line(&self, marker: char, style: Style) -> Line<'static> {
        let heading = style.fg(Color::Cyan).add_modifier(StyleModifier::BOLD);
        let summary = match self.unread {
            0 => " · read".to_string(),
            n => format!(" · {n} unread"),
        };
        // Say so when there might be more, rather than leaving messages out silently.
        let missing = match self.missing {
            Missing::Nothing => "",
            Missing::Loading => " · loading earlier messages…",
            Missing::GaveUp => " · earlier messages not loaded",
        };

        Line::from(vec![
            Span::styled(format!("{marker} {}", self.title), heading),
            Span::styled(summary, style.fg(Color::Gray)),
            Span::styled(missing, style.fg(Color::Yellow)),
        ])
    }
}

impl From<CatchUpSection> for Line<'static> {
    fn from(section: CatchUpSection) -> Self {
        section.line('▾', Style::default())
    }
}

#[derive(Clone)]
pub struct CatchUpItem {
    room_id: OwnedRoomId,
    /// The message, or for a collapsed room, its newest message.
    event_id: OwnedEventId,
    key: MessageKey,
    /// The message shown before this one in the same room.
    prev: Option<OwnedEventId>,
    read: bool,
    /// How many unread messages this item stands for.
    unread: usize,
    /// Whether this item stands in for a whole collapsed room.
    collapsed: bool,
    /// Whether this is the last item for its room, to leave space before the next one.
    last: bool,
    section: CatchUpSection,
}

impl CatchUpItem {
    pub fn room_id(&self) -> &RoomId {
        &self.room_id
    }

    pub fn event_id(&self) -> &EventId {
        &self.event_id
    }

    /// Whether this item stands in for a whole collapsed room.
    pub fn is_collapsed(&self) -> bool {
        self.collapsed
    }
}

impl Display for CatchUpItem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.event_id)
    }
}

impl ListItem<IambInfo> for CatchUpItem {
    type Section = CatchUpSection;

    fn show<'a>(
        &'a self,
        selected: bool,
        vwctx: &ViewportContext<ListCursor>,
        store: &'a ProgramStore,
    ) -> Text<'a> {
        let mut text = self.show_item(selected, vwctx, store);

        if self.last {
            text.push_line(Line::default());
        }

        text
    }

    fn get_word(&self) -> Option<String> {
        self.event_id.to_string().into()
    }

    fn get_section(&self) -> Option<&Self::Section> {
        // A collapsed room's row already names the room.
        (!self.collapsed).then_some(&self.section)
    }
}

impl CatchUpItem {
    fn show_item<'a>(
        &'a self,
        selected: bool,
        vwctx: &ViewportContext<ListCursor>,
        store: &'a ProgramStore,
    ) -> Text<'a> {
        let settings = &store.application.settings;
        let style = settings.theme.default;

        if self.collapsed {
            let style = if selected {
                style.add_modifier(StyleModifier::REVERSED)
            } else {
                style
            };
            return self.section.line('▸', style).into();
        }

        let Some(info) = store.application.rooms.get(&self.room_id) else {
            return Text::styled("Unable to load room information", style);
        };

        let Some(msg) = info.get_event(&self.event_id) else {
            return Span::styled("Message is no longer available", style.fg(Color::Gray)).into();
        };

        let prev = self.prev.as_ref().and_then(|event_id| info.get_event(event_id));
        let previews = list_previews::previews(store);
        let text = msg.show(prev, selected, vwctx.get_width(), info, settings, previews);

        if self.read {
            text.patch_style(Style::default().add_modifier(StyleModifier::DIM))
        } else {
            text
        }
    }
}

impl PreviewItem for CatchUpItem {
    fn preview_message<'a>(
        &self,
        store: &'a ProgramStore,
    ) -> Option<(&'a RoomInfo, &'a Message, Option<&'a Message>, usize)> {
        if self.collapsed {
            return None;
        }

        let info = store.application.rooms.get(&self.room_id)?;
        let msg = info.get_event(&self.event_id)?;
        let prev = self.prev.as_ref().and_then(|event_id| info.get_event(event_id));

        Some((info, msg, prev, 0))
    }
}

impl Promptable<ProgramContext, ProgramStore, IambInfo> for CatchUpItem {
    fn prompt(
        &mut self,
        act: &PromptAction,
        ctx: &ProgramContext,
        _: &mut ProgramStore,
    ) -> EditResult<Vec<(ProgramAction, ProgramContext)>, IambInfo> {
        match act {
            PromptAction::Submit if self.collapsed => {
                let expand = IambAction::from(CatchUpAction::Toggle);
                Ok(vec![(expand.into(), ctx.clone())])
            },
            PromptAction::Submit => {
                let room = IambId::Room(self.room_id.clone().into(), RoomView::Main);
                let open = WindowAction::Switch(OpenTarget::Application(room), OpenFlags::NONE);
                let jump = IambAction::from(TimelineAction::GotoEvent(self.event_id.clone()));

                Ok(vec![(open.into(), ctx.clone()), (jump.into(), ctx.clone())])
            },
            PromptAction::Abort(_) => {
                let msg = "Cannot abort entry inside a list";
                let err = EditError::Failure(msg.into());

                Err(err)
            },
            PromptAction::Recall(..) => {
                let msg = "Cannot recall history inside a list";
                let err = EditError::Failure(msg.into());

                Err(err)
            },
        }
    }
}

/// The rooms and messages shown in the `:catchup` window.
#[derive(Default)]
pub struct CatchUpFeed {
    /// Rooms in the order they're shown.
    order: Vec<OwnedRoomId>,

    /// Every unread message seen since the last refresh, including those read since.
    seen: HashMap<OwnedRoomId, BTreeMap<MessageKey, OwnedEventId>>,

    /// When we last asked to load older messages for each room, and how many times so far.
    loads: HashMap<OwnedRoomId, (Instant, u8)>,

    /// When we last asked for the messages that others replied to.
    replies_fetched: Option<Instant>,
}

impl CatchUpFeed {
    /// Forget everything that's been read, and recompute the room order. Collapsed rooms stay
    /// collapsed.
    pub fn refresh(&mut self) {
        self.order.clear();
        self.seen.clear();
        self.replies_fetched = None;
    }

    /// Ask for older messages when a room's unread messages might not all be loaded.
    ///
    /// That's when we haven't loaded as far back as where the user stopped reading, and when a
    /// sync skipped over history since then, which leaves a hole in what's loaded.
    fn load_missing(
        &mut self,
        room_id: &RoomId,
        info: &RoomInfo,
        read: &ReadPoint,
        need_load: &mut RoomNeeds,
    ) -> Missing {
        let missing = match read {
            ReadPoint::Loaded(key) => info.has_history_gap(Some(key)),
            ReadPoint::Unloaded(_) => !info.reached_timeline_start,
            ReadPoint::Unknown => info.has_history_gap(None),
        };

        if !missing {
            self.loads.remove(room_id);
            return Missing::Nothing;
        }

        let load = self.loads.get(room_id);
        let attempts = load.map(|(_, n)| *n).unwrap_or_default();

        if attempts >= LOAD_ATTEMPTS {
            return Missing::GaveUp;
        }

        if load.is_none_or(|(t, _)| t.elapsed() >= LOAD_DEBOUNCE) {
            need_load.need_messages(room_id.to_owned());
            self.loads.insert(room_id.to_owned(), (Instant::now(), attempts + 1));
        }

        Missing::Loading
    }

    /// Collapse or expand rooms in the set of collapsed rooms.
    fn fold(
        &self,
        collapsed: &mut HashSet<OwnedRoomId>,
        act: &CatchUpAction,
        room_id: Option<&RoomId>,
    ) {
        match act {
            CatchUpAction::Toggle => {
                if let Some(room_id) = room_id &&
                    !collapsed.remove(room_id)
                {
                    collapsed.insert(room_id.to_owned());
                }
            },
            CatchUpAction::CollapseAll => collapsed.extend(self.order.iter().cloned()),
            CatchUpAction::ExpandAll => collapsed.clear(),
            CatchUpAction::ToggleAll => {
                // Only rooms with something to show can be seen to be collapsed.
                let mut shown = self
                    .order
                    .iter()
                    .filter(|room_id| self.seen.get(*room_id).is_some_and(|seen| !seen.is_empty()));

                if shown.all(|room_id| collapsed.contains(room_id)) {
                    collapsed.clear();
                } else {
                    collapsed.extend(self.order.iter().cloned());
                }
            },
            _ => {},
        }
    }

    /// Add any rooms that have newly become unread, or may have, most important first.
    fn add_rooms(&mut self, store: &ChatStore) {
        let mut rooms = store
            .sync_info
            .rooms
            .iter()
            .chain(store.sync_info.dms.iter())
            .filter(|room| !self.seen.contains_key(room.room_id()))
            .filter(|room| {
                // The unread count only covers what's loaded, so there can be unread messages
                // in history that a sync skipped even when it's zero.
                let skipped =
                    store.rooms.get(room.room_id()).is_some_and(|i| i.has_history_gap(None));

                room.num_unread_messages() > 0 || skipped
            })
            .filter(|room| {
                store
                    .rooms
                    .get(room.room_id())
                    .is_none_or(|info| !info.flags.contains(RoomInfoFlags::MUTED))
            })
            .map(|room| {
                let latest = store
                    .rooms
                    .get(room.room_id())
                    .and_then(|info| info.get_thread(None))
                    .and_then(|msgs| msgs.last_key_value())
                    .map(|(key, _)| key.ts);

                (room.room_id().to_owned(), room.num_unread_mentions() > 0, latest)
            })
            .collect::<Vec<_>>();

        // Rooms with mentions first, then the most recently active.
        rooms.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));

        for (room_id, _, _) in rooms {
            self.seen.insert(room_id.clone(), BTreeMap::new());
            self.order.push(room_id);
        }
    }

    /// Build the items to show, picking up any newly arrived messages.
    pub fn items(&mut self, store: &mut ChatStore) -> Vec<CatchUpItem> {
        // Forget rooms that have since been left.
        let client = &store.worker.client;
        let joined = |room_id: &OwnedRoomId| {
            client
                .get_room(room_id)
                .is_some_and(|r| r.state() == MatrixRoomState::Joined)
        };
        self.order.retain(joined);
        self.seen.retain(|room_id, _| joined(room_id));

        self.add_rooms(store);

        for room_id in self.order.iter() {
            // Load display names for rooms that haven't been opened yet.
            store.need_members_once(room_id);
        }

        let mut unnamed = vec![];

        let ChatStore {
            rooms,
            worker,
            settings,
            pending_reads,
            need_load,
            catchup_collapsed,
            ..
        } = store;
        let user_id = &settings.user_id;
        let mut items = vec![];

        let fetch_replies =
            self.replies_fetched.is_none_or(|t| t.elapsed() >= REPLY_FETCH_DEBOUNCE);
        if fetch_replies {
            self.replies_fetched = Some(Instant::now());
        }

        let order = std::mem::take(&mut self.order);

        for room_id in order.iter() {
            let Some(room) = worker.client.get_room(room_id) else {
                continue;
            };

            let info = rooms.get_or_default(room_id.clone());
            let receipts = room.read_receipts();
            let sdk_receipt = receipts.latest_active.as_ref().map(|r| r.event_id.as_ref());
            let read =
                ReadPoint::new(info, sdk_receipt, pending_reads.read_up_to(room_id), user_id);

            let unread_count = room.num_unread_messages();
            let unread = unread_messages(info, &read, unread_count, user_id);

            let missing = self.load_missing(room_id, info, &read, need_load);

            let seen = self.seen.entry(room_id.clone()).or_default();
            seen.extend(unread);

            if seen.values().any(|event_id| unnamed_sender(info, event_id)) {
                unnamed.push(room_id.clone());
            }

            let title = info.name.clone().unwrap_or_else(|| "Untitled Matrix Room".into());
            let unread = seen.keys().filter(|key| !read.has_read(key)).count();
            let section = CatchUpSection { room_id: room_id.clone(), title, unread, missing };

            // Fetch the messages that these ones reply to, which are often older than anything
            // that's loaded.
            if fetch_replies {
                let replied = seen
                    .values()
                    .filter_map(|event_id| info.get_event(event_id)?.reply_to())
                    .filter(|id| info.get_pinned(id).is_none() && !info.pinned_unavailable(id))
                    .collect::<Vec<_>>();

                if !replied.is_empty() {
                    need_load.need_events(room_id.clone(), replied);
                }
            }

            if catchup_collapsed.contains(room_id) {
                items.extend(collapsed_item(seen, &read, section));
                continue;
            }

            let mut prev = None;

            for (key, event_id) in seen.iter() {
                let is_read = read.has_read(key);
                items.push(CatchUpItem {
                    room_id: room_id.clone(),
                    event_id: event_id.clone(),
                    key: key.clone(),
                    prev: prev.replace(event_id.clone()),
                    read: is_read,
                    unread: usize::from(!is_read),
                    collapsed: false,
                    last: false,
                    section: section.clone(),
                });
            }

            if let Some(item) = items.last_mut() &&
                item.room_id == *room_id
            {
                item.last = true;
            }
        }

        self.order = order;

        for room_id in unnamed {
            store.need_full_members_once(&room_id);
        }

        items
    }

    /// Number of messages that haven't been read yet.
    pub fn unread(state: &CatchUpListState) -> usize {
        state.get_items().iter().map(|item| item.unread).sum()
    }
}

/// Whether a message's sender still has no display name once the members we know about have
/// been loaded, meaning the full member list is needed.
pub fn unnamed_sender(info: &RoomInfo, event_id: &EventId) -> bool {
    info.members_loaded &&
        info.get_pinned(event_id)
            .is_some_and(|msg| info.display_names.get(&msg.sender).is_none())
}

/// The single row standing in for a collapsed room, pointing at its newest message.
fn collapsed_item(
    seen: &BTreeMap<MessageKey, OwnedEventId>,
    read: &ReadPoint,
    section: CatchUpSection,
) -> Option<CatchUpItem> {
    let (key, event_id) = seen.last_key_value()?;
    let unread = seen.keys().filter(|key| !read.has_read(key)).count();

    Some(CatchUpItem {
        room_id: section.room_id.clone(),
        event_id: event_id.clone(),
        key: key.clone(),
        prev: None,
        read: unread == 0,
        unread,
        collapsed: true,
        last: false,
        section,
    })
}

/// Where to put the cursor in a room after folding it: on its collapsed row, or else on its
/// first unread message.
fn fold_cursor(items: &[CatchUpItem], room_id: &RoomId) -> Option<usize> {
    let in_room = || items.iter().enumerate().filter(|(_, item)| item.room_id == room_id);

    in_room()
        .find(|(_, item)| item.collapsed || !item.read)
        .or_else(|| in_room().next())
        .map(|(idx, _)| idx)
}

/// Where moving `count` rooms forward or back from `idx` lands: the first item of that room.
///
/// Moving back first goes to the start of the current room, like Vim's `[[`.
fn room_jump(items: &[CatchUpItem], idx: usize, dir: MoveDir1D, count: usize) -> Option<usize> {
    let starts = (0..items.len())
        .filter(|&i| i == 0 || items[i].room_id != items[i - 1].room_id)
        .collect::<Vec<_>>();

    match dir {
        MoveDir1D::Next => {
            // Past the last room, go to the end, like Vim's `]]`.
            let next = starts.iter().filter(|&&start| start > idx).nth(count.saturating_sub(1));
            next.copied().or_else(|| items.len().checked_sub(1))
        },
        MoveDir1D::Previous => {
            let prev = starts
                .iter()
                .rev()
                .filter(|&&start| start < idx)
                .nth(count.saturating_sub(1));
            prev.or_else(|| starts.first()).copied()
        },
    }
}

/// Move the cursor to the start of the next or previous room.
pub fn jump_room(
    state: &mut CatchUpListState,
    dir: MoveDir1D,
    count: usize,
    store: &mut ProgramStore,
) -> EditResult<EditInfo, IambInfo> {
    let idx = selected_index(state).unwrap_or_default();

    if let Some(target) = room_jump(state.get_items(), idx, dir, count) {
        select(state, target, store);
    }

    Ok(None)
}

/// Collapse or expand rooms, keeping the cursor on the room it was in.
pub fn fold(
    state: &mut CatchUpListState,
    feed: &mut CatchUpFeed,
    act: &CatchUpAction,
    store: &mut ProgramStore,
) -> IambResult<EditInfo> {
    let room_id = state.get().map(|item| item.room_id.clone());
    let ChatStore { worker, settings, catchup_collapsed, .. } = &mut store.application;
    feed.fold(catchup_collapsed, act, room_id.as_deref());

    // Forget rooms that have been left, but keep ones we don't know about yet.
    catchup_collapsed.retain(|room_id| {
        worker
            .client
            .get_room(room_id)
            .is_none_or(|room| room.state() == MatrixRoomState::Joined)
    });
    save_folds(&settings.catchup_json, catchup_collapsed);

    let items = feed.items(&mut store.application);
    let idx = room_id.and_then(|room_id| fold_cursor(&items, &room_id));

    state.set(items);

    if let Some(idx) = idx {
        select(state, idx, store);
    }

    Ok(None)
}

/// Whether two items are the same row: the same message, or the same collapsed room, whose row
/// points at a different message whenever the room gets a new one.
fn same_row(a: &CatchUpItem, b: &CatchUpItem) -> bool {
    if a.collapsed || b.collapsed {
        a.collapsed && b.collapsed && a.room_id == b.room_id
    } else {
        a.event_id == b.event_id
    }
}

fn selected_index(state: &CatchUpListState) -> Option<usize> {
    let selected = state.get()?;
    state.get_items().iter().position(|item| same_row(item, selected))
}

/// Move the cursor to the item at `idx`.
fn select(state: &mut CatchUpListState, idx: usize, store: &mut ProgramStore) {
    let count = Count::Exact(idx.saturating_add(1));
    let target = EditTarget::Motion(MoveType::BufferLineOffset, count);
    let _ = state.edit(&EditAction::Motion, &target, &ProgramContext::default(), store);
}

/// Replace the window's items, keeping the cursor on the same message.
pub fn update(state: &mut CatchUpListState, feed: &mut CatchUpFeed, store: &mut ProgramStore) {
    let selected = state.get().cloned();
    let items = feed.items(&mut store.application);
    let idx = selected.and_then(|sel| items.iter().position(|item| same_row(item, &sel)));

    state.set(items);

    if let Some(idx) = idx &&
        selected_index(state) != Some(idx)
    {
        select(state, idx, store);
    }
}

/// Cancel the most recent read that hasn't been sent yet.
pub fn undo(store: &mut ProgramStore) -> InfoMessage {
    let msg = match store.application.pending_reads.undo() {
        0 => "Nothing to undo".to_string(),
        1 => "Cancelled marking 1 room as read".to_string(),
        n => format!("Cancelled marking {n} rooms as read"),
    };

    msg.into()
}

/// The `:catchup` action for Vim's editing keys, which have nothing to edit in the window: `x`
/// marks read up to the cursor, `X` everything above it, `dd` the whole room, and `u` undoes.
pub fn editor_action(act: &EditorAction, ctx: &ProgramContext) -> Option<CatchUpAction> {
    // Changes like `s` and `cc`, and erasing in Insert mode, delete text too.
    if ctx.get_insert_style().is_some() {
        return None;
    }

    let deletes = |op| matches!(ctx.resolve(op), EditAction::Delete(..));

    match act {
        EditorAction::Edit(op, EditTarget::Motion(MoveType::Column(dir, _), _)) if deletes(op) => {
            match dir {
                MoveDir1D::Next => Some(CatchUpAction::Read(CatchUpScope::Selected)),
                MoveDir1D::Previous => Some(CatchUpAction::Read(CatchUpScope::Above)),
            }
        },
        EditorAction::Edit(op, EditTarget::Range(RangeType::Line, _, _)) if deletes(op) => {
            Some(CatchUpAction::Read(CatchUpScope::Room))
        },
        EditorAction::History(HistoryAction::Undo(_)) => Some(CatchUpAction::Undo),
        _ => None,
    }
}

/// Mark messages in the window as read, once the undo delay passes.
pub fn mark_read(
    state: &mut CatchUpListState,
    scope: CatchUpScope,
    store: &mut ProgramStore,
) -> IambResult<EditInfo> {
    let Some(sel_idx) = selected_index(state) else {
        return Ok(Some("Nothing to mark as read".into()));
    };

    let items = state.get_items();
    let sel_room = items[sel_idx].room_id.clone();
    let in_scope = |idx: usize, item: &CatchUpItem| {
        match scope {
            CatchUpScope::Selected => item.room_id == sel_room && idx <= sel_idx,
            CatchUpScope::Room => item.room_id == sel_room,
            CatchUpScope::Above => idx <= sel_idx,
            CatchUpScope::All => true,
        }
    };

    // The newest unread message in scope for each room.
    let mut targets: HashMap<OwnedRoomId, (MessageKey, OwnedEventId)> = HashMap::new();
    let mut count = 0;

    for (idx, item) in items.iter().enumerate() {
        if item.read || !in_scope(idx, item) {
            continue;
        }

        count += item.unread;
        let target = (item.key.clone(), item.event_id.clone());
        targets
            .entry(item.room_id.clone())
            .and_modify(|t| *t = target.clone().max(t.clone()))
            .or_insert(target);
    }

    if targets.is_empty() {
        return Ok(Some("Already marked as read".into()));
    }

    // Move on to the next unread message.
    let next = items
        .iter()
        .enumerate()
        .skip(sel_idx + 1)
        .find(|(idx, item)| !item.read && !in_scope(*idx, item))
        .map(|(idx, _)| idx);

    let rooms = targets.len();
    let reads = targets
        .into_iter()
        .map(|(room_id, (key, event_id))| (room_id, event_id, key))
        .collect();

    let delay = store.application.settings.tunables.catchup_undo_delay;
    let due = Instant::now() + Duration::from_secs(delay);
    store.application.pending_reads.add(reads, due);

    if let Some(next) = next {
        select(state, next, store);
    }

    let messages = if count == 1 { "message" } else { "messages" };
    let in_rooms = if rooms == 1 {
        String::new()
    } else {
        format!(" in {rooms} rooms")
    };
    let msg = format!(
        "Marking {count} {messages}{in_rooms} as read in {delay}s (:catchup undo to cancel)"
    );

    Ok(Some(msg.into()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An item for a room without any loaded information, the `n`th in that room.
    pub(crate) fn mock_item(room: &str, n: u64) -> CatchUpItem {
        let local = room.trim_start_matches('!').split(':').next().unwrap();
        let event_id = OwnedEventId::try_from(format!("${local}{n}:example.com")).unwrap();
        let mut item = item(room, &event_id, n, false);
        item.last = n == 1;
        item
    }
    use crate::tests::*;
    use matrix_sdk::ruma::room_id;

    fn item(room: &str, event: &OwnedEventId, ts: u64, read: bool) -> CatchUpItem {
        let room_id = OwnedRoomId::try_from(room).unwrap();
        let ts = MilliSecondsSinceUnixEpoch(ts.try_into().unwrap());
        let key = MessageKey { ts: MessageTimeStamp(ts), id: event.clone().into() };
        let section = CatchUpSection {
            room_id: room_id.clone(),
            title: room.into(),
            unread: 0,
            missing: Missing::Nothing,
        };

        CatchUpItem {
            room_id,
            event_id: event.clone(),
            key,
            prev: None,
            read,
            unread: usize::from(!read),
            collapsed: false,
            last: false,
            section,
        }
    }

    fn key(ts: u64, event: &OwnedEventId) -> MessageKey {
        let ts = MilliSecondsSinceUnixEpoch(ts.try_into().unwrap());
        MessageKey { ts: MessageTimeStamp(ts), id: event.clone().into() }
    }

    fn collapsed_room(room: &str, read_up_to: Option<u64>) -> CatchUpItem {
        let room_id = OwnedRoomId::try_from(room).unwrap();
        let section = CatchUpSection {
            room_id,
            title: room.into(),
            unread: 0,
            missing: Missing::Nothing,
        };
        let seen = BTreeMap::from([
            (key(1, &MSG1_EVID), MSG1_EVID.clone()),
            (key(2, &MSG2_EVID), MSG2_EVID.clone()),
            (key(3, &MSG3_EVID), MSG3_EVID.clone()),
        ]);
        let read = match read_up_to {
            Some(ts) => {
                let read = seen.keys().find(|key| u64::from(key.ts.0.get()) == ts).unwrap();
                ReadPoint::Loaded(read.clone())
            },
            None => ReadPoint::Unknown,
        };

        collapsed_item(&seen, &read, section).unwrap()
    }

    #[test]
    fn test_collapsed_item() {
        let row = collapsed_room("!a:example.com", Some(1));
        assert!(row.collapsed);
        assert_eq!(row.unread, 2);
        assert!(!row.read);
        // It points at the newest message, so marking it read covers the whole room.
        assert_eq!(row.event_id, *MSG3_EVID);
        assert!(row.get_section().is_none());

        let row = collapsed_room("!a:example.com", Some(3));
        assert_eq!(row.unread, 0);
        assert!(row.read);

        assert!(collapsed_item(&BTreeMap::new(), &ReadPoint::Unknown, row.section).is_none());
    }

    #[tokio::test]
    async fn test_mark_read_collapsed() {
        let mut store = mock_store().await;
        let mut state = CatchUpListState::new(IambBufferId::CatchUp, vec![
            collapsed_room("!a:example.com", None),
            item("!b:example.com", &MSG4_EVID, 4, false),
        ]);
        assert_eq!(CatchUpFeed::unread(&state), 4);

        let res = mark_read(&mut state, CatchUpScope::Selected, &mut store).unwrap();
        assert!(res.unwrap().to_string().starts_with("Marking 3 messages as read"));
        assert_eq!(pending(&mut store), vec![("!a:example.com".into(), MSG3_EVID.clone())]);
        assert_eq!(selected_index(&state), Some(1));
    }

    #[test]
    fn test_section_line() {
        let room_id = OwnedRoomId::try_from("!a:example.com").unwrap();
        let mut section = CatchUpSection {
            room_id,
            title: "general".into(),
            unread: 3,
            missing: Missing::Nothing,
        };
        let text =
            |line: Line| line.spans.iter().map(|s| s.content.to_string()).collect::<String>();

        assert_eq!(text(section.clone().into()), "▾ general · 3 unread");
        assert_eq!(text(section.line('▸', Style::default())), "▸ general · 3 unread");

        // Rooms that might have more say so, rather than leaving messages out silently.
        section.missing = Missing::Loading;
        assert_eq!(
            text(section.clone().into()),
            "▾ general · 3 unread · loading earlier messages…"
        );
        section.missing = Missing::GaveUp;
        assert!(text(section.clone().into()).contains("earlier messages not loaded"));
        section.missing = Missing::Nothing;

        section.unread = 0;
        assert_eq!(text(section.into()), "▾ general · read");
    }

    #[test]
    fn test_load_missing() {
        // The mock messages sort as 2, 3, 4, 5, 1.
        let room_id = TEST_ROOM1_ID.clone();
        let mut feed = CatchUpFeed::default();
        let mut need_load = RoomNeeds::default();
        let mut info = mock_room();
        let read = ReadPoint::Loaded(MSG4_KEY.clone());

        // Everything since the read point is loaded.
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::Nothing);
        assert_eq!(need_load.rooms(), 0);

        // A sync skipped over history after the read point: load it.
        info.insert_history_gap(MSG5_KEY.clone(), &HashSet::new());
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::Loading);
        assert_eq!(need_load.rooms(), 1);

        // It doesn't ask again straight away.
        let mut need_load = RoomNeeds::default();
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::Loading);
        assert_eq!(need_load.rooms(), 0);

        // History skipped before the read point has nothing unread in it.
        let later = ReadPoint::Loaded(MSG5_KEY.clone());
        assert_eq!(feed.load_missing(&room_id, &info, &later, &mut need_load), Missing::Nothing);

        // After loading a lot without filling it in, it gives up, and says so.
        feed.loads.insert(room_id.clone(), (Instant::now(), LOAD_ATTEMPTS));
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::GaveUp);
        assert_eq!(need_load.rooms(), 0);

        // Refreshing doesn't start over, since it's often done many times in a row.
        feed.refresh();
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::GaveUp);

        // Once older messages reach what was loaded before, nothing is missing.
        info.fill_history_gaps(std::slice::from_ref(&MSG4_KEY), Some(&MSG4_KEY), false);
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::Nothing);

        // A read point that isn't loaded keeps loading until it's found, however many unread
        // messages the SDK has counted, or until the room's start.
        let mut need_load = RoomNeeds::default();
        let unloaded = ReadPoint::Unloaded(OwnedEventId::try_from("$old:example.com").unwrap());
        assert_eq!(feed.load_missing(&room_id, &info, &unloaded, &mut need_load), Missing::Loading);
        assert_eq!(need_load.rooms(), 1);
        info.reached_timeline_start = true;
        assert_eq!(feed.load_missing(&room_id, &info, &unloaded, &mut need_load), Missing::Nothing);
    }

    /// Messages sent while offline used to vanish: the sync after reconnecting only brings the
    /// newest few, and nothing loaded the ones it skipped.
    #[test]
    fn test_skipped_history_is_caught_up_on() {
        // The mock messages sort as 2, 3, 4, 5, 1. Messages 2 and 3 were read before going
        // offline, 4 and 5 were sent meanwhile, and the sync after only brought message 1.
        let room_id = TEST_ROOM1_ID.clone();
        let user_id = OwnedUserId::try_from("@someone:example.com").unwrap();
        let mut info = mock_room();
        let skipped = [MSG4_KEY.clone(), MSG5_KEY.clone()]
            .map(|key| (key.clone(), info.get_thread_mut(None).remove(&key).unwrap()));
        info.insert_history_gap(MSG1_KEY.clone(), &HashSet::new());

        let read = ReadPoint::Loaded(MSG3_KEY.clone());
        let unread = unread_messages(&info, &read, 1, &user_id);
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].0, *MSG1_KEY);

        // The window knows that's not everything, and asks for the rest.
        let mut feed = CatchUpFeed::default();
        let mut need_load = RoomNeeds::default();
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::Loading);
        assert_eq!(need_load.rooms(), 1);

        // Loading older messages brings the skipped ones, back to one that was loaded.
        for (key, msg) in skipped {
            info.get_thread_mut(None).insert(key, msg);
        }
        info.fill_history_gaps(
            &[MSG5_KEY.clone(), MSG4_KEY.clone(), MSG3_KEY.clone()],
            Some(&MSG3_KEY),
            false,
        );

        let unread = unread_messages(&info, &read, 1, &user_id);
        let keys = unread.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>();
        assert_eq!(keys, vec![MSG4_KEY.clone(), MSG5_KEY.clone(), MSG1_KEY.clone()]);
        assert_eq!(feed.load_missing(&room_id, &info, &read, &mut need_load), Missing::Nothing);
    }

    #[test]
    fn test_same_row() {
        let a1 = collapsed_room("!a:example.com", None);
        let mut a2 = collapsed_room("!a:example.com", None);
        // The room got a newer message since.
        a2.event_id = MSG4_EVID.clone();
        let b = collapsed_room("!b:example.com", None);
        let msg = item("!a:example.com", &MSG3_EVID, 3, false);

        assert!(same_row(&a1, &a2));
        assert!(!same_row(&a1, &b));
        // A collapsed room isn't the same row as its newest message once expanded.
        assert!(!same_row(&a1, &msg));
        assert!(same_row(&msg, &msg.clone()));

        // The cursor stays on the collapsed room when rows above it shift.
        let mut state = CatchUpListState::new(IambBufferId::CatchUp, vec![
            item("!b:example.com", &MSG1_EVID, 1, false),
            a1,
        ]);
        state.set(vec![
            item("!b:example.com", &MSG1_EVID, 1, false),
            item("!b:example.com", &MSG2_EVID, 2, false),
            a2.clone(),
        ]);
        let selected = state.get_items()[2].clone();
        assert!(state.get_items().iter().position(|i| same_row(i, &selected)) == Some(2));
    }

    #[test]
    fn test_fold_cursor() {
        let collapsed = vec![
            item("!a:example.com", &MSG1_EVID, 1, false),
            collapsed_room("!b:example.com", None),
        ];
        let b = room_id!("!b:example.com");
        assert_eq!(fold_cursor(&collapsed, b), Some(1));

        // Expanded, the cursor goes to the room's first unread message.
        let expanded = vec![
            item("!a:example.com", &MSG1_EVID, 1, false),
            item("!b:example.com", &MSG2_EVID, 2, true),
            item("!b:example.com", &MSG3_EVID, 3, false),
        ];
        assert_eq!(fold_cursor(&expanded, b), Some(2));

        // With everything read, it goes to the room's first message.
        let read = vec![item("!b:example.com", &MSG2_EVID, 2, true)];
        assert_eq!(fold_cursor(&read, b), Some(0));
        assert_eq!(fold_cursor(&read, room_id!("!c:example.com")), None);
    }

    #[tokio::test]
    async fn test_editing_keys_mark_read() {
        use crate::keybindings::setup_keybindings;
        use crate::windows::IambWindow;
        use modalkit::keybindings::BindingMachine;

        let mut store = mock_store().await;
        let mut win = IambWindow::CatchUp(mock_state(false), CatchUpFeed::default());
        let mut bindings = setup_keybindings(&store.application.settings.tunables);

        let mut press = |keys: &[&str], win: &mut IambWindow, store: &mut ProgramStore| {
            for key in keys {
                bindings.input_key(key.parse().unwrap());
            }
            let mut info = vec![];
            while let Some((act, ctx)) = bindings.pop() {
                // Editing keys that aren't intercepted fail, since lists are read-only.
                if let Action::Editor(act) = act &&
                    let Ok(Some(msg)) = win.editor_command(&act, &ctx, store)
                {
                    info.push(msg.to_string());
                }
            }
            info
        };

        // `x` marks up to the cursor in its room, and moves on.
        let info = press(&["x"], &mut win, &mut store);
        assert!(info[0].starts_with("Marking 1 message as read"), "{info:?}");
        assert_eq!(store.application.pending_reads.len(), 1);

        // `u` undoes it.
        let info = press(&["u"], &mut win, &mut store);
        assert_eq!(info, vec!["Cancelled marking 1 room as read"]);
        assert!(store.application.pending_reads.is_empty());

        // `dd` marks the whole room, and `X` everything above, across rooms.
        press(&["d", "d"], &mut win, &mut store);
        assert_eq!(pending(&mut store), vec![("!a:example.com".into(), MSG3_EVID.clone())]);
        // The window isn't redrawn here, so the first room still looks unread.
        press(&["j", "X"], &mut win, &mut store);
        assert_eq!(pending(&mut store), vec![
            ("!a:example.com".into(), MSG3_EVID.clone()),
            ("!b:example.com".into(), MSG5_EVID.clone()),
        ]);

        // Changes and erasing in Insert mode delete too, but don't mark anything read.
        for keys in [
            vec!["s"],
            vec!["<Esc>", "c", "c"],
            vec!["<Esc>", "S"],
            vec!["<Esc>", "i", "<BS>"],
        ] {
            press(&keys, &mut win, &mut store);
            assert!(store.application.pending_reads.is_empty(), "{keys:?}");
        }
        press(&["<Esc>"], &mut win, &mut store);

        // Other keys still move around as usual.
        press(&["k"], &mut win, &mut store);
        let IambWindow::CatchUp(state, _) = &win else {
            unreachable!()
        };
        assert_eq!(selected_index(state), Some(3));
    }

    #[test]
    fn test_unnamed_sender() {
        let mut info = mock_room();
        let msgs = info.get_thread(None).unwrap();
        let unnamed = msgs
            .values()
            .filter(|msg| info.display_names.get(&msg.sender).is_none())
            .find_map(|msg| msg.event.event_id().map(ToOwned::to_owned))
            .unwrap();
        let named = msgs
            .values()
            .filter(|msg| info.display_names.get(&msg.sender).is_some())
            .find_map(|msg| msg.event.event_id().map(ToOwned::to_owned))
            .unwrap();

        // Until the members we know about have loaded, any sender might just not be loaded yet.
        assert!(!unnamed_sender(&info, &unnamed));

        info.members_loaded = true;
        assert!(unnamed_sender(&info, &unnamed));
        assert!(!unnamed_sender(&info, &named));
    }

    #[tokio::test]
    async fn test_message_actions_in_list() {
        use crate::windows::IambWindow;

        let mut store = mock_store().await;
        let room = TEST_ROOM1_ID.as_str();
        let state =
            CatchUpListState::new(IambBufferId::CatchUp, vec![item(room, &MSG1_EVID, 1, false)]);
        let mut win = IambWindow::CatchUp(state, CatchUpFeed::default());
        let ctx = ProgramContext::default();

        // Actions reach the selected message, which has no links or attachment.
        let res = win.message_command(MessageAction::CopyLink, ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::Application(IambError::NoAttachment))));

        // Reactions reach the message too: an unknown one asks first, and a known one needs the
        // room to be joined, which it isn't in tests.
        let react = MessageAction::React(Some("not an emoji".into()), false);
        let res = win.message_command(react, ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::NeedConfirm(_))));
        let react = MessageAction::React(Some("+1".into()), false);
        let res = win.message_command(react, ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::Application(IambError::NotJoined))));

        // Without an Emoji, it picks one of the message's reactions to add ours to.
        let react = MessageAction::React(None, false);
        let res = win.message_command(react.clone(), ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::Failure(msg)) if msg.contains("no reactions yet")));

        let me = store.application.settings.user_id.clone();
        let info = store.application.rooms.get_or_default(TEST_ROOM1_ID.clone());
        let reactions = info.reactions.entry(MSG1_EVID.clone()).or_default();
        let mine = (String::from("👍"), me, None);
        reactions.insert(OwnedEventId::try_from("$mine:example.com").unwrap(), mine);
        let res = win.message_command(react.clone(), ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::Failure(msg)) if msg.contains("already added")));

        let info = store.application.rooms.get_or_default(TEST_ROOM1_ID.clone());
        let reactions = info.reactions.entry(MSG1_EVID.clone()).or_default();
        let theirs = (String::from("\u{2795}\u{fe0f}"), TEST_USER2.clone(), None);
        reactions.insert(OwnedEventId::try_from("$theirs:example.com").unwrap(), theirs);
        let res = win.message_command(react, ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::NeedConfirm(_))));

        // A collapsed room's row doesn't show the message it stands for, so can't be reacted to.
        let state = CatchUpListState::new(IambBufferId::CatchUp, vec![collapsed_room(room, None)]);
        let mut folded = IambWindow::CatchUp(state, CatchUpFeed::default());
        let react = MessageAction::React(Some("+1".into()), false);
        let res = folded.message_command(react, ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::Failure(msg)) if msg.starts_with("Expand")));
        let res = folded
            .message_command(MessageAction::Permalink, ctx.clone(), &mut store)
            .await;
        assert!(matches!(res, Err(UIError::Failure(msg)) if msg.starts_with("Expand")));

        // Links to the message can be copied, without servers to find it through for rooms that
        // aren't joined, like in tests.
        let res = win
            .message_command(MessageAction::Permalink, ctx.clone(), &mut store)
            .await;
        let acts = res.unwrap().into_iter().map(|(act, _)| act).collect::<Vec<_>>();
        let link = TEST_ROOM1_ID.matrix_to_event_uri(MSG1_EVID.clone()).to_string();
        assert!(link.starts_with("https://matrix.to/#/!"), "{link}");
        assert_eq!(acts, vec![IambAction::Copy(link).into()]);

        // Fetched messages come without reactions, so unreacting says so.
        let other = "!other:example.com";
        let fetched = OwnedEventId::try_from("$fetched:example.com").unwrap();
        let info = store.application.rooms.get_or_default(other.try_into().unwrap());
        info.insert_pinned(fetched.clone(), Some(mock_message1()));
        let state =
            CatchUpListState::new(IambBufferId::CatchUp, vec![item(other, &fetched, 9, false)]);
        let mut old = IambWindow::CatchUp(state, CatchUpFeed::default());
        let res = old
            .message_command(MessageAction::Unreact(None, false), ctx.clone(), &mut store)
            .await;
        assert!(matches!(res, Err(UIError::Failure(msg)) if msg.contains("haven't loaded")));

        // Others need the room.
        let res = win.message_command(MessageAction::Reply, ctx.clone(), &mut store).await;
        assert!(matches!(res, Err(UIError::Failure(_))));

        // `:message` opens the selected message's details.
        let cmd = Box::new(modalkit::env::vim::command::CommandContext::default());
        let acts = win.room_command(RoomAction::Message(cmd), ctx, &mut store).await.unwrap();
        let expected =
            IambId::Room(TEST_ROOM1_ID.clone().into(), RoomView::Message(MSG1_EVID.clone().into()));
        assert!(
            matches!(&acts[..], [(Action::Window(WindowAction::Switch(OpenTarget::Application(id), _)), _)] if *id == expected),
            "{acts:?}"
        );
    }

    #[tokio::test]
    async fn test_room_motion_keys() {
        use crate::keybindings::setup_keybindings;
        use crate::windows::IambWindow;
        use modalkit::keybindings::BindingMachine;

        let mut store = mock_store().await;
        let mut win = IambWindow::CatchUp(mock_state(false), CatchUpFeed::default());
        let mut bindings = setup_keybindings(&store.application.settings.tunables);

        let mut press = |keys: &[&str], win: &mut IambWindow| {
            for key in keys {
                bindings.input_key(key.parse().unwrap());
            }
            while let Some((act, ctx)) = bindings.pop() {
                if let Action::Editor(act) = act {
                    win.editor_command(&act, &ctx, &mut store).unwrap();
                }
            }
            let IambWindow::CatchUp(state, _) = win else {
                unreachable!()
            };
            selected_index(state)
        };

        // The first room has three messages, so the second starts at the fourth item.
        assert_eq!(press(&["]", "]"], &mut win), Some(3));
        assert_eq!(press(&["j"], &mut win), Some(4));
        assert_eq!(press(&["[", "["], &mut win), Some(3));
        assert_eq!(press(&["{"], &mut win), Some(0));
        assert_eq!(press(&["}"], &mut win), Some(3));
    }

    #[test]
    fn test_room_jump() {
        let items = vec![
            item("!a:example.com", &MSG1_EVID, 1, false),
            item("!a:example.com", &MSG2_EVID, 2, false),
            collapsed_room("!b:example.com", None),
            item("!c:example.com", &MSG3_EVID, 3, false),
            item("!c:example.com", &MSG4_EVID, 4, false),
        ];
        let next = MoveDir1D::Next;
        let prev = MoveDir1D::Previous;

        assert_eq!(room_jump(&items, 0, next, 1), Some(2));
        assert_eq!(room_jump(&items, 1, next, 1), Some(2));
        assert_eq!(room_jump(&items, 0, next, 2), Some(3));
        // Going past the last room goes to the end, never backwards.
        assert_eq!(room_jump(&items, 3, next, 1), Some(4));
        assert_eq!(room_jump(&items, 4, next, 1), Some(4));
        assert_eq!(room_jump(&items, 0, next, 9), Some(4));

        // Back from inside a room goes to its start first.
        assert_eq!(room_jump(&items, 4, prev, 1), Some(3));
        assert_eq!(room_jump(&items, 3, prev, 1), Some(2));
        assert_eq!(room_jump(&items, 4, prev, 2), Some(2));
        assert_eq!(room_jump(&items, 1, prev, 5), Some(0));
        assert_eq!(room_jump(&[], 0, next, 1), None);
    }

    #[tokio::test]
    async fn test_fold_shared() {
        let mut store = mock_store().await;
        let mut state = mock_state(false);
        let mut feed = CatchUpFeed::default();

        fold(&mut state, &mut feed, &CatchUpAction::Toggle, &mut store).unwrap();

        // Folds live in the shared store, so every :catchup window sees them. Rooms the client
        // doesn't know about yet aren't treated as left.
        let room_id = OwnedRoomId::try_from("!a:example.com").unwrap();
        assert_eq!(store.application.catchup_collapsed, HashSet::from([room_id]));
    }

    #[test]
    fn test_fold() {
        let mut feed = CatchUpFeed::default();
        let mut collapsed = HashSet::new();
        let a = OwnedRoomId::try_from("!a:example.com").unwrap();
        let b = OwnedRoomId::try_from("!b:example.com").unwrap();
        let c = OwnedRoomId::try_from("!c:example.com").unwrap();
        feed.order = vec![a.clone(), b.clone(), c.clone()];
        feed.seen
            .insert(a.clone(), BTreeMap::from([(key(1, &MSG1_EVID), MSG1_EVID.clone())]));
        feed.seen
            .insert(b.clone(), BTreeMap::from([(key(2, &MSG2_EVID), MSG2_EVID.clone())]));
        // Room c has nothing loaded to show yet.
        feed.seen.insert(c.clone(), BTreeMap::new());

        feed.fold(&mut collapsed, &CatchUpAction::Toggle, Some(&a));
        assert_eq!(collapsed, HashSet::from([a.clone()]));
        feed.fold(&mut collapsed, &CatchUpAction::Toggle, Some(&a));
        assert!(collapsed.is_empty());

        feed.fold(&mut collapsed, &CatchUpAction::CollapseAll, None);
        assert_eq!(collapsed, HashSet::from([a.clone(), b.clone(), c.clone()]));
        feed.fold(&mut collapsed, &CatchUpAction::ExpandAll, None);
        assert!(collapsed.is_empty());

        // Toggling all collapses everything unless it's all collapsed already.
        let first = feed.order[0].clone();
        feed.fold(&mut collapsed, &CatchUpAction::Toggle, Some(&first));
        feed.fold(&mut collapsed, &CatchUpAction::ToggleAll, None);
        assert_eq!(collapsed.len(), 3);
        feed.fold(&mut collapsed, &CatchUpAction::ToggleAll, None);
        assert!(collapsed.is_empty());

        // Collapsing every shown room by hand counts as all collapsed, even if a room with
        // nothing to show isn't.
        feed.fold(&mut collapsed, &CatchUpAction::Toggle, Some(&a));
        feed.fold(&mut collapsed, &CatchUpAction::Toggle, Some(&b));
        feed.fold(&mut collapsed, &CatchUpAction::ToggleAll, None);
        assert!(collapsed.is_empty());
    }

    fn mock_state(read_first: bool) -> CatchUpListState {
        CatchUpListState::new(IambBufferId::CatchUp, vec![
            item("!a:example.com", &MSG1_EVID, 1, read_first),
            item("!a:example.com", &MSG2_EVID, 2, false),
            item("!a:example.com", &MSG3_EVID, 3, false),
            item("!b:example.com", &MSG4_EVID, 4, false),
            item("!b:example.com", &MSG5_EVID, 5, false),
        ])
    }

    fn pending(store: &mut ProgramStore) -> Vec<(String, OwnedEventId)> {
        let mut reads = store
            .application
            .pending_reads
            .take_all()
            .into_iter()
            .map(|r| (r.room_id.to_string(), r.event_id))
            .collect::<Vec<_>>();
        reads.sort();
        reads
    }

    #[tokio::test]
    async fn test_mark_read_scopes() {
        let mut store = mock_store().await;

        // Up to the selected message, only in its room.
        let mut state = mock_state(false);
        select(&mut state, 1, &mut store);
        mark_read(&mut state, CatchUpScope::Selected, &mut store).unwrap();
        assert_eq!(pending(&mut store), vec![("!a:example.com".into(), MSG2_EVID.clone())]);
        // The cursor moves to the next unread message.
        assert_eq!(selected_index(&state), Some(2));

        // The whole room, even below the cursor.
        let mut state = mock_state(false);
        mark_read(&mut state, CatchUpScope::Room, &mut store).unwrap();
        assert_eq!(pending(&mut store), vec![("!a:example.com".into(), MSG3_EVID.clone())]);
        assert_eq!(selected_index(&state), Some(3));

        // Everything above, across rooms.
        let mut state = mock_state(false);
        select(&mut state, 3, &mut store);
        mark_read(&mut state, CatchUpScope::Above, &mut store).unwrap();
        assert_eq!(pending(&mut store), vec![
            ("!a:example.com".into(), MSG3_EVID.clone()),
            ("!b:example.com".into(), MSG4_EVID.clone()),
        ]);
        assert_eq!(selected_index(&state), Some(4));

        // Everything.
        let mut state = mock_state(false);
        mark_read(&mut state, CatchUpScope::All, &mut store).unwrap();
        assert_eq!(pending(&mut store), vec![
            ("!a:example.com".into(), MSG3_EVID.clone()),
            ("!b:example.com".into(), MSG5_EVID.clone()),
        ]);
    }

    #[tokio::test]
    async fn test_mark_read_skips_read() {
        let mut store = mock_store().await;

        let mut state = mock_state(true);
        let res = mark_read(&mut state, CatchUpScope::Selected, &mut store).unwrap();
        assert_eq!(res.unwrap().to_string(), "Already marked as read");
        assert!(store.application.pending_reads.is_empty());
    }
}
