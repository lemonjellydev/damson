//! Launch the restricted decoder outside the profile worker. The deadline
//! covers startup and both directions of the exchange, including EOF.
use crate::link::{FileProblem, Picture};
use crate::picture::Kind;

#[cfg(windows)]
pub(crate) use windows::{finish_previews, prepare_previews, previews_supported};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "windows")]
mod windows;

pub(super) fn decode(kind: Kind, data: &[u8]) -> Result<Picture, FileProblem> {
    #[cfg(target_os = "macos")]
    return mac::decode(kind, data).map_err(|_| FileProblem::Preview);
    #[cfg(target_os = "windows")]
    return windows::decode(kind, data).map_err(|_| FileProblem::Preview);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (kind, data);
        Err(FileProblem::Preview)
    }
}
