//! File offers live only on the current authenticated session. A history row
//! belongs to one local attempt and is never used to restart a transfer.
pub(super) mod decoder;
mod io;
mod pictures;
pub(super) use pictures::Pictures;
mod reports;
mod save;
#[cfg(test)]
mod tests;

use super::{Output, Worker, profile::Store, vault::random};
use crate::link::*;
use damson_core::{IncomingKey, MessageKey, PeerId, history::Key};
use damson_transport::{FileConfirmationError, FileEvent, FileId, Session};
pub(super) use io::contents;
#[cfg(test)]
pub(crate) use io::measure;
use io::{ReadEvent, Reader, WriteEvent, Writer};
pub(crate) use io::{Selection, attachment};
use reports::Reports;
use std::path::Path;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_secs(60);
const FILE_DRAIN: Duration = Duration::from_secs(5);
const REPORT: Duration = Duration::from_millis(250);
const RESPONSE: Duration = Duration::from_secs(3);
const OFFER_LIMIT: usize = 8;
const OFFER_INTERVAL: Duration = Duration::from_secs(30);

fn until() -> Instant {
    Instant::now() + RESPONSE
}

type ConnectionResult = Result<(), ()>;

/// Only the profile worker touches the database or the authenticated session.
struct Context<'a> {
    chat: ChatId,
    peer: PeerId,
    root: &'a Path,
    session: Option<&'a mut Session>,
    store: &'a mut Store,
    pictures: &'a mut Pictures,
    downloads: Downloads,
    last: &'a mut Option<RowId>,
    counter: &'a mut u64,
    /// A local call in a different chat shares this link.
    limited: bool,
    out: &'a Output,
}

struct Receipt {
    id: RowId,
    key: Key,
    name: FileName,
    size: u64,
    state: FileState,
    last_report: Instant,
    active: Instant,
}

impl Receipt {
    fn row(&self) -> Row {
        let body = Body::File {
            name: self.name.clone(),
            size: self.size,
            mine: matches!(self.key, Key::Outgoing(_)),
            state: self.state.clone(),
        };
        Row::new(self.id, body)
    }
    fn show(&mut self, c: &Context, state: FileState) {
        self.state = state;
        self.active = Instant::now();
        c.out.emit(Tell::Row {
            chat: c.chat,
            row: self.row(),
        });
    }
    fn progress(&mut self, c: &Context, n: u64) {
        self.active = Instant::now();
        self.state = FileState::Transferring(n);
        if self.last_report.elapsed() >= REPORT {
            self.last_report = self.active;
            if c.out
                .events
                .try_send(Tell::Row {
                    chat: c.chat,
                    row: self.row(),
                })
                .is_ok()
            {
                (c.out.wake)();
            }
        }
    }
    fn stop(mut self, c: &mut Context, problem: Option<FileProblem>) {
        let state = if c.store.stop_file(self.key, &self.name, self.size).is_ok() {
            FileState::Stopped(problem)
        } else {
            FileState::Unconfirmed(Some(problem.unwrap_or(FileProblem::History)))
        };
        self.show(c, state);
    }
    fn commit(&self, store: &mut Store, state: &FileState) -> std::io::Result<()> {
        if let FileState::Retained { width, height } = state {
            let Key::Incoming(id) = self.key else {
                return Err(std::io::ErrorKind::InvalidInput.into());
            };
            store.retain_file(id, &self.name, self.size, *width, *height)
        } else {
            store.complete_file(self.key, &self.name, self.size)
        }
        .map_err(|_| std::io::ErrorKind::Other.into())
    }
}

