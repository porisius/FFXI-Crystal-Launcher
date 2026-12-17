//! A private server's client file mirror (`server_manifest::client_mirror`; "Client file mirror"
//! in the server's `tools/launcher`): FFXI's files, named by the signature PlayOnline's own file
//! list gives them, so a household updates over its LAN instead of from the patch servers.
//!
//! Before the download pool runs, each file the plan downloads is looked up on the mirror by its
//! official signature. A copy whose bytes have that signature goes into the verified cache, where
//! `download::stage` reuses it exactly as it reuses a copy an earlier run downloaded; the transfer
//! from PlayOnline never happens. Anything the mirror doesn't have, can't serve, or serves wrong is
//! left to PlayOnline. The mirror never makes an update fail.

use super::manifest::{FileSig, Manifest};
use super::{download, ensure_plain, save, Downloads, Product, StageGroup};
use crate::operation::Operation;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static MIRROR: Mutex<Option<reqwest::Url>> = Mutex::new(None);

/// Files fetched at once.
const WORKERS: usize = 6;
/// Memory held by fetched files waiting to be checked, in MiB: a large file takes all of it.
const BUDGET_MIB: u32 = 256;

/// The mirror updates use from now on (`None`: PlayOnline only). Set before an update starts,
/// from the private servers whose accounts play from the folder being updated.
pub(crate) fn set(objects: Option<reqwest::Url>) {
    *MIRROR.lock().unwrap_or_else(|e| e.into_inner()) = objects;
}

fn current() -> Option<reqwest::Url> {
    MIRROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A file's name on the mirror: `<length>-<byte sum>-<md5 word>`, the sum and word as the 8
/// lower-case hex digits of their 32 bits. The server checks uploads against this name.
pub(crate) fn object_name(sig: FileSig) -> String {
    format!("{}-{:08x}-{:08x}", sig.len, sig.byte_sum as u32, sig.md5_word as u32)
}

/// Where the mirror keeps it, below its objects folder: sharded by the name's last two digits.
pub(crate) fn object_path(sig: FileSig) -> String {
    let name = object_name(sig);
    format!("{}/{name}", &name[name.len() - 2..])
}

struct Wanted {
    /// Index in `downloads`.
    progress: usize,
    /// PlayOnline's payload size for it, put back when the mirror doesn't send it.
    official: u64,
    path: String,
    sig: FileSig,
    cache: PathBuf,
}

/// Fill the verified cache from the mirror for `groups` (FFXI's only: the mirror holds no
/// PlayOnline files). Errors only when the operation is cancelled.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prefill(product: Product, staged: &Path, m: &Manifest, groups: &[StageGroup], op: &Operation,
    downloads: &Downloads, first: usize) -> Result<(), String> {
    if product != Product::Ffxi { return Ok(()); }
    let Some(base) = current() else { return Ok(()) };
    let wanted: Vec<Wanted> = groups.iter().enumerate().filter_map(|(index, group)| {
        let history = &m.files[group.source.index];
        let cache = download::cache_path(product, staged, history);
        // A copy from an earlier run: `download::stage` checks and reuses it.
        if cache.is_file() { return None; }
        Some(Wanted { progress: first + index, official: downloads.size_of(first + index), path: history.path.clone(), sig: history.current().sig, cache })
    }).collect();
    if wanted.is_empty() { return Ok(()); }
    // The mirror sends whole files, not PlayOnline's compressed or delta payloads: the total
    // takes their real lengths at once, and a file the mirror doesn't send gets its payload
    // size back.
    let host = base.host_str().unwrap_or_default().to_owned();
    downloads.resize_all(&wanted.iter().map(|file| (file.progress, file.sig.len)).collect::<Vec<_>>(), format!("From {host}"));
    let Ok(client) = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(4))
        // A stalled transfer sends that file to PlayOnline; a large file may take as long as it needs.
        .read_timeout(Duration::from_secs(20))
        .user_agent(concat!("CrystalLauncher/", env!("CARGO_PKG_VERSION")))
        .build() else { return Ok(()) };

    let unreachable = Arc::new(AtomicBool::new(false));
    let workers = Arc::new(tokio::sync::Semaphore::new(WORKERS));
    let budget = Arc::new(tokio::sync::Semaphore::new(BUDGET_MIB as usize));
    let mut fetches = tokio::task::JoinSet::new();
    for file in wanted {
        let Ok(url) = base.join(&object_path(file.sig)) else { continue };
        let (client, op, unreachable, workers, budget, host) =
            (client.clone(), op.clone(), unreachable.clone(), workers.clone(), budget.clone(), host.clone());
        let progress = downloads.file_scoped(file.progress, op.clone());
        fetches.spawn(async move {
            let detail = format!("From {host}: {}", file.path);
            // PlayOnline sends it after all: its payload size again.
            let back = || progress.fallback(file.official, detail.clone());
            let Ok(_worker) = workers.acquire_owned().await else { back(); return Ok(()) };
            let mib = u32::try_from(file.sig.len.div_ceil(1 << 20)).unwrap_or(u32::MAX).clamp(1, BUDGET_MIB);
            let Ok(_memory) = budget.acquire_many_owned(mib).await else { back(); return Ok(()) };
            if unreachable.load(Ordering::Relaxed) { back(); return Ok(()); }
            op.check_cancelled()?;
            match fetch(&client, url, &file, &op, |bytes| progress.advance(bytes, detail.clone(), false)).await {
                Fetched::Bytes(data) => {
                    let (sig, cache) = (file.sig, file.cache.clone());
                    // Checked here and again by `download::stage` before the copy is used.
                    let saved = tokio::task::spawn_blocking(move || {
                        FileSig::of(&data) == sig && ensure_plain(&cache).is_ok() && save(&cache, &data).is_ok()
                    }).await.unwrap_or(false);
                    if !saved { back(); }
                }
                Fetched::Unreachable => { unreachable.store(true, Ordering::Relaxed); back(); }
                Fetched::Cancelled(error) => return Err(error),
                Fetched::Missing => back(),
            }
            Ok(())
        });
    }
    let mut cancelled = None;
    while let Some(joined) = fetches.join_next().await {
        if let Ok(Err(error)) = joined {
            cancelled.get_or_insert(error);
            fetches.abort_all();
        }
    }
    cancelled.map_or(Ok(()), Err)
}

