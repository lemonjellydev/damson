//! The timer interrupts both directions, including a write blocked on a full
//! pipe. Pausing an idle player leaves no timer running.
use std::io::{self, ErrorKind};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::Instant;

pub(super) struct Deadline {
    sender: SyncSender<Option<Instant>>,
    current: Option<Instant>,
}

fn expired() -> io::Error {
    ErrorKind::TimedOut.into()
}

impl Deadline {
    pub(super) fn set(&mut self, next: Option<Instant>) -> io::Result<()> {
        self.check()?;
        if self.current != next {
            self.sender.send(next).map_err(|_| expired())?;
            self.current = next;
        }
        self.check()
    }

    fn check(&self) -> io::Result<()> {
        if self.current.is_some_and(|until| Instant::now() >= until) {
            return Err(expired());
        }
        Ok(())
    }
}

pub(super) fn bounded<T>(
    until: Instant,
    interrupt: impl FnOnce() + Send,
    run: impl FnOnce(&mut Deadline) -> io::Result<T>,
) -> io::Result<T> {
    std::thread::scope(|scope| {
        let (sender, events) = mpsc::sync_channel(0);
        let timer = std::thread::Builder::new().spawn_scoped(scope, move || {
            let mut deadline = Some(until);
            loop {
                let next = match deadline {
                    Some(end) => events.recv_timeout(end.saturating_duration_since(Instant::now())),
                    None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
                };
                match next {
                    Ok(time) => deadline = time,
                    Err(RecvTimeoutError::Timeout) => {
                        interrupt();
                        return Err(expired());
                    }
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
        })?;
        let mut deadline = Deadline {
            sender,
            current: Some(until),
        };
        let result = deadline.check().and_then(|_| run(&mut deadline));
        let active = deadline.check();
        drop(deadline);
        timer
            .join()
            .map_err(|_| io::Error::from(ErrorKind::Other))??;
        active?;
        result
    })
}