impl Context<'_> {
    fn record(&mut self, mine: bool, name: FileName, size: u64) -> Result<Receipt, FileProblem> {
        let message = u128::from_be_bytes(random().map_err(|_| FileProblem::History)?);
        let key = if mine {
            Key::Outgoing(MessageKey {
                recipient: self.peer,
                message,
            })
        } else {
            Key::Incoming(IncomingKey {
                sender: self.peer,
                message,
            })
        };
        if !self
            .store
            .insert_file(key, name.clone(), size)
            .map_err(|_| FileProblem::History)?
        {
            return Err(FileProblem::History);
        }
        let Ok(Some((position, _))) = self.store.locate(key) else {
            self.out.emit(Tell::NoHistory {
                chat: self.chat,
                why: Problem::StorageUnavailable,
            });
            return Err(FileProblem::History);
        };
        let id = RowId(position);
        *self.last = Some(id);
        let now = Instant::now();
        let state = if mine {
            FileState::Waiting
        } else {
            FileState::Transferring(0)
        };
        let receipt = Receipt {
            id,
            key,
            name,
            size,
            state,
            last_report: now,
            active: now,
        };
        self.out.emit(Tell::Row {
            chat: self.chat,
            row: receipt.row(),
        });
        Ok(receipt)
    }
    fn session(&mut self) -> Result<&mut Session, ()> {
        self.session.as_deref_mut().ok_or(())
    }
    fn refused(&self, ticket: Ticket, why: FileProblem) {
        self.out.emit(Tell::FileRefused {
            chat: self.chat,
            ticket,
            why,
        });
    }
    fn gone(&self, offer: OfferId) {
        self.out.emit(Tell::FileGone {
            chat: self.chat,
            offer,
        });
    }
    fn failed(&self, offer: OfferId, why: FileProblem) {
        self.out.emit(Tell::FileNotSaved {
            chat: self.chat,
            offer,
            why,
        });
    }
}

struct Upload {
    file: FileId,
    receipt: Receipt,
    source: Option<Reader>,
    sent: u64,
    written: u64,
}
struct Offer {
    id: OfferId,
    file: FileId,
    name: FileName,
    size: u64,
    preparing: Option<Writer>,
    automatic: bool,
}
fn automatic(downloads: Downloads, name: &FileName, size: u64) -> bool {
    use crate::picture::Kind;
    matches!(
        (downloads, preview_kind(name, size)),
        (
            Downloads::Images | Downloads::All,
            Some(MediaKind::Picture(Kind::Png | Kind::Jpeg))
        ) | (
            Downloads::All,
            Some(MediaKind::Picture(Kind::Gif) | MediaKind::Clip)
        )
    )
}

struct Download {
    file: FileId,
    receipt: Receipt,
    writer: Writer,
    reports: Reports,
    // If contact ended after End, finish saving without sending a receipt.
    detached: bool,
    canceling: bool,
}

