use super::*;
#[derive(Default, Clone)]
struct Store {
    saved: Option<(EndpointId, Checkpoint)>,
    writes: usize,
    fail_read: bool,
    fail_write: bool,
}

impl Journal for Store {
    type Error = ();
    fn load(&mut self, id: EndpointId) -> Result<Option<Checkpoint>, ()> {
        if self.fail_read {
            return Err(());
        }
        Ok(self
            .saved
            .filter(|(key, _)| *key == id)
            .map(|(_, record)| record))
    }

    fn save(
        &mut self,
        id: EndpointId,
        expected: Option<Checkpoint>,
        checkpoint: Checkpoint,
    ) -> Result<(), ()> {
        if self.fail_write || self.load(id)? != expected {
            return Err(());
        }
        self.writes += 1;
        self.saved = Some((id, checkpoint));
        Ok(())
    }
}

fn record(key: &SecretKey, sequence: i64, body: u8) -> MutableItem {
    MutableItem::new(key.as_signing_key(), &[body], sequence, None)
}
fn select(
    store: &mut Store,
    id: EndpointId,
    records: impl IntoIterator<Item = MutableItem>,
    outcome: Result<(), Error>,
) -> Result<i64, Error> {
    let last = load(store, id)?;
    let mut answers = Answers::default();
    for item in records {
        answers.push(id, item)?;
    }
    answers.finish(id, store, last, outcome).map(|r| r.seq())
}

#[test]
fn newest_signed_record_wins_in_both_arrival_orders() {
    let key = SecretKey::generate();
    let id = key.public();
    for order in [[1, 2], [2, 1]] {
        let mut store = Store::default();
        assert_eq!(
            select(&mut store, id, order.map(|n| record(&key, n, 0)), Ok(())),
            Ok(2)
        );
        assert_eq!(
            select(&mut store, id, [record(&key, 1, 0)], Ok(())),
            Err(Error::Rollback)
        );
    }
}

#[test]
fn two_signed_values_at_one_sequence_require_a_newer_record() {
    let key = SecretKey::generate();
    let id = key.public();
    for order in [[1, 2], [2, 1]] {
        let mut store = Store::default();
        assert_eq!(
            select(&mut store, id, order.map(|v| record(&key, 5, v)), Ok(())),
            Err(Error::Conflict)
        );
        assert_eq!(
            select(&mut store, id, [record(&key, 5, 1)], Ok(())),
            Err(Error::Conflict)
        );
        assert_eq!(select(&mut store, id, [record(&key, 6, 2)], Ok(())), Ok(6));
        assert_eq!(
            select(&mut store, id, [record(&key, 6, 1)], Ok(())),
            Err(Error::Conflict)
        );
    }
}

#[test]
fn interrupted_answers_advance_the_checkpoint_without_authorizing_contact() {
    let key = SecretKey::generate();
    let id = key.public();
    let mut store = Store::default();
    assert_eq!(
        select(&mut store, id, [record(&key, 7, 1)], Err(Error::Timeout)),
        Err(Error::Timeout)
    );
    assert_eq!(
        select(&mut store, id, [record(&key, 6, 1)], Ok(())),
        Err(Error::Rollback)
    );
    assert_eq!(select(&mut store, id, [record(&key, 7, 1)], Ok(())), Ok(7));
    assert_eq!(store.writes, 1);
}

#[test]
fn only_the_expected_signer_and_a_durable_checkpoint_can_authorize_contact() {
    let key = SecretKey::generate();
    let id = key.public();
    let mut store = Store::default();
    assert_eq!(
        select(
            &mut store,
            id,
            [record(&SecretKey::generate(), 9, 2)],
            Ok(())
        ),
        Err(Error::NotFound)
    );
    store.fail_write = true;
    assert_eq!(
        select(&mut store, id, [record(&key, 1, 1)], Ok(())),
        Err(Error::Storage)
    );
    store.fail_write = false;
    store.fail_read = true;
    assert_eq!(
        select(&mut store, id, [record(&key, 1, 1)], Ok(())),
        Err(Error::Storage)
    );
    assert!(store.saved.is_none());
}

fn at(id: EndpointId, sequence: i64) -> Store {
    Store {
        saved: Some((
            id,
            Checkpoint {
                sequence,
                signature: None,
            },
        )),
        ..Store::default()
    }
}

#[test]
fn sequences_outside_the_valid_range_never_authorize_contact() {
    let key = SecretKey::generate();
    let id = key.public();
    let mut store = Store::default();
    for sequence in [-1, 0] {
        assert_eq!(
            select(&mut store, id, [record(&key, sequence, 1)], Ok(())),
            Err(Error::InvalidRecord)
        );
        assert!(store.saved.is_none());
        assert_eq!(
            select(&mut at(id, sequence), id, [record(&key, 2, 1)], Ok(())),
            Err(Error::Storage)
        );
    }
    // The last sequence has no successor. Record it so that an older signed
    // route stays rejected.
    assert_eq!(
        select(&mut store, id, [record(&key, i64::MAX, 1)], Ok(())),
        Err(Error::Exhausted)
    );
    assert!(store.saved.unwrap().1.sequence == i64::MAX);
    assert_eq!(
        select(&mut store, id, [record(&key, 2, 1)], Ok(())),
        Err(Error::Exhausted)
    );
}

