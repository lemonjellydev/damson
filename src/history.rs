//! Per-profile message history. Call from a storage worker.

use crate::{IncomingKey, MessageKey, MismatchedReceipt, Outgoing, PeerId};

pub const PAGE_SIZE: usize = 50;

/// Incoming and outgoing IDs are independent, even within one conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Incoming(IncomingKey),
    Outgoing(MessageKey),
}

impl Key {
    pub fn peer(self) -> PeerId {
        match self {
            Self::Incoming(key) => key.sender,
            Self::Outgoing(key) => key.recipient,
        }
    }
}

/// An interrupted transfer stays uncertain unless the outcome was saved.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Unconfirmed,
    Stopped,
    Complete,
    /// Incoming bytes were committed to encrypted profile storage.
    Retained {
        /// Preview dimensions in pixels.
        width: u32,
        height: u32,
    },
}

/// File records contain the offered name, size and disposition. Completion means
/// a committed export for an incoming file and a saved receipt for an
/// outgoing file. Retained files can be viewed without a separate export.
/// Local paths and file content stay out of chat history.
#[derive(Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub name: crate::file::FileName,
    pub size: u64,
    pub status: FileStatus,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    File(FileRecord),
}

/// A committed outbox item. Only a protected store can authorize a retry.
/// Load it for the current contact immediately before using the live session.
pub struct QueuedText {
    pub(crate) key: MessageKey,
    pub(crate) text: String,
    pub(crate) answers: Option<Key>,
}

impl QueuedText {
    pub fn key(&self) -> MessageKey {
        self.key
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The earlier text of this conversation that this one answers.
    pub fn answers(&self) -> Option<Key> {
        self.answers
    }

    /// Keep the original identity on every attempt, including after a lost receipt.
    pub fn into_attempt(self) -> (Outgoing, String) {
        (
            Outgoing {
                key: self.key,
                status: crate::Delivery::Sending,
            },
            self.text,
        )
    }
}

/// A saved message in its original direction.
#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: Key,
    pub content: Content,
    /// The text that this one answers. It can be missing here, for example
    /// because it was never received.
    pub answers: Option<Key>,
    /// A text receipt only. File status is part of the authenticated file record.
    pub confirmation: Option<MessageKey>,
}

impl Entry {
    pub fn text(&self) -> Option<&str> {
        match &self.content {
            Content::Text(text) => Some(text),
            Content::File(_) => None,
        }
    }

    /// Restore a saved send without replaying it. On a receipt mismatch keep
    /// the row visible as unconfirmed and surface the error separately.
    pub fn restore_outgoing(&self) -> Result<Option<Outgoing>, MismatchedReceipt> {
        if matches!(self.content, Content::File(_)) {
            return Ok(None);
        }
        match self.key {
            Key::Incoming(_) => Ok(None),
            Key::Outgoing(key) => Outgoing::restore(key, self.confirmation).map(Some),
        }
    }
}

/// An individual record failed validation. Show its place without its contents.
#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable;

pub struct Page<C> {
    pub entries: Vec<Result<Entry, Unreadable>>,
    pub older: Option<C>,
}

/// Success means the complete change has committed. Read errors must never be
/// treated as absence. No operation starts a send or retries a failed attempt.
pub trait History {
    type Error;
    type Cursor;

    /// Insert once. A reused key returns false even for identical text.
    fn insert_outgoing(&mut self, key: MessageKey, text: &str) -> Result<bool, Self::Error>;

    /// Return the original text on a duplicate, leaving the row unchanged.
    fn insert_incoming(
        &mut self,
        key: IncomingKey,
        text: &str,
    ) -> Result<Option<String>, Self::Error>;

    /// Like `insert_incoming`, for a text that answers another one. The text
    /// alone decides whether a repeated message is the same.
    fn insert_reply(
        &mut self,
        key: IncomingKey,
        text: &str,
        answers: Key,
    ) -> Result<Option<String>, Self::Error>;

    /// Confirm only an existing outgoing message. Repeated saves are idempotent.
    fn save_confirmation(&mut self, key: MessageKey) -> Result<(), Self::Error>;

    fn find(&self, key: Key) -> Result<Option<Entry>, Self::Error>;

    /// Return at most PAGE_SIZE older messages, in display order. None starts
    /// at the newest page. A cursor must belong to this conversation.
    fn page(
        &mut self,
        peer: PeerId,
        before: Option<&Self::Cursor>,
    ) -> Result<Page<Self::Cursor>, Self::Error>;
}
