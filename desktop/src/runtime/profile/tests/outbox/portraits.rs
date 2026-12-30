use super::social::never;
use super::*;
use crate::link::{FileProblem, Management, Picture, PictureFrame, ProfileProblem, Shares};
use crate::picture::Kind;
use crate::runtime::portraits::{Codec, Portraits};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) const CHAT: ChatId = ChatId(0);

/// Files hold a side length and a color. The "helper" puts them into the form of
/// a PNG. An odd side stands for a picture that is not square, and color 0 for
/// damaged pixels.
const CODEC: Codec = Codec {
    make: |bytes| {
        if bytes.starts_with(b"no picture") {
            return Err(FileProblem::Preview);
        }
        let (side, pixels) = (bytes[0], &bytes[1..]);
        let sides = [[0, 0, 0, side], [0, 0, 0, side & !1]].concat();
        let chunk = |name: &[u8], body: &[u8]| {
            let size = (body.len() as u32).to_be_bytes();
            [&size[..], name, body, &[0; 4]].concat()
        };
        let parts = [
            b"\x89PNG\r\n\x1a\n".to_vec(),
            chunk(b"IHDR", &[&sides[..], &[8, 6, 0, 0, 0]].concat()),
            chunk(b"IDAT", pixels),
            chunk(b"IEND", b""),
        ];
        Ok(parts.concat())
    },
    show: |kind, bytes| {
        assert!(kind == Kind::Png);
        // Behind the header and the start of the pixels.
        let (width, color) = (u32::from(bytes[19]), bytes[41]);
        if color == 0 {
            return Err(FileProblem::Preview);
        }
        let height = width;
        let rgba = vec![color; (width * height * 4) as usize];
        Ok(Picture {
            width,
            height,
            frames: vec![PictureFrame { delay_ms: 0, rgba }],
        })
    },
};

pub(super) struct Pair {
    pub a: Profiles,
    pub b: Profiles,
    pub rx: Receiver<Tell>,
    pub ry: Receiver<Tell>,
    folder: PathBuf,
}

pub(super) fn start(profiles: &Profiles, first: Option<Book>) -> Worker<'_> {
    let mut w = profiles.open(first);
    w.portraits = Portraits::open(&w.profile, profiles.root.clone(), CODEC);
    w
}

