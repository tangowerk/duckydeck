//! Runs dial jobs one after another and keeps the shown levels current.
//!
//! Turns arriving while a job runs are summed up, so fast spinning ends in
//! one change instead of a queue. Audio goes through one connection to the
//! audio server ([`Pulse`]), whose events keep the levels current; it is
//! reopened when it drops. Brightness is set through logind; it has no
//! event source and is read back from sysfs after each change. App volume dials arrive with the app picked on the
//! deck and act on the last read streams.

use std::time::Duration;

use luneodeck_core::app_audio;
use luneodeck_core::backlight;
use luneodeck_core::dial::{AudioOp, Dial, Levels, Op};
use luneodeck_core::pulse::{self, Pulse};
use luneodeck_core::status::Trigger;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;

use crate::device::DeckEvent;
use crate::texts;

/// Pause before connecting to the audio server again.
const RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    Twist(Dial, i32),
    Press(Dial),
    /// An audio change from a key (e.g. the next output).
    Audio(AudioOp),
    RefreshAudio,
}

pub async fn worker(
    mut jobs: UnboundedReceiver<Job>,
    events: UnboundedSender<DeckEvent>,
    texts: UnboundedSender<texts::Msg>,
) {
    let mut levels = Levels {
        brightness: display_percent(),
        ..Levels::default()
    };
    let _ = events.send(DeckEvent::Levels(levels.clone()));
    let mut audio = Audio::default();
    loop {
        let mut batch = Vec::new();
        let (retry, connected) = (audio.retry, audio.pulse.is_some());
        tokio::select! {
            job = jobs.recv() => match job {
                Some(j) => batch.push(j),
                None => return,
            },
            res = audio.event() => match res {
                Ok(_) => batch.push(Job::RefreshAudio),
                Err(e) => audio.lost(&e),
            },
            () = tokio::time::sleep_until(retry), if !connected => {
                if audio.connect().await {
                    batch.push(Job::RefreshAudio);
                }
            }
        }
        while let Ok(j) = jobs.try_recv() {
            batch.push(j);
        }
        if audio.take_events() {
            batch.push(Job::RefreshAudio);
        }
        if batch.is_empty() {
            continue;
        }
        let mut refresh_audio = false;
        let mut brightness = false;
        for job in coalesce(batch) {
            let ops = match &job {
                Job::Twist(Dial::AppVolume { app, step }, delta) => {
                    app_ops(&levels, app, |s| app_audio::twist(s, *step, *delta))
                }
                Job::Press(Dial::AppVolume { app, .. }) => app_ops(&levels, app, app_audio::press),
                Job::Twist(d, delta) => {
                    brightness |= matches!(d, Dial::Brightness { .. });
                    d.twist(*delta).into_iter().collect()
                }
                Job::Press(d) => d.press().into_iter().collect(),
                Job::Audio(op) => vec![Op::Audio(op.clone())],
                Job::RefreshAudio => Vec::new(),
            };
            refresh_audio |= matches!(job, Job::RefreshAudio);
            for op in ops {
                match op {
                    Op::Audio(a) => {
                        refresh_audio = true;
                        audio.apply(&a).await;
                    }
                    Op::Brightness(delta) => {
                        if let Err(e) = crate::system::step_display(delta).await {
                            tracing::warn!(error = %e, "brightness change failed");
                        }
                    }
                }
            }
        }
        let before = levels.clone();
        if refresh_audio {
            audio.read(&mut levels).await;
            let _ = texts.send(texts::Msg::Event(Trigger::Audio));
            if levels.output != before.output {
                let _ = texts.send(texts::Msg::AudioOutput(levels.output.clone()));
            }
        }
        if brightness {
            levels.brightness = display_percent();
        }
        if levels != before {
            let _ = events.send(DeckEvent::Levels(levels.clone()));
        }
    }
}

/// Display backlight level in percent, straight from sysfs.
fn display_percent() -> Option<u8> {
    backlight::display(std::path::Path::new(backlight::BACKLIGHT_DIR))?.percent()
}

