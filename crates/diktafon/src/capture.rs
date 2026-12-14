use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use transcribe_rs::vad::{SileroVad, SmoothedVad, Vad};

use diktafon_protocol::{Msg, SessionConfig, TARGET_RATE};

/// Speech duration accumulated before triggering mid-speech language detection
/// (2.8 s at 16 kHz).
pub const MID_SPEECH_TRIGGER_SAMPLES: usize = (TARGET_RATE as usize * 28) / 10;
/// Speech the re-check scores at a time: the most Silero 95 is fed.
const RECHECK_WINDOW_SAMPLES: usize = crate::slid::MAX_SPEECH_SAMPLES;
/// New speech between two re-checks (2 s at 16 kHz).
const RECHECK_EVERY_SAMPLES: usize = TARGET_RATE as usize * 2;

/// Routes captured chunks to the daemon either directly (pinned language) or
/// through an [`AutoLanguageGate`] that buffers until the spoken language locks.
/// Every routed piece is kept, so a restart can replay the dictation so far
/// into a new daemon session.
pub struct ChunkRouter {
    route: Route,
    chunk_tx: mpsc::Sender<Msg>,
    routed: Vec<Vec<f32>>,
    /// Auto mode only, until the dictation switches language once.
    recheck: Option<LanguageRecheck>,
}

/// Decides, from a window of recent speech, whether the dictation should
/// move to another language: the restart to run, or `None` to stay.
pub type RecheckCallback = Box<dyn FnMut(&[f32]) -> Option<RestartCallback> + Send>;

/// Keeps the latest speech and asks for a verdict every
/// [`RECHECK_EVERY_SAMPLES`] of new speech once the language locked.
struct LanguageRecheck {
    window: VecDeque<f32>,
    since_check: usize,
    check: RecheckCallback,
}

impl LanguageRecheck {
    /// Take a speech frame, returning the restart the check asked for, if
    /// one is due and it asked. Speech before the lock fills the window but
    /// starts no check.
    fn on_speech(&mut self, frame: &[f32], locked: bool) -> Option<RestartCallback> {
        self.window.extend(frame);
        let excess = self.window.len().saturating_sub(RECHECK_WINDOW_SAMPLES);
        self.window.drain(..excess);
        if !locked {
            return None;
        }
        self.since_check += frame.len();
        if self.since_check < RECHECK_EVERY_SAMPLES {
            return None;
        }
        self.since_check = 0;
        (self.check)(self.window.make_contiguous())
    }
}

enum Route {
    /// Streaming into a daemon session in `language`.
    Direct {
        language: String,
    },
    Auto(AutoLanguageGate),
}

/// Settings for a restarted session, computed on the capture thread from the
/// language the current one runs in (`None` before auto-detect locked).
/// `None` keeps the current session.
pub type RestartCallback = Box<dyn FnOnce(Option<&str>) -> Option<SessionConfig> + Send>;

impl ChunkRouter {
    /// Start the daemon session at once, for a language known up front.
    pub fn direct(chunk_tx: mpsc::Sender<Msg>, config: SessionConfig) -> Self {
        let language = config.language.clone();
        let _ = chunk_tx.send(Msg::Start(config));
        Self {
            route: Route::Direct { language },
            chunk_tx,
            routed: Vec::new(),
            recheck: None,
        }
    }

    /// Detect the language through `gate`, then keep checking it while the
    /// dictation runs: `recheck` may move the session to another language
    /// once.
    pub fn auto(gate: AutoLanguageGate, recheck: RecheckCallback) -> Self {
        Self {
            chunk_tx: gate.chunk_tx.clone(),
            route: Route::Auto(gate),
            routed: Vec::new(),
            recheck: Some(LanguageRecheck {
                window: VecDeque::with_capacity(RECHECK_WINDOW_SAMPLES),
                since_check: 0,
                check: recheck,
            }),
        }
    }

    pub(crate) fn on_frame(&mut self, frame: &[f32], in_speech: bool) {
        if let Route::Auto(gate) = &mut self.route {
            gate.on_frame(frame, in_speech);
        }
        let locked = self.has_daemon_session();
        let Some(recheck) = self.recheck.as_mut().filter(|_| in_speech) else {
            return;
        };
        if let Some(restart) = recheck.on_speech(frame, locked) {
            // One automatic switch per dictation, whether or not it lands.
            self.recheck = None;
            self.restart(restart);
        }
    }

    fn push_chunk(&mut self, piece: Vec<f32>) {
        self.routed.push(piece.clone());
        match &mut self.route {
            Route::Direct { .. } => {
                let _ = self.chunk_tx.send(Msg::Chunk(piece));
            }
            Route::Auto(gate) => gate.push_chunk(piece),
        }
    }

    fn finish(&mut self) {
        match &mut self.route {
            Route::Direct { .. } => {
                let _ = self.chunk_tx.send(Msg::Flush);
            }
            Route::Auto(gate) => gate.finish(),
        }
    }

    fn cancel(&mut self) {
        match &mut self.route {
            Route::Direct { .. } => {
                let _ = self.chunk_tx.send(Msg::Cancel);
            }
            Route::Auto(gate) => gate.cancel(),
        }
    }

    /// The language the dictation is in: its daemon session's, or the one
    /// auto-detect settled on and turned down. `None` before detection.
    fn language(&self) -> Option<&str> {
        match &self.route {
            Route::Direct { language } => Some(language),
            Route::Auto(gate) => gate.detected_language.as_deref(),
        }
    }

    /// Whether the daemon holds a session for this dictation, so a result
    /// (or a Cancel) is owed.
    fn has_daemon_session(&self) -> bool {
        match &self.route {
            Route::Direct { .. } => true,
            Route::Auto(gate) => gate.is_locked() && !gate.rejected,
        }
    }

    /// Abandon the daemon session and start over under the settings
    /// `restart` picks, replaying every piece routed so far. Audio still
    /// held by the chunker follows into the new session as usual.
    pub(crate) fn restart(&mut self, restart: RestartCallback) {
        let Some(config) = restart(self.language()) else {
            return;
        };
        // Any restart settles the language: no automatic switch follows it.
        self.recheck = None;
        if self.has_daemon_session() {
            let _ = self.chunk_tx.send(Msg::Cancel);
        }
        let language = config.language.clone();
        let _ = self.chunk_tx.send(Msg::Start(config));
        for piece in &self.routed {
            let _ = self.chunk_tx.send(Msg::Chunk(piece.clone()));
        }
        self.route = Route::Direct { language };
    }
}

/// How auto-detect settles a dictation once it knows the language.
pub enum Lock {
    Start(SessionConfig),
    /// `language` cannot be dictated right now, so nothing is sent to the
    /// daemon.
    Reject {
        language: String,
    },
}

/// Decides the session once the language is known.
type LockCallback = Box<dyn FnOnce(&[f32]) -> Lock + Send>;

/// Buffers daemon start and any early chunks in Auto mode until enough speech
/// has arrived to run language identification once, or until the session ends.
pub struct AutoLanguageGate {
    chunk_tx: mpsc::Sender<Msg>,
    speech_audio: Vec<f32>,
    raw_fallback: Vec<f32>,
    pending_chunks: Vec<Vec<f32>>,
    on_lock: Option<LockCallback>,
    /// The lock callback turned the session down. The daemon never heard of
    /// it, so there is nothing to flush or cancel.
    rejected: bool,
    /// The language detection settled on, whether the session started in
    /// it or was turned down.
    detected_language: Option<String>,
}