impl Pair {
    /// Two profiles that are friends of each other.
    pub fn new() -> (Self, Book, Book) {
        let (a, mut left, rx) = Profiles::new();
        let (b, mut right, ry) = Profiles::new();
        let key = |book: &Book| Identity::from_pkcs8(&book.signing, &book.name).unwrap();
        left.friends[0].public = key(&right).public_key().to_vec();
        right.friends[0].public = key(&left).public_key().to_vec();
        right.friends[0].route = left.friends[0].route.clone();
        // As the second session of `sessions` calls its friend.
        right.friends[0].peer = PeerId(7);
        (left.name, right.name) = ("North".into(), "South".into());
        let folder = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        fs::create_dir(&folder).unwrap();
        let pair = Self {
            a,
            b,
            rx,
            ry,
            folder,
        };
        (pair, left, right)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> Option<PathBuf> {
        let path = self.folder.join(name);
        fs::write(&path, bytes).unwrap();
        Some(path)
    }

    pub fn connect(&self, x: &mut Worker<'_>, y: &mut Worker<'_>) {
        let (own, other) = self.a.sessions(x, 0, &y.profile.identity);
        (x.talks[0].session, y.talks[0].session) = (Some(own), Some(other));
        (x.online, y.online) = (true, true);
    }

    pub fn end(self) {
        for dir in [&self.a.root, &self.b.root, &self.folder] {
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

pub(super) fn step(w: &mut Worker<'_>) {
    w.poll_portraits();
    if w.online {
        w.poll();
    }
}

/// Runs both workers until one of them reports what the test waits for.
#[track_caller]
pub(super) fn hear<T>(
    workers: &mut [&mut Worker<'_>],
    events: &Receiver<Tell>,
    wanted: impl Fn(Tell) -> Option<T>,
) -> T {
    let limit = until();
    loop {
        for w in workers.iter_mut() {
            step(w);
        }
        if let Some(found) = events.try_iter().find_map(&wanted) {
            return found;
        }
        assert!(Instant::now() < limit, "nothing was reported");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The color of the shown picture, None once it is gone.
fn color(who: Option<ChatId>) -> impl Fn(Tell) -> Option<Option<u8>> {
    move |event| match event {
        Tell::Portrait { chat, picture } if chat == who => {
            Some(picture.map(|p: Arc<Picture>| p.frames[0].rgba[0]))
        }
        _ => None,
    }
}

fn given(name: &'static str) -> impl Fn(Tell) -> Option<String> {
    move |event| match event {
        Tell::Chats(mut list) if list[0].given == name => Some(list.remove(0).name),
        _ => None,
    }
}

fn saved(event: Tell) -> Option<std::result::Result<(), FileProblem>> {
    match event {
        Tell::PortraitSaved { result, .. } => Some(result),
        _ => None,
    }
}

fn choose(w: &mut Worker<'_>, file: Option<PathBuf>) {
    let ticket = Ticket(1);
    w.command(Ask::SetPortrait { ticket, file });
}

fn share(w: &mut Worker<'_>, picture: bool, status: bool) {
    w.command(Ask::SetShares {
        ticket: Ticket(1),
        value: Shares {
            picture,
            status,
            ..Shares::default()
        },
    });
}

fn copies(profiles: &Profiles) -> Vec<Vec<u8>> {
    let entries = fs::read_dir(profiles.dir.join("portraits"));
    let entries = entries.into_iter().flatten().flatten();
    entries.map(|e| fs::read(e.path()).unwrap()).collect()
}

#[test]
fn a_name_and_picture_reach_a_friend_and_a_withdrawal_after_reconnect_deletes_them() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    // More than one piece on the wire.
    let secret = [8, 90].repeat(20_000);
    assert_eq!(hear(&mut [&mut x], &pair.rx, color(None)), None, "none yet");
    choose(&mut x, pair.file("me.jpg", &secret));
    assert_eq!(hear(&mut [&mut x], &pair.rx, color(None)), Some(90));

    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), Some(90));
    assert_eq!(y.profile.friend(CHAT).name, "North");
    let stored = copies(&pair.b);
    assert_eq!(stored.len(), 1);
    let part = &secret[..64];
    assert!(!stored[0].windows(part.len()).any(|bytes| bytes == part));

    // A new name replaces the old one, but not the nickname on this computer.
    let change = Management::Rename("Captain".into());
    y.profile.manage(CHAT, change).unwrap();
    let value = " West ".into();
    x.command(Ask::SetName {
        ticket: Ticket(2),
        value,
    });
    let key = x.profile.identity.public_key().to_vec();
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, given("West")), "Captain");
    assert_eq!(y.profile.friend(CHAT).public, key, "still the same friend");

    // The copy is shown while both are offline, also after a restart.
    x.command(Ask::GoOffline);
    y.command(Ask::GoOffline);
    drop(y);
    let _ = pair.ry.try_iter().count();
    let mut y = start(&pair.b, None);
    assert_eq!(hear(&mut [&mut y], &pair.ry, color(Some(CHAT))), Some(90));
    assert_eq!(y.profile.friend(CHAT).name, "West");

    // The friend is offline now and learns of it with the next connection.
    share(&mut x, false, true);
    drop(x);
    let mut x = start(&pair.a, None);
    assert_eq!(hear(&mut [&mut x], &pair.rx, color(None)), Some(90));
    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), None);
    y.finish_portraits();
    assert!(copies(&pair.b).is_empty());
    assert_eq!(copies(&pair.a).len(), 1, "the own picture stays");
    drop((x, y));
    pair.end();
}

#[test]
fn a_known_picture_is_not_fetched_again_and_a_new_one_replaces_it() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    choose(&mut x, pair.file("a.png", &[4, 10]));
    hear(&mut [&mut x], &pair.rx, saved).unwrap();
    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), Some(10));
    for w in [&mut x, &mut y] {
        w.command(Ask::GoOffline);
    }
    pair.connect(&mut x, &mut y);
    let end = Instant::now() + Duration::from_millis(300);
    while Instant::now() < end {
        step(&mut x);
        step(&mut y);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        y.talks[0]
            .session
            .as_ref()
            .unwrap()
            .peer_details()
            .is_some()
    );
    assert!(
        pair.ry
            .try_iter()
            .filter_map(color(Some(CHAT)))
            .next()
            .is_none()
    );

    choose(&mut x, pair.file("b.png", &[4, 20]));
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), Some(20));
    choose(&mut x, None);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), None);
    for w in [&mut x, &mut y] {
        w.finish_portraits();
    }
    assert!(copies(&pair.a).is_empty() && copies(&pair.b).is_empty());
    drop((x, y));
    pair.end();
}

