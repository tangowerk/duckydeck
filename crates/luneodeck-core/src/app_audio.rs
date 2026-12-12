//! Per-app volume: playback streams (sink inputs, read by
//! [`crate::pulse`]), grouped into apps, and the changes to them.
//!
//! The dial picks one of the apps that are playing (pressed turn) and sets
//! its streams.

use crate::dial::AudioOp;

/// One playback stream of an app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub index: u32,
    /// `application.name`, e.g. "Spotify", "Google Chrome".
    pub name: Option<String>,
    /// `application.process.binary`, e.g. "spotify" (from the client when
    /// the stream lacks it).
    pub binary: Option<String>,
    /// `application.icon_name` and `application.id`.
    pub ids: Vec<String>,
    /// First channel in percent (over-amplified = 100).
    pub volume: u8,
    pub muted: bool,
}

impl Stream {
    /// Name shown for the app: application name, else binary. ALSA
    /// clients are named "PipeWire ALSA [cliamp]" – shown as "cliamp".
    pub fn label(&self) -> Option<&str> {
        let alsa = self.name.as_deref().and_then(|n| {
            n.strip_prefix("PipeWire ALSA [")
                .and_then(|n| n.strip_suffix(']'))
        });
        alsa.or(self.name.as_deref()).or(self.binary.as_deref())
    }

    /// Match of `app` (a label or a configured name) against label,
    /// application name, binary, icon name or id, ignoring case and
    /// treating spaces as dashes ("Google Chrome" = "google-chrome").
    pub fn is_app(&self, app: &str) -> bool {
        let app = normalize(app);
        [self.label(), self.name.as_deref(), self.binary.as_deref()]
            .into_iter()
            .flatten()
            .chain(self.ids.iter().map(String::as_str))
            .any(|n| normalize(n) == app)
    }
}

fn normalize(s: &str) -> String {
    s.trim().to_lowercase().replace(' ', "-")
}

/// Streams of `app`.
pub fn matching<'a>(streams: &'a [Stream], app: &str) -> Vec<&'a Stream> {
    streams.iter().filter(|s| s.is_app(app)).collect()
}

/// Apps that are playing, one label each, in stream order.
pub fn apps(streams: &[Stream]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in streams {
        if let Some(l) = s.label()
            && !out.iter().any(|o| normalize(o) == normalize(l))
        {
            out.push(l.to_owned());
        }
    }
    out
}

/// The app `delta` steps from `current` (cyclic); from the first app when
/// `current` is not playing. `None` when nothing plays.
pub fn select(apps: &[String], current: Option<&str>, delta: i32) -> Option<String> {
    let n = i32::try_from(apps.len()).ok().filter(|n| *n > 0)?;
    let pos = current.and_then(|c| apps.iter().position(|a| normalize(a) == normalize(c)));
    let next = match pos {
        // Bounded by `apps.len()`.
        Some(p) => (p as i32 + delta).rem_euclid(n),
        None => 0,
    };
    apps.get(next as usize).cloned()
}

/// Shown level of an app: first stream's volume, muted when all are.
pub fn level(streams: &[&Stream]) -> (Option<u8>, bool) {
    let volume = streams.first().map(|s| s.volume);
    let muted = !streams.is_empty() && streams.iter().all(|s| s.muted);
    (volume, muted)
}
/// Changes that move all streams of an app by `delta` detents. All end
/// on the same level (first stream + delta), clamped to 0–100 %; muted
/// streams are unmuted.
pub fn twist(streams: &[&Stream], step: u8, delta: i32) -> Vec<AudioOp> {
    let Some(first) = streams.first() else {
        return Vec::new();
    };
    if delta == 0 {
        return Vec::new();
    }
    let target = (i64::from(first.volume) + i64::from(step) * i64::from(delta)).clamp(0, 100);
    // Within 0–100 by the clamp.
    let percent = target as u8;
    let unmute = streams
        .iter()
        .filter(|s| s.muted)
        .map(|s| AudioOp::StreamMute {
            index: s.index,
            mute: false,
        });
    unmute
        .chain(streams.iter().map(|s| AudioOp::StreamVolume {
            index: s.index,
            percent,
        }))
        .collect()
}

