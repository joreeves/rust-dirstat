# Changelog

All notable changes to rust-dirstat are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Find duplicate files.** The new tab **📑 Duplicates** above the tree finds files with the same
  contents, whatever they are called and wherever they are in the scan. What wastes the most space
  comes first.
- **Move copies to the Recycle Bin in one go.** Tick the ones you don't need, or all but the oldest or
  the newest of each group. One copy always stays, and a file that has changed since the search is
  left alone.
- Nothing is downloaded for it: files that are only kept online are left out, and so are drives like
  Google Drive's. So are the Windows folder and the Recycle Bin.
- `rust-dirstat duplicates` lists them in the terminal, and with `--csv` in a file. It deletes nothing.
- **A version for Windows on ARM**, with its own installer and zip (`…-windows-arm64…`). It is faster
  there than the x64 version. Running the ARM installer once switches an x64 copy over; after that,
  updates are for ARM too.

### Fixed

- The Windows version also starts on a PC without Microsoft's Visual C++ runtime. It said that
  `VCRUNTIME140.dll` was not found.

## [0.10.0] - 2027-01-01

### Added

- **Saved scans.** **💾 Save > Save scan…** writes the scan on screen to a `.dirstat` file, and **Open
  saved scan…** shows it again later, with its tree, file types and treemap. The status bar says how
  old it is. Nothing can be deleted from a saved scan until you rescan, because the disk may have
  changed since.
- **See what has changed since.** **↔ Compare…** also takes a saved scan on either side. From a saved
  scan on screen, it suggests comparing it with the same location as it is now.
- `scan` has `--save FILE`, and `gui`, `scan` and `diff` accept a saved scan in place of a drive or
  folder.

### Changed

- **💾 Export** in the toolbar is now **💾 Save**. The exports to CSV and JSON are in there too.

## [0.9.0] - 2026-12-30

### Added

- **Size on disk.** The tree has a new column, **On disk**, with how much of the disk the files take
  up. That is less than their size if they are compressed, sparse or kept online (OneDrive).
- **Measure by** in the toolbar: whether the order, the percentages, the file types and the treemap
  go by the size or by the size on disk. The window remembers it.
- `scan` has `--by size|disk` for the same. The CSV export has a new last column, `on_disk_bytes`,
  and the JSON export has `on_disk`.

### Changed

- Walking folders is faster on Windows: by about 20% for `C:\Windows` and 10% for a folder of source
  code.

## [0.8.2] - 2026-12-29

### Changed

- **An MFT scan now also shows what it has found while it runs.** The tree, the file types and the
  treemap keep growing until it is done, as they already did for a scan that walks the folders.
  Until now there was only a progress bar.
- It reads the file table from front to back and with the number of threads that **⚙ Settings**
  shows. That suits hard disks better, and leaves more of the computer free.
- Growing the tree on screen takes less work, and the window catches up faster when a scan is
  ahead of it.

### Fixed

- A file on an NTFS drive whose name isn't valid Unicode can no longer be opened or deleted from an
  MFT scan, just like from a folder walk: the name shown could be that of another file.

## [0.8.1] - 2026-12-29

### Fixed

- The highlighted row in the tables no longer flickers when the mouse pointer crosses the lines
  between the columns or the arrow that opens a folder. It was most visible in a maximized window,
  where a row is widest.
- The treemap's tooltip no longer jumps around the pointer when it moves from tile to tile near the
  bottom of the window, and long paths in it no longer wrap into a narrow column.

## [0.8.0] - 2026-12-26

### Added

- **⚙ Settings** in the toolbar: the theme (light, dark or the same as the system), whether to check
  for updates when the window opens, and how many threads a scan uses.
- The window remembers its size, the sizes of its panels and columns, and the scan method.
- `scan` and `diff` have `--threads N`, to read with that many threads instead of as many as suit
  the disk.

### Changed

- `rust-dirstat gui` without `--method` uses the scan method that was chosen in the window last.

### Fixed

- After the system switches between light and dark, dragging over a label no longer selects its text.

## [0.7.3] - 2026-12-26

### Fixed

- A delete or an export that stops unexpectedly is reported, and no longer keeps folders from being
  rescanned until the window is opened again.

