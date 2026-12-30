//! Version 1 of the encrypted message body and its SQLite indexes.

use super::{MAX_STORED_FILE, MAX_STORED_TEXT, ProtectionError, RecordProtection, Tag};
use crate::file::FileName;
use crate::history::{Content, Entry, FileRecord, FileStatus, Key};
use crate::{IncomingKey, MessageKey, PeerId};
use ProtectionError::{InvalidRecord, Unavailable};
use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::{hkdf, hmac};
use zeroize::Zeroizing;

const VERSION: u8 = 1;
// Version and random nonce precede the ciphertext. The authentication tag follows it.
const PREFIX: usize = 1 + NONCE_LEN;
// Encrypted state, peer ID and local message ID, followed by the body.
const HEADER: usize = 1 + 16 + 16;
const INCOMING: u8 = 1;
const OUTGOING: u8 = 2;
const CONFIRMED: u8 = 3;
const OFFER_RECEIVED: u8 = 4;
const FILE_SAVED: u8 = 5;
const OFFER_SENT: u8 = 6;
const FILE_CONFIRMED: u8 = 7;
const INCOMING_STOPPED: u8 = 8;
const OUTGOING_STOPPED: u8 = 9;
const FILE_RETAINED: u8 = 10;
const REPLY_RECEIVED: u8 = 11;
const REPLY_SENT: u8 = 12;
const REPLY_CONFIRMED: u8 = 13;
// Direction and ID of the text that a reply answers precede its own text.
const ANSWERS: usize = 1 + 16;

// These are persisted preview dimensions. They never authorize decoding or
// allocation in the renderer.
fn dimensions(width: u32, height: u32) -> Result<(), ProtectionError> {
    if (1..=640).contains(&width) && (1..=480).contains(&height) {
        Ok(())
    } else {
        Err(InvalidRecord)
    }
}

/// Protects message contents and identifies rows for one local profile.
///
/// For each new store, generate a fresh random 32-byte secret, even when
/// replacing a store for the same profile. Reuse it only to reopen that store.
/// Keep it outside the database and separate from messaging credentials.
/// Never pass a password or invitation.
///
/// SQLite still sees exact text lengths, order and conversation groupings.
/// Only retrieved records are authenticated. SQLite checks each lookup against
/// a separate reservation. Removing both records or restoring an older valid
/// state can still go undetected.
pub struct EncryptedRecords {
    cipher: RandomizedNonceKey,
    index: hmac::Key,
    profile: Tag,
}

impl EncryptedRecords {
    pub fn new(secret: &[u8; 32]) -> Result<Self, ProtectionError> {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"damson/history/v1");
        let keys = salt.extract(secret);
        let index = hmac::Key::from(
            keys.expand(&[b"index"], hmac::HMAC_SHA256)
                .map_err(|_| Unavailable)?,
        );
        let mut key = Zeroizing::new([0; 32]);
        let cipher = keys
            .expand(&[b"record"], &AES_256_GCM_SIV)
            .and_then(|material| material.fill(&mut *key))
            .and_then(|()| RandomizedNonceKey::new(&AES_256_GCM_SIV, &*key));
        Ok(Self {
            cipher: cipher.map_err(|_| Unavailable)?,
            profile: tag(&index, b"profile"),
            index,
        })
    }

    // Drafts and queues have no message position. Bind each to its purpose, profile
    // and conversation so moving a sealed value to another row fails.
    fn auxiliary_binding(&self, purpose: &[u8], peer: &Tag) -> Aad<Vec<u8>> {
        let mut bytes = purpose.to_vec();
        bytes.extend_from_slice(&self.profile);
        bytes.extend_from_slice(peer);
        Aad::from(bytes)
    }

    pub(super) fn seal_draft(&self, peer: &Tag, text: &str) -> Result<Vec<u8>, ProtectionError> {
        self.seal_auxiliary(b"damson/draft/v1", peer, text.as_bytes())
    }

    pub(super) fn seal_auxiliary(
        &self,
        purpose: &[u8],
        peer: &Tag,
        data: &[u8],
    ) -> Result<Vec<u8>, ProtectionError> {
        let mut record = Zeroizing::new(vec![0; PREFIX]);
        record[0] = VERSION;
        record.extend_from_slice(data);
        let (nonce, tag) = self
            .cipher
            .seal_in_place_separate_tag(
                self.auxiliary_binding(purpose, peer),
                &mut record[PREFIX..],
            )
            .map_err(|_| Unavailable)?;
        record[1..PREFIX].copy_from_slice(nonce.as_ref());
        record.extend_from_slice(tag.as_ref());
        Ok(std::mem::take(&mut *record))
    }

    pub(super) fn association(&self, secret: &[u8; 32]) -> Tag {
        let mut binding = hmac::Context::with_key(&self.index);
        binding.update(b"damson/outbox/association/v1");
        binding.update(secret);
        binding
            .sign()
            .as_ref()
            .try_into()
            .expect("SHA256 tag length")
    }

    pub(super) fn open_draft(&self, peer: &Tag, sealed: &[u8]) -> Result<String, super::Error> {
        let bytes = self.open_auxiliary(b"damson/draft/v1", peer, sealed)?;
        std::str::from_utf8(&bytes)
            .map(str::to_owned)
            .map_err(|_| super::Error::DamagedRecord)
    }

    pub(super) fn authentication_size() -> usize {
        AES_256_GCM_SIV.tag_len()
    }

    pub(super) fn open_auxiliary(
        &self,
        purpose: &[u8],
        peer: &Tag,
        sealed: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, super::Error> {
        use super::Error::DamagedRecord;
        let overhead = PREFIX + AES_256_GCM_SIV.tag_len();
        if !(overhead + 1..=overhead + MAX_STORED_TEXT).contains(&sealed.len())
            || sealed[0] != VERSION
        {
            return Err(DamagedRecord);
        }
        let nonce =
            Nonce::try_assume_unique_for_key(&sealed[1..PREFIX]).map_err(|_| DamagedRecord)?;
        let mut bytes = Zeroizing::new(sealed[PREFIX..].to_vec());
        let len = self
            .cipher
            .open_in_place(nonce, self.auxiliary_binding(purpose, peer), &mut bytes)
            .map_err(|_| DamagedRecord)?
            .len();
        bytes.truncate(len);
        Ok(bytes)
    }

    fn binding(&self, position: i64) -> Result<Aad<[u8; 41]>, ProtectionError> {
        if position <= 0 {
            return Err(InvalidRecord);
        }
        let mut data = [0; 41];
        data[0] = VERSION;
        data[1..33].copy_from_slice(&self.profile);
        data[33..].copy_from_slice(&position.to_be_bytes());
        Ok(Aad::from(data))
    }
}

