//! Dial actions with state: output volume, microphone, display brightness,
//! per-app volume.
//!
//! Turning and pressing run `wpctl` (volume capped at 100 %) and
//! `brightnessctl`; the shown level is read back from `pactl` and
//! `brightnessctl`.
//! App volume needs the current streams, see [`crate::app_audio`].

use crate::app_audio;
use crate::command::{CommandError, CommandRunner, CommandSpec};
use crate::config::Binding;

const DEFAULT_STEP: i64 = 5;

pub const APP_VOLUME_ACTION: &str = "media.app_volume";

const SINK: &str = "@DEFAULT_AUDIO_SINK@";
const SOURCE: &str = "@DEFAULT_AUDIO_SOURCE@";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Dial {
    /// Turn = default sink volume ±N %, press = mute toggle.
    Volume { step: u8 },
    /// Turn does nothing, press = default source mute toggle.
    Mic,
    /// Turn = backlight ±N %, press does nothing.
    Brightness { step: u8 },
    /// Turn = volume of the app's streams, press = their mute, pressed
    /// turn = pick another playing app. `app`: the picked app (from the
    /// profile: the app to start with; `None` = first playing app).
    AppVolume { app: Option<String>, step: u8 },
}

impl Dial {
    /// The dial action behind a binding; `None` for other actions.
    pub fn from_binding(b: &Binding) -> Option<Self> {
        let step = || {
            let s = b
                .args
                .get("step")
                .and_then(|v| v.as_integer())
                .unwrap_or(DEFAULT_STEP);
            u8::try_from(s.clamp(1, 100)).unwrap_or(5)
        };
        match b.action.as_str() {
            "media.volume" => Some(Self::Volume { step: step() }),
            "media.mic" => Some(Self::Mic),
            "display.brightness" => Some(Self::Brightness { step: step() }),
            APP_VOLUME_ACTION => Some(Self::AppVolume {
                app: b
                    .args
                    .get("app")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|a| !a.is_empty())
                    .map(str::to_owned),
                step: step(),
            }),
            _ => None,
        }
    }

    /// Command for `delta` detents (negative = counter-clockwise); `None`
    /// for app volume, which depends on the current streams.
    pub fn twist(&self, delta: i32) -> Option<CommandSpec> {
        if delta == 0 {
            return None;
        }
        let sign = if delta > 0 { '+' } else { '-' };
        match self {
            Self::Volume { step } => {
                let n = (u32::from(*step) * delta.unsigned_abs()).min(100);
                Some(CommandSpec::new("wpctl").args([
                    "set-volume".into(),
                    "-l".into(),
                    "1".into(),
                    SINK.into(),
                    format!("{n}%{sign}"),
                ]))
            }
            Self::Mic | Self::AppVolume { .. } => None,
            Self::Brightness { step } => {
                let n = (u32::from(*step) * delta.unsigned_abs()).min(100);
                Some(CommandSpec::new("brightnessctl").args([
                    "-q".into(),
                    "set".into(),
                    format!("{n}%{sign}"),
                ]))
            }
        }
    }

    pub fn press(&self) -> Option<CommandSpec> {
        match self {
            Self::Volume { .. } => {
                Some(CommandSpec::new("wpctl").args(["set-mute", SINK, "toggle"]))
            }
            Self::Mic => Some(CommandSpec::new("wpctl").args(["set-mute", SOURCE, "toggle"])),
            Self::Brightness { .. } | Self::AppVolume { .. } => None,
        }
    }
}

/// Last known levels; `None` = unknown (not shown).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Levels {
    pub volume: Option<u8>,
    pub muted: Option<bool>,
    pub mic_volume: Option<u8>,
    pub mic_muted: Option<bool>,
    pub brightness: Option<u8>,
    /// All playback streams, for app volume dials.
    pub streams: Vec<app_audio::Stream>,
}

impl Levels {
    /// What a dial shows: level in percent and whether it is muted.
    pub fn of(&self, dial: &Dial) -> (Option<u8>, bool) {
        match dial {
            Dial::AppVolume { app: Some(app), .. } => {
                app_audio::level(&app_audio::matching(&self.streams, app))
            }
            Dial::AppVolume { app: None, .. } => (None, false),
            Dial::Volume { .. } => (self.volume, self.muted == Some(true)),
            Dial::Mic => (self.mic_volume, self.mic_muted == Some(true)),
            Dial::Brightness { .. } => (self.brightness, false),
        }
    }
}

/// Reads output and input volume/mute of the default devices.
pub async fn read_audio(runner: &dyn CommandRunner, levels: &mut Levels) {
    let pactl = |args: [&str; 2]| CommandSpec::new("pactl").args(args);
    levels.volume = stdout(runner, &pactl(["get-sink-volume", "@DEFAULT_SINK@"]))
        .await
        .and_then(|s| parse_volume(&s));
    levels.muted = stdout(runner, &pactl(["get-sink-mute", "@DEFAULT_SINK@"]))
        .await
        .and_then(|s| parse_mute(&s));
    levels.mic_volume = stdout(runner, &pactl(["get-source-volume", "@DEFAULT_SOURCE@"]))
        .await
        .and_then(|s| parse_volume(&s));
    levels.mic_muted = stdout(runner, &pactl(["get-source-mute", "@DEFAULT_SOURCE@"]))
        .await
        .and_then(|s| parse_mute(&s));
    levels.streams = app_audio::read_streams(runner).await;
}

