#![expect(
    unsafe_code,
    reason = "Transfer one connected socket to the bundled XPC service"
)]
use super::{
    clip,
    deadline::{self, Deadline},
};
use crate::link::FileProblem;
use crate::picture::{Kind, Picture, read_portrait, request};
use std::ffi::c_void;
use std::io::{self, ErrorKind, Read};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

// Relay latency checks can hold the last descriptors until their three second
// timeout. The wait counts toward the deadline of the whole decode.
const CHANNEL_WAIT: Duration = Duration::from_secs(3);
const CHANNEL_RETRY: Duration = Duration::from_millis(100);

unsafe extern "C" {
    fn damson_preview_open(socket: i32, role: u32) -> *mut c_void;
    fn damson_preview_close(owner: *mut c_void);
}

#[repr(u32)]
enum Role {
    Picture = 0,
    Thumbnail = 1,
    Playback = 2,
}

struct Connection(NonNull<c_void>);
impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: Each successful open transfers one retained connection.
        unsafe { damson_preview_close(self.0.as_ptr()) };
    }
}

/// The process or the system has no free descriptor.
fn descriptor_shortage(error: &io::Error) -> bool {
    const ENFILE: i32 = 23;
    const EMFILE: i32 = 24;
    matches!(error.raw_os_error(), Some(ENFILE | EMFILE))
}

/// A shortage is local and temporary. Report it separately so that valid
/// media is not treated as malformed.
pub(super) fn problem(error: io::Error) -> FileProblem {
    if descriptor_shortage(&error) {
        FileProblem::Busy
    } else {
        FileProblem::Preview
    }
}

/// XPC needs one more descriptor to start the service and does not report a
/// shortage. Check for it together with the pair. Only this step can be
/// repeated, because no service has been contacted and no media sent.
fn open_channel(patience: Duration) -> io::Result<(UnixStream, UnixStream)> {
    let until = Instant::now() + patience;
    loop {
        let ends = UnixStream::pair().and_then(|(channel, peer)| {
            drop(peer.try_clone()?);
            Ok((channel, peer))
        });
        match ends {
            Err(error) if descriptor_shortage(&error) => {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(left.min(CHANNEL_RETRY));
            }
            result => return result,
        }
    }
}

fn connect<T>(
    role: Role,
    patience: Duration,
    run: impl FnOnce(&UnixStream, &mut Deadline) -> io::Result<T>,
) -> io::Result<T> {
    let until = Instant::now() + Duration::from_secs(5);
    let (channel, peer) = open_channel(patience)?;
    // SAFETY: The descriptor remains valid until XPC has duplicated it.
    let raw = unsafe { damson_preview_open(peer.as_raw_fd(), role as u32) };
    let Some(raw) = NonNull::new(raw) else {
        // Another thread can take the last descriptor after the check.
        drop(peer.try_clone()?);
        return Err(ErrorKind::PermissionDenied.into());
    };
    let _service = Connection(raw);
    drop(peer);
    bounded(&channel, until, run)
}

fn bounded<T>(
    mut channel: &UnixStream,
    until: Instant,
    run: impl FnOnce(&UnixStream, &mut Deadline) -> io::Result<T>,
) -> io::Result<T> {
    let stop = channel;
    deadline::bounded(
        until,
        || {
            let _ = stop.shutdown(Shutdown::Both);
        },
        |timer| {
            let mut ready = [0; 4];
            channel.read_exact(&mut ready)?;
            if ready != *b"DMS1" {
                return Err(ErrorKind::InvalidData.into());
            }
            run(channel, timer)
        },
    )
}

pub(super) fn decode(kind: Kind, data: &[u8]) -> io::Result<Picture> {
    // A late screen frame is stale. Only received media can wait.
    let patience = match kind {
        Kind::Screen => Duration::ZERO,
        _ => CHANNEL_WAIT,
    };
    connect(Role::Picture, patience, |socket, _| {
        request(socket, kind, data)?;
        socket.shutdown(Shutdown::Write)?;
        Picture::read(socket, kind)
    })
}

pub(super) fn portrait(data: &[u8]) -> io::Result<Vec<u8>> {
    connect(Role::Picture, CHANNEL_WAIT, |socket, _| {
        request(socket, Kind::Portrait, data)?;
        socket.shutdown(Shutdown::Write)?;
        read_portrait(socket)
    })
}

