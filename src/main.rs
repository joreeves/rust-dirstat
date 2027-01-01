use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::Context;
use clap::builder::RangedU64ValueParser;
use clap::{Args, Parser, Subcommand};
use dirstat::cli::{DiffReportOptions, ReportOptions, print_diff_report, print_duplicates, print_report};
use dirstat::model::Measure;
use dirstat::saved::{self, Saved};
use dirstat::scan::{self, Cancelled, Method, Progress};
use dirstat::update::Installed;
use dirstat::util::{format_count, format_size, parse_size};
use dirstat::{diff, duplicates, export, gui, platform, update};

/// Disk usage analyzer with a cushion treemap (WinDirStat-style). Run without arguments to open
/// the window.
#[derive(Parser)]
#[command(name = "rust-dirstat", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the graphical interface (the default), optionally scanning PATHS right away
    /// (several drives or folders are combined into one view). A saved scan is opened.
    Gui {
        paths: Vec<PathBuf>,
        /// How to scan [default: as chosen in the window last].
        #[arg(long, value_enum)]
        method: Option<Method>,
        /// Compare the two PATHS instead of combining them.
        #[arg(long)]
        compare: bool,
    },
    /// Scan a drive or folder, or open a saved scan, and print a report (and optionally save the scan
    /// or export CSV/JSON).
    Scan(ScanArgs),
    /// Compare two drives, folders or saved scans: report what is only on one side and what differs in
    /// size (items are matched by path; file contents aren't compared).
    #[command(visible_alias = "compare")]
    Diff(DiffArgs),
    /// List files that have the same contents, in one or more drives or folders. Deletes nothing.
    Duplicates(DuplicatesArgs),
    /// Check GitHub for a newer release.
    CheckUpdate,
    /// Download and install the newest release (for copies installed with the Windows installer).
    Update,
}

/// Accepts as many threads as a scan can use.
fn thread_count() -> RangedU64ValueParser<usize> {
    RangedU64ValueParser::new().range(1..=scan::MAX_THREADS as u64)
}

#[derive(Args)]
struct ScanArgs {
    /// Drives or folders to scan, e.g. D:\Projects or /home. Several are combined into one report. Or
    /// one saved scan.
    #[arg(required = true, num_args = 1..)]
    paths: Vec<PathBuf>,
    /// auto = MFT when elevated on NTFS, else walk.
    #[arg(long, value_enum, default_value_t = Method::Auto)]
    method: Method,
    /// Read with this many threads, 1 to 256 [default: up to 8 for a local disk, one per processor
    /// core for a network drive].
    #[arg(long, value_name = "N", value_parser = thread_count())]
    threads: Option<usize>,
    /// Which size to go by: how much is in the files, or how much of the disk they take up.
    #[arg(long, value_enum, default_value_t = Measure::Size)]
    by: Measure,
    /// Entries listed per folder.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Folder levels to list.
    #[arg(long, default_value_t = 1)]
    depth: usize,
    /// File types listed.
    #[arg(long, default_value_t = 15)]
    extensions: usize,
    /// Largest files listed.
    #[arg(long, default_value_t = 10)]
    files: usize,
    /// Save the scan, to open or compare it later. The name gets the ending .dirstat if it has none.
    #[arg(long, value_name = "FILE")]
    save: Option<PathBuf>,
    /// Write every file and folder to a CSV file.
    #[arg(long, value_name = "FILE")]
    csv: Option<PathBuf>,
    /// Limit CSV rows to this many levels below the root.
    #[arg(long, value_name = "N")]
    csv_depth: Option<usize>,
    /// Write the tree as nested JSON.
    #[arg(long, value_name = "FILE")]
    json: Option<PathBuf>,
    /// Limit JSON nesting to this many levels below the root.
    #[arg(long, value_name = "N")]
    json_depth: Option<usize>,
    /// Print scan statistics (throughput, MFT records, skipped records).
    #[arg(long)]
    stats: bool,
    /// Do not show live progress on stderr.
    #[arg(long, short)]
    quiet: bool,
}

