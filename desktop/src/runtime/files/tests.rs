use super::super::vault::{Secret, hex, private_directory};
use super::*;
use damson_core::{
    history::{Content, FileStatus, History},
    sqlite::EncryptedRecords,
};
use damson_transport::{Event, Identity, Role};
use std::fs;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;

const PEER: PeerId = PeerId(7);
const CHAT: ChatId = ChatId(0);

struct Folder(PathBuf);
impl Folder {
    fn new() -> Self {
        let folder = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        private_directory(&folder, true).unwrap();
        Self(folder.canonicalize().unwrap())
    }
    fn count(&self) -> usize {
        fs::read_dir(&self.0).unwrap().count()
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Side {
    files: Transfers,
    pictures: Pictures,
    downloads: Downloads,
    session: Option<Session>,
    store: Store,
    root: Folder,
    key: Secret,
    out: Output,
    events: Receiver<Tell>,
    last: Option<RowId>,
    counter: u64,
    limited: bool,
    texts: usize,
}
fn profile(name: &str) -> Identity {
    use aws_lc_rs::signature::{ML_DSA_65_SIGNING, PqdsaKeyPair};
    let pair = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
    let data = pair.to_pkcs8v1().unwrap();
    Identity::from_pkcs8(data.as_ref(), name).unwrap()
}
fn pair() -> (Side, Side) {
    let a = profile("North");
    let b = profile("South");
    let secret = random::<32>().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client =
        TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
            .unwrap();
    let server = listener.accept().unwrap().0;
    let (a, b) = thread::scope(|scope| {
        let job = scope.spawn(|| {
            Session::reconnect(
                client,
                Role::Client,
                &a,
                PEER,
                b.public_key(),
                &secret,
                until(),
            )
            .unwrap()
        });
        let other = Session::reconnect(
            server,
            Role::Server,
            &b,
            PEER,
            a.public_key(),
            &secret,
            until(),
        )
        .unwrap();
        (job.join().unwrap(), other)
    });
    (Side::new(a), Side::new(b))
}
impl Side {
    fn new(session: Session) -> Self {
        let root = Folder::new();
        let key = Secret::new(random().unwrap());
        let store = Store::create(
            &root.0.join("history"),
            EncryptedRecords::new(&key).unwrap(),
        )
        .unwrap();
        let (events, rx) = mpsc::sync_channel(256);
        let out = Output {
            audio: Default::default(),
            events,
            wake: Box::new(|| {}),
        };
        Self {
            files: Transfers::default(),
            pictures: Pictures::new(root.0.clone(), Secret::new(random().unwrap())),
            downloads: Downloads::Never,
            session: Some(session),
            store,
            root,
            key,
            out,
            events: rx,
            last: None,
            counter: 0,
            limited: false,
            texts: 0,
        }
    }
    fn run(&mut self, act: impl FnOnce(&mut Transfers, &mut Context) -> ConnectionResult) {
        let mut c = Context {
            chat: CHAT,
            peer: PEER,
            root: &self.root.0,
            session: self.session.as_mut(),
            store: &mut self.store,
            pictures: &mut self.pictures,
            downloads: self.downloads,
            last: &mut self.last,
            counter: &mut self.counter,
            limited: self.limited,
            out: &self.out,
        };
        if act(&mut self.files, &mut c).is_err() {
            panic!("unexpected connection failure");
        }
    }
    fn disconnect(&mut self) {
        self.session.take();
        self.run(|f, c| {
            f.disconnected(c);
            Ok(())
        });
    }
    fn tick(&mut self) {
        self.run(|f, c| f.poll(c));
        if let Some(session) = &mut self.session
            && let Some(event) = session.poll_event(until(), &mut self.store).unwrap()
        {
            match event {
                Event::File(e) => self.run(|f, c| f.network(c, e)),
                Event::Delivered(_) | Event::Received { is_new: true, .. } => self.texts += 1,
                _ => panic!("unexpected receipt"),
            }
        }
    }
    fn send(&mut self, path: &Path) {
        self.run(|f, c| {
            match attachment(c.root, path) {
                Ok(source) => f.select(c, Ticket(7), source),
                Err(why) => c.refused(Ticket(7), why),
            }
            Ok(())
        });
    }
    fn accept(&mut self, folder: &Path) {
        let id = self.files.incoming.as_ref().unwrap().id;
        self.run(|f, c| f.answer(c, id, FileAnswer::Save(folder.to_path_buf())));
    }
    fn ask(&mut self) -> OfferId {
        let offer = self.files.incoming.as_ref().unwrap().id;
        assert!(
            self.events
                .try_iter()
                .any(|e| matches!(e,Tell::FileOffer{offer:id,..} if id==offer))
        );
        offer
    }
    fn reopen(&mut self) -> Vec<FileStatus> {
        self.store = Store::open(
            &self.root.0.join("history"),
            EncryptedRecords::new(&self.key).unwrap(),
        )
        .unwrap();
        self.store
            .page(PEER, None)
            .unwrap()
            .entries
            .into_iter()
            .filter_map(|entry| match entry.unwrap().content {
                Content::File(f) => Some(f.status),
                _ => None,
            })
            .collect()
    }
    fn idle(&self) -> bool {
        let f = &self.files;
        !f.active()
            && f.incoming.is_none()
            && f.selecting.is_none()
            && f.canceled.is_none()
            && f.refused.is_none()
    }
}
fn drive(a: &mut Side, b: &mut Side, until: impl Fn(&Side, &Side) -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !until(a, b) {
        assert!(Instant::now() < end, "file event timed out");
        a.tick();
        b.tick();
        thread::sleep(Duration::from_millis(1));
    }
}
fn all_done(a: &Side, b: &Side) -> bool {
    a.idle() && b.idle()
}

const SAMPLE: &[u8] = b"private picture transfer";

fn parsed(kind: MediaKind, data: &[u8]) -> Result<Picture, FileProblem> {
    if kind != MediaKind::Picture(crate::picture::Kind::Png) || data != SAMPLE {
        return Err(FileProblem::Preview);
    }
    Ok(Picture {
        width: 1,
        height: 1,
        frames: vec![PictureFrame {
            delay_ms: 0,
            rgba: vec![255, 0, 0, 255],
        }],
    })
}

#[test]
fn viewing_saves_an_encrypted_copy_and_only_then_confirms_the_offer() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("photo.PNG");
    fs::write(&path, SAMPLE).unwrap();
    b.pictures.decoder = parsed;
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    let offer = b.ask();
    assert!(b.files.incoming.as_ref().unwrap().preparing.is_none());
    assert!(!b.root.0.join("pictures").exists());
    b.run(|f, c| f.answer(c, offer, FileAnswer::View));
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Complete]);
    assert!(
        b.reopen()
            == [FileStatus::Retained {
                width: 1,
                height: 1
            }]
    );
    let dir = b.root.0.join("pictures");
    let mut copies = fs::read_dir(dir).unwrap();
    let copy = copies.next().unwrap().unwrap().path();
    assert!(copies.next().is_none());
    assert!(!copy.to_str().unwrap().contains("photo"));
    let sealed = fs::read(copy).unwrap();
    assert!(!sealed.windows(SAMPLE.len()).any(|x| x == SAMPLE));
    assert_eq!(source.count(), 1);
}