pub(super) fn thumbnail(data: &[u8]) -> io::Result<Picture> {
    connect(Role::Thumbnail, CHANNEL_WAIT, |socket, timer| {
        clip::thumbnail(socket, socket, timer, data)
    })
}

pub(super) fn play<T>(
    data: &[u8],
    run: impl FnOnce(&mut dyn clip::Playback) -> io::Result<T>,
) -> io::Result<T> {
    connect(Role::Playback, Duration::ZERO, |socket, timer| {
        clip::play(socket, socket, timer, data, run)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::process::Command;

    /// Occupy every free descriptor of this process.
    fn fill() -> Vec<File> {
        let mut held = Vec::new();
        loop {
            match File::open("/dev/null") {
                Ok(file) => held.push(file),
                Err(error) => {
                    assert!(descriptor_shortage(&error));
                    return held;
                }
            }
        }
    }

    #[test]
    fn only_received_media_waits_for_descriptors() {
        const CHILD: &str = "DAMSON_DESCRIPTOR_TEST_CHILD";
        const PASSED: i32 = 73;
        if std::env::var_os(CHILD).is_none() {
            // The limit is process-wide. Exhaust it in a child so that tests
            // running in parallel keep their descriptors.
            let name = concat!(
                module_path!(),
                "::only_received_media_waits_for_descriptors"
            );
            let status = Command::new("/bin/sh")
                .args(["-c", "ulimit -n 64 && exec \"$0\" \"$@\""])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", name.split_once("::").unwrap().1])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(PASSED));
            return;
        }

        let mut held = fill();
        assert!(held.len() < 64);
        let start = Instant::now();
        let screen = decode(Kind::Screen, b"").err().map(problem);
        let playback = play(b"", |_| Ok(())).err().map(problem);
        assert_eq!([screen, playback], [Some(FileProblem::Busy); 2]);
        assert!(start.elapsed() < CHANNEL_WAIT / 2);

        // Two descriptors hold the pair but leave none for XPC.
        held.truncate(held.len() - 2);
        let patience = Duration::from_millis(250);
        let start = Instant::now();
        let expired = open_channel(patience).unwrap_err();
        assert!(descriptor_shortage(&expired));
        assert!((patience..CHANNEL_WAIT).contains(&start.elapsed()));

        type Decode = fn() -> io::Result<Picture>;
        let received: [Decode; 2] = [|| decode(Kind::Png, b""), || thumbnail(b"")];
        for attempt in received {
            held.extend(fill());
            let released = held.split_off(held.len() - 3);
            let result = std::thread::scope(|scope| {
                scope.spawn(move || {
                    std::thread::sleep(Duration::from_millis(250));
                    drop(released);
                });
                attempt()
            });
            // The test program contains no decoder service. Reaching that
            // failure shows that the channel opened after the release.
            assert_eq!(result.err().map(problem), Some(FileProblem::Preview));
        }
        std::process::exit(PASSED);
    }

    #[test]
    fn a_stalled_service_cannot_keep_the_reader_alive() {
        let (client, _silent) = UnixStream::pair().unwrap();
        let until = Instant::now() + Duration::from_millis(30);
        assert_eq!(
            bounded(&client, until, |_, _| Ok(())).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
    }

    #[test]
    fn a_stalled_service_cannot_keep_the_writer_alive() {
        let (client, mut silent) = UnixStream::pair().unwrap();
        silent.write_all(b"DMS1").unwrap();
        let until = Instant::now() + Duration::from_millis(30);
        let result = bounded(&client, until, |mut socket, _| {
            let chunk = [1; 16 * 1024];
            (0..768).try_for_each(|_| socket.write_all(&chunk))
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn resuming_an_idle_channel_rearms_the_deadline() {
        let (client, mut silent) = UnixStream::pair().unwrap();
        silent.write_all(b"DMS1").unwrap();
        let until = Instant::now() + Duration::from_millis(100);
        let result = bounded(&client, until, |mut socket, timer| {
            timer.set(None)?;
            std::thread::sleep(Duration::from_millis(120));
            timer.set(Some(Instant::now() + Duration::from_millis(30)))?;
            socket.read_exact(&mut [0])
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
    }
}
