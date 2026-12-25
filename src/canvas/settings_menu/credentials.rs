use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey},
    rand,
};
use directories::BaseDirs;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::MAX_KEY_LEN;

pub(super) const UNAVAILABLE: &str = "Could not access API key storage.";
pub(super) const INVALID: &str = "Could not decrypt the API key. Enter it again in settings.";

// File format: authenticated version header, random nonce, ciphertext, GCM tag.
const HEADER: &[u8] = b"board.openai\x01";
const MASTER_LEN: usize = 32;
type Secret = Zeroizing<Vec<u8>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Status {
    Missing,
    Saved,
    Invalid,
    #[default]
    Unavailable,
}

impl Status {
    pub(super) fn accepts_key(self) -> bool {
        matches!(self, Self::Missing | Self::Invalid)
    }
}

pub(in crate::canvas) fn read() -> Result<Option<Secret>, ()> {
    Store::local()
        .and_then(|store| store.read())
        .map_err(|_| ())
}

pub(super) fn status() -> Status {
    Store::local().map_or(Status::Unavailable, |store| store.status())
}

pub(super) fn save(key: &str) -> bool {
    Store::local().and_then(|store| store.save(key)).is_ok()
}

pub(super) fn remove() -> bool {
    Store::local().and_then(|store| store.remove()).is_ok()
}

struct Store {
    credentials: PathBuf,
    master: PathBuf,
}

impl Store {
    fn local() -> io::Result<Self> {
        let dirs = BaseDirs::new().ok_or(ErrorKind::NotFound)?;
        Ok(Self::new(dirs.config_dir(), dirs.data_local_dir()))
    }

    fn new(config: &Path, local: &Path) -> Self {
        Self {
            credentials: config.join("board/credentials.enc"),
            // On macOS both base directories coincide. Keep the master outside board/.
            master: local.join("org.board.security/master.key"),
        }
    }

    fn status(&self) -> Status {
        match self.read() {
            Ok(None) => Status::Missing,
            Ok(Some(_)) => Status::Saved,
            Err(error) if error.kind() == ErrorKind::InvalidData => Status::Invalid,
            Err(_) => Status::Unavailable,
        }
    }

    fn read(&self) -> io::Result<Option<Secret>> {
        let overhead = HEADER.len() + NONCE_LEN + AES_256_GCM.tag_len();
        let Some(mut file) = read_file(&self.credentials, overhead + MAX_KEY_LEN)? else {
            return Ok(None);
        };
        if file.len() <= overhead || !file.starts_with(HEADER) {
            return Err(ErrorKind::InvalidData.into());
        }
        let master = read_file(&self.master, MASTER_LEN)?
            .filter(|bytes| bytes.len() == MASTER_LEN)
            .ok_or(ErrorKind::InvalidData)?;
        let cipher = RandomizedNonceKey::new(&AES_256_GCM, &master).map_err(io::Error::other)?;
        let (nonce, payload) = file[HEADER.len()..].split_at_mut(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| ErrorKind::InvalidData)?;
        let key = cipher
            .open_in_place(nonce, Aad::from(HEADER), payload)
            .map_err(|_| ErrorKind::InvalidData)?;
        if !key.iter().all(u8::is_ascii_graphic) {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Some(Zeroizing::new(key.to_vec())))
    }

    fn save(&self, key: &str) -> io::Result<()> {
        if key.is_empty() || key.len() > MAX_KEY_LEN || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let _lock = self.lock()?;
        // A stale settings window must never overwrite a working pair.
        match self.read() {
            Ok(Some(_)) => return Err(ErrorKind::AlreadyExists.into()),
            Err(error) if error.kind() != ErrorKind::InvalidData => return Err(error),
            _ => {}
        }
        private_directory(self.credentials.parent().unwrap())?;
        let mut master = Zeroizing::new([0u8; MASTER_LEN]);
        rand::fill(&mut *master).map_err(io::Error::other)?;
        let cipher = RandomizedNonceKey::new(&AES_256_GCM, &*master).map_err(io::Error::other)?;
        let mut payload = Zeroizing::new(key.as_bytes().to_vec());
        let (nonce, tag) = cipher
            .seal_in_place_separate_tag(Aad::from(HEADER), &mut payload)
            .map_err(io::Error::other)?;

        // Publish the ciphertext last. An interrupted first save can be retried.
        write_private(&self.master, &[&*master])?;
        let result = write_private(
            &self.credentials,
            &[HEADER, nonce.as_ref(), &payload, tag.as_ref()],
        );
        if result.is_err() {
            let _ = fs::remove_file(&self.master);
        }
        result
    }

    fn remove(&self) -> io::Result<()> {
        let _lock = self.lock()?;
        for path in [&self.credentials, &self.master] {
            match fs::remove_file(path) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                result => result?,
            }
        }
        Ok(())
    }

    // Serialize changes across Board instances, including recovery after a missing master.
    fn lock(&self) -> io::Result<File> {
        let directory = self.master.parent().unwrap();
        private_directory(directory)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(".lock"))?;
        lock.try_lock()?;
        Ok(lock)
    }
}

pub(super) fn private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn read_file(path: &Path, limit: usize) -> io::Result<Option<Secret>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(limit + 1));
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

