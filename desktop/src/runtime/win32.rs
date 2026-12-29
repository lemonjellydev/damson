//! Windows equivalents of the profile directory, lock, durable replacement
//! and per-user key storage. No UI prompts on the storage worker.
#![expect(unsafe_code, reason = "Narrow calls to the Windows SDK")]
use super::vault::{Result, disk};
use crate::link::ProfileProblem::*;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        GetDriveTypeW, GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW,
    },
    System::{Com::CoTaskMemFree, WindowsProgramming::DRIVE_FIXED},
    UI::Shell::{
        FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_Windows, KF_FLAG_DONT_VERIFY,
        SHGetKnownFolderPath,
    },
};

pub(crate) fn window_error() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows_sys::core::w;
    // SAFETY: Both strings are static, NUL-terminated UTF-16. The dialog has no owner.
    unsafe {
        MessageBoxW(
            null_mut(),
            w!("Damson has to close because of a problem with its window."),
            w!("Damson"),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub(super) fn local_app_data() -> Option<PathBuf> {
    folder(&FOLDERID_LocalAppData).filter(|path| local_folder(path))
}

pub(super) fn windows_directory() -> Option<PathBuf> {
    folder(&FOLDERID_Windows).filter(|path| local_folder(path))
}

pub(super) fn root() -> Option<PathBuf> {
    local_app_data().map(|path| path.join("Damson"))
}

/// Where the browser puts files. It can be on any disk.
pub(crate) fn downloads() -> Option<PathBuf> {
    folder(&FOLDERID_Downloads)
}

fn folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    let mut name = null_mut();
    // SAFETY: The current user's folder is returned as a task-allocated,
    // NUL-terminated UTF-16 path. Release it even when the lookup fails.
    unsafe {
        let result = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, null_mut(), &mut name);
        if name.is_null() {
            return None;
        }
        let path = if result >= 0 {
            (0..32768).find(|&i| *name.add(i) == 0).map(|len| {
                PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(name, len)))
            })
        } else {
            None
        };
        CoTaskMemFree(name.cast());
        path
    }
}

pub(super) fn local_folder(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: drive holds a terminated drive root for this call.
    if !path.is_absolute() || unsafe { GetDriveTypeW(drive.as_ptr()) } != DRIVE_FIXED {
        return false;
    }
    // Reject links before inspecting any descendants of a redirected folder.
    let parents: Vec<_> = path.ancestors().collect();
    parents.into_iter().rev().all(|p| {
        p.symlink_metadata()
            .is_ok_and(|m| m.is_dir() && ordinary(&m))
    })
}

pub(super) fn ordinary(meta: &std::fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn check_file(file: File) -> io::Result<File> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: We own the handle for the duration of this call. The output is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks != 1 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

pub(super) fn read_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    check_file(file)
}

pub(super) fn check_history(path: &Path) -> Result<()> {
    for item in [
        "history.sqlite",
        "history.sqlite-wal",
        "history.sqlite-shm",
        "history.sqlite-journal",
    ] {
        match read_file(&path.join(item)) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(disk(e)),
        }
    }
    Ok(())
}

pub(super) fn lock(dir: &Path) -> Result<File> {
    // Share mode zero excludes other instances until the handle closes.
    // The marker can survive a crash. Its existence alone never owns a lock.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir.join("lock"))
        .map_err(|e| {
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                InUse
            } else {
                disk(e)
            }
        })?;
    check_file(file).map_err(disk)
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = path.as_os_str().encode_wide().collect();
    if units.is_empty() || units.len() >= 32767 || units.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    units.push(0);
    Ok(units)
}

