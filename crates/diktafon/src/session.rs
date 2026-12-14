//! One dictation, from keypress to pasted text. The hotkey loop only tells
//! this module that the key went down, came up, or that Escape was pressed;
//! everything the gesture implies — arming the microphone, streaming to the
//! daemon, cues, pasting, timings, and the phase events the UI mirrors — is
//! decided here, so the lifecycle can be read in one place.

use crate::capture::{
    AutoLanguageGate, ChunkRouter, Lock, RecheckCallback, Recorder, RestartCallback, Session,
};
use crate::config::{HOLD_THRESHOLD, HotkeyBehavior, SessionSettings, language_name};
use crate::dictation::PhaseEvent;
use crate::downloads::{DownloadState, ModelDownloads};
use crate::permissions;
use crate::slid::{LanguageIdentifier, LanguageScores, LanguageTally};
use crate::transport::{DaemonClient, ModelSelectionControl};
use crate::{muting, paste, sounds, stats};
use diktafon_protocol::{Msg, SessionConfig};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a mic may take to deliver its first samples; Bluetooth devices
/// can need hundreds of milliseconds.
const MIC_READY_TIMEOUT: Duration = Duration::from_millis(1500);

/// How a dictation ended. The two failures are recorded alike but felt
/// differently: only the daemon failing gets an error cue, since a paste that
/// needs Accessibility already shows its reason in the pill.
#[derive(Debug, PartialEq)]
enum Outcome {
    Pasted,
    /// Nothing to paste: silence, or too little speech to transcribe.
    Empty,
    /// The input delivered only digital silence: no permission, or a
    /// device that is muted or gone.
    NoAudio,
    PasteFailed,
    TranscriptionFailed,
}

impl Outcome {
    fn label(&self) -> &'static str {
        match self {
            Outcome::Pasted => "pasted",
            Outcome::Empty => "empty",
            Outcome::NoAudio => "no_audio",
            Outcome::PasteFailed | Outcome::TranscriptionFailed => "error",
        }
    }
}

/// Whether a dictation that produced nothing should be reported as a
/// failure. Digital silence plus a missing grant is the case worth naming:
/// with the grant in hand a device can idle at exact zeros for its own
/// reasons, and a quiet ending beats crying wolf on every empty take.
fn missing_microphone_access(
    heard: bool,
    microphone: crate::permissions::MicrophoneAccess,
) -> bool {
    !heard && microphone != crate::permissions::MicrophoneAccess::Granted
}

/// What the daemon's answer means for the user: the text to surface, and how
/// the dictation ended. `paste` returns the reason pasting failed, if it did.
fn classify(
    result: anyhow::Result<String>,
    paste: impl FnOnce(&str) -> Option<String>,
) -> (Option<String>, Outcome) {
    match result {
        Ok(text) if text.is_empty() => {
            println!("(no speech)");
            (None, Outcome::Empty)
        }
        Ok(text) => {
            println!(">>> {text}");
            match paste(&text) {
                Some(reason) => (Some(reason), Outcome::PasteFailed),
                None => (None, Outcome::Pasted),
            }
        }
        Err(e) => {
            eprintln!("inference error: {e:#}");
            (
                Some("Transcription failed".to_string()),
                Outcome::TranscriptionFailed,
            )
        }
    }
}

/// The in-flight dictation: the live capture session plus the instants the
/// timings are derived from, so a cancel discards both together.
struct Live {
    session: Session,
    pressed_at: Instant,
    mic_ready_ms: u64,
    /// The behavior the session started under; a mode switch in Settings
    /// mid-dictation must not strand a held key or swallow a press.
    behavior: HotkeyBehavior,
    /// When the hotkey went down, as the event arrived; `pressed_at` is
    /// later whenever the loop was busy.
    key_down_at: Instant,
    /// A hold-or-press key came back up as a press: the dictation now runs
    /// until the next press.
    latched: bool,
    /// Playback muted for this dictation; dropping it restores. Taking it
    /// early in an end path lets the session's own cues play unmuted.
    muted: Option<muting::Muted>,
    /// Filename the recording is retained under, minted at press and already
    /// sent to the daemon for the history link; `None` when retention is off.
    recording: Option<String>,
    /// Set when auto-detect heard a language whose models are not on disk:
    /// the reason to show, for a session the daemon was never told about.
    rejection: Arc<Mutex<Option<String>>>,
    switcher: LanguageSwitcher,
}

