//! Square Enix's installer download (`FFXIFullSetup_US.part1.exe` and `.part2.rar` to
//! `.part5.rar`) is one RAR5 archive in five volumes, the first behind a Windows self-extractor.
//! On Linux, where the self-extractor can't run, libarchive reads it: the library every Linux
//! desktop already has (pacman, GNOME and KDE depend on it), loaded when needed so Crystal still
//! starts without it. Each volume is handed to libarchive from its RAR signature on, so the
//! self-extractor in front of the first is never read as archive data.

use crate::operation::Operation;
use libloading::{Library, Symbol};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Where a RAR5 archive starts: its signature.
const SIGNATURE: &[u8] = b"Rar!\x1a\x07\x01\x00";
/// How far into a volume the signature may be: RAR's self-extractor is under 1 MB (RARLAB's
/// technical note); SE's is 294 KB.
const SFX_LIMIT: u64 = 4 << 20;

const ARCHIVE_OK: c_int = 0;
const ARCHIVE_EOF: c_int = 1;
const ARCHIVE_WARN: c_int = -20;

/// Where `file`'s RAR5 archive starts: 0 for a plain volume, after the self-extractor for the
/// first.
pub fn archive_start(file: &mut impl Read) -> io::Result<Option<u64>> {
    let mut head = Vec::new();
    file.take(SFX_LIMIT + SIGNATURE.len() as u64).read_to_end(&mut head)?;
    Ok(head.windows(SIGNATURE.len()).position(|window| window == SIGNATURE).map(|at| at as u64))
}

/// One volume as libarchive reads it: from its signature to its end.
struct Volume {
    file: File,
    buffer: Vec<u8>,
}

type Archive = c_void;
type Entry = c_void;
type ReadCallback = unsafe extern "C" fn(*mut Archive, *mut c_void, *mut *const c_void) -> isize;
type CloseCallback = unsafe extern "C" fn(*mut Archive, *mut c_void) -> c_int;
type SwitchCallback = unsafe extern "C" fn(*mut Archive, *mut c_void, *mut c_void) -> c_int;

unsafe extern "C" fn read_volume(_: *mut Archive, data: *mut c_void, out: *mut *const c_void) -> isize {
    let volume = &mut *(data as *mut Volume);
    loop {
        match volume.file.read(&mut volume.buffer) {
            Ok(n) => { *out = volume.buffer.as_ptr() as *const c_void; return n as isize; }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return -1,
        }
    }
}

unsafe extern "C" fn close_volume(_: *mut Archive, _: *mut c_void) -> c_int { ARCHIVE_OK }

/// The next volume picks up where it was opened (its signature): nothing to do.
unsafe extern "C" fn switch_volume(_: *mut Archive, _: *mut c_void, _: *mut c_void) -> c_int { ARCHIVE_OK }

/// The libarchive calls this reader uses.
struct Api<'a> {
    read_new: Symbol<'a, unsafe extern "C" fn() -> *mut Archive>,
    support_rar5: Symbol<'a, unsafe extern "C" fn(*mut Archive) -> c_int>,
    set_read: Symbol<'a, unsafe extern "C" fn(*mut Archive, ReadCallback) -> c_int>,
    set_close: Symbol<'a, unsafe extern "C" fn(*mut Archive, CloseCallback) -> c_int>,
    set_switch: Symbol<'a, unsafe extern "C" fn(*mut Archive, SwitchCallback) -> c_int>,
    set_data: Symbol<'a, unsafe extern "C" fn(*mut Archive, *mut c_void) -> c_int>,
    append_data: Symbol<'a, unsafe extern "C" fn(*mut Archive, *mut c_void) -> c_int>,
    open: Symbol<'a, unsafe extern "C" fn(*mut Archive) -> c_int>,
    next_header: Symbol<'a, unsafe extern "C" fn(*mut Archive, *mut *mut Entry) -> c_int>,
    pathname_utf8: Symbol<'a, unsafe extern "C" fn(*mut Entry) -> *const c_char>,
    pathname: Symbol<'a, unsafe extern "C" fn(*mut Entry) -> *const c_char>,
    size: Symbol<'a, unsafe extern "C" fn(*mut Entry) -> i64>,
    read_data: Symbol<'a, unsafe extern "C" fn(*mut Archive, *mut c_void, usize) -> isize>,
    skip_data: Symbol<'a, unsafe extern "C" fn(*mut Archive) -> c_int>,
    error_string: Symbol<'a, unsafe extern "C" fn(*mut Archive) -> *const c_char>,
    free: Symbol<'a, unsafe extern "C" fn(*mut Archive) -> c_int>,
}