enum Fetched {
    Bytes(Vec<u8>),
    /// Not on the mirror, or not as expected: PlayOnline sends it.
    Missing,
    /// The mirror can't be reached: the rest of this update doesn't try it.
    Unreachable,
    Cancelled(String),
}

/// One file's bytes, if the mirror answers with exactly its length. The mirror sends the whole
/// file, not PlayOnline's compressed or delta payload (`prefill` counts it at that length), and
/// `advance` gets each piece's bytes: the rate and the time left describe what actually comes
/// over the wire.
async fn fetch(client: &reqwest::Client, url: reqwest::Url, file: &Wanted, op: &Operation,
    advance: impl Fn(u64)) -> Fetched {
    let mut response = match client.get(url).send().await {
        Ok(response) => response,
        Err(error) if error.is_connect() || error.is_timeout() => return Fetched::Unreachable,
        Err(_) => return Fetched::Missing,
    };
    if !response.status().is_success() || response.content_length().is_some_and(|len| len != file.sig.len) {
        return Fetched::Missing;
    }
    let Ok(capacity) = usize::try_from(file.sig.len) else { return Fetched::Missing };
    let mut data = Vec::with_capacity(capacity);
    loop {
        if let Err(error) = op.check_cancelled() { return Fetched::Cancelled(error); }
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if data.len() + chunk.len() > capacity { return Fetched::Missing; }
                data.extend_from_slice(&chunk);
                advance(chunk.len() as u64);
            }
            Ok(None) => break,
            Err(_) => return Fetched::Missing,
        }
    }
    if data.len() == capacity { Fetched::Bytes(data) } else { Fetched::Missing }
}

// ---- uploading (Settings → Server: "Upload changed files") ----

/// Which installed files an upload covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UploadScope {
    /// Those the newest version changed: after a normal patch.
    Newest,
    /// Every file the official installer doesn't already put on a PC: seeds the mirror.
    SinceInstall,
}

/// One installed file to upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Upload {
    pub path: String,
    /// Its name on the mirror (`object_name`).
    pub name: String,
    pub len: u64,
    sig: FileSig,
}