#[test]
fn disabling_automatic_download_before_acceptance_keeps_the_offer_manual() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("photo.png");
    fs::write(&path, SAMPLE).unwrap();
    b.pictures.decoder = parsed;
    b.downloads = Downloads::Images;
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    let id = b.ask();
    assert!(b.files.incoming.as_ref().unwrap().automatic);
    b.downloads = Downloads::Never;
    b.run(|f, c| f.poll(c));
    assert!(b.files.incoming.as_ref().unwrap().preparing.is_none());
    assert!(b.files.download.is_none());
    b.run(|f, c| f.answer(c, id, FileAnswer::Decline));
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Stopped]);
    assert!(b.reopen().is_empty());
}

#[test]
fn automatic_pictures_wait_for_the_decoder_without_a_save_error() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("photo.png");
    fs::write(&path, SAMPLE).unwrap();
    b.pictures.decoder = parsed;
    b.downloads = Downloads::Images;
    let active = b
        .pictures
        .receive(FileName::new("other.png").unwrap(), 1)
        .unwrap();
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    b.tick();
    assert!(
        !b.events
            .try_iter()
            .any(|e| matches!(e, Tell::FileNotSaved { .. }))
    );
    assert!(b.files.download.is_none());
    drop(active);
    drive(&mut a, &mut b, all_done);
    assert!(matches!(
        b.reopen().as_slice(),
        [FileStatus::Retained { .. }]
    ));
    assert!(a.reopen() == [FileStatus::Complete]);
}

