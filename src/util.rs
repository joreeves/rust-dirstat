//! Small helpers shared by the CLI and the GUI: mostly for showing numbers and times, and one for
//! writing files.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};

use crate::model::Sizes;

/// Formats a byte count with binary units, e.g. `1.50 GiB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let decimals = if value >= 100.0 { 0 } else if value >= 10.0 { 1 } else { 2 };
    format!("{value:.decimals$} {}", UNITS[unit])
}

/// Reads a size like `10MB`, `1.5 GiB` or `4096`. As everywhere in here, a unit is 1024 of the one
/// before it, whether it is written as `M`, `MB` or `MiB`.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len()));
    let unit = unit.trim().to_ascii_uppercase();
    let prefix = unit.strip_suffix("IB").or_else(|| unit.strip_suffix('B')).unwrap_or(&unit);
    let power = ["", "K", "M", "G", "T"].iter().position(|&p| p == prefix).filter(|_| unit != "IB");
    match (number.parse::<f64>(), power) {
        (Ok(number), Some(power)) => Ok((number * 1024f64.powi(power as i32)) as u64),
        _ => Err("give a size such as 500KB, 10MB or 1.5GB".to_owned()),
    }
}

/// Both sizes of something, e.g. `1.50 GiB (1.52 GiB on disk)`.
pub fn format_sizes(sizes: Sizes) -> String {
    format!("{} ({} on disk)", format_size(sizes.size), format_size(sizes.on_disk))
}

/// "C:\ + D:\" style name for one or more locations.
pub fn paths_label(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> String {
    paths.into_iter().map(|p| p.as_ref().display().to_string()).collect::<Vec<_>>().join(" + ")
}

/// Formats an integer with thousands separators, e.g. `1,234,567`.
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// How long ago something was, e.g. `3 days ago`.
pub fn format_ago(since: Duration) -> String {
    let secs = since.as_secs();
    let (n, unit) = match secs {
        0..60 => return "just now".to_owned(),
        60..3600 => (secs / 60, "minute"),
        3600..86_400 => (secs / 3600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{} {unit}{} ago", format_count(n), if n == 1 { "" } else { "s" })
}

/// A point in time as the clock on the wall shows it, e.g. `2026-12-31 18:05`.
pub fn format_time(at: SystemTime) -> String {
    DateTime::<Local>::from(at).format("%Y-%m-%d %H:%M").to_string()
}

/// Percentage of `part` in `whole` (0 when `whole` is 0).
pub fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 }
}

/// Puts what `write` writes in `file` in one go: whatever happens meanwhile, the file has either its
/// old contents or all of the new ones.
pub fn replace_file<E: From<io::Error>>(file: &Path, write: impl FnOnce(&mut File) -> Result<(), E>) -> Result<(), E> {
    static WRITTEN: AtomicU32 = AtomicU32::new(0);
    // A name of its own, because another window, or another thread of this one, may be at it too.
    let new = file.with_extension(format!("{}-{}.tmp", std::process::id(), WRITTEN.fetch_add(1, Ordering::Relaxed)));
    let written = File::create(&new).map_err(E::from).and_then(|mut out| {
        write(&mut out)?;
        Ok(out.sync_all()?)
    });
    let replaced = written.and_then(|()| Ok(fs::rename(&new, file)?));
    if replaced.is_err() {
        let _ = fs::remove_file(&new);
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.00 KiB");
        assert_eq!(format_size(1536), "1.50 KiB");
        assert_eq!(format_size(15 * 1024 * 1024), "15.0 MiB");
        assert_eq!(format_size(500 * 1024 * 1024 * 1024), "500 GiB");
    }

    #[test]
    fn sizes_are_read() {
        for (text, size) in [
            ("0", 0),
            ("4096", 4096),
            ("500 b", 500),
            ("1k", 1024),
            ("10MB", 10 << 20),
            ("1.5 GiB", 3 << 29),
            (" 2TB ", 2 << 40),
        ] {
            assert_eq!(parse_size(text), Ok(size), "{text:?}");
        }
        for text in ["", "MB", "-1", "1.2.3", "10 XB", "10 iB", "ten", "1 MB more"] {
            assert!(parse_size(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn times_are_local() {
        use chrono::TimeZone;
        let at = Local.with_ymd_and_hms(2026, 7, 3, 9, 5, 59).unwrap();
        assert_eq!(format_time(at.into()), "2026-07-03 09:05");
    }

    #[test]
    fn both_sizes() {
        assert_eq!(format_sizes(Sizes { size: 1500, on_disk: 4096 }), "1.46 KiB (4.00 KiB on disk)");
    }

    #[test]
    fn counts() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1,000");
        assert_eq!(format_count(1234567), "1,234,567");
    }

    #[test]
    fn ages() {
        for (secs, text) in [
            (0, "just now"),
            (59, "just now"),
            (60, "1 minute ago"),
            (3599, "59 minutes ago"),
            (3600, "1 hour ago"),
            (2 * 86_400 - 1, "1 day ago"),
            (1500 * 86_400, "1,500 days ago"),
        ] {
            assert_eq!(format_ago(Duration::from_secs(secs)), text);
        }
    }

    #[test]
    fn a_file_keeps_its_contents_if_the_new_ones_cannot_be_written() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        for (text, fails) in [("first", false), ("second", true), ("third", false)] {
            let before = fs::read_to_string(&file).ok();
            let result = replace_file(&file, |out| {
                out.write_all(text.as_bytes())?;
                if fails { Err(io::Error::from(io::ErrorKind::StorageFull)) } else { Ok(()) }
            });
            assert_eq!(result.is_err(), fails);
            assert_eq!(fs::read_to_string(&file).ok(), if fails { before } else { Some(text.to_owned()) });
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "nothing else stays behind");
        }
    }

    #[test]
    fn several_locations() {
        assert_eq!(paths_label(["/data"]), "/data");
        assert_eq!(paths_label(["C:\\", "D:\\"]), "C:\\ + D:\\");
    }
}
