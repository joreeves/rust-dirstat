//! What the window remembers from one start to the next: the settings from its dialog, the scan
//! method and how it is laid out. They are in `settings.json`, in the folder where the account
//! keeps such files.
//!
//! Only the window uses them. The `scan` and `diff` commands do the same for everyone.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use eframe::egui::ThemePreference;
use serde_json::{Value, json};

use crate::model::Measure;
use crate::scan::{MAX_THREADS, Method};

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// How many threads a scan reads with. (`None`: as many as suit the disk.)
    pub threads: Option<usize>,
    /// Whether to look for a newer release when the window opens.
    pub check_for_updates: bool,
    pub theme: ThemePreference,
    pub method: Method,
    /// Which size of the files the window goes by.
    pub measure: Measure,
    pub layout: Layout,
}

/// How the window is laid out, with sizes in points. What is `None` hasn't been on screen yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// The width and height of the window while it isn't maximized.
    pub window: Option<[f32; 2]>,
    pub maximized: bool,
    /// How much of the height the treemap gets, from 0 to 1.
    pub treemap: Option<f32>,
    /// The width of the panel with the file types.
    pub types: Option<f32>,
    /// The width of the panel that sums up a comparison.
    pub differences: Option<f32>,
    /// The widths of the columns after the first one, by the name of the table.
    pub columns: BTreeMap<String, Vec<f32>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            threads: None,
            check_for_updates: true,
            theme: ThemePreference::System,
            method: Method::Auto,
            measure: Measure::Size,
            layout: Layout::default(),
        }
    }
}

/// The themes to choose from.
pub const THEMES: [ThemePreference; 3] = [ThemePreference::System, ThemePreference::Light, ThemePreference::Dark];

/// Longest that anything in the window can sensibly be.
const MAX_POINTS: f64 = 20_000.0;

impl Settings {
    /// Reads what [`Self::to_json`] wrote. Everything that is missing or makes no sense is as it
    /// is by default.
    fn from_json(json: &Value) -> Self {
        let points = |value: &Value| value.as_f64().filter(|v| (1.0..=MAX_POINTS).contains(v)).map(|v| v as f32);
        let widths = |value: &Value| value.as_array()?.iter().map(points).collect::<Option<Vec<f32>>>();
        let (window, panels, tables) = (&json["window"], &json["panels"], json["columns"].as_object());
        let default = Self::default();
        Self {
            threads: json["threads"].as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| (1..=MAX_THREADS).contains(n)),
            check_for_updates: json["check_for_updates"].as_bool().unwrap_or(default.check_for_updates),
            theme: json["theme"].as_str().and_then(|name| THEMES.into_iter().find(|t| t.name() == name)).unwrap_or(default.theme),
            method: json["method"].as_str().and_then(|name| Method::from_str(name, true).ok()).unwrap_or(default.method),
            measure: json["measure"].as_str().and_then(|name| Measure::from_str(name, true).ok()).unwrap_or(default.measure),
            layout: Layout {
                window: points(&window["width"]).zip(points(&window["height"])).map(<[f32; 2]>::from),
                maximized: window["maximized"].as_bool().unwrap_or(false),
                treemap: panels["treemap"].as_f64().filter(|share| (0.0..=1.0).contains(share)).map(|share| share as f32),
                types: points(&panels["file_types"]),
                differences: points(&panels["differences"]),
                columns: tables.into_iter().flatten().filter_map(|(name, value)| Some((name.clone(), widths(value)?))).collect(),
            },
        }
    }

    fn to_json(&self) -> String {
        let points = |size: f32| size.round() as i64;
        let layout = &self.layout;
        let columns: BTreeMap<_, Vec<_>> =
            layout.columns.iter().map(|(name, widths)| (name, widths.iter().copied().map(points).collect())).collect();
        let json = json!({
            "threads": self.threads.map_or(json!("automatic"), |n| json!(n)),
            "check_for_updates": self.check_for_updates,
            "theme": self.theme.name(),
            "method": self.method.to_string().to_lowercase(),
            "measure": self.measure.to_possible_value().map(|value| value.get_name().to_owned()),
            "window": {
                "width": layout.window.map(|[width, _]| points(width)),
                "height": layout.window.map(|[_, height]| points(height)),
                "maximized": layout.maximized,
            },
            "panels": {
                "treemap": layout.treemap.map(|share| (f64::from(share) * 10_000.0).round() / 10_000.0),
                "file_types": layout.types.map(points),
                "differences": layout.differences.map(points),
            },
            "columns": columns,
        });
        format!("{json:#}\n")
    }
}

/// The settings and the file they are kept in.
#[derive(Default)]
pub struct Store {
    pub settings: Settings,
    file: Option<PathBuf>,
    /// The settings as they were last read or written.
    saved: String,
}

impl Store {
    /// Reads the settings from `file`. If there is no such file, or it is damaged, they are the
    /// default ones.
    pub fn open(file: Option<PathBuf>) -> Self {
        let text = file.as_ref().and_then(|file| fs::read_to_string(file).ok()).unwrap_or_default();
        // Some editors put a byte order mark in front of the text.
        let json = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
        let settings = Settings::from_json(&json);
        Self { saved: settings.to_json(), settings, file }
    }