#[test]
fn automatic_pictures_leave_space_for_manual_view() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("photo.png");
    fs::write(&path, SAMPLE).unwrap();
    let photos = b.root.0.join("pictures");
    private_directory(&photos, true).unwrap();
    fs::File::create(photos.join("existing"))
        .unwrap()
        .set_len(192 * 1024 * 1024)
        .unwrap();
    b.pictures.decoder = parsed;
    b.downloads = Downloads::Images;
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    let id = b.ask();
    assert!(b.files.incoming.as_ref().unwrap().preparing.is_some());
    let destination = Folder::new();
    b.accept(&destination.0);
    assert!(b.events.try_iter().any(|e| matches!(e,
        Tell::FileNotSaved { offer, why: FileProblem::Busy, .. } if offer == id
    )));
    drive(&mut a, &mut b, |_, b| {
        b.files
            .incoming
            .as_ref()
            .is_none_or(|o| o.preparing.is_none())
    });
    assert!(b.files.incoming.as_ref().is_some_and(|o| !o.automatic));
    assert!(b.files.download.is_none());
    assert!(
        !b.events
            .try_iter()
            .any(|e| matches!(e, Tell::FileNotSaved { .. }))
    );
    b.run(|f, c| f.answer(c, id, FileAnswer::View));
    drive(&mut a, &mut b, all_done);
    assert!(matches!(
        b.reopen().as_slice(),
        [FileStatus::Retained { .. }]
    ));
    assert!(a.reopen() == [FileStatus::Complete]);
}

#[test]
fn picture_quota_keeps_manual_save_available_without_a_receipt() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let destination = Folder::new();
    let photos = b.root.0.join("pictures");
    private_directory(&photos, true).unwrap();
    fs::File::create(photos.join("existing"))
        .unwrap()
        .set_len(256 * 1024 * 1024)
        .unwrap();
    let path = source.0.join("photo.png");
    fs::write(&path, SAMPLE).unwrap();
    b.downloads = Downloads::Images;
    b.pictures.decoder = parsed;
    a.send(&path);
    drive(&mut a, &mut b, |_, b| {
        b.files
            .incoming
            .as_ref()
            .is_some_and(|o| o.preparing.is_none())
    });
    assert!(b.events.try_iter().any(|e| matches!(
        e,
        Tell::FileNotSaved {
            why: FileProblem::PictureStorage,
            ..
        }
    )));
    assert!(b.files.download.is_none());
    assert!(b.files.incoming.as_ref().is_some_and(|o| !o.automatic));
    assert!(a.files.upload.is_some());
    b.accept(&destination.0);
    drive(&mut a, &mut b, all_done);
    assert_eq!(fs::read(destination.0.join("photo.png")).unwrap(), SAMPLE);
    assert!(a.reopen() == [FileStatus::Complete]);
    assert!(b.reopen() == [FileStatus::Complete]);
}

#[test]
fn a_busy_decoder_stops_receipt_without_disabling_the_next_preview() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("photo.png");
    fs::write(&path, SAMPLE).unwrap();
    b.downloads = Downloads::Images;
    b.pictures.decoder = |_, _| Err(FileProblem::Busy);
    a.send(&path);
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Stopped]);
    assert!(b.reopen() == [FileStatus::Stopped]);
    assert_eq!(fs::read_dir(b.root.0.join("pictures")).unwrap().count(), 0);
    assert!(b.events.try_iter().any(|e| matches!(
        e,
        Tell::Row {
            chat: CHAT,
            row: Row {
                body: Body::File {
                    state: FileState::Stopped(Some(FileProblem::Write)),
                    ..
                },
                ..
            }
        }
    )));

    b.pictures.decoder = parsed;
    a.send(&path);
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Stopped, FileStatus::Complete]);
    assert!(matches!(
        b.reopen().as_slice(),
        [FileStatus::Stopped, FileStatus::Retained { .. }]
    ));
    assert_eq!(fs::read_dir(b.root.0.join("pictures")).unwrap().count(), 1);
}

