//! Reactions and read marks. Everything refers to texts that both sides have.
//!
//! What a friend still has to learn is kept in one record of fixed size per
//! conversation. It belongs to one pairing, like the outbox. Each entry names
//! a text only. The current reaction is read when it is sent, so changes
//! while the friend is away arrive once and in their latest form.
use super::{
    EncryptedRecords, Error, RecordProtection, SOCIAL_SCHEMA, SqliteHistory, Tag, decode, lookup,
    schema,
};
use crate::history::{Content, Entry, Key};
use crate::social::Smileys;
use crate::{MessageKey, PeerId};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use zeroize::Zeroizing;

const REACTIONS: &[u8] = b"damson/reactions/v1";
const STATE: &[u8] = b"damson/social/v1";
/// Reactions that wait for a friend at the same time.
const CAPACITY: usize = 256;
const SIZE: usize = 32 + 8 + 16 + 8 + 2 + 8 * CAPACITY;

/// Smileys of both people under one text.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Reactions {
    pub mine: Smileys,
    pub theirs: Smileys,
}

struct State {
    association: Tag,
    /// Position and ID of the last text whose reading may be reported.
    read: (i64, u128),
    /// Position of the last text that the friend reported as read.
    seen: i64,
    /// Texts whose reaction the friend hasn't confirmed, oldest change first.
    pending: Vec<i64>,
}

impl State {
    fn decode(data: &[u8]) -> Result<Self, Error> {
        let data: &[u8; SIZE] = data.try_into().map_err(|_| Error::DamagedRecord)?;
        let number = |at: usize| i64::from_be_bytes(data[at..at + 8].try_into().unwrap());
        let count = u16::from_be_bytes(data[64..66].try_into().unwrap()) as usize;
        let state = Self {
            association: data[..32].try_into().unwrap(),
            read: (
                number(32),
                u128::from_be_bytes(data[40..56].try_into().unwrap()),
            ),
            seen: number(56),
            pending: (0..count.min(CAPACITY))
                .map(|i| number(66 + 8 * i))
                .collect(),
        };
        let mut unique = state.pending.clone();
        unique.sort_unstable();
        unique.dedup();
        if count > CAPACITY
            || unique.len() != count
            || unique.first().is_some_and(|p| *p <= 0)
            || state.read.0 < 0
            || state.seen < 0
            || data[66 + 8 * count..].iter().any(|b| *b != 0)
        {
            return Err(Error::DamagedRecord);
        }
        Ok(state)
    }

    fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut data = Zeroizing::new(Vec::with_capacity(SIZE));
        data.extend_from_slice(&self.association);
        data.extend_from_slice(&self.read.0.to_be_bytes());
        data.extend_from_slice(&self.read.1.to_be_bytes());
        data.extend_from_slice(&self.seen.to_be_bytes());
        data.extend_from_slice(&(self.pending.len() as u16).to_be_bytes());
        for position in &self.pending {
            data.extend_from_slice(&position.to_be_bytes());
        }
        data.resize(SIZE, 0);
        data
    }
}

/// Earlier versions refuse the store from here on. They would show a reply
/// without its reference as damaged.
pub(super) fn ensure_tables(tx: &Transaction<'_>) -> Result<(), Error> {
    super::outbox::ensure_tables(tx)?;
    if schema(tx)? < SOCIAL_SCHEMA {
        tx.execute_batch(
            "CREATE TABLE reactions (
                 position INTEGER PRIMARY KEY CHECK(position>0),
                 sealed BLOB NOT NULL CHECK(length(sealed)>0)
             ) STRICT;
             CREATE TABLE social (
                 peer BLOB PRIMARY KEY CHECK(length(peer)=32),
                 sealed BLOB NOT NULL CHECK(length(sealed)>0)
             ) STRICT, WITHOUT ROWID;",
        )?;
        tx.pragma_update(None, "user_version", SOCIAL_SCHEMA)?;
    }
    Ok(())
}

// A record moved to another text or conversation fails authentication.
fn purpose(position: i64) -> Vec<u8> {
    [REACTIONS, &position.to_be_bytes()].concat()
}

