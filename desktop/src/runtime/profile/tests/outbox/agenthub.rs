use super::*;
use crate::link::{
    AgentAction::*,
    AgentCommand::*,
    AgentEvent,
    AgentPermission::{Always, Ask as Each},
    AgentState,
};
use crate::runtime::agenthub::ipc::{TOOLS, read_packet, serve, write_packet};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, DuplexStream};

struct Hub {
    client: DuplexStream,
    queue: Receiver<Ask>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Hub {
    async fn start() -> Self {
        let (mut client, stream) = tokio::io::duplex(8192);
        let (tx, queue) = sync_channel(2);
        let server = tokio::spawn(serve(stream, tx, Default::default()));
        client.write_u8(TOOLS).await.unwrap();
        Self {
            client,
            queue,
            server,
        }
    }

    async fn submit(&mut self, w: &mut Worker<'_>, params: Value) {
        self.client.write_u8(TOOLS).await.unwrap();
        write_packet(&mut self.client, &params).await.unwrap();
        w.command(self.queue.recv_timeout(Duration::from_secs(3)).unwrap());
    }

    async fn reply(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(3), read_packet(&mut self.client))
            .await
            .unwrap()
            .unwrap()
    }

    async fn link(&mut self, w: &mut Worker<'_>, events: &Receiver<Tell>) -> u64 {
        self.submit(w, json!({"name":"link"})).await;
        let s = state(events);
        assert!(!s.connected && s.grants.is_empty() && !s.code.is_empty());
        assert!(
            self.reply().await["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&s.code)
        );
        w.command(Ask::Agent(Connect { session: s.session }));
        let next = state(events);
        assert!(next.connected && next.grants.is_empty() && next.code.is_empty());
        next.session
    }

    async fn close(mut self) {
        self.client.shutdown().await.unwrap();
        let _ = self.server.await.unwrap();
    }
}

fn state(rx: &Receiver<Tell>) -> AgentState {
    rx.try_iter()
        .filter_map(|e| match e {
            Tell::Agent(AgentEvent::State(s)) => Some(s),
            _ => None,
        })
        .last()
        .unwrap()
}

fn run(body: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(12), body)
                .await
                .unwrap()
        });
}

const CHAT: ChatId = ChatId(0);

#[test]
fn agent_send_preserves_human_draft_and_reopens_unconfirmed() {
    run(async {
        let (pair, book, events) = Profiles::new();
        let mut w = pair.open(Some(book));
        let peer = w.profile.friend(CHAT).peer;
        let route = w.profile.friend(CHAT).route.clone();
        let mut hub = Hub::start().await;
        let session = hub.link(&mut w, &events).await;
        w.command(Ask::Agent(Set {
            session,
            chat: CHAT,
            action: Send,
            permission: Each,
        }));
        let handle = state(&events).grants.remove(0).handle;
        let msg = json!({"name":"send","arguments":{"chat":handle,"text":"meeting at noon"}});
        hub.submit(&mut w, msg).await;
        let prompt = state(&events).pending.unwrap();
        assert_eq!(prompt.action, Send);
        assert!(prompt.text == "meeting at noon");
        assert!(w.profile.history.pending(peer, &route).unwrap().is_empty());
        w.command(Ask::KeepDraft {
            chat: CHAT,
            ticket: Ticket(1),
            text: "my draft".into(),
            sending: None,
        });
        w.command(Ask::Agent(Answer {
            session,
            request: prompt.request,
            allow: true,
        }));
        let response = hub.reply().await;
        assert!(
            response["isError"] == false
                && response["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("unconfirmed")
        );
        w.command(Ask::Agent(Answer {
            session,
            request: prompt.request,
            allow: true,
        }));
        hub.close().await;
        drop(w);
        let mut w = pair.open(None);
        assert!(w.profile.history.draft(peer).unwrap().as_deref() == Some("my draft"));
        let keys = w.profile.history.pending(peer, &route).unwrap();
        assert_eq!(keys.len(), 1);
        let entry = w
            .profile
            .history
            .locate(Key::Outgoing(keys[0]))
            .unwrap()
            .unwrap()
            .1;
        assert!(entry.text() == Some("meeting at noon") && entry.confirmation.is_none());

        // After restart the other end needs only the ordinary messaging protocol.
        let mut store = Store::create(
            &pair.root.join("other"),
            EncryptedRecords::new(&random().unwrap()).unwrap(),
        )
        .unwrap();
        let mut other = pair.connect(&mut w);
        w.poll();
        assert_eq!(w.talks[0].sending, Some(keys[0]));
        assert!(matches!(
            other.next_event(until(), &mut store).unwrap(),
            Event::Received { key, is_new: true } if key.message == keys[0].message
        ));
        let limit = until();
        while w.talks[0].sending.is_some() {
            w.poll();
            assert!(Instant::now() < limit);
            std::thread::yield_now();
        }
        let rows = store.page(PeerId(7), None).unwrap().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].as_ref().unwrap().text(), Some("meeting at noon"));
        let sent = w
            .profile
            .history
            .find(Key::Outgoing(keys[0]))
            .unwrap()
            .unwrap();
        assert_eq!(sent.confirmation, Some(keys[0]));
        assert!(w.profile.history.pending(peer, &route).unwrap().is_empty());
        assert!(w.profile.history.draft(peer).unwrap().as_deref() == Some("my draft"));
        drop(other);
        drop(store);
        drop(w);
        fs::remove_dir_all(pair.root).unwrap();
    });
}