fn tag(key: &hmac::Key, input: &[u8]) -> Tag {
    let mut tag = [0; 32];
    tag.copy_from_slice(hmac::sign(key, input).as_ref());
    tag
}

fn text_key(direction: u8, peer: PeerId, message: u128) -> Result<Key, ProtectionError> {
    match direction {
        INCOMING => Ok(Key::Incoming(IncomingKey {
            sender: peer,
            message,
        })),
        OUTGOING => Ok(Key::Outgoing(MessageKey {
            recipient: peer,
            message,
        })),
        _ => Err(InvalidRecord),
    }
}

// Confirmation changes the encrypted state but never the lookup key.
fn identity(key: Key) -> [u8; HEADER] {
    let (direction, id) = match key {
        Key::Incoming(k) => (INCOMING, k.message),
        Key::Outgoing(k) => (OUTGOING, k.message),
    };
    let mut bytes = [0; HEADER];
    bytes[0] = direction;
    bytes[1..17].copy_from_slice(&key.peer().0.to_be_bytes());
    bytes[17..].copy_from_slice(&id.to_be_bytes());
    bytes
}

impl RecordProtection for EncryptedRecords {
    fn profile_tag(&self) -> Result<Tag, ProtectionError> {
        Ok(self.profile)
    }

    fn peer_tag(&self, peer: PeerId) -> Result<Tag, ProtectionError> {
        let mut data = [0; 17];
        data[1..].copy_from_slice(&peer.0.to_be_bytes());
        Ok(tag(&self.index, &data))
    }

    fn key_tag(&self, key: Key) -> Result<Tag, ProtectionError> {
        Ok(tag(&self.index, &identity(key)))
    }

    fn acknowledge(
        &self,
        key: MessageKey,
        position: i64,
        sealed: &[u8],
    ) -> Result<Option<Vec<u8>>, super::Error> {
        self.remove_queued(key, position, sealed)
    }

