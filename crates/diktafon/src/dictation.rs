//! GPUI-side state of the dictation pipeline, driven by events from the
//! hotkey/capture thread and the daemon transport. The pill overlay renders
//! from this entity.

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::{App, AppContext, Entity};
use std::time::{Duration, Instant};

/// How long a transient status line (a refused language switch) holds the pill.
pub const NOTICE_HOLD: Duration = Duration::from_millis(1400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// Hotkey pressed; waiting for the mic to actually deliver samples.
    Arming,
    Recording,
    /// Hotkey released; remaining chunks are being transcribed.
    Transcribing,
    /// The daemon started the polish pass; the final text is imminent.
    Polishing,
}

pub enum PhaseEvent {
    RecordingArmed,
    RecordingStarted,
    RecordingStopped,
    PolishingStarted,
    /// A chunk finished transcribing while the session is still running.
    Partial(String),
    /// Language locked for the current session (pinned or detected).
    LanguageLocked(String),
    /// The session restarted in another language, by the switch hotkey or
    /// the re-check while recording.
    LanguageSwitched(String),
    /// A transient status line for the pill, such as why a switch failed.
    Notice(String),
    /// The session produced a final text, an error, or nothing.
    SessionEnded {
        error: Option<String>,
        cancelled: bool,
    },
    /// The daemon is still fetching a model (first run); sessions wait on it.
    DownloadProgress {
        model: String,
        percent: u8,
    },
    /// The daemon finished provisioning and can serve sessions.
    DownloadFinished,
    /// A daemon was spawned for this session; it loads models before it can
    /// transcribe, which is seconds of waiting the user must not read as a
    /// hang.
    DaemonStarting,
    /// The spawned daemon answered (or gave up); it is no longer starting.
    DaemonReady,
}

/// How the last session ended; drives the pill's closing beat.
#[derive(Clone, PartialEq)]
pub enum Outcome {
    Pasted,
    Cancelled,
    Failed(String),
}

pub struct Dictation {
    pub phase: Phase,
    /// Transcribed text accumulated so far in the current session.
    pub partial: String,
    pub outcome: Option<Outcome>,
    /// Model download underway on the daemon, shown instead of the session
    /// content so a first run does not look like a hang.
    pub download: Option<Download>,
    /// A spawned daemon is still loading its models (~6s); the wait after
    /// release belongs to the load, not to transcription.
    pub starting: bool,
    /// Language locked for the current session, either pinned in multi-language
    /// mode or detected mid-speech in Auto mode.
    pub locked_language: Option<String>,
    /// Times the current session switched language; the pill replays the
    /// tag reveal on each.
    pub language_switches: u32,
    /// A transient status line and when it was raised; shown for
    /// [`NOTICE_HOLD`].
    pub notice: Option<(String, Instant)>,
}

impl Dictation {
    /// The transient status line, while it still holds.
    pub fn live_notice(&self) -> Option<&str> {
        self.notice
            .as_ref()
            .filter(|(_, at)| at.elapsed() < NOTICE_HOLD)
            .map(|(text, _)| text.as_str())
    }
}

#[derive(Clone, PartialEq)]
pub struct Download {
    pub model: String,
    pub percent: u8,
}