impl AutoLanguageGate {
    pub fn new(
        chunk_tx: mpsc::Sender<Msg>,
        on_lock: impl FnOnce(&[f32]) -> Lock + Send + 'static,
    ) -> Self {
        Self {
            chunk_tx,
            speech_audio: Vec::new(),
            raw_fallback: Vec::new(),
            pending_chunks: Vec::new(),
            on_lock: Some(Box::new(on_lock)),
            rejected: false,
            detected_language: None,
        }
    }

    fn is_locked(&self) -> bool {
        self.on_lock.is_none()
    }

    pub fn on_frame(&mut self, frame: &[f32], in_speech: bool) {
        if self.is_locked() {
            return;
        }
        let max_raw = crate::slid::MAX_SPEECH_SAMPLES;
        if self.raw_fallback.len() < max_raw {
            let take = (max_raw - self.raw_fallback.len()).min(frame.len());
            self.raw_fallback.extend_from_slice(&frame[..take]);
        }
        if in_speech {
            self.speech_audio.extend_from_slice(frame);
            if self.speech_audio.len() >= MID_SPEECH_TRIGGER_SAMPLES {
                self.lock_now();
            }
        }
    }

    pub fn push_chunk(&mut self, piece: Vec<f32>) {
        if self.rejected {
            return;
        }
        if self.is_locked() {
            let _ = self.chunk_tx.send(Msg::Chunk(piece));
        } else {
            self.pending_chunks.push(piece);
        }
    }

    pub fn finish(&mut self) {
        self.lock_now();
        if !self.rejected {
            let _ = self.chunk_tx.send(Msg::Flush);
        }
    }

    pub fn cancel(&mut self) {
        if self.is_locked() && !self.rejected {
            let _ = self.chunk_tx.send(Msg::Cancel);
        }
    }

    fn lock_now(&mut self) {
        let Some(on_lock) = self.on_lock.take() else {
            return;
        };
        let audio = if !self.speech_audio.is_empty() {
            &self.speech_audio
        } else {
            &self.raw_fallback
        };
        let lock = on_lock(audio);
        self.speech_audio = Vec::new();
        self.raw_fallback = Vec::new();
        let config = match lock {
            Lock::Start(config) => config,
            Lock::Reject { language } => {
                self.detected_language = Some(language);
                self.rejected = true;
                self.pending_chunks = Vec::new();
                return;
            }
        };
        self.detected_language = Some(config.language.clone());
        let _ = self.chunk_tx.send(Msg::Start(config));
        for piece in self.pending_chunks.drain(..) {
            let _ = self.chunk_tx.send(Msg::Chunk(piece));
        }
    }
}

/// Also the level-meter frame interval, so ~30 FPS.
const MONITOR_TICK: Duration = Duration::from_millis(33);

use crate::config::CONFIG;

pub const LEVEL_BAR_COUNT: usize = 16;
/// Live level-meter bars in 0..=1, written by the recording monitor at each
/// tick and read by the pill's render loop.
pub type LevelBars = Arc<Mutex<[f32; LEVEL_BAR_COUNT]>>;

struct InputDevice {
    device: cpal::Device,
    config: cpal::SupportedStreamConfig,
    channels: usize,
    rate: u32,
    name: String,
}

fn device_name(device: &cpal::Device) -> Option<String> {
    device
        .description()
        .ok()
        .map(|description| description.name().to_owned())
}

/// Every input device the host offers right now, by name, for the settings
/// dropdown.
pub fn input_device_names() -> Vec<String> {
    cpal::default_host()
        .input_devices()
        .map(|devices| devices.filter_map(|device| device_name(&device)).collect())
        .unwrap_or_default()
}

fn default_input_name() -> Option<String> {
    cpal::default_host()
        .default_input_device()
        .and_then(|device| device_name(&device))
}

/// The device a preference resolves to: the named one while it is present,
/// otherwise the system default (so an unplugged microphone degrades to
/// whatever the system would use rather than to silence).
fn resolve_input_name(
    preferred: Option<&str>,
    available: &[String],
    default: Option<&str>,
) -> Option<String> {
    preferred
        .filter(|name| available.iter().any(|candidate| candidate == name))
        .or(default)
        .map(str::to_owned)
}

fn open_input(preferred: Option<&str>) -> Result<InputDevice> {
    let host = cpal::default_host();
    let named = preferred.and_then(|wanted| {
        host.input_devices()
            .ok()?
            .find(|device| device_name(device).as_deref() == Some(wanted))
    });
    if let Some(wanted) = preferred
        && named.is_none()
    {
        eprintln!("microphone \"{wanted}\" is not connected; using the system default");
    }
    let device = match named {
        Some(device) => device,
        None => host.default_input_device().context("no input device")?,
    };
    let config = device.default_input_config()?;
    let channels = config.channels() as usize;
    let rate = config.sample_rate();
    let name = device_name(&device).unwrap_or_else(|| "unknown".into());
    Ok(InputDevice {
        device,
        config,
        channels,
        rate,
        name,
    })
}

pub struct Recorder {
    /// Opened on the first dictation, never at startup: touching the
    /// microphone before macOS has a decision on file makes it record a
    /// denial without ever prompting.
    input: Option<InputDevice>,
    /// The microphone the user chose, or `None` for the system default.
    preferred: Option<String>,
    vad_model: PathBuf,
    levels: LevelBars,
    /// Set from cpal's error callback: the device disconnected mid-session
    /// (AirPods dropping, USB unplug) without closing the callback channel.
    stream_failed: Arc<AtomicBool>,
}

/// What a finished capture session observed.
pub struct Captured {
    /// Whether the input delivered anything but digital silence. A denied
    /// or muted device yields perfect zeros, which is otherwise
    /// indistinguishable from the user saying nothing.
    pub heard_audio: bool,
    /// The whole session at 16 kHz mono, captured after resampling and before
    /// VAD, so it includes the silences chunking dropped. Empty if the monitor
    /// could not be joined. Used to retain the recording.
    pub samples: Vec<f32>,
    /// Whether the daemon was given a session, so a result is owed. False
    /// when auto-detect turned the dictation down and no restart revived it.
    pub reached_daemon: bool,
}

/// What the monitor thread hands back when the session ends.
struct MonitorEnd {
    samples: Vec<f32>,
    reached_daemon: bool,
}

pub struct Session {
    stream: cpal::Stream,
    stop: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    /// Set by the monitor once any sample is not exactly zero.
    heard: Arc<AtomicBool>,
    monitor: JoinHandle<MonitorEnd>,
    live_rx: mpsc::Receiver<()>,
    restarts: mpsc::Sender<RestartCallback>,
}

/// One-shot fired from the first audio callback of a session.
/// `Stream::play()` returning does not mean samples are flowing; Bluetooth and
/// USB mics can take hundreds of milliseconds to actually deliver.
struct FirstSampleSignal {
    signaled: AtomicBool,
    tx: Mutex<Option<mpsc::Sender<()>>>,
}

impl FirstSampleSignal {
    fn fire(&self) {
        if !self.signaled.swap(true, Ordering::Relaxed)
            && let Some(tx) = self.tx.lock().unwrap().take()
        {
            let _ = tx.send(());
        }
    }
}

