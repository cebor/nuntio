//! The AppImage runtime gives nuntio `ARGV0`, `APPIMAGE`, `APPDIR` and
//! `OWD`; nuntio takes them out of its own environment at startup, so its
//! panes and the programs it starts don't inherit them. zsh runs every
//! command with an exported `ARGV0` as `argv[0]`, which breaks rustup.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Set by the AppImage runtime for the app alone.
const RUNTIME_VARS: [&str; 4] = ["ARGV0", "APPIMAGE", "APPDIR", "OWD"];

/// Path lists whose entries may point into the mounted AppImage.
const PATH_LISTS: [&str; 9] = [
    "PATH",
    "LD_LIBRARY_PATH",
    "XDG_DATA_DIRS",
    "GSETTINGS_SCHEMA_DIR",
    "GDK_PIXBUF_MODULE_FILE",
    "GIO_MODULE_DIR",
    "QT_PLUGIN_PATH",
    "PYTHONPATH",
    "PERLLIB",
];

/// What the AppImage runtime said about the running AppImage; both `None`
/// when nuntio doesn't run as one.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AppImage {
    /// `$APPIMAGE`: the AppImage file.
    pub file: Option<OsString>,
    /// `$APPDIR`: where the runtime mounted it.
    pub dir: Option<OsString>,
}

impl AppImage {
    /// Take the AppImage variables out of nuntio's environment (see
    /// `cleaned`). Call it before any thread exists.
    pub fn take_from_env() -> Self {
        let file = std::env::var_os("APPIMAGE");
        let dir = std::env::var_os("APPDIR");
        if file.is_none() && dir.is_none() {
            return Self::default();
        }
        let env: HashMap<OsString, OsString> = std::env::vars_os().collect();
        let new = cleaned(&env);
        for (name, value) in &env {
            match new.get(name) {
                // SAFETY: no other thread exists yet (see above).
                None => unsafe { std::env::remove_var(name) },
                // SAFETY: no other thread exists yet (see above).
                Some(v) if v != value => unsafe { std::env::set_var(name, v) },
                Some(_) => {}
            }
        }
        Self { file, dir }
    }
}

/// `env` without the AppImage runtime's variables and without path-list
/// entries below `$APPDIR`; `env` itself when neither `APPIMAGE` nor
/// `APPDIR` is set.
fn cleaned(env: &HashMap<OsString, OsString>) -> HashMap<OsString, OsString> {
    // An empty `APPDIR` counts as unset: every path starts with "".
    let appdir = env.get(OsStr::new("APPDIR")).filter(|d| !d.is_empty());
    if !env.contains_key(OsStr::new("APPIMAGE")) && appdir.is_none() {
        return env.clone();
    }
    let mut out = env.clone();
    for name in RUNTIME_VARS {
        out.remove(OsStr::new(name));
    }
    let Some(dir) = appdir else {
        return out;
    };
    for name in PATH_LISTS {
        let Some(value) = out.get(OsStr::new(name)) else {
            continue;
        };
        let entries: Vec<PathBuf> = std::env::split_paths(value).collect();
        let kept: Vec<&PathBuf> = entries
            .iter()
            .filter(|p| !p.starts_with(Path::new(dir)))
            .collect();
        if kept.len() == entries.len() {
            continue;
        }
        if kept.iter().all(|p| p.as_os_str().is_empty()) {
            out.remove(OsStr::new(name));
        } else {
            let joined =
                std::env::join_paths(kept).expect("entries split from one list hold no separator");
            out.insert(name.into(), joined);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPDIR: &str = "/tmp/.mount_nuntioAB";

    fn env(pairs: &[(&str, &str)]) -> HashMap<OsString, OsString> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    fn list(entries: &[&str]) -> String {
        std::env::join_paths(entries)
            .unwrap()
            .into_string()
            .unwrap()
    }

    #[test]
    fn leaves_the_env_alone_outside_an_appimage() {
        let path = list(&["/tmp/.mount_nuntioAB/usr/bin", "/usr/bin"]);
        let input = env(&[("ARGV0", "foo"), ("OWD", "/x"), ("PATH", &path)]);
        assert_eq!(cleaned(&input), input);
    }

    #[test]
    fn removes_the_runtime_variables_and_appdir_entries() {
        let path = list(&[
            "/tmp/.mount_nuntioAB/usr/bin",
            "/home/u/.cargo/bin",
            "/tmp/.mount_nuntioABC/bin",
            "/usr/bin",
        ]);
        let xdg = list(&["/tmp/.mount_nuntioAB/usr/share", "/usr/share"]);
        let input = env(&[
            ("ARGV0", "/home/u/nuntio.AppImage"),
            ("APPIMAGE", "/home/u/nuntio.AppImage"),
            ("APPDIR", APPDIR),
            ("OWD", "/home/u"),
            ("NUNTIO_CONFIG", "/c.toml"),
            ("TERM_PROGRAM", "nuntio"),
            ("PATH", &path),
            ("LD_LIBRARY_PATH", "/tmp/.mount_nuntioAB/usr/lib"),
            ("XDG_DATA_DIRS", &xdg),
        ]);
        let path = list(&[
            "/home/u/.cargo/bin",
            "/tmp/.mount_nuntioABC/bin",
            "/usr/bin",
        ]);
        let expected = env(&[
            ("NUNTIO_CONFIG", "/c.toml"),
            ("TERM_PROGRAM", "nuntio"),
            ("PATH", &path),
            ("XDG_DATA_DIRS", "/usr/share"),
        ]);
        assert_eq!(cleaned(&input), expected);
    }

    #[test]
    fn drops_a_path_of_only_appdir_entries() {
        let path = list(&[
            "/tmp/.mount_nuntioAB/usr/bin",
            "/tmp/.mount_nuntioAB/usr/lib/nuntio",
        ]);
        let input = env(&[
            ("APPIMAGE", "/home/u/nuntio.AppImage"),
            ("APPDIR", APPDIR),
            ("PATH", &path),
        ]);
        assert_eq!(cleaned(&input), env(&[]));
    }

    #[test]
    fn keeps_an_empty_path() {
        let input = env(&[
            ("APPIMAGE", "/home/u/nuntio.AppImage"),
            ("APPDIR", APPDIR),
            ("PATH", ""),
        ]);
        assert_eq!(cleaned(&input), env(&[("PATH", "")]));
    }

    #[test]
    fn without_appdir_only_removes_the_variables() {
        let path = list(&["/tmp/.mount_nuntioAB/usr/bin", "/usr/bin"]);
        let input = env(&[
            ("APPIMAGE", "/home/u/nuntio.AppImage"),
            ("ARGV0", "/home/u/nuntio.AppImage"),
            ("PATH", &path),
        ]);
        assert_eq!(cleaned(&input), env(&[("PATH", &path)]));
    }
}