#[test]
fn a_file_that_cannot_be_used_leaves_the_picture_as_it_was() {
    let (pair, left, _) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let good = pair.file("good.gif", &[4, 30]);
    choose(&mut x, good.clone());
    assert!(hear(&mut [&mut x], &pair.rx, saved).is_ok());
    let before = copies(&pair.a);
    let huge = pair.folder.join("huge.png");
    let file = fs::File::create(&huge).unwrap();
    file.set_len(crate::picture::MAX_INPUT as u64 + 1).unwrap();
    let inside = pair.a.dir.join("inside.png");
    fs::write(&inside, [4, 40]).unwrap();
    for (file, why) in [
        (pair.file("text.png", b"no picture"), FileProblem::Preview),
        (pair.file("wide.png", &[5, 40]), FileProblem::Preview),
        (Some(huge), FileProblem::TooLarge),
        (Some(pair.folder.join("missing.png")), FileProblem::Read),
        (Some(pair.folder.clone()), FileProblem::NotAFile),
        (Some(inside), FileProblem::NotAFile),
    ] {
        choose(&mut x, file);
        assert_eq!(hear(&mut [&mut x], &pair.rx, saved), Err(why));
        assert!(copies(&pair.a) == before);
    }
    drop(x);
    let mut x = start(&pair.a, None);
    assert_eq!(hear(&mut [&mut x], &pair.rx, color(None)), Some(30));
    drop(x);
    pair.end();
}

#[test]
fn an_unusable_picture_of_a_friend_shows_none_and_is_not_kept() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    choose(&mut x, pair.file("a.png", &[4, 10]));
    hear(&mut [&mut x], &pair.rx, saved).unwrap();
    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), Some(10));
    // A changed client can offer what the own one would refuse.
    let lenient = Codec {
        show: |_, _| {
            Ok(Picture {
                width: 2,
                height: 2,
                frames: vec![],
            })
        },
        ..CODEC
    };
    x.portraits = Portraits::open(&x.profile, pair.a.root.clone(), lenient);
    choose(&mut x, pair.file("damaged.png", &[4, 0]));
    // It is tried once more, in case the helper was at fault.
    for _ in 0..2 {
        let both = &mut [&mut x, &mut y];
        assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), None);
    }
    never(&mut [&mut x, &mut y], &pair.ry, color(Some(CHAT)));
    assert!(y.talks[0].session.is_some(), "the chat goes on");
    y.finish_portraits();
    assert!(copies(&pair.b).is_empty());
    drop((x, y));
    pair.end();
}

#[test]
fn a_picture_is_shown_after_the_helper_failed_once() {
    static FAILED: AtomicBool = AtomicBool::new(false);
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    choose(&mut x, pair.file("a.png", &[4, 10]));
    hear(&mut [&mut x], &pair.rx, saved).unwrap();
    let flaky = Codec {
        show: |kind, bytes| match FAILED.swap(true, Ordering::SeqCst) {
            false => Err(FileProblem::Preview),
            true => (CODEC.show)(kind, bytes),
        },
        ..CODEC
    };
    y.portraits = Portraits::open(&y.profile, pair.b.root.clone(), flaky);
    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), None);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), Some(10));
    drop((x, y));
    pair.end();
}

#[test]
fn a_friend_with_too_many_pictures_has_to_wait() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    choose(&mut x, pair.file("a.png", &[4, 10]));
    hear(&mut [&mut x], &pair.rx, saved).unwrap();
    let end = Instant::now() + Duration::from_millis(2500);
    y.portraits.exhaust(y.profile.friend(CHAT).peer, end);
    pair.connect(&mut x, &mut y);
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), Some(10));
    assert!(Instant::now() < end, "the last one before the pause");
    choose(&mut x, pair.file("b.png", &[4, 20]));
    let both = &mut [&mut x, &mut y];
    assert_eq!(hear(both, &pair.ry, color(Some(CHAT))), Some(20));
    assert!(Instant::now() >= end);
    drop((x, y));
    pair.end();
}

