//! Takes over the files of duckydeck, luneodeck's former name.
//!
//! On the first start the old directories are copied (config, scripts,
//! custom icons, downloaded icon libraries); the originals stay so the old
//! package keeps working until it is removed.

use std::io;
use std::path::{Path, PathBuf};

const OLD: &str = "duckydeck";
const NEW: &str = "luneodeck";

/// Copies `$XDG_CONFIG_HOME/duckydeck` and `$XDG_DATA_HOME/duckydeck` to their
/// luneodeck counterparts when those do not exist yet. Returns the directories
/// that were taken over.
pub fn legacy_dirs() -> Vec<PathBuf> {
    let mut done = Vec::new();
    for base in [
        xdg("XDG_CONFIG_HOME", ".config"),
        xdg("XDG_DATA_HOME", ".local/share"),
    ]
    .into_iter()
    .flatten()
    {
        match take_over(&base.join(OLD), &base.join(NEW)) {
            Ok(true) => {
                rename_builtin_profile(&base.join(NEW));
                done.push(base.join(NEW));
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(dir = %base.join(OLD).display(), error = %e, "could not take over duckydeck files")
            }
        }
    }
    done
}

fn xdg(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
}

/// duckydeck's built-in profiles were `omarchy` and `omarchy-xl`; they are
/// `default` and `default-plus-xl` now. Rewrites `profile` in `config.toml`
/// unless the user has an own profile of the old name.
fn rename_builtin_profile(dir: &Path) {
    let path = dir.join("config.toml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return;
    };
    let new = match doc.get("profile").and_then(|v| v.as_str()) {
        Some("omarchy") => "default",
        Some("omarchy-xl") => "default-plus-xl",
        _ => return,
    };
    let old = doc
        .get("profile")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if dir.join("profiles").join(format!("{old}.toml")).exists() {
        return;
    }
    // Keep a trailing comment on the line.
    let decor = doc["profile"].as_value().map(|v| v.decor().clone());
    doc["profile"] = toml_edit::value(new);
    if let (Some(decor), Some(v)) = (decor, doc["profile"].as_value_mut()) {
        *v.decor_mut() = decor;
    }
    if let Err(e) = std::fs::write(&path, doc.to_string()) {
        tracing::warn!(path = %path.display(), error = %e, "could not rename the profile");
    }
}

/// Copies `old` to `new` if `old` is a directory and `new` does not exist.
/// The copy goes to a temporary sibling first, so an interrupted copy is
/// retried on the next start instead of leaving half a config behind.
fn take_over(old: &Path, new: &Path) -> io::Result<bool> {
    if new.symlink_metadata().is_ok() || !old.is_dir() {
        return Ok(false);
    }
    let tmp = new.with_extension("migrating");
    let _ = std::fs::remove_dir_all(&tmp);
    copy_tree(old, &tmp)?;
    std::fs::rename(&tmp, new)?;
    tracing::info!(from = %old.display(), to = %new.display(), "took over duckydeck files");
    Ok(true)
}

/// Copies files and directories, keeping permissions (scripts stay
/// executable) and symlinks as symlinks.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&src, &dst)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ld-migrate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copies_once_and_keeps_the_original() {
        let d = tmp("copy");
        let (old, new) = (d.join(OLD), d.join(NEW));
        std::fs::create_dir_all(old.join("scripts")).unwrap();
        std::fs::write(old.join("config.toml"), "brightness = 40\n").unwrap();
        let script = old.join("scripts/hello");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(take_over(&old, &new).unwrap());
        assert_eq!(
            std::fs::read_to_string(new.join("config.toml")).unwrap(),
            "brightness = 40\n"
        );
        let mode = std::fs::metadata(new.join("scripts/hello"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert!(old.join("config.toml").exists());

        // A second start leaves the (possibly edited) new directory alone.
        std::fs::write(new.join("config.toml"), "brightness = 80\n").unwrap();
        assert!(!take_over(&old, &new).unwrap());
        assert_eq!(
            std::fs::read_to_string(new.join("config.toml")).unwrap(),
            "brightness = 80\n"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn renames_the_builtin_profile() {
        let d = tmp("profile");
        std::fs::write(
            d.join("config.toml"),
            "brightness = 40\nprofile = \"omarchy-xl\" # mine\n",
        )
        .unwrap();
        rename_builtin_profile(&d);
        assert_eq!(
            std::fs::read_to_string(d.join("config.toml")).unwrap(),
            "brightness = 40\nprofile = \"default-plus-xl\" # mine\n"
        );
        // An own profile of that name stays referenced.
        std::fs::create_dir_all(d.join("profiles")).unwrap();
        std::fs::write(d.join("profiles/omarchy.toml"), "name = \"Mine\"\n").unwrap();
        std::fs::write(d.join("config.toml"), "profile = \"omarchy\"\n").unwrap();
        rename_builtin_profile(&d);
        assert_eq!(
            std::fs::read_to_string(d.join("config.toml")).unwrap(),
            "profile = \"omarchy\"\n"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nothing_to_take_over() {
        let d = tmp("none");
        assert!(!take_over(&d.join(OLD), &d.join(NEW)).unwrap());
        assert!(!d.join(NEW).exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
