//! The updater lives in the platform-independent core (`crystal_core::updater`). This module
//! adds what only the Windows app knows: which processes use a folder (`ensure_idle`,
//! `folder_users`), the app's install discovery, and handing those checks to the core
//! (`install_hooks`).

pub(crate) use crystal_core::updater::*;
use crate::i18n::t;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Hands the core the checks only the app can make: called first thing in `main`.
pub(crate) fn install_hooks() {
    set_hooks(Hooks { idle: ensure_idle, refuse_viewer_update: crate::retail_region::refuse_update });
}

/// The app's install discovery for `product` (`crate::discovery`).
pub(crate) fn discovery_product(product: Product) -> crate::discovery::Product {
    match product { Product::Ffxi => crate::discovery::Product::Ffxi, Product::Viewer => crate::discovery::Product::PlayOnline }
}

/// Nothing runs from `root` or has a module loaded from it (`folder_users`).
pub(crate) fn ensure_idle(root: &Path) -> Result<(), String> {
    if folder_users(root)?.is_empty() { Ok(()) } else { Err(t("Close the game using this install before updating files").into()) }
}

/// The processes that use `root`: a game, POL host or loader whose image or a loaded module is
/// in that folder, or one of those that cannot be inspected (it may be). Only processes that
/// actually use the folder count: a signed-in host at the PlayOnline main menu maps polcore from
/// the PlayOnline folder and nothing from FINAL FANTASY XI's until GameStart loads FFXi.dll and
/// FFXiMain.dll (crystal-loader game.rs `run_game`), so it does not hold a game update back.
/// Earlier builds counted every `host32-`/`host64-` process as busy whatever its folder.
/// A process that is starting (created suspended) or exiting while it is inspected is retried
/// (`module_snapshot`), and one that exited meanwhile is not a user.
pub(crate) fn folder_users(root: &Path) -> Result<Vec<u32>, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_NO_MORE_FILES};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{Module32FirstW, Module32NextW, MODULEENTRY32W};
    let processes = crate::win::process::processes().ok_or_else(|| t("Cannot verify that the game is stopped"))?;
    unsafe {
        let mut users = Vec::new();
        let mut incomplete = false;
        for entry in processes {
            let name = entry.name.to_ascii_lowercase();
            let pid = entry.pid;
            let mut busy = false;
            if name == "pol.exe"
                || name == "startpol.exe"
                || name == "crystal-loader.exe"
                || name.contains("ffxi")
                || name.starts_with("xi_recomp")
                || name.starts_with("xi-client")
            {
                match process_image(pid) {
                    Image::Path(exe) => busy |= under_root(&exe, root),
                    Image::Gone => {}
                    Image::Unknown => busy = true,
                }
                match module_snapshot(pid) {
                    ModuleSnapshot::Handle(modules) => {
                        let mut module: MODULEENTRY32W = std::mem::zeroed();
                        module.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
                        let mut found = Module32FirstW(modules, &mut module);
                        // No module at all (a process just starting or ending) is an empty list.
                        if found == 0 && GetLastError() != ERROR_NO_MORE_FILES { incomplete = true; }
                        while found != 0 {
                            let end = module
                                .szExePath
                                .iter()
                                .position(|c| *c == 0)
                                .unwrap_or(module.szExePath.len());
                            let path =
                                PathBuf::from(String::from_utf16_lossy(&module.szExePath[..end]));
                            if under_root(&path, root) {
                                busy = true;
                                break;
                            }
                            found = Module32NextW(modules, &mut module);
                            if found == 0 && GetLastError() != ERROR_NO_MORE_FILES { incomplete = true; }
                        }
                        CloseHandle(modules);
                    }
                    ModuleSnapshot::Gone => busy = false,
                    ModuleSnapshot::Failed => busy = true,
                }
            }
            if busy { users.push(pid); }
            if incomplete {
                break;
            }
        }
        if incomplete {
            return Err(t("Cannot verify that the game is stopped").into());
        }
        Ok(users)
    }
}

/// How often, and how far apart, a process caught starting or exiting is inspected again.
const INSPECT_RETRIES: u32 = 10;
const INSPECT_RETRY_PAUSE: Duration = Duration::from_millis(25);

enum Image { Path(PathBuf), Gone, Unknown }

/// `pid`'s image path; `Gone` when the process no longer exists.
fn process_image(pid: u32) -> Image {
    use crate::win::process::{image_path_of, open, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};
    for attempt in 0..INSPECT_RETRIES {
        if attempt > 0 { std::thread::sleep(INSPECT_RETRY_PAUSE); }
        let process = match open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
            Ok(process) => process,
            Err(error) => match error.raw_os_error().map(|code| code as u32) {
                // No such process (any more): it exited after the process list was taken.
                Some(ERROR_INVALID_PARAMETER) => return Image::Gone,
                // Not transient: it stays uninspectable.
                Some(ERROR_ACCESS_DENIED) => return Image::Unknown,
                _ => continue,
            },
        };
        if let Ok(path) = image_path_of(&process) { return Image::Path(path); }
    }
    Image::Unknown
}

enum ModuleSnapshot { Handle(windows_sys::Win32::Foundation::HANDLE), Gone, Failed }

/// A module snapshot of `pid`. ERROR_BAD_LENGTH and ERROR_PARTIAL_COPY (a process being created
/// or ending) are retried, as CreateToolhelp32Snapshot's documentation asks; `Gone` when the
/// process exited meanwhile.
fn module_snapshot(pid: u32) -> ModuleSnapshot {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_BAD_LENGTH, ERROR_INVALID_PARAMETER, ERROR_PARTIAL_COPY, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32};
    for attempt in 0..INSPECT_RETRIES {
        if attempt > 0 { std::thread::sleep(INSPECT_RETRY_PAUSE); }
        let modules = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
        if modules != INVALID_HANDLE_VALUE { return ModuleSnapshot::Handle(modules); }
        match unsafe { GetLastError() } {
            ERROR_BAD_LENGTH | ERROR_PARTIAL_COPY => {
                if matches!(process_image(pid), Image::Gone) { return ModuleSnapshot::Gone; }
            }
            ERROR_INVALID_PARAMETER => return ModuleSnapshot::Gone,
            _ => return ModuleSnapshot::Failed,
        }
    }
    ModuleSnapshot::Failed
}

fn under_root(path: &Path, root: &Path) -> bool {
    let normalized = |p: &Path| {
        p.to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_ascii_lowercase()
    };
    let root = normalized(root);
    let path = normalized(path);
    path == root || path.starts_with(&(root + "\\"))
}

