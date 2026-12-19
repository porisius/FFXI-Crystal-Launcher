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
use crate::installer_index::{self, InstallerFile};
use crate::operation::Operation;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static MIRROR: Mutex<Option<reqwest::Url>> = Mutex::new(None);

/// Files fetched at once.
const WORKERS: usize = 6;
/// Header-only requests in flight while asking which files the mirror has (`probe`): few, so a
/// server's request rate limit isn't what answers.
const PROBES: usize = 8;
/// Memory held by fetched files waiting to be checked, in MiB: a large file takes all of it.
const BUDGET_MIB: u32 = 256;

/// The mirror updates use from now on (`None`: PlayOnline only). Set before an update starts,
/// from the private servers whose accounts play from the folder being updated.
pub fn set(objects: Option<reqwest::Url>) {
    *MIRROR.lock().unwrap_or_else(|e| e.into_inner()) = objects;
}

fn current() -> Option<reqwest::Url> {
    MIRROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A file's name on the mirror: `<length>-<byte sum>-<md5 word>`, the sum and word as the 8
/// lower-case hex digits of their 32 bits. The server checks uploads against this name.
pub fn object_name(sig: FileSig) -> String {
    format!("{}-{:08x}-{:08x}", sig.len, sig.byte_sum as u32, sig.md5_word as u32)
}

/// Where the mirror keeps it, below its objects folder: sharded by the name's last two digits.
pub fn object_path(sig: FileSig) -> String {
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
    let mut wanted: Vec<Wanted> = groups.iter().enumerate().filter_map(|(index, group)| {
        let history = &m.files[group.source.index];
        let cache = download::cache_path(product, staged, history);
        // A copy from an earlier run: `download::stage` checks and reuses it.
        if cache.is_file() { return None; }
        Some(Wanted { progress: first + index, official: downloads.size_of(first + index), path: history.path.clone(), sig: history.current().sig, cache })
    }).collect();
    if wanted.is_empty() { return Ok(()); }
    let host = base.host_str().unwrap_or_default().to_owned();
    let Ok(client) = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(4))
        // A stalled transfer sends that file to PlayOnline; a large file may take as long as it needs.
        .read_timeout(Duration::from_secs(20))
        .user_agent(concat!("CrystalLauncher/", env!("CARGO_PKG_VERSION")))
        .build() else { return Ok(()) };
    // Which of them the mirror has, asked first (header-only, many at once): only those are
    // fetched from it, and only those count at their whole length (the mirror sends whole files,
    // not PlayOnline's compressed or delta payloads), so the total is set once instead of
    // shrinking each time the queue reaches a file the mirror lacks.
    let present = probe(&client, &base, &wanted, op).await?;
    let mut present = present.into_iter();
    wanted.retain(|_| present.next().unwrap_or(false));
    if wanted.is_empty() { return Ok(()); }
    downloads.resize_all(&wanted.iter().map(|file| (file.progress, file.sig.len)).collect::<Vec<_>>(), format!("From {host}"));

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

/// Whether the mirror may hold each of `wanted`, by a header-only request. Only a definite answer
/// rules a file out: not found, or found at another length. A busy server (429, 503), any other
/// status, a timeout or a lost connection leaves the file to the download, which falls back to
/// PlayOnline itself. A mirror no request could connect to holds nothing. Errors only when
/// cancelled.
async fn probe(client: &reqwest::Client, base: &reqwest::Url, wanted: &[Wanted], op: &Operation) -> Result<Vec<bool>, String> {
    let slots = Arc::new(tokio::sync::Semaphore::new(PROBES));
    let mut probes = tokio::task::JoinSet::new();
    for (index, file) in wanted.iter().enumerate() {
        let Ok(url) = base.join(&object_path(file.sig)) else { continue };
        let (client, slots, len) = (client.clone(), slots.clone(), file.sig.len);
        probes.spawn(async move {
            let Ok(_slot) = slots.acquire_owned().await else { return (index, Probe::Unknown) };
            match client.head(url).send().await {
                Ok(response) => (index, probed(response.status(), response.headers(), len)),
                Err(error) if error.is_connect() => (index, Probe::NoConnection),
                Err(_) => (index, Probe::Unknown),
            }
        });
    }
    let mut answers = vec![Probe::Unknown; wanted.len()];
    while let Some(joined) = probes.join_next().await {
        if let Err(error) = op.check_cancelled() { probes.abort_all(); return Err(error); }
        if let Ok((index, answer)) = joined { answers[index] = answer; }
    }
    if answers.iter().all(|answer| *answer == Probe::NoConnection) { return Ok(vec![false; wanted.len()]); }
    Ok(answers.into_iter().map(|answer| answer != Probe::Absent).collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe { Absent, Unknown, NoConnection, Present }

/// One header-only reply about a file of `len` bytes.
fn probed(status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap, len: u64) -> Probe {
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE { return Probe::Absent; }
    if !status.is_success() { return Probe::Unknown; }
    // The header itself: a HEAD reply's body is empty, so reqwest's own length is 0.
    match headers.get(reqwest::header::CONTENT_LENGTH).and_then(|value| value.to_str().ok()).and_then(|value| value.parse::<u64>().ok()) {
        Some(found) if found == len => Probe::Present,
        Some(_) => Probe::Absent,
        None => Probe::Unknown,
    }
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
    // A busy server (a rate limit's 429 or 503) is asked again after 1, 2 and 4 s before the
    // file goes to PlayOnline.
    let mut attempt = 0;
    let mut response = loop {
        let response = match client.get(url.clone()).send().await {
            Ok(response) => response,
            Err(error) if error.is_connect() || error.is_timeout() => return Fetched::Unreachable,
            Err(_) => return Fetched::Missing,
        };
        let busy = matches!(response.status(), reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE);
        if !busy || attempt == 3 { break response; }
        drop(response);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1 << attempt)) => {}
            error = op.cancelled_wait() => return Fetched::Cancelled(error),
        }
        attempt += 1;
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
pub enum UploadScope {
    /// Those the newest version changed: after a normal patch.
    Newest,
    /// Every file the official installer doesn't already put on a PC: seeds the mirror.
    SinceInstall,
    /// Every file of the installation: the mirror can then restore any of them, a full
    /// reinstall included, and files whose copy on the patch server is damaged
    /// (ROM5/5/113.DAT's).
    Everything,
}

/// One installed file to upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upload {
    pub path: String,
    /// Its name on the mirror (`object_name`).
    pub name: String,
    pub len: u64,
    sig: FileSig,
}

/// The files of the FFXI installation at `game` that `scope` covers, from its installed file list
/// (patch.cfg): their official signatures, which name them on the mirror. Returns the list's
/// version and the files.
pub fn upload_plan(game: &Path, scope: UploadScope) -> Result<(String, Vec<Upload>), String> {
    let text = std::fs::read_to_string(game.join("patch.cfg"))
        .map_err(|e| format!("Could not read patch.cfg in {} ({e}). Choose the FINAL FANTASY XI folder in Downloads.", game.display()))?;
    let manifest = super::manifest::parse(&text).map_err(|e| format!("patch.cfg could not be read: {e}"))?;
    let newest = Product::Ffxi.latest_stamp(&manifest).ok_or("patch.cfg lists no files.")?.to_owned();
    let baseline = match scope {
        UploadScope::SinceInstall => Some(super::installer_baseline::load()?),
        UploadScope::Newest | UploadScope::Everything => None,
    };
    let files = manifest.files.iter().filter(|history| {
        let current = history.current();
        match baseline {
            None if scope == UploadScope::Everything => true,
            None => current.stamp == newest,
            Some(baseline) => !baseline.matches_sig(&history.path, current.sig.len, current.sig.md5_word),
        }
    }).map(|history| {
        let sig = history.current().sig;
        Upload { path: history.path.clone(), name: object_name(sig), len: sig.len, sig }
    });
    let mut files: Vec<Upload> = files.collect();
    if scope == UploadScope::Everything {
        // And what only the installer has: a fresh install then needs no installer download.
        files.extend(installer_only_in(&manifest)?.into_iter().map(|file|
            Upload { path: file.path.clone(), name: object_name(file.sig), len: file.sig.len, sig: file.sig }));
    }
    Ok((newest, files))
}

/// The installer's files that `manifest` (SE's patch list) doesn't list: SE's patch servers
/// never send them, so only the installer, or a mirror they were uploaded to, has them.
fn installer_only_in(manifest: &Manifest) -> Result<Vec<&'static InstallerFile>, String> {
    let listed: std::collections::HashSet<String> = manifest.files.iter().map(|history| history.path.to_ascii_lowercase()).collect();
    Ok(installer_index::load()?.iter().filter(|file| !listed.contains(&file.path.to_ascii_lowercase())).collect())
}