impl Live {
    fn ends_on_next_press(&self) -> bool {
        self.latched || self.behavior == HotkeyBehavior::Toggle
    }
}

pub struct Dictations {
    recorder: Recorder,
    daemon: DaemonClient,
    downloads: ModelDownloads,
    /// `None` when the audio device could not be opened at all; dictation
    /// still works, silently.
    sounds: Option<sounds::Sounds>,
    settings: Arc<Mutex<SessionSettings>>,
    phases: futures::channel::mpsc::UnboundedSender<PhaseEvent>,
    /// Which physical key types "v" under the current layout, refreshed by the
    /// UI thread as each dictation arms.
    v_keycode: Arc<AtomicU32>,
    /// Lazily initialized Silero 95 classifier, only loaded in Auto mode.
    slid: Arc<Mutex<Option<LanguageIdentifier>>>,
    live: Option<Live>,
}

/// What the hotkey coming up does to the dictation in flight.
#[derive(Debug, PartialEq, Eq)]
enum KeyUp {
    Finish,
    /// Keep recording until the next press.
    Latch,
    Ignore,
}

fn key_up_action(behavior: HotkeyBehavior, held: Duration) -> KeyUp {
    match behavior {
        HotkeyBehavior::Hold => KeyUp::Finish,
        HotkeyBehavior::Toggle => KeyUp::Ignore,
        HotkeyBehavior::HoldOrPress if held < HOLD_THRESHOLD => KeyUp::Latch,
        HotkeyBehavior::HoldOrPress => KeyUp::Finish,
    }
}

impl Dictations {
    pub fn new(
        recorder: Recorder,
        daemon: DaemonClient,
        downloads: ModelDownloads,
        settings: Arc<Mutex<SessionSettings>>,
        phases: futures::channel::mpsc::UnboundedSender<PhaseEvent>,
        v_keycode: Arc<AtomicU32>,
    ) -> Self {
        let sounds = match sounds::Sounds::new() {
            Ok(sounds) => Some(sounds),
            Err(e) => {
                eprintln!("feedback sounds disabled: {e:#}");
                None
            }
        };
        let slid = Arc::new(Mutex::new(None));
        if settings.lock().unwrap().is_auto_detect_active() {
            LanguageIdentifier::warm_in_background(slid.clone());
        }
        Self {
            recorder,
            daemon,
            downloads,
            sounds,
            settings,
            phases,
            v_keycode,
            slid,
            live: None,
        }
    }

    /// The hotkey went down. It starts a dictation, or stops and pastes one
    /// that is waiting for its next press.
    pub fn key_down(&mut self, at: Instant) {
        match &self.live {
            Some(live) if live.ends_on_next_press() => self.release(),
            Some(_) => {}
            None => {
                let behavior = self.settings.lock().unwrap().hotkey_behavior;
                self.press(behavior, at);
            }
        }
    }

