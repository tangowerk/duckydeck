//! Status text of catalog actions (`text = { … }` in the catalog).
//!
//! The text replaces the key label, e.g. the current audio output on the
//! "switch output" key. It comes from a command (first stdout line, or a
//! top-level JSON string) or from built-in logic. It is read at startup,
//! after each press of the action and on the events named in `refresh`.
//! Nothing is polled.

use std::path::Path;
use std::time::SystemTime;

use serde::Deserialize;

use crate::{CommandRunner, CommandSpec, backlight};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextSource {
    /// Status command.
    #[serde(default)]
    pub command: Vec<String>,
    /// Top-level JSON string key in the command output; without it the
    /// first line of stdout.
    pub json: Option<String>,
    /// Built-in source instead of a command.
    pub builtin: Option<Builtin>,
    /// Events that re-read the text, besides startup and presses.
    #[serde(default)]
    pub refresh: Vec<Trigger>,
    /// Placeholder name: instead of showing the text, the key is highlighted
    /// when the text equals the binding's value (e.g. the active profile).
    pub active: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Builtin {
    /// Short name of the default audio sink.
    AudioOutput,
    /// Name of the connected Bluetooth device ("Name +1" for more).
    BluetoothDevice,
    /// Active power profile (`power-saver`, `balanced`, `performance`).
    PowerProfile,
    /// Keyboard backlight step from sysfs ("2/3"), only if there is one.
    KeyboardBacklight,
}

/// A read status text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    pub text: Option<String>,
    /// Read again at this time (e.g. when what the text shows is due).
    pub due: Option<SystemTime>,
}

impl From<Option<String>> for Reading {
    fn from(text: Option<String>) -> Self {
        Self { text, due: None }
    }
}

/// Event that re-reads a status text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trigger {
    /// A sink, source, stream or the server changed (audio server event).
    Audio,
    /// An MPRIS player appeared, left or changed its playback status.
    Media,
    /// A BlueZ property changed (adapter power, device connection).
    Bluetooth,
    /// power-profiles-daemon changed a property (active profile).
    PowerProfile,
}

impl Trigger {
    /// System-bus service whose `PropertiesChanged` signals fire it.
    pub fn system_bus_service(self) -> Option<&'static str> {
        match self {
            Self::Bluetooth => Some("org.bluez"),
            Self::PowerProfile => Some(crate::catalog::POWER_PROFILES),
            Self::Audio | Self::Media => None,
        }
    }
}

impl TextSource {
    /// Exactly one of `command` and `builtin`; `json` needs a command.
    pub fn is_valid(&self) -> bool {
        self.builtin.is_some() != !self.command.is_empty()
            && (self.json.is_none() || !self.command.is_empty())
    }

    /// Text from a finished status command; `None` = nothing to show.
    pub fn from_command(&self, success: bool, stdout: &str) -> Option<String> {
        if !success {
            return None;
        }
        let text = match &self.json {
            None => stdout.lines().next()?.to_owned(),
            Some(key) => serde_json::from_str::<serde_json::Value>(stdout)
                .ok()?
                .get(key)?
                .as_str()?
                .to_owned(),
        };
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Reads the current text. Built-ins that come from the audio server
    /// or the system bus are the daemon's to fill in; here they are empty.
    pub async fn read(&self, runner: &dyn CommandRunner) -> Reading {
        match self.builtin {
            Some(Builtin::AudioOutput | Builtin::BluetoothDevice | Builtin::PowerProfile) => {
                Reading::from(None)
            }
            Some(Builtin::KeyboardBacklight) => {
                backlight::keyboard_text(Path::new(backlight::LEDS_DIR)).into()
            }
            None => self.read_command(runner).await.into(),
        }
    }

    async fn read_command(&self, runner: &dyn CommandRunner) -> Option<String> {
        let (program, args) = self.command.split_first()?;
        let spec = CommandSpec::new(program.clone()).args(args.to_vec());
        match runner.run(&spec).await {
            Ok(out) => self.from_command(out.success(), &out.stdout),
            Err(e) => {
                tracing::debug!(command = ?self.command, error = %e, "status text failed");
                None
            }
        }
    }
}

/// "Name" or "Name +N" for the connected Bluetooth devices.
pub fn connected_devices<S: AsRef<str>>(names: &[S]) -> Option<String> {
    let names: Vec<&str> = names
        .iter()
        .map(|n| n.as_ref().trim())
        .filter(|n| !n.is_empty())
        .collect();
    let first = names.first()?;
    Some(match names.len() {
        1 => (*first).to_owned(),
        n => format!("{first} +{}", n - 1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(toml: &str) -> TextSource {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn validity() {
        assert!(src("command = [\"x\"]").is_valid());
        assert!(src("builtin = \"audio-output\"\nrefresh = [\"audio\"]").is_valid());
        assert!(!src("builtin = \"audio-output\"\ncommand = [\"x\"]").is_valid());
        assert!(!src("json = \"k\"").is_valid());
        assert!(!src("builtin = \"audio-output\"\njson = \"k\"").is_valid());
    }

    #[test]
    fn command_text() {
        let line = src("command = [\"x\"]");
        assert_eq!(line.from_command(true, " 2/3 \nmore"), Some("2/3".into()));
        assert_eq!(line.from_command(true, ""), None);
        assert_eq!(line.from_command(false, "x"), None);
        let json = src("command = [\"x\"]\njson = \"identity\"");
        assert_eq!(
            json.from_command(true, r#"{"identity":"Spotify","playing":true}"#),
            Some("Spotify".into())
        );
        assert_eq!(json.from_command(true, r#"{"identity":""}"#), None);
        assert_eq!(json.from_command(true, "{garbled"), None);
    }

    #[test]
    fn bluetooth_names() {
        assert_eq!(connected_devices::<&str>(&[]), None);
        assert_eq!(connected_devices(&["", " "]), None);
        assert_eq!(
            connected_devices(&["WH-1000XM4"]),
            Some("WH-1000XM4".into())
        );
        assert_eq!(
            connected_devices(&["WH-1000XM4", "", "MX Keys"]),
            Some("WH-1000XM4 +1".into())
        );
    }
}
