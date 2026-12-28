//! Windows restricts both ends of a named pipe at creation. Use the process
//! user's SID even when the account belongs to an administrator group.
#![expect(
    unsafe_code,
    reason = "Windows security descriptors use borrowed buffers"
)]

use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, EqualSid,
        GetKernelObjectSecurity, GetSecurityDescriptorOwner, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorDacl,
        SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{FILE_GENERIC_READ, FILE_GENERIC_WRITE},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

fn with_user<T>(use_sid: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
    #[repr(C)]
    struct User {
        header: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }

    let mut handle = null_mut();
    // SAFETY: The process pseudo-handle is valid for this call. On success
    // OpenProcessToken returns a new handle that OwnedHandle closes once.
    let token = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) == 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(handle)
    };
    let mut user = User {
        header: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut used = 0;
    // SAFETY: The buffer is aligned for TOKEN_USER and includes room for
    // the largest SID. The callback uses the SID before the buffer goes away.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            (&raw mut user).cast(),
            size_of::<User>() as u32,
            &mut used,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    use_sid(user.header.User.Sid)
}

pub(super) fn create(options: &ServerOptions, name: &str) -> io::Result<NamedPipeServer> {
    // FILE_GENERIC_WRITE includes FILE_CREATE_PIPE_INSTANCE, required for
    // accepting the next client while the previous connection is in use.
    const RIGHTS: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const ACL_BYTES: usize =
        size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize;
    with_user(|sid| {
        let mut storage = [0u32; ACL_BYTES.div_ceil(size_of::<u32>())];
        let acl = storage.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = (&raw mut descriptor).cast();
        // SAFETY: The DWORD-aligned ACL has room for a single maximum-size
        // entry. The descriptor borrows the SID and ACL until pipe creation
        // returns. No handle or borrowed storage is inherited by a child.
        unsafe {
            if InitializeAcl(acl, size_of_val(&storage) as u32, ACL_REVISION) == 0
                || AddAccessAllowedAce(acl, ACL_REVISION, RIGHTS, sid) == 0
                || InitializeSecurityDescriptor(sd, SECURITY_DESCRIPTOR_REVISION) == 0
                || SetSecurityDescriptorOwner(sd, sid, 0) == 0
                || SetSecurityDescriptorDacl(sd, 1, acl, 0) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            options.create_with_security_attributes_raw(name, (&raw mut attributes).cast())
        }
    })
}

/// A stale endpoint file may outlive its original server. Check the owner
/// on the open handle before writing even a command byte.
pub(super) fn verify_owner(pipe: &impl AsRawHandle) -> io::Result<()> {
    let mut buffer = [0usize; 64];
    let mut used = 0;
    let sd = buffer.as_mut_ptr().cast();
    let mut owner = null_mut();
    let mut defaulted = 0;
    // SAFETY: Query only the owner. The kernel writes the self-relative
    // descriptor into the aligned buffer. The SID is valid within it until
    // the comparison finishes. A failed or incomplete query denies access.
    unsafe {
        if GetKernelObjectSecurity(
            pipe.as_raw_handle(),
            OWNER_SECURITY_INFORMATION,
            sd,
            size_of_val(&buffer) as u32,
            &mut used,
        ) == 0
            || GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) == 0
        {
            return Err(io::Error::last_os_error());
        }
        if owner.is_null() || !with_user(|sid| Ok(EqualSid(sid, owner) != 0))? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorDacl,
    };

    #[test]
    fn only_the_process_user_is_granted_pipe_access() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let id = crate::runtime::vault::random::<16>().unwrap();
        let name = format!(r"\\.\pipe\damson-{}", crate::runtime::vault::hex(&id));
        let pipe = super::super::local::pipe(&name, true).unwrap();
        verify_owner(&pipe).unwrap();
        let mut descriptor = [0usize; 512];
        let mut used = 0;
        let mut present = 0;
        let mut defaulted = 0;
        let mut acl = null_mut();
        let mut entry = null_mut();
        // SAFETY: The pipe and descriptor storage outlive the returned ACL,
        // entry and SID. Each query must succeed before its result is used.
        unsafe {
            let sd = descriptor.as_mut_ptr().cast();
            assert_ne!(
                GetKernelObjectSecurity(
                    pipe.as_raw_handle(),
                    DACL_SECURITY_INFORMATION,
                    sd,
                    size_of_val(&descriptor) as u32,
                    &mut used,
                ),
                0
            );
            assert_ne!(
                GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted),
                0
            );
            assert!(present != 0 && !acl.is_null());
            assert_eq!((*acl).AceCount, 1);
            assert_ne!(GetAce(acl, 0, &mut entry), 0);
            let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
            assert_eq!((*ace).Header.AceType, 0); // ACCESS_ALLOWED_ACE_TYPE
            assert_eq!((*ace).Mask, FILE_GENERIC_READ | FILE_GENERIC_WRITE);
            with_user(|sid| {
                assert_ne!(EqualSid(sid, (&raw mut (*ace).SidStart).cast()), 0);
                Ok(())
            })
            .unwrap();
        }
    }
}
