//! The applied-version record (`patch.ver`) as PlayOnline's core writes and reads it, the
//! installed version it names, and the related codecs (`env.dat`, the Viewer's contents table).

use crate::i18n::{t, tf};
use crate::product::Product;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// How long a launch waits for the patch server before starting anyway (unreachable
/// server = unverified, exactly as before; it is never a reason to refuse a launch).
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// What is installed, as the stock client reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Local {
    Installed(String),
    /// No patch.ver at all: a fresh install, the one case stock sends an empty version for.
    Fresh,
    Unreadable(String),
    /// Staged/mixed files cannot be vouched for by the previous version record.
    Updating(String),
    /// An interrupted update's journal: Play finishes or undoes it before starting.
    Interrupted(String),
}

pub fn read_local(install: &Path, product: Product) -> Local {
    if let Err(error) = check_recovery_state(install) {
        let journal = std::fs::symlink_metadata(install.join(".xi-updater/transaction.json")).is_ok();
        return if journal { Local::Interrupted(error) } else { Local::Updating(error) };
    }
    match std::fs::metadata(install.join("patch.ver")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Local::Fresh,
        _ => match local_version_for(install, product) {
            Ok(version) => Local::Installed(version),
            Err(error) => Local::Unreadable(error),
        },
    }
}

pub fn check_recovery_state(install: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(install.join(".xi-updater/transaction.json")) {
        Ok(_) => Err(t("An interrupted update must be finished before starting. Press Play to finish it, or use Repair files under Downloads → Troubleshooting.").into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(tf("Cannot check updater recovery state: {error}", &[("error", &error)])),
    }
}

/// The version text the updater puts in its own version request: the installed version,
/// empty for a fresh install. A patch.ver that cannot be decoded (the case Repair exists
/// for) also sends empty, since there is no installed version to report.
pub fn installed_for_request(install: &Path) -> String {
    installed_for_request_for(install, Product::Ffxi)
}

pub fn installed_for_request_for(install: &Path, product: Product) -> String {
    match read_local(install, product) {
        Local::Installed(version) => version,
        Local::Fresh | Local::Unreadable(_) | Local::Updating(_) | Local::Interrupted(_) => String::new(),
    }
}

/// The applied version in `install\patch.ver`, decoded with the key for `product`
/// (`0001` FFXI, `1000` the PlayOnline Viewer; the registry holds one key per product).
pub fn local_version_for(install: &Path, product: Product) -> Result<String, String> {
    let path = install.join("patch.ver");
    // A writer that briefly denies sharing (the updater replacing the record, a scanner)
    // must not leave the installed version a placeholder: retry a few times.
    let mut attempt = 0;
    let file = loop {
        match std::fs::File::open(&path) {
            Ok(file) => break file,
            Err(e) if attempt < 4 && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(32 | 33))) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(tf("Cannot read applied-version record {path}: {error}", &[("path", &path.display()), ("error", &e)])),
        }
    };
    let mut bytes = Vec::new();
    file.take(289)
        .read_to_end(&mut bytes)
        .map_err(|e| tf("Cannot read patch.ver: {error}", &[("error", &e)]))?;
    if bytes.len() != 288 {
        return Err(t("Applied-version record patch.ver has an unsupported length").into());
    }
    // The title-specific Interface value is a patch-record codec seed, not an
    // account credential. The native decoder also tries the no-registry seed.
    if let Some(version) = patch_seeds_for(product).into_iter().find_map(|seed| decode_record_for(&bytes, seed, product).ok()) {
        return Ok(version);
    }
    Err(t("Cannot validate/decode applied-version record patch.ver with the installed patch keys. Downloaded patch.cfg does not prove an update was applied.").into())
}

/// Preserve the key that validates the installed applied-version record.
/// A missing record uses the installed title key (or POL's seed-1 fallback).
pub fn applied_seed(install: &Path) -> Result<u64, String> {
    applied_seed_for(install, Product::Ffxi)
}