    /// The hotkey came up. A held dictation ends here; a toggled or latched
    /// one waits for the next press.
    pub fn key_up(&mut self, at: Instant) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if live.latched {
            return;
        }
        let held = at.saturating_duration_since(live.key_down_at);
        match key_up_action(live.behavior, held) {
            KeyUp::Finish => self.release(),
            KeyUp::Latch => live.latched = true,
            KeyUp::Ignore => {}
        }
    }

    /// Arm the microphone and start streaming. Ignored while a dictation is
    /// already in flight, so a repeated key-down cannot open a second one.
    /// Refused while a rerun owns the daemon: recording into a session the
    /// daemon never started would silently eat speech.
    fn press(&mut self, behavior: HotkeyBehavior, key_down_at: Instant) {
        if self.live.is_some() {
            return;
        }
        if self.daemon.is_reprocessing() {
            eprintln!("a retranscription is running; try again in a moment");
            self.play(sounds::Cue::Error);
            self.emit(PhaseEvent::RecordingArmed);
            self.ended(Some("Retranscription running".into()), false);
            return;
        }
        if permissions::microphone() == permissions::MicrophoneAccess::NotAsked {
            // Opening the device now would make macOS record a denial with no
            // prompt, and nothing could ask afterwards.
            eprintln!("microphone access has not been granted yet");
            self.play(sounds::Cue::Error);
            // The pill only opens on an armed session, so an error reported
            // before arming is one the user never sees.
            self.emit(PhaseEvent::RecordingArmed);
            self.ended(Some("Allow the microphone in Settings".into()), false);
            return;
        }
        if let Some(reason) = self.unready_active_language() {
            eprintln!("{reason}");
            self.play(sounds::Cue::Error);
            self.emit(PhaseEvent::RecordingArmed);
            self.ended(Some(reason), false);
            return;
        }
        let pressed_at = Instant::now();
        // Before the recorder: the daemon may have to be spawned and load its
        // models, and that runs while the user is still speaking.
        let (
            auto_mode,
            pinned_language,
            configured,
            fallback,
            mut config,
            preferred_input,
            recording,
        ) = {
            let settings = self.settings.lock().unwrap();
            let auto_mode = settings.is_auto_detect_active();
            let pinned_language = initial_locked_language(&settings);
            let configured: Vec<String> = settings
                .languages
                .iter()
                .map(|profile| profile.language.clone())
                .collect();
            let fallback = settings.active_profile().language;
            (
                auto_mode,
                pinned_language,
                configured,
                fallback,
                settings.session(),
                settings.preferred_input().map(str::to_owned),
                settings.retain_recordings.then(crate::recordings::new_name),
            )
        };
        let recording_name = recording.as_deref().unwrap_or_default().to_owned();
        let rejection = Arc::new(Mutex::new(None));
        let switcher = LanguageSwitcher {
            settings: self.settings.clone(),
            models: self.daemon.models.clone(),
            phases: self.phases.clone(),
            downloads: self.downloads.clone(),
            recording: recording_name.clone(),
        };
        let router = if auto_mode {
            LanguageIdentifier::warm_in_background(self.slid.clone());
            let slid = self.slid.clone();
            let settings = self.settings.clone();
            let models = self.daemon.models.clone();
            let phases = self.phases.clone();
            let rec_name = recording_name.clone();
            let downloads = self.downloads.clone();
            let rejection = rejection.clone();
            let tally = Arc::new(Mutex::new(None));
            let recheck = language_recheck(
                self.slid.clone(),
                configured.clone(),
                tally.clone(),
                switcher.clone(),
            );
            let gate = AutoLanguageGate::new(self.daemon.chunk_tx.clone(), move |audio| {
                let scores = score_speech(&slid, audio, &configured);
                let detected = detected_language(scores.as_ref(), &fallback);
                match &scores {
                    Some(scores) => println!("detected language: {detected} ({scores})"),
                    None => println!("detected language: {detected} (no speech, fallback)"),
                }
                if let Some(reason) = unready_language(&detected, &settings, &downloads) {
                    *rejection.lock().unwrap() = Some(reason);
                    return Lock::Reject { language: detected };
                }
                let mut locked = LanguageTally::new(&detected);
                if let Some(scores) = &scores {
                    locked.add(scores);
                }
                *tally.lock().unwrap() = Some(locked);
                Lock::Start(apply_locked_language(
                    &detected, &rec_name, &settings, &models, &phases, true,
                ))
            });
            ChunkRouter::auto(gate, recheck)
        } else {
            // The daemon stamps this name into the history entry; the matching WAV
            // is written at release. Empty when retention is off.
            config.recording = recording_name;
            ChunkRouter::direct(self.daemon.chunk_tx.clone(), config)
        };
        let session =
            match self
                .recorder
                .start(router, preferred_input.as_deref(), recording.is_some())
            {
                Ok(session) => session,
                Err(e) => {
                    if !auto_mode {
                        // The daemon is already holding the session started above;
                        // without a Cancel it would wait for audio never coming.
                        let _ = self.daemon.chunk_tx.send(Msg::Cancel);
                    }
                    eprintln!("failed to start recording: {e:#}");
                    self.play(sounds::Cue::Error);
                    self.emit(PhaseEvent::RecordingArmed);
                    self.ended(Some("Microphone unavailable".into()), false);
                    return;
                }
            };
        self.emit(PhaseEvent::RecordingArmed);
        if let Some(lang) = pinned_language {
            self.emit(PhaseEvent::LanguageLocked(lang));
        }
        // Stream::play() returning does not mean samples flow yet; wait so
        // slow mics don't eat first words. A queued release is handled next.
        if !session.wait_until_live(MIC_READY_TIMEOUT) {
            eprintln!("microphone produced no samples; is another app holding it?");
            let _ = session.stop();
            // Before the blocking finish() below: on a cold daemon that call
            // can sit for up to FINISH_TIMEOUT, and the cue is the only
            // feedback the user gets in the meantime.
            self.play(sounds::Cue::Error);
            self.recorder.mark_stream_failed();
            // stop() flushed the (empty) session to the daemon; consume its
            // result so it cannot be misdelivered to the next dictation.
            let _ = self.daemon.finish();
            self.ended(Some("Microphone unavailable".into()), false);
            return;
        }
        // Muting playback is this session's start signal: the recorded cue
        // would play straight into the device we just silenced, so it only
        // sounds when there was nothing to mute.
        let mut muted = None;
        if self.settings.lock().unwrap().mute_while_recording {
            muted = muting::Muted::engage();
        }
        if muted.is_none() {
            self.play(sounds::Cue::Start);
        }
        println!("recording...");
        self.live = Some(Live {
            session,
            pressed_at,
            mic_ready_ms: pressed_at.elapsed().as_millis() as u64,
            behavior,
            key_down_at,
            latched: false,
            muted,
            recording,
            rejection,
            switcher,
        });
        self.emit(PhaseEvent::RecordingStarted);
    }

    /// Move the dictation in flight to the next configured language: its
    /// daemon session restarts in that language and hears everything said
    /// so far. Does nothing without a dictation or a second language.
    pub fn switch_language(&mut self) {
        let Some(live) = self.live.as_ref() else {
            return;
        };
        let switcher = live.switcher.clone();
        live.session
            .restart(move |current| switcher.switch_from(current));
    }

    /// Stop recording, wait for the transcript, and paste it.
    fn release(&mut self) {
        let Some(mut live) = self.live.take() else {
            return;
        };
        let stopped_at = Instant::now();
        let captured = live.session.stop();
        // Playback back the moment capture ends, not when the transcript
        // lands; dropping the guard writes the saved state back. Stopping
        // first keeps the returning audio out of the recording tail.
        drop(live.muted.take());
        self.emit(PhaseEvent::RecordingStopped);
        // Retain the clip before the blocking finish(): the WAV is what makes a
        // poor transcription debuggable, and a storage failure must never stop
        // the paste, so it is logged and ignored. Cancel never reaches here.
        if let Some(name) = &live.recording
            && let Err(e) = crate::recordings::save(name, &captured.samples)
        {
            eprintln!("retaining the recording failed: {e:#}");
        }
        // A rejected session never reached the daemon, so no result is owed.
        // A language switch after the rejection revives it.
        let rejected = live.rejection.lock().unwrap().take();
        if !captured.reached_daemon {
            let reason = rejected.unwrap_or_else(|| "Recording failed".into());
            eprintln!("{reason}");
            self.play(sounds::Cue::Error);
            self.ended(Some(reason), false);
            return;
        }

        let (mut error, mut outcome) = classify(self.daemon.finish(), |text| {
            let failure = self.paste(text);
            println!("stop-to-paste: {:.2?}", stopped_at.elapsed());
            failure
        });
        if outcome == Outcome::Empty
            && missing_microphone_access(captured.heard_audio, permissions::microphone())
        {
            eprintln!(
                "the microphone delivered only silence and access is not granted; \
                 grant it in Settings > Advanced > Permissions"
            );
            error = Some("Microphone access needed".to_string());
            outcome = Outcome::NoAudio;
        }
        if matches!(outcome, Outcome::TranscriptionFailed | Outcome::NoAudio) {
            self.play(sounds::Cue::Error);
        }

        stats::append(&stats::Timing {
            at: diktafon_protocol::history::now_rfc3339(),
            mic_ready_ms: live.mic_ready_ms,
            recording_secs: recording_secs(live.pressed_at, live.mic_ready_ms, stopped_at),
            stop_to_paste_ms: stopped_at.elapsed().as_millis() as u64,
            cold_start: self.was_cold_start(live.pressed_at),
            outcome: outcome.label().into(),
        });
        // An empty transcript ends like a cancel: the pill plays its quiet
        // ending, keeping the success bloom to mean words actually landed.
        self.ended(error, outcome == Outcome::Empty);
    }

    /// Discard the dictation in flight. Does nothing when there is none.
    pub fn cancel(&mut self) {
        let Some(mut live) = self.live.take() else {
            return;
        };
        // Restore before the cancel cue: it must not play into the muted
        // device.
        drop(live.muted.take());
        live.session.cancel();
        self.play(sounds::Cue::Cancel);
        println!("cancelled");
        self.ended(None, true);
    }

    fn paste(&self, text: &str) -> Option<String> {
        let keycode = self.v_keycode.load(Ordering::Relaxed) as u16;
        paste::insert(text, keycode).err().map(|e| {
            eprintln!("paste failed (Accessibility permission?): {e:#}");
            "Paste needs Accessibility".to_string()
        })
    }

    /// Whether the daemon was spawned for this dictation, so the wait included
    /// loading models. The marker is consumed either way, so an older spawn
    /// can never label a later dictation cold.
    fn was_cold_start(&self, pressed_at: Instant) -> bool {
        self.daemon
            .spawned_at
            .lock()
            .unwrap()
            .take()
            .is_some_and(|at| at >= pressed_at)
    }

    /// Why the pinned language cannot be dictated yet, if its models are not
    /// on disk. Auto-detect answers this per dictation, once it knows the
    /// language.
    fn unready_active_language(&self) -> Option<String> {
        let settings = self.settings.lock().unwrap();
        if settings.is_auto_detect_active() {
            return None;
        }
        let profile = settings.active_profile();
        let state = self.downloads.state(&profile.selection())?;
        Some(unready_message(&profile.language, state))
    }

    fn play(&self, cue: sounds::Cue) {
        // The guard is dropped before playing: the settings window writes this
        // same mutex from the UI thread.
        let cues_on = self.settings.lock().unwrap().sound_cues;
        if cues_on && let Some(sounds) = &self.sounds {
            sounds.play(cue);
        }
    }

    fn emit(&self, event: PhaseEvent) {
        let _ = self.phases.unbounded_send(event);
    }

    fn ended(&self, error: Option<String>, cancelled: bool) {
        // A switch in pinned mode left the daemon on another language's
        // models; the next dictation starts in the pinned one.
        let models = self.settings.lock().unwrap().models();
        self.daemon.models.set(models);
        self.emit(PhaseEvent::SessionEnded { error, cancelled });
    }
}

