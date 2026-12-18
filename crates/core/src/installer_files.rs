//! The FINAL FANTASY XI files inside Square Enix's official Windows installer, read without
//! running it (on Linux the setup can't run). `FINAL_FANTASY_XI.msi` says where each file goes,
//! in the installer's own letter case (`ROM/0/0.DAT`), and which `data*.cab` beside it holds the
//! bytes, under the file's MSI key. Every file is checked against the embedded installer list
//! (`installer_baseline`: path, length, full MD5) before it is put in place; nothing else in the
//! package (PlayOnline, DirectX, registry entries) is touched.

use crate::installer_baseline;
use crate::manifest::{FileSig, Signature};
use crate::operation::Operation;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

/// The FFXI package in SE's installer folder (`FFXIFullSetup_US/FINAL_FANTASY_XI/`), beside its
/// cabinets.
pub const MSI_NAME: &str = "FINAL_FANTASY_XI.msi";

/// One file the installer puts in the FFXI folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Below the FFXI folder, `/`-separated, in the installer's letter case.
    pub path: String,
    /// The cabinet that holds it (`data1.cab`), beside the MSI.
    pub cabinet: String,
    /// Its name in that cabinet: the MSI's File key.
    pub key: String,
    pub len: u64,
}

/// What `unpack` did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Unpacked {
    /// Files written from the cabinets.
    pub written: usize,
    /// Files already in place with the installer's bytes (an earlier, interrupted run).
    pub kept: usize,
    /// Bytes written.
    pub bytes: u64,
}

/// Where the FFXI package puts each of its files: those below the folder that holds
/// `FFXiMain.dll`, which is the FFXI folder.
pub fn entries(msi: &Path) -> Result<Vec<Entry>, String> {
    entries_from(File::open(msi).map_err(|e| format!("{}: {e}", msi.display()))?)
}

