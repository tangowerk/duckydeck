//! First start of an installed version: seeds the script directory with an
//! example and records the version, so the daemon greets once after an
//! install or update. Touches nothing outside luneodeck's own directories.

use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("HOME is not set")]
    NoHome,
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> SetupError + '_ {
    move |source| SetupError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Where setup writes to.
#[derive(Debug, Clone)]
pub struct Paths {
    /// Marker file recording which version was set up.
    pub marker: PathBuf,
    /// `~/.config/luneodeck/scripts`; seeded with an example once.
    pub scripts: PathBuf,
}

impl Paths {
    pub fn detect() -> Result<Self, SetupError> {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or(SetupError::NoHome)?;
        let env_dir = |var: &str, fallback: &str| {
            std::env::var_os(var)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(fallback))
        };
        Ok(Self {
            marker: env_dir("XDG_STATE_HOME", ".local/state").join("luneodeck/setup"),
            scripts: env_dir("XDG_CONFIG_HOME", ".config").join("luneodeck/scripts"),
        })
    }
}

/// Whether this version has not been set up yet.
pub fn needed(paths: &Paths) -> bool {
    std::fs::read_to_string(&paths.marker).map_or(true, |m| m.trim() != env!("CARGO_PKG_VERSION"))
}

/// Sets up this version; returns one line per change.
pub fn install(paths: &Paths) -> Result<Vec<String>, SetupError> {
    let mut done = Vec::new();
    if !paths.scripts.exists() {
        seed_scripts(&paths.scripts)?;
        done.push(format!(
            "added an example script to {}",
            paths.scripts.display()
        ));
    }
    write(&paths.marker, env!("CARGO_PKG_VERSION"))?;
    Ok(done)
}

/// The example script for a fresh script directory. Only when the directory
/// is missing, so a deleted example stays deleted.
fn seed_scripts(dir: &Path) -> Result<(), SetupError> {
    use std::os::unix::fs::PermissionsExt;
    let file = dir.join("hello");
    write(&file, EXAMPLE_SCRIPT)?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).map_err(io_err(&file))
}

const EXAMPLE_SCRIPT: &str = include_str!("../../../examples/scripts/hello");

fn write(path: &Path, text: &str) -> Result<(), SetupError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io_err(dir))?;
    }
    std::fs::write(path, text).map_err(io_err(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_once_per_version() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("luneodeck-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let p = Paths {
            marker: root.join("state/setup"),
            scripts: root.join("config/luneodeck/scripts"),
        };
        assert!(needed(&p));
        assert_eq!(install(&p)?.len(), 1);
        assert!(crate::script::discover(&p.scripts).contains_key("script.hello"));
        assert!(!needed(&p));

        // A deleted example stays deleted.
        std::fs::remove_file(p.scripts.join("hello"))?;
        assert!(install(&p)?.is_empty());
        assert!(!p.scripts.join("hello").exists());
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }
}