pub fn applied_seed_for(install: &Path, product: Product) -> Result<u64, String> {
    let path = install.join("patch.ver");
    match std::fs::read(&path) {
        Ok(bytes) => patch_seeds_for(product).into_iter()
            .find(|seed| decode_record_for(&bytes, *seed, product).is_ok())
            .ok_or_else(|| t("Existing patch.ver cannot be validated; refusing to replace its applied-version record").into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(patch_seeds_for(product)[0]),
        Err(e) => Err(tf("Cannot read {path}: {error}", &[("path", &path.display()), ("error", &e)])),
    }
}

/// Explicit Repair may replace an invalid applied record after every official
/// file verifies. Prefer the installed title key, retaining the old record as
/// a transaction backup rather than treating it as a successfully applied version.
pub fn repair_seed(install: &Path) -> Result<u64, String> {
    repair_seed_for(install, Product::Ffxi)
}

pub fn repair_seed_for(install: &Path, product: Product) -> Result<u64, String> {
    match applied_seed_for(install, product) {
        Ok(seed) => Ok(seed),
        Err(_) => {
            // Still report read/access errors; only codec-invalid regular files
            // are eligible for explicit metadata repair.
            let bytes = std::fs::read(install.join("patch.ver")).map_err(|e| e.to_string())?;
            if patch_seeds_for(product)
                .iter()
                .any(|s| decode_record_for(&bytes, *s, product).is_ok())
            {
                return Err(t("Applied record unexpectedly changed during repair preparation").into());
            }
            Ok(patch_seeds_for(product)[0])
        }
    }
}

/// Inverse of the validated retail codec below; used only after all files verify.
pub fn encode_applied_record(version: &str, seed: u64) -> Result<Vec<u8>, String> {
    encode_applied_record_for(version, seed, Product::Ffxi)
}

pub fn encode_applied_record_for(version: &str, seed: u64, product: Product) -> Result<Vec<u8>, String> {
    if !product.valid_stamp(version) { return Err(t("Unsupported applied version").into()); }
    encode_record(version, seed)
}

pub fn decode_record_for(bytes: &[u8], seed: u64, product: Product) -> Result<String, String> {
    let version = decode_patch_text(bytes, seed)?;
    if !product.valid_stamp(&version) { return Err(t("Unsupported applied version").into()); }
    Ok(version)
}


/// The record codec's per-word keys from `seed` (polcore key schedule 10007bc0).
pub fn key_schedule(seed: u64) -> [u64; 32] {
    let key = seed.to_le_bytes();
    let mut first = [0u8; 8];
    first[..4].copy_from_slice(&u32::from_le_bytes(key[4..].try_into().unwrap()).rotate_left(16).to_le_bytes());
    first[4..].copy_from_slice(&u32::from_le_bytes(key[..4].try_into().unwrap()).rotate_left(8).to_le_bytes());
    first[0] = first[0].wrapping_add(0x45);
    for i in 1..8 {
        first[i] = first[i].wrapping_add(first[i - 1]).wrapping_sub(0x2c) ^ first[i - 1].wrapping_shl(2) ^ 0x45;
    }
    let mut schedule = [0u64; 32];
    schedule[0] = u64::from_le_bytes(first);
    for i in 1..32 {
        schedule[i] = schedule[i - 1].wrapping_mul(5);
    }
    schedule
}

/// Word `i`'s position mask: its byte offset repeated in four 10-bit steps, plus the codec's
/// constant (the same in both directions).
pub fn counter_mask(i: usize) -> u64 {
    let counter = (i * 8) as u64;
    let mut expanded = counter;
    for _ in 0..3 {
        expanded = (expanded << 10) | counter;
    }
    expanded.wrapping_add(0xa1652347)
}

pub fn encode_record(version: &str, seed: u64) -> Result<Vec<u8>, String> {
    if version.len() >= 256 {
        return Err(t("Applied version is too long").into());
    }
    let schedule = key_schedule(seed);
    let mut plain = [0u8; 288];
    plain[24..24 + version.len()].copy_from_slice(version.as_bytes());
    plain[280..284].copy_from_slice(&280u32.to_le_bytes());
    let checksum = (0..35).fold(0u32, |s, i| {
        s.wrapping_add(u32::from(plain[i * 8]))
            .wrapping_add(u32::from(plain[i * 8 + 4]))
    });
    plain[284..].copy_from_slice(&checksum.to_le_bytes());
    let mut cipher = vec![0u8; 288];
    for i in 0..36 {
        let word = schedule[i % 32];
        let key = word.to_le_bytes();
        let value =
            u64::from_le_bytes(plain[i * 8..i * 8 + 8].try_into().unwrap()).rotate_right(32);
        let block = ((value ^ word ^ counter_mask(i)).wrapping_add(word)).to_le_bytes();
        let mut chain = (i as u8) ^ 0x45;
        for j in 0..8 {
            let mut v = block[j];
            for k in key {
                v = v.wrapping_sub(0x78).wrapping_add(k);
            }
            cipher[i * 8 + j] = v ^ chain;
            chain = cipher[i * 8 + j];
        }
    }
    if decode_patch_text(&cipher, seed)? != version {
        return Err(t("Applied-version encoder validation failed").into());
    }
    Ok(cipher)
}
/// Candidate keys for the record of `product`, as polcore builds them (slot 1171: 1004a170 /
/// 1004a090 / 10049f60): the registry string `Interface\<title>` folded into eight bytes by
/// `key[i % 8] += c`, plus the product number (1 for FFXI, 1000 for the Viewer); with no usable
/// string, the product number alone. The registry part comes from the app (`set_seed_source`):
/// without one (Linux, tests) only the product number is tried.
pub fn patch_seeds_for(product: Product) -> Vec<u64> {
    let mut seeds = SEED_SOURCE.get().map(|source| source(product.title(), product.number())).unwrap_or_default();
    seeds.push(product.number());
    seeds
}

/// Where the registry's record keys come from (`set_seed_source`).
static SEED_SOURCE: std::sync::OnceLock<fn(&str, u64) -> Vec<u64>> = std::sync::OnceLock::new();

/// The app's reader of the registry's record keys for a title and product number (Windows:
/// `Interface\<title>` in each region's key), set once at startup.
pub fn set_seed_source(source: fn(&str, u64) -> Vec<u64>) {
    let _ = SEED_SOURCE.set(source);
}

/// The applied-version codec, without a product's version rule (the Viewer's own record holds
/// a different style of version, `20110829_E`; `decode_record_for` applies the product's).
/// Traced statically from installed polcore.dll
/// SHA256 73b1864bf522d3aa6ec28e9f4bb226fcee956f7f4848a238c9c2d756dc703b06:
/// table slot +0x124c -> 1004a0e0, 1004a170, 1004a220, 100081e0;
/// key schedule 10007bc0; inverse byte/mix stages 100080c0/10008000;
/// trailer validation 10008130. app.dll 1029da51 supplies title index 1;
/// its completion path 102a4cbb writes this record after patching.
/// No original DLL is loaded, and no account/profile/session data is read.
pub fn decode_patch_text(cipher: &[u8], seed: u64) -> Result<String, String> {
    if cipher.len() != 288 {
        return Err("unsupported patch.ver length".into());
    }
    let mut plain = [0u8; 288];
    let checksum = decode_blocks(cipher, seed, &mut plain);
    if u32::from_le_bytes(plain[280..284].try_into().unwrap()) != 280
        || u32::from_le_bytes(plain[284..288].try_into().unwrap()) != checksum
        || plain[..24].iter().any(|b| *b != 0)
    {
        return Err("patch.ver checksum/header validation failed".into());
    }
    let text = &plain[24..280];
    let end = text
        .iter()
        .position(|b| *b == 0)
        .ok_or("patch.ver version is not terminated")?;
    if text[end..].iter().any(|b| *b != 0) {
        return Err("patch.ver has unexpected version padding".into());
    }
    let version =
        std::str::from_utf8(&text[..end]).map_err(|_| "patch.ver version is not ASCII")?;
    Ok(version.to_owned())
}

/// The codec's inverse over whole 8-byte blocks of `cipher` into `plain` (same length).
/// Returns the trailer checksum: bytes 0 and 4 of every block but the last.
pub fn decode_blocks(cipher: &[u8], seed: u64, plain: &mut [u8]) -> u32 {
    let schedule = key_schedule(seed);
    let blocks = cipher.len() / 8;
    let mut checksum = 0u32;
    for (i, chunk) in cipher.as_chunks::<8>().0.iter().enumerate() {
        let word = schedule[i % 32];
        let key = word.to_le_bytes();
        let mut chain = (i as u8) ^ 0x45;
        let mut block = [0u8; 8];
        for (j, c) in chunk.iter().enumerate() {
            let mut value = *c ^ chain;
            chain = *c;
            for k in key {
                value = value.wrapping_add(0x78).wrapping_sub(k);
            }
            block[j] = value;
        }
        let mixed = u64::from_le_bytes(block).wrapping_sub(word) ^ counter_mask(i) ^ word;
        block = mixed.rotate_left(32).to_le_bytes();
        plain[i * 8..i * 8 + 8].copy_from_slice(&block);
        if i + 1 < blocks {
            checksum = checksum
                .wrapping_add(u32::from(block[0]))
                .wrapping_add(u32::from(block[4]));
        }
    }
    checksum
}

/// polcore's configuration-file key (8 bytes at 1009af90 in the unpacked 1.18.15e core,
/// SHA256 73b1864b…, the same core as `decode_patch_text`). With it the patch.ver codec
/// above (its +0x78 byte stage is that core's 256-byte table at 100715e4) decodes the
/// installed US `data\utf\env.dat` with a valid trailer, giving `PATCH_SERVER_DOMAIN,
/// pt008.pol.com` and `POL_UCS_AREA_KBN,01`: the values `dns::VIEWER_PATCH_HOST` and the
/// loader's 1309 already use.
pub const ENV_DAT_SEED: u64 = 0x9786_7564_5342_31fd;
/// Decoded env.dat files are a few KB (US: 2,414 bytes).
pub const MAX_ENV_DAT: usize = 64 * 1024;

/// A PlayOnline `env.dat` (app 100198b6 via polcore 1024/472/473/1025): whole blocks, the
/// last one `(length u32, checksum u32)`. Only a valid trailer counts as decoded, so a
/// region whose core used another key is refused rather than misread.
pub fn decode_env_dat(cipher: &[u8]) -> Result<Vec<u8>, String> {
    decode_trailed(cipher, ENV_DAT_SEED).map_err(|problem| format!("env.dat {problem}"))
}

/// A PlayOnline file of whole 8-byte blocks whose last block is `(length u32, checksum u32)`,
/// decoded with `seed`: the body, only when the trailer is valid.
pub fn decode_trailed(cipher: &[u8], seed: u64) -> Result<Vec<u8>, &'static str> {
    if cipher.len() < 16 || cipher.len() > MAX_ENV_DAT || !cipher.len().is_multiple_of(8) {
        return Err("has an unsupported length");
    }
    let mut plain = vec![0u8; cipher.len()];
    let checksum = decode_blocks(cipher, seed, &mut plain);
    let body = plain.len() - 8;
    let length = u32::from_le_bytes(plain[body..body + 4].try_into().unwrap()) as usize;
    if u32::from_le_bytes(plain[body + 4..].try_into().unwrap()) != checksum || length > body {
        return Err("trailer validation failed");
    }
    plain.truncate(length);
    Ok(plain)
}