    fn seal(&self, position: i64, entry: &Entry) -> Result<Vec<u8>, ProtectionError> {
        let aad = self.binding(position)?;
        let mut header = identity(entry.key);
        let mut preview = None;
        let mut answers = None;
        let (size_prefix, body) = match &entry.content {
            Content::Text(text) => {
                if text.len() > MAX_STORED_TEXT || text.trim().is_empty() {
                    return Err(InvalidRecord);
                }
                if let Some(receipt) = entry.confirmation {
                    if entry.key != Key::Outgoing(receipt) {
                        return Err(InvalidRecord);
                    }
                    header[0] = CONFIRMED;
                }
                if let Some(earlier) = entry.answers {
                    if earlier.peer() != entry.key.peer() || earlier == entry.key {
                        return Err(InvalidRecord);
                    }
                    header[0] = match header[0] {
                        INCOMING => REPLY_RECEIVED,
                        OUTGOING => REPLY_SENT,
                        _ => REPLY_CONFIRMED,
                    };
                    let earlier = identity(earlier);
                    let mut prefix = [0; ANSWERS];
                    prefix[0] = earlier[0];
                    prefix[1..].copy_from_slice(&earlier[17..]);
                    answers = Some(prefix);
                }
                (None, text.as_bytes())
            }
            Content::File(file) => {
                if file.size > MAX_STORED_FILE
                    || entry.confirmation.is_some()
                    || entry.answers.is_some()
                {
                    return Err(InvalidRecord);
                }
                header[0] = match (entry.key, file.status) {
                    (Key::Incoming(_), FileStatus::Unconfirmed) => OFFER_RECEIVED,
                    (Key::Incoming(_), FileStatus::Complete) => FILE_SAVED,
                    (Key::Incoming(_), FileStatus::Retained { width, height }) => {
                        dimensions(width, height)?;
                        preview = Some((width, height));
                        FILE_RETAINED
                    }
                    (Key::Outgoing(_), FileStatus::Retained { .. }) => return Err(InvalidRecord),
                    (Key::Incoming(_), FileStatus::Stopped) => INCOMING_STOPPED,
                    (Key::Outgoing(_), FileStatus::Unconfirmed) => OFFER_SENT,
                    (Key::Outgoing(_), FileStatus::Complete) => FILE_CONFIRMED,
                    (Key::Outgoing(_), FileStatus::Stopped) => OUTGOING_STOPPED,
                };
                (Some(file.size.to_be_bytes()), file.name.as_str().as_bytes())
            }
        };
        let size = PREFIX
            + HEADER
            + if preview.is_some() { 8 } else { 0 }
            + answers.map_or(0, |a| a.len())
            + size_prefix.as_ref().map_or(0, |s| s.len())
            + body.len()
            + AES_256_GCM_SIV.tag_len();
        let mut record = Vec::with_capacity(size);
        record.push(VERSION);
        record.resize(PREFIX, 0);
        record.extend_from_slice(&header);
        if let Some(size) = size_prefix {
            record.extend_from_slice(&size);
        }
        if let Some((width, height)) = preview {
            record.extend_from_slice(&width.to_be_bytes());
            record.extend_from_slice(&height.to_be_bytes());
        }
        if let Some(answers) = answers {
            record.extend_from_slice(&answers);
        }
        record.extend_from_slice(body);
        let (nonce, tag) = self
            .cipher
            .seal_in_place_separate_tag(aad, &mut record[PREFIX..])
            .map_err(|_| Unavailable)?;
        record[1..PREFIX].copy_from_slice(nonce.as_ref());
        record.extend_from_slice(tag.as_ref());
        Ok(record)
    }

    fn open(&self, position: i64, sealed: &[u8]) -> Result<Entry, ProtectionError> {
        let overhead = PREFIX + HEADER + AES_256_GCM_SIV.tag_len();
        if !(overhead + 1..=overhead + ANSWERS + MAX_STORED_TEXT).contains(&sealed.len())
            || sealed[0] != VERSION
        {
            return Err(InvalidRecord);
        }
        let aad = self.binding(position)?;
        let nonce =
            Nonce::try_assume_unique_for_key(&sealed[1..PREFIX]).map_err(|_| InvalidRecord)?;
        let mut bytes = Zeroizing::new(sealed[PREFIX..].to_vec());
        let plaintext = self
            .cipher
            .open_in_place(nonce, aad, &mut bytes)
            .map_err(|_| InvalidRecord)?;
        decode(plaintext)
    }
}

