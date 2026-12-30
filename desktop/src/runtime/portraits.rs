//! Profile pictures. One thread owns the encrypted copies in the profile folder
//! and has them decoded in the isolated helper, so the worker never waits for it.
use super::{
    Worker, deadline,
    files::{self, decoder},
    profile::{Friend, Opened},
    vault::{self, Secret, hex},
};
use crate::link::{Bond, ChatId, FileProblem, Picture, ProfileProblem, Tell, Ticket};
use crate::picture::{
    Kind, MAX_INPUT, MAX_PORTRAIT, MAX_PORTRAIT_PIXELS, PORTRAIT_SIDE, portrait_kind,
};
use damson_core::{
    PeerId,
    details::{Details, PictureId},
};
use damson_transport::{ProfileEvent, digest};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const OWN: &str = "own";
/// A picture that was chosen right before closing is still stored.
const DRAIN: Duration = Duration::from_secs(6);
/// Pictures that one friend can have fetched, decoded and stored in `WINDOW`.
const MOST: u8 = 4;
const WINDOW: Duration = Duration::from_secs(60);
/// The helper can fail for reasons that have nothing to do with the picture.
const AGAIN: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 60_000 });
const SOON: Duration = Duration::from_millis(200);

type Result<T> = std::result::Result<T, FileProblem>;

/// The isolated helper, replaced in tests.
#[derive(Clone, Copy)]
pub(super) struct Codec {
    /// Any PNG, JPEG or GIF to a square PNG or GIF without metadata.
    pub make: fn(&[u8]) -> Result<Vec<u8>>,
    pub show: fn(Kind, &[u8]) -> Result<Picture>,
}

pub(super) const HELPER: Codec = Codec {
    make: decoder::portrait,
    show: decoder::decode,
};

struct Own {
    id: PictureId,
    bytes: Arc<[u8]>,
    /// None if the helper could not decode it now. Friends still receive it.
    picture: Option<Arc<Picture>>,
}

enum Job {
    /// Load all copies. Delete everything that belongs to no current friend.
    Open(Vec<PeerId>),
    /// Use this file, or no picture.
    Choose(Ticket, Option<PathBuf>),
    Keep(PeerId, PictureId, Vec<u8>),
    Forget(PeerId),
}

enum Done {
    Own(Option<Own>),
    Chosen(Ticket, Result<Option<Own>>),
    Friend(PeerId, PictureId, Option<Arc<Picture>>),
    /// Sent once after each job.
    Finished,
}

pub(super) struct Portraits {
    jobs: Option<Sender<Job>>,
    done: Receiver<Done>,
    pending: usize,
    /// Stop loading copies that nobody will see any more.
    closing: Arc<AtomicBool>,
    /// None until the stored copy was read. Friends are told nothing before,
    /// because no picture means that they delete theirs.
    own: Option<Option<Own>>,
    /// Set as soon as the stored copies of all friends are known.
    ready: bool,
    /// The picture of a friend that is stored, being stored or not usable.
    known: HashMap<PeerId, PictureId>,
    /// Friends with a picture that is being decoded and stored.
    keeping: HashSet<PeerId>,
    /// Pictures fetched since the start of the window. A new connection does
    /// not start another one.
    turns: HashMap<PeerId, (Instant, u8)>,
    /// When to compare a friend's picture again.
    later: HashMap<PeerId, Instant>,
    /// Pictures that could not be shown once. The second time is final.
    failed: HashMap<PeerId, PictureId>,
}

struct Shelf {
    /// Folder of all profiles, from which no file can be chosen.
    root: PathBuf,
    dir: PathBuf,
    key: Secret,
    codec: Codec,
}

fn write_problem(why: ProfileProblem) -> FileProblem {
    match why {
        ProfileProblem::DiskFull => FileProblem::Full,
        _ => FileProblem::Write,
    }
}

fn identify(bytes: &[u8]) -> PictureId {
    PictureId {
        digest: digest(bytes),
        size: bytes.len() as u32,
    }
}

impl Shelf {
    fn context(name: &str) -> Vec<u8> {
        format!("damson/portrait/1/{name}").into_bytes()
    }