impl Recorder {
    pub fn new(vad_model: PathBuf, levels: LevelBars, preferred: Option<&str>) -> Self {
        Self {
            input: None,
            preferred: preferred.map(str::to_owned),
            vad_model,
            levels,
            stream_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn describe(input: &InputDevice) -> String {
        format!("{} ({} Hz, {} ch)", input.name, input.rate, input.channels)
    }

    /// Open the microphone, or reopen it when the stream died or the
    /// preference now resolves to a different device (the system default
    /// moved, the chosen one came or went). A failure with a device already
    /// in hand keeps it and lets the session surface the error.
    ///
    /// Returns whether a fresh handle was installed. The caller cannot infer
    /// that from the device name: AirPods reconnect under the name they left
    /// under, which is the case this exists for.
    fn ensure_input(&mut self) -> Result<bool> {
        let failed = self.stream_failed.swap(false, Ordering::Relaxed);
        // Enumerating every device is only needed to see whether the chosen
        // one is present; the default alone is a cheaper query and the
        // common case, and this runs on the press-to-record path.
        let wanted = match self.preferred.as_deref() {
            None => default_input_name(),
            preferred => resolve_input_name(
                preferred,
                &input_device_names(),
                default_input_name().as_deref(),
            ),
        };
        let stale = match &self.input {
            None => true,
            Some(input) => failed || wanted.is_some_and(|name| name != input.name),
        };
        if !stale {
            return Ok(false);
        }
        match open_input(self.preferred.as_deref()) {
            Ok(input) => {
                println!("Mic: {}", Self::describe(&input));
                self.input = Some(input);
                Ok(true)
            }
            Err(e) if self.input.is_some() => {
                // Keep the retry armed: with the flag consumed and the name
                // unchanged, nothing else would ever trigger another rebuild.
                self.stream_failed.store(true, Ordering::Relaxed);
                eprintln!("reopening the microphone failed: {e:#}");
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn input(&self) -> Result<&InputDevice> {
        self.input.as_ref().context("the microphone is not open")
    }

    /// Mark the current device suspect so the next session rebuilds it; used
    /// when a stream produced no samples at all.
    pub fn mark_stream_failed(&self) {
        self.stream_failed.store(true, Ordering::Relaxed);
    }

    /// Open a session on the preferred microphone (`None` for the system
    /// default), reopening the device first if the preference or the
    /// hardware changed since the last one. `retain_audio` decides whether
    /// the monitor accumulates the whole pre-VAD session for the recording
    /// archive; without retention that buffer would be built and thrown away.
    pub fn start(
        &mut self,
        mut router: ChunkRouter,
        preferred: Option<&str>,
        retain_audio: bool,
    ) -> Result<Session> {
        self.preferred = preferred.map(str::to_owned);
        let _ = self.ensure_input()?;
        // Fresh VAD per session: Silero keeps LSTM state across frames, and
        // loading the 1.8MB model is fast enough to not delay recording.
        let silero = SileroVad::new(&self.vad_model, CONFIG.speech_threshold)
            .with_context(|| format!("loading VAD model {}", self.vad_model.display()))?;
        let mut chunker = VadChunker::new(Box::new(silero));
        let mut pieces = PieceGrouper::default();
        let mut resampler = StreamResampler::new(self.input()?.rate, TARGET_RATE);

        let buffer = Arc::new(Mutex::new(Vec::<f32>::new()));
        let (live_tx, live_rx) = mpsc::channel();
        let live = Arc::new(FirstSampleSignal {
            signaled: AtomicBool::new(false),
            tx: Mutex::new(Some(live_tx)),
        });
        let stream = self.open_stream(buffer.clone(), live)?;

        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let heard = Arc::new(AtomicBool::new(false));
        let (restarts, restart_rx) = mpsc::channel::<RestartCallback>();
        *self.levels.lock().unwrap() = [0.0; LEVEL_BAR_COUNT];
        let monitor = thread::spawn({
            let buffer = buffer.clone();
            let stop = stop.clone();
            let cancelled = cancelled.clone();
            let heard = heard.clone();
            let levels = self.levels.clone();
            move || {
                let mut meter = LevelMeter::new();
                let mut frame_tail: Vec<f32> = Vec::new();
                // The whole session before VAD, so the retained recording holds
                // exactly what the microphone heard including dropped silence.
                let mut session_audio: Vec<f32> = Vec::new();
                loop {
                    thread::sleep(MONITOR_TICK);
                    let done = stop.load(Ordering::Acquire);
                    for restart in restart_rx.try_iter() {
                        router.restart(restart);
                    }
                    let fresh = resampler.drain(&buffer.lock().unwrap());
                    if !heard.load(Ordering::Relaxed) && fresh.iter().any(|sample| *sample != 0.0) {
                        heard.store(true, Ordering::Relaxed);
                    }
                    meter.push(&fresh);
                    *levels.lock().unwrap() = meter.compute();
                    if retain_audio {
                        session_audio.extend_from_slice(&fresh);
                    }
                    frame_tail.extend(fresh);
                    let frame_size = chunker.frame_size();
                    let mut frames = frame_tail.chunks_exact(frame_size);
                    for frame in &mut frames {
                        let piece = chunker
                            .push_frame(frame)
                            .and_then(|chunk| pieces.push(chunk));
                        router.on_frame(frame, chunker.in_speech());
                        if let Some(piece) = piece {
                            router.push_chunk(piece);
                        }
                    }
                    frame_tail = frames.remainder().to_vec();
                    if done {
                        if cancelled.load(Ordering::Relaxed) {
                            // Discard: the worker clears its parts and owes no
                            // result, so nothing can paste late.
                            router.cancel();
                        } else {
                            if let Some(piece) = chunker
                                .finish(&frame_tail)
                                .and_then(|chunk| pieces.push(chunk))
                            {
                                router.push_chunk(piece);
                            }
                            if let Some(piece) = pieces.finish() {
                                router.push_chunk(piece);
                            }
                            router.finish();
                        }
                        *levels.lock().unwrap() = [0.0; LEVEL_BAR_COUNT];
                        break;
                    }
                }
                MonitorEnd {
                    samples: session_audio,
                    reached_daemon: router.has_daemon_session(),
                }
            }
        });

        Ok(Session {
            stream,
            stop,
            cancelled,
            heard,
            monitor,
            live_rx,
            restarts,
        })
    }

    /// Start the input stream, rebuilding the device once if it has gone
    /// stale. A device that disconnects and reconnects (AirPods) comes back
    /// under the same name, so the default-name check in
    /// [`Self::ensure_input`] cannot see it; only the failure can,
    /// and without this the stale handle would fail every session until the
    /// app restarts.
    fn open_stream(
        &mut self,
        buffer: Arc<Mutex<Vec<f32>>>,
        live: Arc<FirstSampleSignal>,
    ) -> Result<cpal::Stream> {
        match self.play_stream(buffer.clone(), live.clone()) {
            Ok(stream) => Ok(stream),
            Err(stale) => {
                eprintln!("microphone unavailable ({stale:#}); reopening it");
                self.stream_failed.store(true, Ordering::Relaxed);
                if !self.ensure_input()? {
                    // Nothing was rebuilt, so a second attempt would use the
                    // same handle that just failed.
                    return Err(stale);
                }
                self.play_stream(buffer, live)
            }
        }
    }

    fn play_stream(
        &self,
        buffer: Arc<Mutex<Vec<f32>>>,
        live: Arc<FirstSampleSignal>,
    ) -> Result<cpal::Stream> {
        let stream = self.build_stream(buffer, live)?;
        stream.play()?;
        Ok(stream)
    }

    fn build_stream(
        &self,
        buffer: Arc<Mutex<Vec<f32>>>,
        live: Arc<FirstSampleSignal>,
    ) -> Result<cpal::Stream> {
        let failed = self.stream_failed.clone();
        let err_fn = move |e| {
            eprintln!("stream error: {e}");
            failed.store(true, Ordering::Relaxed);
        };
        let input = self.input()?;
        let stream_config: cpal::StreamConfig = input.config.clone().into();
        let channels = input.channels;
        let stream = match input.config.sample_format() {
            cpal::SampleFormat::F32 => input.device.build_input_stream(
                &stream_config,
                move |data: &[f32], _| {
                    live.fire();
                    push_mono(&buffer, data, channels);
                },
                err_fn,
                None,
            )?,
            cpal::SampleFormat::I16 => input.device.build_input_stream(
                &stream_config,
                move |data: &[i16], _| {
                    live.fire();
                    let floats: Vec<f32> = data.iter().map(|&s| s as f32 / 32768.0).collect();
                    push_mono(&buffer, &floats, channels);
                },
                err_fn,
                None,
            )?,
            format => anyhow::bail!("unsupported sample format {format:?}"),
        };
        Ok(stream)
    }
}

impl Session {
    /// Block until the mic delivered its first samples, or the timeout passed.
    pub fn wait_until_live(&self, timeout: Duration) -> bool {
        self.live_rx.recv_timeout(timeout).is_ok()
    }

    /// Ends the session and reports what it observed.
    pub fn stop(self) -> Captured {
        // Drop first: while the device is running it keeps pushing samples the
        // monitor's last drain would never see, losing up to a tick of the
        // final word.
        drop(self.stream);
        // Release pairs with the monitor's Acquire load, publishing the
        // `cancelled` store made by `cancel()` before this.
        self.stop.store(true, Ordering::Release);
        // A panicked monitor yields no samples; retention then skips the clip.
        let end = self.monitor.join().unwrap_or(MonitorEnd {
            samples: Vec::new(),
            reached_daemon: false,
        });
        Captured {
            // Relaxed is enough: the join above establishes happens-before
            // with every store the monitor made.
            heard_audio: self.heard.load(Ordering::Relaxed),
            samples: end.samples,
            reached_daemon: end.reached_daemon,
        }
    }

    /// Restart the dictation's daemon session under the settings `restart`
    /// picks on the capture thread, replaying what was said so far.
    pub fn restart(
        &self,
        restart: impl FnOnce(Option<&str>) -> Option<SessionConfig> + Send + 'static,
    ) {
        let _ = self.restarts.send(Box::new(restart));
    }

    /// End the session discarding everything captured; no result will follow.
    pub fn cancel(self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = self.stop();
    }
}

fn push_mono(buffer: &Arc<Mutex<Vec<f32>>>, data: &[f32], channels: usize) {
    let mut buf = buffer.lock().unwrap();
    buf.extend(
        data.chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32),
    );
}

/// Joins speech chunks into pieces of up to `max_piece_secs` (see Config), so
/// a dictation of that length reaches the ASR whole and longer ones are split
/// at pauses, or where `VadChunker` cuts unbroken speech.
#[derive(Default)]
struct PieceGrouper {
    pending: Vec<f32>,
}

impl PieceGrouper {
    /// The finished piece when `chunk` no longer fits beside the held audio.
    fn push(&mut self, chunk: Vec<f32>) -> Option<Vec<f32>> {
        let full =
            !self.pending.is_empty() && self.pending.len() + chunk.len() > max_piece_samples();
        let piece = full.then(|| std::mem::take(&mut self.pending));
        self.pending.extend(chunk);
        piece
    }

    fn finish(&mut self) -> Option<Vec<f32>> {
        (!self.pending.is_empty()).then(|| std::mem::take(&mut self.pending))
    }
}

/// Live-path pieces for retained audio: silence chunks grouped exactly as a
/// session groups them.
pub(crate) fn vad_pieces(vad_model: &std::path::Path, samples: &[f32]) -> Result<Vec<Vec<f32>>> {
    let mut pieces = PieceGrouper::default();
    let mut grouped: Vec<Vec<f32>> = vad_chunks(vad_model, samples)?
        .into_iter()
        .filter_map(|chunk| pieces.push(chunk))
        .collect();
    grouped.extend(pieces.finish());
    Ok(grouped)
}

fn secs_to_samples(secs: f32) -> usize {
    (secs * TARGET_RATE as f32) as usize
}

fn min_chunk_samples() -> usize {
    secs_to_samples(CONFIG.min_chunk_secs)
}

fn max_piece_samples() -> usize {
    secs_to_samples(CONFIG.max_piece_secs)
}

/// How far back from the piece limit a forced cut looks for a quiet point.
const FORCED_CUT_SEARCH_SECS: f32 = 15.0;
/// Span whose energy is compared when choosing a forced cut: long enough to
/// skip the gap inside a plosive, short enough to fit a breath.
const FORCED_CUT_WINDOW_SECS: f32 = 0.15;

/// Middle of the lowest-energy window within the last `search_len` samples,
/// starting no earlier than `min_cut` so the piece before the cut is never a
/// sliver. Ties go to the latest window, which
/// keeps the piece before the cut as long as possible.
fn quietest_point(samples: &[f32], search_len: usize, min_cut: usize, window_step: usize) -> usize {
    let window = secs_to_samples(FORCED_CUT_WINDOW_SECS);
    let Some(last_start) = samples.len().checked_sub(window) else {
        return samples.len();
    };
    let from = samples
        .len()
        .saturating_sub(search_len)
        .max(min_cut)
        .min(last_start);
    let energy = |start: usize| -> f32 {
        samples[start..start + window]
            .iter()
            .map(|sample| sample * sample)
            .sum()
    };
    (from..last_start + 1)
        .step_by(window_step)
        .rev()
        .map(|start| (start, energy(start)))
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map_or(samples.len(), |(start, _)| start + window / 2)
}

/// Cuts the sample stream into speech chunks using a smoothed VAD: a chunk is
/// pre-onset prefill + speech + hangover, emitted when the VAD leaves speech.
/// Silence between speech segments never reaches the ASR model, which
/// hallucinates phrases like "Thank you." on it.
struct VadChunker {
    vad: SmoothedVad,
    pending: Vec<f32>,
    /// Frames processed since the VAD last left speech; saturated when it never
    /// was in speech. Bounds how much of the next onset's prefill is new audio.
    frames_since_speech: usize,
}

impl VadChunker {
    fn new(inner: Box<dyn Vad>) -> Self {
        Self {
            vad: SmoothedVad::new(
                inner,
                CONFIG.prefill_frames,
                CONFIG.hangover_frames,
                CONFIG.onset_frames,
            ),
            pending: Vec::new(),
            frames_since_speech: usize::MAX,
        }
    }

    fn frame_size(&self) -> usize {
        self.vad.frame_size()
    }

    fn in_speech(&self) -> bool {
        self.vad.in_speech()
    }

    /// Feed one frame; returns a finished chunk when a long-enough speech
    /// segment just ended. Short segments are held to merge with the next one.
    fn push_frame(&mut self, frame: &[f32]) -> Option<Vec<f32>> {
        let was_in_speech = self.vad.in_speech();
        let in_speech = self.vad.is_speech(frame).unwrap_or_else(|e| {
            eprintln!("VAD error: {e}");
            was_in_speech
        });
        if in_speech {
            if !was_in_speech {
                let prefill = self.vad.drain_prefill();
                // The prefill ring also filled during the previous segment's
                // hangover, so its oldest frames may already have been emitted;
                // re-adding them would duplicate audio.
                let overlap_frames =
                    (CONFIG.prefill_frames - 1).saturating_sub(self.frames_since_speech);
                let skip = (overlap_frames * self.frame_size()).min(prefill.len());
                self.pending.extend_from_slice(&prefill[skip..]);
            }
            self.pending.extend_from_slice(frame);
            return self.cut_overlong_speech();
        }
        if was_in_speech {
            self.frames_since_speech = 0;
            if self.pending.len() >= min_chunk_samples() {
                return Some(std::mem::take(&mut self.pending));
            }
        } else {
            self.frames_since_speech = self.frames_since_speech.saturating_add(1);
        }
        None
    }

    /// Speech the VAD never closes would reach the ASR as one piece far past
    /// what the model handles, which then repeats a phrase to the end. At the
    /// piece limit the pending speech is cut at its quietest recent stretch,
    /// most likely a breath between words.
    fn cut_overlong_speech(&mut self) -> Option<Vec<f32>> {
        if self.pending.len() < max_piece_samples() {
            return None;
        }
        let cut = quietest_point(
            &self.pending,
            secs_to_samples(FORCED_CUT_SEARCH_SECS),
            min_chunk_samples(),
            self.frame_size(),
        );
        let rest = self.pending.split_off(cut);
        Some(std::mem::replace(&mut self.pending, rest))
    }

    /// End of session: emit whatever speech is pending, including a partial
    /// frame the stream ended on.
    fn finish(&mut self, frame_tail: &[f32]) -> Option<Vec<f32>> {
        let mut pending = std::mem::take(&mut self.pending);
        if self.vad.in_speech() {
            pending.extend_from_slice(frame_tail);
        }
        (!pending.is_empty()).then_some(pending)
    }
}

/// Split retained audio exactly as the live path would: same Silero model,
/// same smoothing, same minimum. Reruns then meet the ASR in windows the
/// live path already proved, instead of fixed slices that can blank a model
/// on leading silence or a mid-phrase cut.
pub(crate) fn vad_chunks(vad_model: &std::path::Path, samples: &[f32]) -> Result<Vec<Vec<f32>>> {
    let silero = SileroVad::new(vad_model, CONFIG.speech_threshold)
        .with_context(|| format!("loading VAD model {}", vad_model.display()))?;
    let mut chunker = VadChunker::new(Box::new(silero));
    let mut chunks = Vec::new();
    let frame = chunker.frame_size();
    let mut frames = samples.chunks_exact(frame);
    for frame in &mut frames {
        if let Some(chunk) = chunker.push_frame(frame) {
            chunks.push(chunk);
        }
    }
    if let Some(chunk) = chunker.finish(frames.remainder()) {
        chunks.push(chunk);
    }
    Ok(chunks)
}

/// Handy's mic-calibrated level meter: an FFT over the most recent ~32ms of
/// 16kHz audio, 16 log-spaced buckets across 400-8000Hz, tilt-equalized, each
/// mapped from a -68..-30dB range with gain and a softening power curve.
struct LevelMeter {
    fft: Arc<dyn rustfft::Fft<f32>>,
    hann: Vec<f32>,
    recent: VecDeque<f32>,
    /// Meter ballistics: instant attack, gradual decay, so bars fall smoothly
    /// instead of strobing between ticks.
    smoothed: [f32; LEVEL_BAR_COUNT],
}

const FFT_WINDOW: usize = 512;
const LEVEL_MIN_DB: f32 = -68.0;
const LEVEL_MAX_DB: f32 = -30.0;
const LEVEL_GAIN: f32 = 1.3;
const LEVEL_POWER: f32 = 0.7;
const LEVEL_FREQ_MIN: f32 = 400.0;
/// Sibilance (s, sh) lives at 4-8kHz; at the 16kHz sample rate Nyquist is
/// 8kHz, and without that octave the meter's top columns never move during
/// speech.
const LEVEL_FREQ_MAX: f32 = 8000.0;
/// Spectral-tilt EQ, per octave above LEVEL_FREQ_MIN. Speech rolls off
/// steeply above the first formant, so a flat meter lights only the low
/// bands; pro analyzers call this "slope" (pink-noise flattening is +3dB/oct,
/// close-mic speech needs more). Tuned on the eval clips so loud moments read
/// evenly across the display columns while vowel medians still descend left
/// to right.
const LEVEL_TILT_DB_PER_OCT: f32 = 6.5;
/// Per-tick decay factor of a falling bar.
const LEVEL_DECAY: f32 = 0.78;

impl LevelMeter {
    fn new() -> Self {
        let fft = rustfft::FftPlanner::new().plan_fft_forward(FFT_WINDOW);
        let hann = (0..FFT_WINDOW)
            .map(|i| {
                (std::f32::consts::PI * i as f32 / FFT_WINDOW as f32)
                    .sin()
                    .powi(2)
            })
            .collect();
        Self {
            fft,
            hann,
            recent: VecDeque::with_capacity(FFT_WINDOW),
            smoothed: [0.0; LEVEL_BAR_COUNT],
        }
    }

    fn push(&mut self, samples: &[f32]) {
        for &sample in samples {
            if self.recent.len() == FFT_WINDOW {
                self.recent.pop_front();
            }
            self.recent.push_back(sample);
        }
    }

    fn compute(&mut self) -> [f32; LEVEL_BAR_COUNT] {
        let mut bars = [0.0; LEVEL_BAR_COUNT];
        if self.recent.len() < FFT_WINDOW {
            // No spectrum yet; keep the bars falling instead of freezing.
            for smoothed in &mut self.smoothed {
                *smoothed *= LEVEL_DECAY;
                if *smoothed < 0.01 {
                    *smoothed = 0.0;
                }
            }
            return self.smoothed;
        }
        let mut spectrum: Vec<rustfft::num_complex::Complex<f32>> = self
            .recent
            .iter()
            .zip(&self.hann)
            .map(|(sample, window)| rustfft::num_complex::Complex::new(sample * window, 0.0))
            .collect();
        self.fft.process(&mut spectrum);

        let bin_hz = TARGET_RATE as f32 / FFT_WINDOW as f32;
        let span_ratio = LEVEL_FREQ_MAX / LEVEL_FREQ_MIN;
        for (i, bar) in bars.iter_mut().enumerate() {
            let lo = LEVEL_FREQ_MIN * span_ratio.powf(i as f32 / LEVEL_BAR_COUNT as f32);
            let hi = LEVEL_FREQ_MIN * span_ratio.powf((i + 1) as f32 / LEVEL_BAR_COUNT as f32);
            let lo_bin = (lo / bin_hz) as usize;
            let hi_bin = ((hi / bin_hz) as usize).clamp(lo_bin + 1, FFT_WINDOW / 2);
            let mean = spectrum[lo_bin..hi_bin]
                .iter()
                .map(|c| c.norm())
                .sum::<f32>()
                / (hi_bin - lo_bin) as f32
                / (FFT_WINDOW as f32 / 2.0);
            let center = (lo * hi).sqrt();
            let db = 20.0 * mean.max(1e-9).log10()
                + LEVEL_TILT_DB_PER_OCT * (center / LEVEL_FREQ_MIN).log2();
            let norm = ((db - LEVEL_MIN_DB) / (LEVEL_MAX_DB - LEVEL_MIN_DB)).clamp(0.0, 1.0);
            *bar = (norm * LEVEL_GAIN).min(1.0).powf(LEVEL_POWER);
        }
        for (smoothed, raw) in self.smoothed.iter_mut().zip(bars) {
            *smoothed = if raw > *smoothed {
                raw
            } else {
                *smoothed * LEVEL_DECAY
            };
            if *smoothed < 0.01 {
                *smoothed = 0.0;
            }
        }
        self.smoothed
    }
}

/// Incremental linear resampler over a growing source buffer; output position
/// is tracked globally so successive `drain` calls stay continuous.
struct StreamResampler {
    ratio: f64,
    produced: usize,
}

impl StreamResampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            ratio: from as f64 / to as f64,
            produced: 0,
        }
    }

    /// Resample everything available in `src` that has not been produced yet.
    fn drain(&mut self, src: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        loop {
            let pos = self.produced as f64 * self.ratio;
            let idx = pos as usize;
            if idx + 1 >= src.len() {
                return out;
            }
            let frac = (pos - idx as f64) as f32;
            out.push(src[idx] + (src[idx + 1] - src[idx]) * frac);
            self.produced += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transcribe_rs::vad::EnergyVad;

    #[test]
    fn a_preferred_microphone_is_used_only_while_connected() {
        let available = vec!["MacBook Pro Microphone".to_string(), "AirPods".to_string()];
        let default = Some("MacBook Pro Microphone");
        assert_eq!(
            resolve_input_name(Some("AirPods"), &available, default).as_deref(),
            Some("AirPods")
        );
        assert_eq!(
            resolve_input_name(Some("Studio Mic"), &available, default).as_deref(),
            Some("MacBook Pro Microphone")
        );
        assert_eq!(
            resolve_input_name(None, &available, default).as_deref(),
            Some("MacBook Pro Microphone")
        );
        assert_eq!(resolve_input_name(Some("AirPods"), &[], None), None);
    }

    /// Chunker driven by the RMS-based EnergyVad, so the smoothing and cut
    /// logic is testable without the Silero model file.
    fn test_chunker() -> VadChunker {
        VadChunker::new(Box::new(EnergyVad::new(480, 0.01)))
    }

    fn noise(secs: f32) -> Vec<f32> {
        (0..(secs * TARGET_RATE as f32) as usize)
            .map(|i| if i % 2 == 0 { 0.1 } else { -0.1 })
            .collect()
    }

    fn silence(secs: f32) -> Vec<f32> {
        vec![0.0; (secs * TARGET_RATE as f32) as usize]
    }

    fn feed(chunker: &mut VadChunker, samples: &[f32]) -> Vec<Vec<f32>> {
        samples
            .chunks_exact(chunker.frame_size())
            .filter_map(|frame| chunker.push_frame(frame))
            .collect()
    }

    #[test]
    fn cuts_after_speech_ends() {
        let mut chunker = test_chunker();
        let mut samples = noise(3.5);
        samples.extend(silence(1.0));
        samples.extend(noise(3.5));
        let chunks = feed(&mut chunker, &samples);
        assert_eq!(chunks.len(), 1);
        let secs = chunks[0].len() as f32 / TARGET_RATE as f32;
        // Speech plus up to prefill (well under one second here) and hangover.
        assert!((3.5..=4.2).contains(&secs), "chunk of {secs}s");
        // The trailing speech has no silence after it yet; finish flushes it.
        assert!(chunker.finish(&[]).is_some());
    }

    #[test]
    fn unbroken_speech_is_cut_at_its_quietest_point_before_the_limit() {
        let mut chunker = test_chunker();
        let mut samples = noise(30.0);
        // A dip quieter than the rest but still above the VAD threshold, so
        // the segment never ends on its own.
        samples.extend(vec![0.02; 2400]);
        samples.extend(noise(60.0));
        let chunks = feed(&mut chunker, &samples);
        let secs: Vec<f32> = chunks
            .iter()
            .map(|chunk| chunk.len() as f32 / TARGET_RATE as f32)
            .collect();
        assert_eq!(chunks.len(), 2, "chunks of {secs:?}");
        assert!(
            (30.0..=30.15).contains(&secs[0]),
            "first cut at {}s",
            secs[0]
        );
        assert!(secs.iter().all(|s| *s <= CONFIG.max_piece_secs));
        let emitted = chunks.iter().map(Vec::len).sum::<usize>()
            + chunker.finish(&[]).map_or(0, |rest| rest.len());
        assert_eq!(
            emitted,
            samples.len() - samples.len() % chunker.frame_size()
        );
    }

    #[test]
    fn short_segment_is_held_and_merged() {
        let mut chunker = test_chunker();
        let mut samples = noise(0.5);
        samples.extend(silence(1.0));
        samples.extend(noise(3.0));
        samples.extend(silence(1.0));
        let chunks = feed(&mut chunker, &samples);
        assert_eq!(chunks.len(), 1);
        let secs = chunks[0].len() as f32 / TARGET_RATE as f32;
        assert!(secs >= 3.5, "merged chunk of {secs}s");
        assert!(chunker.finish(&[]).is_none());
    }

    /// Speech resuming shortly after a segment ended must not re-emit the
    /// previous segment's hangover audio through the new onset's prefill.
    #[test]
    fn quick_resume_does_not_duplicate_hangover_audio() {
        let frame = 480;
        let mut chunker = test_chunker();
        let mut samples = noise(120.0 * frame as f32 / TARGET_RATE as f32);
        samples.extend(vec![0.0; 17 * frame]);
        samples.extend(noise(120.0 * frame as f32 / TARGET_RATE as f32));
        samples.extend(vec![0.0; 40 * frame]);
        let chunks = feed(&mut chunker, &samples);
        assert_eq!(chunks.len(), 2);
        // Second chunk: 120 speech frames + 15 hangover + the few silence
        // frames of non-overlapping prefill. With the overlap re-emitted it
        // would be ~149 frames.
        let frames = chunks[1].len() / frame;
        assert!(
            (135..=140).contains(&frames),
            "second chunk has {frames} frames"
        );
    }

    #[test]
    fn silence_yields_nothing() {
        let mut chunker = test_chunker();
        assert!(feed(&mut chunker, &silence(3.0)).is_empty());
        assert!(chunker.finish(&[]).is_none());
    }

    #[test]
    fn level_meter_tracks_a_tone_and_silence() {
        let mut meter = LevelMeter::new();
        let tone: Vec<f32> = (0..FFT_WINDOW)
            .map(|i| {
                (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / TARGET_RATE as f32).sin() * 0.5
            })
            .collect();
        meter.push(&tone);
        let bars = meter.compute();
        let loudest = bars
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap();
        // 1 kHz lands in log bucket 4-5 of 400..8000 Hz across 16 buckets
        // (the exact FFT peak bin sits on the 4/5 boundary).
        assert!(
            (4..=5).contains(&loudest),
            "loudest bucket {loudest}: {bars:?}"
        );
        assert!(bars[loudest] > 0.5, "{bars:?}");

        let mut silent = LevelMeter::new();
        silent.push(&vec![0.0; FFT_WINDOW]);
        assert_eq!(silent.compute(), [0.0; LEVEL_BAR_COUNT]);
    }

    #[test]
    fn resampler_is_continuous_across_drains() {
        let src: Vec<f32> = (0..96_000).map(|i| i as f32).collect();
        let mut all_at_once = StreamResampler::new(96_000, TARGET_RATE);
        let expected = all_at_once.drain(&src);

        let mut incremental = StreamResampler::new(96_000, TARGET_RATE);
        let mut out = incremental.drain(&src[..10_000]);
        out.extend(incremental.drain(&src[..50_000]));
        out.extend(incremental.drain(&src));

        assert_eq!(out, expected);
        let expected_len = src.len() / 6;
        assert!(
            expected.len().abs_diff(expected_len) <= 1,
            "{} samples",
            expected.len()
        );
    }

    #[test]
    fn pieces_hold_a_dictation_whole_until_the_limit() {
        let second = TARGET_RATE as usize;
        let max = CONFIG.max_piece_secs as usize * second;
        let mut pieces = PieceGrouper::default();
        assert_eq!(pieces.push(vec![0.0; 10 * second]), None);
        assert_eq!(pieces.push(vec![0.0; max - 10 * second]), None);
        let full = pieces
            .push(vec![0.0; second])
            .expect("the limit closes a piece");
        assert_eq!(full.len(), max);
        assert_eq!(pieces.finish().map(|piece| piece.len()), Some(second));
        assert_eq!(pieces.finish(), None);
    }
}

#[cfg(test)]
mod silero_tests {
    use super::*;

    /// The bundled eval clip decoded to f32, shared by the ignored model
    /// tests (no local audio on CI, hence ignored).
    fn load_eval_clip() -> Vec<f32> {
        let wav = std::fs::read(diktafon_protocol::data_dir().join("eval-own/01.wav")).unwrap();
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
            .collect()
    }

    fn speaking(language: &str) -> SessionConfig {
        SessionConfig {
            language: language.into(),
            ..SessionConfig::default()
        }
    }

    fn restart_into(language: &'static str) -> RestartCallback {
        Box::new(move |_| Some(speaking(language)))
    }

    fn never_recheck() -> RecheckCallback {
        Box::new(|_| panic!("no re-check expected"))
    }

    /// Each message as a short word, chunks by their first sample.
    fn transcript(rx: &mpsc::Receiver<Msg>) -> Vec<String> {
        rx.try_iter()
            .map(|msg| match msg {
                Msg::Start(config) => format!("start {}", config.language),
                Msg::Chunk(chunk) => format!("chunk {}", chunk[0]),
                Msg::Flush => "flush".into(),
                Msg::Cancel => "cancel".into(),
                Msg::Reprocess(_) => "reprocess".into(),
            })
            .collect()
    }

    #[test]
    #[ignore = "loads the real Silero model and local evaluation audio, run alone"]
    fn repeated_vad_sessions_release_memory() {
        let samples: Vec<f32> = load_eval_clip();
        let replay = || {
            let silero = SileroVad::new(
                diktafon_protocol::models_dir().join("silero_vad_v4.onnx"),
                CONFIG.speech_threshold,
            )
            .unwrap();
            let mut chunker = VadChunker::new(Box::new(silero));
            let mut emitted = 0;
            for frame in samples.chunks_exact(chunker.frame_size()) {
                if let Some(chunk) = chunker.push_frame(frame) {
                    emitted += chunk.len();
                }
            }
            if let Some(chunk) = chunker.finish(&[]) {
                emitted += chunk.len();
            }
            assert!(emitted > samples.len() / 2);
        };
        let live_bytes = || {
            let mut stats: libc::malloc_statistics_t = unsafe { std::mem::zeroed() };
            unsafe { libc::malloc_zone_statistics(std::ptr::null_mut(), &raw mut stats) };
            stats.size_in_use
        };
        for _ in 0..3 {
            replay();
        }
        let baseline = live_bytes();
        for cycle in 1..=30 {
            replay();
            if cycle % 10 == 0 {
                let after = live_bytes();
                eprintln!("VAD cycle {cycle}: live heap {baseline} -> {after}");
                assert!(after.saturating_sub(baseline) < 2 * 1024 * 1024);
            }
        }
    }

    /// Needs the real model and eval clips in Application Support; run with
    /// `cargo test -p diktafon -- --ignored`.
    #[test]
    #[ignore = "loads the real Silero model"]
    fn vad_chunks_emits_speech_on_eval_clip() {
        let samples: Vec<f32> = load_eval_clip();
        let chunks = vad_chunks(
            &diktafon_protocol::models_dir().join("silero_vad_v4.onnx"),
            &samples,
        )
        .unwrap();
        assert!(!chunks.is_empty());
        let covered: usize = chunks.iter().map(Vec::len).sum();
        assert!(covered > samples.len() / 2);
    }

    /// Needs the real model and eval clips in Application Support; run with
    /// `cargo test -p diktafon -- --ignored`.
    #[test]
    #[ignore = "loads the real Silero model"]
    fn detects_speech_segments_in_eval_clip() {
        let silero = SileroVad::new(
            diktafon_protocol::models_dir().join("silero_vad_v4.onnx"),
            CONFIG.speech_threshold,
        )
        .unwrap();
        let mut chunker = VadChunker::new(Box::new(silero));

        let samples: Vec<f32> = load_eval_clip();
        let clip_secs = samples.len() as f32 / TARGET_RATE as f32;

        let mut chunks: Vec<Vec<f32>> = samples
            .chunks_exact(chunker.frame_size())
            .filter_map(|frame| chunker.push_frame(frame))
            .collect();
        chunks.extend(chunker.finish(&[]));

        assert!(
            !chunks.is_empty(),
            "no speech detected in a 21s spoken clip"
        );
        let speech_secs: f32 =
            chunks.iter().map(|c| c.len() as f32).sum::<f32>() / TARGET_RATE as f32;
        assert!(
            speech_secs > clip_secs * 0.5 && speech_secs <= clip_secs,
            "{speech_secs}s of speech in a {clip_secs}s clip"
        );
    }

    #[test]
    fn auto_gate_locks_once_mid_speech_and_flushes_buffered_chunks() {
        let (tx, rx) = mpsc::channel();
        let lock_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_ref = lock_count.clone();
        let mut gate = AutoLanguageGate::new(tx, move |audio| {
            count_ref.fetch_add(1, Ordering::Relaxed);
            assert!(audio.len() >= MID_SPEECH_TRIGGER_SAMPLES);
            Lock::Start(speaking("hr"))
        });

        let frame = vec![0.1f32; 480];
        // Silence frames do not trigger mid-speech lock.
        for _ in 0..100 {
            gate.on_frame(&frame, false);
        }
        assert_eq!(lock_count.load(Ordering::Relaxed), 0);

        // Buffer a chunk before lock.
        gate.push_chunk(vec![0.2f32; 1600]);
        assert!(rx.try_recv().is_err());

        // Feed enough speech frames to cross 2.8s.
        let needed_frames = MID_SPEECH_TRIGGER_SAMPLES.div_ceil(frame.len());
        for _ in 0..needed_frames {
            gate.on_frame(&frame, true);
        }
        assert_eq!(lock_count.load(Ordering::Relaxed), 1);

        // Further speech never re-runs detection.
        for _ in 0..100 {
            gate.on_frame(&frame, true);
        }
        assert_eq!(lock_count.load(Ordering::Relaxed), 1);

        gate.push_chunk(vec![0.3f32; 1600]);
        gate.finish();

        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(msgs.len(), 4);
        assert!(matches!(&msgs[0], Msg::Start(cfg) if cfg.language == "hr"));
        assert!(matches!(&msgs[1], Msg::Chunk(c) if c[0] == 0.2));
        assert!(matches!(&msgs[2], Msg::Chunk(c) if c[0] == 0.3));
        assert!(matches!(&msgs[3], Msg::Flush));
    }

    #[test]
    fn auto_gate_locks_on_release_for_short_clips() {
        let (tx, rx) = mpsc::channel();
        let mut gate = AutoLanguageGate::new(tx, |audio| {
            assert_eq!(audio.len(), 480 * 10);
            Lock::Start(speaking("en"))
        });

        let frame = vec![0.1f32; 480];
        for _ in 0..10 {
            gate.on_frame(&frame, true);
        }
        gate.push_chunk(vec![0.5f32; 800]);
        assert!(rx.try_recv().is_err());

        gate.finish();
        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(msgs.len(), 3);
        assert!(matches!(&msgs[0], Msg::Start(cfg) if cfg.language == "en"));
        assert!(matches!(&msgs[1], Msg::Chunk(c) if c[0] == 0.5));
        assert!(matches!(&msgs[2], Msg::Flush));
    }

    #[test]
    fn auto_gate_cancel_before_lock_sends_nothing_and_after_lock_sends_cancel() {
        let (tx1, rx1) = mpsc::channel();
        let mut gate1 = AutoLanguageGate::new(tx1, |_| panic!("must not lock on cancel"));
        gate1.on_frame(&vec![0.1f32; 480], true);
        gate1.cancel();
        assert!(rx1.try_recv().is_err());

        let (tx2, rx2) = mpsc::channel();
        let mut gate2 = AutoLanguageGate::new(tx2, |_| Lock::Start(SessionConfig::default()));
        let frame = vec![0.1f32; 480];
        for _ in 0..MID_SPEECH_TRIGGER_SAMPLES.div_ceil(frame.len()) {
            gate2.on_frame(&frame, true);
        }
        gate2.cancel();
        let msgs: Vec<Msg> = rx2.try_iter().collect();
        assert_eq!(msgs.len(), 2);
        assert!(matches!(&msgs[0], Msg::Start(_)));
        assert!(matches!(&msgs[1], Msg::Cancel));
    }

    #[test]
    fn the_recheck_runs_every_two_seconds_of_speech_after_the_lock_and_switches_once() {
        let (tx, rx) = mpsc::channel();
        let gate = AutoLanguageGate::new(tx, |_| Lock::Start(speaking("en")));
        let (window_tx, windows) = mpsc::channel();
        let mut checks = 0;
        let mut router = ChunkRouter::auto(
            gate,
            Box::new(move |window| {
                window_tx.send(window.len()).unwrap();
                checks += 1;
                (checks == 2).then(|| restart_into("hr"))
            }),
        );
        let frame = vec![0.1f32; 480];
        let speak = |router: &mut ChunkRouter, samples: usize| {
            for _ in 0..samples.div_ceil(frame.len()) {
                router.on_frame(&frame, true);
            }
        };
        // Silence never counts toward a re-check.
        for _ in 0..1000 {
            router.on_frame(&frame, false);
        }
        speak(&mut router, MID_SPEECH_TRIGGER_SAMPLES);
        assert!(router.has_daemon_session(), "detection locked");
        speak(&mut router, RECHECK_EVERY_SAMPLES);
        assert_eq!(
            windows.try_iter().collect::<Vec<_>>(),
            [RECHECK_WINDOW_SAMPLES]
        );
        router.push_chunk(vec![0.25; 4]);
        speak(&mut router, RECHECK_EVERY_SAMPLES);
        assert_eq!(router.language(), Some("hr"), "the second check switched");
        speak(&mut router, RECHECK_EVERY_SAMPLES * 3);
        assert_eq!(windows.try_iter().count(), 1, "no checks after the switch");
        assert_eq!(
            transcript(&rx),
            ["start en", "chunk 0.25", "cancel", "start hr", "chunk 0.25"]
        );
    }

    #[test]
    fn a_switch_by_hand_stops_the_recheck() {
        let (tx, _rx) = mpsc::channel();
        let gate = AutoLanguageGate::new(tx, |_| Lock::Start(speaking("en")));
        let mut router = ChunkRouter::auto(gate, never_recheck());
        let frame = vec![0.1f32; 480];
        for _ in 0..MID_SPEECH_TRIGGER_SAMPLES.div_ceil(frame.len()) {
            router.on_frame(&frame, true);
        }
        router.restart(restart_into("hr"));
        for _ in 0..(RECHECK_EVERY_SAMPLES * 3).div_ceil(frame.len()) {
            router.on_frame(&frame, true);
        }
    }

    #[test]
    fn a_restart_cancels_the_session_and_replays_what_was_said() {
        let (tx, rx) = mpsc::channel();
        let mut router = ChunkRouter::direct(tx, speaking("en"));
        router.push_chunk(vec![0.25; 4]);
        router.push_chunk(vec![0.5; 4]);
        let (seen_tx, seen) = mpsc::channel();
        router.restart(Box::new(move |current| {
            seen_tx.send(current.map(str::to_owned)).unwrap();
            Some(speaking("hr"))
        }));
        assert_eq!(
            seen.recv().unwrap().as_deref(),
            Some("en"),
            "the restart sees the language it leaves"
        );
        router.push_chunk(vec![0.75; 4]);
        router.finish();
        assert_eq!(
            transcript(&rx),
            [
                "start en",
                "chunk 0.25",
                "chunk 0.5",
                "cancel",
                "start hr",
                "chunk 0.25",
                "chunk 0.5",
                "chunk 0.75",
                "flush"
            ]
        );
        assert_eq!(router.language(), Some("hr"));
    }

    #[test]
    fn a_declined_restart_keeps_the_session() {
        let (tx, rx) = mpsc::channel();
        let mut router = ChunkRouter::direct(tx, speaking("en"));
        router.push_chunk(vec![0.25; 4]);
        router.restart(Box::new(|_| None));
        router.finish();
        assert_eq!(transcript(&rx), ["start en", "chunk 0.25", "flush"]);
    }

    #[test]
    fn a_restart_before_the_auto_lock_skips_detection() {
        let (tx, rx) = mpsc::channel();
        let gate = AutoLanguageGate::new(tx, |_| panic!("detection must not run after a switch"));
        let mut router = ChunkRouter::auto(gate, never_recheck());
        router.push_chunk(vec![0.25; 4]);
        assert!(!router.has_daemon_session());
        let (seen_tx, seen) = mpsc::channel();
        router.restart(Box::new(move |current| {
            seen_tx.send(current.map(str::to_owned)).unwrap();
            Some(speaking("hr"))
        }));
        assert_eq!(seen.recv().unwrap(), None, "nothing locked yet");
        let frame = vec![0.1f32; 480];
        for _ in 0..MID_SPEECH_TRIGGER_SAMPLES.div_ceil(frame.len()) {
            router.on_frame(&frame, true);
        }
        router.finish();
        assert_eq!(transcript(&rx), ["start hr", "chunk 0.25", "flush"]);
    }

    #[test]
    fn a_restart_revives_a_rejected_session_with_all_of_its_audio() {
        let (tx, rx) = mpsc::channel();
        let rejecting = |_: &[f32]| Lock::Reject {
            language: "hr".into(),
        };
        let mut router = ChunkRouter::auto(AutoLanguageGate::new(tx, rejecting), never_recheck());
        router.on_frame(&vec![0.1f32; 480], true);
        router.push_chunk(vec![0.25; 4]);
        if let Route::Auto(gate) = &mut router.route {
            gate.lock_now();
        }
        router.push_chunk(vec![0.5; 4]);
        assert!(!router.has_daemon_session());
        assert_eq!(
            router.language(),
            Some("hr"),
            "the rejected language is kept"
        );
        router.restart(restart_into("en"));
        assert!(router.has_daemon_session());
        router.cancel();
        assert_eq!(
            transcript(&rx),
            ["start en", "chunk 0.25", "chunk 0.5", "cancel"],
            "no cancel for the session the daemon never had"
        );
    }

    #[test]
    fn auto_gate_sends_nothing_for_a_rejected_session() {
        let (tx, rx) = mpsc::channel();
        let mut gate = AutoLanguageGate::new(tx, |_| Lock::Reject {
            language: "hr".into(),
        });
        gate.on_frame(&vec![0.1f32; 480], true);
        gate.push_chunk(vec![0.5f32; 800]);
        gate.finish();
        gate.push_chunk(vec![0.5f32; 800]);
        gate.cancel();
        assert!(rx.try_recv().is_err());
    }
}
