//! What the updater needs from the operating system, for Windows and for Linux (and other
//! Unix-likes). The Windows versions are what the Windows app has always done; the others do
//! the same job the way those systems allow.
//!
//! - `open_exclusive` / `is_busy`: the install's updater lock, one holder at a time.
//! - `held`: whether another process has a file open in a way that stops its replacement.
//! - `is_reparse_point`: a junction or other reparse point (Windows); symlinks are checked
//!   separately and everywhere.
//! - `replace`: one file replaced by another in one step, written through to the disk.
//! - `read_exact_at` / `write_all_at`: reading and writing at an offset without a shared cursor.

use std::fs::{self, File};
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::time::{Duration, Instant};

/// Opens (creating it if needed) the lock file at `path`, held exclusively until the returned
/// file is dropped. Another holder makes it fail with an error `is_busy` recognises.
#[cfg(windows)]
pub fn open_exclusive(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).share_mode(0).open(path)
}

#[cfg(unix)]
pub fn open_exclusive(path: &Path) -> io::Result<File> {
    use std::os::unix::io::AsRawFd;
    let file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    // An advisory lock on the open file: released when the file is closed (or the process ends).
    // SAFETY: a valid descriptor for the call's duration.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// `error` came from `open_exclusive` because another holder has the lock.
pub fn is_busy(error: &io::Error) -> bool {
    #[cfg(windows)]
    { error.raw_os_error() == Some(32) } // ERROR_SHARING_VIOLATION
    #[cfg(unix)]
    { error.kind() == io::ErrorKind::WouldBlock }
}

/// Another process has `file` open in a way that would stop its replacement. Windows: an
/// exclusive read-only open fails with a sharing or lock violation (a missing or read-only file
/// is not held). Elsewhere a file can always be replaced (the old one lives on for whoever has
/// it open), so nothing is held.
pub fn held(file: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
        matches!(fs::OpenOptions::new().read(true).share_mode(0).open(file).map_err(|e| e.raw_os_error()), Err(Some(32 | 33)))
    }
    #[cfg(unix)]
    { let _ = file; false }
}

/// `metadata` (from `symlink_metadata`) is a reparse point: a junction, a mount point or
/// another redirection Windows follows. Elsewhere only symlinks redirect, and the caller checks
/// those itself.
pub fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(unix)]
    { let _ = metadata; false }
}

/// Replaces `target` with the flushed file `source` in one step, writing the rename through.
/// A scanner or reader without delete sharing may hold the target for a moment on Windows, so
/// access and sharing failures are retried for up to 150 ms there; any other failure returns at
/// once. The previous `target` is kept whenever this fails.
#[cfg(windows)]
pub fn replace(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
    let wide_path = |path: &Path| -> io::Result<Vec<u16>> {
        let name = path.file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?;
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
        // Canonicalizing supplies the extended drive/UNC prefix for long paths. Only the
        // parent is resolved: the target need not exist, and replacing a link must replace
        // that directory entry rather than what it points to.
        Ok(fs::canonicalize(parent)?.join(name).as_os_str().encode_wide().chain(Some(0)).collect())
    };
    let source = wide_path(source)?;
    let target = wide_path(target)?;
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut pause = Duration::from_millis(5);
    loop {
        // SAFETY: both NUL-terminated buffers live through the synchronous call.
        if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
        if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) || Instant::now() >= deadline {
            return Err(error);
        }
        std::thread::sleep(pause.min(deadline.saturating_duration_since(Instant::now())));
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// The same on Unix: `rename` replaces atomically, and flushing the folder makes the new name
/// itself survive a crash (MoveFileEx's write-through).
#[cfg(unix)]
pub fn replace(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target)?;
    let parent = target.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    // Best effort: some file systems can't flush a folder; the rename itself is done.
    if let Ok(folder) = File::open(parent) { let _ = folder.sync_all(); }
    Ok(())
}

/// Fills `buffer` from `file` at `at`, without moving a shared cursor; a short file is an error.
pub fn read_exact_at(file: &File, mut buffer: &mut [u8], mut at: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, buffer, at)?;
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, buffer, at)?;
        match read {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => { buffer = &mut buffer[n..]; at += n as u64; }
        }
    }
    Ok(())
}

/// Writes all of `data` to `file` at `at`, without moving a shared cursor.
pub fn write_all_at(file: &File, mut data: &[u8], mut at: u64) -> io::Result<()> {
    while !data.is_empty() {
        #[cfg(windows)]
        let written = std::os::windows::fs::FileExt::seek_write(file, data, at)?;
        #[cfg(unix)]
        let written = std::os::unix::fs::FileExt::write_at(file, data, at)?;
        match written {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            n => { data = &data[n..]; at += n as u64; }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crystal-sys-{name}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_lock_has_one_holder_at_a_time() {
        let dir = folder("lock");
        let lock = dir.join("lock");
        let first = open_exclusive(&lock).unwrap();
        let second = open_exclusive(&lock).unwrap_err();
        assert!(is_busy(&second), "{second:?}");
        drop(first);
        assert!(open_exclusive(&lock).is_ok(), "released with the file");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replace_swaps_the_whole_file_and_keeps_the_target_on_failure() {
        let dir = folder("replace");
        let (source, target) = (dir.join("new.tmp"), dir.join("file.dat"));
        fs::write(&target, b"old").unwrap();
        fs::write(&source, b"new bytes").unwrap();
        replace(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new bytes");
        assert!(!source.exists());
        // A missing source fails and leaves the target as it was.
        assert!(replace(&dir.join("missing"), &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"new bytes");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn offsets_read_and_write_without_a_cursor_and_a_short_file_is_an_error() {
        let dir = folder("offsets");
        let path = dir.join("part");
        let file = fs::OpenOptions::new().create(true).truncate(true).read(true).write(true).open(&path).unwrap();
        file.set_len(16).unwrap();
        write_all_at(&file, b"tail", 12).unwrap();
        write_all_at(&file, b"head", 0).unwrap();
        let mut buffer = [0u8; 4];
        read_exact_at(&file, &mut buffer, 12).unwrap();
        assert_eq!(&buffer, b"tail");
        read_exact_at(&file, &mut buffer, 0).unwrap();
        assert_eq!(&buffer, b"head");
        assert_eq!(read_exact_at(&file, &mut buffer, 14).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        drop(file);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_closed_file_is_not_held_and_a_plain_one_is_no_reparse_point() {
        let dir = folder("held");
        let path = dir.join("file.dat");
        fs::write(&path, b"x").unwrap();
        assert!(!held(&path));
        assert!(!held(&dir.join("missing")));
        assert!(!is_reparse_point(&fs::symlink_metadata(&path).unwrap()));
        fs::remove_dir_all(dir).unwrap();
    }
}