fn decode(bytes: &[u8]) -> Result<Entry, ProtectionError> {
    let (header, body) = bytes.split_at_checked(HEADER).ok_or(InvalidRecord)?;
    let peer = PeerId(u128::from_be_bytes(
        header[1..17].try_into().map_err(|_| InvalidRecord)?,
    ));
    let message = u128::from_be_bytes(header[17..].try_into().map_err(|_| InvalidRecord)?);
    let (key, confirmation) = match header[0] {
        INCOMING | REPLY_RECEIVED | OFFER_RECEIVED | FILE_SAVED | FILE_RETAINED
        | INCOMING_STOPPED => (text_key(INCOMING, peer, message)?, None),
        OUTGOING | CONFIRMED | REPLY_SENT | REPLY_CONFIRMED | OFFER_SENT | FILE_CONFIRMED
        | OUTGOING_STOPPED => {
            let key = MessageKey {
                recipient: peer,
                message,
            };
            let confirmed = matches!(header[0], CONFIRMED | REPLY_CONFIRMED);
            (Key::Outgoing(key), confirmed.then_some(key))
        }
        _ => return Err(InvalidRecord),
    };
    let (answers, body) = match header[0] {
        REPLY_RECEIVED | REPLY_SENT | REPLY_CONFIRMED => {
            let (earlier, text) = body.split_at_checked(ANSWERS).ok_or(InvalidRecord)?;
            let message = earlier[1..].try_into().map_err(|_| InvalidRecord)?;
            let earlier = text_key(earlier[0], peer, u128::from_be_bytes(message))?;
            if earlier == key {
                return Err(InvalidRecord);
            }
            (Some(earlier), text)
        }
        _ => (None, body),
    };
    let content = match header[0] {
        OFFER_RECEIVED | FILE_SAVED | FILE_RETAINED | OFFER_SENT | FILE_CONFIRMED
        | INCOMING_STOPPED | OUTGOING_STOPPED => {
            let (length, name) = body.split_at_checked(8).ok_or(InvalidRecord)?;
            let size = u64::from_be_bytes(length.try_into().map_err(|_| InvalidRecord)?);
            if size > MAX_STORED_FILE {
                return Err(InvalidRecord);
            }
            let (status, name) = match header[0] {
                FILE_SAVED | FILE_CONFIRMED => (FileStatus::Complete, name),
                FILE_RETAINED => {
                    let (size, name) = name.split_at_checked(8).ok_or(InvalidRecord)?;
                    let width =
                        u32::from_be_bytes(size[..4].try_into().map_err(|_| InvalidRecord)?);
                    let height =
                        u32::from_be_bytes(size[4..].try_into().map_err(|_| InvalidRecord)?);
                    dimensions(width, height)?;
                    (FileStatus::Retained { width, height }, name)
                }
                INCOMING_STOPPED | OUTGOING_STOPPED => (FileStatus::Stopped, name),
                _ => (FileStatus::Unconfirmed, name),
            };
            let plain = std::str::from_utf8(name).map_err(|_| InvalidRecord)?;
            let name = FileName::new(plain).map_err(|_| InvalidRecord)?;
            Content::File(FileRecord { name, size, status })
        }
        _ => {
            let text = std::str::from_utf8(body).map_err(|_| InvalidRecord)?;
            if text.len() > MAX_STORED_TEXT || text.trim().is_empty() {
                return Err(InvalidRecord);
            }
            Content::Text(text.to_owned())
        }
    };
    Ok(Entry {
        key,
        content,
        answers,
        confirmation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_does_not_replace_record_validation() {
        let mut secret = [0; 32];
        aws_lc_rs::rand::fill(&mut secret).unwrap();
        let records = EncryptedRecords::new(&secret).unwrap();
        let invalid = |state: u8, text: &[u8]| {
            let mut payload = vec![0; HEADER];
            payload[0] = state;
            payload.extend_from_slice(text);
            let nonce = records
                .cipher
                .seal_in_place_append_tag(records.binding(1).unwrap(), &mut payload)
                .unwrap();
            let mut record = vec![VERSION];
            record.extend_from_slice(nonce.as_ref());
            record.extend_from_slice(&payload);
            assert!(matches!(records.open(1, &record), Err(InvalidRecord)));
        };
        invalid(0, b"text");
        invalid(OUTGOING_STOPPED + 1, b"text");
        invalid(REPLY_CONFIRMED + 1, b"text");
        invalid(OFFER_RECEIVED, b"text");
        invalid(OFFER_SENT, &0u64.to_be_bytes());
        invalid(FILE_CONFIRMED, b"\x00\x00\x00\x00\x00\x00\x00\x01../a");
        invalid(FILE_SAVED, b"\xff\xff\xff\xff\xff\xff\xff\xffx");
        invalid(INCOMING, &[0xff]);
        invalid(OUTGOING, b" \n");
        invalid(CONFIRMED, b"");
        invalid(INCOMING, &vec![b'a'; MAX_STORED_TEXT + 1]);
        let reply = |direction: u8, message: u128, text: &[u8]| {
            [&[direction][..], &message.to_be_bytes(), text].concat()
        };
        for state in [REPLY_RECEIVED, REPLY_SENT, REPLY_CONFIRMED] {
            invalid(state, &[INCOMING; ANSWERS - 1]);
            invalid(state, &reply(INCOMING, 1, b""));
            invalid(state, &reply(CONFIRMED, 1, b"text"));
            invalid(state, &reply(OUTGOING, 1, &vec![b'a'; MAX_STORED_TEXT + 1]));
        }
        // The payload above has the ID zero, so these answer themselves.
        invalid(REPLY_RECEIVED, &reply(INCOMING, 0, b"text"));
        invalid(REPLY_SENT, &reply(OUTGOING, 0, b"text"));
    }
}
