//! Thin OS helpers for Windows and Linux. Other platforms get conservative stubs so the crate
//! still builds there.

#[cfg(target_os = "linux")]
mod linux;

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where deleted items go, as in "Move to ...".
pub const TRASH: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };
/// The program that shows files and folders, as in "Reveal in ...".
pub const FILE_MANAGER: &str = if cfg!(windows) { "Explorer" } else { "the file manager" };
/// Whether names that differ only in case are the same file.
pub const IGNORES_CASE: bool = cfg!(windows);

/// A mounted drive, as shown in the GUI's drive picker.
#[derive(Clone, Debug)]
pub struct DriveInfo {
    pub root: PathBuf,
    pub filesystem: String,
    pub total: u64,
    pub free: u64,
}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetDiskFreeSpaceExW, GetDriveTypeW, GetFileInformationByHandle,
        GetLogicalDrives, GetVolumeInformationW,
    };
    use windows_sys::Win32::System::Console::{
        FreeConsole, GetConsoleMode, GetConsoleProcessList, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use super::DriveInfo;

    fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn filesystem_name(root: &Path) -> Option<String> {
        let mut root_w = wide(root.as_os_str());
        if root_w.len() >= 2 && root_w[root_w.len() - 2] != u16::from(b'\\') {
            root_w.insert(root_w.len() - 1, u16::from(b'\\'));
        }
        let mut fs = [0u16; 64];
        // SAFETY: all pointers are valid for the duration of the call; buffer sizes are correct.
        let ok = unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        if ok == 0 {
            return None;
        }
        let len = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
        Some(String::from_utf16_lossy(&fs[..len]))
    }

    pub fn file_id(path: &Path) -> Option<(u32, u64)> {
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(0x7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        // SAFETY: zeroed is a valid bit pattern for this plain-data struct.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for the duration of the call; `info` is a valid out pointer.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
        (ok != 0).then(|| {
            (info.dwVolumeSerialNumber, (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow))
        })
    }

    pub fn is_elevated() -> bool {
        let mut token: HANDLE = null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo-handle; `token` is a valid out pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        // SAFETY: the token handle is valid; the buffer matches the declared size.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
        };
        // SAFETY: `token` was opened above and is closed exactly once.
        unsafe { CloseHandle(token) };
        ok != 0 && elevation.TokenIsElevated != 0
    }

    pub fn install_dirs(app: &str) -> Vec<PathBuf> {
        let key = wide(format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{app}"));
        let value = wide("InstallLocation");
        [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
            .into_iter()
            .filter_map(|hive| {
                let mut dir = [0u16; 1024];
                let mut bytes = size_of_val(&dir) as u32;
                // SAFETY: the strings are NUL-terminated; `bytes` is the size of the buffer.
                let status = unsafe {
                    RegGetValueW(hive, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, null_mut(), dir.as_mut_ptr().cast(), &mut bytes)
                };
                let len = dir.iter().position(|&c| c == 0)?;
                (status == 0 && len > 0).then(|| PathBuf::from(OsString::from_wide(&dir[..len])))
            })
            .collect()
    }

    pub fn relaunch_elevated(args: &[String]) -> bool {
        let Ok(exe) = std::env::current_exe() else { return false };
        let params = args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
        shell_execute("runas", exe.as_os_str(), Some(&params))
    }

    pub fn open_path(path: &Path) -> bool {
        shell_execute("open", path.as_os_str(), None)
    }

    fn shell_execute(verb: &str, file: &OsStr, params: Option<&str>) -> bool {
        let verb_w = wide(verb);
        let file_w = wide(file);
        let params_w = params.map(wide);
        // SAFETY: all strings are NUL-terminated and outlive the call.
        let result = unsafe {
            ShellExecuteW(
                null_mut(),
                verb_w.as_ptr(),
                file_w.as_ptr(),
                params_w.as_ref().map_or(null(), |p| p.as_ptr()),
                null(),
                SW_SHOWNORMAL,
            )
        };
        result as isize > 32
    }

    fn quote_arg(a: &str) -> String {
        if !a.is_empty() && !a.contains([' ', '\t', '"']) {
            return a.to_owned();
        }
        // Backslashes before a closing quote must be doubled (CommandLineToArgvW rules).
        let trimmed = a.trim_end_matches('\\');
        let trailing = a.len() - trimmed.len();
        format!("\"{}{}\"", trimmed.replace('"', "\\\""), "\\".repeat(trailing * 2))
    }

    const DRIVE_REMOTE: u32 = 4;

    pub fn is_on_network(path: &Path) -> bool {
        let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
        match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                let root = wide(format!("{}:\\", char::from(letter)));
                // SAFETY: NUL-terminated string.
                unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
            }
            _ => false,
        }
    }

    pub fn drives() -> Vec<DriveInfo> {
        const DRIVE_CDROM: u32 = 5;
        // SAFETY: no arguments.
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let root = PathBuf::from(format!("{}:\\", char::from(b'A' + i as u8)));
            let root_w = wide(root.as_os_str());
            // SAFETY: NUL-terminated string.
            let kind = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if kind == DRIVE_REMOTE || kind == DRIVE_CDROM {
                continue;
            }
            let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
            // SAFETY: valid out pointers.
            if unsafe { GetDiskFreeSpaceExW(root_w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
                continue;
            }
            let filesystem = filesystem_name(&root).unwrap_or_default();
            out.push(DriveInfo { root, filesystem, total, free });
        }
        out
    }

    /// None: a mounted folder is a reparse point here, which a walk doesn't follow anyway.
    pub fn mount_points() -> HashSet<PathBuf> {
        HashSet::new()
    }

    /// Hides the console window when the process was started from Explorer (it owns a console
    /// nobody is looking at). Leaves it alone when launched from a terminal.
    pub fn detach_console_if_owned() {
        let mut pids = [0u32; 4];
        // SAFETY: buffer and length match.
        let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
        if count == 1 {
            detach_console();
        }
    }

    /// Gives up the console, and the standard input, output and error that were connected to it.
    ///
    /// `FreeConsole` closes the console's handles but leaves their numbers in place as this
    /// process's standard handles. Windows soon gives the same numbers to other things the
    /// process opens (an event, a port, a file). From then on "standard output" would be one of
    /// those: a message would be written into it, and starting another program would either
    /// hand it over or fail with an error that depends on what it happens to be ("The handle is
    /// invalid", "The request is not supported"). So forget those handles: output then goes
    /// nowhere, and programs start without them.
    fn detach_console() {
        let ids = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        // Only the console's own: a handle redirected to a file or a pipe stays open and stays.
        let on_console = ids.map(|id| {
            let mut mode = 0;
            // SAFETY: valid out pointer; any handle value is fine to ask about.
            unsafe { GetConsoleMode(GetStdHandle(id), &mut mode) != 0 }
        });
        // SAFETY: no arguments.
        unsafe { FreeConsole() };
        for (id, on_console) in ids.into_iter().zip(on_console) {
            if on_console {
                // SAFETY: null is a valid value: "no handle".
                unsafe { SetStdHandle(id, null_mut()) };
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    #[cfg(target_os = "linux")]
    pub use super::linux::{drives, is_elevated, is_on_network, mount_points};
    #[cfg(not(target_os = "linux"))]
    pub use stubs::{drives, is_elevated, is_on_network, mount_points};

    pub fn filesystem_name(_root: &Path) -> Option<String> {
        None
    }
    pub fn file_id(_path: &Path) -> Option<(u32, u64)> {
        None
    }
    pub fn install_dirs(_app: &str) -> Vec<PathBuf> {
        Vec::new()
    }
    pub fn relaunch_elevated(_args: &[String]) -> bool {
        false
    }
    pub fn open_path(path: &Path) -> bool {
        xdg_open(path).is_ok()
    }
    pub fn detach_console_if_owned() {}

    /// Opens a file or folder in the program the desktop has for it.
    pub fn xdg_open(path: &Path) -> io::Result<()> {
        let mut command = Command::new("xdg-open");
        let mut child = command.arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        // Someone has to ask how it ended, or it stays in the process list until this program ends.
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    mod stubs {
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};

        use super::super::DriveInfo;

        pub fn drives() -> Vec<DriveInfo> {
            vec![DriveInfo { root: PathBuf::from("/"), filesystem: String::new(), total: 0, free: 0 }]
        }
        pub fn is_elevated() -> bool {
            false
        }
        pub fn is_on_network(_path: &Path) -> bool {
            false
        }
        pub fn mount_points() -> HashSet<PathBuf> {
            HashSet::new()
        }
    }
}

pub use imp::{
    detach_console_if_owned, drives, file_id, filesystem_name, install_dirs, is_elevated, is_on_network, mount_points,
    open_path, relaunch_elevated,
};

/// Starts `command` and leaves it running, without handing it this process's standard input,
/// output or error. For programs that have a window of their own (Explorer, the installer):
/// they have no use for them, and starting them must not depend on what state ours are in.
pub fn spawn_without_stdio(command: &mut Command) -> io::Result<()> {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(drop)
}

/// Shows `path` in the [`FILE_MANAGER`]: selected on Windows, elsewhere just the folder it is in.
pub fn reveal(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        spawn_without_stdio(Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())))
    }
    #[cfg(not(windows))]
    {
        imp::xdg_open(path.parent().unwrap_or(path))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::fs;
    use std::os::windows::io::IntoRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
    use windows_sys::Win32::System::Console::{
        FreeConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    /// Set for the process that runs [`console_child`]: what it should try.
    const ROLE: &str = "DIRSTAT_TEST_CONSOLE_ROLE";
    /// Where that process writes what happened.
    const REPORT: &str = "DIRSTAT_TEST_CONSOLE_REPORT";

    /// Runs [`console_child`] in a process that has a console to itself (one without a window),
    /// as the app has when it's started from the Start menu, and returns its report.
    fn in_a_console_of_its_own(role: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.txt");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "platform::tests::console_child", "--ignored", "--test-threads=1"])
            .env(ROLE, role)
            .env(REPORT, &report)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .unwrap();
        let report = fs::read_to_string(&report).unwrap_or_default();
        assert!(status.success(), "the child process failed; its report: {report:?}");
        report
    }

    fn std_handle(id: u32) -> HANDLE {
        // SAFETY: no pointers involved.
        unsafe { GetStdHandle(id) }
    }

    fn start_something() -> String {
        match Command::new("cmd").args(["/c", "exit"]).status() {
            Ok(status) if status.success() => "ok".to_string(),
            Ok(status) => status.to_string(),
            Err(e) => e.to_string(),
        }
    }

    /// Not a test of its own: the tests below run it in a separate process, with `ROLE` set.
    #[test]
    #[ignore = "run by the console tests, in a process of its own"]
    fn console_child() {
        let Ok(role) = std::env::var(ROLE) else { return };
        let report = PathBuf::from(std::env::var_os(REPORT).expect("report path"));
        // Standard input, output and error on the console, as a program started on a new console
        // has them. (This process was started with all three redirected.)
        let console = |name| fs::OpenOptions::new().read(true).write(true).open(name).expect("a console").into_raw_handle();
        let input = if role == "detach, input redirected" { fs::File::open("NUL").unwrap().into_raw_handle() } else { console("CONIN$") };
        // SAFETY: the handles are open, and stay open: nothing owns them any more.
        unsafe {
            SetStdHandle(STD_INPUT_HANDLE, input);
            SetStdHandle(STD_OUTPUT_HANDLE, console("CONOUT$"));
            SetStdHandle(STD_ERROR_HANDLE, console("CONOUT$"));
        }
        let state = |id| {
            let handle = std_handle(id);
            // SAFETY: asks about a handle value; any value is fine.
            let open = unsafe { GetFileType(handle) } != FILE_TYPE_UNKNOWN;
            if handle.is_null() {
                "cleared"
            } else if open {
                "open"
            } else {
                "closed but still set"
            }
        };
        let states = || format!("stdin {}, stdout {}, stderr {}", state(STD_INPUT_HANDLE), state(STD_OUTPUT_HANDLE), state(STD_ERROR_HANDLE));
        let outcome = match role.as_str() {
            "detach" => {
                super::detach_console_if_owned();
                format!("{}; starting a program: {}", states(), start_something())
            }
            "detach, input redirected" => {
                super::detach_console_if_owned();
                states()
            }
            "closed handles" => {
                // What giving up the console used to leave behind. (`FreeConsole` closes the
                // handles a process got with its console; these were opened here, so close them.)
                // SAFETY: the three are open handles that nothing else owns.
                unsafe {
                    FreeConsole();
                    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                        CloseHandle(std_handle(id));
                    }
                }
                let before = states();
                let started = super::spawn_without_stdio(Command::new("cmd").args(["/c", "exit"]));
                let outcome = format!("{before}; starting a program: {}", started.map_or_else(|e| e.to_string(), |()| "ok".to_string()));
                // The test harness prints when this returns: not into a closed handle.
                for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                    // SAFETY: null is a valid value: "no handle".
                    unsafe { SetStdHandle(id, null_mut()) };
                }
                outcome
            }
            other => format!("unknown role {other:?}"),
        };
        fs::write(report, outcome).unwrap();
    }

    #[test]
    fn giving_up_the_console_forgets_its_standard_handles() {
        assert_eq!(
            in_a_console_of_its_own("detach"),
            "stdin cleared, stdout cleared, stderr cleared; starting a program: ok"
        );
        // A handle that isn't the console's is still good afterwards, so it stays.
        assert_eq!(in_a_console_of_its_own("detach, input redirected"), "stdin open, stdout cleared, stderr cleared");
    }

    #[test]
    fn a_program_starts_even_when_the_standard_handles_are_closed() {
        assert_eq!(
            in_a_console_of_its_own("closed handles"),
            "stdin closed but still set, stdout closed but still set, stderr closed but still set; starting a program: ok"
        );
    }
}