## [0.7.2] - 2026-12-26

### Changed

- Scanning a local disk is faster on computers with many processor cores: by about a third for a
  folder of source code, and by about 15% for `C:\Windows`. A scan now reads a local disk with at
  most 8 threads, because more of them slow each other down. Network drives still get all of them.
- The `scan` and `diff` commands no longer lose time while their threads wait for each other.
- The window needs about a sixth less memory while it scans, and reserves about a quarter less.

## [0.7.1] - 2026-12-26

### Fixed

- While a dialog or menu is open, keys no longer reach the tree behind it. In the question whether
  to move a file to the Recycle Bin, Enter used to open that file.
- Folders nested about a thousand levels deep no longer crash rust-dirstat when it scans them or
  exports them as JSON.
- Typing the address of a slow or missing server in the Compare dialog no longer freezes the window.
- The list of drives is up to date when you come back to the window: a drive plugged in after the
  start appears, and free space is current. A slow disk no longer delays the window at the start.
- A scan goes on in a minimized window. It used to wait until the window was opened again, and
  what it had found took up more and more memory.
- A long path in the status bar is shortened, instead of pushing messages and the update button out
  of the window.
- The Delete key no longer offers to delete a whole drive in a view of several drives. (It was
  refused in the end.)
- A folder that can only be read in part counts as unreadable, so that you can see that its size is
  too low. This happens on Linux, with folders that list their files but keep the rest to themselves.
- After **Restart as administrator** with another account, the window no longer offers to update
  this copy: the installer would have added a second one for that account.

## [0.7.0] - 2026-12-24

### Added

- rust-dirstat runs on Linux. Each release now has a `linux-x64.tar.gz` for 64-bit x86 systems with
  glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 and later). It does what the Windows version
  does, except for the fast MFT scan and updating itself. Some things work the way they do on Linux:
  - The drives to choose from are the mounted local disks, such as `/` and `/home`.
  - A scan stays on the disk it started on. What is mounted in a folder (other disks, network
    shares, `/proc`) is listed, but not followed.
  - Comparing takes `A.txt` and `a.txt` for two files.
  - Deleting moves items to the trash.
  - Files whose names aren't valid Unicode are counted, but can't be opened or deleted.

## [0.6.8] - 2026-12-24

### Changed

- Scan results take up less memory. A scan of 1.9 million files and folders now needs 126 MB at
  most instead of 252 MB. Where names are long, as in `C:\Windows`, it saves about a quarter.

## [0.6.7] - 2026-12-24

### Changed

- `rust-dirstat diff` lists file differences of the same size in the order of the results, as
  `rust-dirstat scan` does with its largest files.

## [0.6.6] - 2026-12-24

### Fixed

- The window no longer freezes for a moment when a delete finishes, when you rescan a folder, or
  when you start a new scan after a big one. With 1.7 million files on screen:
  - Taking a deleted file out of the results took about 0.13 seconds and is now immediate.
    Emptying a big folder for a rescan takes a third to half of the time it did.
  - If the treemap was being drawn at that moment, all results were copied first, which took
    another 0.3 seconds. Now the change waits until the drawing is done.
  - The old results are freed in the background.

## [0.6.5] - 2026-12-23

### Fixed

- Deleting an item or rescanning a folder while a file type is highlighted no longer moves the
  highlight to another type. That happened when it changed the order of the types by size.
- A JSON export that runs out of disk space right at the end now reports the error. It used to
  say the export was done although the end of the file was missing.
- `rust-dirstat scan` and `rust-dirstat diff` return as soon as they are done, instead of up to
  0.2 seconds later.

## [0.6.4] - 2026-12-23

### Changed

- **Rescan this folder** (right-click) now shows the folder while it is being read, the way a
  scan does. Until now nothing changed on screen before it was done, which for a whole drive
  in a combined view meant a long wait with only "Rescanning D:\…" in the status bar.
  - The folder is emptied and fills up again as it is read. The tree, the file types and the
    treemap follow, and everything around the folder stays on screen.
  - Progress and **Cancel** are shown above the tree. Cancelling puts back what the folder
    held before.
  - As during any scan, deleting and rescanning wait until it has finished. It also waits
    itself while a delete or an export is still running.
  - On the top folder of the view it is now a scan like any other, so it uses the MFT scan
    when that is available.