#[test]
fn resending_a_failed_preview_leaves_a_manual_save_offer() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let destination = Folder::new();
    let path = source.0.join("holiday.png");
    let bytes = b"no preview";
    fs::write(&path, bytes).unwrap();
    b.pictures.decoder = parsed;
    b.downloads = Downloads::Images;
    a.send(&path);
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Stopped]);

    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    let pending = b.files.incoming.as_ref().unwrap();
    assert!(!pending.automatic && pending.preparing.is_none());
    assert_eq!(destination.count(), 0);
    b.accept(&destination.0);
    drive(&mut a, &mut b, all_done);
    assert_eq!(fs::read(destination.0.join("holiday.png")).unwrap(), bytes);
    for side in [&mut a, &mut b] {
        assert!(side.reopen() == [FileStatus::Stopped, FileStatus::Complete]);
    }

    // A replacement with a different size is a new candidate for automatic receipt.
    fs::write(&path, SAMPLE).unwrap();
    a.send(&path);
    drive(&mut a, &mut b, all_done);
    assert!(matches!(
        b.reopen().last(),
        Some(FileStatus::Retained { .. })
    ));
}

#[test]
fn videos_wait_for_acceptance_unless_all_media_are_enabled() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("sample.MP4");
    fs::write(&path, SAMPLE).unwrap();
    let settings = MediaSettings::default();
    assert_eq!(settings.downloads, Downloads::Never);
    for downloads in [settings.downloads, Downloads::Images] {
        b.downloads = downloads;
        a.send(&path);
        drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        assert!(b.files.incoming.as_ref().unwrap().preparing.is_none());
        let offer = b.ask();
        b.run(|f, c| f.answer(c, offer, FileAnswer::Decline));
        drive(&mut a, &mut b, all_done);
    }
    assert!(a.reopen() == [FileStatus::Stopped; 2]);
    assert!(b.reopen().is_empty());
    assert!(!b.root.0.join("pictures").try_exists().unwrap());
    let movie = FileName::new("sample.MP4").unwrap();
    assert_eq!(
        automatic(Downloads::All, &movie, 1),
        crate::clips_supported()
    );
    assert!(!automatic(
        Downloads::All,
        &movie,
        crate::picture::MAX_INPUT as u64 + 1
    ));
    assert!(!automatic(
        Downloads::All,
        &FileName::new("sample.mp4.exe").unwrap(),
        1
    ));
}

#[test]
fn oversized_images_wait_for_approval_even_with_all_media_enabled() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("photo.png");
    let limit = crate::picture::MAX_INPUT as u64;
    let name = FileName::new("photo.png").unwrap();
    assert_eq!(
        automatic(Downloads::All, &name, limit),
        crate::previews_supported()
    );
    fs::File::create(&path).unwrap().set_len(limit + 1).unwrap();
    b.downloads = Downloads::All;
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    let pending = b.files.incoming.as_ref().unwrap();
    assert!(!pending.automatic);
    assert!(pending.preparing.is_none());
    let offer = b.ask();
    b.run(|f, c| f.answer(c, offer, FileAnswer::Decline));
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Stopped]);
    assert!(b.reopen().is_empty());
    assert!(!b.root.0.join("pictures").try_exists().unwrap());
}

#[test]
fn automatic_download_requires_an_eligible_offer_and_a_successful_decode() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    b.pictures.decoder = parsed;
    b.downloads = Downloads::Images;
    for name in ["notes.txt", "moving.gif", "image.png.exe"] {
        let path = source.0.join(name);
        fs::write(&path, SAMPLE).unwrap();
        a.send(&path);
        drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        assert!(b.files.incoming.as_ref().unwrap().preparing.is_none());
        let offer = b.ask();
        b.run(|f, c| f.answer(c, offer, FileAnswer::Decline));
        drive(&mut a, &mut b, all_done);
    }
    for (name, downloads) in [("bad.png", Downloads::Images), ("bad.gif", Downloads::All)] {
        let path = source.0.join(name);
        fs::write(&path, b"wrong type").unwrap();
        b.downloads = downloads;
        a.send(&path);
        drive(&mut a, &mut b, all_done);
        assert!(b.events.try_iter().any(|e| matches!(
            e,
            Tell::Row {
                row: Row {
                    body: Body::File {
                        state: FileState::Stopped(Some(FileProblem::Preview)),
                        ..
                    },
                    ..
                },
                ..
            }
        )));
    }
    assert!(a.reopen() == [FileStatus::Stopped; 5]);
    assert!(b.reopen() == [FileStatus::Stopped; 2]);
    assert_eq!(fs::read_dir(b.root.0.join("pictures")).unwrap().count(), 0);
}