#[test]
fn excess_answers_advance_the_checkpoint_without_authorizing_contact() {
    let key = SecretKey::generate();
    let id = key.public();
    let mut store = Store::default();
    let mut answers = Answers::default();
    for sequence in 1..=MAX_ANSWERS as i64 {
        answers.push(id, record(&key, sequence, 1)).unwrap();
    }
    let newest = MAX_ANSWERS as i64 + 1;
    let outcome = answers.push(id, record(&key, newest, 1));
    assert_eq!(outcome, Err(Error::TooManyAnswers));
    let result = answers.finish(id, &mut store, None, outcome);
    assert!(matches!(result, Err(Error::TooManyAnswers)));
    assert!(store.saved.unwrap().1.sequence == newest);
}

#[test]
fn bootstrap_addresses_are_distinct_usable_and_limited() {
    use std::net::Ipv4Addr;
    let seed = |port| SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let full: Vec<_> = (1..=MAX_SEEDS as u16).map(seed).collect();
    assert_eq!(validate_seeds(&full), Ok(()));
    let excess: Vec<_> = (1..=MAX_SEEDS as u16 + 1).map(seed).collect();
    for list in [
        vec![],
        excess,
        vec![seed(0)],
        vec![seed(1), seed(1)],
        vec![SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 1)],
        vec![SocketAddrV4::new(Ipv4Addr::BROADCAST, 1)],
        vec![SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 1), 1)],
    ] {
        assert_eq!(validate_seeds(&list), Err(Error::Configuration));
    }
}

/// Both ends of each reserved block and the nearest public addresses.
#[test]
fn reserved_and_local_addresses_are_not_public() {
    use std::net::Ipv4Addr;
    for reserved in [
        [[0, 0, 0, 0], [0, 255, 255, 255]],
        [[10, 0, 0, 0], [10, 255, 255, 255]],
        [[100, 64, 0, 0], [100, 127, 255, 255]],
        [[127, 0, 0, 0], [127, 255, 255, 255]],
        [[169, 254, 0, 0], [169, 254, 255, 255]],
        [[172, 16, 0, 0], [172, 31, 255, 255]],
        [[192, 0, 0, 0], [192, 0, 0, 255]],
        [[192, 0, 2, 0], [192, 0, 2, 255]],
        [[192, 88, 99, 0], [192, 88, 99, 255]],
        [[192, 168, 0, 0], [192, 168, 255, 255]],
        [[198, 18, 0, 0], [198, 19, 255, 255]],
        [[198, 51, 100, 0], [198, 51, 100, 255]],
        [[203, 0, 113, 0], [203, 0, 113, 255]],
        [[224, 0, 0, 0], [239, 255, 255, 255]],
        [[240, 0, 0, 0], [255, 255, 255, 255]],
    ] {
        for octets in reserved {
            let ip = Ipv4Addr::from(octets);
            assert!(!is_public(ip), "{ip}");
        }
    }
    for public in [
        [[1, 0, 0, 0], [9, 255, 255, 255]],
        [[11, 0, 0, 0], [100, 63, 255, 255]],
        [[100, 128, 0, 0], [126, 255, 255, 255]],
        [[128, 0, 0, 0], [169, 253, 255, 255]],
        [[169, 255, 0, 0], [172, 15, 255, 255]],
        [[172, 32, 0, 0], [191, 255, 255, 255]],
        [[192, 0, 1, 0], [192, 0, 1, 255]],
        [[192, 0, 3, 0], [192, 88, 98, 255]],
        [[192, 88, 100, 0], [192, 167, 255, 255]],
        [[192, 169, 0, 0], [198, 17, 255, 255]],
        [[198, 20, 0, 0], [198, 51, 99, 255]],
        [[198, 51, 101, 0], [203, 0, 112, 255]],
        [[203, 0, 114, 0], [223, 255, 255, 255]],
    ] {
        for octets in public {
            let ip = Ipv4Addr::from(octets);
            assert!(is_public(ip), "{ip}");
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// A failed save must end the attempt before the network sees a sequence that
/// a restart could reuse for a different route.
#[test]
fn publication_requires_a_saved_reservation_of_the_next_sequence() {
    let key = SecretKey::generate();
    let id = key.public();
    let silent = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let std::net::SocketAddr::V4(seed) = silent.local_addr().unwrap() else {
        unreachable!()
    };
    runtime().block_on(async {
        let client = Client::open(&[seed]).unwrap();
        for (last, next) in [(None, 1), (Some(7), 8)] {
            let mut store = last.map_or_else(Store::default, |n| at(id, n));
            store.fail_write = true;
            let mut reserved = None;
            let result = client
                .attach(store)
                .post(&key, |sequence| {
                    reserved = Some(sequence);
                    Ok(vec![1])
                })
                .await;
            assert_eq!((result, reserved), (Err(Error::Storage), Some(next)));
        }
        let last = client
            .attach(at(id, i64::MAX - 1))
            .post(&key, |_| panic!("no sequence is left"))
            .await;
        assert_eq!(last, Err(Error::Exhausted));
        for size in [0, MAX_BYTES + 1] {
            let mut directory = client.attach(Store::default());
            let result = directory.post(&key, |_| Ok(vec![1; size])).await;
            assert_eq!(result, Err(Error::InvalidRecord));
            assert!(directory.store.saved.is_none());
        }
    });
}

#[test]
fn an_oversized_record_is_remembered_but_never_returned() {
    let key = SecretKey::generate();
    let id = key.public();
    let mut store = Store::default();
    for (sequence, len, expected) in [
        (1, MAX_BYTES, Ok(1)),
        (2, MAX_BYTES + 1, Err(Error::InvalidRecord)),
        (1, MAX_BYTES, Err(Error::Rollback)),
    ] {
        let item = MutableItem::new(key.as_signing_key(), &vec![1; len], sequence, None);
        assert_eq!(select(&mut store, id, [item], Ok(())), expected);
    }
    assert!(store.saved.unwrap().1.sequence == 2);
}