fn initial_locked_language(settings: &SessionSettings) -> Option<String> {
    if settings.languages.len() <= 1 || settings.is_auto_detect_active() {
        return None;
    }
    Some(settings.active_profile().language)
}

/// Scores the configured languages on `audio`, or `None` when there is no
/// speech or no detector to score it with.
fn score_speech(
    slid: &Arc<Mutex<Option<LanguageIdentifier>>>,
    audio: &[f32],
    configured: &[String],
) -> Option<LanguageScores> {
    if crate::slid::trim_leading_silence(audio).is_empty() {
        return None;
    }
    let mut guard = slid.lock().unwrap();
    if guard.is_none() {
        match LanguageIdentifier::load_cached() {
            Ok(Some(identifier)) => *guard = Some(identifier),
            Ok(None) => return None,
            Err(e) => {
                eprintln!("loading language detector failed: {e:#}");
                return None;
            }
        }
    }
    guard.as_mut()?.score_languages(audio, configured)
}

/// Re-scores recent speech while an auto-detected dictation records and
/// moves it to the language the running mean favours, through the same
/// restart as the switch hotkey. `tally` holds the detection it locked on.
fn language_recheck(
    slid: Arc<Mutex<Option<LanguageIdentifier>>>,
    configured: Vec<String>,
    tally: Arc<Mutex<Option<LanguageTally>>>,
    switcher: LanguageSwitcher,
) -> RecheckCallback {
    Box::new(move |window| {
        let scores = score_speech(&slid, window, &configured)?;
        let mut guard = tally.lock().unwrap();
        let tally = guard.as_mut()?;
        tally.add(&scores);
        println!("language re-check: {scores}; {tally}");
        let target = tally.disagreement()?.to_owned();
        println!("re-check moves {} to {target}", tally.locked());
        let switcher = switcher.clone();
        let restart: RestartCallback = Box::new(move |_: Option<&str>| switcher.switch_to(&target));
        Some(restart)
    })
}

