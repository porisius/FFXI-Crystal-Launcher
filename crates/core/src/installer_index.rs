//! Every file Square Enix's 2019 US installer puts in the FFXI folder, read from the installer
//! itself (`installer_files::signatures`): its path in the installer's letter case, and its
//! signature as the client file mirror names it (`FileSig`) with the full MD5. About 14,000 of
//! these never appear in SE's patch list, so a mirror holding them (uploaded by "Every file")
//! can fill a game folder with no installer download at all.

use crate::installer_baseline;
use crate::manifest::FileSig;
use std::io::Read;
use std::sync::OnceLock;

/// One installer file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallerFile {
    /// Below the FFXI folder, `/`-separated, in the installer's letter case (`ROM/0/0.DAT`).
    pub path: String,
    pub sig: FileSig,
    pub md5: [u8; 16],
}

/// The installer's files, sorted by path.
pub fn load() -> Result<&'static [InstallerFile], String> {
    static INDEX: OnceLock<Result<Vec<InstallerFile>, String>> = OnceLock::new();
    INDEX.get_or_init(|| parse(include_bytes!("fixtures/ffxi-us-2019-installer.tsv.gz")))
        .as_deref().map_err(Clone::clone)
}

fn parse(compressed: &[u8]) -> Result<Vec<InstallerFile>, String> {
    let invalid = |what: &str| format!("Invalid embedded installer index ({what})");
    let mut text = String::new();
    flate2::read::GzDecoder::new(compressed).take(16 * 1024 * 1024)
        .read_to_string(&mut text).map_err(|e| format!("Installer index: {e}"))?;
    let mut files = Vec::with_capacity(61_349);
    for line in text.lines().filter(|line| !line.starts_with('#') && !line.is_empty()) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [path, len, sum, md5] = fields[..] else { return Err(invalid("fields")) };
        if path.is_empty() || path.contains(['\\', ':']) || path.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
            return Err(invalid("path"));
        }
        if md5.len() != 32 { return Err(invalid("digest")); }
        let mut digest = [0u8; 16];
        for (byte, pair) in digest.iter_mut().zip(md5.as_bytes().chunks(2)) {
            *byte = std::str::from_utf8(pair).ok().and_then(|pair| u8::from_str_radix(pair, 16).ok()).ok_or_else(|| invalid("digest"))?;
        }
        let sig = FileSig {
            len: len.parse().map_err(|_| invalid("length"))?,
            byte_sum: sum.parse().map_err(|_| invalid("byte sum"))?,
            md5_word: i32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]),
        };
        files.push(InstallerFile { path: path.to_owned(), sig, md5: digest });
    }
    if files.len() != installer_baseline::load()?.count() { return Err(invalid("count")); }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn the_index_is_pinned_and_agrees_with_the_installer_list() {
        let bytes = include_bytes!("fixtures/ffxi-us-2019-installer.tsv.gz");
        assert_eq!(format!("{:x}", Sha256::digest(bytes)),
            "5f107b3108a8f7be1c3a00027f9e56c4c5f1a98bca4ac1d1101fcaf9e689e743");
        let files = load().unwrap();
        let baseline = installer_baseline::load().unwrap();
        assert_eq!(files.len(), baseline.count());
        for file in files {
            assert!(baseline.matches(&file.path, file.sig.len, file.md5), "{}", file.path);
        }
        let main = files.iter().find(|file| file.path == "FFXiMain.dll").unwrap();
        // The signature the updater's own tests know for the installer's FFXiMain.dll.
        assert_eq!(main.sig, FileSig { len: 2_869_840, byte_sum: 29_617_305, md5_word: -361_925_474 });
        assert!(files.iter().any(|file| file.path.starts_with("ROM/")) && files.iter().any(|file| file.path.starts_with("sound/")),
            "paths keep the installer's letter case");
        assert_eq!(files.iter().map(|file| file.sig.len).sum::<u64>(), baseline.total_len());
    }
}