impl Download {
    fn report_progress(&mut self, c: &mut Context) -> ConnectionResult {
        if self.detached || self.canceling {
            return Ok(());
        }
        let now = Instant::now();
        while let Some(n) = self.reports.next(c.limited, now) {
            c.session()?
                .file_written(self.file, n, until())
                .map_err(|_| ())?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Transfers {
    selecting: Option<(Ticket, Reader)>,
    upload: Option<Upload>,
    incoming: Option<Offer>,
    download: Option<Download>,
    // Do not open a new outgoing slot until the stop was acknowledged.
    canceled: Option<(FileId, Instant)>,
    refused: Option<(FileId, Instant)>,
    // A canceled preparation can still own a scratch file until its job ends.
    discarding: Option<Writer>,
    offers: std::collections::VecDeque<Instant>,
    sent_offers: std::collections::VecDeque<Instant>,
    awaiting_reply: bool,
}

impl Transfers {
    pub fn live_row(&self, id: RowId) -> Option<Row> {
        let outgoing = self.upload.as_ref().map(|u| &u.receipt);
        let incoming = self.download.as_ref().map(|d| &d.receipt);
        outgoing
            .into_iter()
            .chain(incoming)
            .find(|r| r.id == id)
            .map(Receipt::row)
    }
    pub fn active(&self) -> bool {
        self.upload.is_some() || self.download.is_some()
    }
    // A receipt can wait behind a full window of file data. The timeout
    // starts once per text and cannot be extended by later file activity.
    pub(super) fn text_timeout(&self) -> Duration {
        Duration::from_secs(if self.queued_bytes() { 45 } else { 5 })
    }
    /// A stop can be waiting behind a full window even after its row is terminal.
    /// An unanswered offer cannot have any content in flight.
    pub fn queued_bytes(&self) -> bool {
        self.canceled.is_some()
            || self.refused.is_some()
            || self
                .upload
                .as_ref()
                .is_some_and(|u| u.receipt.state != FileState::Waiting)
            || self.download.as_ref().is_some_and(|d| !d.detached)
    }

    fn discard(&mut self, writer: Option<Writer>) {
        if let Some(mut writer) = writer {
            writer.stop();
            self.discarding = Some(writer);
        }
    }

    fn close_offer(&mut self, c: &Context) {
        if let Some(offer) = self.incoming.take() {
            self.discard(offer.preparing);
            c.gone(offer.id);
        }
    }

    fn poll_discard(&mut self) {
        if let Some(writer) = &self.discarding {
            match writer.events.try_recv() {
                Ok(WriteEvent::Ready) | Err(TryRecvError::Empty) => {}
                _ => self.discarding = None,
            }
        }
    }

    fn disk_active(&self) -> bool {
        self.selecting.is_some()
            || self.discarding.is_some()
            || self.download.is_some()
            || self
                .incoming
                .as_ref()
                .is_some_and(|o| o.preparing.is_some())
            || self.upload.as_ref().is_some_and(|u| {
                matches!(u.receipt.state, FileState::Transferring(_)) && u.source.is_some()
            })
    }
    fn select(&mut self, c: &Context, ticket: Ticket, source: Selection) {
        self.sent_offers.retain(|t| t.elapsed() < OFFER_INTERVAL);
        let why = if c.session.is_none() {
            FileProblem::NotConnected
        } else if self.sent_offers.len() >= OFFER_LIMIT
            || self.upload.is_some()
            || self.selecting.is_some()
            || self.canceled.is_some()
        {
            FileProblem::Busy
        } else {
            match Reader::open(c.root.to_owned(), source) {
                Ok(reader) => {
                    self.selecting = Some((ticket, reader));
                    return;
                }
                Err(why) => why,
            }
        };
        c.refused(ticket, why);
    }

    fn selected(&mut self, c: &mut Context) -> ConnectionResult {
        let Some((_, reader)) = &self.selecting else {
            return Ok(());
        };
        let event = reader.events.try_recv();
        if matches!(event, Err(TryRecvError::Empty)) {
            return Ok(());
        }
        let (ticket, reader) = self.selecting.take().unwrap();
        let (name, size) = match event {
            Ok(ReadEvent::Open(name, size)) => (name, size),
            Ok(ReadEvent::Failed(why)) => {
                c.refused(ticket, why);
                return Ok(());
            }
            _ => {
                c.refused(ticket, FileProblem::Read);
                return Ok(());
            }
        };
        let receipt = match c.record(true, name.clone(), size) {
            Ok(row) => row,
            Err(why) => {
                c.refused(ticket, why);
                return Ok(());
            }
        };
        let Ok(file) = c.session()?.offer_file(name, size, until()) else {
            receipt.stop(c, Some(FileProblem::NotConnected));
            c.refused(ticket, FileProblem::NotConnected);
            return Err(());
        };
        c.out.emit(Tell::FileSent {
            chat: c.chat,
            ticket,
        });
        self.awaiting_reply = true;
        self.upload = Some(Upload {
            file,
            receipt,
            source: Some(reader),
            sent: 0,
            written: 0,
        });
        Ok(())
    }

    // Start the rate limit at the first response. Variable delivery times can
    // compress widely spaced sends into a single burst at the receiver.
    fn count_offer(&mut self) {
        if std::mem::take(&mut self.awaiting_reply) {
            self.sent_offers.push_back(Instant::now());
        }
    }

    fn answer(&mut self, c: &mut Context, id: OfferId, answer: FileAnswer) -> ConnectionResult {
        let Some(offer) = self.incoming.as_mut().filter(|o| o.id == id) else {
            return Ok(());
        };
        if offer.preparing.is_none() {
            offer.automatic = false;
        }
        match answer {
            FileAnswer::Decline => {
                let file = offer.file;
                self.close_offer(c);
                self.refuse(c, file)?;
            }
            FileAnswer::View if offer.preparing.is_none() && self.discarding.is_none() => {
                match c
                    .pictures
                    .receive(offer.name.clone(), offer.size)
                    .and_then(|receive| Writer::picture(receive, false))
                {
                    Ok(writer) => offer.preparing = Some(writer),
                    Err(why) => c.failed(id, why),
                }
            }
            FileAnswer::Save(folder) if offer.preparing.is_none() && self.discarding.is_none() => {
                match Writer::open(c.root.to_owned(), folder, offer.name.clone(), offer.size) {
                    Ok(w) => offer.preparing = Some(w),
                    Err(why) => c.failed(id, why),
                }
            }
            FileAnswer::View | FileAnswer::Save(_) => c.failed(id, FileProblem::Busy),
        }
        Ok(())
    }

    fn prepared(&mut self, c: &mut Context) -> ConnectionResult {
        let Some(offer) = self.incoming.as_mut() else {
            return Ok(());
        };
        // A preference change or a failed preview in this chat can revoke
        // automatic receipt while the offer waits for capacity.
        if offer.automatic
            && (!automatic(c.downloads, &offer.name, offer.size)
                || c.pictures
                    .requires_save_offer(c.peer, &offer.name, offer.size))
        {
            let preparing = offer.preparing.take();
            offer.automatic = false;
            self.discard(preparing);
            return Ok(());
        }
        if offer.automatic && offer.preparing.is_none() && self.discarding.is_none() {
            let receive = match c.pictures.receive(offer.name.clone(), offer.size) {
                Ok(receive) => receive,
                Err(FileProblem::Busy) => return Ok(()),
                Err(why) => {
                    offer.automatic = false;
                    c.failed(offer.id, why);
                    return Ok(());
                }
            };
            match Writer::picture(receive, true) {
                Ok(writer) => offer.preparing = Some(writer),
                Err(why) => {
                    offer.automatic = false;
                    c.failed(offer.id, why);
                }
            }
            return Ok(());
        }
        let Some(writer) = offer.preparing.as_ref() else {
            return Ok(());
        };
        match writer.events.try_recv() {
            Err(TryRecvError::Empty) => return Ok(()),
            Ok(WriteEvent::AwaitChoice) if offer.automatic => {
                offer.preparing = None;
                offer.automatic = false;
                return Ok(());
            }
            Ok(WriteEvent::Ready) => {}
            result => {
                let why = match result {
                    Ok(WriteEvent::Failed(why)) => why,
                    _ => FileProblem::Leftover,
                };
                offer.preparing = None;
                offer.automatic = false;
                c.failed(offer.id, why);
                return Ok(());
            }
        }
        let row = match c.record(false, offer.name.clone(), offer.size) {
            Ok(row) => row,
            Err(why) => {
                let writer = offer.preparing.take();
                offer.automatic = false;
                c.failed(offer.id, why);
                self.discard(writer);
                return Ok(());
            }
        };
        let Offer {
            id,
            file,
            preparing,
            ..
        } = self.incoming.take().unwrap();
        c.gone(id);
        self.download = Some(Download {
            file,
            reports: Reports::new(row.size, Instant::now()),
            receipt: row,
            writer: preparing.unwrap(),
            detached: false,
            canceling: false,
        });
        c.session()?.accept_file(file, until()).map_err(|_| ())
    }

    fn refuse(&mut self, c: &mut Context, file: FileId) -> ConnectionResult {
        self.refused = Some((file, Instant::now()));
        c.session()?.refuse_file(file, until()).map_err(|_| ())
    }

    fn cancel(&mut self, c: &mut Context, why: Option<FileProblem>) -> ConnectionResult {
        let Some(upload) = self.upload.take() else {
            return Ok(());
        };
        self.canceled = Some((upload.file, Instant::now()));
        upload.receipt.stop(c, why);
        c.session()?
            .cancel_file(upload.file, until())
            .map_err(|_| ())
    }

    fn stop(&mut self, c: &mut Context, row: RowId) -> ConnectionResult {
        if self
            .upload
            .as_ref()
            .is_some_and(|u| u.receipt.id == row && u.receipt.state != FileState::Finishing)
        {
            return self.cancel(c, None);
        }
        if let Some(d) = &mut self.download
            && d.receipt.id == row
            && !d.canceling
            && d.receipt.state != FileState::Finishing
        {
            d.canceling = true;
            d.writer.stop();
            let file = d.file;
            self.refuse(c, file)?;
        }
        Ok(())
    }

    fn network(&mut self, c: &mut Context, event: FileEvent) -> ConnectionResult {
        use FileEvent::*;
        match event {
            Offered { file, name, size } => {
                self.offers.retain(|t| t.elapsed() < OFFER_INTERVAL);
                if self.offers.len() >= OFFER_LIMIT {
                    return Err(());
                }
                self.offers.push_back(Instant::now());
                if self.incoming.is_some() || self.download.is_some() {
                    return self.refuse(c, file);
                }
                *c.counter = c.counter.checked_add(1).ok_or(())?;
                let id = OfferId(*c.counter);
                self.incoming = Some(Offer {
                    id,
                    file,
                    name: name.clone(),
                    size,
                    preparing: None,
                    automatic: automatic(c.downloads, &name, size),
                });
                c.out.emit(Tell::FileOffer {
                    chat: c.chat,
                    offer: id,
                    name,
                    size,
                });
                self.prepared(c)?;
            }
            Accepted(file) => {
                self.count_offer();
                let u = self.upload.as_mut().filter(|u| u.file == file).ok_or(())?;
                if !u.source.as_mut().ok_or(())?.start() {
                    return self.cancel(c, Some(FileProblem::Read));
                }
                u.receipt.show(c, FileState::Transferring(0));
            }
            Progress { file, written } => {
                let u = self.upload.as_mut().filter(|u| u.file == file).ok_or(())?;
                u.written = written;
                u.receipt.progress(c, written);
            }
            Chunk {
                file,
                offset,
                bytes,
            } => {
                let d = self
                    .download
                    .as_mut()
                    .filter(|d| d.file == file)
                    .ok_or(())?;
                if !d.writer.write(offset, bytes) {
                    // The disk job may have failed before this piece arrived.
                    // Read its result before deciding what to report.
                    d.writer.stop();
                    d.canceling = true;
                    self.refuse(c, file)?;
                }
            }
            Complete { file, .. } => {
                let d = self
                    .download
                    .as_mut()
                    .filter(|d| d.file == file)
                    .ok_or(())?;
                d.receipt.show(c, FileState::Finishing);
                let Key::Incoming(key) = d.receipt.key else {
                    return Err(());
                };
                if !d.writer.finish(key, d.receipt.id) {
                    return Err(());
                }
            }
            Saved(file) => {
                let mut u = self.upload.take().filter(|u| u.file == file).ok_or(())?;
                let state = if u.receipt.commit(c.store, &FileState::Saved(None)).is_ok() {
                    FileState::Saved(None)
                } else {
                    FileState::Unconfirmed(Some(FileProblem::History))
                };
                u.receipt.show(c, state);
            }
            Stopped(file) => {
                if self.canceled.is_some_and(|(id, _)| id == file) {
                    self.count_offer();
                    self.canceled = None;
                } else if self.refused.is_some_and(|(id, _)| id == file) {
                    self.refused = None;
                } else if self.upload.as_ref().is_some_and(|u| u.file == file) {
                    self.count_offer();
                    self.upload.take().unwrap().receipt.stop(c, None);
                } else if self.incoming.as_ref().is_some_and(|o| o.file == file) {
                    self.close_offer(c);
                } else if let Some(d) = self.download.as_mut().filter(|d| d.file == file) {
                    d.canceling = true;
                    d.writer.stop();
                } else {
                    return Err(());
                }
            }
            Stopping => {}
        }
        Ok(())
    }

    fn send_next(&mut self, c: &mut Context) -> ConnectionResult {
        let Some(u) = &mut self.upload else {
            return Ok(());
        };
        if u.receipt.state == FileState::Waiting {
            return Ok(());
        }
        if u.receipt.active.elapsed() >= IDLE {
            return Err(());
        }
        if u.receipt.state == FileState::Finishing {
            return Ok(());
        }
        if let Some(reader) = &u.source {
            let allowed = c.session()?.file_allowance(u.file);
            if allowed == 0 && u.sent < u.receipt.size {
                return Ok(());
            }
            match reader.events.try_recv() {
                Ok(ReadEvent::Data(bytes)) if allowed == bytes.len() => {
                    u.sent += bytes.len() as u64;
                    c.session()?
                        .send_file_chunk(u.file, bytes, until())
                        .map_err(|_| ())?;
                }
                Ok(ReadEvent::End) if u.sent == u.receipt.size => u.source = None,
                Err(TryRecvError::Empty) => return Ok(()),
                _ => return self.cancel(c, Some(FileProblem::Read)),
            }
        }
        if u.source.is_none() && u.written == u.receipt.size {
            // A failed End write may have reached the other computer.
            u.receipt.show(c, FileState::Finishing);
            c.session()?.end_file(u.file, until()).map_err(|_| ())?;
        }
        Ok(())
    }

    fn receive_next(&mut self, c: &mut Context) -> ConnectionResult {
        let Some(d) = &mut self.download else {
            return Ok(());
        };
        let event = match d.writer.events.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => {
                if !d.detached && d.receipt.active.elapsed() >= IDLE {
                    return Err(());
                }
                return d.report_progress(c);
            }
            Err(TryRecvError::Disconnected) => WriteEvent::Failed(FileProblem::Leftover),
        };
        if let WriteEvent::Written(n) = event {
            if !d.canceling {
                d.reports.written(n, Instant::now());
                d.report_progress(c)?;
                d.receipt.progress(c, n);
            }
            return Ok(());
        }
        let Download {
            file,
            mut receipt,
            detached,
            canceling,
            ..
        } = self.download.take().unwrap();
        match event {
            WriteEvent::Published(_) | WriteEvent::Retained { .. } => {
                let saved = match event {
                    WriteEvent::Published(name) => {
                        FileState::Saved((name != receipt.name.as_str()).then_some(name))
                    }
                    WriteEvent::Retained { width, height } => FileState::Retained { width, height },
                    _ => unreachable!(),
                };
                // Never send a receipt on a replacement connection.
                if detached {
                    let state = if receipt.commit(c.store, &saved).is_ok() {
                        saved
                    } else {
                        FileState::Unconfirmed(Some(FileProblem::History))
                    };
                    receipt.show(c, state);
                    return Ok(());
                }
                let session = c.session.as_deref_mut().ok_or(())?;
                let result =
                    session.confirm_file(file, RESPONSE, || receipt.commit(c.store, &saved));
                match result {
                    Ok(()) => receipt.show(c, saved),
                    Err(FileConfirmationError::ReceiptLost(_)) => {
                        receipt.show(c, saved);
                        return Err(());
                    }
                    Err(_) => {
                        receipt.show(c, FileState::Unconfirmed(Some(FileProblem::History)));
                        return Err(());
                    }
                }
            }
            WriteEvent::Failed(FileProblem::Leftover) => {
                receipt.show(c, FileState::Unconfirmed(Some(FileProblem::Leftover)));
                if !detached && !canceling {
                    return Err(());
                }
            }
            WriteEvent::Failed(why) => {
                if matches!(why, FileProblem::Preview) {
                    c.pictures
                        .preview_failed(c.peer, &receipt.name, receipt.size);
                }
                receipt.stop(c, Some(why));
                if !detached && !canceling {
                    self.refuse(c, file)?;
                }
            }
            WriteEvent::Stopped => receipt.stop(c, detached.then_some(FileProblem::NotConnected)),
            _ => return Err(()),
        }
        Ok(())
    }

    fn poll(&mut self, c: &mut Context) -> ConnectionResult {
        if self.refused.is_some_and(|(_, t)| t.elapsed() >= IDLE)
            || self.canceled.is_some_and(|(_, t)| t.elapsed() >= IDLE)
        {
            return Err(());
        }
        if let Some(session) = c.session.as_deref_mut() {
            session.limit_upload(c.limited);
        }
        self.poll_discard();
        self.selected(c)?;
        self.prepared(c)?;
        self.receive_next(c)?;
        self.send_next(c)
    }

    fn disconnected(&mut self, c: &mut Context) {
        self.count_offer();
        if let Some((ticket, _)) = self.selecting.take() {
            c.refused(ticket, FileProblem::NotConnected);
        }
        self.close_offer(c);
        if let Some(mut u) = self.upload.take() {
            if u.receipt.state == FileState::Finishing {
                u.receipt.show(c, FileState::Unconfirmed(None));
            } else {
                u.receipt.stop(c, Some(FileProblem::NotConnected));
            }
        }
        if let Some(d) = &mut self.download {
            d.detached = true;
            if d.receipt.state != FileState::Finishing {
                d.canceling = true;
                d.writer.stop();
            }
        }
        self.refused = None;
        self.canceled = None;
    }
}

impl Worker<'_> {
    fn file_action(
        &mut self,
        chat: ChatId,
        action: impl FnOnce(&mut Transfers, &mut Context) -> ConnectionResult,
    ) {
        let index = chat.0 as usize;
        let limited = self.in_call_elsewhere(chat);
        let talk = &mut self.talks[index];
        let last = talk.last;
        let mut c = Context {
            chat,
            root: self.root,
            peer: self.profile.friend(chat).peer,
            downloads: match self.profile.friend(chat).bond {
                Some(Bond::Friend) => self.profile.media_settings().downloads,
                _ => Downloads::Never,
            },
            pictures: &mut self.profile.pictures,
            store: &mut self.profile.history,
            last: &mut talk.last,
            counter: &mut self.request_id,
            session: talk.session.as_mut(),
            limited,
            out: self.out,
        };
        let result = action(&mut talk.files, &mut c);
        if last != talk.last {
            self.chats();
        }
        if result.is_err() {
            self.disconnect(index);
        }
    }

    pub(super) fn select_file(&mut self, chat: ChatId, ticket: Ticket, source: Selection) {
        self.file_action(chat, |f, c| {
            f.select(c, ticket, source);
            Ok(())
        });
    }
    pub(super) fn answer_file(&mut self, chat: ChatId, offer: OfferId, answer: FileAnswer) {
        self.file_action(chat, |f, c| f.answer(c, offer, answer));
    }
    pub(super) fn stop_file(&mut self, chat: ChatId, row: RowId) {
        self.file_action(chat, |f, c| f.stop(c, row));
    }
    pub(super) fn file_event(&mut self, chat: ChatId, event: FileEvent) {
        self.file_action(chat, |f, c| f.network(c, event));
    }
    pub(super) fn disconnect_files(&mut self, index: usize) {
        self.file_action(ChatId(index as u64), |f, c| {
            f.disconnected(c);
            Ok(())
        });
    }
    pub(super) fn poll_files(&mut self) -> bool {
        // Shutdown drains the same jobs as the event loop, including exports
        // that may still have an unencrypted temporary file open.
        let mut active = self.profile.pictures.poll(self.out);
        for i in 0..self.talks.len() {
            let files = &self.talks[i].files;
            if files.active()
                || files.disk_active()
                || files.incoming.as_ref().is_some_and(|o| o.automatic)
                || files.canceled.is_some()
                || files.refused.is_some()
            {
                self.share_uplink(i);
                self.file_action(ChatId(i as u64), |f, c| f.poll(c));
                active |= self.talks[i].files.disk_active();
            }
        }
        active
    }

    pub(super) fn finish_files(&mut self) {
        for i in 0..self.talks.len() {
            self.disconnect_files(i);
        }
        // A verified publication already in progress may still succeed.
        // Leave an unresolved attempt unconfirmed if the disk stops responding.
        let until = Instant::now() + FILE_DRAIN;
        while self.poll_files() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