/// The scored winner, or `fallback` when nothing could be scored.
fn detected_language(scores: Option<&LanguageScores>, fallback: &str) -> String {
    scores.map_or(fallback, LanguageScores::best).to_string()
}

/// Why `language` cannot be dictated yet, if its models are not on disk.
fn unready_language(
    language: &str,
    settings: &Arc<Mutex<SessionSettings>>,
    downloads: &ModelDownloads,
) -> Option<String> {
    let selection = settings
        .lock()
        .unwrap()
        .languages
        .iter()
        .find(|profile| profile.language == language)?
        .selection();
    let state = downloads.state(&selection)?;
    Some(unready_message(language, state))
}

/// The pill text for a dictation in a language that is not downloaded yet.
/// Kept short: the pill stops growing at 260px, about 28 characters of text.
pub(crate) fn unready_message(language: &str, state: DownloadState) -> String {
    let name = language_name(language);
    match state {
        DownloadState::Failed => format!("{name} download failed"),
        DownloadState::Waiting => format!("{name} download queued"),
        DownloadState::Downloading { .. } => {
            let percent = state.percent().unwrap_or(0);
            format!("{name} downloading {percent}%")
        }
    }
}

fn apply_locked_language(
    locked_lang: &str,
    recording: &str,
    settings: &Arc<Mutex<SessionSettings>>,
    models: &ModelSelectionControl,
    phases: &futures::channel::mpsc::UnboundedSender<PhaseEvent>,
    persist: bool,
) -> SessionConfig {
    let config = adopt_language(locked_lang, recording, settings, models, persist);
    let _ = phases.unbounded_send(PhaseEvent::LanguageLocked(config.language.clone()));
    config
}