impl Dictation {
    /// Create the entity and a receive loop that applies `events` to it,
    /// notifying observers on every change (Zed's repl-kernel pattern). An
    /// async channel means no idle wakeups and one observer effect per event,
    /// so even brief phases are observable.
    pub fn spawn(cx: &mut App, mut events: UnboundedReceiver<PhaseEvent>) -> Entity<Dictation> {
        let entity = cx.new(|_| Dictation {
            phase: Phase::Idle,
            partial: String::new(),
            outcome: None,
            starting: false,
            download: None,
            locked_language: None,
            language_switches: 0,
            notice: None,
        });
        cx.spawn({
            let entity = entity.clone();
            async move |cx| {
                while let Some(event) = events.next().await {
                    entity.update(cx, |dictation, cx| {
                        dictation.apply(event);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
        entity
    }

    fn apply(&mut self, event: PhaseEvent) {
        self.phase = match event {
            PhaseEvent::RecordingArmed => {
                self.outcome = None;
                self.locked_language = None;
                self.language_switches = 0;
                self.notice = None;
                Phase::Arming
            }
            PhaseEvent::RecordingStarted => {
                self.partial.clear();
                Phase::Recording
            }
            PhaseEvent::Partial(text) => {
                if !self.partial.is_empty() {
                    self.partial.push(' ');
                }
                self.partial.push_str(&text);
                self.phase
            }
            PhaseEvent::LanguageLocked(lang) if self.phase != Phase::Idle => {
                self.locked_language = Some(lang);
                self.phase
            }
            PhaseEvent::LanguageLocked(_) => self.phase,
            PhaseEvent::LanguageSwitched(lang) if self.phase == Phase::Recording => {
                self.locked_language = Some(lang);
                self.language_switches += 1;
                // Partials belong to the abandoned session.
                self.partial.clear();
                self.phase
            }
            PhaseEvent::Notice(text) if self.phase == Phase::Recording => {
                self.notice = Some((text, Instant::now()));
                self.phase
            }
            PhaseEvent::LanguageSwitched(_) | PhaseEvent::Notice(_) => self.phase,
            PhaseEvent::RecordingStopped => Phase::Transcribing,
            // Only a live session's polish matters; a stale frame from a
            // timed-out session must not flip Idle or a new Recording.
            PhaseEvent::PolishingStarted if self.phase == Phase::Transcribing => Phase::Polishing,
            PhaseEvent::PolishingStarted => self.phase,
            PhaseEvent::SessionEnded { error, cancelled } => {
                self.outcome = Some(match error {
                    Some(error) => Outcome::Failed(error),
                    None if cancelled => Outcome::Cancelled,
                    None => Outcome::Pasted,
                });
                Phase::Idle
            }
            PhaseEvent::DownloadProgress { model, percent } => {
                self.download = Some(Download { model, percent });
                self.phase
            }
            PhaseEvent::DownloadFinished => {
                self.download = None;
                self.phase
            }
            PhaseEvent::DaemonStarting => {
                self.starting = true;
                self.phase
            }
            PhaseEvent::DaemonReady => {
                self.starting = false;
                self.phase
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording() -> Dictation {
        let mut dictation = Dictation {
            phase: Phase::Idle,
            partial: String::new(),
            outcome: None,
            download: None,
            starting: false,
            locked_language: None,
            language_switches: 0,
            notice: None,
        };
        dictation.apply(PhaseEvent::RecordingArmed);
        dictation.apply(PhaseEvent::RecordingStarted);
        dictation
    }

    #[test]
    fn a_language_switch_flips_the_tag_without_a_notice() {
        let mut dictation = recording();
        dictation.apply(PhaseEvent::LanguageLocked("en".into()));
        dictation.apply(PhaseEvent::Partial("stale".into()));
        dictation.apply(PhaseEvent::LanguageSwitched("hr".into()));
        assert_eq!(dictation.locked_language.as_deref(), Some("hr"));
        assert_eq!(dictation.live_notice(), None);
        assert_eq!(dictation.language_switches, 1);
        assert!(dictation.partial.is_empty());

        dictation.apply(PhaseEvent::RecordingArmed);
        assert_eq!(dictation.language_switches, 0);
    }

    #[test]
    fn a_refused_switch_says_why_for_a_beat() {
        let mut dictation = recording();
        dictation.apply(PhaseEvent::Notice("Croatian download queued".into()));
        assert_eq!(dictation.live_notice(), Some("Croatian download queued"));

        dictation.notice = Some(("old".into(), Instant::now() - NOTICE_HOLD));
        assert_eq!(
            dictation.live_notice(),
            None,
            "the notice holds only briefly"
        );
    }

    #[test]
    fn a_switch_outside_recording_changes_nothing() {
        let mut dictation = recording();
        dictation.apply(PhaseEvent::RecordingStopped);
        dictation.apply(PhaseEvent::LanguageSwitched("hr".into()));
        dictation.apply(PhaseEvent::Notice("late".into()));
        assert_eq!(dictation.locked_language, None);
        assert_eq!(dictation.live_notice(), None);
    }
}