/// The files of the FFXI installation at `game` that `scope` covers, from its installed file list
/// (patch.cfg): their official signatures, which name them on the mirror. Returns the list's
/// version and the files.
pub(crate) fn upload_plan(game: &Path, scope: UploadScope) -> Result<(String, Vec<Upload>), String> {
    let text = std::fs::read_to_string(game.join("patch.cfg"))
        .map_err(|e| format!("Could not read patch.cfg in {} ({e}). Choose the FINAL FANTASY XI folder in Downloads.", game.display()))?;
    let manifest = super::manifest::parse(&text).map_err(|e| format!("patch.cfg could not be read: {e}"))?;
    let newest = Product::Ffxi.latest_stamp(&manifest).ok_or("patch.cfg lists no files.")?.to_owned();
    let baseline = match scope {
        UploadScope::SinceInstall => Some(super::installer_baseline::load()?),
        UploadScope::Newest => None,
    };
    let files = manifest.files.iter().filter(|history| {
        let current = history.current();
        match baseline {
            None => current.stamp == newest,
            Some(baseline) => !baseline.matches_sig(&history.path, current.sig.len, current.sig.md5_word),
        }
    }).map(|history| {
        let sig = history.current().sig;
        Upload { path: history.path.clone(), name: object_name(sig), len: sig.len, sig }
    }).collect();
    Ok((newest, files))
}

/// `file`'s bytes from the installation at `game`, if they are the official version: a modified or
/// missing file is not uploaded (`Err` says which).
pub(crate) fn read_upload(game: &Path, file: &Upload) -> Result<Vec<u8>, String> {
    let path = super::confined(game, &file.path)?;
    let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", file.path))?;
    if FileSig::of(&data) != file.sig {
        return Err(format!("{} is not the official version on this PC (modified, or not fully updated)", file.path));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_names_are_the_official_signature_as_the_server_checks_it() {
        // The server computes the same name from the bytes (launcher_mirror.cpp): length,
        // the signed byte sum and the MD5's first word as unsigned 32-bit hex.
        let sig = FileSig::of(&[0x80, 0x7f, 0xff, 1, 2, 3]);
        assert_eq!(sig.byte_sum, -128 + 127 - 1 + 6);
        let name = object_name(sig);
        assert_eq!(name, format!("6-{:08x}-{:08x}", 4u32, sig.md5_word as u32));
        assert_eq!(object_path(sig), format!("{}/{name}", &name[name.len() - 2..]));
        let negative = FileSig { len: 1, byte_sum: -1, md5_word: i32::MIN };
        assert_eq!(object_name(negative), "1-ffffffff-80000000");
    }

    #[test]
    fn uploads_cover_the_newest_versions_files_and_only_official_bytes() {
        let game = std::env::temp_dir().join(format!("crystal-mirror-upload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&game);
        std::fs::create_dir_all(game.join("ROM/1")).unwrap();
        let line = |stamp: &str, bytes: &[u8], name: &str| {
            let sig = FileSig::of(bytes);
            format!("{stamp} {} {} {} {stamp}/Direct/{name}.slc 71", sig.len, sig.byte_sum, sig.md5_word)
        };
        let (old, new) = (b"old bytes".as_slice(), b"new bytes!".as_slice());
        let cfg = format!("file ROM/1/a.DAT {{\n{}\n}}\nfile ROM/1/b.DAT {{\n{}\n{}\n}}\nend\n",
            line("30261006_0", old, "a"), line("30261006_0", old, "b"), line("30261102_0", new, "b"));
        std::fs::write(game.join("patch.cfg"), &cfg).unwrap();
        let (version, files) = upload_plan(&game, UploadScope::Newest).unwrap();
        assert_eq!(version, "30261102_0");
        assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["ROM/1/b.DAT"]);
        assert_eq!(files[0].name, object_name(FileSig::of(new)));
        std::fs::write(game.join("ROM/1/b.DAT"), b"my own mod").unwrap();
        assert!(read_upload(&game, &files[0]).unwrap_err().contains("not the official version"));
        std::fs::write(game.join("ROM/1/b.DAT"), new).unwrap();
        assert_eq!(read_upload(&game, &files[0]).unwrap(), new);
        std::fs::remove_dir_all(&game).unwrap();
    }
}