/// Point the daemon at `lang`'s models and return the session settings to
/// dictate in it. In auto mode the language also becomes the remembered one
/// for the next dictation.
fn adopt_language(
    lang: &str,
    recording: &str,
    settings: &Arc<Mutex<SessionSettings>>,
    models: &ModelSelectionControl,
    persist: bool,
) -> SessionConfig {
    let (mut config, adopted_models) = {
        let mut guard = settings.lock().unwrap();
        let changed = guard.record_detected_language(lang);
        if changed
            && persist
            && let Err(e) = guard.save()
        {
            eprintln!("saving detected language failed: {e:#}");
        }
        let profile = guard
            .profile(lang)
            .cloned()
            .unwrap_or_else(|| guard.active_profile());
        (
            guard.session_for(&profile),
            SessionSettings::models_for(profile),
        )
    };
    config.recording = recording.to_owned();
    models.set(adopted_models);
    config
}

/// Moves a dictation in flight to another language. Runs on the capture
/// thread, inside the router's restart, so the language it moves from is
/// the one the daemon session actually runs in.
#[derive(Clone)]
struct LanguageSwitcher {
    settings: Arc<Mutex<SessionSettings>>,
    models: ModelSelectionControl,
    phases: futures::channel::mpsc::UnboundedSender<PhaseEvent>,
    downloads: ModelDownloads,
    recording: String,
}

impl LanguageSwitcher {
    /// Settings for the language after `current`, or after the one the
    /// dictation would fall back to when nothing locked yet.
    fn switch_from(&self, current: Option<&str>) -> Option<SessionConfig> {
        let next = {
            let settings = self.settings.lock().unwrap();
            let current = current.map_or_else(|| settings.active_profile().language, str::to_owned);
            settings.next_language(&current)?
        };
        self.switch_to(&next)
    }

    /// Settings for continuing in `target`, announced to the pill. A
    /// language whose models are not on disk keeps the current session and
    /// says why instead.
    fn switch_to(&self, target: &str) -> Option<SessionConfig> {
        if let Some(reason) = unready_language(target, &self.settings, &self.downloads) {
            eprintln!("not switching to {target}: {reason}");
            let _ = self.phases.unbounded_send(PhaseEvent::Notice(reason));
            return None;
        }
        println!("switched language: {target}");
        let config = adopt_language(target, &self.recording, &self.settings, &self.models, true);
        let _ = self
            .phases
            .unbounded_send(PhaseEvent::LanguageSwitched(config.language.clone()));
        Some(config)
    }
}

