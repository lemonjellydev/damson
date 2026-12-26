//! Reconciles draft edits with pending sends. The worker uses the result
//! of the local message write to decide whether to retain the submitted
//! span when persisting a subsequent edit.
use super::{Worker, delivery::problem};
use crate::link::{ChatId, Problem, Sending, Tell, Ticket};
use damson_core::MAX_TEXT_BYTES;
use zeroize::Zeroizing;

pub(super) struct Pending {
    ticket: Ticket,
    text: Zeroizing<String>,
    rest: Zeroizing<String>,
}

impl Worker<'_> {
    pub(super) fn load_draft(&self, chat: ChatId) {
        let peer = self.profile.friend(chat).peer;
        match self.profile.history.draft(peer) {
            Ok(Some(text)) => self.out.emit(Tell::Draft { chat, text }),
            Ok(None) => {}
            Err(e) => self.out.emit(Tell::DraftUnavailable {
                chat,
                why: problem(e),
            }),
        }
    }

    pub(super) fn keep_draft(
        &mut self,
        chat: ChatId,
        ticket: Ticket,
        text: String,
        sending: Option<Sending>,
    ) {
        let talk = &mut self.talks[chat.0 as usize];
        let text = Zeroizing::new(text);
        // Keep only the newest edit, even when quitting during reconciliation.
        if let Some(check) = talk.checking.as_mut() {
            if let Some(old) = check.draft.take() {
                self.out.emit(Tell::DraftKept {
                    chat,
                    ticket: old.ticket,
                    result: Err(Problem::StorageBusy),
                });
            }
            if let Some(s) = &sending
                && check.ticket == s.ticket
            {
                check.draft = Some(Pending {
                    ticket,
                    text,
                    rest: Zeroizing::new(s.rest.clone()),
                });
                return;
            }
        }
        let keep = match sending {
            Some(s) if talk.saved == Some(s.ticket) => Zeroizing::new(s.rest),
            _ => text,
        };
        self.store_draft(chat, ticket, &keep);
    }

    pub(super) fn settle_draft(&mut self, chat: ChatId, draft: Option<Pending>, saved: bool) {
        if let Some(draft) = draft {
            self.store_draft(
                chat,
                draft.ticket,
                if saved { &draft.rest } else { &draft.text },
            );
        }
    }

    fn store_draft(&mut self, chat: ChatId, ticket: Ticket, text: &str) {
        let peer = self.profile.friend(chat).peer;
        let result = if text.len() > MAX_TEXT_BYTES {
            Err(Problem::TooLong)
        } else {
            self.profile.history.save_draft(peer, text).map_err(problem)
        };
        self.out.emit(Tell::DraftKept {
            chat,
            ticket,
            result,
        });
    }

    pub(super) fn finish_drafts(&mut self) {
        for i in 0..self.talks.len() {
            if self.talks[i]
                .checking
                .as_ref()
                .is_none_or(|check| check.draft.is_none())
            {
                continue;
            }
            let chat = ChatId(i as u64);
            self.recheck_send(chat);
            // If the commit outcome is still unknown, keep the full draft.
            // Restoring a duplicate is preferable to discarding unsent edits.
            if let Some(check) = self.talks[i].checking.take() {
                self.settle_draft(chat, check.draft, false);
            }
        }
    }
}
