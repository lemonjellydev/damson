use damson_core::Delivery::{Delivered, Sending, Unconfirmed};
use damson_core::{
    IncomingKey, InsertRecovery, MAX_TEXT_BYTES, MessageError, MessageKey, Outgoing, PeerId,
    Received, receive, reconcile_insert,
};
use std::collections::HashSet;

const A: PeerId = PeerId(10);
const B: PeerId = PeerId(20);
const MESSAGE: u128 = 42;
const TO_B: MessageKey = MessageKey {
    recipient: B,
    message: MESSAGE,
};

#[derive(Default)]
struct History {
    sent: Vec<(MessageKey, String)>,
    received: Vec<(IncomingKey, String)>,
    receipts: HashSet<MessageKey>,
}

impl History {
    fn send(&mut self, key: MessageKey, text: &str) -> Result<Outgoing, MessageError<()>> {
        Outgoing::start(key, text, |key, text| {
            if self.sent.iter().any(|(stored, _)| *stored == key) {
                return Ok(false);
            }
            self.sent.push((key, text.to_owned()));
            Ok(true)
        })
    }

    fn accept(&mut self, peer: PeerId, id: u128, text: &str) -> Result<Received, MessageError<()>> {
        receive(peer, id, text, |key, text| {
            if let Some((_, original)) = self.received.iter().find(|(stored, _)| *stored == key) {
                return Ok(Some(original.clone()));
            }
            self.received.push((key, text.to_owned()));
            Ok(None)
        })
    }

    fn reopen(&self, key: MessageKey) -> Outgoing {
        assert!(self.sent.iter().any(|(stored, _)| *stored == key));
        Outgoing::restore(key, self.receipts.get(&key).copied()).unwrap()
    }
}

#[test]
fn two_profiles_exchange_text_and_reopen_with_one_lost_receipt() {
    let mut a = History::default();
    let mut b = History::default();
    let to_a = MessageKey {
        recipient: A,
        message: MESSAGE,
    };

    let mut first = a.send(TO_B, "Ready?").unwrap();
    assert_eq!(first.status(), Sending);
    let lost = b.accept(A, MESSAGE, &a.sent[0].1).unwrap();
    assert!(lost.is_new);
    first.attempt_ended();
    assert_eq!(first.status(), Unconfirmed);

    // Both senders can independently choose the same message ID.
    let mut reply = b.send(to_a, "Ready!").unwrap();
    let received = a.accept(B, MESSAGE, &b.sent[0].1).unwrap();
    assert!(received.is_new);
    assert_eq!(received.receipt, MESSAGE);
    let saved = reply.confirm(A, received.receipt, |key| {
        assert_eq!(key, to_a);
        assert!(b.receipts.insert(key));
        Ok::<_, ()>(())
    });
    assert_eq!(saved, Ok(true));
    assert_eq!(a.reopen(TO_B).status(), Unconfirmed);
    assert_eq!(b.reopen(to_a).status(), Delivered);
    assert_eq!(a.received[0].1, "Ready!");
    assert_eq!(b.received[0].1, "Ready?");
    a.received.clear();
    assert_eq!(b.sent[0].1, "Ready!");
}

#[test]
fn duplicate_is_acknowledged_again_but_conflicting_text_is_rejected() {
    let mut history = History::default();
    let first = history.accept(A, MESSAGE, "one").unwrap();
    let duplicate = history.accept(A, MESSAGE, "one").unwrap();
    assert!(first.is_new);
    assert!(!duplicate.is_new);
    assert_eq!(duplicate.receipt, MESSAGE);
    assert_eq!(
        history.accept(A, MESSAGE, "one "),
        Err(MessageError::IdConflict)
    );
    assert_eq!(history.received.len(), 1);
    assert_eq!(history.received[0].1, "one");

    assert!(history.accept(B, MESSAGE, "two").unwrap().is_new);
    assert!(history.accept(A, MESSAGE + 1, "one").unwrap().is_new);
    assert_eq!(history.received.len(), 3);
}

#[test]
fn failed_writes_authorize_neither_transmission_nor_acknowledgment() {
    let draft = String::from("still here");
    let result = Outgoing::start(TO_B, &draft, |_, _| Err("disk full"));
    assert!(matches!(result, Err(MessageError::Storage("disk full"))));
    assert_eq!(draft, "still here");
    assert_eq!(
        receive(A, MESSAGE, &draft, |_, _| Err("disk full")),
        Err(MessageError::Storage("disk full"))
    );
}

