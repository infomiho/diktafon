mod assets;
mod autostart;
mod bench;
mod capture;
mod config;
mod control_line;
mod daemon_process;
mod dictation;
mod downloads;
mod icons;
mod keymap;
mod mark;
mod muting;
mod onboarding;
mod paste;
mod permission_ui;
mod permissions;
mod pill;
mod playback;
mod recordings;
mod session;
mod settings;
mod slid;
mod sounds;
mod stats;
mod statusbar;
mod theme;
mod transport;
mod updater;
mod window_lifecycle;

use anyhow::{Context, Result};
use capture::Recorder;
use config::HotkeyBehavior;
use dictation::{Dictation, PhaseEvent};
use diktafon_protocol::{Msg, socket_path};
use futures::StreamExt;
use global_hotkey::hotkey::{Code, HotKey};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui::{AppContext, Entity, Global};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;
use transport::DaemonClient;

// App-level actions, dispatched from any focused diktafon window (cadence's
// bootstrap pattern): Cmd+Q quits, Cmd+W closes the window that has focus.
gpui::actions!(diktafon, [Quit, CloseWindow]);

/// Ships inside the binary (1.8MB, mirroring Handy bundling the same file) so
/// the client needs no model downloads at all.
const SILERO_VAD: &[u8] = include_bytes!("../resources/silero_vad_v4.onnx");

fn ensure_vad_model() -> Result<PathBuf> {
    let path = diktafon_protocol::models_dir().join("silero_vad_v4.onnx");
    materialize_vad_model(&path)?;
    Ok(path)
}

fn materialize_vad_model(path: &Path) -> Result<()> {
    let up_to_date = std::fs::metadata(path).is_ok_and(|m| m.len() == SILERO_VAD.len() as u64);
    if up_to_date {
        return Ok(());
    }
    let dir = path.parent().context("VAD model path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("onnx.tmp");
    std::fs::write(&tmp, SILERO_VAD)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        // A second client instance may have raced us here; both write
        // identical bytes, so a completed destination means someone won.
        let raced_and_won =
            std::fs::metadata(path).is_ok_and(|m| m.len() == SILERO_VAD.len() as u64);
        if !raced_and_won {
            return Err(e).context("installing the VAD model");
        }
    }
    Ok(())
}

/// The diktafond binary to auto-spawn: `DIKTAFOND_BIN` override, or the one
/// sitting next to this executable (cargo target dir, or the app bundle).
pub(crate) fn daemon_bin() -> Option<PathBuf> {
    if let Some(bin) = std::env::var_os("DIKTAFOND_BIN") {
        return Some(PathBuf::from(bin));
    }
    let sibling = std::env::current_exe().ok()?.parent()?.join("diktafond");
    if !sibling.exists() {
        eprintln!(
            "diktafond not found at {}; auto-spawn disabled, start the daemon manually",
            sibling.display()
        );
        return None;
    }
    Some(sibling)
}

/// Swaps the push-to-talk registration live: main thread only, where the
/// Carbon manager lives. The control loop follows via the shared id.
struct HotkeyRebind {
    manager: std::rc::Rc<GlobalHotKeyManager>,
    current: std::cell::Cell<HotKey>,
    record_id: Arc<AtomicU32>,
    /// Makes suspend/resume idempotent: a double register would leak a
    /// Carbon registration that unregister can never remove.
    suspended: std::cell::Cell<bool>,
}

impl HotkeyRebind {
    /// Unregister the chord while a new one is recorded, so pressing the
    /// current hotkey during capture cannot start a dictation.
    fn suspend(&self) {
        if self.suspended.replace(true) {
            return;
        }
        if let Err(e) = self.manager.unregister(self.current.get()) {
            eprintln!("suspending hotkey failed: {e}");
        }
    }

    /// Re-register the unchanged chord after a cancelled capture.
    fn resume(&self) {
        if !self.suspended.replace(false) {
            return;
        }
        if let Err(e) = self.manager.register(self.current.get()) {
            eprintln!("resuming hotkey failed: {e}");
        }
    }

