//! Thin OS helpers for Windows and Linux. Other platforms get conservative stubs so the crate
//! still builds there.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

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

/// What the system says about a file, without reading it.
#[derive(Clone, Copy, Debug)]
pub struct FileFacts {
    /// The disk it is on and its number there. All names of a file (hard links) have the same.
    pub id: (u64, u64),
    /// How many names it has.
    pub links: u64,
    pub size: u64,
    pub modified: SystemTime,
    /// It is kept online, so that reading it would download it first.
    pub online: bool,
}

impl FileFacts {
    /// Whether these are about the same file as `before`, and that hasn't been written to since.
    pub fn is_still(&self, before: &FileFacts) -> bool {
        (self.id, self.size, self.modified) == (before.id, before.size, before.modified)
    }
}

#[cfg(windows)]
use self::windows as imp;

#[cfg(not(windows))]
mod imp {
    use std::fs::{self, File};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use super::FileFacts;
    use crate::scan::folder::Item;

    #[cfg(target_os = "linux")]
    pub use super::linux::{drives, is_elevated, is_from_a_program, is_on_network, mount_points, system_folders};
    #[cfg(not(target_os = "linux"))]
    pub use stubs::{drives, is_elevated, is_from_a_program, is_on_network, mount_points, system_folders};

    pub fn file_facts(path: &Path) -> io::Result<FileFacts> {
        facts(&fs::metadata(path)?)
    }
    pub fn facts_of(file: &File) -> io::Result<FileFacts> {
        facts(&file.metadata()?)
    }
    #[cfg(unix)]
    fn facts(file: &fs::Metadata) -> io::Result<FileFacts> {
        use std::os::unix::fs::MetadataExt;
        if !file.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "it is not a file"));
        }
        Ok(FileFacts { id: (file.dev(), file.ino()), links: file.nlink(), size: file.len(), modified: file.modified()?, online: false })
    }
    #[cfg(not(unix))]
    fn facts(_file: &fs::Metadata) -> io::Result<FileFacts> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn open_to_read(path: &Path) -> io::Result<File> {
        File::open(path)
    }
    /// (Here nothing can keep a file from being deleted.)
    pub fn hold(path: &Path) -> io::Result<File> {
        File::open(path)
    }

    pub fn filesystem_name(_root: &Path) -> Option<String> {
        None
    }
    pub fn file_id(_path: &Path) -> Option<(u32, u64)> {
        None
    }
    pub fn read_folder(_path: &Path, _on_network: bool, _each: &mut dyn FnMut(Item)) -> Option<bool> {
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
        pub fn is_from_a_program(_path: &Path) -> bool {
            false
        }
        pub fn system_folders() -> Vec<PathBuf> {
            Vec::new()
        }
        pub fn mount_points() -> HashSet<PathBuf> {
            HashSet::new()
        }
    }
}

pub use imp::{
    detach_console_if_owned, drives, facts_of, file_facts, file_id, filesystem_name, hold, install_dirs, is_elevated,
    is_from_a_program, is_on_network, mount_points, open_path, open_to_read, read_folder, relaunch_elevated, system_folders,
};

#[cfg(windows)]
pub use imp::size_on_disk;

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
