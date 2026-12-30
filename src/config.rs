//! What the user chose, in a TOML file. The app creates it once and then only reads it.

use serde::Deserialize;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::{env, str};

/// Every setting with its default.
const TEMPLATE: &str = r#"# Settings of mkvrust. Edits apply at the next start.

# Let spekrust check the FLAC files after each rip and add the results to info.txt.
# The window then has a box to skip it.
# spekrust: https://github.com/johnykvsky/spekrust
spekrust_enabled = false

# Where the spekrust program is, for example "~/apps/spekrust". It does not have to be
# installed. Empty: look in PATH and in ~/.local/bin.
spekrust_path = ""

# Write ReplayGain tags into FLAC files: players that know them play all albums equally
# loud. The sound itself is not changed.
replaygain = true
"#;

#[derive(Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub spekrust_enabled: bool,
    pub spekrust_path: String,
    pub replaygain: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            spekrust_enabled: false,
            spekrust_path: String::new(),
            replaygain: true,
        }
    }
}

/// `~/.config/<app>`
pub fn folder(app: &str) -> PathBuf {
    choose(env::var_os("XDG_CONFIG_HOME"), env::home_dir()).join(app)
}

fn choose(chosen: Option<OsString>, home: Option<PathBuf>) -> PathBuf {
    chosen
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.unwrap_or_default().join(".config"))
}

/// Reads the config, or creates it at the first start. Also returns what is wrong with
/// it. Then the defaults are used.
pub fn load(folder: &Path) -> (Config, Option<String>) {
    let path = folder.join("config.toml");
    match read(&path) {
        Ok(config) => (config, None),
        Err(e) => (Config::default(), Some(format!("{}: {e}", path.display()))),
    }
}

fn read(path: &Path) -> Result<Config, String> {
    let mut text = fs::read_to_string(path);
    if text
        .as_ref()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        match create(path) {
            Ok(()) => return Ok(Config::default()),
            // Another mkvrust was faster.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => text = fs::read_to_string(path),
            Err(e) => return Err(e.to_string()),
        }
    }
    let text = text.map_err(|e| e.to_string())?;
    toml::from_str(&text).map_err(|e| e.to_string())
}

fn create(path: &Path) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    // Never touches a file that is there, not even a broken link.
    File::create_new(path)?.write_all(TEMPLATE.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_file_explains_every_setting() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("new");
        assert_eq!(load(&folder), (Config::default(), None));
        let text = fs::read_to_string(folder.join("config.toml")).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), Config::default());
        // Without a name here, a new setting would be missing in the text.
        let Config {
            spekrust_enabled: _,
            spekrust_path: _,
            replaygain: _,
        } = Config::default();
        for name in [
            "spekrust_enabled = false",
            "spekrust_path = \"\"",
            "replaygain = true",
        ] {
            assert!(text.contains(name), "{name}");
        }
    }

    #[test]
    fn the_users_file_is_read_and_never_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "spekrust_enabled = true").unwrap();
        assert!(load(dir.path()).0.spekrust_enabled);

        for wrong in ["spekrust_enable = true", "oops"] {
            fs::write(&path, wrong).unwrap();
            let (config, problem) = load(dir.path());
            assert_eq!(config, Config::default());
            assert!(problem.unwrap().contains("config.toml"));
            assert_eq!(fs::read_to_string(&path).unwrap(), wrong);
        }
    }

    #[test]
    fn a_folder_that_is_not_absolute_is_ignored() {
        let home = || Some(PathBuf::from("/home/me"));
        assert_eq!(choose(Some("/x".into()), home()), Path::new("/x"));
        for other in [Some("".into()), Some("x".into()), None] {
            assert_eq!(choose(other, home()), Path::new("/home/me/.config"));
        }
    }
}
