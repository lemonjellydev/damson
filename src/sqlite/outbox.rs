//! A bounded list of authorized text sends. History alone never authorizes
//! replay. The list survives receipt loss and is scoped to one pairing.
use super::{
    EncryptedRecords, Error, OUTBOX_SCHEMA, RecordProtection, SqliteHistory, Tag, lookup, schema,
};
use crate::history::{Content, Entry, Key, QueuedText};
use crate::{MessageKey, PeerId, validate};
use rusqlite::{Connection, Transaction, params};
use std::collections::HashSet;
use zeroize::Zeroizing;

const DOMAIN: &[u8] = b"damson/outbox/v1";
const CAPACITY: usize = 256;
// Fixed size even when empty. Keep the queue separate from the history rows
// so SQLite cannot associate individual messages with pending sends.
const PREFIX: usize = 32 + 2;
const ITEM: usize = 8 + 16;
const SIZE: usize = PREFIX + ITEM * CAPACITY;

struct Queue {
    association: Tag,
    entries: Vec<(i64, u128)>,
}
impl Queue {
    fn new(association: Tag) -> Self {
        Self {
            association,
            entries: Vec::new(),
        }
    }

    fn decode(data: &[u8]) -> Result<Self, Error> {
        if data.len() != SIZE {
            return Err(Error::DamagedRecord);
        }
        let count = u16::from_be_bytes(data[32..34].try_into().unwrap()) as usize;
        if count > CAPACITY || data[PREFIX + count * ITEM..].iter().any(|b| *b != 0) {
            return Err(Error::DamagedRecord);
        }
        let mut queue = Self::new(data[..32].try_into().unwrap());
        let mut seen = HashSet::with_capacity(count);
        for bytes in data[PREFIX..].as_chunks::<ITEM>().0.iter().take(count) {
            let position = i64::from_be_bytes(bytes[..8].try_into().unwrap());
            let id = u128::from_be_bytes(bytes[8..].try_into().unwrap());
            if !seen.insert(id)
                || position <= 0
                || queue
                    .entries
                    .last()
                    .is_some_and(|(prev, _)| position <= *prev)
            {
                return Err(Error::DamagedRecord);
            }
            queue.entries.push((position, id));
        }
        Ok(queue)
    }

    fn seal(&self, p: &EncryptedRecords, tag: &Tag) -> Result<Vec<u8>, Error> {
        let mut data = Zeroizing::new(vec![0; SIZE]);
        data[..32].copy_from_slice(&self.association);
        data[32..PREFIX].copy_from_slice(&(self.entries.len() as u16).to_be_bytes());
        for (item, (position, id)) in data[PREFIX..]
            .as_chunks_mut::<ITEM>()
            .0
            .iter_mut()
            .zip(&self.entries)
        {
            item[..8].copy_from_slice(&position.to_be_bytes());
            item[8..].copy_from_slice(&id.to_be_bytes());
        }
        Ok(p.seal_auxiliary(DOMAIN, tag, &data)?)
    }
}

pub(super) fn ensure_tables(tx: &Transaction<'_>) -> Result<(), Error> {
    if !super::drafts_ready(tx)? {
        super::add_drafts(tx)?;
    }
    if schema(tx)? < OUTBOX_SCHEMA {
        tx.execute_batch(
            "CREATE TABLE outboxes (
                 peer BLOB PRIMARY KEY CHECK(length(peer)=32),
                 sealed BLOB NOT NULL CHECK(length(sealed)>0)
             ) STRICT, WITHOUT ROWID;
             CREATE TABLE outbox_tags (
                 peer BLOB PRIMARY KEY CHECK(length(peer)=32),
                 mac BLOB NOT NULL CHECK(length(mac)>0)
             ) STRICT, WITHOUT ROWID;",
        )?;
        tx.pragma_update(None, "user_version", OUTBOX_SCHEMA)?;
    }
    Ok(())
}

