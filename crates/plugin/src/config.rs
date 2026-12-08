//! Where the plugin finds the user's package and where it keeps its cache.
//!
//! Order for the package path: the persisted plugin state, then the `VXT_PACKAGE` environment
//! variable, then the config file `config.txt` in the application support folder, which holds a
//! line `package = /path/to/VSYNTHXTv202.zip`.

use std::fs;
use std::path::{Path, PathBuf};

/// Folder name under the platform's application support directory.
const APP_DIR: &str = "VXT Emulator";
/// Environment variable that names the package.
pub const PACKAGE_ENV: &str = "VXT_PACKAGE";

/// Application support folder: `~/Library/Application Support/VXT Emulator` on macOS,
/// `%APPDATA%\VXT Emulator` on Windows, `$XDG_DATA_HOME` or `~/.local/share` elsewhere.
#[must_use]
pub fn app_support_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support").join(APP_DIR))
    } else if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(APP_DIR))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|d| d.join(APP_DIR))
    }
}

/// Boot snapshots live here.
#[must_use]
pub fn cache_dir() -> Option<PathBuf> {
    app_support_dir().map(|d| d.join("cache"))
}

/// The package path from the first source that names one: `persisted`, then the environment,
/// then the config file.
#[must_use]
pub fn resolve_package(persisted: &str) -> Option<PathBuf> {
    let persisted = persisted.trim();
    if !persisted.is_empty() {
        return Some(PathBuf::from(persisted));
    }
    if let Some(env) = std::env::var_os(PACKAGE_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(env));
    }
    app_support_dir().and_then(|d| read_config_package(&d.join("config.txt")))
}

/// Parse `package = <path>` from a config file. `#` starts a comment; other lines are ignored.
#[must_use]
pub fn read_config_package(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    parse_config_package(&text)
}

/// `text` with the active `package` line set to `path`, or `None` when `path` can't be read back.
///
/// The first uncommented `package` line is replaced in place; with none, a line is appended.
/// Everything else (comments, other keys, blank lines, order, line endings) stays as it was.
/// The parser cuts at `#` and trims, so a path with `#`, edge whitespace or a line break would be
/// read back as a different path; the caller then keeps the path in the instance only.
#[must_use]
pub fn with_package_line(text: &str, path: &Path) -> Option<String> {
    let path = path.to_str()?;
    if path.is_empty() || path.trim() != path || path.contains(['#', '\n', '\r']) {
        return None;
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let new_line = format!("package = {path}");
    let mut out = String::with_capacity(text.len() + new_line.len() + 2);
    let mut replaced = false;
    for raw in text.split_inclusive('\n') {
        let body = raw.trim_end_matches(['\n', '\r']);
        let active_package = !replaced
            && body.split('#').next().and_then(|l| l.split_once('=')).is_some_and(|(k, _)| k.trim() == "package");
        if active_package {
            out.push_str(&new_line);
            out.push_str(&raw[body.len()..]);
            replaced = true;
        } else {
            out.push_str(raw);
        }
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&new_line);
        out.push_str(eol);
    }
    Some(out)
}

/// Make `path` the default package for new instances: set the `package` line of `dir/config.txt`.
///
/// Returns `Ok(false)` when the path can't round-trip through the file (nothing is written).
/// The file is written to a temporary neighbour and renamed over `config.txt`, so a crash or a
/// second instance writing at the same time never leaves a half-written file.
///
/// # Errors
/// Any I/O error from creating the folder or writing the file.
pub fn save_package(dir: &Path, path: &Path) -> std::io::Result<bool> {
    let file = dir.join("config.txt");
    // A missing or unreadable file is treated as empty; the write below reports real problems.
    let old = fs::read_to_string(&file).unwrap_or_default();
    let Some(new) = with_package_line(&old, path) else {
        return Ok(false);
    };
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("config.txt.{}.tmp", std::process::id()));
    let result = fs::write(&tmp, new).and_then(|()| fs::rename(&tmp, &file));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map(|()| true)
}