#[test]
fn read_consent_is_bound_to_the_row_and_connection() {
    run(async {
        let (pair, book, events) = Profiles::new();
        let mut w = pair.open(Some(book));
        let peer = w.profile.friend(CHAT).peer;
        let mut hub = Hub::start().await;
        let session = hub.link(&mut w, &events).await;
        w.command(Ask::Agent(Set {
            session,
            chat: CHAT,
            action: Read,
            permission: Each,
        }));
        let handle = state(&events).grants.remove(0).handle;
        let read = json!({"name":"read","arguments":{"chat":handle}});
        let incoming = |message| damson_core::IncomingKey {
            sender: peer,
            message,
        };
        w.profile
            .history
            .insert_incoming(incoming(1), "first")
            .unwrap();
        let mut other = Hub::start().await;
        other.submit(&mut w, read.clone()).await;
        assert!(other.reply().await["isError"] == true);
        other.close().await;
        hub.submit(&mut w, read.clone()).await;
        let prompt = state(&events).pending.unwrap();
        assert!(prompt.text == "first");
        w.profile
            .history
            .insert_incoming(incoming(2), "second")
            .unwrap();
        w.command(Ask::Agent(Answer {
            session,
            request: prompt.request,
            allow: true,
        }));
        assert!(hub.reply().await["content"][0]["text"] == "first");
        w.command(Ask::Agent(Set {
            session,
            chat: CHAT,
            action: Read,
            permission: Always,
        }));
        hub.submit(&mut w, read.clone()).await;
        assert!(hub.reply().await["content"][0]["text"] == "second");
        hub.submit(
            &mut w,
            json!({"name":"send","arguments":{"chat":handle,"text":"unapproved"}}),
        )
        .await;
        assert!(hub.reply().await["isError"] == true);
        w.command(Ask::Agent(Disconnect { session }));
        hub.submit(&mut w, read).await;
        assert!(hub.reply().await["isError"] == true);
        let s = state(&events);
        assert!(s.session == 0 && s.grants.is_empty());
        hub.close().await;
        drop(w);
        fs::remove_dir_all(pair.root).unwrap();
    });
}

