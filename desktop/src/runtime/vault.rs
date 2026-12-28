//! Encrypted profile files, received pictures and local connection offers.
use crate::link::ProfileProblem::{self, *};
use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
#[cfg(not(windows))]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use zeroize::Zeroizing;
pub(super) type Result<T> = std::result::Result<T, ProfileProblem>;
// Random nonce and the 128-bit tag of AES-256-GCM-SIV.
pub(super) const OVERHEAD: usize = NONCE_LEN + 16;
pub(super) type Secret = Zeroizing<[u8; 32]>;

pub(super) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut value = [0; N];
    aws_lc_rs::rand::fill(&mut value).map_err(|_| KeysUnavailable)?;
    Ok(value)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(text, "{b:02x}").expect("writing to a string");
    }
    text
}

pub(super) fn disk(e: io::Error) -> ProfileProblem {
    if e.kind() == io::ErrorKind::StorageFull {
        DiskFull
    } else {
        StorageUnavailable
    }
}

pub(super) fn private_directory(path: &Path, create: bool) -> Result<()> {
    if create {
        let builder = &mut fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path).map_err(disk)?;
    }
    let meta = path.symlink_metadata().map_err(disk)?;
    #[cfg(windows)]
    if !super::win32::ordinary(&meta) {
        return Err(StorageUnavailable);
    }
    if !meta.is_dir() {
        return Err(StorageUnavailable);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 {
            return Err(StorageUnavailable);
        }
    }
    Ok(())
}

pub(super) fn read(
    path: &Path,
    key: &Secret,
    context: &[u8],
    limit: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    let meta = path.symlink_metadata().map_err(disk)?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(IncompleteHistory);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
            return Err(StorageUnavailable);
        }
    }
    let mut bytes = Zeroizing::new(Vec::new());
    #[cfg(windows)]
    let file = super::win32::read_file(path).map_err(disk)?;
    #[cfg(not(windows))]
    let file = File::open(path).map_err(disk)?;
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(disk)?;
    if bytes.len() > limit {
        return Err(IncompleteHistory);
    }
    let (prefix, data) = bytes
        .split_at_mut_checked(NONCE_LEN)
        .ok_or(IncompleteHistory)?;
    let nonce = Nonce::try_assume_unique_for_key(prefix).map_err(|_| IncompleteHistory)?;
    let value = RandomizedNonceKey::new(&AES_256_GCM_SIV, &key[..])
        .map_err(|_| KeysUnavailable)?
        .open_in_place(nonce, Aad::from(context), data)
        .map_err(|_| IncompleteHistory)?;
    Ok(Zeroizing::new(value.to_vec()))
}

pub(super) struct Sealed {
    nonce: Nonce,
    data: Zeroizing<Vec<u8>>,
    tag: aws_lc_rs::aead::Tag,
}

/// Seal once before waiting for a writable destination.
pub(super) fn seal(key: &Secret, context: &[u8], mut data: Zeroizing<Vec<u8>>) -> Result<Sealed> {
    let cipher =
        RandomizedNonceKey::new(&AES_256_GCM_SIV, &key[..]).map_err(|_| KeysUnavailable)?;
    let (nonce, tag) = cipher
        .seal_in_place_separate_tag(Aad::from(context), &mut data)
        .map_err(|_| KeysUnavailable)?;
    Ok(Sealed { nonce, data, tag })
}

impl Sealed {
    pub(super) fn write_to(self, mut file: &fs::File) -> io::Result<()> {
        file.write_all(self.nonce.as_ref())?;
        file.write_all(&self.data)?;
        file.write_all(self.tag.as_ref())?;
        file.sync_all()
    }
}

pub(super) fn write(
    path: &Path,
    key: &Secret,
    context: &[u8],
    data: Zeroizing<Vec<u8>>,
) -> Result<()> {
    replace(path, key, context, data, &mut false)
}

/// A successful replacement can precede a failure to sync the directory.
pub(super) fn replace(
    path: &Path,
    key: &Secret,
    context: &[u8],
    data: Zeroizing<Vec<u8>>,
    replaced: &mut bool,
) -> Result<()> {
    *replaced = false;
    let sealed = seal(key, context, data)?;
    let parent = path.parent().ok_or(StorageUnavailable)?;
    let tmp = parent.join(format!(".{}.tmp", hex(&random::<16>()?)));
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.create_new(true).write(true).open(&tmp).map_err(disk)?;
    let result = (|| {
        sealed.write_to(&file)?;
        drop(file);
        #[cfg(windows)]
        {
            super::win32::replace(&tmp, path)
        }
        #[cfg(not(windows))]
        fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(tmp);
        return Err(disk(e));
    }
    *replaced = true;
    #[cfg(not(windows))]
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(disk)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_files_require_the_right_key_context_and_complete_contents() {
        let dir = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        private_directory(&dir, true).unwrap();
        let file = dir.join("profile");
        let key = Zeroizing::new(random().unwrap());
        let other = Zeroizing::new(random().unwrap());
        let value = Zeroizing::new(b"private profile label".to_vec());
        write(&file, &key, b"book", value.clone()).unwrap();
        let first = fs::read(&file).unwrap();
        assert!(!first.windows(value.len()).any(|s| s == &value[..]));
        write(&file, &key, b"book", value.clone()).unwrap();
        let mut bytes = fs::read(&file).unwrap();
        assert!(bytes != first);
        assert!(read(&file, &key, b"book", 4096).unwrap() == value);
        assert!(read(&file, &key, b"book", bytes.len() - 1).is_err());
        assert!(read(&file, &other, b"book", 4096).is_err());
        assert!(read(&file, &key, b"offer", 4096).is_err());
        bytes[NONCE_LEN] ^= 1;
        fs::write(&file, &bytes).unwrap();
        assert!(read(&file, &key, b"book", 4096).is_err());
        for len in [0, NONCE_LEN - 1, NONCE_LEN, bytes.len() - 1] {
            fs::write(&file, &first[..len]).unwrap();
            assert!(read(&file, &key, b"book", 4096).is_err());
        }
        fs::remove_file(file).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
