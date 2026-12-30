//! Launch the restricted decoder outside the profile worker. The deadline
//! covers startup and both directions of the exchange, including EOF.
mod clip;
mod clock;
mod controller;
mod drive;
mod output;
pub(in crate::runtime) use controller::Clips;
mod deadline;
use crate::link::{FileProblem, Picture};
use crate::picture::Kind;
use std::sync::mpsc::{self, Receiver, SyncSender};

#[cfg(windows)]
pub(crate) use windows::{clips_supported, finish_previews, prepare_previews, previews_supported};

type Frame = (Vec<u8>, SyncSender<Option<Picture>>);

/// One worker per watched view. The Windows profile and SID stay on that
/// worker. Each frame still requires its own restricted decoder process.
pub(in crate::runtime) struct ViewDecoder(SyncSender<Frame>);

impl ViewDecoder {
    pub(in crate::runtime) fn open() -> Option<Self> {
        #[cfg(windows)]
        return Self::start(windows::open_view);
        #[cfg(not(windows))]
        Self::start(|| Some(|data: &[u8]| decode(Kind::Screen, data).ok()))
    }

    fn start<D>(open: impl FnOnce() -> Option<D> + Send + 'static) -> Option<Self>
    where
        D: FnMut(&[u8]) -> Option<Picture>,
    {
        let (send, frames) = mpsc::sync_channel::<Frame>(1);
        std::thread::Builder::new()
            .spawn(move || {
                let Some(mut decode) = open() else { return };
                for (bytes, result) in frames {
                    let frame = decode(&bytes);
                    let failed = frame.is_none();
                    if result.send(frame).is_err() || failed {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self(send))
    }

    pub(in crate::runtime) fn request(
        view: Option<&Self>,
        bytes: Vec<u8>,
    ) -> Receiver<Option<Picture>> {
        let (send, reply) = mpsc::sync_channel(1);
        if let Some(view) = view {
            // A disconnected reply also reports a startup or scheduling failure.
            let _ = view.0.try_send((bytes, send));
        }
        reply
    }
}

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "windows")]
mod windows;

pub(in crate::runtime) fn preview(
    kind: crate::link::MediaKind,
    data: &[u8],
) -> Result<Picture, FileProblem> {
    match kind {
        crate::link::MediaKind::Picture(kind) => decode(kind, data),
        crate::link::MediaKind::Clip => {
            #[cfg(target_os = "macos")]
            return mac::thumbnail(data).map_err(mac::problem);
            #[cfg(target_os = "windows")]
            return windows::thumbnail(data).map_err(|_| FileProblem::Preview);
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            Err(FileProblem::Preview)
        }
    }
}

pub(in crate::runtime) fn decode(kind: Kind, data: &[u8]) -> Result<Picture, FileProblem> {
    #[cfg(target_os = "macos")]
    return mac::decode(kind, data).map_err(mac::problem);
    #[cfg(target_os = "windows")]
    return windows::decode(kind, data).map_err(|_| FileProblem::Preview);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (kind, data);
        Err(FileProblem::Preview)
    }
}

/// A chosen file as a profile picture for friends.
pub(in crate::runtime) fn portrait(data: &[u8]) -> Result<Vec<u8>, FileProblem> {
    #[cfg(target_os = "macos")]
    return mac::portrait(data).map_err(mac::problem);
    #[cfg(target_os = "windows")]
    return windows::portrait(data).map_err(|_| FileProblem::Preview);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = data;
        Err(FileProblem::Preview)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn one_decoder_lives_until_the_last_frame_of_a_view() {
        let (signal, closed) = mpsc::channel::<()>();
        let view = ViewDecoder::start(move || {
            let mut width = 0;
            Some(move |bytes: &[u8]| {
                let _guard = &signal;
                width += 1;
                (!bytes.is_empty()).then_some(Picture {
                    width,
                    height: 1,
                    frames: vec![],
                })
            })
        })
        .unwrap();
        let request = |bytes| {
            ViewDecoder::request(Some(&view), bytes)
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
        };
        assert_eq!(request(vec![1]).unwrap().width, 1);
        assert_eq!(request(vec![2]).unwrap().width, 2);
        drop(view);
        assert!(matches!(
            closed.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn decoder_start_failure_releases_the_waiting_frame() {
        let view = ViewDecoder::start(|| None::<fn(&[u8]) -> Option<Picture>>).unwrap();
        let reply = ViewDecoder::request(Some(&view), vec![1]);
        assert!(matches!(
            reply.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }
}