#[test]
fn revoked_send_rolls_back_history_and_outbox_together() {
    let (pair, book, _events) = Profiles::new();
    let mut w = pair.open(Some(book));
    let peer = w.profile.friend(CHAT).peer;
    let route = w.profile.friend(CHAT).route.clone();
    let key = damson_core::MessageKey {
        recipient: peer,
        message: 44,
    };
    w.profile.history.save_draft(peer, "owner").unwrap();
    let mut checked = false;
    assert!(
        w.profile
            .history
            .enqueue_if_authorized(key, "pending", &route, || {
                checked = true;
                false
            })
            .is_err()
    );
    assert!(checked);
    drop(w);
    let w = pair.open(None);
    assert!(w.profile.history.draft(peer).unwrap().as_deref() == Some("owner"));
    assert!(w.profile.history.pending(peer, &route).unwrap().is_empty());
    assert!(
        w.profile
            .history
            .locate(Key::Outgoing(key))
            .unwrap()
            .is_none()
    );
    drop(w);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn suggestion_never_replaces_the_composer_or_authorizes_send() {
    run(async {
        let (pair, book, events) = Profiles::new();
        let mut w = pair.open(Some(book));
        let peer = w.profile.friend(CHAT).peer;
        let route = w.profile.friend(CHAT).route.clone();
        w.profile.history.save_draft(peer, "owner").unwrap();
        let mut hub = Hub::start().await;
        let session = hub.link(&mut w, &events).await;
        w.command(Ask::Agent(Set {
            session,
            chat: CHAT,
            action: Draft,
            permission: Always,
        }));
        let handle = state(&events).grants.remove(0).handle;
        hub.submit(
            &mut w,
            json!({"name":"draft","arguments":{"chat":handle,"text":"suggestion"}}),
        )
        .await;
        assert!(hub.reply().await["isError"] == false);
        assert!(events.try_iter().any(
            |e| matches!(e, Tell::Agent(AgentEvent::Draft{chat:CHAT,text}) if text=="suggestion")
        ));
        hub.submit(
            &mut w,
            json!({"name":"send","arguments":{"chat":handle,"text":"suggestion"}}),
        )
        .await;
        assert!(hub.reply().await["isError"] == true);
        assert!(w.profile.history.draft(peer).unwrap().as_deref() == Some("owner"));
        assert!(w.profile.history.pending(peer, &route).unwrap().is_empty());
        hub.close().await;
        w.expire_access();
        assert_eq!(state(&events).session, 0);
        drop(w);
        fs::remove_dir_all(pair.root).unwrap();
    });
}

#[test]
fn block_or_permission_change_withdraws_an_unanswered_request() {
    run(async {
        for block in [false, true] {
            let (pair, book, events) = Profiles::new();
            let mut w = pair.open(Some(book));
            let peer = w.profile.friend(CHAT).peer;
            let mut hub = Hub::start().await;
            let session = hub.link(&mut w, &events).await;
            w.command(Ask::Agent(Set {
                session,
                chat: CHAT,
                action: Send,
                permission: Each,
            }));
            let handle = state(&events).grants.remove(0).handle;
            hub.submit(
                &mut w,
                json!({"name":"send","arguments":{"chat":handle,"text":"withdrawn"}}),
            )
            .await;
            let prompt = state(&events).pending.unwrap();
            if block {
                w.command(Ask::Manage {
                    chat: CHAT,
                    ticket: Ticket(1),
                    change: Management::Block,
                });
            } else {
                w.command(Ask::Agent(Set {
                    session,
                    chat: CHAT,
                    action: Send,
                    permission: crate::link::AgentPermission::Never,
                }));
            }
            w.command(Ask::Agent(Answer {
                session,
                request: prompt.request,
                allow: true,
            }));
            assert!(hub.reply().await["isError"] == true);
            let s = state(&events);
            assert!(s.pending.is_none() && s.grants.is_empty());
            assert!(
                w.profile
                    .history
                    .ordered_page(peer, None)
                    .unwrap()
                    .rows
                    .is_empty()
            );
            hub.close().await;
            drop(w);
            fs::remove_dir_all(pair.root).unwrap();
        }
    });
}

#[test]
fn automatic_send_budget_requires_consent_for_the_next_text() {
    run(async {
        let (pair, book, events) = Profiles::new();
        let mut w = pair.open(Some(book));
        let peer = w.profile.friend(CHAT).peer;
        let route = w.profile.friend(CHAT).route.clone();
        let mut hub = Hub::start().await;
        let session = hub.link(&mut w, &events).await;
        w.command(Ask::Agent(Set {
            session,
            chat: CHAT,
            action: Send,
            permission: Always,
        }));
        let handle = state(&events).grants.remove(0).handle;
        for i in 1..=6 {
            hub.submit(
                &mut w,
                json!({"name":"send","arguments":{"chat":handle,"text":format!("message {i}")}}),
            )
            .await;
            if i < 6 {
                assert!(hub.reply().await["isError"] == false);
            } else {
                let s = state(&events);
                let g = &s.grants[0];
                assert!(g.limited && g.send == Each && g.sends == 5);
                let request = s.pending.unwrap().request;
                hub.close().await;
                w.command(Ask::Agent(Answer {
                    session,
                    request,
                    allow: true,
                }));
                break;
            }
        }
        assert_eq!(w.profile.history.pending(peer, &route).unwrap().len(), 5);
        drop(w);
        fs::remove_dir_all(pair.root).unwrap();
    });
}