impl<'a> Api<'a> {
    fn load(library: &'a Library) -> Result<Self, String> {
        unsafe {
            let get = |name: &[u8]| -> Result<(), String> {
                library.get::<*const c_void>(name).map(|_| ()).map_err(|e| format!("libarchive: {e}"))
            };
            // libarchive 3.4 (2019) added RAR5 and the multivolume reading used here.
            get(b"archive_read_support_format_rar5\0")?;
            Ok(Api {
                read_new: library.get(b"archive_read_new\0").map_err(|e| format!("libarchive: {e}"))?,
                support_rar5: library.get(b"archive_read_support_format_rar5\0").map_err(|e| format!("libarchive: {e}"))?,
                set_read: library.get(b"archive_read_set_read_callback\0").map_err(|e| format!("libarchive: {e}"))?,
                set_close: library.get(b"archive_read_set_close_callback\0").map_err(|e| format!("libarchive: {e}"))?,
                set_switch: library.get(b"archive_read_set_switch_callback\0").map_err(|e| format!("libarchive: {e}"))?,
                set_data: library.get(b"archive_read_set_callback_data\0").map_err(|e| format!("libarchive: {e}"))?,
                append_data: library.get(b"archive_read_append_callback_data\0").map_err(|e| format!("libarchive: {e}"))?,
                open: library.get(b"archive_read_open1\0").map_err(|e| format!("libarchive: {e}"))?,
                next_header: library.get(b"archive_read_next_header\0").map_err(|e| format!("libarchive: {e}"))?,
                pathname_utf8: library.get(b"archive_entry_pathname_utf8\0").map_err(|e| format!("libarchive: {e}"))?,
                pathname: library.get(b"archive_entry_pathname\0").map_err(|e| format!("libarchive: {e}"))?,
                size: library.get(b"archive_entry_size\0").map_err(|e| format!("libarchive: {e}"))?,
                read_data: library.get(b"archive_read_data\0").map_err(|e| format!("libarchive: {e}"))?,
                skip_data: library.get(b"archive_read_data_skip\0").map_err(|e| format!("libarchive: {e}"))?,
                error_string: library.get(b"archive_error_string\0").map_err(|e| format!("libarchive: {e}"))?,
                free: library.get(b"archive_read_free\0").map_err(|e| format!("libarchive: {e}"))?,
            })
        }
    }
}

/// libarchive, as the system has it.
fn library() -> Result<Library, String> {
    let mut last = String::new();
    for name in ["libarchive.so.13", "libarchive.so"] {
        match unsafe { Library::new(name) } {
            Ok(library) => return Ok(library),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("libarchive is needed to unpack Square Enix's installer on Linux; install your distribution's libarchive package ({last})"))
}

/// An open archive, freed when dropped.
struct Reader<'a> {
    api: &'a Api<'a>,
    archive: *mut Archive,
}

impl Reader<'_> {
    fn error(&self, what: &str) -> String {
        let text = unsafe { (self.api.error_string)(self.archive) };
        let text = if text.is_null() { "unknown error".into() } else { unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned() };
        format!("Installer archive: {what}: {text}")
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.free)(self.archive) };
    }
}