/// One title record of the Viewer's contents table is this long (polcore 1479/1189:
/// 10019431 `add esi, 0x124`).
pub const CONTENTS_RECORD: usize = 0x124;

/// The patch-platform flag of title `title` in a Viewer's contents table,
/// `data\doc\sqpolcts.bin`: the byte at +0x120 of its record. The stock Viewer reads the
/// same byte for its own version check (app 1019b481: title 1000, `movsx` of record+0x120)
/// and passes it to its tag picker (app 1027b731: flag 1 → `W2U`, 0 → `W20`). The file is
/// the env.dat codec with an all-zero key (polcore 100193c0); its body is an 8-byte header
/// (record count at +4) and 0x124-byte records that start with the title number. Decoded
/// from each region's official installer (FFXIFullSetup_US/EU/JP, PlayOnlineViewer.msi):
/// US and EU carry 1 for title 1000, Japan 0, and all three 0 for title 1 (FFXI).
pub fn contents_platform_flag(cipher: &[u8], title: u32) -> Result<u8, String> {
    let body = decode_trailed(cipher, 0).map_err(|problem| format!("sqpolcts.bin {problem}"))?;
    let count = body.get(4..8).map(|n| u32::from_le_bytes(n.try_into().unwrap()) as usize).ok_or("sqpolcts.bin has no header")?;
    let records = body.get(8..).unwrap_or_default();
    if count == 0 || count > records.len() / CONTENTS_RECORD {
        return Err("sqpolcts.bin's record count does not fit the file".into());
    }
    records.chunks_exact(CONTENTS_RECORD).take(count)
        .find(|record| u32::from_le_bytes(record[..4].try_into().unwrap()) == title)
        .map(|record| record[0x120])
        .ok_or_else(|| format!("sqpolcts.bin has no record for title {title}"))
}

