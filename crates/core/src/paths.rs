//! Path forms: Windows' extended (`\\?\`) prefix and comparing two folders.

use std::path::{Path, PathBuf};

/// `\\?\C:\a` -> `C:\a`, `\\?\UNC\srv\share` -> `\\srv\share`; anything else unchanged.
/// Paths that only work in verbatim form (over MAX_PATH, trailing dots) stay verbatim.
pub fn plain_windows_path(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            rest.to_owned()
        } else {
            return path.to_path_buf();
        }
    } else {
        return path.to_path_buf();
    };
    if plain.len() >= 260
        || plain
            .split('\\')
            .any(|c| c == "." || c == ".." || c.ends_with('.') || c.ends_with(' '))
    {
        return path.to_path_buf();
    }
    PathBuf::from(plain)
}

/// The same game folder: on Windows as Windows compares paths (plain form, any case, no
/// trailing separator); elsewhere exactly, apart from a trailing separator.
pub fn same_folder(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    let plain = |path: &Path| plain_windows_path(path).to_string_lossy().trim_end_matches(['\\', '/']).to_ascii_lowercase();
    #[cfg(not(windows))]
    let plain = |path: &Path| path.to_string_lossy().trim_end_matches('/').to_owned();
    plain(a) == plain(b)
}
