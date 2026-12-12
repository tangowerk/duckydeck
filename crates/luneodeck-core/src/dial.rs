//! Dial actions with state: output volume, microphone, display brightness,
//! per-app volume.
//!
//! Audio changes are [`AudioOp`]s, carried out by the daemon's audio
//! client (PulseAudio protocol, served by PipeWire); brightness runs
//! `brightnessctl`. Decks without dials get the same jobs from keys
//! ([`Dial::from_key`]).
//! App volume needs the current streams, see [`crate::app_audio`].

use crate::app_audio;
use crate::command::{CommandError, CommandRunner, CommandSpec};
use crate::config::Binding;

const DEFAULT_STEP: i64 = 5;

pub const APP_VOLUME_ACTION: &str = "media.app_volume";

/// A change of an audio level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioOp {
    /// Default sink volume by `delta` percent; turning up stops at 100 %.
    SinkVolume(i32),
    SinkMuteToggle,
    SourceMuteToggle,
    /// All channels of a playback stream to `percent`.
    StreamVolume {
        index: u32,
        percent: u8,
    },
    StreamMute {
        index: u32,
        mute: bool,
    },
    /// The next sink after the default one becomes the default, wrapping
    /// around.
    NextSink,
}

/// What a dial turn or press does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Audio(AudioOp),
    Run(CommandSpec),
}

fn step_arg(b: &Binding) -> u8 {
    let s = b
        .args
        .get("step")
        .and_then(|v| v.as_integer())
        .unwrap_or(DEFAULT_STEP);
    u8::try_from(s.clamp(1, 100)).unwrap_or(5)
}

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
        let step = || step_arg(b);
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

    /// The dial job behind a key action for decks without dials: the dial
    /// and its turn in detents, `None` for a press.
    pub fn from_key(b: &Binding) -> Option<(Self, Option<i32>)> {
        let step = || step_arg(b);
        match b.action.as_str() {
            "media.volume_up" => Some((Self::Volume { step: step() }, Some(1))),
            "media.volume_down" => Some((Self::Volume { step: step() }, Some(-1))),
            "media.mute" => Some((Self::Volume { step: step() }, None)),
            "media.mic_mute" => Some((Self::Mic, None)),
            "display.brightness_up" => Some((Self::Brightness { step: step() }, Some(1))),
            "display.brightness_down" => Some((Self::Brightness { step: step() }, Some(-1))),
            _ => None,
        }
    }

    /// What `delta` detents do (negative = counter-clockwise); `None` for
    /// app volume, which depends on the current streams.
    pub fn twist(&self, delta: i32) -> Option<Op> {
        if delta == 0 {
            return None;
        }
        let n = |step: u8| (i64::from(step) * i64::from(delta)).clamp(-100, 100) as i32;
        match self {
            Self::Volume { step } => Some(Op::Audio(AudioOp::SinkVolume(n(*step)))),
            Self::Mic | Self::AppVolume { .. } => None,
            Self::Brightness { step } => {
                let n = n(*step);
                let sign = if n > 0 { '+' } else { '-' };
                Some(Op::Run(CommandSpec::new("brightnessctl").args([
                    "-q".into(),
                    "set".into(),
                    format!("{}%{sign}", n.unsigned_abs()),
                ])))
            }
        }
    }

    pub fn press(&self) -> Option<Op> {
        match self {
            Self::Volume { .. } => Some(Op::Audio(AudioOp::SinkMuteToggle)),
            Self::Mic => Some(Op::Audio(AudioOp::SourceMuteToggle)),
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
    /// Short name of the default sink (for the output switch's text).
    pub output: Option<String>,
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
    fn builds_ops() {
        let v = Dial::Volume { step: 5 };
        assert_eq!(v.twist(2), Some(Op::Audio(AudioOp::SinkVolume(10))));
        assert_eq!(v.twist(-1), Some(Op::Audio(AudioOp::SinkVolume(-5))));
        assert_eq!(v.twist(-50), Some(Op::Audio(AudioOp::SinkVolume(-100))));
        assert_eq!(v.press(), Some(Op::Audio(AudioOp::SinkMuteToggle)));
        assert!(v.twist(0).is_none());
        let b = Dial::Brightness { step: 5 };
        let run = |op: Option<Op>| match op {
            Some(Op::Run(s)) => format!("{} {}", s.program, s.args.join(" ")),
            other => panic!("{other:?}"),
        };
        assert_eq!(run(b.twist(1)), "brightnessctl -q set 5%+");
        assert_eq!(run(b.twist(-3)), "brightnessctl -q set 15%-");
        assert!(b.press().is_none());
        assert_eq!(
            Dial::Mic.press(),
            Some(Op::Audio(AudioOp::SourceMuteToggle))
        );
        assert!(Dial::Mic.twist(1).is_none());
    }

    #[test]
    fn maps_keys() {
        assert_eq!(
            Dial::from_key(&binding("media.volume_up", "step = 2")),
            Some((Dial::Volume { step: 2 }, Some(1)))
        );
        assert_eq!(
            Dial::from_key(&binding("display.brightness_down", "")),
            Some((Dial::Brightness { step: 5 }, Some(-1)))
        );
        assert_eq!(
            Dial::from_key(&binding("media.mic_mute", "")),
            Some((Dial::Mic, None))
        );
        assert_eq!(Dial::from_key(&binding("media.volume", "")), None);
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