    /// Register the captured chord (the old one is suspended). On failure the
    /// old chord stays suspended and capture continues; the eventual capture
    /// exit resumes it, so the app is never left keyless.
    fn commit(&self, new: HotKey) -> anyhow::Result<()> {
        self.manager.register(new)?;
        self.current.set(new);
        self.record_id.store(new.id(), Ordering::Relaxed);
        self.suspended.set(false);
        Ok(())
    }
}

/// Emits change notifications when settings are modified outside the settings
/// window (for example, switching active language from the menu bar popover).
pub(crate) struct SettingsSignal;

/// Emits a change notification whenever a model download moves: queued,
/// progressed, finished or failed.
pub(crate) struct DownloadsSignal;

/// App-scoped gpui state; windows reach shared services through it.
struct AppServices {
    dictation: Entity<Dictation>,
    hotkey: HotkeyRebind,
    downloads: downloads::ModelDownloads,
    downloads_signal: Entity<DownloadsSignal>,
    settings_signal: Entity<SettingsSignal>,
}

impl Global for AppServices {}

fn apple_intelligence_available() -> bool {
    let Some(bin) = daemon_bin() else {
        return false;
    };
    std::process::Command::new(bin)
        .arg("--apple-availability")
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout == b"Available\n")
}

/// Fetch the models of every profile the daemon is not already serving, so
/// a language added earlier is usable without a dictation having to wait.
/// The active profile is left to the daemon, which provisions its own
/// selection as it starts.
fn download_inactive_profiles(
    settings: &config::SessionSettings,
    model_downloads: &downloads::ModelDownloads,
) {
    let active = settings.models();
    settings
        .languages
        .iter()
        .map(config::LanguageProfile::selection)
        .filter(|selection| selection != &active)
        .for_each(|selection| model_downloads.ensure(&selection));
}