#[test]
fn simultaneous_files_need_acceptance_and_leave_confirmed_history() {
    let (mut a, mut b) = pair();
    let left = Folder::new();
    let right = Folder::new();
    let path = |f: &Folder| f.0.join("report.txt");
    let one = vec![7u8; 256_111];
    let two = vec![13u8; 99_103];
    fs::write(path(&left), &one).unwrap();
    fs::write(path(&right), &two).unwrap();
    a.store.save_draft(PEER, "draft").unwrap();
    a.send(&path(&left));
    b.send(&path(&right));
    drive(&mut a, &mut b, |a, b| {
        a.files.incoming.is_some() && b.files.incoming.is_some()
    });
    for side in [&mut a, &mut b] {
        let _ = side.ask();
        assert_eq!(side.files.upload.as_ref().unwrap().sent, 0);
        assert!(side.reopen() == [FileStatus::Unconfirmed]);
    }
    assert_eq!(a.store.draft(PEER).unwrap().as_deref(), Some("draft"));
    a.accept(&left.0);
    b.accept(&right.0);
    drive(&mut a, &mut b, |a, b| {
        a.files.upload.as_ref().is_some_and(|u| u.sent > 0)
            && b.files.upload.as_ref().is_some_and(|u| u.sent > 0)
    });
    a.session
        .as_mut()
        .unwrap()
        .send("also text".into(), until(), &mut a.store)
        .unwrap();
    drive(&mut a, &mut b, |a, b| {
        all_done(a, b) && a.texts == 1 && b.texts == 1
    });
    for side in [&mut a, &mut b] {
        assert!(side.reopen() == [FileStatus::Complete, FileStatus::Complete]);
        assert!(side.events.try_iter().any(|e|matches!(e,Tell::Row{row:Row{body:Body::File{mine:false,state:FileState::Saved(Some(ref name)),..},..},..} if name=="report (2).txt")));
    }
    assert_eq!((left.count(), right.count()), (2, 2));
    assert!(fs::read(path(&left)).unwrap() == one);
    assert!(fs::read(path(&right)).unwrap() == two);
    assert!(fs::read(left.0.join("report (2).txt")).unwrap() == two);
    assert!(fs::read(right.0.join("report (2).txt")).unwrap() == one);
}

#[test]
fn stale_clicks_cannot_accept_or_cancel_a_later_offer() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let out = Folder::new();
    let path = source.0.join("empty");
    fs::write(&path, []).unwrap();
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    let old = b.ask();
    let row = a.last.unwrap();
    b.run(|f, c| f.answer(c, old, FileAnswer::Decline));
    drive(&mut a, &mut b, all_done);
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    assert!(b.ask() != old);
    b.run(|f, c| f.answer(c, old, FileAnswer::Save(out.0.clone())));
    a.run(|f, c| f.stop(c, row));
    assert!(b.files.incoming.as_ref().unwrap().preparing.is_none());
    assert!(b.reopen().is_empty() && out.count() == 0);
    b.accept(&out.0.join("missing"));
    drive(&mut a, &mut b, |_, b| {
        b.files.incoming.as_ref().unwrap().preparing.is_none()
    });
    assert!(b.events.try_iter().any(|e| matches!(
        e,
        Tell::FileNotSaved {
            why: FileProblem::Folder,
            ..
        }
    )));
    assert!(b.reopen().is_empty());
    b.accept(&out.0);
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Stopped, FileStatus::Complete]);
    assert!(b.reopen() == [FileStatus::Complete]);
    assert!(fs::read(out.0.join("empty")).unwrap().is_empty());
}

#[test]
fn cancel_or_disconnect_before_the_end_never_publishes() {
    for stop in 0..3 {
        let (mut a, mut b) = pair();
        let source = Folder::new();
        let out = Folder::new();
        let path = source.0.join("file");
        fs::write(&path, vec![42; 234_567]).unwrap();
        a.send(&path);
        drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        b.accept(&out.0);
        drive(&mut a, &mut b, |a, _| {
            a.files.upload.as_ref().unwrap().written > 0
        });
        match stop {
            0 => a.run(|f, c| f.stop(c, c.last.unwrap())),
            1 => b.run(|f, c| f.stop(c, c.last.unwrap())),
            _ => {
                a.disconnect();
                b.disconnect();
            }
        }
        drive(&mut a, &mut b, all_done);
        assert!(a.reopen() == [FileStatus::Stopped]);
        assert!(b.reopen() == [FileStatus::Stopped]);
        assert_eq!(out.count(), 0);
    }
}