#[test]
fn uncertain_commit_is_reconciled_without_replaying_the_send() {
    let mut history = History::default();
    let result = Outgoing::start(TO_B, "hello", |key, text| {
        history.sent.push((key, text.to_owned()));
        Err("commit result lost")
    });
    assert!(matches!(
        result,
        Err(MessageError::Storage("commit result lost"))
    ));
    let recovered = reconcile_insert(TO_B, "hello", |key| {
        Ok::<_, ()>(
            history
                .sent
                .iter()
                .find(|row| row.0 == key)
                .map(|row| row.1.clone()),
        )
    });
    assert_eq!(recovered, Ok(InsertRecovery::Committed));
    assert_eq!(history.reopen(TO_B).status(), Unconfirmed);
    for text in ["hello", "replacement"] {
        assert!(matches!(
            history.send(TO_B, text),
            Err(MessageError::IdConflict)
        ));
    }
    assert_eq!(history.sent, [(TO_B, "hello".to_owned())]);
}

#[test]
fn retry_requires_a_definitive_absence() {
    let mut history = History::default();
    assert_eq!(
        reconcile_insert(TO_B, "hello", |_| Err("read failed")),
        Err(MessageError::Storage("read failed"))
    );
    assert_eq!(
        reconcile_insert(TO_B, "hello", |_| Ok::<_, ()>(Some("different".to_owned()))),
        Err(MessageError::IdConflict)
    );
    let recovered = reconcile_insert(TO_B, "hello", |key| {
        Ok::<_, ()>(
            history
                .sent
                .iter()
                .find(|row| row.0 == key)
                .map(|row| row.1.clone()),
        )
    });
    assert_eq!(recovered, Ok(InsertRecovery::Missing));
    assert!(history.sent.is_empty());
    assert_eq!(history.send(TO_B, "hello").unwrap().status(), Sending);
    assert_eq!(history.sent.len(), 1);
}

#[test]
fn a_receipt_can_survive_a_lost_commit_result() {
    let mut history = History::default();
    let mut outgoing = history.send(TO_B, "hello").unwrap();
    let result = outgoing.confirm(B, MESSAGE, |key| {
        history.receipts.insert(key);
        Err("commit result lost")
    });
    assert_eq!(result, Err("commit result lost"));
    assert_eq!(outgoing.status(), Unconfirmed);
    assert_eq!(history.reopen(TO_B).status(), Delivered);
}

#[test]
fn an_uncertain_receive_can_be_reconciled_without_a_second_copy() {
    let mut history = History::default();
    let result = receive(A, MESSAGE, "one", |key, text| {
        history.received.push((key, text.to_owned()));
        Err("commit result lost")
    });
    assert_eq!(result, Err(MessageError::Storage("commit result lost")));
    let incoming = IncomingKey {
        sender: A,
        message: MESSAGE,
    };
    let recovered = reconcile_insert(incoming, "one", |key| {
        Ok::<_, ()>(
            history
                .received
                .iter()
                .find(|row| row.0 == key)
                .map(|row| row.1.clone()),
        )
    });
    assert_eq!(recovered, Ok(InsertRecovery::Committed));
    assert_eq!(history.received, [(incoming, "one".to_owned())]);
    let repeated = history.accept(A, MESSAGE, "one").unwrap();
    assert_eq!(repeated.receipt, MESSAGE);
    assert!(!repeated.is_new);
    assert_eq!(history.received.len(), 1);
}

#[test]
fn utf8_byte_limit_is_checked_before_either_store_is_called() {
    let exact = "\u{1f30d}".repeat(MAX_TEXT_BYTES / 4);
    let mut history = History::default();
    history.send(TO_B, &exact).unwrap();
    assert!(history.accept(A, MESSAGE, &exact).unwrap().is_new);
    assert_eq!(history.received[0].1, exact);

    let oversized = format!("{exact}!");
    for (text, expected) in [
        ("", MessageError::<()>::Empty),
        (" \t\n", MessageError::Empty),
        (oversized.as_str(), MessageError::TooLong),
    ] {
        let sent = Outgoing::start(TO_B, text, |_, _| panic!("invalid send reached storage"));
        assert_eq!(sent.err().as_ref(), Some(&expected));
        let received = receive(A, MESSAGE, text, |_, _| {
            panic!("invalid input reached storage")
        });
        assert_eq!(received.err(), Some(expected));
    }
}