impl EncryptedRecords {
    fn reactions(&self, db: &Connection, tag: &Tag, position: i64) -> Result<Reactions, Error> {
        if schema(db)? < SOCIAL_SCHEMA {
            return Ok(Reactions::default());
        }
        let sealed: Option<Vec<u8>> = db
            .prepare("SELECT sealed FROM reactions WHERE position=?1")?
            .query_row([position], |row| row.get(0))
            .optional()?;
        let Some(sealed) = sealed else {
            return Ok(Reactions::default());
        };
        let data = self.open_auxiliary(&purpose(position), tag, &sealed)?;
        let data: &[u8; 16] = data[..].try_into().map_err(|_| Error::DamagedRecord)?;
        let (mine, theirs) = data.split_at(8);
        let smileys = |part: &[u8]| Smileys(u64::from_be_bytes(part.try_into().unwrap()));
        Ok(Reactions {
            mine: smileys(mine),
            theirs: smileys(theirs),
        })
    }

    fn save_reactions(
        &self,
        tx: &Transaction<'_>,
        tag: &Tag,
        position: i64,
        value: Reactions,
    ) -> Result<(), Error> {
        let mut data = Zeroizing::new([0; 16]);
        data[..8].copy_from_slice(&value.mine.0.to_be_bytes());
        data[8..].copy_from_slice(&value.theirs.0.to_be_bytes());
        let sealed = self.seal_auxiliary(&purpose(position), tag, &data[..])?;
        tx.execute(
            "INSERT INTO reactions(position,sealed) VALUES(?1,?2)
             ON CONFLICT(position) DO UPDATE SET sealed=excluded.sealed",
            params![position, sealed],
        )?;
        Ok(())
    }

    fn state(&self, db: &Connection, tag: &Tag) -> Result<Option<State>, Error> {
        if schema(db)? < SOCIAL_SCHEMA {
            return Ok(None);
        }
        let sealed: Option<Vec<u8>> = db
            .prepare("SELECT sealed FROM social WHERE peer=?1")?
            .query_row([tag], |row| row.get(0))
            .optional()?;
        let Some(sealed) = sealed else {
            return Ok(None);
        };
        State::decode(&self.open_auxiliary(STATE, tag, &sealed)?).map(Some)
    }

    /// What a new pairing starts with. The friend's own report stays valid.
    fn paired_state(&self, db: &Connection, tag: &Tag, secret: &[u8; 32]) -> Result<State, Error> {
        if *secret == [0; 32] {
            return Err(Error::InvalidEntry);
        }
        let association = self.association(secret);
        let state = self.state(db, tag)?;
        let seen = state.as_ref().map_or(0, |s| s.seen);
        let same = state.filter(|s| s.association == association);
        Ok(same.unwrap_or(State {
            association,
            read: (0, 0),
            seen,
            pending: Vec::new(),
        }))
    }

    fn save_state(&self, tx: &Transaction<'_>, tag: &Tag, state: &State) -> Result<(), Error> {
        let sealed = self.seal_auxiliary(STATE, tag, &state.encode())?;
        tx.execute(
            "INSERT INTO social(peer,sealed) VALUES(?1,?2)
             ON CONFLICT(peer) DO UPDATE SET sealed=excluded.sealed",
            params![tag, sealed],
        )?;
        Ok(())
    }
}

/// The text at this position, or None for a file or another conversation.
fn text_at(
    db: &Connection,
    p: &EncryptedRecords,
    peer: PeerId,
    position: i64,
) -> Result<Option<Entry>, Error> {
    let mut statement = db.prepare(
        "SELECT m.position, m.peer, m.lookup, m.sealed, k.position, k.peer
         FROM messages m LEFT JOIN message_keys k ON k.lookup=m.lookup
         WHERE m.position=?1",
    )?;
    let mut rows = statement.query([position])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (_, entry) = decode(db, p, row)?;
    let text = matches!(entry.content, Content::Text(_)) && entry.key.peer() == peer;
    Ok(text.then_some(entry))
}

fn text(db: &Connection, p: &EncryptedRecords, key: Key) -> Result<Option<i64>, Error> {
    let found = lookup(db, p, key)?;
    Ok(found
        .filter(|(_, entry)| matches!(entry.content, Content::Text(_)))
        .map(|(position, _)| position))
}

fn stored(position: u64) -> Result<i64, Error> {
    i64::try_from(position).map_err(|_| Error::InvalidEntry)
}

