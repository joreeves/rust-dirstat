//! Windows: what the rest of the program needs from the Win32 API.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};
use std::time::{Duration, SystemTime};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER,
    ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, GetLastError, HANDLE,
};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN, FILE_FULL_DIR_INFO,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
    FileFullDirectoryInfo, FileStandardInfo, GetDiskFreeSpaceExW, GetDriveTypeW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetLogicalDrives, GetVolumeInformationW, QueryDosDeviceW,
};
use windows_sys::Win32::System::Console::{
    FreeConsole, GetConsoleMode, GetConsoleProcessList, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use super::{DriveInfo, FileFacts};
use crate::model::Sizes;
use crate::scan::folder::{Item, Kind};
use crate::scan::mft::le::{slice_at, u32_at, u64_at};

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
    let info = information(&open_to_ask(path).ok()?).ok()?;
    Some((info.dwVolumeSerialNumber, u64_of(info.nFileIndexHigh, info.nFileIndexLow)))
}

/// Opens the file or folder at `path` to ask about it, which works whatever others do with it.
fn open_to_ask(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)
}

fn information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    // SAFETY: zeroed is a valid bit pattern for this plain-data struct.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the duration of the call; `info` is a valid out pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(info) }
}

/// A number that the system hands out in two halves.
fn u64_of(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

pub fn file_facts(path: &Path) -> io::Result<FileFacts> {
    facts_of(&open_to_ask(path)?)
}

pub fn facts_of(file: &File) -> io::Result<FileFacts> {
    let info = information(file)?;
    let has = |flags: u32| info.dwFileAttributes & flags != 0;
    if has(FILE_ATTRIBUTE_DIRECTORY) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "it is a folder"));
    }
    let id = (info.dwVolumeSerialNumber.into(), u64_of(info.nFileIndexHigh, info.nFileIndexLow));
    if id.1 == 0 {
        // Some servers don't number their files. Then there is no telling whether two of them are one.
        return Err(io::Error::new(io::ErrorKind::Unsupported, "the server doesn't say which file it is"));
    }
    let modified = u64_of(info.ftLastWriteTime.dwHighDateTime, info.ftLastWriteTime.dwLowDateTime);
    Ok(FileFacts {
        id,
        links: info.nNumberOfLinks.into(),
        size: u64_of(info.nFileSizeHigh, info.nFileSizeLow),
        modified: system_time(modified),
        online: has(FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS),
    })
}

/// The time that is `ticks` of 100 ns after the start of 1601, as the system counts it.
fn system_time(ticks: u64) -> SystemTime {
    const PER_SECOND: u64 = 10_000_000;
    const UNTIL_1970: Duration = Duration::from_secs(11_644_473_600);
    let since_1601 = Duration::new(ticks / PER_SECOND, (ticks % PER_SECOND) as u32 * 100);
    let time = SystemTime::UNIX_EPOCH.checked_sub(UNTIL_1970).and_then(|start| start.checked_add(since_1601));
    time.unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Opens a file to read it from front to back. One that is kept online is not downloaded.
pub fn open_to_read(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_SEQUENTIAL_SCAN).open(path)
}

/// Opens a file, and as long as it is open nothing can delete, move or rename it.
pub fn hold(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_NO_RECALL)
        .open(path)
}

/// How much of a folder's listing is asked for at a time, in units of 8 bytes: 64 KB, the most that
/// a server sends in one go.
const LISTING_BUFFER: usize = 8 * 1024;

thread_local! {
    /// Room for a part of a folder's listing, kept from one folder to the next.
    static LISTING: Cell<Vec<u64>> = const { Cell::new(Vec::new()) };
}

