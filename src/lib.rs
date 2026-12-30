//! Direct message delivery for a single local profile.
//!
//! Use a separate store per profile. Run these operations off the UI thread.
//! Storage callbacks return success only after a synchronized commit.

pub mod details;
pub mod file;
pub mod frame;
pub mod history;
pub mod social;
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub mod voice;

/// Bound plain UTF-8 text. The transport must also bound frames before allocation.
pub const MAX_TEXT_BYTES: usize = 64 * 1024;

/// Local peer identity. The session supplies this separately from message data.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PeerId(pub u128);

#[derive(Debug, Eq, PartialEq)]
pub enum MessageError<E> {
    Empty,
    TooLong,
    IdConflict,
    Storage(E),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InsertRecovery {
    Missing,
    Committed,
}

/// Recheck an ambiguous insert after the write has finished. Read the original
/// incoming or outgoing key in the same profile. Refresh the conversation from
/// storage before resolving the draft or displaying an incoming message.
/// Neither result starts a transmission. A failed read leaves the case open.
pub fn reconcile_insert<K, E>(
    key: K,
    submitted: &str,
    read: impl FnOnce(K) -> Result<Option<String>, E>,
) -> Result<InsertRecovery, MessageError<E>> {
    validate(submitted)?;
    match read(key).map_err(MessageError::Storage)? {
        None => Ok(InsertRecovery::Missing),
        Some(stored) if stored == submitted => Ok(InsertRecovery::Committed),
        Some(_) => Err(MessageError::IdConflict),
    }
}

fn validate<E>(text: &str) -> Result<(), MessageError<E>> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(MessageError::TooLong);
    }
    if text.trim().is_empty() {
        return Err(MessageError::Empty);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IncomingKey {
    pub sender: PeerId,
    pub message: u128,
}

/// Send this receipt back to the same peer. Display only new messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Received {
    pub receipt: u128,
    pub is_new: bool,
}

