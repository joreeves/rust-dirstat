//! Duplicate files on the command line.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

/// Runs the program, and returns whether it succeeded and what it wrote.
fn run(args: &[&dyn AsRef<OsStr>]) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rust-dirstat"));
    args.iter().for_each(|arg| {
        command.arg(arg);
    });
    let output = command.output().unwrap();
    (output.status.success(), String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap())
}

fn write(path: &Path, byte: u8, len: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![byte; len]).unwrap();
}

#[test]
fn duplicates_are_reported_and_nothing_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two, csv) = (dir.path().join("one"), dir.path().join("two"), dir.path().join("d.csv"));
    write(&one.join("film.mp4"), b'f', 3 << 20);
    write(&two.join("copy of film.mp4"), b'f', 3 << 20);
    write(&two.join("other.mp4"), b'g', 3 << 20);
    write(&one.join("notes.txt"), b'n', 2000);
    write(&one.join("sub").join("notes.txt"), b'n', 2000);

    let (ok, text) = run(&[&"duplicates", &one, &two, &"--method", &"walk", &"--csv", &csv]);
    assert!(ok && text.contains("2 duplicate files in 1 groups, 3.00 MiB could be freed"), "{text}");
    assert!(text.contains("2 files of 3.00 MiB, 3.00 MiB could be freed"), "{text}");
    assert!(text.contains("copy of film.mp4") && !text.contains("other.mp4") && !text.contains("notes.txt"), "{text}");
    let rows = fs::read_to_string(&csv).unwrap();
    assert_eq!(rows.lines().next(), Some("group,path,size_bytes,on_disk_bytes,modified,hard_links"));
    assert_eq!(rows.lines().filter(|row| row.starts_with("1,") && row.contains(",3145728,")).count(), 2, "{rows}");

    let (ok, text) = run(&[&"duplicates", &dir.path(), &"--method", &"walk", &"--min-size", &"1kb", &"--top", &"1"]);
    assert!(ok && text.contains("4 duplicate files in 2 groups") && text.contains("… 1 more group"), "{text}");
    let (ok, text) = run(&[&"duplicates", &two, &"--method", &"walk"]);
    assert!(ok && text.contains("No duplicate files found in "), "{text}");
    for file in [one.join("film.mp4"), two.join("copy of film.mp4"), one.join("sub").join("notes.txt")] {
        assert!(file.exists());
    }
}

#[test]
fn what_cannot_be_searched_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("before.dirstat");
    fs::write(&file, "anything").unwrap();
    let (ok, text) = run(&[&"duplicates", &file]);
    assert!(!ok && text.contains("is a file: only drives and folders can be searched"), "{text}");
    let (ok, text) = run(&[&"duplicates", &dir.path(), &"--min-size", &"lots"]);
    assert!(!ok && text.contains("give a size such as 500KB"), "{text}");
}