fn main() -> Result<()> {
    // Modes that must not touch (or auto-spawn) the daemon come first.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--transcribe-file") {
        return bench::transcribe_file(&args[1..]);
    }
    if args.first().is_some_and(|a| a == "--autostart") {
        return autostart::run(args.get(1).map(String::as_str).unwrap_or("status"));
    }
    if args.first().is_some_and(|a| a == "--gen-mark") {
        return Ok(mark::write_assets()?);
    }
    if args.first().is_some_and(|a| a == "--stats") {
        return stats::report();
    }

    let mut loaded_settings = config::SessionSettings::read();
    let original = loaded_settings.clone();
    loaded_settings.normalize(Some(apple_intelligence_available()));
    if original != loaded_settings {
        loaded_settings.save()?;
    }
    // Onboarding does the asking when it runs. Otherwise nothing else will,
    // so the grant is settled here: the first thing to open the input device
    // with an undecided grant makes macOS deny it without ever prompting.
    let onboarding_needed = onboarding::needed(&loaded_settings, permissions::Status::read());
    if !onboarding_needed && permissions::microphone() == permissions::MicrophoneAccess::NotAsked {
        // Asked, never waited on: the session refuses to record until macOS
        // has an answer, so a prompt left unanswered costs nothing.
        permissions::request_microphone();
    }

    let session_settings = Arc::new(std::sync::Mutex::new(loaded_settings));
    let (phase_tx, phase_rx) = futures::channel::mpsc::unbounded::<PhaseEvent>();
    let daemon = DaemonClient::spawn(
        socket_path(),
        daemon_bin(),
        Some(phase_tx.clone()),
        session_settings.lock().unwrap().models(),
    );
    let (download_changed_tx, mut download_changed_rx) = futures::channel::mpsc::unbounded::<()>();
    let model_downloads =
        downloads::ModelDownloads::spawn(daemon_bin(), daemon.models.clone(), move || {
            let _ = download_changed_tx.unbounded_send(());
        });
    download_inactive_profiles(&session_settings.lock().unwrap(), &model_downloads);

    if let Some(text) = args.first() {
        let text = text.clone();
        daemon.chunk_tx.send(Msg::Flush)?;
        daemon.finish().context("daemon roundtrip failed")?;
        println!("Pasting in 3s, focus a text field...");
        thread::sleep(std::time::Duration::from_secs(3));
        // main() is the main thread here, as the TIS scan requires.
        return paste::insert(&text, keymap::v_keycode());
    }

    let levels: capture::LevelBars = Default::default();
    let preferred_input = session_settings
        .lock()
        .unwrap()
        .preferred_input()
        .map(str::to_owned);
    // The device itself opens on the first dictation, not here.
    let vad_model = ensure_vad_model()?;
    let recorder = Recorder::new(
        vad_model.clone(),
        levels.clone(),
        preferred_input.as_deref(),
    );

    let manager =
        std::rc::Rc::new(GlobalHotKeyManager::new().context("registering global hotkey manager")?);
    let record_key = session_settings.lock().unwrap().hotkey();
    // Registered only while a session is live, so Escape works normally
    // otherwise; see the phase observer below.
    let escape_key = HotKey::new(None, Code::Escape);
    manager.register(record_key)?;

    // Freeze the pill in one phase for visual inspection:
    // `DIKTAFON_PILL_HOLD=transcribing diktafon`.
    if let Ok(hold) = std::env::var("DIKTAFON_PILL_HOLD") {
        let demo = phase_tx.clone();
        thread::spawn(move || {
            thread::sleep(std::time::Duration::from_secs(2));
            let _ = demo.unbounded_send(PhaseEvent::RecordingArmed);
            let event = match hold.as_str() {
                "arming" => None,
                "recording" => Some(PhaseEvent::RecordingStarted),
                "polishing" => Some(PhaseEvent::PolishingStarted),
                _ => Some(PhaseEvent::RecordingStopped),
            };
            let _ = demo.unbounded_send(PhaseEvent::RecordingStarted);
            let _ = demo.unbounded_send(PhaseEvent::Partial("penguin enterprises flagship".into()));
            if let Some(event) = event {
                let _ = demo.unbounded_send(event);
            }
        });
    }

    // Scripted phase walk for developing the pill without dictating:
    // `DIKTAFON_PILL_DEMO=1 diktafon`.
    if std::env::var_os("DIKTAFON_PILL_DEMO").is_some() {
        let demo = phase_tx.clone();
        thread::spawn(move || {
            let step = |event, secs| {
                let _ = demo.unbounded_send(event);
                thread::sleep(std::time::Duration::from_secs(secs));
            };
            thread::sleep(std::time::Duration::from_secs(2));
            step(PhaseEvent::RecordingArmed, 1);
            step(PhaseEvent::RecordingStarted, 2);
            step(
                PhaseEvent::Partial("penguin enterprises flagship".into()),
                2,
            );
            step(
                PhaseEvent::Partial("utilizes a proprietary polymer blend".into()),
                2,
            );
            step(PhaseEvent::RecordingStopped, 3);
            step(PhaseEvent::PolishingStarted, 3);
            step(
                PhaseEvent::SessionEnded {
                    error: None,
                    cancelled: false,
                },
                0,
            );
        });
    }

    let (event_tx, event_rx) = mpsc::channel::<TimedHotkeyEvent>();
    let record_id = Arc::new(AtomicU32::new(record_key.id()));
    let switch_id = Arc::new(AtomicU32::new(0));
    let hotkeys = Hotkeys {
        record: record_id.clone(),
        escape: escape_key.id(),
        switch_language: switch_id.clone(),
    };
    // Resolved on the main thread (TIS requirement) and refreshed at each
    // session start by the phase observer; the control loop only reads it.
    let v_keycode = Arc::new(AtomicU32::new(keymap::ANSI_V.into()));
    let paste_keycode = v_keycode.clone();
    let loop_settings = session_settings.clone();
    let loop_downloads = model_downloads.clone();
    let reprocess = crate::transport::ReprocessHandle::new(daemon.chunk_tx.clone(), vad_model);
    thread::spawn(move || {
        let dictations = session::Dictations::new(
            recorder,
            daemon,
            loop_downloads,
            loop_settings,
            phase_tx,
            paste_keycode,
        );
        control_loop(event_rx, hotkeys, dictations)
    });

    let receiver = GlobalHotKeyEvent::receiver();
    thread::spawn(move || {
        while let Ok(event) = receiver.recv() {
            let _ = event_tx.send(TimedHotkeyEvent {
                event,
                at: Instant::now(),
            });
        }
    });

    // global-hotkey installs its Carbon handler on the application event
    // target, which GPUI's NSApp run loop dispatches (a bare CFRunLoop would
    // not). Explicit quit mode keeps the windowless app alive.
    gpui_platform::application()
        .with_assets(assets::Assets)
        .with_quit_mode(gpui::QuitMode::Explicit)
        .run(move |cx| {
            hide_from_dock();
            theme::install_fonts(cx);
            gpui_component::init(cx);
            theme::apply_settings_theme(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([
                gpui::KeyBinding::new("cmd-q", Quit, None),
                gpui::KeyBinding::new("cmd-w", CloseWindow, None),
            ]);
            permissions::check_at_launch();
            // Onboarding is the only thing that asks when it runs, so if
            // the window never opens something still has to.
            if onboarding_needed && !onboarding::open(session_settings.clone(), cx) {
                permissions::request_microphone();
            }
            let dictation = Dictation::spawn(cx, phase_rx);
            let escape_manager = manager.clone();
            // The Carbon hotkey manager lives on this thread; register Escape
            // only while a session could still be cancelled.
            let mut escape_registered = false;
            let mut switch_language = SwitchLanguageHotkey {
                manager: manager.clone(),
                settings: session_settings.clone(),
                id: switch_id,
                registered: None,
            };
            let mut logged_phase = dictation::Phase::Idle;
            cx.observe(&dictation, move |dictation, cx| {
                let phase = dictation.read(cx).phase;
                // Daemon and download events notify without changing phase.
                if phase != logged_phase {
                    println!("[phase] {phase:?}");
                    logged_phase = phase;
                }
                if phase == dictation::Phase::Arming {
                    // Refresh per session so layout switches are picked up;
                    // must happen on this (main) thread.
                    v_keycode.store(keymap::v_keycode().into(), Ordering::Relaxed);
                }
                let cancellable = matches!(
                    phase,
                    dictation::Phase::Arming | dictation::Phase::Recording
                );
                if cancellable != escape_registered {
                    let result = if cancellable {
                        escape_manager.register(escape_key)
                    } else {
                        escape_manager.unregister(escape_key)
                    };
                    match result {
                        Ok(()) => escape_registered = cancellable,
                        Err(e) => eprintln!("escape hotkey change failed: {e}"),
                    }
                }
                switch_language.follow(phase);
            })
            .detach();
            pill::manage(cx, dictation.clone(), levels);
            updater::start(cx);
            statusbar::install(cx, &dictation, session_settings.clone(), reprocess);
            let settings_signal = cx.new(|_| SettingsSignal);
            let downloads_signal = cx.new(|_| DownloadsSignal);
            cx.spawn({
                let downloads_signal = downloads_signal.clone();
                async move |cx| {
                    while download_changed_rx.next().await.is_some() {
                        downloads_signal.update(cx, |_, cx| cx.notify());
                    }
                }
            })
            .detach();
            cx.set_global(AppServices {
                dictation,
                hotkey: HotkeyRebind {
                    manager,
                    current: std::cell::Cell::new(record_key),
                    record_id,
                    suspended: std::cell::Cell::new(false),
                },
                downloads: model_downloads,
                downloads_signal,
                settings_signal,
            });
            let settings = session_settings.lock().unwrap();
            match settings.hotkey_behavior {
                HotkeyBehavior::HoldOrPress => {
                    println!(
                        "Ready. Hold {} to dictate and release to paste, or press it to start and again to paste.",
                        settings.hotkey
                    )
                }
                HotkeyBehavior::Hold => {
                    println!(
                        "Ready. Hold {} to dictate, release to paste.",
                        settings.hotkey
                    )
                }
                HotkeyBehavior::Toggle => {
                    println!(
                        "Ready. Press {} to dictate, press again to paste.",
                        settings.hotkey
                    )
                }
            }
        });
    Ok(())
}