fn parse_config_package(text: &str) -> Option<PathBuf> {
    text.lines().find_map(|line| {
        let line = line.split('#').next()?.trim();
        let (key, value) = line.split_once('=')?;
        (key.trim() == "package" && !value.trim().is_empty()).then(|| PathBuf::from(value.trim()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_line_is_parsed_with_comments() {
        let text = "# my package\npackage = /Users/me/VSYNTHXTv202.zip  # the XT one\n";
        assert_eq!(parse_config_package(text), Some(PathBuf::from("/Users/me/VSYNTHXTv202.zip")));
    }

    #[test]
    fn empty_or_missing_package_is_none() {
        assert_eq!(parse_config_package("package =\n"), None);
        assert_eq!(parse_config_package("other = 1\n"), None);
    }

    #[test]
    fn persisted_path_wins() {
        assert_eq!(resolve_package("  /tmp/a.zip "), Some(PathBuf::from("/tmp/a.zip")));
    }

    #[test]
    fn package_line_is_added_to_empty_text() {
        assert_eq!(with_package_line("", Path::new("/a/b.zip")).as_deref(), Some("package = /a/b.zip\n"));
    }

    #[test]
    fn package_line_replaces_the_active_one_and_keeps_the_rest() {
        let text = "# header\nfoo = 1\n\npackage = /old.zip # note\nbar = 2\npackage = /second.zip\n";
        let new = with_package_line(text, Path::new("/new.zip")).unwrap();
        assert_eq!(new, "# header\nfoo = 1\n\npackage = /new.zip\nbar = 2\npackage = /second.zip\n");
        assert_eq!(parse_config_package(&new), Some(PathBuf::from("/new.zip")));
    }

    #[test]
    fn commented_package_line_is_kept_and_a_new_one_appended() {
        let text = "# package = /old.zip\nfoo = 1";
        let new = with_package_line(text, Path::new("/new.zip")).unwrap();
        assert_eq!(new, "# package = /old.zip\nfoo = 1\npackage = /new.zip\n");
        assert_eq!(parse_config_package(&new), Some(PathBuf::from("/new.zip")));
    }

    #[test]
    fn crlf_endings_are_kept() {
        let new = with_package_line("a = 1\r\npackage = /x\r\n", Path::new("/y")).unwrap();
        assert_eq!(new, "a = 1\r\npackage = /y\r\n");
        let new = with_package_line("a = 1\r\n", Path::new("/y")).unwrap();
        assert_eq!(new, "a = 1\r\npackage = /y\r\n");
    }

    #[test]
    fn windows_path_round_trips() {
        let path = Path::new(r"C:\Users\Some One\My Files\VSYNTHXTv202.zip");
        let new = with_package_line("", path).unwrap();
        assert_eq!(parse_config_package(&new).as_deref(), Some(path));
    }

    #[test]
    fn path_that_cannot_round_trip_gives_none() {
        assert_eq!(with_package_line("", Path::new("/a#b/x.zip")), None);
        assert_eq!(with_package_line("", Path::new(" /x.zip")), None);
        assert_eq!(with_package_line("", Path::new("/x.zip ")), None);
        assert_eq!(with_package_line("", Path::new("")), None);
    }

    #[test]
    fn save_package_creates_folder_and_replaces_the_line() {
        let root = std::env::temp_dir().join(format!("vxt-config-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("nested");
        assert!(save_package(&dir, Path::new("/one.zip")).unwrap());
        assert_eq!(read_config_package(&dir.join("config.txt")), Some(PathBuf::from("/one.zip")));
        assert!(save_package(&dir, Path::new("/two.zip")).unwrap());
        let text = fs::read_to_string(dir.join("config.txt")).unwrap();
        assert_eq!(text, "package = /two.zip\n");
        assert!(!save_package(&dir, Path::new("/bad#.zip")).unwrap());
        assert_eq!(fs::read_to_string(dir.join("config.txt")).unwrap(), text);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left behind");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_package_keeps_comments_other_keys_and_crlf_on_disk() {
        let dir = std::env::temp_dir().join(format!("vxt-config-crlf-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.txt");
        fs::write(&file, "# settings\r\nother = 1\r\n").unwrap();
        assert!(save_package(&dir, Path::new(r"C:\Packages\one.zip")).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "# settings\r\nother = 1\r\npackage = C:\\Packages\\one.zip\r\n");
        // The second save renames its file over the existing one.
        assert!(save_package(&dir, Path::new(r"D:\two.zip")).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "# settings\r\nother = 1\r\npackage = D:\\two.zip\r\n");
        assert_eq!(read_config_package(&file), Some(PathBuf::from(r"D:\two.zip")));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The cpu-profile workflow's proof of the remembered package (Windows job): what the editor's
    /// package choice does to `config.txt` (`editor::apply_package` calls `save_package` with
    /// `app_support_dir()`), on the real folder the environment names (`APPDATA` on Windows), for the
    /// path in `VXT_CI_PACKAGE`; then the file is read back as a new instance reads it. Prints the
    /// file before and after. Run explicitly:
    /// `cargo test --lib config::tests::save_package_for_ci -- --ignored --exact --nocapture`.
    #[test]
    #[ignore = "CI only: writes config.txt in the application support folder the environment names"]
    fn save_package_for_ci() {
        let package = PathBuf::from(std::env::var_os("VXT_CI_PACKAGE").expect("VXT_CI_PACKAGE names the package path to save"));
        let dir = app_support_dir().expect("an application support folder (APPDATA, HOME or XDG_DATA_HOME)");
        let file = dir.join("config.txt");
        let before = fs::read_to_string(&file).unwrap_or_default();
        println!("config: file {}", file.display());
        println!("config: before {before:?}");
        assert!(save_package(&dir, &package).unwrap(), "save_package could not store {}", package.display());
        let after = fs::read_to_string(&file).unwrap();
        println!("config: after  {after:?}");
        // Every line that is not the active package line is still there, ending and all.
        let mut kept = 0;
        for line in before.split_inclusive('\n') {
            let active_package = line.split('#').next().and_then(|l| l.split_once('=')).is_some_and(|(k, _)| k.trim() == "package");
            if !active_package {
                assert!(after.contains(line), "the line {line:?} was lost");
                kept += 1;
            }
        }
        if before.contains("\r\n") {
            assert_eq!(after.matches('\n').count(), after.matches("\r\n").count(), "a line lost its CRLF ending");
        }
        assert_eq!(read_config_package(&file), Some(package.clone()));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .map(|e| e.file_name())
            .collect();
        assert!(leftovers.is_empty(), "temporary files left behind: {leftovers:?}");
        if std::env::var_os(PACKAGE_ENV).is_none() {
            assert_eq!(resolve_package(""), Some(package.clone()), "a new instance (no saved path, {PACKAGE_ENV} unset) does not find it");
            println!("config: resolve_package(\"\") with {PACKAGE_ENV} unset: {}", package.display());
        }
        println!(
            "config: CHECK saved: {kept} other lines kept, CRLF endings kept {}, read back {}",
            if before.contains("\r\n") { "yes" } else { "n/a" },
            package.display()
        );
    }
}