fn entries_from<R: Read + Seek>(msi: R) -> Result<Vec<Entry>, String> {
    let failure = |e: io::Error| format!("Installer package: {e}");
    let mut package = msi::Package::open(msi).map_err(failure)?;
    let mut table = |name: &str| -> Result<Vec<msi::Row>, String> {
        Ok(package.select_rows(msi::Select::table(name)).map_err(failure)?.collect())
    };
    let directories = table("Directory")?;
    let components = table("Component")?;
    let files = table("File")?;
    let media = table("Media")?;

    // Directory -> (parent, its own folder name; none for "." and for the root).
    let mut folders: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    for row in &directories {
        let key = text(row, "Directory")?;
        let parent = row["Directory_Parent"].as_str().filter(|parent| *parent != key).map(str::to_owned);
        // DefaultDir is `[target:]source`, each `short|long`; the target is where it installs.
        let default = text(row, "DefaultDir")?;
        let name = long_name(default.split(':').next().unwrap_or(&default));
        let name = (parent.is_some() && name != ".").then(|| name.to_owned());
        folders.insert(key, (parent, name));
    }
    let mut component_folder = HashMap::new();
    for row in &components {
        component_folder.insert(text(row, "Component")?, text(row, "Directory_")?);
    }
    // (last sequence, cabinet), in disk order: a file is on the first disk that reaches its
    // sequence number.
    let mut disks = Vec::new();
    for row in &media {
        let Some(cabinet) = row["Cabinet"].as_str().filter(|cabinet| !cabinet.is_empty()) else { continue };
        if cabinet.starts_with('#') {
            return Err(format!("Installer package: embedded cabinet {cabinet} is not supported"));
        }
        disks.push((number(row, "LastSequence")?, cabinet.to_owned()));
    }
    disks.sort();

    let mut placed = Vec::with_capacity(files.len());
    for row in &files {
        let component = text(row, "Component_")?;
        let folder = component_folder.get(&component)
            .ok_or_else(|| format!("Installer package: unknown component {component}"))?;
        let sequence = number(row, "Sequence")?;
        let cabinet = disks.iter().find(|(last, _)| *last >= sequence).map(|(_, cabinet)| cabinet.clone())
            .ok_or_else(|| format!("Installer package: no cabinet holds file {sequence}"))?;
        let size = number(row, "FileSize")?;
        let mut path = folder_path(&folders, folder)?;
        path.push(long_name(&text(row, "FileName")?).to_owned());
        placed.push((path, Entry { path: String::new(), cabinet, key: text(row, "File")?, len: size as u64 }));
    }
    let root = placed.iter()
        .find(|(path, _)| path.last().is_some_and(|name| name.eq_ignore_ascii_case("FFXiMain.dll")))
        .map(|(path, _)| path[..path.len() - 1].to_vec())
        .ok_or("Installer package: FFXiMain.dll is not in it")?;
    let mut entries: Vec<Entry> = placed.into_iter()
        .filter(|(path, _)| path.len() > root.len() && path.starts_with(&root))
        .map(|(path, entry)| Entry { path: path[root.len()..].join("/"), ..entry })
        .collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn text(row: &msi::Row, column: &str) -> Result<String, String> {
    row[column].as_str().map(str::to_owned).ok_or_else(|| format!("Installer package: no {column}"))
}

fn number(row: &msi::Row, column: &str) -> Result<i64, String> {
    row[column].as_int().map(i64::from).ok_or_else(|| format!("Installer package: no {column}"))
}

/// The long name in an MSI name (`short|long`, or one name for both).
fn long_name(name: &str) -> &str {
    name.rsplit('|').next().unwrap_or(name)
}

/// A directory's folder names from the root down.
fn folder_path(folders: &HashMap<String, (Option<String>, Option<String>)>, key: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut at = key;
    for _ in 0..64 {
        let (parent, name) = folders.get(at).ok_or_else(|| format!("Installer package: unknown directory {at}"))?;
        if let Some(name) = name { names.push(name.clone()); }
        match parent {
            Some(parent) => at = parent,
            None => { names.reverse(); return Ok(names); }
        }
    }
    Err("Installer package: its directories loop".into())
}

/// Puts every FFXI file of the installer whose MSI is `msi` into `dest` (the FFXI folder).
/// Each is written beside its place and renamed in only once its length and MD5 match the
/// installer list; one already there with those bytes is kept. `progress` gets each file's
/// length as it is done. A package that isn't the installer Crystal knows is refused before
/// anything is written.
pub fn unpack(msi: &Path, dest: &Path, op: &Operation, progress: impl FnMut(u64)) -> Result<Unpacked, String> {
    let baseline = installer_baseline::load()?;
    let entries = entries(msi)?;
    if entries.len() != baseline.count() || entries.iter().any(|entry| baseline.len_of(&entry.path) != Some(entry.len)) {
        return Err(format!("{} is not the FINAL FANTASY XI installer Crystal knows", msi.display()));
    }
    let dir = msi.parent().unwrap_or(Path::new("."));
    unpack_entries(dir, &entries, dest, op, &|path, len, md5| baseline.matches(path, len, md5), progress)
}

/// `unpack` with the list to check against as a seam for tests.
fn unpack_entries(dir: &Path, entries: &[Entry], dest: &Path, op: &Operation,
    known: &dyn Fn(&str, u64, [u8; 16]) -> bool, mut progress: impl FnMut(u64)) -> Result<Unpacked, String> {
    // Both steps below count and report progress.
    let report = std::cell::RefCell::new(Unpacked::default());
    let progress = std::cell::RefCell::new(&mut progress);
    let mut buffer = vec![0u8; 1 << 20];
    for_each_file(dir, entries, op,
        |entry| {
            let kept = already(&dest.join(native(&entry.path)), entry, known);
            if kept { report.borrow_mut().kept += 1; (**progress.borrow_mut())(entry.len); }
            kept
        },
        |entry, reader| {
            write_verified(reader, &dest.join(native(&entry.path)), entry, known, &mut buffer)?;
            let mut report = report.borrow_mut();
            report.written += 1;
            report.bytes += entry.len;
            (**progress.borrow_mut())(entry.len);
            Ok(())
        })?;
    Ok(report.into_inner())
}

/// Reads each entry's bytes from its cabinet, decoding every compressed stream (a cabinet
/// "folder") once, front to back, unless `skip` says the file is already done. SE packed one
/// cabinet with 5,029 files in a single 930 MB stream: reading file by file, each from the
/// stream's start, would decode it thousands of times. Every entry must be found.
fn for_each_file(dir: &Path, entries: &[Entry], op: &Operation, mut skip: impl FnMut(&Entry) -> bool,
    mut visit: impl FnMut(&Entry, &mut dyn Read) -> Result<(), String>) -> Result<(), String> {
    let mut by_cabinet: BTreeMap<&str, HashMap<&str, &Entry>> = BTreeMap::new();
    for entry in entries {
        by_cabinet.entry(entry.cabinet.as_str()).or_default().insert(entry.key.as_str(), entry);
    }
    let mut found = 0;
    for (cabinet, wanted) in by_cabinet {
        let path = dir.join(cabinet);
        let failure = |e: io::Error| format!("{}: {e}", path.display());
        let mut file = io::BufReader::with_capacity(1 << 20, File::open(&path).map_err(failure)?);
        let layout = cabinet::Layout::read(&mut file).map_err(failure)?;
        for (index, folder) in layout.folders.iter().enumerate() {
            let mut files: Vec<&cabinet::File> = layout.files.iter().filter(|file| file.folder == index).collect();
            files.sort_by_key(|file| file.offset);
            // Nothing wanted from this stream: no need to decode it.
            if !files.iter().any(|file| wanted.contains_key(file.name.as_str())) { continue; }
            let mut stream = cabinet::FolderReader::new(&mut file, folder).map_err(failure)?.reserve(layout.data_reserve);
            // A cabinet stores identical files once and lists each name at the same bytes
            // (SE's do, 3,289 times, none over 6 MB): such names are served from one read.
            for group in files.chunk_by(|a, b| (a.offset, a.len) == (b.offset, b.len)) {
                op.check_cancelled()?;
                let mut todo = Vec::new();
                for cab_file in group {
                    let Some(&entry) = wanted.get(cab_file.name.as_str()) else { continue };
                    found += 1;
                    if !skip(entry) { todo.push(entry); }
                }
                if todo.is_empty() { continue; }
                let (offset, len) = (group[0].offset, u64::from(group[0].len));
                stream.skip_to(offset).map_err(failure)?;
                let early = || format!("{}: {} ends early", path.display(), group[0].name);
                if let [entry] = todo[..] {
                    let mut reader = (&mut stream).take(len);
                    visit(entry, &mut reader)?;
                    if reader.limit() != 0 { return Err(early()); }
                } else {
                    let mut bytes = Vec::with_capacity(len as usize);
                    (&mut stream).take(len).read_to_end(&mut bytes).map_err(failure)?;
                    if bytes.len() as u64 != len { return Err(early()); }
                    for entry in todo { visit(entry, &mut &bytes[..])?; }
                }
            }
        }
    }
    if found != entries.len() {
        return Err(format!("The installer's cabinets hold {found} of its {} files", entries.len()));
    }
    Ok(())
}

/// Microsoft cabinets as SE's installer has them: one cabinet per file (no spanning), each
/// folder stored or MSZIP-compressed.
mod cabinet {
    use std::io::{self, Read, Seek, SeekFrom};

    pub struct Folder {
        start: u32,
        blocks: u16,
        compression: u16,
    }

    pub struct File {
        pub name: String,
        pub len: u32,
        pub offset: u32,
        pub folder: usize,
    }

    pub struct Layout {
        pub folders: Vec<Folder>,
        pub files: Vec<File>,
        /// Bytes reserved in each data block's header.
        pub data_reserve: u8,
    }

    fn invalid(what: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, format!("not a cabinet SE's installer uses ({what})"))
    }

    fn u8_(r: &mut impl Read) -> io::Result<u8> { let mut b = [0; 1]; r.read_exact(&mut b)?; Ok(b[0]) }
    fn u16_(r: &mut impl Read) -> io::Result<u16> { let mut b = [0; 2]; r.read_exact(&mut b)?; Ok(u16::from_le_bytes(b)) }
    fn u32_(r: &mut impl Read) -> io::Result<u32> { let mut b = [0; 4]; r.read_exact(&mut b)?; Ok(u32::from_le_bytes(b)) }
    fn name(r: &mut impl Read) -> io::Result<Vec<u8>> {
        let mut name = Vec::new();
        loop {
            match u8_(r)? { 0 => return Ok(name), byte if name.len() < 1024 => name.push(byte), _ => return Err(invalid("name")) }
        }
    }

    impl Layout {
        pub fn read<R: Read + Seek>(r: &mut R) -> io::Result<Layout> {
            r.seek(SeekFrom::Start(0))?;
            let mut signature = [0; 4];
            r.read_exact(&mut signature)?;
            if &signature != b"MSCF" { return Err(invalid("signature")); }
            let _reserved = u32_(r)?;
            let _size = u32_(r)?;
            let _reserved = u32_(r)?;
            let files_at = u32_(r)?;
            let _reserved = u32_(r)?;
            let (_minor, _major) = (u8_(r)?, u8_(r)?);
            let folder_count = u16_(r)?;
            let file_count = u16_(r)?;
            let flags = u16_(r)?;
            let (_set, _index) = (u16_(r)?, u16_(r)?);
            if flags & 0x3 != 0 { return Err(invalid("spans cabinets")); }
            let (mut folder_reserve, mut data_reserve) = (0, 0);
            if flags & 0x4 != 0 {
                let header_reserve = u16_(r)?;
                folder_reserve = u8_(r)?;
                data_reserve = u8_(r)?;
                r.seek(SeekFrom::Current(i64::from(header_reserve)))?;
            }
            let mut folders = Vec::with_capacity(folder_count.into());
            for _ in 0..folder_count {
                let folder = Folder { start: u32_(r)?, blocks: u16_(r)?, compression: u16_(r)? };
                if !matches!(folder.compression & 0xf, 0 | 1) { return Err(invalid("compression")); }
                r.seek(SeekFrom::Current(i64::from(folder_reserve)))?;
                folders.push(folder);
            }
            r.seek(SeekFrom::Start(files_at.into()))?;
            let mut files = Vec::with_capacity(file_count.into());
            for _ in 0..file_count {
                let len = u32_(r)?;
                let offset = u32_(r)?;
                let folder = usize::from(u16_(r)?);
                let (_date, _time, _attributes) = (u16_(r)?, u16_(r)?, u16_(r)?);
                let name = String::from_utf8_lossy(&name(r)?).into_owned();
                if folder >= folders.len() { return Err(invalid("file outside its folders")); }
                files.push(File { name, len, offset, folder });
            }
            Ok(Layout { folders, files, data_reserve })
        }
    }

    /// One folder's uncompressed bytes, front to back.
    pub struct FolderReader<'a, R> {
        r: &'a mut R,
        data_reserve: u8,
        compressed: bool,
        blocks_left: u16,
        inflate: flate2::Decompress,
        /// The block just decoded, and how much of it has been read.
        block: Vec<u8>,
        at: usize,
        /// The last 32 KB decoded: an MSZIP block may refer back into it.
        history: Vec<u8>,
        /// Uncompressed bytes passed so far.
        position: u64,
        input: Vec<u8>,
    }

    impl<'a, R: Read + Seek> FolderReader<'a, R> {
        pub fn new(r: &'a mut R, folder: &Folder) -> io::Result<Self> {
            r.seek(SeekFrom::Start(folder.start.into()))?;
            Ok(FolderReader {
                r,
                data_reserve: 0,
                compressed: folder.compression & 0xf == 1,
                blocks_left: folder.blocks,
                inflate: flate2::Decompress::new(false),
                block: Vec::with_capacity(32 * 1024),
                at: 0,
                history: Vec::with_capacity(32 * 1024),
                position: 0,
                input: Vec::with_capacity(32 * 1024 + 12),
            })
        }

        /// Uses the cabinet's per-block reserve (from its header).
        pub fn reserve(mut self, data_reserve: u8) -> Self { self.data_reserve = data_reserve; self }

        /// Decodes the next block; false at the folder's end.
        fn next_block(&mut self) -> io::Result<bool> {
            if self.blocks_left == 0 { return Ok(false); }
            self.blocks_left -= 1;
            let _checksum = u32_(self.r)?;
            let packed = usize::from(u16_(self.r)?);
            let unpacked = usize::from(u16_(self.r)?);
            if self.data_reserve > 0 { self.r.seek(SeekFrom::Current(i64::from(self.data_reserve)))?; }
            self.input.resize(packed, 0);
            self.r.read_exact(&mut self.input)?;
            self.block.clear();
            self.at = 0;
            if !self.compressed {
                if packed != unpacked { return Err(invalid("stored block size")); }
                self.block.extend_from_slice(&self.input);
            } else {
                if packed < 2 || &self.input[..2] != b"CK" { return Err(invalid("MSZIP block")); }
                // Each block is its own deflate stream that may refer back into the 32 KB
                // before it.
                self.inflate.reset(false);
                if !self.history.is_empty() {
                    self.inflate.set_dictionary(&self.history).map_err(|_| invalid("MSZIP history"))?;
                }
                self.block.reserve(unpacked);
                let before = self.inflate.total_in();
                self.inflate.decompress_vec(&self.input[2..], &mut self.block, flate2::FlushDecompress::Finish)
                    .map_err(|_| invalid("MSZIP data"))?;
                let used = (self.inflate.total_in() - before) as usize;
                if self.block.len() != unpacked || used != packed - 2 { return Err(invalid("MSZIP block size")); }
            }
            // Keep the last 32 KB of output.
            let keep = 32 * 1024;
            if self.block.len() >= keep {
                self.history.clear();
                self.history.extend_from_slice(&self.block[self.block.len() - keep..]);
            } else {
                self.history.extend_from_slice(&self.block);
                let excess = self.history.len().saturating_sub(keep);
                self.history.drain(..excess);
            }
            Ok(true)
        }

        /// Reads (and drops) up to `offset`, where the next file starts.
        pub fn skip_to(&mut self, offset: u32) -> io::Result<()> {
            let offset = u64::from(offset);
            if offset < self.position { return Err(invalid("files overlap")); }
            let mut sink = [0u8; 64 * 1024];
            while self.position < offset {
                let want = ((offset - self.position) as usize).min(sink.len());
                let n = self.read(&mut sink[..want])?;
                if n == 0 { return Err(invalid("file past its folder's end")); }
            }
            Ok(())
        }
    }

    impl<R: Read + Seek> Read for FolderReader<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            while self.at == self.block.len() {
                if !self.next_block()? { return Ok(0); }
            }
            let n = buf.len().min(self.block.len() - self.at);
            buf[..n].copy_from_slice(&self.block[self.at..self.at + n]);
            self.at += n;
            self.position += n as u64;
            Ok(n)
        }
    }
}