/// GPUI forces the Regular activation policy on launch, which gives this
/// windowless app a Dock icon and a Cmd+Tab entry; demote it to a background
/// app. Must run on the main thread after GPUI finished launching.
fn hide_from_dock() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    let mtm = MainThreadMarker::new().expect("not on the main thread");
    NSApplication::sharedApplication(mtm)
        .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
}

/// The language-switch chord, registered (and so swallowed from the
/// frontmost app) only while a dictation records with two or more
/// languages. Main thread only, like every Carbon registration.
struct SwitchLanguageHotkey {
    manager: std::rc::Rc<GlobalHotKeyManager>,
    settings: Arc<std::sync::Mutex<config::SessionSettings>>,
    /// Shared with the control loop; 0 while nothing is registered.
    id: Arc<AtomicU32>,
    registered: Option<HotKey>,
}

impl SwitchLanguageHotkey {
    fn follow(&mut self, phase: dictation::Phase) {
        let wanted = (phase == dictation::Phase::Recording)
            .then(|| self.wanted_chord())
            .flatten();
        if wanted == self.registered {
            return;
        }
        if let Some(chord) = self.registered.take() {
            if let Err(e) = self.manager.unregister(chord) {
                eprintln!("switch language hotkey change failed: {e}");
            }
            self.id.store(0, Ordering::Relaxed);
        }
        if let Some(chord) = wanted {
            match self.manager.register(chord) {
                Ok(()) => {
                    self.registered = Some(chord);
                    self.id.store(chord.id(), Ordering::Relaxed);
                }
                Err(e) => eprintln!("switch language hotkey change failed: {e}"),
            }
        }
    }