## [0.6.3] - 2026-12-14

### Changed

- The treemap now follows its panel while you resize it, instead of stretching the old image
  and redrawing after you stop:
  - It used to wait until the size had been still for 150 ms before drawing again. That wait
    is gone.
  - Drawing again is much faster, so it keeps up. For a folder with 630,000 files it took
    about 160 ms and now takes about 25 ms (on a 64-core machine; part of the gain comes from
    drawing on all cores, so it is smaller with fewer).
  - The same goes for resizing the window, and zooming in and out is quicker too.

  The image itself is unchanged. To do this, rust-dirstat keeps a compact copy of the sizes
  next to the scan results, which takes about 24 bytes of memory per file and folder.

## [0.6.2] - 2026-12-14

### Fixed

- Column widths can be changed again. Dragging the line between two columns used to make a
  column jump to its widest or its narrowest, while the line itself stayed where it was. Now:
  - The line follows the mouse. The column on one side gets wider and the one on the other
    side narrower; nothing else moves.
  - A column that is as narrow as it gets passes the push on to the next column.
  - Double-clicking a line puts the columns back to their default widths.
  - This works the same in the folder tree, the comparison table and the file types list
    (whose columns couldn't be resized before).
  - Columns no longer have a widest width. If the window gets too narrow for the widths you
    chose, the columns shrink to fit and get their widths back when there is room again.

## [0.6.1] - 2026-12-01

### Fixed

- Clicking **Update** no longer fails now and then with "could not start …-setup.exe: The
  request is not supported" (or "The handle is invalid"). **Reveal in Explorer** could fail
  the same way. When the app is started from the Start menu it hides its console window, and
  it then started other programs with what was left of that console. Whether that worked
  depended on what Windows had reused those leftovers for, so it changed from one start of
  the app to the next.

  Versions up to 0.6.0 still have this problem, so their **Update** button can fail. If it
  does, close rust-dirstat, open it again and click **Update** once more; or run
  `rust-dirstat update` in a terminal; or download the installer from the
  [releases page](https://github.com/joreeves/rust-dirstat/releases).

## [0.6.0] - 2026-12-01

### Added

- Scans show their results while they run. As soon as the first folder has been read, the
  tree, the file types and the treemap appear and keep growing until the scan is done:
  - You can already select, expand, zoom and open things. Deleting and rescanning a folder
    wait until the scan has finished.
  - Folders the scan hasn't read yet are shown dimmed.
  - Progress and **Cancel** stay on screen above the tree.

  This applies to scans that walk the folders. An MFT scan reads the whole file table before
  it knows any folder's contents, so it still shows a progress bar (and takes seconds).

### Fixed

- A folder rescan or a delete that finishes after you started a new scan no longer changes
  the new scan's results.

## [0.5.1] - 2026-11-30

### Fixed

- Updates no longer stall at "Finishing installation…" with the installer window left open.
  At the end of every install, the installer told all running programs that PATH had changed,
  then waited on each one to answer. One slow program could hold it there for minutes. Now
  it does that only when the install actually adds or removes the PATH entry, which updates
  never do.
- The installer started by an update writes a log to
  `%TEMP%\rust-dirstat-update\setup.log`, so a failed update can be looked into.

## [0.5.0] - 2026-11-11

### Added

- Compare two drives or folders, for example a disk and its backup. Click **↔ Compare…**,
  choose the two locations, and rust-dirstat scans both at once. It then shows:
  - what is only on one side and what differs in size, with the sizes on each side;
  - totals for each kind of difference;
  - a treemap of just the bytes that differ, colored by how they differ.

  Items are matched by path, and files are compared by size. Right-click an item to reveal it
  or copy its path on either side. You can export the differences to CSV. From a terminal,
  `rust-dirstat diff LEFT RIGHT` prints the same comparison as a report.

## [0.4.0] - 2026-11-10

### Added

- Updates install themselves. When a newer release is out, a copy installed with setup.exe
  shows **Update to vX.Y.Z** in the status bar. Clicking it downloads the installer, closes
  the app, upgrades it (keeping your options) and opens it again. `rust-dirstat update` does
  the same from a terminal. Portable copies still link to the release page.

## [0.3.0] - 2026-11-09

### Added

- An app icon: treemap blocks in rust, copper and amber. It shows on the window and taskbar,
  on `rust-dirstat.exe` in File Explorer, on the Start menu shortcut and on the installer.
- Version details on `rust-dirstat.exe` (shown in its Properties and in Task Manager).

### Fixed

- The hover highlight no longer trails the mouse pointer. The window now shows each frame as
  soon as it is drawn, instead of waiting for the display's next refresh. This matters most
  over Remote Desktop, where the display refreshes only about 30 times a second.
- Mouse-wheel scrolling moves the lists a full step at once, instead of easing in over several
  frames while the highlight lags behind.
- The treemap no longer lumps a folder's smallest files into one tile that looked like a single
  file but selected the folder. Every file now has its own tile, however small, so pointing at
  one shows and selects that file.

## [0.2.0] - 2026-11-09

### Changed

- The command and executable are now `rust-dirstat` (`rust-dirstat.exe`), matching the app's
  name. For example, `dirstat scan C:\` is now `rust-dirstat scan C:\`.
- Upgrading with the installer removes the old `dirstat.exe`. The Start menu shortcut and
  the PATH entry carry over.

## [0.1.0] - 2026-11-08

First release.

### Added

- Window with a directory tree (size, % of parent, file and folder counts), a file-type list
  and a cushion-shaded treemap colored by file type.
- Fast scans of whole NTFS drives by reading the Master File Table directly when run as
  administrator. Otherwise a parallel folder walk is used, and the reason is shown.
- Scan several drives at once: select them on the welcome screen or in the Drives menu, then
  click Scan selected drives (or Scan all local drives). They appear side by side in one view.
- Treemap: hover for details, click to select, double-click to zoom in, and click a file type
  to highlight its tiles.
- Right-click actions: Open, Reveal in Explorer, Copy path, Rescan folder, Move to Recycle Bin.
- Export to CSV or JSON.
- Command-line mode (`dirstat scan`) that prints a report and can export CSV or JSON.
- Installer (`rust-dirstat-vX.Y.Z-windows-x64-setup.exe`): per-user install without admin
  rights, Start menu shortcut, optional PATH entry, in-place upgrades and an uninstaller. A
  portable zip is also published.
- Update check: the window checks GitHub for a newer release at startup and links to it from
  the status bar. `dirstat check-update` does the same from a terminal. Set
  `DIRSTAT_NO_UPDATE_CHECK=1` to turn it off.

[Unreleased]: https://github.com/joreeves/rust-dirstat/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/joreeves/rust-dirstat/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/joreeves/rust-dirstat/compare/v0.8.2...v0.9.0
[0.8.2]: https://github.com/joreeves/rust-dirstat/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/joreeves/rust-dirstat/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/joreeves/rust-dirstat/compare/v0.7.3...v0.8.0
[0.7.3]: https://github.com/joreeves/rust-dirstat/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/joreeves/rust-dirstat/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/joreeves/rust-dirstat/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/joreeves/rust-dirstat/compare/v0.6.8...v0.7.0
[0.6.8]: https://github.com/joreeves/rust-dirstat/compare/v0.6.7...v0.6.8
[0.6.7]: https://github.com/joreeves/rust-dirstat/compare/v0.6.6...v0.6.7
[0.6.6]: https://github.com/joreeves/rust-dirstat/compare/v0.6.5...v0.6.6
[0.6.5]: https://github.com/joreeves/rust-dirstat/compare/v0.6.4...v0.6.5
[0.6.4]: https://github.com/joreeves/rust-dirstat/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/joreeves/rust-dirstat/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/joreeves/rust-dirstat/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/joreeves/rust-dirstat/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/joreeves/rust-dirstat/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/joreeves/rust-dirstat/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/joreeves/rust-dirstat/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/joreeves/rust-dirstat/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/joreeves/rust-dirstat/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/joreeves/rust-dirstat/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/joreeves/rust-dirstat/releases/tag/v0.1.0