/// Calls `each` with everything in the folder at `path`, and returns whether that is all there is.
/// `None` if the folder can't be read in this way, before `each` was called.
///
/// The standard library does nearly the same, but leaves out how much of the disk a file takes up.
/// The system has that in the listing too, so it costs no time.
pub fn read_folder(path: &Path, on_network: bool, each: &mut dyn FnMut(Item)) -> Option<bool> {
    let folder = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut buffer = LISTING.take();
    buffer.resize(LISTING_BUFFER, 0);
    let mut first = true;
    let read = loop {
        // SAFETY: the handle is open and the buffer is writable during the call. Its size is
        // right, and it is aligned to 8 bytes as the system wants it.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                folder.as_raw_handle() as HANDLE,
                FileFullDirectoryInfo,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer[..]) as u32,
            )
        };
        if ok == 0 {
            // SAFETY: always safe.
            break match unsafe { GetLastError() } {
                ERROR_NO_MORE_FILES => Some(true),
                // That's what the top folder of an empty drive says, which has no "." in it.
                ERROR_FILE_NOT_FOUND if first => Some(true),
                // The file system doesn't have this kind of listing.
                ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER | ERROR_INVALID_LEVEL if first => None,
                _ => Some(false),
            };
        }
        first = false;
        // SAFETY: the same memory as plain bytes, for which any value is valid.
        let listing = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size_of_val(&buffer[..])) };
        each_listed(listing, |name, attributes, reparse_tag, sizes| {
            if name == [u16::from(b'.')] || name == [u16::from(b'.'); 2] {
                return;
            }
            let name = OsString::from_wide(name);
            let has = |flags: u32| attributes & flags != 0;
            let kind = if has(FILE_ATTRIBUTE_REPARSE_POINT) && reparse_tag & NAME_SURROGATE != 0 {
                Kind::Link
            } else if has(FILE_ATTRIBUTE_DIRECTORY) {
                Kind::Folder
            } else if sizes.on_disk == 0 && sizes.size > 0 && !has(MAY_TAKE_NOTHING) {
                // The listing doesn't know. On a local disk that is a file compressed with
                // `compact /exe`, which does say so itself.
                let asked = if on_network { None } else { size_on_disk(&path.join(&name)) };
                Kind::File(Sizes { on_disk: asked.unwrap_or(sizes.size), ..sizes })
            } else {
                Kind::File(sizes)
            };
            each(Item { name, kind });
        });
    };
    LISTING.set(buffer);
    read
}

/// The bit of a reparse tag that says the file or folder stands for another one.
const NAME_SURROGATE: u32 = 0x2000_0000;

/// Files with one of these can take up nothing at all: those that are kept online and those that
/// are all holes.
const MAY_TAKE_NOTHING: u32 =
    FILE_ATTRIBUTE_SPARSE_FILE | FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

/// Calls `each` with the name, attributes, reparse tag and sizes in every [`FILE_FULL_DIR_INFO`] in
/// `listing`.
fn each_listed(listing: &[u8], mut each: impl FnMut(&[u16], u32, u32, Sizes)) {
    let mut name = Vec::new();
    let mut at = 0;
    let mut entry = || {
        let u32_of = |field: usize| u32_at(listing, at + field);
        let u64_of = |field: usize| u64_at(listing, at + field);
        let units = slice_at(listing, at + offset_of!(FILE_FULL_DIR_INFO, FileName), u32_of(offset_of!(FILE_FULL_DIR_INFO, FileNameLength))? as usize)?;
        name.clear();
        name.extend(units.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)));
        let sizes = Sizes {
            size: u64_of(offset_of!(FILE_FULL_DIR_INFO, EndOfFile))?,
            on_disk: u64_of(offset_of!(FILE_FULL_DIR_INFO, AllocationSize))?,
        };
        // (For a reparse point, its tag is where the size of the extended attributes would be.)
        each(&name, u32_of(offset_of!(FILE_FULL_DIR_INFO, FileAttributes))?, u32_of(offset_of!(FILE_FULL_DIR_INFO, EaSize))?, sizes);
        let next = u32_of(offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset))? as usize;
        at += next;
        (next > 0).then_some(())
    };
    while entry().is_some() {}
}

/// How much of the disk the file at `path` says it takes up.
pub fn size_on_disk(path: &Path) -> Option<u64> {
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    // SAFETY: zeroed is a valid bit pattern for this plain-data struct.
    let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open during the call; `info` is a valid out pointer of that size.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    (ok != 0).then_some(info.AllocationSize as u64)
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

/// Whether a program provides the drive that `path` is on, like the one of Google Drive. It may have to
/// download a file before it can be read, and nothing about the file says so.
pub fn is_from_a_program(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else { return false };
    let drive = wide(format!("{}:", char::from(letter)));
    let mut device = [0u16; 1024];
    // SAFETY: NUL-terminated string; the buffer is as long as it says.
    let len = unsafe { QueryDosDeviceW(drive.as_ptr(), device.as_mut_ptr(), device.len() as u32) };
    // Disks are e.g. `\Device\HarddiskVolume3` and network drives `\Device\LanmanRedirector\...`. What the
    // usual libraries for such programs make has no name but a number in braces.
    String::from_utf16_lossy(&device[..len as usize]).starts_with(r"\Device\Volume{")
}

/// The folder that Windows is in.
pub fn system_folders() -> Vec<PathBuf> {
    vec![std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)]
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

#[cfg(test)]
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
            .args(["--exact", "platform::windows::tests::console_child", "--ignored", "--test-threads=1"])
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
                let started = crate::platform::spawn_without_stdio(Command::new("cmd").args(["/c", "exit"]));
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