/// Take the sender from the authenticated session. The store must atomically
/// insert a new record and return None, or leave the record untouched and
/// return its exact original text. An error produces no receipt.
pub fn receive<E>(
    sender: PeerId,
    message: u128,
    text: &str,
    insert: impl FnOnce(IncomingKey, &str) -> Result<Option<String>, E>,
) -> Result<Received, MessageError<E>> {
    validate(text)?;
    let key = IncomingKey { sender, message };
    let is_new = match insert(key, text).map_err(MessageError::Storage)? {
        None => true,
        Some(previous) if previous == text => false,
        Some(_) => return Err(MessageError::IdConflict),
    };
    Ok(Received {
        receipt: message,
        is_new,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    Sending,
    Unconfirmed,
    Delivered,
}

/// Local identifiers for a saved outgoing message, independent of wire format.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MessageKey {
    pub recipient: PeerId,
    pub message: u128,
}

/// The store returned a receipt belonging to another peer or message.
#[derive(Debug, Eq, PartialEq)]
pub struct MismatchedReceipt;

pub struct Outgoing {
    key: MessageKey,
    status: Delivery,
}

impl Outgoing {
    /// Begin a single attempt on a live connection. Insert the text, key and
    /// order together. Return false for any existing key, even with equal text.
    /// Only a new commit permits transmission. On error retain the draft.
    pub fn start<E>(
        key: MessageKey,
        text: &str,
        insert: impl FnOnce(MessageKey, &str) -> Result<bool, E>,
    ) -> Result<Self, MessageError<E>> {
        validate(text)?;
        if !insert(key, text).map_err(MessageError::Storage)? {
            return Err(MessageError::IdConflict);
        }
        Ok(Self {
            key,
            status: Delivery::Sending,
        })
    }

    /// A restart never resumes a send. A crash may have skipped disconnect handling.
    pub fn restore(
        key: MessageKey,
        saved_confirmation: Option<MessageKey>,
    ) -> Result<Self, MismatchedReceipt> {
        let status = match saved_confirmation {
            None => Delivery::Unconfirmed,
            Some(saved) if saved == key => Delivery::Delivered,
            Some(_) => return Err(MismatchedReceipt),
        };
        Ok(Self { key, status })
    }

    pub fn status(&self) -> Delivery {
        self.status
    }

    /// End the attempt on disconnect, timeout or a local failure.
    pub fn attempt_ended(&mut self) {
        if self.status == Delivery::Sending {
            self.status = Delivery::Unconfirmed;
        }
    }

    /// Take the recipient ID from the authenticated session. A receipt can
    /// arrive after an interruption. Only a new match reaches the store.
    ///
    /// The store must commit against the existing outgoing record using both
    /// IDs, preserving any prior receipt. Returns true only for a new delivery.
    pub fn confirm<E>(
        &mut self,
        peer: PeerId,
        message: u128,
        save: impl FnOnce(MessageKey) -> Result<(), E>,
    ) -> Result<bool, E> {
        if self.key.recipient != peer
            || self.key.message != message
            || self.status == Delivery::Delivered
        {
            return Ok(false);
        }
        if let Err(error) = save(self.key) {
            self.attempt_ended();
            return Err(error);
        }
        self.status = Delivery::Delivered;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: MessageKey = MessageKey {
        recipient: PeerId(1),
        message: 2,
    };

    fn sending() -> Outgoing {
        Outgoing::start(KEY, "ready", |_, _| Ok::<_, ()>(true)).unwrap()
    }

    fn unexpected_write(_: MessageKey) -> Result<(), ()> {
        panic!("receipt must be ignored before storage")
    }

    #[test]
    fn interruption_does_not_claim_success_or_failure() {
        let mut outgoing = sending();
        assert_eq!(outgoing.status(), Delivery::Sending);
        outgoing.attempt_ended();
        outgoing.attempt_ended();
        assert_eq!(outgoing.status(), Delivery::Unconfirmed);
    }

    #[test]
    fn confirmation_and_disconnect_can_arrive_in_either_order() {
        for interrupted_first in [false, true] {
            let mut outgoing = sending();
            if interrupted_first {
                outgoing.attempt_ended();
            }
            assert_eq!(
                outgoing.confirm(KEY.recipient, KEY.message, |_| Ok::<_, ()>(())),
                Ok(true)
            );
            assert_eq!(outgoing.status(), Delivery::Delivered);
            outgoing.attempt_ended();
            assert_eq!(
                outgoing.confirm(KEY.recipient, KEY.message, unexpected_write),
                Ok(false)
            );
            assert_eq!(outgoing.status(), Delivery::Delivered);
        }
    }

    #[test]
    fn wrong_recipient_or_message_cannot_confirm_delivery() {
        for other in [
            MessageKey {
                recipient: PeerId(3),
                ..KEY
            },
            MessageKey { message: 3, ..KEY },
        ] {
            let mut outgoing = sending();
            assert_eq!(
                outgoing.confirm(other.recipient, other.message, unexpected_write),
                Ok(false)
            );
            assert_eq!(outgoing.status(), Delivery::Sending);
            outgoing.attempt_ended();
            assert_eq!(
                outgoing.confirm(other.recipient, other.message, unexpected_write),
                Ok(false)
            );
            assert_eq!(outgoing.status(), Delivery::Unconfirmed);
            assert!(matches!(
                Outgoing::restore(KEY, Some(other)),
                Err(MismatchedReceipt)
            ));
        }
    }

    #[test]
    fn another_peer_cannot_replace_a_saved_receipt() {
        let mut outgoing = sending();
        let mut saved = None;
        let mut save = |key| {
            assert!(saved.replace(key).is_none());
            Ok::<_, ()>(())
        };
        assert_eq!(
            outgoing.confirm(KEY.recipient, KEY.message, &mut save),
            Ok(true)
        );
        let other = MessageKey {
            recipient: PeerId(3),
            ..KEY
        };
        assert_eq!(
            outgoing.confirm(other.recipient, other.message, &mut save),
            Ok(false)
        );
        assert_eq!(
            Outgoing::restore(KEY, saved).unwrap().status(),
            Delivery::Delivered
        );
    }

    #[test]
    fn a_failed_write_leaves_delivery_unconfirmed() {
        let mut outgoing = sending();
        let result = outgoing.confirm(KEY.recipient, KEY.message, |_| Err("write failed"));
        assert_eq!(result, Err("write failed"));
        assert_eq!(outgoing.status(), Delivery::Unconfirmed);
        assert_eq!(
            Outgoing::restore(KEY, None).unwrap().status(),
            Delivery::Unconfirmed
        );
        assert_eq!(
            outgoing.confirm(KEY.recipient, KEY.message, |_| Ok::<_, ()>(())),
            Ok(true)
        );
        assert_eq!(outgoing.status(), Delivery::Delivered);
    }

    #[test]
    fn restart_uses_only_the_saved_confirmation() {
        assert_eq!(
            Outgoing::restore(KEY, None).unwrap().status(),
            Delivery::Unconfirmed
        );
        assert_eq!(
            Outgoing::restore(KEY, Some(KEY)).unwrap().status(),
            Delivery::Delivered
        );
    }
}