fn native(path: &str) -> PathBuf {
    path.split('/').collect()
}

/// `target` already has the installer's bytes for `entry`.
fn already(target: &Path, entry: &Entry, known: &dyn Fn(&str, u64, [u8; 16]) -> bool) -> bool {
    if fs::metadata(target).map(|meta| meta.len()).ok() != Some(entry.len) { return false; }
    let Ok(mut file) = File::open(target) else { return false };
    let mut signature = Signature::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => signature.append(&buffer[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    let (sig, md5) = signature.finish_with_md5();
    known(&entry.path, sig.len, md5)
}

fn write_verified(reader: &mut dyn Read, target: &Path, entry: &Entry,
    known: &dyn Fn(&str, u64, [u8; 16]) -> bool, buffer: &mut [u8]) -> Result<(), String> {
    let failure = |e: io::Error| format!("{}: {e}", target.display());
    if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(failure)?; }
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".crystal-part");
    let part = target.with_file_name(name);
    let written = (|| {
        let mut out = File::create(&part)?;
        let mut signature = Signature::new();
        loop {
            let n = match reader.read(buffer) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 { break; }
            signature.append(&buffer[..n]);
            out.write_all(&buffer[..n])?;
        }
        Ok::<_, io::Error>(signature.finish_with_md5())
    })();
    let (sig, md5) = match written {
        Ok(done) => done,
        Err(e) => { let _ = fs::remove_file(&part); return Err(failure(e)); }
    };
    if !known(&entry.path, sig.len, md5) {
        let _ = fs::remove_file(&part);
        return Err(format!("{} in {} does not match the installer list", entry.path, entry.cabinet));
    }
    crate::sys::replace(&part, target).map_err(failure)
}

