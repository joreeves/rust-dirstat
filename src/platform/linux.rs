//! Linux: what is mounted where, read from `/proc/self/mountinfo`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use super::DriveInfo;

/// One mount: a line of `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mount {
    /// The device number, e.g. `8:2`. All mounts of one filesystem have the same.
    device: String,
    /// The folder of the filesystem that is mounted: `/` for all of it, otherwise a btrfs
    /// subvolume or a folder that is mounted in a second place (a bind mount).
    root: PathBuf,
    /// Where it is mounted.
    target: PathBuf,
    /// The type, e.g. `ext4`.
    filesystem: String,
    /// What is mounted, e.g. `/dev/sda2`.
    source: String,
}

impl Mount {
    /// Parses e.g. `36 35 8:2 / /home rw,noatime shared:1 - ext4 /dev/sda2 rw`. The number of
    /// fields before the `-` varies.
    fn parse(line: &[u8]) -> Option<Self> {
        let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
        let dash = fields.iter().position(|&f| f == b"-")?;
        let field = |i: usize| fields.get(i).map(|f| unescape(f));
        let text = |i: usize| field(i).map(|f| String::from_utf8_lossy(&f).into_owned());
        let path = |i: usize| field(i).map(|f| PathBuf::from(OsString::from_vec(f)));
        Some(Self { device: text(2)?, root: path(3)?, target: path(4)?, filesystem: text(dash + 1)?, source: text(dash + 2)? })
    }

    /// Whether this is a disk of this computer, rather than a network share, something the
    /// kernel makes up (`/proc`), memory (`/run`) or an app package (snaps are squashfs images).
    fn is_local_disk(&self) -> bool {
        (self.source.starts_with("/dev/") && !["squashfs", "devtmpfs"].contains(&self.filesystem.as_str())) || self.filesystem == "zfs"
    }

    /// Whether the files are on another computer, or come from a program that may get them from
    /// one (`fuse.sshfs`; disks that are read by a program, like NTFS ones, are `fuseblk`).
    fn is_network(&self) -> bool {
        ["nfs", "nfs4", "cifs", "smb3", "9p", "ceph", "afs"].contains(&self.filesystem.as_str())
            || self.filesystem.starts_with("fuse.")
    }
}

/// Undoes the escapes for the characters that would break up a line, e.g. `\040` for a space.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&b, tail)) = rest.split_first() {
        if b == b'\\'
            && let [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] = tail
        {
            out.push(((a - b'0') << 6) | ((b - b'0') << 3) | (c - b'0'));
            rest = tail;
        } else {
            out.push(b);
            rest = tail;
        }
    }
    out
}

fn parse_mounts(mountinfo: &[u8]) -> Vec<Mount> {
    mountinfo.split(|&b| b == b'\n').filter_map(Mount::parse).collect()
}

fn mounts() -> Vec<Mount> {
    std::fs::read("/proc/self/mountinfo").map(|text| parse_mounts(&text)).unwrap_or_default()
}

/// The folders something is mounted on. A scan doesn't go into them: they are other disks,
/// network shares, or not files on a disk at all (`/proc`, `/sys`).
pub fn mount_points() -> HashSet<PathBuf> {
    mounts().into_iter().map(|m| m.target).collect()
}

/// The mount that holds the file or folder at `path`, which has to be a complete path without links.
fn mount_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    // Of several mounts in one place, only the last can be seen; `max_by_key` returns that one.
    mounts.iter().filter(|m| path.starts_with(&m.target)).max_by_key(|m| m.target.components().count())
}

/// Whether `path` is on another computer, so that every look at it has to wait for an answer.
pub fn is_on_network(path: &Path) -> bool {
    mount_of(&mounts(), path).is_some_and(Mount::is_network)
}

/// Whether the files at `path` come from a program (`fuse.rclone`, `fuse.sshfs`), which may have to get
/// them from somewhere else first.
pub fn is_from_a_program(path: &Path) -> bool {
    mount_of(&mounts(), path).is_some_and(|m| m.filesystem.starts_with("fuse."))
}

/// The folders of the system itself and of what the package manager has installed.
pub fn system_folders() -> Vec<PathBuf> {
    let folders = ["/bin", "/boot", "/etc", "/gnu", "/lib", "/lib32", "/lib64", "/nix", "/sbin", "/snap", "/usr", "/var/lib"];
    folders.map(PathBuf::from).to_vec()
}

/// The mounts to offer as drives: `/` and the other local disks, each filesystem once.
fn local_disks(mut mounts: Vec<Mount>) -> Vec<Mount> {
    // Of several mounts in one place, only the last can be seen.
    let mut seen = HashSet::new();
    mounts.reverse();
    mounts.retain(|m| seen.insert(m.target.clone()));

    let is_root = |m: &Mount| m.target == Path::new("/");
    // A part of a filesystem is a place that can also be reached another way, except on btrfs,
    // where it's usually a subvolume (many systems have one for `/` and one for `/home`).
    mounts.retain(|m| is_root(m) || (m.is_local_disk() && (m.root == Path::new("/") || m.filesystem == "btrfs")));
    // `/` first; then what holds more of its filesystem, and the shorter path.
    mounts.sort_by_key(|m| (!is_root(m), m.root.components().count(), m.target.components().count(), m.target.clone()));
    let mut disks: Vec<Mount> = Vec::new();
    for m in mounts {
        if !disks.iter().any(|d| d.device == m.device && m.root.starts_with(&d.root)) {
            disks.push(m);
        }
    }
    disks.sort_by(|a, b| a.target.cmp(&b.target));
    disks
}

