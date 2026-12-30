//! One transfer in each direction on a mutually authenticated profile session.
//! Keep disk I/O off the session worker. Any loss of the session ends all
//! transfers, including files that are still awaiting a final receipt.

#[cfg(test)]
mod tests;

use super::{Bulk, Frame, Session, bulk::Pace};
use aws_lc_rs::{
    digest::{Context, SHA256},
    rand,
};
use damson_core::file::{CHUNK_BYTES, FileName, MAX_FILE_BYTES, Packet, WINDOW_BYTES};
use std::io;
use std::time::{Duration, Instant};

/// A local handle. A remote peer cannot choose the target of an old button press.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId(u128);

#[derive(PartialEq, Eq)]
pub enum FileEvent {
    Offered {
        file: FileId,
        name: FileName,
        size: u64,
    },
    Accepted(FileId),
    Chunk {
        file: FileId,
        offset: u64,
        bytes: Vec<u8>,
    },
    Progress {
        file: FileId,
        written: u64,
    },
    /// The wire digest matched. Finish checking and publishing the file locally.
    Complete {
        file: FileId,
        sha256: [u8; 32],
    },
    /// The recipient confirmed publication. Persist before showing delivery.
    Saved(FileId),
    /// Both sides have stopped. The direction is now available for another file.
    Stopped(FileId),
    /// A valid packet was already in flight when the local user stopped.
    Stopping,
}

impl std::fmt::Debug for FileEvent {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("FileEvent")
    }
}

/// Publication and the history update happen before a receipt is attempted.
#[derive(Debug, PartialEq, Eq)]
pub enum FileConfirmationError {
    /// This file isn't awaiting confirmation. The callback did not run.
    Inactive,
    /// The file was published but the local history update failed.
    Record(io::ErrorKind),
    /// History was committed, but writing the receipt failed.
    ReceiptLost(io::ErrorKind),
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn inactive() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

enum Phase {
    Offered,
    Streaming(Context),
    Ended,
}

struct Transfer {
    file: FileId,
    size: u64,
    phase: Phase,
    // These are cumulative byte counts. Only the receiver can advance written.
    sent: u64,
    written: u64,
    sent_at: Option<Instant>,
    pace: Pace,
    stopping: bool,
}

fn next_piece(size: u64, offset: u64) -> usize {
    (size - offset).min(CHUNK_BYTES as u64) as usize
}

impl Transfer {
    fn accept(&mut self) -> io::Result<()> {
        if !matches!(self.phase, Phase::Offered) {
            return Err(invalid());
        }
        self.phase = Phase::Streaming(Context::new(&SHA256));
        Ok(())
    }

    fn allowance(&self) -> usize {
        let n = next_piece(self.size, self.sent);
        if matches!(self.phase, Phase::Streaming(_))
            && self.sent - self.written + n as u64 <= WINDOW_BYTES
        {
            n
        } else {
            0
        }
    }

    fn unconfirmed(&self) -> u64 {
        (self.sent - self.written).div_ceil(CHUNK_BYTES as u64)
    }

    fn chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() || self.allowance() != bytes.len() {
            return Err(invalid());
        }
        let Phase::Streaming(ctx) = &mut self.phase else {
            return Err(invalid());
        };
        ctx.update(bytes);
        self.sent += bytes.len() as u64;
        Ok(())
    }

    fn progress(&mut self, written: u64) -> io::Result<()> {
        if written <= self.written
            || written > self.sent
            || written - self.written != next_piece(self.size, self.written) as u64
        {
            return Err(invalid());
        }
        self.written = written;
        Ok(())
    }

    fn end(&mut self) -> io::Result<[u8; 32]> {
        if self.written != self.size || !matches!(self.phase, Phase::Streaming(_)) {
            return Err(invalid());
        }
        let Phase::Streaming(ctx) = std::mem::replace(&mut self.phase, Phase::Ended) else {
            unreachable!()
        };
        Ok(ctx.finish().as_ref().try_into().expect("SHA-256 length"))
    }
}

// Wire IDs start at one in each direction and never repeat on this connection.
// FileId stays local, including across simultaneous offers and reconnects.
#[derive(Default)]
struct Direction {
    sequence: u128,
    active: Option<Transfer>,
}
impl Direction {
    fn start(&mut self, size: u64) -> io::Result<FileId> {
        if self.active.is_some() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if size > MAX_FILE_BYTES {
            return Err(inactive());
        }
        let mut bytes = [0; 16];
        rand::fill(&mut bytes).map_err(|_| io::ErrorKind::Other)?;
        let file = FileId(u128::from_be_bytes(bytes));
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
        self.active = Some(Transfer {
            file,
            size,
            phase: Phase::Offered,
            sent: 0,
            written: 0,
            sent_at: None,
            pace: Pace::default(),
            stopping: false,
        });
        Ok(file)
    }

