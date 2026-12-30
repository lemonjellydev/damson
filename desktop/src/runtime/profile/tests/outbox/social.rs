use super::portraits::{CHAT, Pair, hear, start, step};
use super::*;
use crate::link::{Management, Problem, Quote, Reactions, Route, Row, RowId, Shares, Smileys};
use damson_transport::SocialEvent;

fn write(w: &mut Worker<'_>, text: &str, answers: Option<RowId>) {
    w.command(Ask::Send {
        chat: CHAT,
        ticket: Ticket(1),
        text: text.into(),
        answers,
    });
}

fn react(w: &mut Worker<'_>, row: u64, smiley: u32) {
    w.command(Ask::React {
        chat: CHAT,
        row: RowId(row),
        smiley,
    });
}

fn share(w: &mut Worker<'_>, typing: bool, read: bool) {
    w.command(Ask::SetShares {
        ticket: Ticket(1),
        value: Shares {
            typing,
            read,
            ..Shares::default()
        },
    });
}

fn row(id: u64, wanted: impl Fn(&Row) -> bool) -> impl Fn(Tell) -> Option<Row> {
    move |event| match event {
        Tell::Row { row, .. } if row.id == RowId(id) && wanted(&row) => Some(row),
        _ => None,
    }
}

fn delivered(row: &Row) -> bool {
    matches!(row.body, Body::Mine(_, Delivery::Delivered))
}

fn smileys(mine: u64, theirs: u64) -> impl Fn(&Row) -> bool {
    let wanted = Reactions {
        mine: Smileys(mine),
        theirs: Smileys(theirs),
    };
    move |row| row.reactions == wanted
}

fn read(event: Tell) -> Option<RowId> {
    match event {
        Tell::ReadByFriend { row, .. } => row,
        _ => None,
    }
}

fn typing(wanted: bool) -> impl Fn(Tell) -> Option<()> {
    move |event| match event {
        Tell::Chats(list) => (list[0].typing == wanted).then_some(()),
        _ => None,
    }
}

/// Runs both workers for a while and checks that this is never reported.
pub(super) fn never<T>(
    workers: &mut [&mut Worker<'_>],
    events: &Receiver<Tell>,
    unwanted: impl Fn(Tell) -> Option<T>,
) {
    let end = Instant::now() + Duration::from_millis(300);
    while Instant::now() < end {
        for w in workers.iter_mut() {
            step(w);
        }
        assert!(events.try_iter().find_map(&unwanted).is_none());
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn page(w: &mut Worker<'_>, events: &Receiver<Tell>) -> Vec<Row> {
    let _ = events.try_iter().count();
    w.command(Ask::Open(CHAT));
    let rows = |event| match event {
        Tell::Page { rows, .. } => Some(rows),
        _ => None,
    };
    events.try_iter().find_map(rows).unwrap()
}

#[test]
fn replies_and_smileys_reach_both_sides_also_after_time_apart() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    pair.connect(&mut x, &mut y);
    write(&mut x, "Where \n are you?", None);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.ry, row(1, |_| true));
    write(&mut y, "Here", Some(RowId(1)));
    let both = &mut [&mut x, &mut y];
    let reply = hear(both, &pair.rx, row(2, |_| true));
    let quote = |mine| Quote {
        mine,
        found: Some((RowId(1), "Where are you?".into())),
    };
    assert!(reply.quote == Some(quote(true)));
    hear(both, &pair.ry, row(2, delivered));

    react(&mut x, 2, 1);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, row(2, smileys(2, 0)));
    hear(both, &pair.ry, row(2, smileys(0, 2)));
    // Both change their minds while they are apart, one of them repeatedly.
    x.command(Ask::GoOffline);
    y.command(Ask::GoOffline);
    for smiley in [0, 1, 4, 0] {
        react(&mut x, 2, smiley);
    }
    react(&mut x, 1, 0);
    react(&mut y, 2, 3);
    drop((x, y));
    let mut x = start(&pair.a, None);
    let mut y = start(&pair.b, None);
    let _ = (pair.rx.try_iter().count(), pair.ry.try_iter().count());
    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.ry, row(2, smileys(8, 16)));
    hear(both, &pair.ry, row(1, smileys(0, 1)));
    let rows = page(&mut y, &pair.ry);
    assert!(rows[1].quote == Some(quote(false)) && smileys(8, 16)(&rows[1]));
    let both = &mut [&mut x, &mut y];
    never(both, &pair.ry, row(1, |_| true));
    assert!(smileys(16, 8)(&page(&mut x, &pair.rx)[1]));

    // Only an existing text can be answered.
    write(&mut x, "Lost", Some(RowId(9)));
    let refused = |event| match event {
        Tell::Refused { why, .. } => Some(why),
        _ => None,
    };
    let why = pair.rx.try_iter().find_map(refused);
    assert_eq!(why, Some(Problem::DamagedRecord));
    // Someone who isn't a friend anymore gets nothing.
    x.command(Ask::Manage {
        chat: CHAT,
        ticket: Ticket(1),
        change: Management::Remove,
    });
    react(&mut x, 2, 5);
    let refused = |event| match event {
        Tell::NotReacted { why, .. } => Some(why),
        _ => None,
    };
    let why = pair.rx.try_iter().find_map(refused);
    assert_eq!(why, Some(Problem::NotConnected));
    assert!(smileys(16, 8)(&page(&mut x, &pair.rx)[1]));
    drop((x, y));
    pair.end();
}