impl SqliteHistory<EncryptedRecords> {
    /// The key of a displayed text. Files have no identity that both sides know.
    pub fn text_key(&self, peer: PeerId, position: u64) -> Result<Option<Key>, Error> {
        let entry = text_at(&self.db, &self.protection, peer, stored(position)?)?;
        Ok(entry.map(|entry| entry.key))
    }

    pub fn reactions(&self, peer: PeerId, position: u64) -> Result<Reactions, Error> {
        let tag = self.protection.peer_tag(peer)?;
        self.protection.reactions(&self.db, &tag, stored(position)?)
    }

    fn write<T>(
        &mut self,
        change: impl FnOnce(&Transaction<'_>, &EncryptedRecords) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = change(&tx, &self.protection)?;
        // Nothing changed, so an unused store keeps its earlier format.
        if result.is_some() {
            tx.commit()?;
        }
        Ok(result)
    }

    /// Replace this user's smileys under a text and queue them for the friend.
    /// Returns false if there is no such text or nothing changed.
    pub fn react(
        &mut self,
        peer: PeerId,
        position: u64,
        smileys: Smileys,
        secret: &[u8; 32],
    ) -> Result<bool, Error> {
        let position = stored(position)?;
        let changed = self.write(|tx, p| {
            let tag = p.peer_tag(peer)?;
            let mut value = p.reactions(tx, &tag, position)?;
            if value.mine == smileys || text_at(tx, p, peer, position)?.is_none() {
                return Ok(None);
            }
            ensure_tables(tx)?;
            value.mine = smileys;
            p.save_reactions(tx, &tag, position, value)?;
            let mut state = p.paired_state(tx, &tag, secret)?;
            if !state.pending.contains(&position) {
                if state.pending.len() >= CAPACITY {
                    return Err(Error::OutboxFull);
                }
                state.pending.push(position);
                p.save_state(tx, &tag, &state)?;
            }
            Ok(Some(()))
        })?;
        Ok(changed.is_some())
    }

    /// The next reaction that the friend hasn't confirmed, in its current form.
    /// One to an own text waits until the friend has that text.
    pub fn pending_reaction(
        &self,
        peer: PeerId,
        secret: &[u8; 32],
    ) -> Result<Option<(Key, Smileys)>, Error> {
        let (db, p) = (&self.db, &self.protection);
        let tag = p.peer_tag(peer)?;
        let state = p.paired_state(db, &tag, secret)?;
        for position in state.pending {
            let found = text_at(db, p, peer, position)
                .and_then(|entry| Ok((entry, p.reactions(db, &tag, position)?.mine)));
            match found {
                Ok((Some(entry), _))
                    if matches!(entry.key, Key::Outgoing(_)) && entry.confirmation.is_none() => {}
                Ok((Some(entry), mine)) => return Ok(Some((entry.key, mine))),
                // One damaged text must not hold back the others.
                Ok((None, _)) | Err(Error::DamagedRecord) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// The friend saved exactly these smileys. A later change stays queued.
    pub fn confirm_reaction(
        &mut self,
        key: Key,
        smileys: Smileys,
        secret: &[u8; 32],
    ) -> Result<(), Error> {
        self.write(|tx, p| {
            let tag = p.peer_tag(key.peer())?;
            let Some(position) = text(tx, p, key)? else {
                return Ok(None);
            };
            let mut state = p.paired_state(tx, &tag, secret)?;
            let queued = state.pending.contains(&position);
            if !queued || p.reactions(tx, &tag, position)?.mine != smileys {
                return Ok(None);
            }
            state.pending.retain(|p| *p != position);
            p.save_state(tx, &tag, &state).map(Some)
        })?;
        Ok(())
    }

    /// Replace the friend's smileys under a text. Returns its position if
    /// they changed. A text that isn't here or is damaged has nothing to show
    /// them under, and must not hold back the others.
    pub fn save_reaction(&mut self, key: Key, smileys: Smileys) -> Result<Option<u64>, Error> {
        self.write(|tx, p| {
            let tag = p.peer_tag(key.peer())?;
            let found = text(tx, p, key).and_then(|position| match position {
                Some(position) => Ok(Some((position, p.reactions(tx, &tag, position)?))),
                None => Ok(None),
            });
            let (position, mut value) = match found {
                Ok(Some((position, value))) if value.theirs != smileys => (position, value),
                Ok(_) | Err(Error::DamagedRecord) => return Ok(None),
                Err(e) => return Err(e),
            };
            ensure_tables(tx)?;
            value.theirs = smileys;
            p.save_reactions(tx, &tag, position, value)?;
            Ok(Some(position as u64))
        })
    }

    /// Allow the friend to learn that this text and those before it were read.
    /// Call only while the user shares that. Ignores anything but a later text
    /// from this friend.
    pub fn mark_read(
        &mut self,
        peer: PeerId,
        position: u64,
        secret: &[u8; 32],
    ) -> Result<bool, Error> {
        let position = stored(position)?;
        let marked = self.write(|tx, p| {
            let tag = p.peer_tag(peer)?;
            let mut state = p.paired_state(tx, &tag, secret)?;
            let entry = text_at(tx, p, peer, position)?;
            let Some(Key::Incoming(key)) = entry.map(|e| e.key) else {
                return Ok(None);
            };
            if state.read.0 >= position {
                return Ok(None);
            }
            ensure_tables(tx)?;
            state.read = (position, key.message);
            p.save_state(tx, &tag, &state).map(Some)
        })?;
        Ok(marked.is_some())
    }

    /// ID of the friend's last text whose reading may be reported.
    pub fn read_mark(&self, peer: PeerId, secret: &[u8; 32]) -> Result<Option<u128>, Error> {
        let tag = self.protection.peer_tag(peer)?;
        let state = self.protection.paired_state(&self.db, &tag, secret)?;
        Ok((state.read.0 > 0).then_some(state.read.1))
    }

    /// The friend reported that they read this text. Returns its position if
    /// that is news. Reports about unknown or earlier texts change nothing.
    pub fn save_read(&mut self, key: MessageKey, secret: &[u8; 32]) -> Result<Option<u64>, Error> {
        self.write(|tx, p| {
            let tag = p.peer_tag(key.recipient)?;
            let Some(position) = text(tx, p, Key::Outgoing(key))? else {
                return Ok(None);
            };
            let mut state = p.paired_state(tx, &tag, secret)?;
            if state.seen >= position {
                return Ok(None);
            }
            ensure_tables(tx)?;
            state.seen = position;
            p.save_state(tx, &tag, &state)?;
            Ok(Some(position as u64))
        })
    }

    /// Position of the last text that the friend reported as read.
    pub fn read_by_friend(&self, peer: PeerId) -> Result<Option<u64>, Error> {
        let tag = self.protection.peer_tag(peer)?;
        let state = self.protection.state(&self.db, &tag)?;
        Ok(state.filter(|s| s.seen > 0).map(|s| s.seen as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_read_only_the_way_it_is_written() {
        let state = |read, seen, pending: &[i64]| State {
            association: [3; 32],
            read,
            seen,
            pending: pending.to_vec(),
        };
        let full: Vec<i64> = (1..=CAPACITY as i64).collect();
        for pending in [&[][..], &[5, 2], &full] {
            let data = state((4, 9), 7, pending).encode();
            assert_eq!(data.len(), SIZE);
            let read = State::decode(&data).ok().unwrap();
            assert_eq!(
                (read.association, read.read, read.seen),
                ([3; 32], (4, 9), 7)
            );
            assert_eq!(read.pending, pending);
        }
        let refused = |data: &[u8]| matches!(State::decode(data), Err(Error::DamagedRecord));
        for (read, seen, pending) in [
            ((-1, 0), 0, &[][..]),
            ((0, 0), -1, &[]),
            ((0, 0), 0, &[0]),
            ((0, 0), 0, &[-3, 2]),
            ((0, 0), 0, &[2, 5, 2]),
        ] {
            assert!(refused(&state(read, seen, pending).encode()));
        }
        let good = state((0, 0), 0, &[5, 2]).encode();
        assert!(refused(&good[1..]) && refused(&[&good[..], &[0]].concat()));
        // Too many, more than announced, and fewer than announced.
        let full = state((0, 0), 0, &full).encode();
        let most = CAPACITY as u16;
        for (data, count) in [(&full, most + 1), (&good, u16::MAX), (&good, 1), (&good, 3)] {
            let mut data = data.to_vec();
            data[64..66].copy_from_slice(&count.to_be_bytes());
            assert!(refused(&data), "{count}");
        }
    }
}
