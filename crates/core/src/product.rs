//! The two products SE's patch service knows (FINAL FANTASY XI and the PlayOnline Viewer) and
//! what identifies each: patch host and port, POLP tags, registry title, record key and the
//! version-stamp rule.

use crate::i18n::t;
use crate::manifest::{self, FileHistory, Manifest};
use crate::polp;

/// FFXI's patch host, as stock looks it up.
pub const GAME_PATCH_HOST: &str = "pc001W2U.pol.com";
/// The PlayOnline Viewer's patch host.
pub const VIEWER_PATCH_HOST: &str = "pt008.pol.com";

/// The two products the patch service knows, and everything that identifies one: its patch
/// host and port (`53000 + product number`), its POLP tags, its registry title and record key,
/// and its version-stamp rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Product { Ffxi, Viewer }
impl Product {
    pub fn label(self) -> &'static str {
        match self { Self::Ffxi => t("FINAL FANTASY XI"), Self::Viewer => t("PlayOnline") }
    }
    /// The patch host stock looks up (`GAME_PATCH_HOST`, `VIEWER_PATCH_HOST`).
    pub fn host(self) -> &'static str {
        match self { Self::Ffxi => GAME_PATCH_HOST, Self::Viewer => VIEWER_PATCH_HOST }
    }
    /// W20 :53001, W2U :54000 (53000 + the product number).
    pub fn port(self) -> u16 { 53000 + self.number() as u16 }
    /// "host:port" (a test keeps it equal to `host()` and `port()`).
    pub fn server(self) -> &'static str {
        match self { Self::Ffxi => "pc001W2U.pol.com:53001", Self::Viewer => "pt008.pol.com:54000" }
    }
    /// The product id: the registry `Interface` value name and the POLP title tag.
    pub fn title(self) -> &'static str {
        match self { Self::Ffxi => "0001", Self::Viewer => "1000" }
    }
    /// The product number (1 FFXI, 1000 the Viewer): the port offset and the record-key addend.
    pub fn number(self) -> u64 {
        match self { Self::Ffxi => 1, Self::Viewer => 1000 }
    }
    pub fn tags(self) -> polp::Tags {
        polp::Tags { platform: match self { Self::Ffxi => *b"W20\0", Self::Viewer => *b"W2U\0" },
            title: match self { Self::Ffxi => *b"0001", Self::Viewer => *b"1000" } }
    }
    /// The stock 88-byte version frame carrying `installed` (empty only for a fresh install).
    pub fn request(self, installed: &str) -> Vec<u8> {
        polp::version(&self.tags(), installed.as_bytes())
    }
    /// A version stamp of this product: FFXI `30260904_1` (8 digits starting 3, decimal
    /// revision), the Viewer `20110829_E` (8 digits starting 2, up to 16 letters or digits).
    pub fn valid_stamp(self, version: &str) -> bool {
        version.split_once('_').is_some_and(|(date, revision)| {
            date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) && !revision.is_empty()
                && match self {
                    Self::Ffxi => date.starts_with('3') && revision.bytes().all(|b| b.is_ascii_digit()),
                    Self::Viewer => date.starts_with('2') && revision.len() <= 16 && revision.bytes().all(|b| b.is_ascii_alphanumeric()),
                }
        })
    }
    /// The newest stamp in `manifest` (validated: every stamp is this product's).
    pub fn latest_stamp(self, manifest: &Manifest) -> Option<&str> {
        manifest.files.iter().flat_map(|h| &h.versions).map(|v| v.stamp.as_str()).max_by_key(|s| self.stamp_order(s))
    }
    /// A stamp's place in time (date, then revision), `None` when it is not this product's.
    /// Viewer revisions are hexadecimal digits in the live manifest.
    pub fn stamp_order(self, stamp: &str) -> Option<(u64, u64)> {
        if !self.valid_stamp(stamp) { return None; }
        let (date, revision) = stamp.split_once('_')?;
        let radix = match self { Self::Ffxi => 10, Self::Viewer => 16 };
        Some((date.parse().ok()?, u64::from_str_radix(revision, radix).ok()?))
    }
    /// Whether an update from `installed` changes `history`: its current version is newer
    /// than the installed one. Without an installed version every file counts as changed.
    pub fn changed_since(self, installed: Option<&str>, history: &FileHistory) -> bool {
        match installed.and_then(|version| self.stamp_order(version)) {
            Some(base) => self.stamp_order(&history.current().stamp).is_none_or(|stamp| stamp > base),
            None => true,
        }
    }
    pub fn parse_manifest(self, text: &str) -> Result<Manifest, String> {
        match self { Self::Ffxi => manifest::parse(text), Self::Viewer => manifest::parse_viewer(text) }
    }
}