#[test]
fn a_smiley_under_an_undelivered_text_arrives_after_it() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    write(&mut x, "Look", None);
    react(&mut x, 1, 2);
    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.ry, row(1, smileys(0, 4)));
    drop((x, y));
    pair.end();
}

#[test]
fn a_smiley_is_confirmed_only_once_it_is_saved() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    pair.connect(&mut x, &mut y);
    write(&mut x, "Look", None);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, row(1, delivered));
    // Another transaction keeps the store busy for longer than y waits.
    let friend = y.profile.friend(CHAT);
    let key = damson_core::MessageKey {
        recipient: friend.peer,
        message: 1,
    };
    let route = friend.route.clone();
    let book = read_book(&pair.b.dir, &pair.b.account, &pair.b.secret).unwrap();
    let records = EncryptedRecords::new(&book.history).unwrap();
    let mut store = Store::open(&pair.b.dir.join("history"), records).unwrap();
    let (started, ready) = sync_channel(1);
    let (release, wait) = sync_channel::<()>(1);
    let busy = std::thread::spawn(move || {
        let refused = store.enqueue_if_authorized(key, "held", &route, || {
            started.send(()).unwrap();
            wait.recv().unwrap();
            false
        });
        assert!(refused.is_err());
    });
    ready.recv().unwrap();
    react(&mut x, 1, 2);
    let both = &mut [&mut x, &mut y];
    never(both, &pair.ry, row(1, smileys(0, 4)));
    assert!(x.talks[0].session.as_ref().unwrap().awaits_reaction());
    release.send(()).unwrap();
    busy.join().unwrap();
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.ry, row(1, smileys(0, 4)));
    drop((x, y));
    pair.end();
}

#[test]
fn a_smiley_and_a_new_name_count_toward_the_limit_for_texts() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    pair.connect(&mut x, &mut y);
    arrive(&mut x, &mut y, &pair.rx, 1);
    let both = &mut [&mut x, &mut y];
    never(both, &pair.ry, row(1, smileys(0, 4)));
    y.talks[0].incoming_text = Default::default();
    react(&mut x, 1, 2);
    hear(&mut [&mut x, &mut y], &pair.ry, row(1, smileys(0, 4)));
    assert!(y.talks[0].incoming_text.charged());
    y.talks[0].incoming_text = Default::default();
    x.command(Ask::SetName {
        ticket: Ticket(2),
        value: "West".into(),
    });
    let named = |event| match event {
        Tell::Chats(list) => (list[0].given == "West").then_some(()),
        _ => None,
    };
    hear(&mut [&mut x, &mut y], &pair.ry, named);
    assert!(y.talks[0].incoming_text.charged());
    drop((x, y));
    pair.end();
}

fn arrive<'a>(x: &mut Worker<'a>, y: &mut Worker<'a>, events: &Receiver<Tell>, id: u64) {
    write(x, "News", None);
    hear(&mut [x, y], events, row(id, delivered));
}