    fn read(&self, name: &str) -> Option<Zeroizing<Vec<u8>>> {
        let limit = MAX_PORTRAIT + vault::OVERHEAD;
        let bytes = vault::read(&self.dir.join(name), &self.key, &Self::context(name), limit);
        bytes.ok().filter(|bytes| !bytes.is_empty())
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if !self.dir.try_exists().map_err(|_| FileProblem::Write)? {
            vault::private_directory(&self.dir, true).map_err(write_problem)?;
        }
        vault::private_directory(&self.dir, false).map_err(write_problem)?;
        vault::write(
            &self.dir.join(name),
            &self.key,
            &Self::context(name),
            Zeroizing::new(bytes.to_vec()),
        )
        .map_err(write_problem)
    }

    fn remove(&self, name: &str) -> Result<()> {
        match fs::remove_file(self.dir.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(FileProblem::Write),
            _ => Ok(()),
        }
    }

    /// Leftovers of an interrupted write and copies of former friends.
    fn sweep(&self, names: &[String]) {
        if vault::private_directory(&self.dir, false).is_err() {
            return;
        }
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let known = name
                .to_str()
                .is_some_and(|n| n == OWN || names.iter().any(|k| k == n));
            if !known && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn show(&self, bytes: &[u8]) -> Result<Arc<Picture>> {
        let kind = portrait_kind(bytes).ok_or(FileProblem::Preview)?;
        let mut picture = (self.codec.show)(kind, bytes)?;
        if picture.width != picture.height || picture.width > PORTRAIT_SIDE {
            return Err(FileProblem::Preview);
        }
        // Each friend's picture stays in memory. A larger animation stands still.
        let pixels: usize = picture.frames.iter().map(|f| f.rgba.len()).sum();
        if pixels > MAX_PORTRAIT_PIXELS {
            picture.frames.truncate(1);
        }
        Ok(Arc::new(picture))
    }

    fn choose(&self, path: Option<PathBuf>) -> Result<Option<Own>> {
        let Some(path) = path else {
            self.remove(OWN)?;
            return Ok(None);
        };
        let selection = files::attachment(&self.root, &path)?;
        let bytes = (self.codec.make)(&files::contents(&selection, MAX_INPUT)?)?;
        if bytes.len() > MAX_PORTRAIT {
            return Err(FileProblem::Preview);
        }
        // Friends decode it like this too. Never offer what they cannot see.
        let picture = Some(self.show(&bytes)?);
        self.write(OWN, &bytes)?;
        let (id, bytes) = (identify(&bytes), bytes.into());
        Ok(Some(Own { id, bytes, picture }))
    }

    fn open(&self, friends: Vec<PeerId>, closing: &AtomicBool, tell: &impl Fn(Done)) {
        let names: Vec<_> = friends.iter().map(file_name).collect();
        self.sweep(&names);
        tell(Done::Own(self.read(OWN).map(|bytes| Own {
            id: identify(&bytes),
            picture: self.show(&bytes).ok(),
            bytes: bytes.as_slice().into(),
        })));
        for (peer, name) in friends.into_iter().zip(names) {
            if closing.load(Ordering::Relaxed) {
                break;
            }
            if let Some(bytes) = self.read(&name) {
                tell(Done::Friend(peer, identify(&bytes), self.show(&bytes).ok()));
            }
        }
    }

    fn run(&self, jobs: Receiver<Job>, closing: &AtomicBool, tell: impl Fn(Done)) {
        // Copies that could not be deleted. Try again after each job.
        let mut left = Vec::new();
        for job in jobs {
            match job {
                Job::Open(friends) => self.open(friends, closing, &tell),
                Job::Choose(ticket, path) => tell(Done::Chosen(ticket, self.choose(path))),
                Job::Keep(peer, id, bytes) => {
                    let name = file_name(&peer);
                    left.retain(|other| *other != name);
                    let picture = self.show(&bytes).ok();
                    // Without a copy it is fetched again after the next start.
                    if picture.is_none() || self.write(&name, &bytes).is_err() {
                        left.push(name);
                    }
                    tell(Done::Friend(peer, id, picture));
                }
                Job::Forget(peer) => left.push(file_name(&peer)),
            }
            left.retain(|name| self.remove(name).is_err());
            tell(Done::Finished);
        }
    }
}

fn file_name(peer: &PeerId) -> String {
    hex(&peer.0.to_be_bytes())
}

impl Portraits {
    pub fn open(profile: &Opened, root: PathBuf, codec: Codec) -> Self {
        let (jobs, queue) = mpsc::channel();
        let (tx, done) = mpsc::channel();
        let closing = Arc::new(AtomicBool::new(false));
        let shelf = Shelf {
            root,
            dir: profile.directory().join("portraits"),
            key: profile.portrait_key(),
            codec,
        };
        let stop = closing.clone();
        let started = std::thread::Builder::new().spawn(move || {
            shelf.run(queue, &stop, |event| {
                let _ = tx.send(event);
            });
        });
        let mut portraits = Self {
            jobs: started.is_ok().then_some(jobs),
            done,
            pending: 0,
            closing,
            own: None,
            ready: false,
            known: HashMap::new(),
            keeping: HashSet::new(),
            turns: HashMap::new(),
            later: HashMap::new(),
            failed: HashMap::new(),
        };
        let friends = profile.friends().iter();
        let friends = friends.filter(|f| f.bond == Some(Bond::Friend));
        portraits.order(Job::Open(friends.map(|f| f.peer).collect()));
        portraits
    }

