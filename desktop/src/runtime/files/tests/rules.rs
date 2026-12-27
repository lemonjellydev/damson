//! Transfer limits, late actions, interrupted connections and disk failures.
use super::*;

impl Side {
    /// Service the worker without consuming another network event.
    fn poll(&mut self) -> bool {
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
        self.files.poll(&mut c).is_ok()
    }

    /// Like `tick`, but allow a connection failure.
    fn turn_or_end(&mut self) -> bool {
        if !self.poll() {
            return false;
        }
        let session = self.session.as_mut().unwrap();
        let event = session.poll_event(until(), &mut self.store).unwrap();
        let mut fine = true;
        if let Some(Event::File(event)) = event {
            self.run(|f, c| {
                fine = f.network(c, event).is_ok();
                Ok(())
            });
        }
        fine
    }

    fn stop(&mut self, row: RowId) {
        self.run(|f, c| f.stop(c, row));
    }

    /// Most recent file state sent to the window.
    fn shown(&self) -> Option<FileState> {
        let rows = self.events.try_iter().filter_map(|event| match event {
            Tell::Row { row, .. } => Some(row.body),
            _ => None,
        });
        rows.filter_map(|body| match body {
            Body::File { state, .. } => Some(state),
            _ => None,
        })
        .last()
    }

    /// Reason the worker rejected a local file.
    fn refused(&self) -> Option<FileProblem> {
        self.events.try_iter().find_map(|event| match event {
            Tell::FileRefused { why, .. } => Some(why),
            _ => None,
        })
    }
}

struct Pair {
    a: Side,
    b: Side,
    source: Folder,
    out: Folder,
}

impl Pair {
    fn new() -> Self {
        let (a, b) = pair();
        let (source, out) = (Folder::new(), Folder::new());
        Self { a, b, source, out }
    }

    /// Send a file offer from `a` and wait until `b` observes it.
    fn offer(&mut self, name: &str, size: usize) {
        let path = self.source.0.join(name);
        fs::write(&path, vec![42; size]).unwrap();
        self.a.send(&path);
        self.drive(|_, b| b.files.incoming.is_some());
    }

    /// Accept the offer and advance until the receiver has a partial file.
    fn start(&mut self, name: &str) {
        self.offer(name, 1_000_000);
        self.b.accept(&self.out.0);
        self.drive(|a, _| a.files.upload.as_ref().unwrap().written > 0);
    }

    /// Deliver all bytes but withhold the receiver's final confirmation.
    fn finish(&mut self) {
        self.drive(|_, b| {
            let download = b.files.download.as_ref();
            download.is_some_and(|d| d.receipt.state == FileState::Finishing)
        });
    }

    fn drive(&mut self, until: impl Fn(&Side, &Side) -> bool) {
        drive(&mut self.a, &mut self.b, until);
    }

    /// Temporary file in the receiver's otherwise empty folder.
    #[cfg(unix)]
    fn unfinished(&self) -> PathBuf {
        let mut files = fs::read_dir(&self.out.0).unwrap();
        let path = files.next().unwrap().unwrap().path();
        assert!(files.next().is_none());
        path
    }
}

fn long_ago() -> Instant {
    Instant::now().checked_sub(IDLE).unwrap()
}

#[test]
fn a_second_accept_cannot_change_the_destination() {
    let mut p = Pair::new();
    let other = Folder::new();
    p.offer("file", 9);
    p.b.accept(&p.out.0);
    p.b.accept(&other.0);
    p.drive(all_done);
    assert_eq!((p.out.count(), other.count()), (1, 0));
}

#[test]
fn one_outgoing_slot_stays_busy_until_stop_is_acknowledged() {
    let mut p = Pair::new();
    let paths = ["one", "two"].map(|name| p.source.0.join(name));
    for path in &paths {
        fs::write(path, b"x").unwrap();
    }
    // Reject overlapping sends during open, offer and cancellation.
    p.a.send(&paths[0]);
    p.a.send(&paths[1]);
    assert_eq!(p.a.refused(), Some(FileProblem::Busy));
    p.drive(|_, b| b.files.incoming.is_some());
    p.a.send(&paths[1]);
    assert_eq!(p.a.refused(), Some(FileProblem::Busy));
    p.a.stop(p.a.last.unwrap());
    p.a.send(&paths[1]);
    assert_eq!(p.a.refused(), Some(FileProblem::Busy));
    p.drive(all_done);
    p.a.send(&paths[1]);
    p.drive(|_, b| b.files.incoming.is_some());
    assert!(p.a.refused().is_none());
    assert_eq!(p.b.files.incoming.as_ref().unwrap().name.as_str(), "two");
}

