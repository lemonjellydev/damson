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