#[test]
fn reading_is_reported_only_while_the_reader_shares_it() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    pair.connect(&mut x, &mut y);
    let seen = |w: &mut Worker<'_>, id| {
        w.command(Ask::Seen {
            chat: CHAT,
            through: RowId(id),
        });
    };
    arrive(&mut x, &mut y, &pair.rx, 1);
    seen(&mut y, 1);
    never(&mut [&mut x, &mut y], &pair.rx, read);
    // Turning it on reveals nothing from before.
    share(&mut y, true, true);
    seen(&mut y, 1);
    never(&mut [&mut x, &mut y], &pair.rx, read);
    arrive(&mut x, &mut y, &pair.rx, 2);
    arrive(&mut x, &mut y, &pair.rx, 3);
    never(&mut [&mut x, &mut y], &pair.rx, read);
    seen(&mut y, 2);
    let both = &mut [&mut x, &mut y];
    assert!(hear(both, &pair.rx, read) == RowId(2));

    // Read without a connection, and withdrawn before there is a new one.
    for w in [&mut x, &mut y] {
        w.command(Ask::GoOffline);
    }
    seen(&mut y, 3);
    share(&mut y, true, false);
    pair.connect(&mut x, &mut y);
    never(&mut [&mut x, &mut y], &pair.rx, |event| {
        read(event).filter(|id| *id == RowId(3))
    });
    share(&mut y, true, true);
    let both = &mut [&mut x, &mut y];
    assert!(hear(both, &pair.rx, read) == RowId(3));
    drop((x, y));
    let mut x = start(&pair.a, None);
    let _ = pair.rx.try_iter().count();
    x.command(Ask::Open(CHAT));
    assert!(pair.rx.try_iter().find_map(read) == Some(RowId(3)));
    drop(x);
    pair.end();
}

#[test]
fn typing_ends_with_the_text_and_stays_private_when_it_is_off() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    pair.connect(&mut x, &mut y);
    let on = |w: &mut Worker<'_>, on| w.command(Ask::Typing { chat: CHAT, on });
    on(&mut y, true);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, typing(true));
    write(&mut y, "Done", None);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, typing(false));
    on(&mut y, true);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, typing(true));
    on(&mut y, false);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, typing(false));
    // Turning it off also ends it at once.
    on(&mut y, true);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, typing(true));
    share(&mut y, false, false);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.rx, typing(false));
    for w in [&mut x, &mut y] {
        w.command(Ask::GoOffline);
    }
    pair.connect(&mut x, &mut y);
    on(&mut y, true);
    never(&mut [&mut x, &mut y], &pair.rx, typing(true));
    drop((x, y));
    pair.end();
}

#[test]
fn nothing_is_exchanged_with_a_former_or_unpaired_friend() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    pair.connect(&mut x, &mut y);
    write(&mut x, "Hello", None);
    hear(&mut [&mut x, &mut y], &pair.rx, row(1, delivered));
    drop(y);
    x.disconnect(0);
    let refused = |x: &mut Worker<'_>| {
        let _ = pair.rx.try_iter().count();
        react(x, 1, 0);
        let why = |event| match event {
            Tell::NotReacted { why, .. } => Some(why),
            _ => None,
        };
        assert_eq!(
            pair.rx.try_iter().find_map(why),
            Some(Problem::NotConnected)
        );
        assert!(page(x, &pair.rx)[0].reactions == Reactions::default());
    };
    // Without the saved connection, it could never be sent.
    x.talks[0].route = Route::Missing;
    refused(&mut x);
    x.talks[0].route = Route::Ready;
    react(&mut x, 1, 0);
    assert!(smileys(1, 0)(&page(&mut x, &pair.rx)[0]));
    react(&mut x, 1, 0);

    let peer = x.profile.friend(CHAT).peer;
    let Key::Outgoing(key) = x.profile.history.text_key(peer, 1).unwrap().unwrap() else {
        panic!("an own text");
    };
    let report = SocialEvent::Read(key);
    x.profile.manage(CHAT, Management::Remove).unwrap();
    refused(&mut x);
    x.social_event(0, report);
    assert!(x.profile.history.read_by_friend(peer).unwrap().is_none());
    drop(x);
    pair.end();
}