pub fn drives() -> Vec<DriveInfo> {
    local_disks(mounts())
        .into_iter()
        .filter_map(|m| {
            // A disk can be mounted on a single file too (containers do that).
            let stat = rustix::fs::statvfs(&m.target).ok().filter(|_| m.target.is_dir())?;
            let (total, free) = (stat.f_blocks.saturating_mul(stat.f_frsize), stat.f_bavail.saturating_mul(stat.f_frsize));
            Some(DriveInfo { root: m.target, filesystem: m.filesystem, total, free })
        })
        .collect()
}

/// Running as root, who can read every folder.
pub fn is_elevated() -> bool {
    rustix::process::geteuid().is_root()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets(mountinfo: &str) -> Vec<String> {
        local_disks(parse_mounts(mountinfo.as_bytes())).into_iter().map(|m| m.target.display().to_string()).collect()
    }

    #[test]
    fn reads_a_line_of_mountinfo() {
        // Two optional fields before the dash, a space in the path, and a name that isn't UTF-8.
        let line = b"36 35 8:17 / /media/me/My\\040Disk\\134\xff rw,noatime shared:1 master:2 - ext4 /dev/sdb1 rw";
        let target = PathBuf::from(OsString::from_vec(b"/media/me/My Disk\\\xff".to_vec()));
        let expected =
            Mount { device: "8:17".into(), root: "/".into(), target, filesystem: "ext4".into(), source: "/dev/sdb1".into() };
        assert_eq!(Mount::parse(line), Some(expected));
        assert_eq!(Mount::parse(b""), None);
        assert_eq!(Mount::parse(b"36 35 8:17 / /x rw -"), None);
    }

    #[test]
    fn offers_local_disks_only() {
        let system = "\
22 28 0:20 / /proc rw - proc proc rw
23 28 0:21 / /sys rw - sysfs sysfs rw
24 28 0:5 / /dev rw - devtmpfs udev rw
25 28 0:23 / /run rw - tmpfs tmpfs rw
28 1 8:2 / / rw shared:1 - ext4 /dev/sda2 rw
30 28 7:0 / /snap/core/1 ro - squashfs /dev/loop0 ro
31 28 8:1 / /boot/efi rw - vfat /dev/sda1 rw
32 28 8:17 / /data rw - xfs /dev/sdb1 rw
33 28 8:17 / /srv/also-data rw - xfs /dev/sdb1 rw
34 28 8:2 /var/lib/thing /mnt/bind rw - ext4 /dev/sda2 rw
35 28 0:50 / /mnt/nas rw - nfs4 nas:/export rw
36 28 0:51 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw
37 28 0:52 / /tank rw - zfs tank rw
";
        assert_eq!(targets(system), ["/", "/boot/efi", "/data", "/tank"]);
    }

    #[test]
    fn btrfs_subvolumes_are_separate_drives() {
        let fedora = "\
28 1 0:26 /root / rw - btrfs /dev/nvme0n1p3 rw
29 28 0:26 /home /home rw - btrfs /dev/nvme0n1p3 rw
30 28 0:26 /root/var/lib/x /mnt/bind rw - btrfs /dev/nvme0n1p3 rw
31 28 259:2 / /boot rw - ext4 /dev/nvme0n1p2 rw
";
        assert_eq!(targets(fedora), ["/", "/boot", "/home"]);
    }

    #[test]
    fn a_containers_root_is_a_drive_too() {
        let container = "\
500 400 0:60 / / rw - overlay overlay rw
501 500 0:61 / /proc rw - proc proc rw
502 500 8:2 /var/lib/docker/containers/abc/hosts /etc/hosts rw - ext4 /dev/sda2 rw
";
        assert_eq!(targets(container), ["/"]);
    }

    #[test]
    fn tells_what_is_on_another_computer() {
        let mounts = parse_mounts(
            b"\
28 1 8:2 / / rw - ext4 /dev/sda2 rw
32 28 8:17 / /data rw - fuseblk /dev/sdb1 rw
33 28 0:50 / /mnt/nas rw - nfs4 nas:/export rw
34 33 8:33 / /mnt/nas/local rw - xfs /dev/sdc1 rw
35 28 0:51 / /home/me/server rw - fuse.sshfs me@server:/ rw
36 28 0:52 / /mnt/c rw - 9p C:\\134 rw
37 28 8:49 / /srv rw - ext4 /dev/sdd1 rw
38 37 0:53 / /srv rw - cifs //nas/srv rw
",
        );
        let on_network = |path: &str| mount_of(&mounts, Path::new(path)).unwrap().is_network();
        for path in ["/mnt/nas", "/mnt/nas/films/a", "/home/me/server/etc", "/mnt/c/Users", "/srv/www"] {
            assert!(on_network(path), "{path}");
        }
        for path in ["/", "/home/me", "/data/a", "/mnt", "/mnt/nas2", "/mnt/nas/local/a"] {
            assert!(!on_network(path), "{path}");
        }
        assert!(!is_on_network(Path::new("/proc")), "made up by the kernel, not by a server");
    }

    #[test]
    fn a_mount_over_another_hides_it() {
        let twice = "\
28 1 8:2 / / rw - ext4 /dev/sda2 rw
31 28 8:17 / /data rw - ext4 /dev/sdb1 rw
32 31 0:50 / /data rw - nfs4 nas:/data rw
";
        assert_eq!(targets(twice), ["/"]);
    }

    /// This system's own mounts: the values depend on it, but not these.
    #[test]
    fn this_system_has_mounts_and_drives() {
        assert!(mount_points().contains(Path::new("/proc")));
        let drives = drives();
        let root = &drives[0];
        assert_eq!(root.root, Path::new("/"));
        assert!(!root.filesystem.is_empty() && root.total > 0 && root.free <= root.total, "{root:?}");
    }
}
