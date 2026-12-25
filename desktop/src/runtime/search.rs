//! Search decrypted pages locally without building a plaintext index.
use super::{Talk, Worker, delivery, profile::Store};
use crate::link::{ChatId, MAX_QUERY_CHARS, Problem, Row, RowId, Tell, Ticket};
use damson_core::{
    PeerId,
    sqlite::{Cursor, OrderedPage},
};
use zeroize::Zeroizing;

const MAX_MATCHES: usize = 50;

pub(super) struct Search {
    chat: ChatId,
    ticket: Ticket,
    query: Zeroizing<String>,
    before: Option<Cursor>,
    incomplete: bool,
    rows: Vec<Row>,
}

impl Search {
    fn new(chat: ChatId, ticket: Ticket, text: &str) -> Result<Option<Self>, Problem> {
        if text.len() > MAX_QUERY_CHARS * 4 || text.chars().count() > MAX_QUERY_CHARS {
            return Err(Problem::TooLong);
        }
        let text = text.trim();
        Ok((!text.is_empty()).then(|| Self {
            chat,
            ticket,
            query: Zeroizing::new(text.to_lowercase()),
            before: None,
            incomplete: false,
            rows: Vec::new(),
        }))
    }

    // One page per worker turn, so cancellation and network events get
    // serviced between pages. Stop at the first result beyond the limit.
    fn page(&mut self, store: &Store, peer: PeerId, talk: &Talk) -> Result<Option<bool>, Problem> {
        let page = store
            .ordered_page(peer, self.before.as_ref())
            .map_err(delivery::problem)?;
        Ok(self.collect(page, talk))
    }

    fn collect(&mut self, page: OrderedPage, talk: &Talk) -> Option<bool> {
        for (pos, entry) in page.rows.into_iter().rev() {
            let Ok(entry) = entry else {
                self.incomplete = true;
                continue;
            };
            if entry
                .text()
                .and_then(|text| crate::link::match_start(text, &self.query))
                .is_none()
            {
                continue;
            }
            if self.rows.len() == MAX_MATCHES {
                return Some(true);
            }
            let sending = talk.sending.contains(&entry.key);
            self.rows.push(Row {
                id: RowId(pos),
                at: None,
                body: delivery::body(entry, sending),
            });
        }
        self.before = page.older;
        self.before.is_none().then_some(false)
    }
}

impl Worker<'_> {
    pub(super) fn start_search(&mut self, chat: ChatId, ticket: Ticket, text: String) {
        self.search = match Search::new(chat, ticket, &Zeroizing::new(text)) {
            Ok(search) => search,
            Err(why) => {
                self.out.emit(Tell::NotSearched { chat, ticket, why });
                None
            }
        };
    }

    pub(super) fn advance_search(&mut self) -> bool {
        let Some(mut search) = self.search.take() else {
            return false;
        };
        let (chat, ticket) = (search.chat, search.ticket);
        let peer = self.profile.friend(chat).peer;
        match search.page(&self.profile.history, peer, &self.talks[chat.0 as usize]) {
            Ok(None) => self.search = Some(search),
            Ok(Some(more)) => self.out.emit(Tell::Found {
                chat,
                ticket,
                rows: search.rows,
                more,
                incomplete: search.incomplete,
            }),
            Err(why) => self.out.emit(Tell::NotSearched { chat, ticket, why }),
        }
        self.search.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        link::Body,
        runtime::vault::{hex, random},
    };
    use damson_core::{IncomingKey, MessageKey, history::History, sqlite::EncryptedRecords};

    fn query(text: &str) -> Search {
        Search::new(ChatId(0), Ticket(1), text).unwrap().unwrap()
    }

    #[test]
    fn unreadable_rows_leave_a_gap_without_hiding_older_matches() {
        use damson_core::history::{Entry, Key, Unreadable};
        let row = || Entry {
            key: Key::Incoming(IncomingKey {
                sender: PeerId(3),
                message: 4,
            }),
            content: damson_core::history::Content::Text("Visible".into()),
            confirmation: None,
        };
        for (text, count) in [("visible", 1), ("absent", 0)] {
            let mut search = query(text);
            let page = OrderedPage {
                rows: vec![(3, Ok(row())), (4, Err(Unreadable))],
                older: None,
            };
            assert_eq!(search.collect(page, &Talk::new()), Some(false));
            assert_eq!(search.rows.len(), count);
            assert!(search.incomplete);
        }
    }

    #[test]
    fn search_offsets_refer_to_the_original_text() {
        use crate::link::match_start;
        assert_eq!(match_start("İ 叔Hello", "hello"), Some(3));
        assert_eq!(match_start("Test", "st"), Some(2));
        assert_eq!(match_start("ΟΣ", "ος"), Some(0));
        assert_eq!(match_start("hidden", ""), None);
    }

    #[test]
    fn search_limits_are_in_characters_and_blank_text_cancels() {
        let new = |text: &str| Search::new(ChatId(0), Ticket(1), text);
        assert!(new("  \t\n").unwrap().is_none());
        assert!(new(&"中".repeat(256)).unwrap().is_some());
        assert!(matches!(new(&"中".repeat(257)), Err(Problem::TooLong)));
    }

    #[test]
    fn search_uses_its_own_cursor_and_only_the_selected_friend() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(hex(&random::<16>().unwrap()));
        let mut store =
            Store::create(&dir, EncryptedRecords::new(&random().unwrap()).unwrap()).unwrap();
        let peer = PeerId(2);
        let talk = Talk::new();
        let key = MessageKey {
            recipient: peer,
            message: 1,
        };
        assert!(store.insert_outgoing(key, "Résumé").unwrap());
        store.save_confirmation(key).unwrap();
        let other = IncomingKey {
            sender: PeerId(7),
            message: 1,
        };
        store.insert_incoming(other, "Résumé").unwrap();
        for message in 1..=50 {
            store
                .insert_incoming(
                    IncomingKey {
                        sender: peer,
                        message,
                    },
                    "summer",
                )
                .unwrap();
        }
        let mut first = query(" RÉSUMÉ  ");
        assert_eq!(first.page(&store, peer, &talk), Ok(None));
        assert!(first.rows.is_empty());
        // New arrivals belong to a fresh search.
        store
            .insert_incoming(
                IncomingKey {
                    sender: peer,
                    message: 51,
                },
                "Résumé",
            )
            .unwrap();
        assert_eq!(first.page(&store, peer, &talk), Ok(Some(false)));
        assert_eq!(first.rows.len(), 1);
        assert_eq!(first.rows[0].id, RowId(1));
        assert!(
            matches!(&first.rows[0].body,Body::Mine(s,crate::link::Delivery::Delivered) if s=="Résumé")
        );
        let mut exact = query("Summer");
        assert_eq!(exact.page(&store, peer, &talk), Ok(None));
        assert_eq!(exact.page(&store, peer, &talk), Ok(Some(false)));
        assert_eq!(exact.rows.len(), 50);
        assert!(exact.rows.windows(2).all(|p| p[0].id > p[1].id));
        let mut many = query("m");
        assert_eq!(many.page(&store, peer, &talk), Ok(None));
        assert_eq!(many.page(&store, peer, &talk), Ok(Some(true)));
        assert_eq!(many.rows.len(), 50);
        assert_eq!(many.rows[0].id, RowId(53));
        assert!(talk.older.is_none() && !talk.paged && talk.unread.is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
