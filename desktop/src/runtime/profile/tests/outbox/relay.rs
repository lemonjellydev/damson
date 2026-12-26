use super::*;
use damson_transport::{RelayStream, SavedPeer, pairing::RelayRoute};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const ROUTE: RelayRoute = RelayRoute {
    number: 1,
    endpoint: [3; 32],
};

// Hold writes only after the handshake. Normal close forwards the buffered
// records, so dropping a session without interrupting it is observable.
struct Relay {
    socket: TcpStream,
    stalled: Arc<AtomicBool>,
    held: Arc<Mutex<Option<Vec<u8>>>>,
}

impl Relay {
    fn new(socket: TcpStream) -> Self {
        Self {
            socket,
            stalled: Default::default(),
            held: Default::default(),
        }
    }
}

impl RelayStream for Relay {
    fn route(&self) -> RelayRoute {
        ROUTE
    }
    fn read_until(&mut self, data: &mut [u8], deadline: Instant) -> io::Result<usize> {
        self.socket
            .set_read_timeout(Some(deadline - Instant::now()))?;
        self.socket.read(data)
    }
    fn write_until(&mut self, data: &[u8], deadline: Instant) -> io::Result<usize> {
        if self.stalled.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if let Some(held) = self.held.lock().unwrap().as_mut() {
            held.extend_from_slice(data);
            return Ok(data.len());
        }
        self.socket
            .set_write_timeout(Some(deadline - Instant::now()))?;
        self.socket.write(data)
    }
    fn readable(&mut self, deadline: Option<Instant>) -> io::Result<bool> {
        if let Some(end) = deadline {
            self.socket.set_read_timeout(Some(end - Instant::now()))?;
        } else {
            self.socket.set_nonblocking(true)?;
        }
        let result = self.socket.peek(&mut [0]);
        self.socket.set_nonblocking(false)?;
        match result {
            Ok(_) => Ok(true),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
    fn interrupt(&self) -> Box<dyn FnOnce() + Send> {
        let held = self.held.clone();
        let socket = self.socket.try_clone().unwrap();
        Box::new(move || {
            held.lock().unwrap().take();
            let _ = socket.shutdown(std::net::Shutdown::Both);
        })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if let Some(bytes) = self.held.lock().unwrap().take() {
            self.socket
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            self.socket.write_all(&bytes).unwrap();
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Traffic {
    Text,
    RecentReceipt,
    Ringing,
}

fn held_send(command: Ask, traffic: Traffic) {
    let retry = command == Ask::GoOffline;
    let drain = retry && traffic != Traffic::Text;
    let (pair, book, _rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "pending"));
    let key = worker.talks[0].queued[0];
    let route = worker.profile.friend(ChatId(0)).route.clone();
    let me = &worker.profile.identity;
    let saved = SavedPeer {
        peer: key.recipient,
        public_key: pair.remote.public_key(),
        rendezvous: &route,
    };
    let remote = SavedPeer {
        peer: PeerId(7),
        public_key: me.public_key(),
        rendezvous: &route,
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = Relay::new(
        TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
            .unwrap(),
    );
    let server = Relay::new(listener.accept().unwrap().0);
    let held = client.held.clone();
    let stalled = client.stalled.clone();
    let (own, mut other) = std::thread::scope(|s| {
        let job =
            s.spawn(|| Session::reconnect_relayed(client, ROUTE, Role::Client, me, saved, until()));
        let peer =
            Session::reconnect_relayed(server, ROUTE, Role::Server, &pair.remote, remote, until());
        (job.join().unwrap().unwrap(), peer.unwrap())
    });
    worker.talks[0].session = Some(own);
    worker.online = true;
    *held.lock().unwrap() = Some(Vec::new());
    let mut history = Store::create(
        &pair.root.join("other"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let mut outgoing = None;
    if traffic != Traffic::Text {
        outgoing = Some(
            other
                .send("incoming".into(), until(), &mut history)
                .unwrap(),
        );
        let limit = until();
        while !worker.receive(0) {
            assert!(Instant::now() < limit);
        }
        assert!(!held.lock().unwrap().as_ref().unwrap().is_empty());
    }
    if traffic == Traffic::Ringing {
        other.ring(until()).unwrap();
        let limit = until();
        while worker.media.is_none() {
            assert!(Instant::now() < limit);
            worker.receive(0);
        }
    }
    let before = held.lock().unwrap().as_ref().unwrap().len();
    assert!(worker.dispatch(0));
    assert_eq!(worker.talks[0].sending, Some(key));
    assert!(held.lock().unwrap().as_ref().unwrap().len() > before);
    // A hang-up would time out and start draining the recent receipt.
    stalled.store(traffic == Traffic::Ringing, Ordering::SeqCst);
    worker.out.audio.stop_if_needed(&command);
    worker.command(command);
    assert!(worker.media.is_none() && worker.talks[0].session.is_none());
    drop(worker);

    let received = other.next_event(until(), &mut history);
    if matches!(received, Ok(Event::Delivered(_))) {
        // Receipt and text travel on one stream. The sender has already
        // closed it, so the return receipt for the text may fail.
        let _ = other.next_event(until(), &mut history);
    }
    let incoming = history
        .find(Key::Incoming(damson_core::IncomingKey {
            sender: PeerId(7),
            message: key.message,
        }))
        .unwrap();
    let unresolved = other.finish().collect::<Vec<_>>();
    let worker = pair.open(None);
    let queued = worker
        .profile
        .history
        .pending(key.recipient, &route)
        .unwrap();
    let row = worker
        .profile
        .history
        .find(Key::Outgoing(key))
        .unwrap()
        .unwrap();
    drop(worker);
    drop(history);
    fs::remove_dir_all(pair.root).unwrap();
    assert_eq!(incoming.is_some(), drain, "held text reached the recipient");
    if drain {
        assert!(matches!(received, Ok(Event::Delivered(id)) if Some(id) == outgoing));
        assert!(unresolved.is_empty());
    } else {
        assert!(matches!(
            received,
            Err(damson_transport::ReceiveError::Closed(_))
        ));
        assert_eq!(unresolved, outgoing.into_iter().collect::<Vec<_>>());
    }
    assert_eq!(row.confirmation, None);
    assert_eq!(queued, if retry { vec![key] } else { vec![] });
}

#[test]
fn offline_preserves_a_held_send_for_retry() {
    held_send(Ask::GoOffline, Traffic::Text);
    held_send(Ask::GoOffline, Traffic::RecentReceipt);
}

fn revoke(change: Management) {
    for traffic in [Traffic::Text, Traffic::RecentReceipt, Traffic::Ringing] {
        held_send(
            Ask::Manage {
                chat: ChatId(0),
                ticket: Ticket(2),
                change: change.clone(),
            },
            traffic,
        );
    }
}

#[test]
fn block_cancels_a_held_send() {
    revoke(Management::Block);
}

#[test]
fn remove_cancels_a_held_send() {
    revoke(Management::Remove);
}