/// A contents table holding `records` as `(title, platform flag)` (test fixtures only).
pub fn encode_contents(records: &[(u32, u8)]) -> Vec<u8> {
    let mut plain = vec![0u8; 8];
    plain[2] = 1;
    plain[4..8].copy_from_slice(&(records.len() as u32).to_le_bytes());
    for (title, flag) in records {
        let mut record = [0u8; CONTENTS_RECORD];
        record[..4].copy_from_slice(&title.to_le_bytes());
        record[0x120] = *flag;
        plain.extend_from_slice(&record);
    }
    encode_trailed(&plain, 0)
}

/// The inverse of `decode_env_dat` (test fixtures only).
pub fn encode_env_dat(body: &[u8]) -> Vec<u8> {
    encode_trailed(body, ENV_DAT_SEED)
}

/// The inverse of `decode_trailed` (test fixtures only).
pub fn encode_trailed(body: &[u8], seed: u64) -> Vec<u8> {
    let mut plain = body.to_vec();
    plain.resize(body.len().div_ceil(8) * 8, 0);
    let checksum = plain.chunks(8).fold(0u32, |s, b| s.wrapping_add(u32::from(b[0])).wrapping_add(u32::from(b[4])));
    plain.extend_from_slice(&(body.len() as u32).to_le_bytes());
    plain.extend_from_slice(&checksum.to_le_bytes());
    encode_blocks(&plain, seed)
}

/// `encode_record`'s block stage over any whole number of blocks.
pub fn encode_blocks(plain: &[u8], seed: u64) -> Vec<u8> {
    let schedule = key_schedule(seed);
    let mut cipher = vec![0u8; plain.len()];
    for i in 0..plain.len() / 8 {
        let word = schedule[i % 32];
        let key = word.to_le_bytes();
        let value = u64::from_le_bytes(plain[i * 8..i * 8 + 8].try_into().unwrap()).rotate_right(32);
        let block = ((value ^ word ^ counter_mask(i)).wrapping_add(word)).to_le_bytes();
        let mut chain = (i as u8) ^ 0x45;
        for j in 0..8 {
            let mut v = block[j];
            for k in key {
                v = v.wrapping_sub(0x78).wrapping_add(k);
            }
            cipher[i * 8 + j] = v ^ chain;
            chain = cipher[i * 8 + j];
        }
    }
    cipher
}