#[test]
fn nobody_can_take_the_name_of_another_friend() {
    let (pair, mut left, _) = Pair::new();
    let mut other = friend(9);
    (other.name, other.bond) = ("Alice".into(), Some(Bond::Friend));
    left.friends.push(other);
    let mut w = pair.a.open(Some(left));
    let before = w.profile.friend(CHAT).name.clone();
    for name in [
        "Alice",
        "ALICE",
        "Al\u{34f}ice",
        "Alice\u{fff9}",
        "\u{3164}",
        "\u{2800}",
    ] {
        assert!(!w.profile.adopt_name(CHAT, name), "{name:?}");
    }
    assert_eq!(w.profile.friend(CHAT).name, before);
    assert!(w.profile.adopt_name(CHAT, "Alicia"));
    let rename = Management::Rename("Captain".into());
    w.profile.manage(ChatId(1), rename).unwrap();
    assert!(!w.profile.adopt_name(CHAT, "captain"), "a nickname");
    assert!(!w.profile.adopt_name(CHAT, "Alice"), "the name behind it");
    // The own name can change in its spelling.
    assert!(w.profile.adopt_name(CHAT, "ALICIA"));
    w.profile.manage(ChatId(1), Management::Remove).unwrap();
    assert!(w.profile.adopt_name(CHAT, "Alice"));
    drop(w);
    pair.end();
}

#[test]
fn ending_a_friendship_deletes_the_picture_and_a_start_removes_leftovers() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    choose(&mut x, pair.file("a.png", &[4, 10]));
    hear(&mut [&mut x], &pair.rx, saved).unwrap();
    pair.connect(&mut x, &mut y);
    hear(&mut [&mut x, &mut y], &pair.ry, color(Some(CHAT)));
    let dir = pair.b.dir.join("portraits");
    let copy = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let bytes = fs::read(&copy).unwrap();
    y.command(Ask::Manage {
        chat: CHAT,
        ticket: Ticket(3),
        change: Management::Remove,
    });
    assert_eq!(hear(&mut [&mut y], &pair.ry, color(Some(CHAT))), None);
    y.finish_portraits();
    assert!(!copy.exists());
    drop(y);
    // An earlier deletion failed and a write was interrupted.
    fs::write(&copy, bytes).unwrap();
    fs::write(dir.join(".ab.tmp"), b"half").unwrap();
    let mut y = start(&pair.b, None);
    y.finish_portraits();
    assert!(copies(&pair.b).is_empty());
    assert!(!pair.ry.try_iter().any(|e| color(Some(CHAT))(e).is_some()));
    drop((x, y));
    pair.end();
}

#[test]
fn nothing_is_announced_before_the_own_picture_is_known() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    // Still loading. Without a picture the friend would delete the stored one.
    x.portraits = Portraits::none();
    pair.connect(&mut x, &mut y);
    for _ in 0..50 {
        step(&mut x);
        step(&mut y);
        std::thread::sleep(Duration::from_millis(1));
    }
    let session = y.talks[0].session.as_ref().unwrap();
    assert!(session.supports_details() && session.peer_details().is_none());
    drop((x, y));
    pair.end();
}

#[test]
fn the_bio_is_sent_only_while_it_is_shared() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    x.profile.set_status("At lunch".into()).unwrap();
    share(&mut x, true, false);
    pair.connect(&mut x, &mut y);
    hear(&mut [&mut x, &mut y], &pair.ry, given("North"));
    let bio = |y: &Worker<'_>| {
        y.talks[0]
            .session
            .as_ref()
            .unwrap()
            .peer_status()
            .to_owned()
    };
    assert_eq!(bio(&y), "");
    let status = |text: &'static str| {
        move |event| match event {
            Tell::Chats(list) => (list[0].status == text).then_some(()),
            _ => None,
        }
    };
    share(&mut x, true, true);
    hear(&mut [&mut x, &mut y], &pair.ry, status("At lunch"));
    share(&mut x, true, false);
    hear(&mut [&mut x, &mut y], &pair.ry, status(""));
    assert_eq!(x.profile.status(), "At lunch", "the own page keeps it");
    drop((x, y));
    pair.end();
}