#[test]
fn stop_comes_too_late_once_everything_was_sent() {
    for mine in [true, false] {
        let mut p = Pair::new();
        p.start("file");
        p.finish();
        let side = if mine { &mut p.a } else { &mut p.b };
        side.stop(side.last.unwrap());
        p.drive(all_done);
        assert!(p.a.reopen() == [FileStatus::Complete]);
        assert!(p.b.reopen() == [FileStatus::Complete]);
        assert!(p.out.0.join("file").exists());
    }
}

#[test]
fn stop_only_ends_the_file_that_it_belongs_to() {
    let mut p = Pair::new();
    p.start("one");
    p.drive(all_done);
    let old = (p.a.last.unwrap(), p.b.last.unwrap());
    p.start("two");
    p.a.stop(old.0);
    p.b.stop(old.1);
    p.drive(all_done);
    assert!(p.a.reopen() == [FileStatus::Complete; 2]);
    assert!(p.b.reopen() == [FileStatus::Complete; 2]);
}

#[test]
fn failed_history_commit_leaves_the_file_unconfirmed() {
    // An inconsistent file size prevents updating the stored transfer record.
    let mut p = Pair::new();
    p.start("file");
    p.finish();
    p.a.files.upload.as_mut().unwrap().receipt.size += 1;
    p.drive(all_done);
    let why = Some(FileProblem::History);
    assert!(p.a.shown() == Some(FileState::Unconfirmed(why)));
    assert!(p.a.reopen() == [FileStatus::Unconfirmed]);

    let mut p = Pair::new();
    p.start("file");
    p.a.files.upload.as_mut().unwrap().receipt.size += 1;
    p.a.stop(p.a.last.unwrap());
    assert!(p.a.shown() == Some(FileState::Unconfirmed(why)));
    assert!(p.a.reopen() == [FileStatus::Unconfirmed]);
}

#[test]
fn disconnect_clears_the_offer_and_pending_selection() {
    let mut p = Pair::new();
    p.offer("one", 1);
    let path = p.source.0.join("two");
    fs::write(&path, b"x").unwrap();
    p.b.send(&path);
    p.b.disconnect();
    assert!(p.b.idle());
    let told: Vec<_> = p.b.events.try_iter().collect();
    assert!(told.iter().any(|e| matches!(e, Tell::FileGone { .. })));
    let why = FileProblem::NotConnected;
    let refused = |e: &Tell| matches!(e, Tell::FileRefused { why: w, .. } if *w == why);
    assert!(told.iter().any(refused));
}

#[test]
fn a_minute_without_any_progress_ends_the_connection() {
    let mut p = Pair::new();
    p.start("file");
    assert!(p.a.poll() && p.b.poll());
    p.a.files.upload.as_mut().unwrap().receipt.active = long_ago();
    assert!(!p.a.poll());
    // Stop driving the sender before it sees the acceptance. No disk write
    // can race the receiver's timeout check and count as new progress.
    let mut p = Pair::new();
    p.offer("file", 1);
    p.b.accept(&p.out.0);
    p.drive(|_, b| b.files.download.is_some());
    assert_eq!(p.a.files.upload.as_ref().unwrap().sent, 0);
    assert!(p.b.poll());
    p.b.files.download.as_mut().unwrap().receipt.active = long_ago();
    assert!(!p.b.poll());

    // Simulate a peer that never acknowledges cancellation.
    for mine in [true, false] {
        let mut p = Pair::new();
        p.start("file");
        let side = if mine { &mut p.a } else { &mut p.b };
        side.stop(side.last.unwrap());
        assert!(side.poll());
        let stopped = [&mut side.files.canceled, &mut side.files.refused];
        for (_, since) in stopped.into_iter().flatten() {
            *since = long_ago();
        }
        assert!(!side.poll());
    }
}

// On Windows the open handle denies conflicting writes and replacement.
#[cfg(unix)]
#[test]
fn a_file_that_was_changed_in_the_folder_is_stopped_on_both_sides() {
    let mut p = Pair::new();
    p.start("file");
    let mut file = fs::File::options()
        .write(true)
        .open(p.unfinished())
        .unwrap();
    std::io::Write::write_all(&mut file, b"changed").unwrap();
    drop(file);
    p.drive(all_done);
    let why = Some(FileProblem::Write);
    assert!(p.b.shown() == Some(FileState::Stopped(why)));
    assert!(p.a.reopen() == [FileStatus::Stopped]);
    assert!(p.b.reopen() == [FileStatus::Stopped]);
    assert_eq!(p.out.count(), 0);
}