    /// The chord to listen for now: none with a single language.
    fn wanted_chord(&self) -> Option<HotKey> {
        let settings = self.settings.lock().unwrap();
        (settings.languages.len() >= 2).then(|| settings.switch_language_hotkey())
    }
}

/// Hotkey ids as seen in `GlobalHotKeyEvent`s.
struct Hotkeys {
    /// Repointed by [`HotkeyRebind`] when the user records a new chord.
    record: Arc<AtomicU32>,
    escape: u32,
    /// Set by [`SwitchLanguageHotkey`] while it is registered.
    switch_language: Arc<AtomicU32>,
}

/// A hotkey event stamped when it arrived. The control loop blocks while a
/// dictation starts or finishes, so the time it gets to an event says nothing
/// about how long the key was down.
struct TimedHotkeyEvent {
    event: GlobalHotKeyEvent,
    at: Instant,
}

/// Turn hotkey events into dictations. Escape is only registered while one is
/// in flight (see the phase observer), so it can be treated as a cancel.
fn control_loop(
    events: mpsc::Receiver<TimedHotkeyEvent>,
    hotkeys: Hotkeys,
    mut dictations: session::Dictations,
) {
    for TimedHotkeyEvent { event, at } in events {
        if event.id == hotkeys.escape {
            if event.state == HotKeyState::Pressed {
                dictations.cancel();
            }
            continue;
        }
        if event.id == hotkeys.switch_language.load(Ordering::Relaxed) {
            if event.state == HotKeyState::Pressed {
                dictations.switch_language();
            }
            continue;
        }
        if event.id != hotkeys.record.load(Ordering::Relaxed) {
            continue;
        }
        match event.state {
            HotKeyState::Pressed => dictations.key_down(at),
            HotKeyState::Released => dictations.key_up(at),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_model_materializes_and_repairs() {
        let dir = std::env::temp_dir().join(format!("dkt-vad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("models/silero_vad_v4.onnx");

        materialize_vad_model(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), SILERO_VAD);

        // A wrong-size file (corruption, older version) is replaced.
        std::fs::write(&path, b"junk").unwrap();
        materialize_vad_model(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), SILERO_VAD.len());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