#[derive(Args)]
struct DiffArgs {
    /// The left drive or folder, e.g. D:\Photos or /home/me/Photos, or a saved scan.
    left: PathBuf,
    /// The right drive or folder, e.g. E:\Photos or /mnt/backup/Photos, or a saved scan.
    right: PathBuf,
    /// auto = MFT when elevated on NTFS, else walk.
    #[arg(long, value_enum, default_value_t = Method::Auto)]
    method: Method,
    /// Read each side with this many threads, 1 to 256 [default: up to 8 for a local disk, one per
    /// processor core for a network drive].
    #[arg(long, value_name = "N", value_parser = thread_count())]
    threads: Option<usize>,
    /// Differences listed per folder.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Folder levels to list.
    #[arg(long, default_value_t = 1)]
    depth: usize,
    /// Largest file differences listed.
    #[arg(long, default_value_t = 10)]
    files: usize,
    /// Write every difference to a CSV file.
    #[arg(long, value_name = "FILE")]
    csv: Option<PathBuf>,
    /// Do not show live progress on stderr.
    #[arg(long, short)]
    quiet: bool,
}

#[derive(Args)]
struct DuplicatesArgs {
    /// Drives or folders to search, e.g. D:\\Photos or /home/me/Photos. Files in different ones are
    /// compared too.
    #[arg(required = true, num_args = 1..)]
    paths: Vec<PathBuf>,
    /// Leave out files smaller than this, e.g. 500KB or 1GB.
    #[arg(long, value_name = "SIZE", default_value = "1MB", value_parser = parse_size)]
    min_size: u64,
    /// auto = MFT when elevated on NTFS, else walk.
    #[arg(long, value_enum, default_value_t = Method::Auto)]
    method: Method,
    /// Read with this many threads, 1 to 256 [default: up to 8 for a local disk, one per processor
    /// core for a network drive].
    #[arg(long, value_name = "N", value_parser = thread_count())]
    threads: Option<usize>,
    /// Groups of files listed.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Write every duplicate file to a CSV file.
    #[arg(long, value_name = "FILE")]
    csv: Option<PathBuf>,
    /// Do not show live progress on stderr.
    #[arg(long, short)]
    quiet: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        None => run_gui(Vec::new(), false, None),
        Some(Command::Gui { paths, compare: true, .. }) if paths.len() != 2 => {
            eprintln!("error: --compare needs exactly two paths");
            ExitCode::from(2)
        }
        Some(Command::Gui { paths, method, compare }) => run_gui(paths, compare, method),
        Some(Command::Scan(args)) => exit_code(run_scan(args)),
        Some(Command::Diff(args)) => exit_code(run_diff(args)),
        Some(Command::Duplicates(args)) => exit_code(run_duplicates(args)),
        Some(Command::CheckUpdate) => check_update(),
        Some(Command::Update) => install_update(),
    }
}