#[test]
fn a_failed_save_shows_friends_nothing_new() {
    let (pair, left, _) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    share(&mut x, false, true);
    x.profile.dir = pair.a.dir.join("absent");
    share(&mut x, true, false);
    let shares = x.profile.shares();
    assert!(
        !shares.picture && !shares.status,
        "neither old nor new shows more"
    );
    let name = |event| match event {
        Tell::NameSaved { result, .. } => Some(result),
        _ => None,
    };
    let _ = pair.rx.try_iter().count();
    let rename = |x: &mut Worker<'_>, value: &str| {
        x.command(Ask::SetName {
            ticket: Ticket(1),
            value: value.into(),
        });
        pair.rx.try_iter().find_map(name).unwrap()
    };
    assert_eq!(
        rename(&mut x, "East"),
        Err(ProfileProblem::StorageUnavailable)
    );
    assert_eq!(x.profile.name(), "North");
    x.profile.dir = pair.a.dir.clone();
    for wrong in ["", "  ", "two\nlines", "\u{202e}htroN", "\u{2800}\u{3164}"] {
        assert_eq!(rename(&mut x, wrong), Err(ProfileProblem::NameNotValid));
    }
    let key = x.profile.identity.public_key().to_vec();
    assert_eq!(rename(&mut x, " East "), Ok("East".into()));
    assert!(x.profile.identity.public_key() == key);
    drop(x);
    let x = start(&pair.a, None);
    assert_eq!(x.profile.name(), "East");
    // The stricter choice was in effect and went to disk with the name.
    let (picture, status) = (false, false);
    let hidden = Shares {
        picture,
        status,
        ..Shares::default()
    };
    assert_eq!(x.profile.shares(), hidden);
    drop(x);
    pair.end();
}

#[test]
fn a_call_keeps_the_connection_for_itself() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    choose(&mut x, pair.file("a.png", &[4, 10]));
    hear(&mut [&mut x], &pair.rx, saved).unwrap();
    pair.connect(&mut x, &mut y);
    let ticket = Ticket(9);
    let ask = Ask::Call { chat: CHAT, ticket };
    pair.a.out.audio.stop_if_needed(&ask);
    x.command(ask);
    let both = &mut [&mut x, &mut y];
    hear(both, &pair.ry, given("North"));
    let end = Instant::now() + Duration::from_millis(300);
    while Instant::now() < end {
        step(&mut x);
        step(&mut y);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(x.media.is_some() && y.media.is_some());
    assert!(!pair.ry.try_iter().any(|e| color(Some(CHAT))(e).is_some()));
    // The same connection delivers it after the call.
    x.command(Ask::EndCall(crate::link::CallId::Mine(ticket)));
    let limit = until();
    let shown = loop {
        for w in [&mut x, &mut y] {
            w.pump_audio();
            step(w);
        }
        if let Some(found) = pair.ry.try_iter().find_map(color(Some(CHAT))) {
            break found;
        }
        assert!(Instant::now() < limit);
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(shown, Some(10));
    drop((x, y));
    pair.end();
}

#[test]
fn choices_about_a_friend_survive_a_restart_and_stay_on_this_computer() {
    let (pair, left, right) = Pair::new();
    let mut x = start(&pair.a, Some(left));
    let mut y = start(&pair.b, Some(right));
    pair.connect(&mut x, &mut y);
    let ticket = Ticket(1);
    for change in [
        Management::Favorite(true),
        Management::OnlineAlert(true),
        Management::Note("Owes me lunch".into()),
    ] {
        let chat = CHAT;
        x.command(Ask::Manage {
            chat,
            ticket,
            change,
        });
    }
    let chosen = |event| match event {
        Tell::Chats(list) if !list[0].note.is_empty() => {
            Some((list[0].favorite, list[0].online_alert, list[0].note.clone()))
        }
        _ => None,
    };
    let wanted = (true, true, "Owes me lunch".to_owned());
    assert_eq!(hear(&mut [&mut x], &pair.rx, chosen), wanted);
    // The new name arrives after everything that was sent before it.
    let value = "West".into();
    x.command(Ask::SetName { ticket, value });
    let renamed = |event| match event {
        Tell::Chats(list) => {
            let chat = &list[0];
            assert!(!chat.favorite && !chat.online_alert && chat.note.is_empty());
            (chat.given == "West").then_some(())
        }
        _ => None,
    };
    hear(&mut [&mut x, &mut y], &pair.ry, renamed);
    drop(x);
    let _ = pair.rx.try_iter().count();
    let mut x = start(&pair.a, None);
    // Sent when a profile is opened.
    x.chats();
    assert_eq!(hear(&mut [&mut x], &pair.rx, chosen), wanted);
    drop((x, y));
    pair.end();
}