/// Unpacks from the installer's volumes (`volumes`, in order) each file whose path in the
/// archive `want` accepts, below `dest` at that path (`FFXIFullSetup_US/FINAL_FANTASY_XI/...`).
/// A file already there at its full length is kept, so an interrupted unpack resumes by
/// skipping over finished files; RAR's own checksum is checked on every file written.
/// `progress` gets the archive bytes of each file as it is done. Returns the files unpacked
/// or kept.
pub fn extract(volumes: &[PathBuf], dest: &Path, want: impl Fn(&str) -> bool, op: &Operation,
    mut progress: impl FnMut(u64)) -> Result<Vec<PathBuf>, String> {
    let library = library()?;
    let api = Api::load(&library)?;
    let mut opened: Vec<Box<Volume>> = Vec::with_capacity(volumes.len());
    for path in volumes {
        let failure = |e: io::Error| format!("{}: {e}", path.display());
        let mut file = File::open(path).map_err(failure)?;
        let start = archive_start(&mut file).map_err(failure)?
            .ok_or_else(|| format!("{} is not a RAR5 volume", path.display()))?;
        file.seek(SeekFrom::Start(start)).map_err(failure)?;
        opened.push(Box::new(Volume { file, buffer: vec![0u8; 1 << 20] }));
    }
    let Some((first, rest)) = opened.split_first_mut() else { return Err("No installer volumes".into()) };

    let reader = Reader { api: &api, archive: unsafe { (api.read_new)() } };
    if reader.archive.is_null() { return Err("Installer archive: libarchive could not start".into()); }
    unsafe {
        if (api.support_rar5)(reader.archive) != ARCHIVE_OK
            || (api.set_read)(reader.archive, read_volume) != ARCHIVE_OK
            || (api.set_close)(reader.archive, close_volume) != ARCHIVE_OK
            || (api.set_switch)(reader.archive, switch_volume) != ARCHIVE_OK
            || (api.set_data)(reader.archive, &mut **first as *mut Volume as *mut c_void) != ARCHIVE_OK {
            return Err(reader.error("setup"));
        }
        for volume in rest.iter_mut() {
            if (api.append_data)(reader.archive, &mut **volume as *mut Volume as *mut c_void) != ARCHIVE_OK {
                return Err(reader.error("setup"));
            }
        }
        if (api.open)(reader.archive) != ARCHIVE_OK { return Err(reader.error("open")); }
    }

    let mut done = Vec::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        op.check_cancelled()?;
        let mut entry: *mut Entry = std::ptr::null_mut();
        match unsafe { (api.next_header)(reader.archive, &mut entry) } {
            ARCHIVE_EOF => break,
            ARCHIVE_OK | ARCHIVE_WARN => {}
            _ => return Err(reader.error("reading the file list")),
        }
        let name = unsafe {
            let utf8 = (api.pathname_utf8)(entry);
            let name = if utf8.is_null() { (api.pathname)(entry) } else { utf8 };
            if name.is_null() { String::new() } else { CStr::from_ptr(name).to_string_lossy().into_owned() }
        };
        let size = unsafe { (api.size)(entry) }.max(0) as u64;
        let relative: PathBuf = name.split(['/', '\\']).filter(|part| !part.is_empty()).collect();
        let safe = !name.is_empty() && relative.components().all(|part| matches!(part, std::path::Component::Normal(_)));
        if !safe || !want(&name.replace('\\', "/")) {
            if unsafe { (api.skip_data)(reader.archive) } != ARCHIVE_OK { return Err(reader.error(&name)); }
            continue;
        }
        let target = dest.join(&relative);
        if fs::metadata(&target).is_ok_and(|meta| meta.is_file() && meta.len() == size) {
            if unsafe { (api.skip_data)(reader.archive) } != ARCHIVE_OK { return Err(reader.error(&name)); }
            progress(size);
            done.push(target);
            continue;
        }
        let failure = |e: io::Error| format!("{}: {e}", target.display());
        if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(failure)?; }
        let mut part_name = target.file_name().unwrap_or_default().to_os_string();
        part_name.push(".crystal-part");
        let part = target.with_file_name(part_name);
        let mut out = File::create(&part).map_err(failure)?;
        let mut written = 0u64;
        let result = loop {
            if let Err(e) = op.check_cancelled() { break Err(e); }
            let n = unsafe { (api.read_data)(reader.archive, buffer.as_mut_ptr() as *mut c_void, buffer.len()) };
            if n < 0 { break Err(reader.error(&name)); }
            if n == 0 { break Ok(()); }
            if let Err(e) = out.write_all(&buffer[..n as usize]) { break Err(failure(e)); }
            written += n as u64;
        };
        drop(out);
        if let Err(e) = result.and_then(|()| if written == size { Ok(()) } else {
            Err(format!("{name}: {written} of {size} bytes")) }) {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        crate::sys::replace(&part, &target).map_err(failure)?;
        progress(size);
        done.push(target);
    }
    drop(reader);
    drop(opened);
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_archive_starts_at_its_signature_behind_a_self_extractor_or_at_once() {
        let mut sfx = vec![0x4d, 0x5a];
        sfx.resize(301_056, 0x90);
        sfx.extend_from_slice(SIGNATURE);
        sfx.extend_from_slice(b"rest of the archive");
        assert_eq!(archive_start(&mut &sfx[..]).unwrap(), Some(301_056));
        assert_eq!(archive_start(&mut &SIGNATURE[..]).unwrap(), Some(0));
        // RAR 4's signature is not RAR5's.
        assert_eq!(archive_start(&mut &b"Rar!\x1a\x07\x00 old"[..]).unwrap(), None);
        let mut far = vec![0u8; SFX_LIMIT as usize + 1];
        far.extend_from_slice(SIGNATURE);
        assert_eq!(archive_start(&mut &far[..]).unwrap(), None, "past any self-extractor");
    }

    /// SE's real download: `CRYSTAL_INSTALLER_VOLUMES` is the folder holding
    /// FFXIFullSetup_US.part1.exe to .part5.rar. Unpacks the FFXI package (MSI and cabinets,
    /// 7.3 GB) below `CRYSTAL_INSTALLER_UNPACK` and checks it with `installer_files`.
    #[test]
    #[ignore = "unpacks SE's installer (7.7 GB in, 7.3 GB out): set CRYSTAL_INSTALLER_VOLUMES and CRYSTAL_INSTALLER_UNPACK"]
    fn the_official_volumes_unpack_to_the_ffxi_package() {
        let dir = PathBuf::from(std::env::var_os("CRYSTAL_INSTALLER_VOLUMES").expect("set CRYSTAL_INSTALLER_VOLUMES"));
        let dest = PathBuf::from(std::env::var_os("CRYSTAL_INSTALLER_UNPACK").expect("set CRYSTAL_INSTALLER_UNPACK"));
        let volumes: Vec<PathBuf> = ["part1.exe", "part2.rar", "part3.rar", "part4.rar", "part5.rar"].iter()
            .map(|part| dir.join(format!("FFXIFullSetup_US.{part}"))).collect();
        let started = std::time::Instant::now();
        let files = extract(&volumes, &dest, |name| name.starts_with("FFXIFullSetup_US/FINAL_FANTASY_XI/"),
            &Operation::new(), |_| {}).unwrap();
        eprintln!("{} files in {:?}", files.len(), started.elapsed());
        assert_eq!(files.len(), 8, "the MSI and seven cabinets: {files:?}");
        let msi = dest.join("FFXIFullSetup_US").join("FINAL_FANTASY_XI").join(crate::installer_files::MSI_NAME);
        let baseline = crate::installer_baseline::load().unwrap();
        assert_eq!(crate::installer_files::entries(&msi).unwrap().len(), baseline.count());
    }
}