fn exit_code(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.is::<Cancelled>() => ExitCode::from(130),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn check_update() -> ExitCode {
    let current = update::Version::current();
    match update::check() {
        Ok(update::Outcome::Available(r)) => {
            println!("{} {} is available (you have {current}).", dirstat::APP_NAME, r.version);
            if r.installer.is_some() && update::installed() == Installed::Yes {
                println!("Run `{} update` to install it, or see {}", dirstat::APP_NAME, r.url);
            } else {
                println!("Download it from {}", r.url);
            }
        }
        Ok(update::Outcome::UpToDate(r)) => {
            println!("{} {current} is up to date (latest release: {}).", dirstat::APP_NAME, r.tag);
        }
        Ok(update::Outcome::NoReleases) => {
            println!("No releases have been published yet ({}).", update::releases_page());
        }
        Err(e) => {
            eprintln!("error: could not check for updates: {e:#}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Downloads the newest release's installer and starts it; the installer then replaces this copy.
fn install_update() -> ExitCode {
    let name = dirstat::APP_NAME;
    let current = update::Version::current();
    let release = match update::check() {
        Ok(update::Outcome::Available(r)) => r,
        Ok(update::Outcome::UpToDate(_)) => {
            println!("{name} {current} is up to date.");
            return ExitCode::SUCCESS;
        }
        Ok(update::Outcome::NoReleases) => {
            println!("No releases have been published yet ({}).", update::releases_page());
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: could not check for updates: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let installer = match &release.installer {
        Some(installer) if update::installed() == Installed::Yes => installer,
        _ => {
            println!("{name} {} is available (you have {current}).", release.version);
            match update::installed() {
                Installed::Yes => println!("It has no installer: download it from {}", release.url),
                Installed::ForAnotherAccount => {
                    println!("This copy was installed by another account: run `{name} update` from there, or download it from {}", release.url);
                }
                Installed::No if cfg!(windows) => {
                    println!("This copy wasn't installed with the installer: download the new version from {}", release.url);
                }
                Installed::No => println!("Download it from {}", release.url),
            }
            return ExitCode::FAILURE;
        }
    };
    let received = AtomicU64::new(0);
    let downloaded = std::thread::scope(|s| {
        let job = s.spawn(|| update::download(installer, &received));
        let show = std::io::stderr().is_terminal();
        while !job.is_finished() {
            if show {
                let percent = received.load(Ordering::Relaxed) * 100 / installer.size.max(1);
                eprint!("\rDownloading {name} {} ({})... {percent}%", release.version, format_size(installer.size));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if show {
            eprintln!();
        }
        job.join().expect("download thread")
    });
    let started = downloaded.and_then(|path| update::run_installer(&path, false).map(|()| path));
    match started {
        Ok(path) => {
            println!("Installing {name} {}: the installer shows its progress and closes when it's done.", release.version);
            println!("Its log: {}", update::installer_log(&path).display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: could not update: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_gui(paths: Vec<PathBuf>, compare: bool, method: Option<Method>) -> ExitCode {
    platform::detach_console_if_owned();
    match gui::run(paths, compare, method) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title(dirstat::APP_NAME)
                .set_description(format!("{e:#}"))
                .show();
            ExitCode::FAILURE
        }
    }
}

/// Does `work` on a thread of its own and returns its result as soon as it is there. Until then,
/// `status` is shown on stderr five times a second (unless `quiet`, or stderr isn't a terminal).
fn with_progress<T: Send>(
    quiet: bool,
    status: impl Fn() -> String,
    work: impl FnOnce() -> anyhow::Result<T> + Send,
) -> anyhow::Result<T> {
    let show = !quiet && std::io::stderr().is_terminal();
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        let worker = s.spawn(move || {
            let _ = tx.send(work());
        });
        let result = loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(result) => break result,
                Err(RecvTimeoutError::Timeout) if show => eprint!("\r\x1b[2K{}", status()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break Err(anyhow::anyhow!("the scan thread panicked")),
            }
        };
        if show {
            eprint!("\r\x1b[2K");
        }
        // A panic has been turned into the error above.
        let _ = worker.join();
        result
    })
}

fn run_scan(args: ScanArgs) -> anyhow::Result<()> {
    let progress = Progress::new();
    let status = || {
        let total = progress.records_total.load(Ordering::Relaxed);
        let records = (progress.records_done.load(Ordering::Relaxed) * 100)
            .checked_div(total)
            .map(|pct| format!("  MFT {pct}%"))
            .unwrap_or_default();
        format!(
            "{} files, {} folders, {}{}",
            format_count(progress.files.load(Ordering::Relaxed)),
            format_count(progress.dirs.load(Ordering::Relaxed)),
            format_size(progress.bytes.load(Ordering::Relaxed)),
            records
        )
    };
    let work = || match &args.paths[..] {
        [path] => saved::open_or_scan(path, args.method, args.threads, &progress),
        paths if paths.iter().any(|path| saved::is_file(path)) => {
            anyhow::bail!("a saved scan can't be combined with another location")
        }
        paths => {
            let tree = scan::with_threads(args.threads, || scan::scan_many(paths, args.method, &progress))?;
            Ok(Saved { tree, locations: paths.iter().map(|path| scan::normalize_root(path)).collect() })
        }
    };
    let Saved { mut tree, locations } = with_progress(args.quiet, status, work)?;
    tree.set_measure(args.by);

    let mut out = std::io::stdout().lock();
    let opts = ReportOptions { top: args.top, depth: args.depth, extensions: args.extensions, files: args.files };
    print_report(&tree, &opts, &mut out)?;
    if args.stats {
        let secs = tree.info.elapsed.as_secs_f64().max(1e-9);
        let root = tree.node(tree.root());
        let items = root.files + root.dirs;
        writeln!(out, "\nStatistics:")?;
        writeln!(out, "  method        {}", tree.info.method)?;
        writeln!(out, "  elapsed       {:.3} s", secs)?;
        writeln!(out, "  items         {} ({:.0}/s)", format_count(items), items as f64 / secs)?;
        let records = progress.records_total.load(Ordering::Relaxed);
        if records > 0 {
            writeln!(out, "  MFT records   {}", format_count(records))?;
            writeln!(out, "  bad records   {}", format_count(tree.info.bad_records))?;
        }
        writeln!(out, "  unreadable    {}", format_count(tree.info.unreadable))?;
        writeln!(out, "  tree nodes    {}", format_count(tree.arena_len() as u64))?;
    }
    if let Some(file) = args.save.map(saved::with_extension) {
        saved::save(&tree, &locations, &file).with_context(|| format!("could not save the scan to {}", file.display()))?;
        writeln!(out, "\nSaved the scan to {}", file.display())?;
    }
    if let Some(csv) = &args.csv {
        let file = std::io::BufWriter::new(std::fs::File::create(csv)?);
        export::write_csv(&tree, tree.root(), args.csv_depth, file)?;
        writeln!(out, "\nWrote {}", csv.display())?;
    }
    if let Some(json) = &args.json {
        let file = std::io::BufWriter::new(std::fs::File::create(json)?);
        export::write_json(&tree, tree.root(), args.json_depth, file)?;
        writeln!(out, "Wrote {}", json.display())?;
    }
    Ok(())
}

fn run_duplicates(args: DuplicatesArgs) -> anyhow::Result<()> {
    if let Some(file) = args.paths.iter().find(|path| saved::is_file(path)) {
        anyhow::bail!("{} is a file: only drives and folders can be searched, as their files have to be read", file.display());
    }
    let (scan_progress, progress) = (Progress::new(), duplicates::Progress::default());
    let scanned = AtomicBool::new(false);
    let status = || match scanned.load(Ordering::Relaxed) {
        true => progress.describe().0,
        false => format!("Scanning: {} files", format_count(scan_progress.files.load(Ordering::Relaxed))),
    };
    let work = || {
        scan::with_threads(args.threads, || {
            let tree = scan::scan_many(&args.paths, args.method, &scan_progress)?;
            scanned.store(true, Ordering::Relaxed);
            let found = duplicates::find(duplicates::candidates(&tree, args.min_size), &progress)?;
            Ok((tree, found))
        })
    };
    let (tree, found) = with_progress(args.quiet, status, work)?;

    let mut out = std::io::stdout().lock();
    print_duplicates(&tree, &found, args.top, &mut out)?;
    if let Some(csv) = &args.csv {
        let file = std::io::BufWriter::new(std::fs::File::create(csv)?);
        export::write_duplicates_csv(&tree, &found, file)?;
        writeln!(out, "\nWrote {}", csv.display())?;
    }
    Ok(())
}

fn run_diff(args: DiffArgs) -> anyhow::Result<()> {
    let [left, right] = [Progress::new(), Progress::new()];
    let side = |p: &Progress| {
        format!("{} files, {}", format_count(p.files.load(Ordering::Relaxed)), format_size(p.bytes.load(Ordering::Relaxed)))
    };
    let status = || format!("Left: {}   Right: {}", side(&left), side(&right));
    let work = || diff::compare([&args.left, &args.right], args.method, args.threads, [&left, &right], || {});
    let diff = with_progress(args.quiet, status, work)?;

    let mut out = std::io::stdout().lock();
    let opts = DiffReportOptions { top: args.top, depth: args.depth, files: args.files };
    print_diff_report(&diff, &opts, &mut out)?;
    if let Some(csv) = &args.csv {
        let file = std::io::BufWriter::new(std::fs::File::create(csv)?);
        export::write_diff_csv(&diff, file)?;
        writeln!(out, "\nWrote {}", csv.display())?;
    }
    Ok(())
}