fn read(db: &Connection, tag: &Tag) -> Result<Option<Vec<u8>>, Error> {
    if schema(db)? < OUTBOX_SCHEMA {
        return Ok(None);
    }
    // Read both pieces in the same snapshot. A single missing row must
    // never turn a pending queue into permission to start an empty one.
    let (body, mac): (Option<Vec<u8>>, Option<Vec<u8>>) = db.query_one(
        "SELECT (SELECT sealed FROM outboxes WHERE peer=?1),
                (SELECT mac FROM outbox_tags WHERE peer=?1)",
        [tag],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    match (body, mac) {
        (None, None) => Ok(None),
        (Some(mut sealed), Some(mac)) if mac.len() == EncryptedRecords::authentication_size() => {
            sealed.extend_from_slice(&mac);
            Ok(Some(sealed))
        }
        _ => Err(Error::DamagedRecord),
    }
}

fn save(tx: &Transaction<'_>, tag: &Tag, bytes: Vec<u8>) -> Result<(), Error> {
    // Keep the existing authentication tag in a separate table. Restoring
    // either piece alone from an earlier save fails authentication.
    let end = bytes
        .len()
        .checked_sub(EncryptedRecords::authentication_size())
        .ok_or(Error::InvalidEntry)?;
    let (sealed, mac) = bytes.split_at(end);
    if tx.execute(
        "INSERT INTO outboxes(peer,sealed) VALUES(?1,?2)
         ON CONFLICT(peer) DO UPDATE SET sealed=excluded.sealed",
        params![tag, sealed],
    )? != 1
        || tx.execute(
            "INSERT INTO outbox_tags(peer,mac) VALUES(?1,?2)
         ON CONFLICT(peer) DO UPDATE SET mac=excluded.mac",
            params![tag, mac],
        )? != 1
    {
        return Err(Error::InvalidStore);
    }
    Ok(())
}

pub(super) fn acknowledge(
    tx: &Transaction<'_>,
    p: &impl RecordProtection,
    key: MessageKey,
    position: i64,
) -> Result<(), Error> {
    let tag = p.peer_tag(key.recipient)?;
    if let Some(bytes) = read(tx, &tag)?
        && let Some(changed) = p.acknowledge(key, position, &bytes)?
    {
        save(tx, &tag, changed)?;
    }
    Ok(())
}

impl EncryptedRecords {
    fn queue(&self, db: &Connection, tag: &Tag, secret: &[u8; 32]) -> Result<Queue, Error> {
        if *secret == [0; 32] {
            return Err(Error::InvalidEntry);
        }
        let current = self.association(secret);
        if let Some(bytes) = read(db, tag)? {
            let queue = Queue::decode(&self.open_auxiliary(DOMAIN, tag, &bytes)?)?;
            if queue.association == current {
                return Ok(queue);
            }
        }
        // Re-adding a friend can retain the history and local peer ID. It
        // does not inherit permission to send texts from an earlier pairing.
        Ok(Queue::new(current))
    }

    pub(super) fn remove_queued(
        &self,
        key: MessageKey,
        position: i64,
        bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        let tag = self.peer_tag(key.recipient)?;
        let mut queue = Queue::decode(&self.open_auxiliary(DOMAIN, &tag, bytes)?)?;
        let Some(index) = queue
            .entries
            .iter()
            .position(|&(pos, id)| pos == position || id == key.message)
        else {
            return Ok(None);
        };
        if queue.entries[index] != (position, key.message) {
            return Err(Error::DamagedRecord);
        }
        queue.entries.remove(index);
        Ok(Some(queue.seal(self, &tag)?))
    }
}

impl SqliteHistory<EncryptedRecords> {
    /// Insert a new outgoing text, consume its draft and authorize retries
    /// in one commit. Supply the active contact's saved rendezvous secret.
    /// A collision does not authorize an old or previously unconfirmed text.
    pub fn enqueue(
        &mut self,
        key: MessageKey,
        text: &str,
        secret: &[u8; 32],
    ) -> Result<bool, Error> {
        self.enqueue_text(key, text, None, secret, true, || true)
    }

    /// Like `enqueue`, for a text that answers an earlier one with this peer.
    pub fn enqueue_reply(
        &mut self,
        key: MessageKey,
        text: &str,
        answers: Key,
        secret: &[u8; 32],
    ) -> Result<bool, Error> {
        self.enqueue_text(key, text, Some(answers), secret, true, || true)
    }

    /// Enqueue text independently of the user's draft. Evaluate the authority
    /// check after all writes, while rollback still covers the entire change.
    /// The callback must not block or access the database.
    pub fn enqueue_if_authorized(
        &mut self,
        key: MessageKey,
        text: &str,
        secret: &[u8; 32],
        authorized: impl FnOnce() -> bool,
    ) -> Result<bool, Error> {
        self.enqueue_text(key, text, None, secret, false, authorized)
    }

    fn enqueue_text(
        &mut self,
        key: MessageKey,
        text: &str,
        answers: Option<Key>,
        secret: &[u8; 32],
        consume_draft: bool,
        authorized: impl FnOnce() -> bool,
    ) -> Result<bool, Error> {
        validate::<()>(text).map_err(|_| Error::InvalidText)?;
        let entry = Entry {
            key: Key::Outgoing(key),
            content: Content::Text(text.to_owned()),
            answers,
            confirmation: None,
        };
        let previous = self.insert_with(entry, consume_draft, |tx, p, position| {
            ensure_tables(tx)?;
            let tag = p.peer_tag(key.recipient)?;
            let mut queue = p.queue(tx, &tag, secret)?;
            if queue.entries.len() >= CAPACITY {
                return Err(Error::OutboxFull);
            }
            if queue
                .entries
                .iter()
                .any(|&(pos, id)| pos >= position || id == key.message)
            {
                return Err(Error::DamagedRecord);
            }
            queue.entries.push((position, key.message));
            save(tx, &tag, queue.seal(p, &tag)?)?;
            if !authorized() {
                return Err(Error::Unavailable);
            }
            Ok(())
        })?;
        Ok(previous.is_none())
    }

    /// Retire the retry permissions for a removed or replaced friendship.
    /// Call only after the contact change is durable, before accepting new
    /// texts. The history and draft stay intact even if the queue is damaged.
    pub fn discard_outbox(&mut self, peer: PeerId) -> Result<(), Error> {
        let tag = self.protection.peer_tag(peer)?;
        let tx = self.db.transaction()?;
        if schema(&tx)? >= OUTBOX_SCHEMA {
            tx.execute("DELETE FROM outboxes WHERE peer=?1", [tag])?;
            tx.execute("DELETE FROM outbox_tags WHERE peer=?1", [tag])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The order comes from the authenticated queue. Only queued_text can
    /// authorize transmission after checking both history indexes.
    pub fn pending(&self, peer: PeerId, secret: &[u8; 32]) -> Result<Vec<MessageKey>, Error> {
        let tag = self.protection.peer_tag(peer)?;
        let queue = self.protection.queue(&self.db, &tag, secret)?;
        Ok(queue
            .entries
            .into_iter()
            .map(|(_, message)| MessageKey {
                message,
                recipient: peer,
            })
            .collect())
    }

    /// Reload the exact committed body and its retry authorization in a
    /// single snapshot. Never infer retry permission from a missing receipt.
    pub fn queued_text(
        &mut self,
        key: MessageKey,
        secret: &[u8; 32],
    ) -> Result<Option<QueuedText>, Error> {
        let tx = self.db.transaction()?;
        let p = &self.protection;
        let queue = p.queue(&tx, &p.peer_tag(key.recipient)?, secret)?;
        let Some((pos, _)) = queue.entries.into_iter().find(|&(_, id)| id == key.message) else {
            return Ok(None);
        };
        let (position, entry) = lookup(&tx, p, Key::Outgoing(key))?.ok_or(Error::DamagedRecord)?;
        if position != pos || entry.confirmation.is_some() {
            return Err(Error::DamagedRecord);
        }
        let Content::Text(text) = entry.content else {
            return Err(Error::DamagedRecord);
        };
        validate::<()>(&text).map_err(|_| Error::DamagedRecord)?;
        tx.commit()?;
        Ok(Some(QueuedText {
            key,
            text,
            answers: entry.answers,
        }))
    }
}