#[test]
fn a_call_elsewhere_on_either_side_or_both_never_blocks_a_file() {
    let source = Folder::new();
    let path = source.0.join("file");
    for (sender, recipient) in [(true, false), (false, true), (true, true)] {
        for size in [1, 4096, 65_536, 131_073] {
            let (mut a, mut b) = pair();
            (a.limited, b.limited) = (sender, recipient);
            let out = Folder::new();
            let bytes: Vec<u8> = (0..size).map(|n| (n % 251) as u8).collect();
            fs::write(&path, &bytes).unwrap();
            a.send(&path);
            drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
            b.accept(&out.0);
            drive(&mut a, &mut b, |a, b| {
                if let Some(u) = a.files.upload.as_ref().filter(|_| sender) {
                    assert!(u.sent - u.written <= 2 * 4096, "upload ignored the limit");
                }
                all_done(a, b)
            });
            assert!(a.reopen() == [FileStatus::Complete]);
            assert!(b.reopen() == [FileStatus::Complete]);
            assert!(fs::read(out.0.join("file")).unwrap() == bytes);
        }
    }
}

#[test]
fn pending_progress_is_discarded_on_stop_or_disconnect_and_flushed_on_hangup() {
    let source = Folder::new();
    let path = source.0.join("file");
    fs::write(&path, vec![42; 1_234_567]).unwrap();
    for stop in 0..4 {
        let (mut a, mut b) = pair();
        b.limited = true;
        let out = Folder::new();
        a.send(&path);
        drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        b.accept(&out.0);
        drive(&mut a, &mut b, |a, b| {
            let told = a.files.upload.as_ref().unwrap().written;
            b.files.download.as_ref().is_some_and(|d| {
                matches!(d.receipt.state, FileState::Transferring(n) if told > 0 && n > told + 32_768)
            })
        });
        match stop {
            0 => a.run(|f, c| f.stop(c, c.last.unwrap())),
            1 => b.run(|f, c| f.stop(c, c.last.unwrap())),
            2 => {
                a.disconnect();
                b.disconnect();
            }
            _ => b.limited = false,
        }
        drive(&mut a, &mut b, all_done);
        let (status, files) = if stop == 3 {
            (FileStatus::Complete, 1)
        } else {
            (FileStatus::Stopped, 0)
        };
        assert!(a.reopen() == [status]);
        assert!(b.reopen() == [status]);
        assert_eq!(out.count(), files);
        if stop < 2 {
            // Stopping a transfer leaves the session available for a new offer.
            a.send(&path);
            drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        }
    }
}

#[test]
fn disconnect_after_complete_keeps_the_file_but_cannot_deliver_a_receipt() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let out = Folder::new();
    let path = source.0.join("file");
    fs::write(&path, b"complete file").unwrap();
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    b.accept(&out.0);
    drive(&mut a, &mut b, |_, b| {
        b.files
            .download
            .as_ref()
            .is_some_and(|d| d.receipt.state == FileState::Finishing)
    });
    b.run(|f, c| f.stop(c, c.last.unwrap()));
    a.disconnect();
    b.disconnect();
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Unconfirmed]);
    assert!(b.reopen() == [FileStatus::Complete]);
    assert_eq!(fs::read(out.0.join("file")).unwrap(), b"complete file");
}

#[test]
fn source_changes_during_consent_stop_the_transfer() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let out = Folder::new();
    let path = source.0.join("file");
    fs::write(&path, b"original").unwrap();
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    fs::write(&path, b"changed").unwrap();
    b.accept(&out.0);
    drive(&mut a, &mut b, all_done);
    assert!(a.reopen() == [FileStatus::Stopped]);
    assert!(b.reopen() == [FileStatus::Stopped]);
    assert_eq!(out.count(), 0);
}