#[cfg(unix)]
#[test]
fn an_unfinished_file_that_was_replaced_is_reported_and_kept() {
    let mut p = Pair::new();
    p.start("file");
    let path = p.unfinished();
    // Moving the partial file out of the folder leaves the original bytes on disk.
    fs::rename(&path, p.source.0.join("moved")).unwrap();
    fs::write(&path, b"mine").unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    // The sender must not receive a definite rejection when bytes may remain.
    while p.b.files.download.is_some() {
        assert!(Instant::now() < end);
        p.a.tick();
        if !p.b.turn_or_end() {
            break;
        }
    }
    let why = Some(FileProblem::Leftover);
    assert!(p.b.shown() == Some(FileState::Unconfirmed(why)));
    assert!(p.b.reopen() == [FileStatus::Unconfirmed]);
    assert_eq!(fs::read(&path).unwrap(), b"mine");
}

#[cfg(unix)]
#[test]
fn symlinks_and_relative_paths_are_rejected() {
    let mut p = Pair::new();
    let (path, link) = (p.source.0.join("file"), p.source.0.join("link"));
    fs::write(&path, b"x").unwrap();
    std::os::unix::fs::symlink(&path, &link).unwrap();
    // Paths in this test are relative to the package root.
    for (path, why) in [
        (link.as_path(), FileProblem::NotAFile),
        (Path::new("./Cargo.toml"), FileProblem::Elsewhere),
    ] {
        assert!(path.is_file());
        p.a.send(path);
        p.drive(all_done);
        assert_eq!(p.a.refused(), Some(why));
    }
    assert!(p.a.reopen().is_empty());
}

#[test]
fn saving_waits_until_the_last_preparation_is_gone() {
    let mut p = Pair::new();
    p.offer("file", 9);
    let name = FileName::new("last").unwrap();
    let writer = Writer::open(p.b.root.0.clone(), p.out.0.clone(), name, 9);
    p.b.files.discard(writer.ok());
    p.b.accept(&p.out.0);
    let busy = |e: Tell| {
        matches!(
            e,
            Tell::FileNotSaved {
                why: FileProblem::Busy,
                ..
            }
        )
    };
    assert!(p.b.events.try_iter().any(busy));
    // A recoverable destination error leaves the same offer actionable.
    p.drive(|_, b| b.files.discarding.is_none());
    p.b.accept(&p.out.0);
    p.drive(all_done);
    assert!(p.b.reopen() == [FileStatus::Complete]);
    assert_eq!(p.out.count(), 1);
}

#[test]
fn excess_incoming_offers_close_the_session() {
    let mut p = Pair::new();
    for left in (0..=OFFER_LIMIT).rev() {
        // Simulate a sender that skips the local limit.
        p.a.files.sent_offers.clear();
        let path = p.source.0.join("file");
        fs::write(&path, b"x").unwrap();
        p.a.send(&path);
        if left == 0 {
            break;
        }
        p.drive(|_, b| b.files.incoming.is_some());
        let id = p.b.ask();
        p.b.run(|f, c| f.answer(c, id, FileAnswer::Decline));
        p.drive(all_done);
    }
    let end = Instant::now() + Duration::from_secs(10);
    while p.b.turn_or_end() {
        assert!(Instant::now() < end);
        p.a.tick();
    }
    assert!(p.b.files.incoming.is_none());
}

#[test]
fn a_late_offer_is_not_held_against_a_friend() {
    let mut p = Pair::new();
    let sent = Instant::now().checked_sub(OFFER_INTERVAL).unwrap();
    for i in 0..OFFER_LIMIT {
        p.offer("file", 1);
        if i == 0 {
            // The first offer took five seconds to reach the receiver.
            p.a.files.sent_offers.iter_mut().for_each(|t| *t = sent);
            p.b.files.offers[0] = sent + Duration::from_secs(5);
        }
        let id = p.b.ask();
        p.b.run(|f, c| f.answer(c, id, FileAnswer::Decline));
        p.drive(all_done);
    }
    p.a.send(&p.source.0.join("file"));
    p.drive(all_done);
    assert_eq!(p.a.refused(), Some(FileProblem::Busy));
    // Both workers can reuse the connection after advancing their state.
    p.b.files.offers[0] = sent;
    p.a.files.sent_offers[0] = sent;
    p.offer("file", 1);
}