pub(super) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    let from = wide(from)?;
    let to = wide(to)?;
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    retry_replace(|| {
        // SAFETY: Both paths are NUL-terminated and live through the synchronous move.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

fn retry_replace(mut attempt: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    // Another reader may briefly prevent replacement. Bound the total
    // requested sleep to 100 ms on the profile worker. Never delete the old file.
    for delay in [10, 30, 60] {
        match attempt() {
            Err(e) if matches!(e.raw_os_error(), Some(code) if code == ERROR_ACCESS_DENIED as i32 || code == ERROR_SHARING_VIOLATION as i32) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    attempt()
}

pub(crate) mod keys {
    use super::*;
    use std::io::{Read, Write};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
        Storage::FileSystem::FILE_FLAG_WRITE_THROUGH,
    };
    use zeroize::{Zeroize, Zeroizing};

    const MAX_WRAPPED: usize = 4096;
    const FILE: &str = "key";

    fn transform(id: &[u8; 32], input: &[u8], protect: bool) -> Result<Zeroizing<Vec<u8>>> {
        let data = CRYPT_INTEGER_BLOB {
            cbData: input.len().try_into().map_err(|_| KeysUnavailable)?,
            pbData: input.as_ptr().cast_mut(),
        };
        let entropy = CRYPT_INTEGER_BLOB {
            cbData: 32,
            pbData: id.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: Both input blobs are read-only and live until the call returns.
        // DPAPI allocates the result. Bind it to this user and this profile ID.
        let ok = unsafe {
            if protect {
                CryptProtectData(
                    &data,
                    null(),
                    &entropy,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &data,
                    null_mut(),
                    &entropy,
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if ok == 0 || output.pbData.is_null() {
            return Err(KeysUnavailable);
        }
        // SAFETY: A successful call supplies cbData initialized bytes in a
        // LocalAlloc buffer. Copy only a bounded result, wipe and release it.
        unsafe {
            let bytes = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let result = if (protect && (1..=MAX_WRAPPED).contains(&bytes.len()))
                || (!protect && bytes.len() == 32)
            {
                Ok(Zeroizing::new(bytes.to_vec()))
            } else {
                Err(KeysUnavailable)
            };
            bytes.zeroize();
            LocalFree(output.pbData.cast());
            result
        }
    }

    pub(crate) fn store(dir: &Path, id: &[u8; 32], key: &[u8; 32]) -> Result<()> {
        let bytes = transform(id, key, true)?;
        let path = dir.join(FILE);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_WRITE_THROUGH)
            .open(&path)
            .map_err(disk)?;
        if let Err(e) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
            drop(file);
            std::fs::remove_file(path).map_err(disk)?;
            return Err(disk(e));
        }
        Ok(())
    }

    pub(crate) fn load(dir: &Path, id: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>> {
        let mut bytes = Zeroizing::new(Vec::new());
        read_file(&dir.join(FILE))
            .and_then(|f| f.take(MAX_WRAPPED as u64 + 1).read_to_end(&mut bytes))
            .map_err(|_| KeysUnavailable)?;
        if !(1..=MAX_WRAPPED).contains(&bytes.len()) {
            return Err(KeysUnavailable);
        }
        let plain = transform(id, &bytes, false)?;
        let mut key = Zeroizing::new([0; 32]);
        key.copy_from_slice(&plain);
        Ok(key)
    }

    pub(crate) fn remove(dir: &Path, _: &[u8; 32]) -> Result<()> {
        std::fs::remove_file(dir.join(FILE)).map_err(disk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::vault::{hex, random};
    use std::fs;
    use zeroize::Zeroizing;

    #[test]
    fn only_transient_replacement_failures_get_a_bounded_retry() {
        let mut calls = 0;
        retry_replace(|| {
            calls += 1;
            if calls == 1 {
                Err(io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION as i32))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
        calls = 0;
        let error = retry_replace(|| {
            calls += 1;
            Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32))
        })
        .unwrap_err();
        assert_eq!(calls, 4);
        assert_eq!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        calls = 0;
        assert!(
            retry_replace(|| {
                calls += 1;
                Err(io::ErrorKind::StorageFull.into())
            })
            .is_err()
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn sharing_conflict_preserves_both_files_until_the_reader_closes() {
        let path = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        fs::create_dir(&path).unwrap();
        let file = path.join("profile");
        let temp = path.join("next");
        fs::write(&file, b"previous").unwrap();
        fs::write(&temp, b"replacement").unwrap();
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        assert!(replace(&temp, &file).is_err());
        drop(locked);
        assert_eq!(fs::read(&file).unwrap(), b"previous");
        assert_eq!(fs::read(&temp).unwrap(), b"replacement");
        // A shared reader may prevent replacement. Its handle must still read
        // the original contents even if the directory entry changed.
        let reader = read_file(&file).unwrap();
        let result = replace(&temp, &file);
        assert_eq!(std::io::read_to_string(reader).unwrap(), "previous");
        if let Err(err) = result {
            assert!(matches!(
                err.raw_os_error(),
                Some(code) if code == ERROR_ACCESS_DENIED as i32 || code == ERROR_SHARING_VIOLATION as i32
            ));
            assert_eq!(fs::read(&file).unwrap(), b"previous");
            assert_eq!(fs::read(&temp).unwrap(), b"replacement");
            replace(&temp, &file).unwrap();
        }
        assert_eq!(fs::read(&file).unwrap(), b"replacement");
        assert!(!temp.try_exists().unwrap());
        fs::remove_file(file).unwrap();
        fs::remove_dir(path).unwrap();
    }

    #[test]
    fn failed_save_keeps_the_encrypted_profile_until_retry() {
        use crate::runtime::vault;

        let path = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        fs::create_dir(&path).unwrap();
        let file = path.join("profile");
        let key = Zeroizing::new(random().unwrap());
        let saved = Zeroizing::new(b"saved".to_vec());
        let next = Zeroizing::new(b"next".to_vec());
        vault::write(&file, &key, b"book", saved.clone()).unwrap();
        let before = fs::read(&file).unwrap();

        let locked = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let mut replaced = true;
        assert!(vault::replace(&file, &key, b"book", next.clone(), &mut replaced).is_err());
        assert!(!replaced);
        drop(locked);
        assert_eq!(fs::read(&file).unwrap(), before);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        assert!(vault::read(&file, &key, b"book", 128).unwrap() == saved);

        vault::replace(&file, &key, b"book", next.clone(), &mut replaced).unwrap();
        assert!(replaced);
        assert!(vault::read(&file, &key, b"book", 128).unwrap() == next);
        fs::remove_file(file).unwrap();
        fs::remove_dir(path).unwrap();
    }

    #[test]
    fn protected_key_requires_the_original_profile_and_intact_file() {
        let path = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        fs::create_dir(&path).unwrap();
        let id = random().unwrap();
        let key = Zeroizing::new(random().unwrap());
        keys::store(&path, &id, &key).unwrap();
        assert!(keys::store(&path, &id, &random().unwrap()).is_err());
        assert!(keys::load(&path, &id).unwrap() == key);
        assert!(keys::load(&path, &random().unwrap()).is_err());
        let file = path.join("key");
        let blob = fs::read(&file).unwrap();
        assert!(!blob.windows(key.len()).any(|part| part == &key[..]));
        let alias = path.join("alias");
        fs::hard_link(&file, &alias).unwrap();
        assert!(keys::load(&path, &id).is_err());
        fs::remove_file(alias).unwrap();
        fs::write(&file, &blob[..blob.len() / 2]).unwrap();
        assert!(keys::load(&path, &id).is_err());
        fs::write(&file, vec![0; 4097]).unwrap();
        assert!(keys::load(&path, &id).is_err());
        keys::remove(&path, &id).unwrap();
        assert!(keys::load(&path, &id).is_err());
        fs::remove_dir(path).unwrap();
    }

    #[test]
    fn local_profiles_can_reopen_after_the_first_instance_closes() {
        use crate::runtime::profile::Catalog;
        let path = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        let mut catalog = Catalog::load(path.clone()).unwrap();
        let (id, first) = catalog.create("North").unwrap();
        assert!(matches!(catalog.open(id), Err(InUse)));
        first.close().unwrap();
        drop(first);
        let reopened = Catalog::load(path.clone()).unwrap();
        assert_eq!(reopened.list()[0].name, "North");
        let second = reopened.open(id).unwrap();
        second.close().unwrap();
        drop(second);
        fs::remove_dir_all(path).unwrap();
    }
}