    /// As if this friend could have one more picture before this time.
    #[cfg(test)]
    pub fn exhaust(&mut self, peer: PeerId, end: Instant) {
        self.turns.insert(peer, (end, MOST - 1));
    }

    /// Without a thread, for tests that show no pictures.
    #[cfg(test)]
    pub fn none() -> Self {
        Self {
            jobs: None,
            done: mpsc::channel().1,
            pending: 0,
            closing: Arc::default(),
            own: None,
            ready: false,
            known: HashMap::new(),
            keeping: HashSet::new(),
            turns: HashMap::new(),
            later: HashMap::new(),
            failed: HashMap::new(),
        }
    }

    fn order(&mut self, job: Job) -> bool {
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok());
        self.pending += usize::from(sent);
        sent
    }

    /// When another picture of this friend may be fetched, unless it is now.
    fn hold(&mut self, peer: PeerId, now: Instant) -> Option<Instant> {
        if self.keeping.contains(&peer) {
            return Some(now + SOON);
        }
        let (end, used) = *self.turns.get(&peer)?;
        if now >= end {
            self.turns.remove(&peer);
            return None;
        }
        (used >= MOST).then_some(end)
    }

    fn count(&mut self, peer: PeerId, now: Instant) {
        self.turns.entry(peer).or_insert((now + WINDOW, 0)).1 += 1;
    }

    fn forget(&mut self, peer: PeerId) -> bool {
        self.later.remove(&peer);
        let known = self.known.remove(&peer).is_some();
        // Its copy may still be on the way while the pictures are loaded.
        if known || !self.ready {
            self.order(Job::Forget(peer));
        }
        known
    }

    fn details(&self, profile: &Opened) -> Option<Details> {
        let own = self.own.as_ref()?;
        Some(Details {
            name: profile.name().to_owned(),
            picture: own
                .as_ref()
                .filter(|_| profile.shares().picture)
                .map(|own| own.id),
        })
    }

    fn offered(&self, profile: &Opened) -> Option<&[u8]> {
        let own = self.own.as_ref()?.as_ref()?;
        profile.shares().picture.then_some(&own.bytes)
    }
}