/// `target` holds `file`'s bytes: its length first, then its signature and full MD5.
fn has_bytes(target: &Path, file: &InstallerFile) -> bool {
    use std::io::Read;
    if !std::fs::metadata(target).is_ok_and(|meta| meta.is_file() && meta.len() == file.sig.len) { return false; }
    let Ok(mut reader) = std::fs::File::open(target) else { return false };
    let mut signature = super::manifest::Signature::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => signature.append(&buffer[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    signature.finish_with_md5() == (file.sig, file.md5)
}

/// Writes `data` to `target` through a temporary file named after the whole file name
/// (`se557.rmw.xi-part`): `save`'s temporary file swaps the extension, which suits the cache's
/// unique names but would give `se557.rme`, `.rmp` and `.rmw`, fetched at once into one game
/// folder, the same temporary file.
fn save_beside(target: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".xi-part");
    let tmp = target.with_file_name(name);
    ensure_plain(target)?;
    ensure_plain(&tmp)?;
    let written = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(data)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {error}", target.display()));
    }
    super::publish(&tmp, target)
}

/// What `fetch_installer_files` did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InstallerFetch {
    /// Files fetched from the mirror and put in place.
    pub fetched: usize,
    /// Files already there with the installer's bytes.
    pub present: usize,
    pub bytes: u64,
    /// Files the mirror didn't have (or couldn't send right): only SE's installer has them.
    pub missing: Vec<String>,
}

