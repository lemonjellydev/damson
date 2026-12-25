//! One protected draft per conversation. A draft does not create a
//! message position and is never part of a history page or search.
use super::{
    EncryptedRecords, Error, MAX_STORED_TEXT, RecordProtection, SqliteHistory, add_drafts,
    drafts_ready,
};
use crate::PeerId;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

impl SqliteHistory<EncryptedRecords> {
    pub fn draft(&self, peer: PeerId) -> Result<Option<String>, Error> {
        if !drafts_ready(&self.db)? {
            return Ok(None);
        }
        let tag = self.protection.peer_tag(peer)?;
        let value: Option<Vec<u8>> = self
            .db
            .query_row("SELECT sealed FROM drafts WHERE peer=?1", [tag], |row| {
                row.get(0)
            })
            .optional()?;
        value
            .map(|sealed| self.protection.open_draft(&tag, &sealed))
            .transpose()
    }

    /// Empty text deletes this draft. Preserve spaces and newlines exactly.
    pub fn save_draft(&mut self, peer: PeerId, text: &str) -> Result<(), Error> {
        if text.len() > MAX_STORED_TEXT {
            return Err(Error::InvalidText);
        }
        let tag = self.protection.peer_tag(peer)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !drafts_ready(&tx)? {
            if text.is_empty() {
                return Ok(());
            }
            add_drafts(&tx)?;
        }
        if text.is_empty() {
            tx.execute("DELETE FROM drafts WHERE peer=?1", [tag])?;
        } else {
            let sealed = self.protection.seal_draft(&tag, text)?;
            if tx.execute(
                "INSERT INTO drafts(peer,sealed) VALUES(?1,?2)
                 ON CONFLICT(peer) DO UPDATE SET sealed=excluded.sealed",
                params![tag, sealed],
            )? != 1
            {
                return Err(Error::InvalidStore);
            }
        }
        tx.commit()?;
        Ok(())
    }
}
