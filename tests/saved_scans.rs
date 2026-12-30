//! Saved scans on the command line.

use std::fs;
use std::path::Path;
use std::process::Command;

/// Runs the program, and returns whether it succeeded and what it wrote.
fn run(args: &[&dyn AsRef<std::ffi::OsStr>]) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rust-dirstat"));
    args.iter().for_each(|arg| {
        command.arg(arg);
    });
    let output = command.output().unwrap();
    (output.status.success(), String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap())
}

fn write(path: &Path, len: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![b'x'; len]).unwrap();
}

#[test]
fn a_scan_can_be_saved_reported_on_and_compared() {
    let dir = tempfile::tempdir().unwrap();
    let (data, before) = (dir.path().join("data"), dir.path().join("before.dirstat"));
    write(&data.join("docs").join("a.txt"), 2000);
    write(&data.join("b.bin"), 5000);
    // The ending is added.
    let (ok, first) = run(&[&"scan", &data, &"--method", &"walk", &"--save", &dir.path().join("before")]);
    assert!(ok && first.contains(&format!("Saved the scan to {}", before.display())), "{first}");

    fs::remove_file(data.join("b.bin")).unwrap();
    write(&data.join("c.iso"), 9000);
    let (ok, report) = run(&[&"scan", &before]);
    assert!(ok && report.contains(" in 2 files, 1 folders") && report.contains(" s, just now"), "{report}");
    assert!(report.contains("b.bin") && !report.contains("c.iso"), "{report}");
    // But for the date, it is the report of the scan itself.
    let same = |text: &str| text.lines().filter(|line| !line.starts_with("Sca") && !line.starts_with("Saved")).collect::<Vec<_>>().join("\n");
    assert_eq!(same(&report).trim(), same(&first).trim());

    let (ok, differences) = run(&[&"diff", &before, &data, &"--method", &"walk"]);
    assert!(ok && differences.contains("(just now)  ") && differences.contains("(saved scan)"), "{differences}");
    assert!(differences.contains("b.bin") && differences.contains("c.iso") && !differences.contains("a.txt"), "{differences}");
    let (ok, same) = run(&[&"diff", &before, &before]);
    assert!(ok && same.contains("No differences"), "{same}");
}

#[test]
fn what_cannot_be_opened_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.txt");
    fs::write(&notes, "hello").unwrap();
    let (ok, text) = run(&[&"scan", &notes]);
    assert!(!ok && text.contains("notes.txt is not a saved scan"), "{text}");
    let (ok, text) = run(&[&"diff", &dir.path(), &notes, &"--method", &"walk"]);
    assert!(!ok && text.contains("could not open the right side: ") && text.contains("is not a saved scan"), "{text}");
    let (ok, text) = run(&[&"scan", &notes, &dir.path()]);
    assert!(!ok && text.contains("a saved scan can't be combined with another location"), "{text}");
    let (ok, text) = run(&[&"scan", &dir.path(), &"--method", &"walk", &"--save", &dir.path().join("none").join("x")]);
    assert!(!ok && text.contains("could not save the scan to "), "{text}");
}
