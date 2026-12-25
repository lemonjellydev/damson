//! File transfers share the conversation order and reservations with texts.
//! Neither packet sequence numbers nor paths are durable file identities.

use super::{EncryptedRecords, Error, SqliteHistory, lookup, seal};
use crate::file::{FileName, MAX_FILE_BYTES};
use crate::history::{Content, Entry, FileRecord, FileStatus, Key};
use rusqlite::{TransactionBehavior, params};

impl SqliteHistory<EncryptedRecords> {
    /// Use a fresh local key for each send or accepted offer. Never reuse the wire ID.
    /// A collision cannot authorize any send or export.
    pub fn insert_file(&mut self, key: Key, name: FileName, size: u64) -> Result<bool, Error> {
        if size > MAX_FILE_BYTES {
            return Err(Error::InvalidEntry);
        }
        let prior = self.insert_entry(Entry {
            key,
            content: Content::File(FileRecord {
                name,
                size,
                status: FileStatus::Unconfirmed,
            }),
            confirmation: None,
        })?;
        Ok(prior.is_none())
    }

    /// Incoming files require successful publication. Outgoing files require
    /// the authenticated Saved event on the original connection.
    /// Match the exact local key, offered name and size before updating.
    pub fn complete_file(&mut self, key: Key, name: &FileName, size: u64) -> Result<(), Error> {
        self.finish_file(key, name, size, FileStatus::Complete)
    }

    /// Use only for a definite stop, never for a missing final receipt.
    pub fn stop_file(&mut self, key: Key, name: &FileName, size: u64) -> Result<(), Error> {
        self.finish_file(key, name, size, FileStatus::Stopped)
    }

    fn finish_file(
        &mut self,
        key: Key,
        name: &FileName,
        size: u64,
        outcome: FileStatus,
    ) -> Result<(), Error> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (position, mut entry) =
            lookup(&tx, &self.protection, key)?.ok_or(Error::InvalidEntry)?;
        let Content::File(file) = &mut entry.content else {
            return Err(Error::MismatchedReceipt);
        };
        if file.name != *name || file.size != size {
            return Err(Error::MismatchedReceipt);
        }
        if file.status != outcome {
            if file.status != FileStatus::Unconfirmed {
                return Err(Error::MismatchedReceipt);
            }
            file.status = outcome;
            let sealed = seal(&self.protection, position, &entry)?;
            if tx.execute(
                "UPDATE messages SET sealed=?1 WHERE position=?2",
                params![sealed, position],
            )? != 1
            {
                return Err(Error::InvalidStore);
            }
        }
        tx.commit()?;
        Ok(())
    }
}
