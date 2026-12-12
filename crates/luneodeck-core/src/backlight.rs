//! Display and keyboard backlight in sysfs: which device, its level, and
//! the next level for a step. Reading is plain sysfs; writing needs root,
//! so the daemon asks logind (`Session.SetBrightness`) with what this
//! module works out.

use std::path::{Path, PathBuf};

pub const BACKLIGHT_DIR: &str = "/sys/class/backlight";
pub const LEDS_DIR: &str = "/sys/class/leds";

/// A brightness device: sysfs subsystem (`backlight` or `leds`) and name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub subsystem: &'static str,
    pub name: String,
    pub dir: PathBuf,
}

impl Device {
    /// Current and highest raw level.
    pub fn read(&self) -> Option<(u32, u32)> {
        let read = |f: &str| -> Option<u32> {
            std::fs::read_to_string(self.dir.join(f))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        let max = read("max_brightness")?;
        (max > 0).then_some((read("brightness")?.min(max), max))
    }

    /// Level in percent of the highest.
    pub fn percent(&self) -> Option<u8> {
        let (now, max) = self.read()?;
        Some(percent(now, max))
    }
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    out.sort();
    out
}

fn device(subsystem: &'static str, dir: PathBuf) -> Option<Device> {
    let name = dir.file_name()?.to_str()?.to_owned();
    Some(Device {
        subsystem,
        name,
        dir,
    })
}

/// The display backlight: firmware interfaces before platform before raw
/// (the kernel's own advice), then by name.
pub fn display(backlights: &Path) -> Option<Device> {
    let rank = |p: &Path| match std::fs::read_to_string(p.join("type"))
        .unwrap_or_default()
        .trim()
    {
        "firmware" => 0,
        "platform" => 1,
        _ => 2,
    };
    let mut dirs = entries(backlights);
    dirs.sort_by_key(|p| rank(p));
    device("backlight", dirs.into_iter().next()?)
}

/// The first keyboard backlight LED (`*kbd_backlight`).
pub fn keyboard(leds: &Path) -> Option<Device> {
    let dir = entries(leds).into_iter().find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("kbd_backlight"))
    })?;
    device("leds", dir)
}

pub fn percent(now: u32, max: u32) -> u8 {
    if max == 0 {
        return 0;
    }
    let p = (u64::from(now) * 100 + u64::from(max) / 2) / u64::from(max);
    p.min(100) as u8
}

/// Raw level after changing by `delta` percent of the highest. Turning
/// down stops at 1, so the screen never goes dark; with `max` up to 100 a
/// step always moves by at least one.
pub fn stepped(now: u32, max: u32, delta: i32) -> u32 {
    let diff = (i64::from(max) * i64::from(delta)) / 100;
    let diff = match diff {
        0 => i64::from(delta.signum()),
        d => d,
    };
    let floor = if delta < 0 { 1.min(i64::from(now)) } else { 0 };
    (i64::from(now) + diff).clamp(floor, i64::from(max)) as u32
}

/// Next keyboard light step: one up, after the highest back to off.
pub fn next_step(now: u32, max: u32) -> u32 {
    if now >= max { 0 } else { now + 1 }
}

/// "now/max" for the keyboard light key.
pub fn keyboard_text(leds: &Path) -> Option<String> {
    let (now, max) = keyboard(leds)?.read()?;
    Some(format!("{now}/{max}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ld-bl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn dev(root: &Path, name: &str, now: u32, max: u32, kind: Option<&str>) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("brightness"), format!("{now}\n")).unwrap();
        std::fs::write(d.join("max_brightness"), format!("{max}\n")).unwrap();
        if let Some(k) = kind {
            std::fs::write(d.join("type"), format!("{k}\n")).unwrap();
        }
    }

    #[test]
    fn picks_display() {
        let root = tmp("display");
        assert_eq!(display(&root), None);
        dev(&root, "acpi_video0", 5, 10, Some("firmware"));
        dev(&root, "amdgpu_bl1", 32768, 65535, Some("raw"));
        let d = display(&root).unwrap();
        assert_eq!((d.subsystem, d.name.as_str()), ("backlight", "acpi_video0"));
        assert_eq!(d.read(), Some((5, 10)));
        assert_eq!(d.percent(), Some(50));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn keyboard_light() {
        let root = tmp("leds");
        assert_eq!(keyboard_text(&root.join("missing")), None);
        dev(&root, "input2::capslock", 0, 1, None);
        dev(&root, "tpacpi::kbd_backlight", 1, 2, None);
        assert_eq!(keyboard(&root).unwrap().subsystem, "leds");
        assert_eq!(keyboard_text(&root), Some("1/2".into()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn steps() {
        assert_eq!(stepped(32768, 65535, 5), 32768 + 3276);
        assert_eq!(stepped(65000, 65535, 5), 65535);
        assert_eq!(stepped(2000, 65535, -5), 1);
        assert_eq!(stepped(0, 65535, -5), 0);
        // Few raw levels: still one per step.
        assert_eq!(stepped(3, 10, 5), 4);
        assert_eq!(stepped(3, 10, -5), 2);
        assert_eq!(stepped(1, 10, -5), 1);
        assert_eq!(percent(32768, 65535), 50);
        assert_eq!(next_step(1, 2), 2);
        assert_eq!(next_step(2, 2), 0);
    }
}