/// Backlight brightness in percent.
pub async fn read_brightness(runner: &dyn CommandRunner) -> Option<u8> {
    let spec = CommandSpec::new("brightnessctl").arg("-m");
    stdout(runner, &spec)
        .await
        .and_then(|s| parse_brightness(&s))
}

/// Percentage of `brightnessctl -m` (`device,class,now,percent%,max`).
pub fn parse_brightness(s: &str) -> Option<u8> {
    let pct = s.lines().next()?.split(',').nth(3)?.strip_suffix('%')?;
    pct.parse::<u8>().ok().map(|p| p.min(100))
}

async fn stdout(runner: &dyn CommandRunner, spec: &CommandSpec) -> Option<String> {
    match runner.run(spec).await {
        Ok(out) if out.success() => Some(out.stdout),
        res => {
            let res: Result<_, &CommandError> = res.as_ref().map(|o| o.status);
            tracing::debug!(program = %spec.program, args = ?spec.args, result = ?res, "level read failed");
            None
        }
    }
}

/// First channel's percentage of `pactl get-*-volume`.
pub fn parse_volume(s: &str) -> Option<u8> {
    let pct = s.split('%').next()?;
    let n = pct.rsplit(|c: char| !c.is_ascii_digit()).next()?;
    // Over-amplified volumes are shown full.
    n.parse::<u32>().ok().map(|v| v.min(100) as u8)
}

/// `Mute: yes` / `Mute: no` of `pactl get-*-mute`.
pub fn parse_mute(s: &str) -> Option<bool> {
    match s.trim().strip_prefix("Mute:")?.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Whether a `pactl subscribe` line can change the default devices' levels.
pub fn is_audio_event(line: &str) -> bool {
    line.starts_with("Event 'change' on ")
        && [" sink #", " source #", " server #"]
            .iter()
            .any(|k| line.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, RecordingRunner};

    fn binding(action: &str, args: &str) -> Binding {
        Binding {
            action: action.into(),
            args: toml::from_str(args).unwrap(),
            label: None,
            icon: None,
        }
    }

    fn line(spec: Option<CommandSpec>) -> String {
        let s = spec.unwrap();
        std::iter::once(s.program)
            .chain(s.args)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn maps_bindings() {
        assert_eq!(
            Dial::from_binding(&binding("media.volume", "step = 2")),
            Some(Dial::Volume { step: 2 })
        );
        assert_eq!(
            Dial::from_binding(&binding("display.brightness", "")),
            Some(Dial::Brightness { step: 5 })
        );
        assert_eq!(
            Dial::from_binding(&binding("media.mic", "")),
            Some(Dial::Mic)
        );
        assert_eq!(
            Dial::from_binding(&binding("media.app_volume", r#"app = " mpv ""#)),
            Some(Dial::AppVolume {
                app: Some("mpv".into()),
                step: 5
            })
        );
        assert_eq!(
            Dial::from_binding(&binding("media.app_volume", "app = ''")),
            Some(Dial::AppVolume { app: None, step: 5 })
        );
        assert_eq!(Dial::from_binding(&binding("system.lock", "")), None);
    }

    #[test]
    fn builds_commands() {
        let v = Dial::Volume { step: 5 };
        assert_eq!(
            line(v.twist(2)),
            "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 10%+"
        );
        assert_eq!(
            line(v.twist(-1)),
            "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%-"
        );
        assert_eq!(
            line(v.press()),
            "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle"
        );
        assert!(v.twist(0).is_none());
        let b = Dial::Brightness { step: 5 };
        assert_eq!(line(b.twist(1)), "brightnessctl -q set 5%+");
        assert_eq!(line(b.twist(-3)), "brightnessctl -q set 15%-");
        assert!(b.press().is_none());
        assert_eq!(
            line(Dial::Mic.press()),
            "wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle"
        );
        assert!(Dial::Mic.twist(1).is_none());
    }

    #[test]
    fn parses_pactl() {
        let v = "Volume: front-left: 44462 /  68% / -10.11 dB,   front-right: 44462 /  68% / -10.11 dB\n        balance 0.00\n";
        assert_eq!(parse_volume(v), Some(68));
        assert_eq!(
            parse_volume("Volume: mono: 98304 / 150% / 10 dB"),
            Some(100)
        );
        assert_eq!(parse_volume("garbage"), None);
        assert_eq!(parse_mute("Mute: yes\n"), Some(true));
        assert_eq!(parse_mute("Mute: no"), Some(false));
        assert_eq!(parse_mute(""), None);
        assert!(is_audio_event("Event 'change' on sink #865"));
        assert!(is_audio_event("Event 'change' on server #-1"));
        assert!(!is_audio_event("Event 'change' on client #8607"));
        assert!(!is_audio_event("Event 'new' on sink-input #12"));
    }

    #[tokio::test]
    async fn reads_brightness() {
        let r = RecordingRunner::with_response(CommandOutput {
            status: Some(0),
            stdout: "intel_backlight,backlight,512,42%,1200\n".into(),
            stderr: String::new(),
        });
        assert_eq!(read_brightness(&r).await, Some(42));
        assert_eq!(r.command_lines(), ["brightnessctl -m"]);
        assert_eq!(parse_brightness("garbage"), None);
    }
}
