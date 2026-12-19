//! crystal-install: FINAL FANTASY XI from nothing for a LandSandBoat server, without the Windows
//! app. Today that is Linux, for XI on Anything, until Crystal has a Linux build.
//!
//! 1. A new game folder is filled from Square Enix's official installer, read without running it
//!    (`installer_files`; on Linux the RAR5 download is unpacked first, `rar`), or, with no
//!    installer given, entirely from the server's client mirror. An interrupted run resumes.
//! 2. Crystal's updater brings it to the version the server runs (its launcher manifest's
//!    client version), from the server's client mirror where it has one and SE's patch servers
//!    for the rest, every file checked against SE's own list.
//! 3. With a mirror, the installer's files SE's list doesn't cover come from it, each checked
//!    against the installer index (`installer_index`).

use crystal_core::{installer_files, operation::Operation, patch_record, updater};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USAGE: &str = "\
Usage: crystal-install --game <FFXI folder> [--installer <folder>] [--server <host>]
                       [--version <stamp>] [--mirror <url> | --no-mirror]

  --game       The FINAL FANTASY XI folder to install or update (created if missing).
               XI on Anything wants it named \"FINAL FANTASY XI\".
  --installer  Square Enix's installer: the folder holding FFXIFullSetup_US.part1.exe to
               .part5.rar (unpacked there first, Linux), or an unpacked FFXIFullSetup_US.
               Without it, a new folder is filled from the server's client mirror alone
               (it needs \"Every file\" uploaded).
  --server     The LandSandBoat server's host name: its launcher manifest gives the client
               version to install and its client file mirror.
  --version    Install this FFXI version instead (e.g. 30261102_0).
  --mirror     Use this client file mirror (its objects folder URL) instead.
  --no-mirror  Download everything from Square Enix's patch servers.";

struct Args {
    game: PathBuf,
    installer: Option<PathBuf>,
    server: Option<String>,
    version: Option<String>,
    mirror: Option<String>,
    no_mirror: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args_os().skip(1);
    let (mut game, mut installer, mut server, mut version, mut mirror, mut no_mirror) = (None, None, None, None, None, false);
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy().into_owned();
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--game" => game = Some(PathBuf::from(value("--game")?)),
            "--installer" => installer = Some(PathBuf::from(value("--installer")?)),
            "--server" => server = Some(value("--server")?.to_string_lossy().into_owned()),
            "--version" => version = Some(value("--version")?.to_string_lossy().into_owned()),
            "--mirror" => mirror = Some(value("--mirror")?.to_string_lossy().into_owned()),
            "--no-mirror" => no_mirror = true,
            "-h" | "--help" => { println!("{USAGE}"); std::process::exit(0); }
            other => return Err(format!("unknown argument {other}\n\n{USAGE}")),
        }
    }
    let game = game.ok_or_else(|| format!("--game is required\n\n{USAGE}"))?;
    if mirror.is_some() && no_mirror { return Err("--mirror and --no-mirror can't both be given".into()); }
    Ok(Args { game, installer, server, version, mirror, no_mirror })
}