    fn local(&mut self, file: FileId) -> io::Result<&mut Transfer> {
        self.active
            .as_mut()
            .filter(|t| t.file == file && !t.stopping)
            .ok_or_else(inactive)
    }
}

#[derive(Default)]
pub(super) struct Files {
    outgoing: Direction,
    incoming: Direction,
    /// Another session is using the local connection for a call.
    limited: bool,
}

impl Files {
    pub(super) fn bulk(&self) -> Bulk {
        self.outgoing
            .active
            .as_ref()
            .map_or_else(Bulk::default, |t| {
                let sending = matches!(t.phase, Phase::Streaming(_)) && !t.stopping;
                Bulk::sender(sending && t.sent < t.size, t.sent_at, &t.pace)
            })
    }

    fn receive(&mut self, id: u128, packet: Packet) -> io::Result<(FileEvent, Option<Packet>)> {
        if let Packet::Offer { name, size } = packet {
            if self.incoming.active.is_some() || self.incoming.sequence.checked_add(1) != Some(id) {
                return Err(invalid());
            }
            let file = self.incoming.start(size)?;
            return Ok((FileEvent::Offered { file, name, size }, None));
        }
        let side = match &packet {
            Packet::Accept | Packet::Progress(_) | Packet::Refuse | Packet::Saved => {
                &mut self.outgoing
            }
            _ => &mut self.incoming,
        };
        if side.sequence != id {
            return Err(invalid());
        }
        let transfer = side.active.as_mut().ok_or_else(invalid)?;
        let file = transfer.file;
        let local_stop = transfer.stopping;
        let event = match packet {
            Packet::Offer { .. } => unreachable!(),
            Packet::Accept => {
                transfer.accept()?;
                FileEvent::Accepted(file)
            }
            Packet::Chunk(bytes) => {
                let offset = transfer.sent;
                transfer.chunk(&bytes)?;
                FileEvent::Chunk {
                    file,
                    offset,
                    bytes,
                }
            }
            Packet::Progress(written) => {
                transfer.progress(written)?;
                transfer.pace.confirmed(Instant::now());
                FileEvent::Progress { file, written }
            }
            Packet::End(sha256) => {
                if transfer.end()? != sha256 {
                    return Err(invalid());
                }
                FileEvent::Complete { file, sha256 }
            }
            Packet::Saved => {
                if !matches!(transfer.phase, Phase::Ended) || local_stop {
                    return Err(invalid());
                }
                side.active = None;
                FileEvent::Saved(file)
            }
            Packet::Cancel | Packet::Refuse => {
                // Close both directions of the stop exchange before reusing a slot.
                if matches!(packet, Packet::Cancel)
                    && matches!(transfer.phase, Phase::Ended)
                    && !local_stop
                {
                    return Err(invalid());
                }
                side.active = None;
                if local_stop {
                    return Ok((FileEvent::Stopped(file), None));
                }
                let ack = if matches!(packet, Packet::Cancel) {
                    Packet::Refuse
                } else {
                    Packet::Cancel
                };
                return Ok((FileEvent::Stopped(file), Some(ack)));
            }
        };
        Ok((
            if local_stop {
                FileEvent::Stopping
            } else {
                event
            },
            None,
        ))
    }
}
impl Session {
    fn files(&mut self) -> io::Result<&mut Files> {
        if self.link.is_none() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.files
            .as_mut()
            .ok_or_else(|| io::ErrorKind::Unsupported.into())
    }

    fn send_packet(&mut self, id: u128, packet: Packet, until: Instant) -> io::Result<()> {
        let limit = self.pending.limit(until);
        self.write(Frame::File { id, packet }, limit)
    }

    pub(super) fn receive_packet(
        &mut self,
        id: u128,
        packet: Packet,
        until: Instant,
    ) -> io::Result<FileEvent> {
        let (event, response) = self.files()?.receive(id, packet)?;
        if let Some(reply) = response {
            self.send_packet(id, reply, until)?;
        }
        Ok(event)
    }

    /// The caller must retain the local source and its own durable record.
    /// No file content can be sent before an Accepted event.
    pub fn offer_file(&mut self, name: FileName, size: u64, until: Instant) -> io::Result<FileId> {
        let side = &mut self.files()?.outgoing;
        let file = side.start(size)?;
        let id = side.sequence;
        self.send_packet(id, Packet::Offer { name, size }, until)?;
        Ok(file)
    }

    /// Call only after explicit consent and successful destination preparation.
    pub fn accept_file(&mut self, file: FileId, until: Instant) -> io::Result<()> {
        let side = &mut self.files()?.incoming;
        side.local(file)?.accept().map_err(|_| inactive())?;
        let id = side.sequence;
        self.send_packet(id, Packet::Accept, until)
    }