impl Worker<'_> {
    pub(super) fn choose_portrait(&mut self, ticket: Ticket, file: Option<PathBuf>) {
        if !self.portraits.order(Job::Choose(ticket, file)) {
            let result = Err(FileProblem::Busy);
            self.out.emit(Tell::PortraitSaved { ticket, result });
        }
    }

    /// Send what this profile shows and answer a friend who asks for the picture.
    pub(super) fn show_profile(&mut self, i: usize) -> io::Result<()> {
        if self.profile.friend(ChatId(i as u64)).bond != Some(Bond::Friend) {
            return Ok(());
        }
        let Some(session) = &mut self.talks[i].session else {
            return Ok(());
        };
        session.sync_status(self.profile.shown_status(), deadline())?;
        if let Some(details) = self.portraits.details(&self.profile) {
            session.sync_details(&details, deadline())?;
        }
        // Leave the connection to the voice. The friend's request waits.
        if self.media.is_none() {
            session.pump_pictures(self.portraits.offered(&self.profile), deadline())?;
        }
        Ok(())
    }

    pub(super) fn profile_event(&mut self, i: usize, event: ProfileEvent) {
        let chat = ChatId(i as u64);
        if self.profile.friend(chat).bond != Some(Bond::Friend) {
            return;
        }
        match event {
            ProfileEvent::Changed => {
                let details = self.talks[i].session.as_ref();
                let name = details.and_then(|s| s.peer_details()).map(|d| &d.name);
                if let Some(name) = name
                    && self.profile.adopt_name(chat, name)
                {
                    self.chats();
                }
                self.compare_portrait(i);
            }
            ProfileEvent::Picture(id, bytes) => {
                let peer = self.profile.friend(chat).peer;
                self.portraits.known.insert(peer, id);
                if self.portraits.order(Job::Keep(peer, id, bytes)) {
                    self.portraits.keeping.insert(peer);
                }
            }
            // A replaced picture is announced separately.
            ProfileEvent::Pending | ProfileEvent::Unavailable(_) => {}
        }
    }

    /// Fetch a new picture and delete a withdrawn one.
    fn compare_portrait(&mut self, i: usize) {
        let chat = ChatId(i as u64);
        let friend = self.profile.friend(chat);
        if !self.portraits.ready || friend.bond != Some(Bond::Friend) {
            return;
        }
        let peer = friend.peer;
        let Some(session) = &mut self.talks[i].session else {
            return;
        };
        let Some(picture) = session.peer_details().map(|d| d.picture) else {
            return;
        };
        match picture {
            None => self.forget_portrait(chat),
            Some(id) if self.portraits.known.get(&peer) == Some(&id) => {}
            Some(id) => {
                let now = Instant::now();
                if session.fetches(id) {
                    return;
                }
                if let Some(at) = self.portraits.hold(peer, now) {
                    self.portraits.later.insert(peer, at);
                } else {
                    session.fetch_picture(id);
                    self.portraits.count(peer, now);
                }
            }
        }
    }

    pub(super) fn forget_portrait(&mut self, chat: ChatId) {
        let peer = self.profile.friend(chat).peer;
        if self.portraits.forget(peer) {
            self.out.emit(Tell::Portrait {
                chat: Some(chat),
                picture: None,
            });
        }
    }

    fn show_own(&mut self, own: Option<Own>) {
        let picture = own.as_ref().and_then(|own| own.picture.clone());
        self.portraits.own = Some(own);
        let chat = None;
        self.out.emit(Tell::Portrait { chat, picture });
    }

    /// Returns whether a job is still running.
    pub(super) fn poll_portraits(&mut self) -> bool {
        while let Ok(event) = self.portraits.done.try_recv() {
            match event {
                Done::Own(own) => self.show_own(own),
                Done::Chosen(ticket, result) => {
                    let result = result.map(|own| self.show_own(own));
                    self.out.emit(Tell::PortraitSaved { ticket, result });
                }
                Done::Friend(peer, id, picture) => {
                    self.portraits.keeping.remove(&peer);
                    let mut friends = self.profile.friends().iter();
                    let friend = |f: &Friend| f.peer == peer && f.bond == Some(Bond::Friend);
                    let Some(index) = friends.position(friend) else {
                        continue;
                    };
                    let portraits = &mut self.portraits;
                    if !portraits.ready {
                        portraits.known.insert(peer, id);
                    }
                    // Another picture may have been received or this one withdrawn.
                    if portraits.known.get(&peer) == Some(&id) {
                        if picture.is_some() {
                            portraits.failed.remove(&peer);
                        } else if portraits.failed.insert(peer, id) != Some(id) {
                            portraits.known.remove(&peer);
                            portraits.later.insert(peer, Instant::now() + AGAIN);
                        }
                        let chat = Some(ChatId(index as u64));
                        self.out.emit(Tell::Portrait { chat, picture });
                    }
                }
                Done::Finished => {
                    self.portraits.pending -= 1;
                    // Loading is always the first job.
                    if !std::mem::replace(&mut self.portraits.ready, true) {
                        for i in 0..self.talks.len() {
                            self.compare_portrait(i);
                        }
                    }
                }
            }
        }
        let now = Instant::now();
        for i in 0..self.talks.len() {
            let peer = self.profile.friend(ChatId(i as u64)).peer;
            if self.portraits.later.get(&peer).is_some_and(|at| now >= *at) {
                self.portraits.later.remove(&peer);
                self.compare_portrait(i);
            }
        }
        self.portraits.pending > 0
    }

    pub(super) fn finish_portraits(&mut self) {
        self.portraits.closing.store(true, Ordering::Relaxed);
        self.portraits.jobs = None;
        let until = Instant::now() + DRAIN;
        while self.poll_portraits() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: PeerId = PeerId(3);

    #[test]
    fn one_friend_gets_a_few_pictures_in_a_while_and_one_at_a_time() {
        let mut portraits = Portraits::none();
        let start = Instant::now();
        for _ in 0..MOST {
            assert!(portraits.hold(PEER, start).is_none());
            portraits.count(PEER, start);
        }
        let end = start + WINDOW;
        assert_eq!(portraits.hold(PEER, start), Some(end));
        assert!(portraits.hold(PeerId(4), start).is_none(), "somebody else");
        portraits.forget(PEER);
        assert_eq!(portraits.hold(PEER, start), Some(end), "withdrawn");
        portraits.keeping.insert(PEER);
        assert_eq!(portraits.hold(PEER, end), Some(end + SOON));
        portraits.keeping.clear();
        assert!(portraits.hold(PEER, end).is_none());
        portraits.count(PEER, end);
        assert!(portraits.hold(PEER, end).is_none(), "a new window");
    }

    #[test]
    fn a_copy_that_cannot_be_deleted_is_tried_again() {
        let name = hex(&vault::random::<16>().unwrap());
        let folder = std::env::temp_dir().join(name);
        let copy = folder.join(file_name(&PEER));
        // Deleting a file fails here, because it is a folder.
        fs::create_dir_all(&copy).unwrap();
        let shelf = Shelf {
            root: folder.clone(),
            dir: folder.clone(),
            key: Zeroizing::new([0; 32]),
            codec: HELPER,
        };
        let (jobs, queue) = mpsc::channel();
        let (tx, done) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            shelf.run(queue, &AtomicBool::new(false), |_| tx.send(()).unwrap());
        });
        jobs.send(Job::Forget(PEER)).unwrap();
        done.recv().unwrap();
        fs::remove_dir(&copy).unwrap();
        fs::write(&copy, b"picture").unwrap();
        jobs.send(Job::Forget(PeerId(4))).unwrap();
        done.recv().unwrap();
        assert!(!copy.exists());
        drop(jobs);
        thread.join().unwrap();
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn the_helper_never_sees_an_unusual_file() {
        let folder = std::env::temp_dir();
        let shelf = Shelf {
            root: folder.clone(),
            dir: folder,
            key: Zeroizing::new([0; 32]),
            codec: Codec {
                make: |bytes| Ok(bytes.to_vec()),
                show: |_, _| panic!("decoded"),
            },
        };
        let tall = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\x20\0\0\0\x20\0\x08\x06\0\0\0\0\0\0\0";
        let short = [&b"\x89PNG"[..], b"GIF89a", b"GIF87a", b""];
        for bytes in short.into_iter().chain([&tall[..]]) {
            assert!(shelf.show(bytes) == Err(FileProblem::Preview));
        }
    }
}
