<img src="assets/icon.svg" alt="rust-dirstat icon" width="72">

# rust-dirstat

A WinDirStat-style disk usage analyzer for Windows and Linux, written in Rust. It scans drives or folders and shows where the space goes in three views:
- a directory tree;
- a breakdown by file type;
- a cushion-shaded treemap, where every file is a tile sized by its bytes and colored by its type.

![rust-dirstat showing a drive's folders, file types and treemap](docs/screenshots/main.png)

## Features

- **Fast NTFS scans** (Windows). Run as administrator, rust-dirstat reads the drive's Master File Table directly instead of walking folders, so even millions of files take seconds. Without admin rights it uses a parallel folder walk, and the status bar says why.
- **Results while it scans.** The tree, the file types and the treemap fill in as a scan runs, so you can start looking around right away.
- **Several drives at once.** Select drives and scan them together into one combined view.
- **Compare two drives or folders**, such as a disk and its backup. You see what is only on one side and what differs in size.
- **Save scans** and open them again later, or compare one with today to see what has grown.
- **Find duplicate files:** files with the same contents, wherever they are. Tick the copies you don't need and move them to the Recycle Bin in one go.
- **Size and size on disk.** Two columns show how much is in the files and how much of the disk they take up, which is less for compressed files or ones kept online. The order, the percentages and the treemap go by whichever you choose.
- **Linked views.** Clicking a tile selects it in the tree, and the reverse. Double-click a tile to zoom into it. Click a file type to highlight its tiles.
- **Adjustable columns.** Drag the line between two columns to move it. Double-click a line to get the default widths back.
- **File actions** (right-click): Open, Reveal in Explorer (or your file manager), Copy path, Rescan folder, Move to Recycle Bin (or Trash).
- **Export** to CSV or JSON, from the window or the command line.
- **Command-line mode** for scripts: a text report of the largest folders, files and file types.
- **Settings** for the theme, the update check and the number of scan threads. The window also remembers its size and layout.

| Zoomed into a folder, with `.jpg` files highlighted | Welcome screen with two drives selected |
|---|---|
| ![Treemap zoomed into Photos with .jpg tiles highlighted and a tooltip](docs/screenshots/file-types.png) | ![Welcome screen with drive list](docs/screenshots/welcome.png) |

*The screenshots show made-up example data.*

## Comparing two drives or folders

Click **↔ Compare…** and choose a left and a right location: a drive, a folder, or one of each. rust-dirstat scans both at the same time, then matches them item by item.

![A drive compared with its backup: differences in the tree, totals per kind, and a treemap of the bytes that differ](docs/screenshots/compare.png)

- **Matching:** items are matched by path. On Windows, upper and lower case make no difference; on Linux they do, as `A.txt` and `a.txt` are two files there.
- **What counts as different:**
  - Files are compared **by size**, so two files of the same size count as the same. Their contents aren't read.
  - A file and a folder with the same name count as two different items.
- **The table** lists only the items that differ, biggest difference first (for a folder, the bytes that differ inside it). Columns:
  - **Left** and **Right:** the sizes on each side;
  - **Difference:** right minus left;
  - **Status:** what changed.

  Tick **Show identical items in the table** to list everything.
- **The treemap** shows only the differences: a tile's area is the bytes that differ.

  | Color | Meaning |
  |---|---|
  | Red | Only in left |
  | Amber | Larger in left |
  | Blue | Only in right |
  | Cyan | Larger in right |

  Click a kind of difference in the side panel to highlight its tiles.
- **Right-click** an item to reveal it, or copy its path, on either side.
- **Rescan** compares the same two locations again.
- **Save** has an export to CSV, with one row per difference.

Either side can also be a [saved scan](#saved-scans): click **Saved scan…** next to it. That shows what has changed since, for example what has filled up a drive.

## Download

Everything is on the [Releases](https://github.com/joreeves/rust-dirstat/releases) page. `SHA256SUMS.txt` there has the checksums.

### Windows

Download either of these:
- **Installer (recommended):** `rust-dirstat-vX.Y.Z-windows-x64-setup.exe`.
  - Installs for your user account only, with no admin prompt. Admins can choose to install for all users.
  - Adds a Start menu entry and can add `rust-dirstat` to your PATH for terminal use.
  - Installing a newer version upgrades in place.
  - Uninstall from **Settings > Apps**.
  - Silent install: `setup.exe /VERYSILENT /TASKS="addtopath"`.
- **Portable zip:** `rust-dirstat-vX.Y.Z-windows-x64.zip`. Unzip it and run `rust-dirstat.exe`.

**PCs with an ARM processor**, such as a Snapdragon, have their own files: `…-windows-arm64-setup.exe` and `…-windows-arm64.zip`. To see which kind you have, look at **Settings > System > About > System type**. On Windows 11 the x64 version runs there too, only slower. To switch from that to the ARM version, run the ARM installer once: it replaces the x64 version and keeps your options, and later updates are for ARM too.

The files aren't code-signed, so Windows SmartScreen may warn the first time you run them.

### Linux

Download `rust-dirstat-vX.Y.Z-linux-x64.tar.gz`, unpack it and run the program in it:

```sh
tar -xzf rust-dirstat-vX.Y.Z-linux-x64.tar.gz
./rust-dirstat-vX.Y.Z-linux-x64/rust-dirstat
```

- **To run it from anywhere,** copy the `rust-dirstat` file to a folder on your PATH, such as `~/.local/bin`.
- **Systems:** 64-bit x86 with glibc 2.35 or newer, such as Ubuntu 22.04, Debian 12 or Fedora 36, and anything later. The window needs an X11 or Wayland desktop; the command line works without one.
- **If the window doesn't open** and the terminal says `libxkbcommon-x11.so could not be loaded`, install that library: `libxkbcommon-x11-0` on Ubuntu and Debian, `libxkbcommon-x11` on Fedora and Arch. Most X11 desktops already have it.
- **File dialogs** come from your desktop, through its portal (`xdg-desktop-portal`), or from `zenity` if there is none.

### Updates

When the window opens, rust-dirstat checks for a newer release in the background. If it finds one, the status bar says so:
- **Installed with setup.exe:** click **⬆ Update to vX.Y.Z**. The app downloads the new installer and closes. The installer then upgrades in place, keeping your options (such as the PATH entry), and opens the app again. **What's new** opens the release notes.
- **Portable copy (from the zip), or on Linux:** **⬆ Update available: vX.Y.Z** opens the release page, where you download the new version.
- **Restarted as administrator with another account:** you get the same link, because the installer updates the copy of the account it runs as. Open rust-dirstat normally to update it.

Also:
- **What the check sends:** one request to `api.github.com`, carrying only the app's name and version. Nothing is downloaded until you click **Update**.
- **When offline:** the check fails silently.
- **From a terminal:** `rust-dirstat check-update` checks; `rust-dirstat update` downloads and runs the installer (Windows).
- **If an update goes wrong:** the installer logs each step to `%TEMP%\rust-dirstat-update\setup.log`.
- **To turn the check off:** untick it under **⚙ Settings**, or set the environment variable `DIRSTAT_NO_UPDATE_CHECK=1`, which always wins.

## Usage

Run `rust-dirstat.exe` (`rust-dirstat` on Linux) to open the window.
- **Scan:** select one or more drives (or use **Open folder…**), then click **Scan selected drives**. **Scan all local drives** scans every drive in one go.
- **Combined view:** several drives appear side by side under one root (`C:\ + D:\`). A drive that can't be scanned is skipped, and the status bar says why.
- **Rescan** scans the same drives or folder again.
- **Fast scan** (Windows)**:** click **Restart as administrator** to use the MFT scan.
- **Drives you plug in later** are in the list when you come back to the window.
- **Drives on Linux** are the mounted local disks: `/`, and for example `/home` or a USB stick if they are separate. For a network share, use **Open folder…**.

While a scan runs, what it has found so far is already on screen, and the tree, the file types and the treemap keep growing until it is done:

![A scan in progress: the tree and treemap show the folders read so far](docs/screenshots/scanning.png)

- **Using it meanwhile:** you can select, expand, zoom and open things. Deleting and rescanning a folder wait until the scan has finished.
- **Folders not read yet** are shown dimmed, with a size of 0.
- **Cancel** stops the scan and discards what it found.
- **One folder or drive again:** right-click it and choose **Rescan this folder**. It is emptied and fills up again while it is read, and everything around it stays on screen. Here **Cancel** puts back what it held before.
- **MFT scans** also show how much of the file table they have read. It lists files in no particular order, so any folder can still grow until all of it has been read, which takes seconds.

### Saved scans

**💾 Save** in the toolbar has **Save scan…**, which writes the scan on screen to a `.dirstat` file, and **Open saved scan…**, which shows it again: the full tree, the file types and the treemap. A scan of a million files takes about 10 MB and opens in about a second.

- **It shows how things were.** The status bar says how old the scan is. **Open** and **Reveal** in the right-click menu go to what is in that place now, if there still is something.
- **Deleting and rescanning single folders are off,** because the disk may have changed since. **Rescan** scans the same drives or folder again.
- **To see what has changed since,** open the saved scan and click **↔ Compare…**. The saved scan and its location as it is now are already filled in.
- **Someone else's saved scan** opens too, also one from another system.
- **What is in the file:** the name and both sizes of every file and folder, and what was scanned when. No contents. Keep in mind that names can be private before you pass one on.
- **The format** is described at the top of [src/saved.rs](src/saved.rs). For other programs, export to CSV or JSON instead, also in the **Save** menu.

### Duplicate files

The **📑 Duplicates** tab above the tree finds files that have the same contents, whatever they are called and wherever they are in the scan. Choose how small a file may be (at first 1 MiB) and click **🔍 Find duplicates**.

![Duplicate photos and films in groups, with all but the oldest of each ticked](docs/screenshots/duplicates.png)

- **The list** has a group for each file that is there more than once. The one that wastes the most space comes first. Click a copy to see it in the treemap; right-click it to open or reveal it.
- **To get rid of copies,** tick them, or let **☑ Tick** do it: all but the oldest, or all but the newest, of each group. Then click **🗑 Move … to Recycle Bin**. It shows what is about to go and asks first.
- **One copy always stays.** The last one in a group can't be ticked. Right before a file goes, rust-dirstat checks that it and a copy that stays are still as they were when it read them. If not, the file is left alone, and the window says so.
- **How it compares:** only files of the same size are read, first how they begin (64 KB) and then, if that is the same, the rest. Two files count as the same if their SHA-256 is.
- **What it leaves out:**
  - the Windows folder (on Linux `/usr`, `/etc` and the other folders of the system) and the Recycle Bin;
  - files that are only kept online, as OneDrive does, and drives that a program provides, such as Google Drive's: reading those would download them;
  - empty files, and further names of a file that is listed already (hard links): deleting one of those frees nothing.
- **Programs can need their own copy of a file.** Leave the copies in the folders of programs and games alone.
- **How long it takes** depends on how much there is to read. The search can be cancelled, and everything but deleting and rescanning folders works meanwhile.
- **The Recycle Bin** still takes up the space until you empty it.

### Size or size on disk

**Measure by** in the toolbar decides which of the two sizes counts: for the order of the tree, the percentages, the file types and the areas in the treemap. The other one is dimmed in the tree. What the difference is, is under [How sizes are counted](#how-sizes-are-counted).

### Settings

**⚙ Settings** in the toolbar has these. Changes count right away.

| Setting | At first | |
|---|---|---|
| **Scan threads** | Automatic | How many folders are read at the same time. Automatic is up to 8 for a local disk, because more usually make it slower, and one per processor core for a network drive. A comparison reads each side with this many. A change counts from the next scan. |
| **Theme** | Same as the system | Or always light, or always dark. |
| **Updates** | On | Whether to [check for updates](#updates) when the window opens. |

The window also remembers which size to measure by, the scan method, its size, and the sizes of the panels and columns.

- **Where they are:** in `%APPDATA%\rust-dirstat\settings.json`, or `~/.config/rust-dirstat/settings.json` on Linux. Delete that file to start afresh. Uninstalling leaves it there.
- **With two windows open,** the one that saves last wins. Each saves when a setting changes and when it closes.
- **The commands** `scan`, `diff` and `duplicates` don't use them, so a script does the same for everyone. They have `--threads N` instead.

### Command line

From a terminal:

```powershell
rust-dirstat gui D:\Projects             # open the window and scan right away
rust-dirstat gui C:\ D:\                 # several drives/folders in one view
rust-dirstat gui --compare D:\ E:\Backup # open the window comparing two locations
rust-dirstat gui before.dirstat          # open a saved scan

rust-dirstat scan D:\Projects            # text report
rust-dirstat scan C:\ D:\ --top 10       # one report covering both drives
rust-dirstat scan C:\ --depth 2 --files 20 --extensions 10 --stats
rust-dirstat scan D:\ --by disk           # go by how much of the disk the files take up
rust-dirstat scan D:\ --csv d.csv --json d.json --json-depth 3
rust-dirstat scan D:\ --save before.dirstat   # save the scan, to open or compare it later
rust-dirstat scan before.dirstat         # report on a saved scan

rust-dirstat diff D:\ E:\Backup          # compare two drives/folders (alias: compare)
rust-dirstat diff D:\Photos E:\Photos --depth 2 --files 20 --csv differences.csv
rust-dirstat diff before.dirstat D:\     # what has changed since that scan

rust-dirstat duplicates D:\Photos        # list files with the same contents; deletes nothing
rust-dirstat duplicates D:\ E:\ --min-size 10MB --csv duplicates.csv

rust-dirstat check-update                # is there a newer release?
rust-dirstat update                      # install it (copies installed with setup.exe)
rust-dirstat --version
```

On Linux the commands are the same, with paths such as `/home/me/projects`.

`--method auto|mft|walk` (there is only the walk on Linux):
- `auto` uses the MFT when it can and otherwise falls back to the walk, saying why (for example `MFT unavailable: not elevated`).
- `mft` fails instead of falling back.
- `walk` always walks folders.
- Without it, `scan`, `diff` and `duplicates` use `auto`, and the window uses the method you chose in it last.

`--threads N` (for `scan`, `diff` and `duplicates`) reads with N threads, from 1 to 256, instead of as many as suit the disk.

### Keys

In the tree:
- **↑/↓** move the selection.
- **→/←** expand or collapse a folder. **←** on a file selects its parent.
- **Home/End** jump to the first or last row.
- **Enter** opens a file or expands a folder.
- **Delete** asks before moving the item to the Recycle Bin (Trash on Linux).

In the list of duplicates, **↑/↓** go from file to file, **Space** ticks one and **Enter** opens it.

## How sizes are counted

- **Size** is how much is in a file: what Explorer calls *Size*.
- **On disk** is how much of the disk it takes up. Usually that is a little more, because a disk is handed out in clusters (often 4 KB). It is less for:
  - compressed files, also those that Windows compresses as programs (`compact /exe`);
  - sparse files, such as many virtual disks;
  - files kept online by OneDrive and the like, which take up nothing until they are downloaded.
- **Comparisons** always go by the size.
- **Hard links** count once per link in both sizes, so the MFT and walk scans give the same totals. That is why `C:\Windows` seems to take up more than it does: many of its files are in there twice.
- **Network drives:** if the server doesn't say how much a file takes up, its size counts.
- **Folders themselves** don't count, only the files in them.
- **Symlinks, junctions and mount points** are listed as zero-size entries and never followed. So on Linux, a scan of `/` covers that one filesystem: not `/proc` or `/sys`, other disks or network shares. To see those, scan them too, or on their own. rust-dirstat refuses to delete a folder that something is mounted in.
- **Names that aren't valid Unicode** (possible on Linux) are shown with `�` in place of the bad characters. Their sizes count, but they can't be opened or deleted from rust-dirstat.
- **MFT whole-drive scans:**
  - NTFS metadata files (`$MFT`, `$LogFile`, `$Extend\…`) appear under `<NTFS metadata>`.
  - Files whose parent folder is missing or stale appear under `<Orphaned>`.
  - The MFT is read as it is on disk, so changes from the last few seconds may not show up yet.

## Building from source

```powershell
cargo build --release
# binary: target\release\rust-dirstat.exe (target/release/rust-dirstat on Linux)
```

Requires Rust 1.95+ (edition 2024). On Linux it also needs a C compiler such as gcc, and on Windows on ARM `clang`, from [LLVM](https://releases.llvm.org/) or the Visual Studio installer. Windows (x64 and ARM) and Linux are built and tested for every change. The MFT scanner is Windows-only.

## Tests

```powershell
cargo test                        # unit, integration and headless GUI tests (egui_kittest)
cargo clippy --all-targets -- -D warnings
```

**MFT parser tests** need no admin rights:
- They feed the parser hand-built FILE records, plus a small in-memory NTFS volume image.
- The image checks that reads are aligned. It covers a fragmented `$MFT`, an `$ATTRIBUTE_LIST`, extension records, junctions, and records past the initialized size.
- Made-up volumes with everything out of the ordinary (stale and circular references, hard links, split records) are read in random order, and must always give the same tree.
- The parser is also fuzzed.

**Real-data comparisons.** Three further tests run the MFT scanner on real files, so they need an **elevated** terminal. The Windows runner on GitHub has one, so they run for every change:

```powershell
cargo test --release --test mft_admin -- --ignored --nocapture
```

- **Fixture comparison:** builds a set of test files (hard links, alternate streams, compressed and sparse files, a junction, Unicode names, deep nesting), then requires both scans to match exactly, and to match what each file says about itself.
- **System32 comparison:** scans `C:\Windows\System32` both ways and allows at most 0.1% of entries to differ in either size. For files that Windows is writing to, which a walk sees with old sizes, it asks for the sizes of the file itself.
- **Whole drive:** scans the system drive, and checks that files are reported while the MFT is still being read.

**Screenshots.** The README screenshots are rendered by a headless test from made-up data. To regenerate them after a UI change:

```powershell
cargo test --lib readme_screenshots -- --ignored   # writes docs/screenshots/*.png
```

## Versions and releases

- **Version numbers** follow [Semantic Versioning](https://semver.org/). The version in `Cargo.toml` is the single source: `rust-dirstat --version` and the window title both show it.
- **Changelog:** each pull request adds its user-visible changes under **Unreleased** in [CHANGELOG.md](CHANGELOG.md). A release turns those notes into its own section.
- **Builds:** the [Build and release](.github/workflows/release.yml) workflow runs on every pull request and every push to `main`:
  - runs clippy, the tests (on Windows also those of the MFT scanner on the runner's own disk) and a release build, on Windows (x64 and ARM) and on Linux (in an Ubuntu 22.04 container, so that the program also runs on older systems);
  - builds the tar.gz for Linux, unpacks it and checks that the program scans and opens its window;
  - builds the zips and the installers (from [installer/rust-dirstat.iss](installer/rust-dirstat.iss), using a pinned Inno Setup 6);
  - on the Windows runners, installs the latest published release, upgrades it to this build, reinstalls and uninstalls, checking each step. On ARM that release is the x64 version, so this also checks switching from one to the other;
  - attaches the packages to the run as artifacts.

**Releases are automatic.** Merging a pull request that changes the app publishes a new release; there's nothing to run by hand. The run on `main`:

1. picks the version (see [scripts/release-plan.ps1](scripts/release-plan.ps1)):
   - the next **minor** version (0.2.0 → 0.3.0) when the Unreleased notes have an **Added** section;
   - otherwise the next **patch** version (0.3.0 → 0.3.1);
   - or the version in `Cargo.toml`, if a pull request set it higher by hand (for example 1.0.0);
2. builds and checks that version as above;
3. commits it to `main` as **Release vX.Y.Z** (`Cargo.toml`, `Cargo.lock`, and the notes moved under a dated heading in the changelog), and tags that commit;
4. publishes the GitHub release with the installers, the zips, the tar.gz, `SHA256SUMS.txt` and the changelog notes.

Merges that only touch docs, the workflow or scripts are built but not released. A pull request's run summary says what merging it would release. Installed copies see new releases through the update check.

To build the installer locally, install [Inno Setup 6](https://jrsoftware.org/isinfo.php) and run `ISCC.exe /DAppVersion=X.Y.Z installer\rust-dirstat.iss` after `cargo build --release`. On a PC with an ARM processor, add `/DArch=arm64`. The setup file is written to `dist\`.

## Code map

| Path | What it does |
|---|---|
| `src/model.rs` | Arena tree (`Tree`, `NodeId`), 32 bytes per item plus its name: bottom-up totals of both sizes, largest-first order by either of them, per-extension stats, growing a folder at a time during a scan, removing an item after a delete, emptying a folder for a rescan |
| `src/scan/folder.rs` | Lists one folder with the sizes of its files. On Windows it asks the system directly, because the standard library leaves out the size on disk |
| `src/scan/walk.rs` | Parallel folder walker (rayon), which reports each folder as soon as it has read it. It reads a local disk with at most 8 threads, because more make it slower |
| `src/scan/assemble.rs` | Builds the tree from what a running scan of either kind reports, placing several drives side by side, or fills one folder of a tree that is read again. The window uses it to show a scan while it runs |
| `src/scan/mft/` | Raw MFT reader. `boot`, `fixup`, `runs`, `record` and `chunk` are pure parsers that never panic on bad data. `io` does the aligned volume reads and finds the `$MFT`, even when it's fragmented through `$ATTRIBUTE_LIST`. `index` joins the records into folders while the reading goes on, and reports each item as soon as its place is known. |
| `src/treemap/` | Squarified layout, from a compact outline of the tree that is kept between redraws, and van Wijk cushion shading into an RGBA buffer on all cores |
| `src/gui/` | eframe app. `mod.rs` holds its state and puts each frame together |
| `src/gui/scan_job.rs`, `open_job.rs`, `compare.rs`, `jobs.rs`, `duplicates_job.rs`, `updates.rs`, `dialogs.rs` | What runs in the background: scans, opening saved ones, comparisons, deletes, saves and exports, the search for duplicates, updating the app, and file dialogs |
| `src/gui/task.rs` | Runs a piece of work on a thread and hands its result to a later frame |
| `src/gui/toolbar.rs`, `screens.rs`, `settings.rs` | The toolbar and status bar; the welcome and progress screens; the Settings dialog |
| `src/gui/tree_view.rs`, `ext_view.rs`, `duplicates_view.rs`, `diff_view.rs`, `columns.rs` | The tables: the tree, the file types, the duplicates and a comparison. `columns.rs` sizes their columns and moves the lines between them |
| `src/gui/treemap_view.rs` | The treemap panel, which is rendered on a background thread and uploaded as a texture |
| `src/diff.rs` | Comparing two scans: matches the trees by path into one tree sized by the bytes that differ, with per-item left/right sizes and status |
| `src/duplicates/` | Finding files with the same contents (`find.rs`) and deleting copies safely (`delete.rs`). `mod.rs` has the groups and the rule that one copy always stays |
| `src/export.rs`, `src/cli.rs` | CSV/JSON writers and the text reports |
| `src/saved.rs` | Saved scans: the format of the file, and reading it without trusting anything in it |
| `src/settings.rs` | What the window remembers, and the file it is in |
| `src/update.rs` | Update check against the latest GitHub release; downloads and starts its installer |
| `src/platform.rs`, `src/platform/windows.rs`, `src/platform/linux.rs` | What differs between Windows and Linux: drives and mount points, admin rights, opening files, and the names for things |
| `installer/rust-dirstat.iss` | Inno Setup script for the installer |
| `assets/` | App icon: `icon.svg` (with `icon-small.svg` for 16–24 px) is the source; `rust-dirstat.ico` and `icon-256.png` are generated from it by `cargo run --example make_icon` |
| `build.rs` | Embeds the icon and version details in `rust-dirstat.exe` |
| `.cargo/config.toml` | Builds the C runtime into `rust-dirstat.exe`, so that it also starts where that isn't installed |

## License

[MIT](LICENSE)