/// Changes that toggle mute: unmute all if all are muted, else mute all.
pub fn press(streams: &[&Stream]) -> Vec<AudioOp> {
    let (_, muted) = level(streams);
    streams
        .iter()
        .map(|s| AudioOp::StreamMute {
            index: s.index,
            mute: !muted,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(
        index: u32,
        name: &str,
        binary: Option<&str>,
        ids: &[&str],
        volume: u8,
        muted: bool,
    ) -> Stream {
        Stream {
            index,
            name: Some(name.into()),
            binary: binary.map(Into::into),
            ids: ids.iter().map(|i| (*i).to_owned()).collect(),
            volume,
            muted,
        }
    }

    fn streams() -> Vec<Stream> {
        vec![
            stream(12, "Spotify", Some("spotify"), &[], 70, false),
            stream(13, "mpv", None, &[], 100, true),
            stream(14, "Chromium", None, &[], 40, false),
            stream(
                16,
                "Google Chrome",
                Some("chrome"),
                &["google-chrome"],
                50,
                false,
            ),
            stream(15, "Chromium", None, &[], 90, false),
        ]
    }

    fn by_name<'a>(s: &'a [Stream], app: &str) -> Vec<&'a Stream> {
        matching(s, app)
    }

    #[test]
    fn matches_apps() {
        let s = streams();
        assert_eq!(by_name(&s, "spotify").len(), 1);
        assert_eq!(by_name(&s, "SPOTIFY").len(), 1);
        assert_eq!(by_name(&s, "chromium").len(), 2);
        assert!(by_name(&s, "firefox").is_empty());
        // Window class differs from the stream name.
        assert_eq!(by_name(&s, "google-chrome").len(), 1);
        assert_eq!(by_name(&s, "Google Chrome").len(), 1);
        assert_eq!(by_name(&s, "chrome").len(), 1);
        assert_eq!(level(&by_name(&s, "chromium")), (Some(40), false));
        assert_eq!(level(&by_name(&s, "mpv")), (Some(100), true));
        assert_eq!(level(&[]), (None, false));
    }

    fn vol(index: u32, percent: u8) -> AudioOp {
        AudioOp::StreamVolume { index, percent }
    }

    fn mute(index: u32, mute: bool) -> AudioOp {
        AudioOp::StreamMute { index, mute }
    }

    #[test]
    fn builds_ops() {
        let s = streams();
        let chromium = by_name(&s, "chromium");
        assert_eq!(twist(&chromium, 5, 2), [vol(14, 50), vol(15, 50)]);
        assert_eq!(twist(&by_name(&s, "spotify"), 5, -20), [vol(12, 0)]);
        assert_eq!(
            twist(&by_name(&s, "mpv"), 5, 1),
            [mute(13, false), vol(13, 100)]
        );
        assert!(twist(&chromium, 5, 0).is_empty());
        assert!(twist(&[], 5, 1).is_empty());
        assert_eq!(press(&chromium), [mute(14, true), mute(15, true)]);
        assert_eq!(press(&by_name(&s, "mpv")), [mute(13, false)]);
    }

    #[test]
    fn alsa_clients() {
        let s = [stream(
            23409,
            "PipeWire ALSA [cliamp]",
            None,
            &[],
            80,
            false,
        )];
        assert_eq!(s[0].label(), Some("cliamp"));
        assert_eq!(by_name(&s, "cliamp").len(), 1);
    }

    #[test]
    fn selects_apps() {
        let s = streams();
        let a = apps(&s);
        assert_eq!(a, ["Spotify", "mpv", "Chromium", "Google Chrome"]);
        assert_eq!(select(&a, None, 1).as_deref(), Some("Spotify"));
        assert_eq!(select(&a, Some("mpv"), 1).as_deref(), Some("Chromium"));
        assert_eq!(
            select(&a, Some("spotify"), -1).as_deref(),
            Some("Google Chrome")
        );
        assert_eq!(select(&a, Some("Google Chrome"), 2).as_deref(), Some("mpv"));
        assert_eq!(select(&a, Some("firefox"), 1).as_deref(), Some("Spotify"));
        assert_eq!(select(&[], Some("mpv"), 1), None);
    }
}