    /// Maximum unconfirmed chunks of files and pictures during a call.
    pub const CALL_FILE_CHUNKS: u64 = 2;
    /// Interval between chunks of files and pictures during a call. It gets
    /// shorter on a line that confirms them without delay, and longer on one
    /// with a queue.
    pub const CALL_FILE_INTERVAL: Duration = Duration::from_millis(40);

    /// Reserve bandwidth for a call on a different session. Clearing this flag
    /// leaves pacing for a call on the current session in effect.
    pub fn limit_upload(&mut self, limited: bool) {
        if let Some(files) = &mut self.files {
            files.limited = limited;
        }
    }

    fn paces_files(&self) -> bool {
        self.files.as_ref().is_some_and(|f| f.limited)
            || self.calls.as_ref().is_some_and(|c| c.should_pace_files())
    }

    /// Exact size of the next permitted chunk. Zero means wait or finish.
    pub fn file_allowance(&self, file: FileId) -> usize {
        if self.link.is_none() {
            return 0;
        }
        let Some(files) = &self.files else {
            return 0;
        };
        files
            .outgoing
            .active
            .as_ref()
            .filter(|t| t.file == file && !t.stopping)
            .filter(|t| {
                let now = Instant::now();
                !self.paces_files()
                    || (self.uplink().admits(t.unconfirmed(), t.sent_at, now)
                        && t.pace.has_room(t.unconfirmed(), t.sent_at, now))
            })
            .map_or(0, Transfer::allowance)
    }

    pub fn send_file_chunk(
        &mut self,
        file: FileId,
        bytes: Vec<u8>,
        until: Instant,
    ) -> io::Result<()> {
        if self.file_allowance(file) == 0 {
            return Err(inactive());
        }
        let paced = self.paces_files();
        let side = &mut self.files()?.outgoing;
        let transfer = side.local(file)?;
        transfer.chunk(&bytes).map_err(|_| inactive())?;
        if !paced {
            transfer.pace.release();
        }
        let now = Instant::now();
        transfer.sent_at = Some(now);
        transfer.pace.sent(transfer.unconfirmed(), now);
        let id = side.sequence;
        self.send_packet(id, Packet::Chunk(bytes), until)
    }

    /// Advance exactly one chunk after its successful write to the destination.
    pub fn file_written(&mut self, file: FileId, written: u64, until: Instant) -> io::Result<()> {
        let side = &mut self.files()?.incoming;
        side.local(file)?
            .progress(written)
            .map_err(|_| inactive())?;
        let id = side.sequence;
        self.send_packet(id, Packet::Progress(written), until)
    }

    /// Check the source has ended and wait for all progress reports first.
    /// An end marker still leaves delivery unconfirmed.
    pub fn end_file(&mut self, file: FileId, until: Instant) -> io::Result<()> {
        let side = &mut self.files()?.outgoing;
        let digest = side.local(file)?.end().map_err(|_| inactive())?;
        let id = side.sequence;
        self.send_packet(id, Packet::End(digest), until)
    }

    /// After Complete, publish the export on the file worker. If publication
    /// failed cleanly, use refuse_file instead. Once published, a rejection
    /// would incorrectly tell the sender the transfer was stopped.
    ///
    /// The callback commits only the local history record. The receipt budget
    /// starts afterwards and cannot extend an outstanding text deadline.
    pub fn confirm_file(
        &mut self,
        file: FileId,
        receipt_timeout: Duration,
        commit: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), FileConfirmationError> {
        use FileConfirmationError::{Inactive, ReceiptLost, Record};
        let side = &mut self.files().map_err(|_| Inactive)?.incoming;
        if !matches!(side.local(file).map_err(|_| Inactive)?.phase, Phase::Ended) {
            return Err(Inactive);
        }
        let id = side.sequence;
        if let Err(e) = commit() {
            self.link.take();
            return Err(Record(e.kind()));
        }
        side.active = None;
        let now = Instant::now();
        let until = now.checked_add(receipt_timeout).unwrap_or(now);
        self.send_packet(id, Packet::Saved, until)
            .map_err(|e| ReceiptLost(e.kind()))
    }

    /// Stop sending before the end marker. Already sent bytes cannot be recalled.
    pub fn cancel_file(&mut self, file: FileId, until: Instant) -> io::Result<()> {
        let side = &mut self.files()?.outgoing;
        let t = side.local(file)?;
        if matches!(t.phase, Phase::Ended) {
            return Err(inactive());
        }
        t.stopping = true;
        let id = side.sequence;
        self.send_packet(id, Packet::Cancel, until)
    }

    /// Decline an incoming offer or stop before publication.
    pub fn refuse_file(&mut self, file: FileId, until: Instant) -> io::Result<()> {
        let side = &mut self.files()?.incoming;
        side.local(file)?.stopping = true;
        let id = side.sequence;
        self.send_packet(id, Packet::Refuse, until)
    }
}
