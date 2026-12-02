use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

/// Persisted user configuration.
///
/// Saved to `~/.config/blackshark/config.toml` on every change (debounced).
/// Restored to the headset on every device connect.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub sidetone: u8,
    pub eq_preset: u8,
    pub anc_enabled: bool,
    pub anc_level: u8,             // 1–4
    pub power_savings_minutes: u8, // 0=off, 15/30/45/60
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sidetone: 0,
            eq_preset: 0,
            anc_enabled: false,
            anc_level: 1,
            power_savings_minutes: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Load / save
// ---------------------------------------------------------------------------

pub fn config_path() -> Result<PathBuf> {
    let base = dirs::config_dir().context("could not determine config directory")?;
    Ok(base.join("blackshark").join("config.toml"))
}

pub fn load() -> Result<Config> {
    load_at(&config_path()?)
}

fn load_at(path: &Path) -> Result<Config> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    toml::from_str(&text).context("failed to parse config.toml")
}

pub fn save(config: &Config) -> Result<()> {
    save_at(&config_path()?, config)
}

fn save_at(path: &Path, config: &Config) -> Result<()> {
    let text = toml::to_string_pretty(config).context("failed to serialise config")?;
    replace_file(path, |file| file.write_all(text.as_bytes()))
        .with_context(|| format!("failed to save {}", path.display()))
}

fn replace_file(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> Result<()> {
    // Keep an existing config symlink so configurations managed elsewhere keep working.
    let destination = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => fs::canonicalize(path)?,
        Ok(_) => path.to_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(error) => return Err(error.into()),
    };
    let directory = destination.parent().context("config path has no parent")?;
    fs::create_dir_all(directory)?;

    let mut temporary = NamedTempFile::new_in(directory)?;
    match fs::metadata(&destination) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "configuration path is not a regular file"
            );
            // Respect an existing file's write permissions even when its directory is writable.
            OpenOptions::new().write(true).open(&destination)?;
            temporary
                .as_file()
                .set_permissions(metadata.permissions())?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    write(temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(&destination)
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_configs_round_trip_via_xdg_directory() -> Result<()> {
        const CHILD_CONFIG_HOME: &str = "BLACKSHARK_TEST_LEGACY_CONFIG_HOME";
        let Some(config_home) = std::env::var_os(CHILD_CONFIG_HOME) else {
            // Give the child a private config directory without changing the environment of other tests.
            let directory = tempfile::tempdir()?;
            let config_home = directory.path().canonicalize()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "config::tests::legacy_configs_round_trip_via_xdg_directory",
                ])
                .env(CHILD_CONFIG_HOME, &config_home)
                .env("XDG_CONFIG_HOME", &config_home)
                .output()?;

            ensure!(
                output.status.success() && config_home.join("blackshark/config.toml").is_file(),
                "legacy config child test failed ({}):\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return Ok(());
        };

        let directory = PathBuf::from(config_home).join("blackshark");
        let path = directory.join("config.toml");
        assert_eq!(config_path()?, path);
        fs::create_dir(&directory)?;

        let values = |config: &Config| {
            (
                config.sidetone,
                config.eq_preset,
                config.anc_enabled,
                config.anc_level,
                config.power_savings_minutes,
            )
        };
        let full = concat!(
            "sidetone = 15\n",
            "eq_preset = 4\n",
            "anc_enabled = true\n",
            "anc_level = 3\n",
            "power_savings_minutes = 45\n",
        );
        let partial = "sidetone = 8\neq_preset = 0\n";
        for (contents, expected) in [(full, (15, 4, true, 3, 45)), (partial, (8, 0, false, 1, 0))] {
            fs::write(&path, contents)?;
            let config = load()?;
            assert_eq!(values(&config), expected);
            save(&config)?;
            assert_eq!(values(&load()?), expected);
        }
        Ok(())
    }

    #[test]
    fn failed_write_preserves_the_previous_config() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("config.toml");
        let original = b"sidetone = 5\nanc_enabled = true\n";
        fs::write(&path, original)?;

        let result = replace_file(&path, |temporary| {
            temporary.write_all(b"sidetone = 9\n")?;
            Err(io::Error::other("injected write failure"))
        });

        assert!(result.is_err());
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        assert!(load_at(&path)?.anc_enabled);
        Ok(())
    }

    #[test]
    fn saving_updates_the_symlink_target_and_preserves_its_permissions() -> Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let directory = tempfile::tempdir()?;
        let target = directory.path().join("managed.toml");
        let path = directory.path().join("config.toml");
        fs::write(&target, b"sidetone = 5\n")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640))?;
        symlink(&target, &path)?;

        save_at(
            &path,
            &Config {
                sidetone: 9,
                ..Config::default()
            },
        )?;

        assert_eq!(fs::read_link(&path)?, target);
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o640);
        assert_eq!(load_at(&path)?.sidetone, 9);
        Ok(())
    }
}