/// The audio server connection, if there is one.
struct Audio {
    pulse: Option<Pulse>,
    retry: Instant,
    /// Whether the last failure was logged as a warning already.
    warned: bool,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            pulse: None,
            retry: Instant::now(),
            warned: false,
        }
    }
}

impl Audio {
    async fn connect(&mut self) -> bool {
        let res = async {
            let mut p = Pulse::connect(&pulse::client_name("luneodeck")).await?;
            p.subscribe().await?;
            Ok::<_, pulse::PulseError>(p)
        }
        .await;
        match res {
            Ok(p) => {
                tracing::info!("audio server connected");
                self.pulse = Some(p);
                self.warned = false;
                true
            }
            Err(e) => {
                self.lost(&e);
                false
            }
        }
    }

    fn lost(&mut self, e: &pulse::PulseError) {
        if self.warned {
            tracing::debug!(error = %e, "audio server unavailable");
        } else {
            tracing::warn!(error = %e, "audio server unavailable, retrying");
            self.warned = true;
        }
        self.pulse = None;
        self.retry = Instant::now() + RETRY;
    }

    /// Next server event; pending forever without a connection.
    async fn event(&mut self) -> pulse::Result<pulse::Event> {
        match self.pulse.as_mut() {
            Some(p) => p.event().await,
            None => std::future::pending().await,
        }
    }

    fn take_events(&mut self) -> bool {
        self.pulse
            .as_mut()
            .is_some_and(|p| !p.take_events().is_empty())
    }

    async fn apply(&mut self, op: &AudioOp) {
        let Some(p) = self.pulse.as_mut() else {
            tracing::debug!(?op, "no audio server");
            return;
        };
        if let Err(e) = p.apply(op).await {
            tracing::warn!(?op, error = %e, "audio change failed");
            if matches!(e, pulse::PulseError::Closed | pulse::PulseError::Io(_)) {
                self.lost(&e);
            }
        }
    }

    async fn read(&mut self, levels: &mut Levels) {
        let Some(p) = self.pulse.as_mut() else {
            return;
        };
        if let Err(e) = p.read(levels).await {
            self.lost(&e);
        }
    }
}

/// Changes for the picked app's streams; none when no app is picked.
fn app_ops(
    levels: &Levels,
    app: &Option<String>,
    f: impl FnOnce(&[&app_audio::Stream]) -> Vec<AudioOp>,
) -> Vec<Op> {
    app.as_deref().map_or_else(Vec::new, |a| {
        f(&app_audio::matching(&levels.streams, a))
            .into_iter()
            .map(Op::Audio)
            .collect()
    })
}

/// Sums consecutive turns of the same dial and drops duplicate refreshes.
fn coalesce(batch: Vec<Job>) -> Vec<Job> {
    let mut out: Vec<Job> = Vec::with_capacity(batch.len());
    let mut refresh = false;
    for job in batch {
        match (out.last_mut(), &job) {
            (_, Job::RefreshAudio) => refresh = true,
            (Some(Job::Twist(d0, sum)), Job::Twist(d, delta)) if d0 == d => *sum += delta,
            _ => out.push(job),
        }
    }
    if refresh {
        out.push(Job::RefreshAudio);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: Dial = Dial::Volume { step: 5 };
    const B: Dial = Dial::Brightness { step: 5 };

    #[test]
    fn coalesces_turns() {
        let batch = vec![
            Job::Twist(V, 1),
            Job::RefreshAudio,
            Job::Twist(V, 2),
            Job::Twist(B, -1),
            Job::Twist(B, 1),
            Job::Press(V),
            Job::RefreshAudio,
            Job::Twist(V, -1),
        ];
        assert_eq!(
            coalesce(batch),
            [
                Job::Twist(V, 3),
                Job::Twist(B, 0),
                Job::Press(V),
                Job::Twist(V, -1),
                Job::RefreshAudio,
            ]
        );
    }
}