    /// Writes the settings to the file, unless they are still as they were read or written last.
    pub fn save(&mut self) -> io::Result<()> {
        let text = self.settings.to_json();
        if text != self.saved {
            let file = self.file.as_deref().ok_or_else(|| io::Error::new(ErrorKind::NotFound, "there is no folder for them"))?;
            replace(file, &text)?;
            self.saved = text;
        }
        Ok(())
    }
}

/// Where the settings of this account are. `None` if the system doesn't say where such files go.
pub fn default_file() -> Option<PathBuf> {
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|path| path.is_absolute());
    let settings = if cfg!(windows) {
        folder("APPDATA")
    } else {
        folder("XDG_CONFIG_HOME").or_else(|| folder("HOME").map(|home| home.join(".config")))
    };
    Some(settings?.join(crate::APP_NAME).join("settings.json"))
}

/// Puts `text` in `file` in one go: whatever happens meanwhile, the file has either its old
/// contents or all of the new ones.
fn replace(file: &Path, text: &str) -> io::Result<()> {
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder)?;
    }
    // A name of its own, because another window may be saving too.
    let new = file.with_extension(format!("{}.tmp", std::process::id()));
    let written = fs::File::create(&new).and_then(|mut out| {
        out.write_all(text.as_bytes())?;
        out.sync_all()
    });
    let replaced = written.and_then(|()| fs::rename(&new, file));
    if replaced.is_err() {
        let _ = fs::remove_file(&new);
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settings of which none is the default.
    fn changed() -> Settings {
        Settings {
            threads: Some(12),
            check_for_updates: false,
            theme: ThemePreference::Light,
            method: Method::Walk,
            measure: Measure::Disk,
            layout: Layout {
                window: Some([1000.0, 700.0]),
                maximized: true,
                treemap: Some(0.25),
                types: Some(400.0),
                differences: Some(280.0),
                columns: BTreeMap::from([("tree".into(), vec![120.0, 90.0, 80.0, 70.0]), ("exts".into(), vec![72.0, 44.0, 58.0])]),
            },
        }
    }

    /// What is read from a file with `text` in it.
    fn read(text: &str) -> Settings {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        fs::write(&file, text).unwrap();
        Store::open(Some(file)).settings
    }

    #[test]
    fn settings_come_back_as_they_were_saved() {
        let dir = tempfile::tempdir().unwrap();
        // The folder doesn't exist either before anything has been saved.
        let file = dir.path().join("rust-dirstat").join("settings.json");
        let mut store = Store::open(Some(file.clone()));
        assert_eq!(store.settings, Settings::default());
        store.save().unwrap();
        assert!(!file.exists(), "there was nothing to save");

        store.settings = changed();
        store.save().unwrap();
        assert_eq!(Store::open(Some(file.clone())).settings, changed());

        // Over the file that is there now, and nothing else stays behind.
        store.settings.threads = None;
        store.save().unwrap();
        assert_eq!(Store::open(Some(file.clone())).settings, Settings { threads: None, ..changed() });
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_file_that_is_damaged_or_of_another_version_does_no_harm() {
        for damaged in ["", "{", "null", "[1, 2]", "\"text\"", "{\"threads\": 4", "\0\0\0\0"] {
            assert_eq!(read(damaged), Settings::default(), "{damaged:?}");
        }
        // An older version knew fewer settings, a newer one knows more.
        let expected = Settings { threads: Some(4), ..Settings::default() };
        assert_eq!(read(r#"{"threads": 4}"#), expected);
        assert_eq!(read(r#"{"threads": 4, "language": "en", "window": {"screen": 2}}"#), expected);
        assert_eq!(read("\u{feff}{\"threads\": 4}"), expected, "with a byte order mark");
    }

    #[test]
    fn a_value_that_makes_no_sense_leaves_the_others_alone() {
        let expected = Settings { check_for_updates: false, ..Settings::default() };
        for nonsense in [
            r#""threads": 0"#,
            r#""threads": -3"#,
            r#""threads": 2.5"#,
            r#""threads": 100000"#,
            r#""threads": "many""#,
            r#""theme": "plaid""#,
            r#""theme": 1"#,
            r#""method": "guess""#,
            r#""window": 5"#,
            r#""window": {"width": 1000}"#,
            r#""window": {"width": -1000, "height": 700}"#,
            r#""window": {"width": 1e300, "height": 700}"#,
            r#""window": {"maximized": "yes"}"#,
            r#""panels": {"treemap": 7, "file_types": 0, "differences": "wide"}"#,
            r#""columns": {"tree": [100, "wide", 80, 70], "exts": 90}"#,
            r#""columns": [100, 80]"#,
        ] {
            assert_eq!(read(&format!(r#"{{"check_for_updates": false, {nonsense}}}"#)), expected, "{nonsense}");
        }
    }

    #[test]
    fn settings_that_cannot_be_saved_say_so() {
        let dir = tempfile::tempdir().unwrap();
        // Where the folder would have to be, there is a file.
        let in_the_way = dir.path().join("rust-dirstat");
        fs::write(&in_the_way, "").unwrap();
        for file in [Some(in_the_way.join("settings.json")), None] {
            let mut store = Store::open(file);
            store.settings = changed();
            assert!(store.save().is_err());
            assert!(store.save().is_err(), "they still aren't saved");
        }
    }
}