/// Brings the installer's files that SE's patch list doesn't cover into the updated FFXI folder
/// `game` from the mirror (`set`), each checked against the installer index (length, byte sum,
/// full MD5) and written in the installer's letter case. The folder's patch.cfg says what the
/// list covers, so this follows an Update. `progress` gets each file's bytes as it lands.
/// Errors when there is no mirror, or when cancelled; files the mirror lacks are listed.
pub async fn fetch_installer_files(game: &Path, op: &Operation, progress: Arc<dyn Fn(u64) + Send + Sync>) -> Result<InstallerFetch, String> {
    let base = current().ok_or("No client file mirror is set")?;
    let text = std::fs::read_to_string(game.join("patch.cfg")).map_err(|e| format!("{}: patch.cfg: {e}", game.display()))?;
    let manifest = super::manifest::parse(&text).map_err(|e| format!("patch.cfg could not be read: {e}"))?;
    let mut report = InstallerFetch::default();
    let mut todo = Vec::new();
    for file in installer_only_in(&manifest)? {
        op.check_cancelled()?;
        let target = super::confined(game, &file.path)?;
        if has_bytes(&target, file) {
            report.present += 1;
        } else {
            todo.push((file, target));
        }
    }
    if todo.is_empty() { return Ok(report); }
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(4))
        .read_timeout(Duration::from_secs(20))
        .user_agent(concat!("CrystalLauncher/", env!("CARGO_PKG_VERSION")))
        .build().map_err(|e| e.to_string())?;
    let report = Arc::new(Mutex::new(report));
    let unreachable = Arc::new(AtomicBool::new(false));
    let workers = Arc::new(tokio::sync::Semaphore::new(WORKERS));
    let budget = Arc::new(tokio::sync::Semaphore::new(BUDGET_MIB as usize));
    let mut fetches = tokio::task::JoinSet::new();
    for (file, target) in todo {
        let Ok(url) = base.join(&object_path(file.sig)) else { continue };
        let (client, op, unreachable, workers, budget, report, progress) =
            (client.clone(), op.clone(), unreachable.clone(), workers.clone(), budget.clone(), report.clone(), progress.clone());
        fetches.spawn(async move {
            let missing = || report.lock().unwrap_or_else(|e| e.into_inner()).missing.push(file.path.clone());
            let Ok(_worker) = workers.acquire_owned().await else { missing(); return Ok(()) };
            let mib = u32::try_from(file.sig.len.div_ceil(1 << 20)).unwrap_or(u32::MAX).clamp(1, BUDGET_MIB);
            let Ok(_memory) = budget.acquire_many_owned(mib).await else { missing(); return Ok(()) };
            if unreachable.load(Ordering::Relaxed) { missing(); return Ok(()); }
            op.check_cancelled()?;
            let wanted = Wanted { progress: 0, official: 0, path: file.path.clone(), sig: file.sig, cache: target.clone() };
            match fetch(&client, url, &wanted, &op, |_| {}).await {
                Fetched::Bytes(data) => {
                    let (sig, md5) = (file.sig, file.md5);
                    let len = data.len() as u64;
                    let saved = tokio::task::spawn_blocking(move || {
                        FileSig::of(&data) == sig && md5::compute(&data).0 == md5
                            && target.parent().is_none_or(|parent| std::fs::create_dir_all(parent).is_ok())
                            && save_beside(&target, &data).is_ok()
                    }).await.unwrap_or(false);
                    if saved {
                        let mut report = report.lock().unwrap_or_else(|e| e.into_inner());
                        report.fetched += 1;
                        report.bytes += len;
                        progress(len);
                    } else {
                        missing();
                    }
                }
                Fetched::Unreachable => { unreachable.store(true, Ordering::Relaxed); missing(); }
                Fetched::Cancelled(error) => return Err(error),
                Fetched::Missing => missing(),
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
    if let Some(error) = cancelled { return Err(error); }
    let mut report = Arc::try_unwrap(report).map(|report| report.into_inner().unwrap_or_else(|e| e.into_inner()))
        .unwrap_or_else(|shared| shared.lock().unwrap_or_else(|e| e.into_inner()).clone());
    report.missing.sort();
    Ok(report)
}

/// `file`'s bytes from the installation at `game`, if they are the official version: a modified or
/// missing file is not uploaded (`Err` says which).
pub fn read_upload(game: &Path, file: &Upload) -> Result<Vec<u8>, String> {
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
    fn only_not_found_or_another_length_rules_a_file_out() {
        use reqwest::header::{HeaderMap, HeaderValue, CONTENT_LENGTH};
        use reqwest::StatusCode;
        let with = |len: &str| { let mut h = HeaderMap::new(); h.insert(CONTENT_LENGTH, HeaderValue::from_str(len).unwrap()); h };
        assert_eq!(probed(StatusCode::OK, &with("10"), 10), Probe::Present);
        assert_eq!(probed(StatusCode::OK, &with("11"), 10), Probe::Absent);
        assert_eq!(probed(StatusCode::NOT_FOUND, &HeaderMap::new(), 10), Probe::Absent);
        // A rate limit or an overloaded server says nothing about the file.
        assert_eq!(probed(StatusCode::SERVICE_UNAVAILABLE, &HeaderMap::new(), 10), Probe::Unknown);
        assert_eq!(probed(StatusCode::TOO_MANY_REQUESTS, &HeaderMap::new(), 10), Probe::Unknown);
        assert_eq!(probed(StatusCode::OK, &HeaderMap::new(), 10), Probe::Unknown);
    }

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
        let (_, every) = upload_plan(&game, UploadScope::Everything).unwrap();
        // Every listed file, then every installer file the list doesn't cover (here: all of them).
        assert_eq!(every.iter().take(2).map(|f| f.path.as_str()).collect::<Vec<_>>(), ["ROM/1/a.DAT", "ROM/1/b.DAT"]);
        let installer = crate::installer_index::load().unwrap();
        assert_eq!(every.len(), 2 + installer.len());
        let main = every.iter().find(|f| f.path == "FFXiMain.dll").unwrap();
        assert_eq!(main.name, object_name(installer.iter().find(|f| f.path == "FFXiMain.dll").unwrap().sig));
        std::fs::write(game.join("ROM/1/b.DAT"), b"my own mod").unwrap();
        assert!(read_upload(&game, &files[0]).unwrap_err().contains("not the official version"));
        std::fs::write(game.join("ROM/1/b.DAT"), new).unwrap();
        assert_eq!(read_upload(&game, &files[0]).unwrap(), new);
        std::fs::remove_dir_all(&game).unwrap();
    }
}
