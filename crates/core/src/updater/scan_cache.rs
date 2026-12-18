//! What each FFXI file was found to be the last time it was read: its size, modification time
//! and signature, kept in `.xi-updater/scan-cache.json`. An Update that has to look at every file
//! (installing another version, a list that isn't the installed one's) reads again only the files
//! whose size or modification time changed since, so moving a folder between servers' versions
//! takes seconds instead of re-reading ~20 GB.
//!
//! Only an Update reads it, and only without a pending full check; Check and Repair read every
//! file themselves and refresh it, and an update that used it never counts as having read every
//! file (`Report::all_files_checked`). Anything unreadable, unknown or out of date is simply read
//! again: the cache can make a scan faster, never different.

use super::manifest::FileSig;
use super::{confined, LocalFile, STATE_DIR};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

const FILE: &str = ".xi-updater/scan-cache.json";
const FORMAT: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    len: u64,
    /// Modification time since the Unix epoch, in nanoseconds (NTFS keeps 100 ns).
    modified: u64,
    sum: i32,
    word: i32,
    md5: [u8; 16],
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    format: u32,
    /// Keyed by the manifest path in lower case.
    files: HashMap<String, Entry>,
}

pub(super) struct ScanCache {
    path: Option<PathBuf>,
    /// Whether lookups may answer (`false`: only what is read is recorded).
    read: bool,
    files: Mutex<HashMap<String, Entry>>,
    changed: AtomicBool,
    hits: AtomicUsize,
}

fn stamp(metadata: &fs::Metadata) -> Option<u64> {
    let since = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

impl ScanCache {
    /// `root`'s cache. `read`: whether it may stand in for reading a file.
    pub(super) fn load(root: &Path, read: bool) -> Self {
        let path = confined(root, FILE).ok();
        let files = path.as_ref()
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Stored>(&bytes).ok())
            .filter(|stored| stored.format == FORMAT)
            .map(|stored| stored.files)
            .unwrap_or_default();
        ScanCache { path, read, files: Mutex::new(files), changed: AtomicBool::new(false), hits: AtomicUsize::new(0) }
    }

    /// What `rel` held when last read, if its size and modification time are still the same.
    pub(super) fn get(&self, rel: &str, metadata: &fs::Metadata) -> Option<LocalFile> {
        if !self.read { return None; }
        let modified = stamp(metadata)?;
        let entry = *self.files.lock().unwrap_or_else(|e| e.into_inner()).get(&rel.to_ascii_lowercase())?;
        if entry.len != metadata.len() || entry.modified != modified { return None; }
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(LocalFile { sig: FileSig { len: entry.len, byte_sum: entry.sum, md5_word: entry.word }, md5: entry.md5 })
    }

    /// `rel` was just read with `metadata` (taken before reading) and held `file`.
    pub(super) fn put(&self, rel: &str, metadata: &fs::Metadata, file: LocalFile) {
        let Some(modified) = stamp(metadata) else { return };
        if file.sig.len != metadata.len() { return; }
        let entry = Entry { len: file.sig.len, modified, sum: file.sig.byte_sum, word: file.sig.md5_word, md5: file.md5 };
        let previous = self.files.lock().unwrap_or_else(|e| e.into_inner()).insert(rel.to_ascii_lowercase(), entry);
        if previous != Some(entry) { self.changed.store(true, Ordering::Relaxed); }
    }

    /// How many files a lookup answered instead of a read.
    pub(super) fn hits(&self) -> usize { self.hits.load(Ordering::Relaxed) }

    /// Writes what changed, best effort, only into an existing `.xi-updater` (a Check of a
    /// folder no update has touched leaves it alone).
    pub(super) fn save(&self, root: &Path) {
        if !self.changed.load(Ordering::Relaxed) { return; }
        let Some(path) = &self.path else { return };
        if !confined(root, STATE_DIR).is_ok_and(|dir| dir.is_dir()) { return; }
        let stored = Stored { format: FORMAT, files: self.files.lock().unwrap_or_else(|e| e.into_inner()).clone() };
        let Ok(bytes) = serde_json::to_vec(&stored) else { return };
        let temp = path.with_extension("json.tmp");
        if fs::write(&temp, bytes).is_ok() && fs::rename(&temp, path).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_answered_from_the_cache_until_its_size_or_time_changes() {
        let root = std::env::temp_dir().join(format!("crystal-scan-cache-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(root.join(STATE_DIR)).unwrap();
        let file = root.join("a.DAT");
        fs::write(&file, b"official bytes").unwrap();
        let local = LocalFile { sig: FileSig::of(b"official bytes"), md5: [7; 16] };
        let cache = ScanCache::load(&root, true);
        let metadata = fs::metadata(&file).unwrap();
        assert_eq!(cache.get("a.DAT", &metadata), None);
        cache.put("a.DAT", &metadata, local);
        cache.save(&root);
        // Read back from disk, any letter case.
        let cache = ScanCache::load(&root, true);
        assert_eq!(cache.get("A.dat", &metadata), Some(local));
        assert_eq!(cache.hits(), 1);
        // Write-only: never answers.
        assert_eq!(ScanCache::load(&root, false).get("a.DAT", &metadata), None);
        // Changed bytes (another length): read again.
        fs::write(&file, b"modified, longer bytes").unwrap();
        assert_eq!(cache.get("a.DAT", &fs::metadata(&file).unwrap()), None);
        // Same length, another time: read again.
        fs::write(&file, b"official bytez").unwrap();
        let later = fs::File::options().write(true).open(&file).unwrap();
        later.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
        drop(later);
        assert_eq!(cache.get("a.DAT", &fs::metadata(&file).unwrap()), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nothing_is_written_outside_an_updater_folder() {
        let root = std::env::temp_dir().join(format!("crystal-scan-cache-none-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.DAT"), b"x").unwrap();
        let cache = ScanCache::load(&root, false);
        cache.put("a.DAT", &fs::metadata(root.join("a.DAT")).unwrap(), LocalFile { sig: FileSig::of(b"x"), md5: [0; 16] });
        cache.save(&root);
        assert!(!root.join(STATE_DIR).exists());
        fs::remove_dir_all(root).unwrap();
    }
}
