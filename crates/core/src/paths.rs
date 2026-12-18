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

/// `dir/name`, as Windows finds it: on Windows exactly that (its file system ignores letter
/// case); elsewhere, when `name` itself isn't in `dir`, the entry there whose name differs only
/// in ASCII letter case, if there is one.
pub fn existing_case(dir: &Path, name: &str) -> PathBuf {
    let exact = dir.join(name);
    if cfg!(windows) || std::fs::symlink_metadata(&exact).is_ok() { return exact; }
    let Ok(entries) = std::fs::read_dir(dir) else { return exact };
    entries.flatten().map(|entry| entry.file_name())
        .find(|found| found.to_str().is_some_and(|found| found.eq_ignore_ascii_case(name)))
        .map_or(exact, |found| dir.join(found))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_takes_the_spelling_on_disk_when_only_its_case_differs() {
        let dir = std::env::temp_dir().join(format!("crystal-existing-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ROM")).unwrap();
        std::fs::write(dir.join("imeuidll.dll"), b"installer").unwrap();
        assert_eq!(existing_case(&dir, "ROM"), dir.join("ROM"));
        assert_eq!(existing_case(&dir, "new.DAT"), dir.join("new.DAT"), "a new file keeps its own name");
        if cfg!(windows) {
            assert_eq!(existing_case(&dir, "ImeUiDll.dll"), dir.join("ImeUiDll.dll"));
        } else {
            assert_eq!(existing_case(&dir, "ImeUiDll.dll"), dir.join("imeuidll.dll"));
            assert_eq!(existing_case(&dir, "rom"), dir.join("ROM"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
