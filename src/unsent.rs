//! Requests still waiting in a room's send queue, so that failures can be shown and dealt with.
//!
//! When the homeserver rejects a request, matrix-sdk parks it as "wedged", and nothing queued
//! after it in that room is sent until it's retried or discarded. Reactions and other events that
//! aren't drawn in the timeline would otherwise hold a room's messages back without any sign of
//! why.
use matrix_sdk::ruma::events::AnyMessageLikeEventContent;
use matrix_sdk::ruma::{OwnedTransactionId, TransactionId};
use matrix_sdk::send_queue::SendHandle;

use crate::prelude::*;
use crate::util::same_emoji;

/// What a queued request does.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UnsentKind {
    Message,
    Reaction { event_id: OwnedEventId, key: String },
    Other,
}

impl UnsentKind {
    pub fn of(content: &AnyMessageLikeEventContent) -> Self {
        match content {
            AnyMessageLikeEventContent::RoomMessage(_) => UnsentKind::Message,
            AnyMessageLikeEventContent::Reaction(reaction) => {
                UnsentKind::Reaction {
                    event_id: reaction.relates_to.event_id.clone(),
                    key: reaction.relates_to.key.clone(),
                }
            },
            _ => UnsentKind::Other,
        }
    }

    fn noun(&self) -> &'static str {
        match self {
            UnsentKind::Message => "message",
            UnsentKind::Reaction { .. } => "reaction",
            UnsentKind::Other => "event",
        }
    }
}

/// A request waiting to be sent.
#[derive(Clone, Debug)]
pub struct Unsent<H = SendHandle> {
    pub handle: H,
    pub kind: UnsentKind,
    pub created_at: MilliSecondsSinceUnixEpoch,

    /// Why the homeserver rejected it, if it did.
    pub error: Option<String>,
}

/// The requests waiting in a room's send queue.
#[derive(Debug)]
pub struct UnsentRequests<H = SendHandle> {
    requests: HashMap<OwnedTransactionId, Unsent<H>>,
}

impl<H> Default for UnsentRequests<H> {
    fn default() -> Self {
        Self { requests: HashMap::new() }
    }
}

impl<H> UnsentRequests<H> {
    pub fn insert(&mut self, txn_id: OwnedTransactionId, unsent: Unsent<H>) {
        self.requests.insert(txn_id, unsent);
    }

    pub fn remove(&mut self, txn_id: &TransactionId) -> Option<Unsent<H>> {
        self.requests.remove(txn_id)
    }

    pub fn get(&self, txn_id: &TransactionId) -> Option<&Unsent<H>> {
        self.requests.get(txn_id)
    }

    pub fn set_error(&mut self, txn_id: &TransactionId, error: Option<String>) {
        if let Some(unsent) = self.requests.get_mut(txn_id) {
            unsent.error = error;
        }
    }

    pub fn is_failed(&self, txn_id: &TransactionId) -> bool {
        self.requests.get(txn_id).is_some_and(|unsent| unsent.error.is_some())
    }

    /// The requests the homeserver rejected, oldest first.
    pub fn failed(&self) -> Vec<&Unsent<H>> {
        let mut failed = self
            .requests
            .values()
            .filter(|unsent| unsent.error.is_some())
            .collect::<Vec<_>>();
        failed.sort_by_key(|unsent| unsent.created_at);
        failed
    }

    /// Whether a reaction with this Emoji to this message is still waiting to be sent.
    ///
    /// Unless `literal` is set, the same Emoji written differently counts too.
    pub fn is_reacting(&self, event_id: &EventId, emoji: &str, literal: bool) -> bool {
        self.requests.values().any(|unsent| {
            let UnsentKind::Reaction { event_id: id, key } = &unsent.kind else {
                return false;
            };

            id == event_id &&
                if literal {
                    key == emoji
                } else {
                    same_emoji(key, emoji)
                }
        })
    }

    /// Explain what failed to send, if anything did.
    pub fn describe_failures(&self) -> Option<String> {
        let failed = self.failed();
        let first = failed.first()?;
        let error = first.error.as_deref().unwrap_or_default();

        let what = match failed.len() {
            1 => format!("a {}", first.kind.noun()),
            n => format!("{n} requests"),
        };

        Some(format!("Couldn't send {what}: {error}"))
    }
}

/// Whether sending failed because the same reaction is already on the message, which means
/// there's nothing left to send.
pub fn is_duplicate_reaction(error: &str) -> bool {
    error.contains("M_DUPLICATE_ANNOTATION")
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{event_id, owned_event_id};

    fn unsent(kind: UnsentKind, ts: u64, error: Option<&str>) -> Unsent<()> {
        Unsent {
            handle: (),
            kind,
            created_at: MilliSecondsSinceUnixEpoch(ts.try_into().unwrap()),
            error: error.map(str::to_owned),
        }
    }

    fn reaction(key: &str) -> UnsentKind {
        UnsentKind::Reaction {
            event_id: owned_event_id!("$1:example.com"),
            key: key.into(),
        }
    }

    #[test]
    fn test_failures() {
        let mut requests = UnsentRequests::<()>::default();
        assert_eq!(requests.describe_failures(), None);

        requests.insert("a".into(), unsent(UnsentKind::Message, 20, None));
        assert!(!requests.is_failed("a".into()));
        assert_eq!(requests.describe_failures(), None);

        requests.insert("b".into(), unsent(reaction("👍"), 10, Some("nope")));
        assert!(requests.is_failed("b".into()));
        assert_eq!(requests.describe_failures().as_deref(), Some("Couldn't send a reaction: nope"));

        requests.set_error("a".into(), Some("too big".into()));
        let failed = requests.failed();
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[0].kind, reaction("👍"));
        assert_eq!(requests.describe_failures().as_deref(), Some("Couldn't send 2 requests: nope"));

        // Retrying clears the error until it fails again.
        requests.set_error("b".into(), None);
        assert_eq!(
            requests.describe_failures().as_deref(),
            Some("Couldn't send a message: too big")
        );

        assert!(requests.remove("a".into()).is_some());
        assert_eq!(requests.describe_failures(), None);
    }

    #[test]
    fn test_is_reacting() {
        let mut requests = UnsentRequests::<()>::default();
        requests.insert("a".into(), unsent(reaction("❤️"), 10, None));

        assert!(requests.is_reacting(event_id!("$1:example.com"), "❤️", false));
        assert!(requests.is_reacting(event_id!("$1:example.com"), "❤", false));
        assert!(!requests.is_reacting(event_id!("$1:example.com"), "👍", false));
        assert!(!requests.is_reacting(event_id!("$2:example.com"), "❤️", false));

        // Written differently, it's a different reaction when sent literally.
        assert!(requests.is_reacting(event_id!("$1:example.com"), "❤️", true));
        assert!(!requests.is_reacting(event_id!("$1:example.com"), "❤", true));
    }

    #[test]
    fn test_is_duplicate_reaction() {
        let error = "the server returned an error: [400 / M_DUPLICATE_ANNOTATION] \
                     Can't send same reaction twice";
        assert!(is_duplicate_reaction(error));
        assert!(is_duplicate_reaction(&format!("Other unrecoverable error: {error}")));
        assert!(!is_duplicate_reaction("[403 / M_FORBIDDEN] Not allowed"));
    }
}
