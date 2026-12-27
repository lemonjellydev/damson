#![expect(
    unsafe_code,
    reason = "Transfer one connected socket to the bundled XPC service"
)]
use crate::picture::{Kind, Picture, request};
use std::ffi::c_void;
use std::io::{self, ErrorKind, Read};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn damson_preview_open(socket: i32) -> *mut c_void;
    fn damson_preview_close(owner: *mut c_void);
}

struct Connection(NonNull<c_void>);
impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: Each successful open transfers one retained connection.
        unsafe { damson_preview_close(self.0.as_ptr()) };
    }
}

fn exchange(mut socket: &UnixStream, kind: Kind, data: &[u8]) -> io::Result<Picture> {
    let mut ready = [0; 4];
    socket.read_exact(&mut ready)?;
    if ready != *b"DMS1" {
        return Err(ErrorKind::InvalidData.into());
    }
    request(&mut socket, kind, data)?;
    socket.shutdown(Shutdown::Write)?;
    Picture::read(&mut socket, kind)
}

fn bounded(socket: UnixStream, until: Instant, kind: Kind, data: &[u8]) -> io::Result<Picture> {
    // A trickle of bytes can reset a per-read timeout. Shut down the whole
    // exchange at one absolute deadline, even when the service stops reading.
    std::thread::scope(|scope| {
        let (done, wait) = std::sync::mpsc::sync_channel::<()>(0);
        let channel = &socket;
        let timer = std::thread::Builder::new().spawn_scoped(scope, move || {
            let time = until.saturating_duration_since(Instant::now());
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(time) {
                let _ = channel.shutdown(Shutdown::Both);
            }
        })?;
        let result = exchange(&socket, kind, data);
        drop(done);
        timer
            .join()
            .map_err(|_| io::Error::from(ErrorKind::Other))?;
        if Instant::now() >= until {
            return Err(ErrorKind::TimedOut.into());
        }
        result
    })
}

pub(super) fn decode(kind: Kind, data: &[u8]) -> io::Result<Picture> {
    let (socket, peer) = UnixStream::pair()?;
    let limit = Duration::from_secs(5);
    socket.set_read_timeout(Some(limit))?;
    socket.set_write_timeout(Some(limit))?;
    let until = Instant::now() + limit;
    // SAFETY: The descriptor remains valid until XPC has duplicated it.
    let raw = unsafe { damson_preview_open(peer.as_raw_fd()) };
    drop(peer);
    let _service = Connection(NonNull::new(raw).ok_or(ErrorKind::PermissionDenied)?);
    bounded(socket, until, kind, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_stalled_service_cannot_keep_the_reader_alive() {
        let (client, _silent) = UnixStream::pair().unwrap();
        let until = Instant::now() + Duration::from_millis(30);
        assert!(
            matches!(bounded(client, until, Kind::Jpeg, &[1]), Err(err) if err.kind() == ErrorKind::TimedOut)
        );
    }
}