pub(super) fn write_private(path: &Path, parts: &[&[u8]]) -> io::Result<()> {
    let temp = path.with_file_name(format!(".write-{}", Uuid::new_v4()));
    let mut file = create_private(&temp)?;
    let result = (|| {
        for part in parts {
            file.write_all(part)?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(not(windows))]
fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

#[cfg(windows)]
fn create_private(path: &Path) -> io::Result<File> {
    use std::{
        os::windows::{ffi::OsStrExt, io::FromRawHandle},
        ptr::null_mut,
    };
    use windows_sys::{
        Win32::{
            Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL},
        },
        core::w,
    };

    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // Set the protected, owner-only DACL at creation, before writing any bytes.
    let mut descriptor = null_mut();
    // SAFETY: both strings are NUL terminated. The descriptor stays alive through
    // CreateFileW and is freed once. File takes ownership of the successful handle.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;FA;;;OW)"),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let handle = CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        );
        let result = if handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(File::from_raw_handle(handle))
        };
        LocalFree(descriptor);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-test-only-fake-key-for-board";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("board-credentials-{}", Uuid::new_v4())))
        }

        fn store(&self) -> Store {
            Store::new(&self.0, &self.0)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn encrypted_key_survives_reopen_and_is_removed_with_its_master() {
        let dir = TempDir::new();
        let store = dir.store();
        assert_eq!(store.status(), Status::Missing);
        assert!(!dir.0.exists());
        store.save(KEY).unwrap();
        assert_eq!(store.credentials, dir.0.join("board/credentials.enc"));
        assert_eq!(store.master, dir.0.join("org.board.security/master.key"));
        let master = fs::read(&store.master).unwrap();
        let encrypted = fs::read(&store.credentials).unwrap();
        assert_eq!(master.len(), 32);
        assert!(
            !encrypted
                .windows(KEY.len())
                .any(|part| part == KEY.as_bytes())
        );
        assert_eq!(dir.store().status(), Status::Saved);
        assert!(store.save("different").is_err());
        assert_eq!(&**dir.store().read().unwrap().unwrap(), KEY.as_bytes());
        store.remove().unwrap();
        assert!(!store.master.exists() && !store.credentials.exists());
        assert_eq!(store.status(), Status::Missing);
        store.remove().unwrap();

        store.save(KEY).unwrap();
        assert_ne!(master, fs::read(&store.master).unwrap());
        assert_ne!(encrypted, fs::read(&store.credentials).unwrap());
    }

    #[test]
    fn missing_wrong_or_truncated_master_allows_explicit_recovery_only() {
        let dir = TempDir::new();
        let store = Store::new(&dir.0.join("config"), &dir.0.join("local"));
        store.save(KEY).unwrap();
        let original = fs::read(&store.credentials).unwrap();
        fs::remove_file(&store.master).unwrap();
        assert_eq!(store.status(), Status::Invalid);
        assert!(!store.master.exists());
        assert_eq!(original, fs::read(&store.credentials).unwrap());
        store.save(KEY).unwrap();
        for size in [32, 31, 33] {
            fs::write(&store.master, vec![0; size]).unwrap();
            assert_eq!(store.status(), Status::Invalid);
            assert!(store.read().is_err());
            store.save(KEY).unwrap();
            assert_eq!(&**store.read().unwrap().unwrap(), KEY.as_bytes());
        }
    }

    #[test]
    fn rejects_tampering_with_header_nonce_ciphertext_or_tag() {
        let dir = TempDir::new();
        let store = dir.store();
        store.save(KEY).unwrap();
        let original = fs::read(&store.credentials).unwrap();
        for offset in [
            0,
            HEADER.len(),
            HEADER.len() + NONCE_LEN,
            original.len() - 1,
        ] {
            let mut bytes = original.clone();
            bytes[offset] ^= 1;
            fs::write(&store.credentials, bytes).unwrap();
            assert_eq!(store.status(), Status::Invalid);
        }
        for size in [0, HEADER.len(), MAX_KEY_LEN + 100] {
            fs::write(&store.credentials, vec![0; size]).unwrap();
            assert_eq!(store.status(), Status::Invalid);
        }
        store.remove().unwrap();
        assert_eq!(store.status(), Status::Missing);
    }

    #[test]
    fn invalid_input_or_busy_store_does_not_commit_a_key() {
        let dir = TempDir::new();
        let store = dir.store();
        for key in ["", "two words", "line\nbreak", &"a".repeat(MAX_KEY_LEN + 1)] {
            assert!(store.save(key).is_err());
        }
        assert!(!dir.0.exists());
        let lock = store.lock().unwrap();
        assert!(store.save(KEY).is_err());
        assert!(!store.master.exists() && !store.credentials.exists());
        drop(lock);
        store.save(&"a".repeat(MAX_KEY_LEN)).unwrap();
        assert_eq!(store.status(), Status::Saved);
    }

    #[cfg(unix)]
    #[test]
    fn private_permissions_and_no_symlink_reads() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = TempDir::new();
        let store = dir.store();
        store.save(KEY).unwrap();
        for path in [&store.master, &store.credentials] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        fs::set_permissions(&store.master, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(store.status(), Status::Unavailable);
        assert!(store.save("different").is_err());
        fs::set_permissions(&store.master, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(store.status(), Status::Saved);
        let copy = dir.0.join("other");
        fs::rename(&store.master, &copy).unwrap();
        symlink(&copy, &store.master).unwrap();
        assert_eq!(store.status(), Status::Unavailable);
        assert!(store.save(KEY).is_err());
    }
}
