//! A clip uses one ordered channel until the user leaves the conversation.
//! Outstanding replies retain their original deadlines across seeks.
use super::deadline::Deadline;
use crate::picture::playing::{self, Ahead, Format, Order, Step};
use crate::picture::{Frame, Picture};
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::time::{Duration, Instant};

const ANSWER: Duration = Duration::from_secs(3);

pub(super) trait Playback {
    fn format(&self) -> Format;
    fn next_deadline(&self) -> Option<Instant>;
    fn seek(&mut self, to_us: u32);
    fn latest(&self) -> Option<&Step>;
    fn peek(&self) -> Option<&Step>;
    fn take(&mut self) -> Option<Step>;
    /// Fill available credit and read at most one answer. Returns false
    /// when the decoder needs no attention until the next seek or step.
    fn pump(&mut self) -> io::Result<bool>;
    fn finished(&self) -> bool;
}

struct Session<'a, R, W> {
    reader: R,
    writer: W,
    timer: &'a mut Deadline,
    format: Format,
    ahead: Ahead,
    deadlines: VecDeque<Instant>,
}

fn begin(reader: &mut impl Read, writer: &mut impl Write, data: &[u8]) -> io::Result<Format> {
    playing::request(writer, data)?;
    Format::read(reader)
}

pub(super) fn thumbnail(
    mut reader: impl Read,
    mut writer: impl Write,
    timer: &mut Deadline,
    data: &[u8],
) -> io::Result<Picture> {
    let format = begin(&mut reader, &mut writer, data)?;
    let mut ahead = Ahead::new(format);
    timer.set(Some(Instant::now() + ANSWER))?;
    ahead
        .order()
        .ok_or(ErrorKind::InvalidData)?
        .write(&mut writer)?;
    ahead.reply(format.read_reply(&mut reader)?)?;
    let rgba = ahead
        .take()
        .and_then(|step| step.frame)
        .ok_or(ErrorKind::InvalidData)?;
    Ok(Picture {
        width: format.width,
        height: format.height,
        frames: vec![Frame {
            delay_ms: format.length_us.div_ceil(1000),
            rgba,
        }],
    })
}

pub(super) fn play<T>(
    mut reader: impl Read,
    mut writer: impl Write,
    timer: &mut Deadline,
    data: &[u8],
    run: impl FnOnce(&mut dyn Playback) -> io::Result<T>,
) -> io::Result<T> {
    let format = begin(&mut reader, &mut writer, data)?;
    timer.set(None)?;
    run(&mut Session {
        reader,
        writer,
        timer,
        format,
        ahead: Ahead::new(format),
        deadlines: VecDeque::new(),
    })
}

impl<R: Read, W: Write> Playback for Session<'_, R, W> {
    fn format(&self) -> Format {
        self.format
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.deadlines.front().copied()
    }

    fn seek(&mut self, to_us: u32) {
        self.ahead.seek(to_us);
    }

    fn latest(&self) -> Option<&Step> {
        self.ahead.latest()
    }
    fn peek(&self) -> Option<&Step> {
        self.ahead.peek()
    }

    fn take(&mut self) -> Option<Step> {
        self.ahead.take()
    }

    fn pump(&mut self) -> io::Result<bool> {
        while let Some(order) = self.ahead.order() {
            let until = Instant::now() + ANSWER;
            self.timer
                .set(Some(self.next_deadline().unwrap_or(until)))?;
            order.write(&mut self.writer)?;
            if matches!(order, Order::Next { .. }) {
                self.deadlines.push_back(until);
            }
        }
        let Some(_) = self.deadlines.pop_front() else {
            return Ok(false);
        };
        self.ahead
            .reply(self.format.read_reply(&mut self.reader)?)?;
        self.timer.set(self.next_deadline())?;
        Ok(true)
    }

    fn finished(&self) -> bool {
        self.ahead.finished() && !self.ahead.waits()
    }
}