/// Each installer file's signature as the mirror names it (`FileSig`) and its full MD5, read
/// from the cabinets without writing anything: what a mirror index of the installer's files is
/// made from.
pub fn signatures(msi: &Path, op: &Operation) -> Result<Vec<(Entry, FileSig, [u8; 16])>, String> {
    let entries = entries(msi)?;
    let dir = msi.parent().unwrap_or(Path::new("."));
    let mut out = Vec::with_capacity(entries.len());
    let mut buffer = vec![0u8; 1 << 20];
    for_each_file(dir, &entries, op, |_| false, |entry, reader| {
        let mut signature = Signature::new();
        loop {
            let n = reader.read(&mut buffer).map_err(|e| format!("{}: {e}", entry.path))?;
            if n == 0 { break; }
            signature.append(&buffer[..n]);
        }
        let (sig, md5) = signature.finish_with_md5();
        out.push((entry.clone(), sig, md5));
        Ok(())
    })?;
    out.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use msi::{Column, Insert, Value};

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crystal-installer-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cabinet(path: &Path, files: &[(&str, &[u8])]) {
        let mut builder = cab::CabinetBuilder::new();
        {
            let folder = builder.add_folder(cab::CompressionType::MsZip);
            for (name, _) in files { folder.add_file(*name); }
        }
        let mut writer = builder.build(File::create(path).unwrap()).unwrap();
        while let Some(mut file) = writer.next_file().unwrap() {
            let name = file.file_name().to_owned();
            let bytes = files.iter().find(|(key, _)| *key == name).unwrap().1;
            file.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    const MAIN: &[u8] = b"FFXiMain.dll bytes";
    const DAT: &[u8] = b"ROM/0/0.DAT bytes, a little longer";
    const VIEWER: &[u8] = b"a PlayOnline file";

    /// A small package laid out like SE's: FFXI below SquareEnix, one folder with a
    /// `target:source` name, a file outside the FFXI folder, and two cabinets.
    fn package(dir: &Path) -> PathBuf {
        let path = dir.join(MSI_NAME);
        // The package reads back what it writes: open the file for both.
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        let mut package = msi::Package::create(msi::PackageType::Installer, file).unwrap();
        package.create_table("Directory", vec![
            Column::build("Directory").primary_key().id_string(72),
            Column::build("Directory_Parent").nullable().id_string(72),
            Column::build("DefaultDir").text_string(255),
        ]).unwrap();
        package.create_table("Component", vec![
            Column::build("Component").primary_key().id_string(72),
            Column::build("Directory_").id_string(72),
        ]).unwrap();
        package.create_table("File", vec![
            Column::build("File").primary_key().id_string(72),
            Column::build("Component_").id_string(72),
            Column::build("FileName").text_string(255),
            Column::build("FileSize").int32(),
            Column::build("Sequence").int16(),
        ]).unwrap();
        package.create_table("Media", vec![
            Column::build("DiskId").primary_key().int16(),
            Column::build("LastSequence").int16(),
            Column::build("Cabinet").nullable().text_string(255),
        ]).unwrap();
        let s = |text: &str| Value::from(text);
        package.insert_rows(Insert::into("Directory").rows(vec![
            vec![s("TARGETDIR"), Value::Null, s("SourceDir")],
            vec![s("ProgramFilesFolder"), s("TARGETDIR"), s(".")],
            vec![s("SE"), s("ProgramFilesFolder"), s("SQUARE~1|SquareEnix")],
            vec![s("FFXI"), s("SE"), s("FINALF~1|FINAL FANTASY XI")],
            vec![s("ROM"), s("FFXI"), s("ROM:SRCROM")],
            vec![s("ROM0"), s("ROM"), s("0")],
            vec![s("POL"), s("SE"), s("PLAYON~1|PlayOnlineViewer")],
        ])).unwrap();
        package.insert_rows(Insert::into("Component").rows(vec![
            vec![s("Main"), s("FFXI")],
            vec![s("Rom0"), s("ROM0")],
            vec![s("Viewer"), s("POL")],
        ])).unwrap();
        package.insert_rows(Insert::into("File").rows(vec![
            vec![s("FFXi_Main"), s("Main"), s("FFXIMA~1.DLL|FFXiMain.dll"), Value::from(MAIN.len() as i32), Value::from(1i16)],
            vec![s("fil0001"), s("Rom0"), s("0.DAT"), Value::from(DAT.len() as i32), Value::from(2i16)],
            vec![s("fil0002"), s("Viewer"), s("view.dat"), Value::from(VIEWER.len() as i32), Value::from(3i16)],
        ])).unwrap();
        package.insert_rows(Insert::into("Media").rows(vec![
            vec![Value::from(1i16), Value::from(1i16), s("data1.cab")],
            vec![Value::from(2i16), Value::from(3i16), s("data2.cab")],
        ])).unwrap();
        package.flush().unwrap();
        drop(package);
        cabinet(&dir.join("data1.cab"), &[("FFXi_Main", MAIN)]);
        cabinet(&dir.join("data2.cab"), &[("fil0001", DAT), ("fil0002", VIEWER)]);
        path
    }

    fn md5_of(bytes: &[u8]) -> [u8; 16] { md5::compute(bytes).0 }

    fn known(path: &str, len: u64, md5: [u8; 16]) -> bool {
        [("FFXiMain.dll", MAIN), ("ROM/0/0.DAT", DAT)].iter()
            .any(|(known, bytes)| *known == path && bytes.len() as u64 == len && md5_of(bytes) == md5)
    }

    #[test]
    fn the_package_places_ffxi_files_in_its_own_case_and_names_their_cabinets() {
        let dir = temp("entries");
        let msi = package(&dir);
        assert_eq!(entries(&msi).unwrap(), [
            Entry { path: "FFXiMain.dll".into(), cabinet: "data1.cab".into(), key: "FFXi_Main".into(), len: MAIN.len() as u64 },
            Entry { path: "ROM/0/0.DAT".into(), cabinet: "data2.cab".into(), key: "fil0001".into(), len: DAT.len() as u64 },
        ], "PlayOnline's file is outside the FFXI folder");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unpacking_writes_checked_files_keeps_finished_ones_and_refuses_unknown_bytes() {
        let dir = temp("unpack");
        let msi = package(&dir);
        let dest = dir.join("FINAL FANTASY XI");
        let list = entries(&msi).unwrap();
        let mut done = 0;
        let report = unpack_entries(&dir, &list, &dest, &Operation::new(), &known, |len| done += len).unwrap();
        assert_eq!(report, Unpacked { written: 2, kept: 0, bytes: (MAIN.len() + DAT.len()) as u64 });
        assert_eq!(done, report.bytes);
        assert_eq!(fs::read(dest.join("FFXiMain.dll")).unwrap(), MAIN);
        assert_eq!(fs::read(dest.join("ROM").join("0").join("0.DAT")).unwrap(), DAT);

        // An interrupted run picks up where it was: finished files are only checked.
        fs::remove_file(dest.join("ROM").join("0").join("0.DAT")).unwrap();
        let report = unpack_entries(&dir, &list, &dest, &Operation::new(), &known, |_| {}).unwrap();
        assert_eq!((report.written, report.kept), (1, 1));

        // Bytes the list doesn't know are never put in place.
        let fresh = dir.join("other");
        let error = unpack_entries(&dir, &list, &fresh, &Operation::new(), &|_, _, _| false, |_| {}).unwrap_err();
        assert!(error.contains("does not match the installer list"), "{error}");
        let leftovers: Vec<_> = walk(&fresh);
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // A cancel stops before the next file.
        let op = Operation::new();
        op.cancel();
        assert!(unpack_entries(&dir, &list, &dir.join("cancelled"), &op, &known, |_| {}).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn signatures_read_every_file_without_writing() {
        let dir = temp("signatures");
        let msi = package(&dir);
        let signed = signatures(&msi, &Operation::new()).unwrap();
        assert_eq!(signed.iter().map(|(entry, sig, md5)| (entry.path.as_str(), *sig, *md5)).collect::<Vec<_>>(), [
            ("FFXiMain.dll", FileSig::of(MAIN), md5_of(MAIN)),
            ("ROM/0/0.DAT", FileSig::of(DAT), md5_of(DAT)),
        ]);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Files spread over many MSZIP blocks, whose matches reach back into the block before:
    /// read through one stream, each file comes out whole, including after a skipped one.
    #[test]
    fn a_multi_block_stream_decodes_once_across_block_boundaries() {
        let dir = temp("blocks");
        // Pseudo-random lines repeated with changes: deflate finds matches up to 32 KB back,
        // across every 32 KB block boundary.
        let mut state = 0x2545_f491u32;
        let mut text = |len: usize| -> Vec<u8> {
            let mut out = Vec::with_capacity(len);
            let mut lines: Vec<Vec<u8>> = Vec::new();
            while out.len() < len {
                state ^= state << 13; state ^= state >> 17; state ^= state << 5;
                if lines.len() < 64 || state % 3 == 0 {
                    let line: Vec<u8> = (0..(state % 90 + 10)).map(|i| b'a' + ((state >> (i % 24)) as u8 % 26)).collect();
                    lines.push(line);
                }
                let line = &lines[state as usize % lines.len()];
                out.extend_from_slice(line);
                out.push(b'\n');
            }
            out.truncate(len);
            out
        };
        let files: Vec<(String, Vec<u8>)> = [150_000, 70_001, 1, 0, 200_003].iter().enumerate()
            .map(|(i, len)| (format!("f{i}"), text(*len))).collect();
        let path = dir.join("big.cab");
        let refs: Vec<(&str, &[u8])> = files.iter().map(|(name, bytes)| (name.as_str(), bytes.as_slice())).collect();
        cabinet(&path, &refs);
        let entries: Vec<Entry> = files.iter().map(|(name, bytes)| Entry {
            path: format!("{name}.DAT"), cabinet: "big.cab".into(), key: name.clone(), len: bytes.len() as u64 }).collect();
        let mut seen = Vec::new();
        // The second file is skipped: the ones after it still decode right.
        for_each_file(&dir, &entries, &Operation::new(), |entry| entry.key == "f1", |entry, reader| {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            seen.push((entry.key.clone(), bytes));
            Ok(())
        }).unwrap();
        let expected: Vec<(String, Vec<u8>)> = files.into_iter().filter(|(name, _)| name != "f1").collect();
        assert_eq!(seen.len(), expected.len());
        for ((name, bytes), (want_name, want)) in seen.iter().zip(&expected) {
            assert_eq!(name, want_name);
            assert!(bytes == want, "{name}: {} bytes, wanted {}", bytes.len(), want.len());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let Ok(read) = fs::read_dir(dir) else { return Vec::new() };
        read.flatten().flat_map(|entry| {
            let path = entry.path();
            if path.is_dir() { walk(&path) } else { vec![path] }
        }).collect()
    }

    /// SE's real installer, unpacked into a game folder: `CRYSTAL_INSTALLER_MSI` as below,
    /// `CRYSTAL_INSTALLER_GAME` the FFXI folder to fill (14.4 GB). Run it twice: the second run
    /// only checks.
    #[test]
    #[ignore = "writes a 14.4 GB FFXI folder: set CRYSTAL_INSTALLER_MSI and CRYSTAL_INSTALLER_GAME"]
    fn the_official_installer_unpacks_into_a_game_folder() {
        let msi = PathBuf::from(std::env::var_os("CRYSTAL_INSTALLER_MSI").expect("set CRYSTAL_INSTALLER_MSI"));
        let game = PathBuf::from(std::env::var_os("CRYSTAL_INSTALLER_GAME").expect("set CRYSTAL_INSTALLER_GAME"));
        let started = std::time::Instant::now();
        let report = unpack(&msi, &game, &Operation::new(), |_| {}).unwrap();
        eprintln!("{report:?} in {:?}", started.elapsed());
        assert_eq!(report.written + report.kept, installer_baseline::load().unwrap().count());
        assert!(game.join("FFXiMain.dll").is_file() && game.join("ROM").is_dir(), "the layout XI on Anything looks for");
    }

    /// SE's real installer: `CRYSTAL_INSTALLER_MSI` is FINAL_FANTASY_XI.msi in an unpacked
    /// FFXIFullSetup_US (its data*.cab beside it). Checks that every file the package installs
    /// is in the installer list with that list's length and MD5, without writing a game folder.
    /// With `CRYSTAL_INSTALLER_INDEX`, writes each file's path (installer case), length, byte
    /// sum and MD5 there, tab-separated: the mirror's index of installer files.
    #[test]
    #[ignore = "reads SE's installer (7.3 GB of cabinets): set CRYSTAL_INSTALLER_MSI"]
    fn the_official_installer_matches_the_installer_list() {
        let msi = PathBuf::from(std::env::var_os("CRYSTAL_INSTALLER_MSI").expect("set CRYSTAL_INSTALLER_MSI"));
        let baseline = installer_baseline::load().unwrap();
        let started = std::time::Instant::now();
        let signed = signatures(&msi, &Operation::new()).unwrap();
        eprintln!("{} files in {:?}", signed.len(), started.elapsed());
        assert_eq!(signed.len(), baseline.count());
        for (entry, sig, md5) in &signed {
            assert!(baseline.matches(&entry.path, sig.len, *md5), "{entry:?}");
        }
        assert!(signed.iter().any(|(entry, _, _)| entry.path == "FFXiMain.dll"));
        if let Some(index) = std::env::var_os("CRYSTAL_INSTALLER_INDEX") {
            let mut text = String::from("# path\tlength\tbyte sum\tmd5 (FINAL_FANTASY_XI.msi, FFXIFullSetup_US 2019)\n");
            for (entry, sig, md5) in &signed {
                let hex: String = md5.iter().map(|byte| format!("{byte:02x}")).collect();
                text.push_str(&format!("{}\t{}\t{}\t{hex}\n", entry.path, sig.len, sig.byte_sum));
            }
            fs::write(index, text).unwrap();
        }
    }
}
