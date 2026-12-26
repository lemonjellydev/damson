//! Byte streams for connections selected by the application.

use std::io;
use std::net::TcpStream;
use std::time::Instant;

/// A single ordered stream to an explicitly selected relay endpoint.
///
/// The adapter must enforce the destination list, disable direct paths and
/// automatic lookup, and keep the same connection throughout. These operations
/// run on a worker thread. Use bounded buffers and honor absolute deadlines
/// even on partial progress. A read of zero bytes from a nonempty buffer means
/// EOF. Return ConnectionAborted on cancellation. Interrupted is retried.
/// A successful write must make progress without a separate flush. On normal
/// drop, hand outstanding writes to a bounded background drain so a final
/// reply can reach the peer. Never wait for delivery on the dropping thread.
///
/// This stream carries TLS records. The relay cannot authorize a contact.
pub trait RelayStream: Send + 'static {
    /// The listener endpoint and operator verified by the adapter, on either side.
    fn route(&self) -> crate::pairing::RelayRoute;

    fn read_until(&mut self, data: &mut [u8], deadline: Instant) -> io::Result<usize>;
    fn write_until(&mut self, data: &[u8], deadline: Instant) -> io::Result<usize>;

    /// Include buffered data and end of stream. None means poll immediately.
    /// Preserve any bytes read during the check for the next read. After a
    /// positive result the next nonempty read must return immediately with
    /// data, EOF or an error. It must not wait to fill the supplied buffer.
    fn readable(&mut self, deadline: Option<Instant>) -> io::Result<bool>;

    /// Make current and future operations fail with ConnectionAborted, including
    /// writes and reads of buffered bytes. Written bytes may never be sent.
    /// Dropping this handle without calling it must leave the stream open.
    fn interrupt(&self) -> Box<dyn FnOnce() + Send>;
}

pub(crate) enum Wire {
    Local(TcpStream),
    Relay(Box<dyn RelayStream>),
}

impl From<TcpStream> for Wire {
    fn from(stream: TcpStream) -> Self {
        Self::Local(stream)
    }
}

impl Wire {
    pub(crate) fn interrupt(&self) -> io::Result<Box<dyn FnOnce() + Send>> {
        match self {
            Self::Local(stream) => {
                let copy = stream.try_clone()?;
                Ok(Box::new(move || {
                    let _ = copy.shutdown(std::net::Shutdown::Both);
                }))
            }
            Self::Relay(stream) => Ok(stream.interrupt()),
        }
    }

    pub(crate) fn idle(&mut self) -> bool {
        let socket = match self {
            Self::Relay(stream) => return matches!(stream.readable(None), Ok(false)),
            Self::Local(socket) => socket,
        };
        if socket.set_nonblocking(true).is_err() {
            return false;
        }
        let idle = matches!(socket.peek(&mut [0]),Err(e) if e.kind()==io::ErrorKind::WouldBlock);
        socket.set_nonblocking(false).is_ok() && idle
    }
}