/// Speech time only: the wait for the microphone belongs to arming, not to
/// how long the user spoke.
fn recording_secs(pressed_at: Instant, mic_ready_ms: u64, stopped_at: Instant) -> f32 {
    ((stopped_at - pressed_at).as_secs_f32() - mic_ready_ms as f32 / 1000.0).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unready_language_says_why_in_the_pill() {
        let halfway = DownloadState::Downloading {
            downloaded_bytes: 42,
            total_bytes: 100,
        };
        assert_eq!(unready_message("hr", halfway), "Croatian downloading 42%");
        assert_eq!(
            unready_message("hr", DownloadState::Waiting),
            "Croatian download queued"
        );
        assert_eq!(
            unready_message("hr", DownloadState::Failed),
            "Croatian download failed"
        );
    }

    #[test]
    fn unready_messages_fit_the_pill_for_every_language() {
        let done = DownloadState::Downloading {
            downloaded_bytes: 100,
            total_bytes: 100,
        };
        for (code, _) in crate::config::LANGUAGES {
            for state in [done, DownloadState::Waiting, DownloadState::Failed] {
                let message = unready_message(code, state);
                assert!(message.chars().count() <= 28, "{message}");
            }
        }
    }

    #[test]
    fn a_key_up_ends_a_hold_and_latches_a_press() {
        let press = HOLD_THRESHOLD - Duration::from_millis(1);
        let hold = HOLD_THRESHOLD;
        assert_eq!(
            key_up_action(HotkeyBehavior::HoldOrPress, press),
            KeyUp::Latch
        );
        assert_eq!(
            key_up_action(HotkeyBehavior::HoldOrPress, hold),
            KeyUp::Finish
        );
        assert_eq!(key_up_action(HotkeyBehavior::Hold, press), KeyUp::Finish);
        assert_eq!(key_up_action(HotkeyBehavior::Toggle, hold), KeyUp::Ignore);
    }

    #[test]
    fn outcome_labels_match_the_timings_format() {
        assert_eq!(Outcome::Pasted.label(), "pasted");
        assert_eq!(Outcome::Empty.label(), "empty");
        assert_eq!(Outcome::NoAudio.label(), "no_audio");
    }

    #[test]
    fn silence_is_only_an_error_without_the_grant() {
        use permissions::MicrophoneAccess::*;
        assert!(missing_microphone_access(false, NotAsked));
        assert!(missing_microphone_access(false, Denied));
        // Granted plus silence is an ordinary empty take, not an alarm.
        assert!(!missing_microphone_access(false, Granted));
        assert!(!missing_microphone_access(true, Denied));
        assert_eq!(Outcome::PasteFailed.label(), "error");
        assert_eq!(Outcome::TranscriptionFailed.label(), "error");
    }

    /// The pill's quiet ending is reserved for "nothing was dictated"; a
    /// failure must not borrow it.
    fn ends_quietly(outcome: &Outcome) -> bool {
        *outcome == Outcome::Empty
    }

    #[test]
    fn an_empty_transcript_pastes_nothing_and_ends_quietly() {
        let (error, outcome) = classify(Ok(String::new()), |_| panic!("must not paste"));
        assert_eq!(error, None);
        assert_eq!(outcome, Outcome::Empty);
        assert!(ends_quietly(&outcome));
    }

    #[test]
    fn a_transcript_is_pasted() {
        let mut pasted = None;
        let (error, outcome) = classify(Ok("hello".into()), |text| {
            pasted = Some(text.to_string());
            None
        });
        assert_eq!(pasted.as_deref(), Some("hello"));
        assert_eq!(error, None);
        assert_eq!(outcome, Outcome::Pasted);
        assert!(!ends_quietly(&outcome));
    }

    #[test]
    fn a_failed_paste_surfaces_its_reason_without_the_quiet_ending() {
        let (error, outcome) = classify(Ok("hello".into()), |_| Some("Needs Accessibility".into()));
        assert_eq!(error.as_deref(), Some("Needs Accessibility"));
        assert_eq!(outcome, Outcome::PasteFailed);
        assert!(!ends_quietly(&outcome));
    }

    #[test]
    fn a_daemon_failure_is_reported_and_never_pastes() {
        let (error, outcome) = classify(Err(anyhow::anyhow!("worker died")), |_| {
            panic!("must not paste")
        });
        assert_eq!(error.as_deref(), Some("Transcription failed"));
        assert_eq!(outcome, Outcome::TranscriptionFailed);
        assert!(!ends_quietly(&outcome));
    }

    #[test]
    fn recording_time_excludes_the_microphone_wait() {
        let pressed = Instant::now();
        let secs = recording_secs(pressed, 200, pressed + Duration::from_millis(1200));
        assert!((secs - 1.0).abs() < 0.01, "{secs}");

        // A release inside the arming wait is not negative speech.
        assert_eq!(
            recording_secs(pressed, 200, pressed + Duration::from_millis(100)),
            0.0
        );
    }

    #[test]
    fn locking_detected_language_updates_settings_models_and_emits_phase() {
        let mut initial = SessionSettings::default();
        initial.add_language("hr");
        assert!(initial.is_auto_detect_active());
        assert_eq!(initial.session().language, "en");

        let models = ModelSelectionControl::new(initial.models());
        let settings = Arc::new(Mutex::new(initial));
        let (phase_tx, mut phase_rx) = futures::channel::mpsc::unbounded();

        let config = apply_locked_language("hr", "clip.wav", &settings, &models, &phase_tx, false);

        assert_eq!(config.language, "hr");
        assert_eq!(config.recording, "clip.wav");
        assert_eq!(
            models.get(),
            diktafon_protocol::ModelSelection {
                transcription: diktafon_protocol::CROATIAN_TRANSCRIPTION_MODEL.into(),
                polishing: diktafon_protocol::CROATIAN_POLISHING_MODEL.into(),
            }
        );
        let locked_settings = settings.lock().unwrap();
        assert_eq!(
            locked_settings.active_language,
            crate::config::AUTO_LANGUAGE
        );
        assert_eq!(locked_settings.language, "hr");

        let event = phase_rx.try_recv().unwrap();
        assert!(matches!(event, PhaseEvent::LanguageLocked(lang) if lang == "hr"));
    }

    fn switcher_for(
        settings: SessionSettings,
    ) -> (
        LanguageSwitcher,
        futures::channel::mpsc::UnboundedReceiver<PhaseEvent>,
    ) {
        let models = ModelSelectionControl::new(settings.models());
        let (phases, phase_rx) = futures::channel::mpsc::unbounded();
        let downloads = ModelDownloads::spawn(None, models.clone(), || {});
        let switcher = LanguageSwitcher {
            settings: Arc::new(Mutex::new(settings)),
            models,
            phases,
            downloads,
            recording: "clip.wav".into(),
        };
        (switcher, phase_rx)
    }

    #[test]
    fn a_switch_moves_to_the_next_language_and_its_models() {
        let mut settings = SessionSettings::default();
        settings.add_language("hr");
        settings.set_active_language("en");
        let (switcher, mut phase_rx) = switcher_for(settings);

        let config = switcher.switch_from(Some("en")).unwrap();
        assert_eq!(config.language, "hr");
        assert_eq!(config.recording, "clip.wav");
        assert_eq!(
            switcher.models.get().transcription,
            diktafon_protocol::CROATIAN_TRANSCRIPTION_MODEL
        );
        // Pinned mode keeps its pin: the switch corrects this dictation only.
        assert_eq!(switcher.settings.lock().unwrap().active_language, "en");
        let event = phase_rx.try_recv().unwrap();
        assert!(matches!(event, PhaseEvent::LanguageSwitched(lang) if lang == "hr"));

        // Before anything locked, the cycle starts from the fallback.
        assert_eq!(switcher.switch_from(None).unwrap().language, "hr");
    }

    #[test]
    fn a_switch_after_a_rejected_detection_moves_past_the_rejected_language() {
        let mut settings = SessionSettings::default();
        settings.add_language("hr");
        assert!(settings.is_auto_detect_active());
        assert_eq!(settings.active_profile().language, "en");
        let (switcher, _phase_rx) = switcher_for(settings);
        let (tx, rx) = std::sync::mpsc::channel();
        let gate = AutoLanguageGate::new(tx, |_| Lock::Reject {
            language: "hr".into(),
        });
        let mut router = ChunkRouter::auto(gate, Box::new(|_| None));
        let frame = vec![0.1f32; 480];
        for _ in 0..crate::capture::MID_SPEECH_TRIGGER_SAMPLES.div_ceil(frame.len()) {
            router.on_frame(&frame, true);
        }
        router.restart(Box::new(move |current| switcher.switch_from(current)));
        let started: Vec<String> = rx
            .try_iter()
            .filter_map(|msg| match msg {
                Msg::Start(config) => Some(config.language),
                _ => None,
            })
            .collect();
        assert_eq!(
            started,
            ["en"],
            "the switch revives the dictation in English"
        );
    }

    #[test]
    fn a_single_language_has_nowhere_to_switch() {
        let (switcher, mut phase_rx) = switcher_for(SessionSettings::default());
        assert!(switcher.switch_from(Some("en")).is_none());
        assert!(phase_rx.try_recv().is_err());
    }

    #[test]
    fn initial_locked_language_only_triggers_for_multi_language_pinned_mode() {
        let mut settings = SessionSettings::default();
        assert_eq!(initial_locked_language(&settings), None);

        settings.add_language("hr");
        assert!(settings.is_auto_detect_active());
        assert_eq!(initial_locked_language(&settings), None);

        settings.set_active_language("en");
        assert_eq!(initial_locked_language(&settings).as_deref(), Some("en"));

        settings.set_active_language("hr");
        assert_eq!(initial_locked_language(&settings).as_deref(), Some("hr"));

        settings.set_auto_detect(false);
        assert_eq!(initial_locked_language(&settings).as_deref(), Some("hr"));
    }
}