fn main() {
    if let Err(error) = run() {
        eprintln!("crystal-install: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    fs::create_dir_all(&args.game).map_err(|e| format!("{}: {e}", args.game.display()))?;
    let game = fs::canonicalize(&args.game).map_err(|e| format!("{}: {e}", args.game.display()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    let op = Operation::new();

    // What the server runs.
    let (mut version, mut mirror) = (None, None);
    if let Some(server) = &args.server {
        let manifest = runtime.block_on(server_manifest(server))?;
        if let Some(required) = &manifest.version { println!("{server} runs FINAL FANTASY XI {required}"); }
        if let Some(objects) = &manifest.mirror { println!("{server} has a client file mirror at {objects}"); }
        (version, mirror) = (manifest.version, manifest.mirror);
    }
    if let Some(stamp) = &args.version { version = Some(stamp.clone()); }
    if let Some(url) = &args.mirror { mirror = Some(mirror_url(url).ok_or("--mirror must be an https:// URL")?); }
    if args.no_mirror { mirror = None; }

    // 1. A folder without FFXI yet: from SE's installer when one is given, else every file
    //    from the mirror (step 3 brings what only the installer has).
    let installed = patch_record::installed_for_request(&game);
    let from_nothing = installed.is_empty() && args.installer.is_none();
    if installed.is_empty() {
        if let Some(source) = args.installer.as_deref() {
            let msi = installer_package(source, &op)?;
            println!("Unpacking the game from {} into {}", msi.display(), game.display());
            let total = crystal_core::installer_baseline::load()?.total_len();
            let mut meter = Meter::new("Unpacking", total);
            let started = Instant::now();
            let report = installer_files::unpack(&msi, &game, &op, |len| meter.add(len))?;
            println!("  {} files written, {} already in place, in {:.0?}", report.written, report.kept, started.elapsed());
        } else if mirror.is_none() {
            return Err("this folder has no FINAL FANTASY XI yet: give --installer (Square Enix's installer download), \
                or a --server with a client file mirror".into());
        } else {
            println!("Installing FINAL FANTASY XI from the mirror into {}", game.display());
        }
    } else {
        println!("{} has FINAL FANTASY XI {installed}", game.display());
    }

    // 2. The update.
    if version.as_deref() == Some(installed.as_str()) {
        println!("Already at {installed}: checking the files");
    }
    updater::mirror::set(mirror.clone());
    if let Some(stamp) = &version { updater::set_target(&game, Some(stamp.clone())); }
    updater::allow_new_install(&game, from_nothing);
    println!("Updating to {}", version.as_deref().unwrap_or("the newest version"));
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (op, done) = (op.clone(), done.clone());
        std::thread::spawn(move || show_progress(&op, &done))
    };
    let result = runtime.block_on(updater::run_combined(None, Some(game.clone()), updater::Mode::Update, op.clone()));
    done.store(true, Ordering::Release);
    let _ = watcher.join();
    updater::set_target(&game, None);
    updater::allow_new_install(&game, false);
    let report = result.map_err(|failure| failure.message)?.game.ok_or("the update reported nothing")?;
    println!("{}", report.summary);
    if !report.verified {
        return Err(format!("the update finished without verifying every file ({} issues)", report.issues.len()));
    }

    // 3. What only the installer has (about 14,000 files): from the mirror, when any is missing.
    if mirror.is_some() {
        let meter = Arc::new(std::sync::Mutex::new(Meter::new("Installer files", 3_300_000_000)));
        let progress: Arc<dyn Fn(u64) + Send + Sync> = {
            let meter = meter.clone();
            Arc::new(move |len| meter.lock().unwrap_or_else(|e| e.into_inner()).add(len))
        };
        let fetched = runtime.block_on(updater::mirror::fetch_installer_files(&game, &op, progress))?;
        if fetched.fetched > 0 {
            println!("  {} installer files from the mirror ({:.1} GB)", fetched.fetched, fetched.bytes as f64 / 1e9);
        }
        if !fetched.missing.is_empty() {
            for path in fetched.missing.iter().take(20) { println!("  not on the mirror: {path}"); }
            if fetched.missing.len() > 20 { println!("  and {} more", fetched.missing.len() - 20); }
            return Err(format!("the mirror lacks {} of the installer's files (first: {}): upload \"Every file\" to it from an \
                updated PC, or run again with --installer", fetched.missing.len(), fetched.missing[0]));
        }
    }
    println!("FINAL FANTASY XI {} is ready in {}", patch_record::installed_for_request(&game), game.display());
    Ok(())
}

/// The FFXI package (`FINAL_FANTASY_XI.msi`, its cabinets beside it) in `source`: an unpacked
/// FFXIFullSetup_US (or its FINAL_FANTASY_XI folder), or the folder holding SE's download,
/// which is unpacked there first (Linux).
fn installer_package(source: &Path, op: &Operation) -> Result<PathBuf, String> {
    let candidates = [
        source.join(installer_files::MSI_NAME),
        source.join("FINAL_FANTASY_XI").join(installer_files::MSI_NAME),
        source.join("FFXIFullSetup_US").join("FINAL_FANTASY_XI").join(installer_files::MSI_NAME),
    ];
    let unpacked = |candidates: &[PathBuf]| candidates.iter().find(|msi| complete_package(msi)).cloned();
    if let Some(msi) = unpacked(&candidates) { return Ok(msi); }
    let volumes: Vec<PathBuf> = ["part1.exe", "part2.rar", "part3.rar", "part4.rar", "part5.rar"].iter()
        .map(|part| source.join(format!("FFXIFullSetup_US.{part}"))).collect();
    if !volumes.iter().all(|volume| volume.is_file()) {
        return Err(format!("{} holds neither an unpacked FFXIFullSetup_US nor FFXIFullSetup_US.part1.exe to .part5.rar", source.display()));
    }
    unpack_download(source, &volumes, op)?;
    unpacked(&candidates).ok_or_else(|| "the installer download unpacked without FINAL_FANTASY_XI.msi and its cabinets".into())
}

/// The MSI and every cabinet it names are there.
fn complete_package(msi: &Path) -> bool {
    let Ok(entries) = installer_files::entries(msi) else { return false };
    let dir = msi.parent().unwrap_or(Path::new("."));
    let cabinets: std::collections::BTreeSet<&str> = entries.iter().map(|entry| entry.cabinet.as_str()).collect();
    cabinets.iter().all(|cabinet| dir.join(cabinet).is_file())
}

#[cfg(unix)]
fn unpack_download(source: &Path, volumes: &[PathBuf], op: &Operation) -> Result<(), String> {
    println!("Unpacking Square Enix's installer download in {}", source.display());
    // The FFXI package is most of the download: the MSI and seven cabinets, 7.3 GB.
    let mut meter = Meter::new("Unpacking the download", 7_300_000_000);
    let started = Instant::now();
    let files = crystal_core::rar::extract(volumes, source,
        |name| name.starts_with("FFXIFullSetup_US/FINAL_FANTASY_XI/"), op, |len| meter.add(len))?;
    println!("  {} files in {:.0?}", files.len(), started.elapsed());
    Ok(())
}

#[cfg(not(unix))]
fn unpack_download(source: &Path, _: &[PathBuf], _: &Operation) -> Result<(), String> {
    Err(format!("run FFXIFullSetup_US.part1.exe in {} to unpack it, then give the FFXIFullSetup_US folder", source.display()))
}

struct ServerManifest {
    version: Option<String>,
    mirror: Option<reqwest::Url>,
}

/// `https://<server>/manifest.json`: the client version it runs and its client file mirror.
async fn server_manifest(server: &str) -> Result<ServerManifest, String> {
    let host = server.trim().trim_end_matches('.');
    let url = reqwest::Url::parse(&format!("https://{host}/manifest.json"))
        .ok().filter(|url| url.domain().is_some_and(|domain| domain.eq_ignore_ascii_case(host)) && url.port().is_none())
        .ok_or_else(|| format!("{server} is not a host name"))?;
    let failure = |e: reqwest::Error| format!("{url}: {e}");
    let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().map_err(failure)?;
    let response = client.get(url.clone()).send().await.map_err(failure)?.error_for_status().map_err(failure)?;
    let bytes = response.bytes().await.map_err(failure)?;
    if bytes.len() > 256 * 1024 { return Err(format!("{url} is too large to be a launcher manifest")); }
    let json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| format!("{url}: {e}"))?;
    if json["schemaVersion"].as_u64() != Some(1) {
        return Err(format!("{url} uses a launcher manifest format this tool doesn't read"));
    }
    let version = json["client"]["requiredVersion"].as_str().map(str::trim).filter(|stamp| !stamp.is_empty()).map(str::to_owned);
    let mirror = json["clientMirror"]["objectsUrl"].as_str().and_then(mirror_url);
    Ok(ServerManifest { version, mirror })
}

/// A mirror's objects folder, only over HTTPS, ending in `/` (as the app takes it).
fn mirror_url(text: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(text.trim()).ok()?;
    let plain = url.scheme() == "https" && url.host_str().is_some() && url.username().is_empty()
        && url.password().is_none() && url.query().is_none() && url.fragment().is_none();
    if !plain { return None; }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Some(url)
}

/// The update's progress, a line every few seconds.
fn show_progress(op: &Operation, done: &AtomicBool) {
    let mut last = String::new();
    let mut printed = Instant::now() - Duration::from_secs(60);
    while !done.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(250));
        let progress = op.snapshot();
        let stage = progress.stage.as_str();
        if stage.is_empty() { continue; }
        let amount = match (progress.bytes, progress.total) {
            (_, 0) => String::new(),
            (true, total) => format!(" {:.1} of {:.1} GB", progress.done as f64 / 1e9, total as f64 / 1e9),
            (false, total) => format!(" {} of {total}", progress.done),
        };
        let line = format!("  {stage}{amount}");
        if line != last && (printed.elapsed() >= Duration::from_secs(5) || !last.starts_with(&format!("  {stage}"))) {
            println!("{line}");
            (last, printed) = (line, Instant::now());
        }
    }
}

/// Bytes against a total, printed every 5%.
struct Meter {
    what: &'static str,
    total: u64,
    done: u64,
    shown: u64,
}

impl Meter {
    fn new(what: &'static str, total: u64) -> Self { Meter { what, total: total.max(1), done: 0, shown: 0 } }
    fn add(&mut self, len: u64) {
        self.done += len;
        let percent = (self.done * 100 / self.total).min(100);
        if percent >= self.shown + 5 {
            self.shown = percent - percent % 5;
            println!("  {} {}% ({:.1} GB)", self.what, self.shown, self.done as f64 / 1e9);
        }
    }
}