impl Side {
    fn send_selected(&mut self, source: &Selection) {
        self.run(|f, c| {
            f.select(c, Ticket(7), source.clone());
            Ok(())
        });
    }
    fn outcome(&self) -> Option<Result<(), FileProblem>> {
        self.events.try_iter().find_map(|e| match e {
            Tell::FileSent { .. } => Some(Ok(())),
            Tell::FileRefused { why, .. } => Some(Err(why)),
            _ => None,
        })
    }
}

#[test]
fn a_file_replaced_or_edited_after_selection_is_never_offered() {
    let changes: [fn(&Path); 4] = [
        |path| {
            let other = path.with_extension("new");
            fs::write(&other, b"a different file").unwrap();
            fs::rename(other, path).unwrap();
        },
        |path| {
            fs::rename(path, path.with_extension("old")).unwrap();
            fs::write(path, b"chosen").unwrap();
        },
        |path| fs::write(path, b"chosen and edited").unwrap(),
        |path| fs::remove_file(path).unwrap(),
    ];
    for (i, change) in changes.into_iter().enumerate() {
        let (mut a, mut b) = pair();
        let source = Folder::new();
        let path = source.0.join("file");
        fs::write(&path, b"chosen").unwrap();
        let selection = measure(&path).unwrap();
        change(&path);
        a.send_selected(&selection);
        drive(&mut a, &mut b, all_done);
        assert!(matches!(a.outcome(), Some(Err(_))), "change {i}");
        assert!(b.events.try_recv().is_err(), "change {i}");
        assert!(a.reopen().is_empty() && b.reopen().is_empty(), "change {i}");
    }
}

