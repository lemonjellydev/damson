//! Fixed-length buffers are the entire boundary with Security.framework.
use crate::link::ProfileProblem;
use std::path::Path;
use zeroize::Zeroizing;
type Result<T> = std::result::Result<T, ProfileProblem>;

#[cfg(target_os = "macos")]
mod native {
    #![expect(
        unsafe_code,
        reason = "Call the three fixed-size C functions in keychain.c"
    )]
    use super::*;
    unsafe extern "C" {
        fn damson_store(id: *const u8, key: *const u8) -> i32;
        fn damson_load(id: *const u8, key: *mut u8) -> i32;
        fn damson_remove(id: *const u8) -> i32;
    }
    fn check(status: i32) -> Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(ProfileProblem::KeysUnavailable)
        }
    }
    pub fn store(_: &Path, id: &[u8; 32], key: &[u8; 32]) -> Result<()> {
        // SAFETY: Both arguments are exactly 32 readable bytes. The function retains neither.
        check(unsafe { damson_store(id.as_ptr(), key.as_ptr()) })
    }
    pub fn load(_: &Path, id: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>> {
        let mut key = Zeroizing::new([0; 32]);
        // SAFETY: The destination is exclusively borrowed for the synchronous 32-byte copy.
        check(unsafe { damson_load(id.as_ptr(), key.as_mut_ptr()) })?;
        Ok(key)
    }
    pub fn remove(_: &Path, id: &[u8; 32]) -> Result<()> {
        // SAFETY: Only the 32-byte ID is read, for the duration of this call.
        check(unsafe { damson_remove(id.as_ptr()) })
    }
}

#[cfg(not(target_os = "macos"))]
mod native {
    use super::*;
    pub fn store(_: &Path, _: &[u8; 32], _: &[u8; 32]) -> Result<()> {
        Err(ProfileProblem::KeysUnavailable)
    }
    pub fn load(_: &Path, _: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>> {
        Err(ProfileProblem::KeysUnavailable)
    }
    pub fn remove(_: &Path, _: &[u8; 32]) -> Result<()> {
        Err(ProfileProblem::KeysUnavailable)
    }
}
pub use native::{load, remove, store};
