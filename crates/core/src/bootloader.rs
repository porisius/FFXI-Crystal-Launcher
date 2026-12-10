//! External bootloaders (`ServerTarget::ExternalBootloader`): a private server's own loader, such
//! as LandSandBoat's `xiloader.exe`, run with the arguments saved on the account (usually
//! imported from another launcher's profile).
//!
//! The loader hosts the game in its own process, so the session lasts as long as that process.
//! Crystal keeps the process handle (not only its PID) so a reused PID is never mistaken for the
//! game. `xiloader.exe` is started with administrator rights, as LandSandBoat's loader expects;
//! any other loader is opened normally, and Windows asks for elevation only when its manifest
//! requires it.

use std::path::{Path, PathBuf};

/// The loader's full path: `exe_path` as saved, or relative to the FFXI folder.
pub fn resolve(exe_path: &str, ffxi_dir: &Path) -> PathBuf {
    let path = Path::new(exe_path.trim());
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        ffxi_dir.join(path)
    }
}

/// Whether the loader is LandSandBoat's xiloader, which runs elevated.
pub fn needs_elevation(exe: &Path) -> bool {
    exe.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("xiloader.exe"))
}

/// One argument quoted the way the Microsoft C runtime (and xiloader) splits a command line.
pub fn quote_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '\u{0b}', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in argument.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(ch);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// The whole argument string, each argument quoted (`quote_argument`).
pub fn command_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_argument(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_CANCELLED, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::System::Threading::{GetProcessId, WaitForSingleObject};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    /// Open process handles of running loaders, by PID (stored as `isize` to be `Send`).
    fn handles() -> &'static Mutex<HashMap<u32, isize>> {
        static HANDLES: OnceLock<Mutex<HashMap<u32, isize>>> = OnceLock::new();
        HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: u32,
        h_icon_or_monitor: *mut c_void,
        h_process: *mut c_void,
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn start(
        exe: &Path,
        arguments: &str,
        work_dir: &Path,
        elevated: bool,
    ) -> Result<u32, String> {
        let verb = wide(std::ffi::OsStr::new(if elevated {
            "runas"
        } else {
            "open"
        }));
        let file = wide(exe.as_os_str());
        let params = wide(std::ffi::OsStr::new(arguments));
        let dir = wide(work_dir.as_os_str());
        let mut info = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: std::ptr::null_mut(),
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: params.as_ptr(),
            lp_directory: dir.as_ptr(),
            // xiloader may ask in its console whether to trust a server it hasn't seen.
            n_show: SW_SHOWNORMAL,
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            h_icon_or_monitor: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };
        let name = exe.file_name().map_or_else(
            || exe.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        unsafe {
            let com_hr = CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            );
            let ok = ShellExecuteExW(&mut info);
            let err = GetLastError();
            if com_hr >= 0 {
                CoUninitialize();
            }
            if ok == 0 {
                return Err(if err == ERROR_CANCELLED {
                    format!("The Windows administrator prompt for {name} was declined.")
                } else {
                    format!("Windows could not start {name} (win32 error {err}).")
                });
            }
            if info.h_process.is_null() {
                return Err(format!(
                    "Windows started {name} but gave no process to watch."
                ));
            }
            let pid = GetProcessId(info.h_process);
            if pid == 0 {
                CloseHandle(info.h_process);
                return Err(format!("Could not tell which process {name} is."));
            }
            if let Some(old) = handles()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pid, info.h_process as isize)
            {
                CloseHandle(old as *mut c_void);
            }
            Ok(pid)
        }
    }

    pub fn is_running(pid: u32) -> bool {
        let mut map = handles().lock().unwrap_or_else(|e| e.into_inner());
        let Some(&handle) = map.get(&pid) else {
            return false;
        };
        let running = unsafe { WaitForSingleObject(handle as *mut c_void, 0) } == WAIT_TIMEOUT;
        if !running {
            map.remove(&pid);
            unsafe {
                CloseHandle(handle as *mut c_void);
            }
        }
        running
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use std::path::Path;

    pub fn start(
        _exe: &Path,
        _arguments: &str,
        _work_dir: &Path,
        _elevated: bool,
    ) -> Result<u32, String> {
        Err("External bootloaders can only be started on Windows.".into())
    }

    pub fn is_running(_pid: u32) -> bool {
        false
    }
}

/// Starts the loader `exe` with `args` in `work_dir` and returns its PID.
pub fn start(exe: &Path, args: &[String], work_dir: &Path) -> Result<u32, String> {
    imp::start(exe, &command_line(args), work_dir, needs_elevation(exe))
}

/// Whether the loader started as `pid` (by `start`) is still running.
pub fn is_running(pid: u32) -> bool {
    imp::is_running(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_like_the_c_runtime_splits_them() {
        assert_eq!(quote_argument("plain"), "plain");
        assert_eq!(quote_argument(""), r#""""#);
        assert_eq!(quote_argument("two words"), r#""two words""#);
        assert_eq!(quote_argument(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(
            quote_argument(r"C:\Path With Space\"),
            r#""C:\Path With Space\\""#
        );
        assert_eq!(
            command_line(&[
                "--server".into(),
                "play.example.test".into(),
                "--password".into(),
                "p w".into(),
                "--hairpin".into()
            ]),
            r#"--server play.example.test --password "p w" --hairpin"#
        );
    }

    #[test]
    fn loaders_resolve_against_the_game_folder_and_only_xiloader_elevates() {
        let ffxi = Path::new(r"C:\Games\FINAL FANTASY XI");
        assert_eq!(resolve("xiloader.exe", ffxi), ffxi.join("xiloader.exe"));
        if cfg!(windows) {
            assert_eq!(
                resolve(r"D:\LSB\xiloader.exe", ffxi),
                PathBuf::from(r"D:\LSB\xiloader.exe")
            );
        }
        assert!(needs_elevation(Path::new("XILoader.EXE")));
        assert!(!needs_elevation(Path::new("loader.exe")));
    }

    #[test]
    fn an_unknown_pid_is_not_running() {
        assert!(!is_running(u32::MAX));
    }
}