#[cfg(unix)]
#[test]
fn a_change_of_permissions_alone_keeps_the_selection() {
    use std::os::unix::fs::PermissionsExt;
    let (mut a, mut b) = pair();
    let (source, out) = (Folder::new(), Folder::new());
    let path = source.0.join("file");
    fs::write(&path, b"chosen").unwrap();
    let selection = measure(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    a.send_selected(&selection);
    drive(&mut a, &mut b, |a, b| {
        b.files.incoming.is_some() || a.idle()
    });
    assert!(b.files.incoming.is_some(), "refused: {:?}", a.outcome());
    b.accept(&out.0);
    drive(&mut a, &mut b, all_done);
    assert_eq!(fs::read(out.0.join("file")).unwrap(), b"chosen");
}

#[test]
fn one_selection_can_be_sent_again_from_its_beginning() {
    let (mut a, mut b) = pair();
    let (source, first, second) = (Folder::new(), Folder::new(), Folder::new());
    let path = source.0.join("file");
    let data: Vec<u8> = (0..1_000_000u32).map(|n| (n % 251) as u8).collect();
    fs::write(&path, &data).unwrap();
    let selection = measure(&path).unwrap();
    a.send_selected(&selection);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    assert_eq!(a.outcome(), Some(Ok(())));
    // A busy transfer refuses the same selection without spoiling it.
    a.send_selected(&selection);
    assert_eq!(a.outcome(), Some(Err(FileProblem::Busy)));
    b.accept(&first.0);
    drive(&mut a, &mut b, |a, _| {
        a.files.upload.as_ref().unwrap().written > 0
    });
    let row = a.files.upload.as_ref().unwrap().receipt.id;
    a.run(|f, c| f.stop(c, row));
    drive(&mut a, &mut b, all_done);
    assert_eq!(first.count(), 0);
    a.send_selected(&selection);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    b.accept(&second.0);
    drive(&mut a, &mut b, all_done);
    assert!(fs::read(second.0.join("file")).unwrap() == data);
}

/// Ask the system which files this process still has open.
#[cfg(target_os = "macos")]
#[test]
fn stopping_or_disconnecting_closes_the_source() {
    use std::os::unix::fs::MetadataExt;
    for disconnect in [false, true] {
        let (mut a, mut b) = pair();
        let source = Folder::new();
        let path = source.0.join("file");
        fs::write(&path, b"chosen").unwrap();
        let meta = path.metadata().unwrap();
        let open = || {
            let files = fs::read_dir("/dev/fd").unwrap().flatten();
            // Opening an entry duplicates the descriptor, so this sees the file itself.
            let file = |f: fs::DirEntry| fs::File::open(f.path())?.metadata();
            let mut files = files.filter_map(|f| file(f).ok());
            files.any(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino()))
        };
        let selection = measure(&path).unwrap();
        a.send_selected(&selection);
        drop(selection);
        drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        assert!(open());
        if disconnect {
            a.disconnect();
        } else {
            let row = a.files.upload.as_ref().unwrap().receipt.id;
            a.run(|f, c| f.stop(c, row));
            drive(&mut a, &mut b, all_done);
        }
        let end = Instant::now() + Duration::from_secs(5);
        while open() {
            assert!(Instant::now() < end, "still open, disconnect {disconnect}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn a_private_or_oversized_source_is_refused_before_any_offer() {
    let (mut a, mut b) = pair();
    let folder = Folder::new();
    let path = folder.0.join("large");
    fs::File::create(&path)
        .unwrap()
        .set_len(damson_core::file::MAX_FILE_BYTES + 1)
        .unwrap();
    let inside = a.root.0.join("private");
    fs::write(&inside, []).unwrap();
    for (p, expected) in [
        (&path, FileProblem::TooLarge),
        (&inside, FileProblem::NotAFile),
        (&folder.0, FileProblem::NotAFile),
    ] {
        a.send(p);
        drive(&mut a, &mut b, all_done);
        assert!(
            a.events
                .try_iter()
                .any(|e| matches!(e,Tell::FileRefused{why,..} if why==expected))
        );
    }
    assert!(b.events.try_recv().is_err());
    assert!(a.reopen().is_empty() && b.reopen().is_empty());
}

#[test]
fn closing_immediately_after_save_waits_for_the_scratch_file() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let out = Folder::new();
    let path = source.0.join("file");
    fs::write(&path, b"example").unwrap();
    a.send(&path);
    drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
    b.accept(&out.0);
    // Deliberately skip the poll that would accept the file on the wire.
    b.disconnect();
    assert!(b.files.disk_active());
    let limit = until();
    while b.files.disk_active() {
        assert!(Instant::now() < limit);
        b.tick();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(out.count(), 0);
    assert!(b.reopen().is_empty());
}

#[test]
fn rapid_offers_are_limited_before_sending_or_recording() {
    let (mut a, mut b) = pair();
    let source = Folder::new();
    let path = source.0.join("example");
    fs::write(&path, []).unwrap();
    for _ in 0..OFFER_LIMIT {
        a.send(&path);
        drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        let id = b.ask();
        b.run(|f, c| f.answer(c, id, FileAnswer::Decline));
        drive(&mut a, &mut b, all_done);
    }
    a.send(&path);
    assert!(a.events.try_iter().any(|e| matches!(
        e,
        Tell::FileRefused {
            why: FileProblem::Busy,
            ..
        }
    )));
    assert!(a.idle() && b.idle());
    assert_eq!(a.reopen().len(), OFFER_LIMIT);
    assert!(b.reopen().is_empty());
}

#[test]
fn text_can_wait_for_queued_bytes_until_stop_is_acknowledged() {
    for cancel_at_sender in [true, false] {
        let (mut a, mut b) = pair();
        let source = Folder::new();
        let out = Folder::new();
        let path = source.0.join("file");
        fs::write(&path, vec![8; 100_000]).unwrap();
        a.send(&path);
        drive(&mut a, &mut b, |_, b| b.files.incoming.is_some());
        assert!(!a.files.queued_bytes());
        assert_eq!(a.files.text_timeout(), Duration::from_secs(5));
        b.accept(&out.0);
        drive(&mut a, &mut b, |a, _| {
            a.files.upload.as_ref().is_some_and(|u| u.sent > 0)
        });
        assert!(a.files.queued_bytes() && b.files.queued_bytes());
        assert_eq!(a.files.text_timeout(), Duration::from_secs(45));
        assert_eq!(b.files.text_timeout(), Duration::from_secs(45));
        let side = if cancel_at_sender { &mut a } else { &mut b };
        side.run(|f, c| f.stop(c, c.last.unwrap()));
        assert!(side.files.queued_bytes());
        assert_eq!(side.files.text_timeout(), Duration::from_secs(45));
        drive(&mut a, &mut b, all_done);
        assert!(!a.files.queued_bytes() && !b.files.queued_bytes());
        assert_eq!(a.files.text_timeout(), Duration::from_secs(5));
        assert_eq!(b.files.text_timeout(), Duration::from_secs(5));
        assert_eq!(out.count(), 0);
    }
}

mod rules;
