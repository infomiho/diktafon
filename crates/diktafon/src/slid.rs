//! Spoken language identification using Silero Lang Classifier 95 (fp16 ONNX).

use anyhow::{Context, Result, bail};
use diktafon_protocol::TARGET_RATE;
use ort::inputs;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::TensorRef;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MODEL_FILENAME: &str = "silero-lang-classifier-95-fp16.onnx";
const MODEL_URL: &str = "https://huggingface.co/kawshikbuet17/realtime-language-detection-onnx/resolve/394b86e6ac37569192754db2d76749f3fe72eb40/silero-lang-classifier-95/model_fp16.onnx";
const MODEL_SIZE: u64 = 9_001_339;
const MODEL_SHA256: &str = "238d9356880ce14f3d50e6f3c25d10e4c1827d181a84504d12f9bcbba6d8e827";

/// 30 ms frame at 16 kHz for leading silence trimming.
const SILENCE_FRAME_SAMPLES: usize = (TARGET_RATE as usize * 30) / 1000;
const SILENCE_RMS_THRESHOLD: f32 = 0.012;
/// Minimum audio fed to Silero 95 (3.0 s at 16 kHz). Shorter clips are tiled.
const MIN_SPEECH_SAMPLES: usize = TARGET_RATE as usize * 3;
/// Maximum audio fed to Silero 95 (4.0 s at 16 kHz).
pub const MAX_SPEECH_SAMPLES: usize = TARGET_RATE as usize * 4;
/// Floor under a probability before taking its log, so a language Silero
/// rules out entirely still has a finite log-odds.
const PROBABILITY_FLOOR: f32 = 1e-9;
/// How far the mean log-odds must favour another language over the locked
/// one before a dictation in flight switches to it. The switch lands at the
/// first window that crosses it; replaying the 2026-12-14 experiment that
/// way, 1.0 broke a dictation that 1.5 leaves alone, and both fix the same
/// two.
const SWITCH_MARGIN: f32 = 1.5;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

const SOUTH_SLAVIC_CODES: [&str; 4] = ["hr", "sr", "bs", "sl"];

/// Exact 95-class output order from `silero-lang-classifier-95/labels.json`.
const LABELS: [&str; 95] = [
    "fr", "zh", "ln", "fy", "hi", "ru", "yo", "da", "it", "hr", "si", "as", "lo", "uk", "ko", "az",
    "gu", "nn", "zh", "es", "lb", "ha", "id", "nl", "af", "pa", "oc", "ps", "et", "fa", "en", "sw",
    "fi", "sq", "hy", "tt", "ta", "mn", "kk", "ht", "ja", "ur", "yi", "sv", "ca", "vi", "am", "sl",
    "th", "hu", "pl", "tg", "uz", "sn", "mk", "ar", "la", "be", "km", "mg", "ne", "te", "or", "pt",
    "tl", "sk", "ky", "my", "pa", "no", "ro", "el", "ml", "mt", "bo", "de", "tk", "sr", "bg", "cs",
    "tr", "so", "bn", "ms", "sv", "yue", "mr", "su", "rw", "ba", "bs", "sd", "gl", "kn", "zh",
];

pub struct LanguageIdentifier {
    session: Session,
}

impl LanguageIdentifier {
    pub fn load(path: &Path) -> Result<Self> {
        let session = Session::builder()
            .map_err(|e| anyhow::anyhow!("creating ort session builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| anyhow::anyhow!("setting ort optimization level: {e}"))?
            .with_intra_threads(1)
            .map_err(|e| anyhow::anyhow!("setting ort intra threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow::anyhow!("setting ort inter threads: {e}"))?
            .commit_from_file(path)
            .map_err(|e| anyhow::anyhow!("loading SLID model {}: {e}", path.display()))?;
        Ok(Self { session })
    }

    /// Loads Silero 95 if already cached on disk, without hitting the network.
    pub fn load_cached() -> Result<Option<Self>> {
        let path = diktafon_protocol::models_dir().join(MODEL_FILENAME);
        if fs::metadata(&path).is_ok_and(|meta| meta.len() == MODEL_SIZE) {
            Self::load(&path).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Downloads (if needed) and loads Silero 95 on a background thread so
    /// recording never stalls on network I/O.
    pub fn warm_in_background(slot: Arc<Mutex<Option<Self>>>) {
        static WARMING: AtomicBool = AtomicBool::new(false);
        if slot.lock().unwrap().is_some() {
            return;
        }
        if WARMING.swap(true, Ordering::AcqRel) {
            return;
        }
        std::thread::spawn(move || {
            struct ResetOnDrop;
            impl Drop for ResetOnDrop {
                fn drop(&mut self) {
                    WARMING.store(false, Ordering::Release);
                }
            }
            let _reset = ResetOnDrop;
            match ensure_model().and_then(|path| Self::load(&path)) {
                Ok(identifier) => {
                    *slot.lock().unwrap() = Some(identifier);
                }
                Err(e) => {
                    eprintln!("preparing language detector failed: {e:#}");
                }
            }
        });
    }

    /// Scores the configured languages on `samples`, or `None` when there is
    /// no speech to score (or the classifier fails), which callers answer
    /// with their fallback language.
    pub fn score_languages(
        &mut self,
        samples: &[f32],
        configured: &[String],
    ) -> Option<LanguageScores> {
        let prepared = prepare_audio(samples);
        if prepared.is_empty() {
            return None;
        }
        match self.run_logits(&prepared) {
            Ok(logits) => LanguageScores::from_logits(&logits, configured),
            Err(e) => {
                eprintln!("language identification failed: {e:#}");
                None
            }
        }
    }

    fn run_logits(&mut self, samples: &[f32]) -> Result<Vec<f32>> {
        let input = TensorRef::from_array_view(([1usize, samples.len()], samples))
            .context("building SLID input tensor")?;
        let outputs = self
            .session
            .run(inputs!["input" => input])
            .context("running SLID inference")?;
        let output = outputs
            .get("output")
            .context("missing SLID output tensor")?;
        let (_, logits) = output
            .try_extract_tensor::<f32>()
            .context("extracting SLID output logits")?;
        Ok(logits.to_vec())
    }
}

/// Drops leading 30 ms frames whose RMS stays at or below the speech floor.
pub fn trim_leading_silence(samples: &[f32]) -> &[f32] {
    let (frames, rem) = samples.as_chunks::<SILENCE_FRAME_SAMPLES>();
    for (idx, frame) in frames.iter().enumerate() {
        if frame_rms(frame) > SILENCE_RMS_THRESHOLD {
            return &samples[idx * SILENCE_FRAME_SAMPLES..];
        }
    }
    if !rem.is_empty() && frame_rms(rem) > SILENCE_RMS_THRESHOLD {
        rem
    } else {
        &[]
    }
}

fn frame_rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let mean_sq = frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32;
    mean_sq.sqrt()
}

/// Trims leading silence, caps to 4.0 s, and tiles short clips up to 3.0 s.
fn prepare_audio(samples: &[f32]) -> Vec<f32> {
    let trimmed = trim_leading_silence(samples);
    if trimmed.is_empty() {
        return Vec::new();
    }
    let capped = &trimmed[..trimmed.len().min(MAX_SPEECH_SAMPLES)];
    if capped.len() >= MIN_SPEECH_SAMPLES {
        return capped.to_vec();
    }
    let mut tiled = Vec::with_capacity(MIN_SPEECH_SAMPLES);
    while tiled.len() < MIN_SPEECH_SAMPLES {
        let take = (MIN_SPEECH_SAMPLES - tiled.len()).min(capped.len());
        tiled.extend_from_slice(&capped[..take]);
    }
    tiled
}

/// Silero's summed probability for each configured language, in configured
/// order, with South Slavic siblings summed into Croatian. Configured
/// languages are compared against each other only: speech that Silero hears
/// as a third language still goes to the likelier configured one.
#[derive(Debug, Clone, PartialEq)]
pub struct LanguageScores(Vec<(String, f32)>);

impl LanguageScores {
    /// `None` for a malformed output or no configured languages.
    fn from_logits(logits: &[f32], configured: &[String]) -> Option<Self> {
        if logits.len() != LABELS.len() || configured.is_empty() {
            return None;
        }
        let probs = softmax(logits);
        let scores = configured
            .iter()
            .map(|lang| (lang.clone(), language_probability(&probs, lang)))
            .collect();
        Some(Self(scores))
    }

    /// The likeliest configured language; a tie goes to the first listed.
    pub fn best(&self) -> &str {
        let mut best = &self.0[0];
        for scored in &self.0[1..] {
            if scored.1 > best.1 {
                best = scored;
            }
        }
        &best.0
    }

    /// Natural log of `lang`'s probability, floored so it stays finite.
    /// `None` when `lang` is not configured.
    pub fn log_probability(&self, lang: &str) -> Option<f32> {
        self.log_probabilities()
            .find(|(code, _)| *code == lang)
            .map(|(_, log_p)| log_p)
    }

    /// How much likelier `lang` is than `other`, as a natural-log ratio.
    pub fn log_odds(&self, lang: &str, other: &str) -> Option<f32> {
        Some(self.log_probability(lang)? - self.log_probability(other)?)
    }

    fn log_probabilities(&self) -> impl Iterator<Item = (&str, f32)> {
        self.0
            .iter()
            .map(|(code, p)| (code.as_str(), p.max(PROBABILITY_FLOOR).ln()))
    }

    /// The best language's closest competitor, if more than one is configured.
    fn runner_up(&self) -> Option<&str> {
        let best = self.best();
        self.0
            .iter()
            .filter(|(code, _)| code != best)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(code, _)| code.as_str())
    }
}

/// Every probability, then the winner's log-odds over its runner-up, e.g.
/// `en 0.120, hr 0.850, hr over en log-odds 1.96`.
impl std::fmt::Display for LanguageScores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let probabilities: Vec<String> = self
            .0
            .iter()
            .map(|(code, p)| format!("{code} {p:.3}"))
            .collect();
        write!(f, "{}", probabilities.join(", "))?;
        let best = self.best();
        if let Some(runner_up) = self.runner_up()
            && let Some(odds) = self.log_odds(best, runner_up)
        {
            write!(f, ", {best} over {runner_up} log-odds {odds:.2}")?;
        }
        Ok(())
    }
}

fn softmax(logits: &[f32]) -> Vec<f32> {
    let max_logit = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut exps: Vec<f32> = logits.iter().map(|&v| (v - max_logit).exp()).collect();
    let sum: f32 = exps.iter().sum();
    if sum > 0.0 && sum.is_finite() {
        for v in &mut exps {
            *v /= sum;
        }
    }
    exps
}

fn language_probability(probs: &[f32], lang: &str) -> f32 {
    LABELS
        .iter()
        .zip(probs.iter())
        .filter(|&(&code, _)| {
            if lang == "hr" {
                SOUTH_SLAVIC_CODES.contains(&code)
            } else {
                code == lang
            }
        })
        .map(|(_, &p)| p)
        .sum()
}

/// Every score one dictation collected, from the detection it locked on to
/// each re-check window while recording. Means of log-probabilities make the
/// mean log-odds between any two languages, so with more than two languages
/// the likeliest one on average is compared against the locked one.
#[derive(Debug)]
pub struct LanguageTally {
    locked: String,
    log_probability_sums: Vec<(String, f32)>,
    windows: u32,
}

impl LanguageTally {
    pub fn new(locked: &str) -> Self {
        Self {
            locked: locked.to_string(),
            log_probability_sums: Vec::new(),
            windows: 0,
        }
    }

    pub fn locked(&self) -> &str {
        &self.locked
    }

    pub fn add(&mut self, scores: &LanguageScores) {
        for (code, log_p) in scores.log_probabilities() {
            match self
                .log_probability_sums
                .iter_mut()
                .find(|(known, _)| known == code)
            {
                Some((_, sum)) => *sum += log_p,
                None => self.log_probability_sums.push((code.to_string(), log_p)),
            }
        }
        self.windows += 1;
    }

    fn mean_log_probability(&self, lang: &str) -> Option<f32> {
        let (_, sum) = self
            .log_probability_sums
            .iter()
            .find(|(code, _)| code == lang)?;
        Some(sum / self.windows as f32)
    }

    /// The likeliest language on average and its mean log-odds over the
    /// locked one.
    fn leader(&self) -> Option<(&str, f32)> {
        let locked = self.mean_log_probability(&self.locked)?;
        self.log_probability_sums
            .iter()
            .filter_map(|(code, _)| {
                Some((code.as_str(), self.mean_log_probability(code)? - locked))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The language to switch to when the mean log-odds favour it over the
    /// locked one by more than [`SWITCH_MARGIN`].
    pub fn disagreement(&self) -> Option<&str> {
        let (leader, odds) = self.leader()?;
        (leader != self.locked && odds > SWITCH_MARGIN).then_some(leader)
    }
}

/// `mean hr over en log-odds 1.42 over 3 windows`.
impl std::fmt::Display for LanguageTally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let windows = self.windows;
        match self.leader() {
            Some((leader, odds)) if leader != self.locked => write!(
                f,
                "mean {leader} over {} log-odds {odds:.2} over {windows} windows",
                self.locked
            ),
            _ => write!(f, "{} still leads over {windows} windows", self.locked),
        }
    }
}

/// Returns the local path to Silero 95, downloading and verifying it on demand.
fn ensure_model() -> Result<PathBuf> {
    ensure_model_in(
        &diktafon_protocol::models_dir(),
        MODEL_URL,
        MODEL_SIZE,
        MODEL_SHA256,
    )
}

fn ensure_model_in(
    models_dir: &Path,
    url: &str,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<PathBuf> {
    let dest = models_dir.join(MODEL_FILENAME);
    let present = fs::metadata(&dest).is_ok_and(|meta| meta.len() == expected_size);
    if present {
        return Ok(dest);
    }

    fs::create_dir_all(models_dir).context("creating models directory")?;
    let tmp = dest.with_extension("onnx.tmp");
    let result = download_and_verify(url, &tmp, expected_size, expected_sha256);
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        let raced_and_won = fs::metadata(&dest).is_ok_and(|meta| meta.len() == expected_size);
        if !raced_and_won {
            return Err(e).context("installing verified SLID model");
        }
    }
    Ok(dest)
}

fn download_and_verify(
    url: &str,
    tmp: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<()> {
    println!(
        "downloading {} ({:.1} MB)...",
        MODEL_FILENAME,
        expected_size as f64 / 1_000_000.0
    );
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build();
    let agent: ureq::Agent = config.into();
    let response = agent.get(url).call().context("requesting SLID model")?;
    let mut reader = response.into_body().into_reader();
    let mut file = fs::File::create(tmp).context("creating temporary SLID model file")?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;

    loop {
        let n = reader.read(&mut buf).context("reading SLID model body")?;
        if n == 0 {
            break;
        }
        written += n as u64;
        if written > expected_size {
            bail!("SLID download exceeded expected {expected_size} bytes");
        }
        file.write_all(&buf[..n])
            .context("writing temporary SLID model file")?;
        hasher.update(&buf[..n]);
    }
    file.flush().context("flushing temporary SLID model file")?;
    drop(file);

    if written != expected_size {
        bail!("SLID download ended at {written} of {expected_size} bytes");
    }
    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != expected_sha256.to_ascii_lowercase() {
        bail!("SLID sha256 mismatch: expected {expected_sha256}, got {actual_sha}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|s| (*s).to_string()).collect()
    }

    fn best_of(logits: &[f32], codes: &[&str]) -> String {
        LanguageScores::from_logits(logits, &configured(codes))
            .unwrap()
            .best()
            .to_string()
    }

    #[test]
    fn label_indices_match_silero_95_order() {
        assert_eq!(LABELS.len(), 95);
        assert_eq!(LABELS[30], "en");
        assert_eq!(LABELS[9], "hr");
        assert_eq!(LABELS[77], "sr");
        assert_eq!(LABELS[90], "bs");
        assert_eq!(LABELS[47], "sl");
        assert_eq!(LABELS[75], "de");
    }

    #[test]
    fn selects_between_binary_configured_languages() {
        let mut logits = vec![-10.0f32; 95];
        logits[30] = 6.0;
        logits[9] = 1.0;
        assert_eq!(best_of(&logits, &["en", "hr"]), "en");

        logits[30] = 1.0;
        logits[9] = 6.0;
        assert_eq!(best_of(&logits, &["en", "hr"]), "hr");
    }

    #[test]
    fn sums_south_slavic_probabilities_into_croatian() {
        // Split South Slavic mass across sr, bs, sl so each individual class is
        // slightly below en, while their combined probability beats en.
        let mut logits = vec![-10.0f32; 95];
        logits[30] = 2.0; // en
        logits[9] = 1.4; // hr
        logits[77] = 1.5; // sr
        logits[90] = 1.5; // bs
        logits[47] = 1.2; // sl
        assert_eq!(best_of(&logits, &["en", "hr"]), "hr");
    }

    #[test]
    fn selects_among_three_configured_languages() {
        let mut logits = vec![-10.0f32; 95];
        logits[75] = 7.0; // de
        logits[30] = 2.0; // en
        logits[9] = 1.0; // hr
        assert_eq!(best_of(&logits, &["en", "hr", "de"]), "de");
    }

    #[test]
    fn low_mass_still_goes_to_the_likelier_configured_language() {
        let mut logits = vec![-10.0f32; 95];
        logits[0] = 10.0; // fr dominates
        logits[30] = 1.0; // en ~ 0.0001
        logits[9] = 0.5; // hr ~ 0.00007
        assert_eq!(best_of(&logits, &["hr", "en"]), "en");
    }

    #[test]
    fn a_tie_goes_to_the_first_configured_language() {
        let logits = vec![0.0f32; 95];
        assert_eq!(best_of(&logits, &["en", "de"]), "en");
        assert_eq!(best_of(&logits, &["de", "en"]), "de");
    }

    #[test]
    fn malformed_output_or_no_languages_score_nothing() {
        assert_eq!(
            LanguageScores::from_logits(&[0.0; 3], &configured(&["en"])),
            None
        );
        assert_eq!(LanguageScores::from_logits(&[0.0; 95], &[]), None);
    }

    #[test]
    fn log_odds_compare_two_languages_and_stay_finite() {
        let mut logits = vec![-10.0f32; 95];
        logits[30] = 2.0; // en
        logits[9] = 0.0; // hr
        let scores = LanguageScores::from_logits(&logits, &configured(&["en", "hr"])).unwrap();
        let odds = scores.log_odds("hr", "en").unwrap();
        assert!((odds + 2.0).abs() < 0.01, "{odds}");
        assert_eq!(scores.log_odds("de", "en"), None);

        let mut certain = vec![-200.0f32; 95];
        certain[30] = 200.0;
        let scores = LanguageScores::from_logits(&certain, &configured(&["en", "hr"])).unwrap();
        assert!(scores.log_odds("hr", "en").unwrap().is_finite());
    }

    #[test]
    fn scores_print_every_probability_and_the_winning_margin() {
        let mut logits = vec![-10.0f32; 95];
        logits[30] = 2.0; // en
        logits[9] = 0.0; // hr
        let scores = LanguageScores::from_logits(&logits, &configured(&["hr", "en"])).unwrap();
        let line = scores.to_string();
        assert!(line.starts_with("hr 0.119, en 0.880"), "{line}");
        assert!(line.ends_with("en over hr log-odds 2.00"), "{line}");
    }

    /// Scores with `hr` this many nats likelier than `en`.
    fn croatian_by(odds: f32) -> LanguageScores {
        let mut logits = vec![-10.0f32; 95];
        logits[30] = 0.0; // en
        logits[9] = odds; // hr
        LanguageScores::from_logits(&logits, &configured(&["en", "hr"])).unwrap()
    }

    #[test]
    fn the_tally_switches_only_when_the_mean_disagrees_by_the_margin() {
        let mut tally = LanguageTally::new("en");
        tally.add(&croatian_by(-2.0));
        assert_eq!(tally.disagreement(), None, "agreeing with the lock");
        tally.add(&croatian_by(3.0));
        assert_eq!(tally.disagreement(), None, "mean 0.5 is within the margin");
        tally.add(&croatian_by(4.0));
        assert_eq!(tally.disagreement(), Some("hr"), "mean 1.67 is past it");

        let mut close = LanguageTally::new("en");
        close.add(&croatian_by(1.2));
        assert_eq!(close.disagreement(), None, "1.2 stays under the margin");
        assert!(
            tally
                .to_string()
                .starts_with("mean hr over en log-odds 1.67"),
            "{tally}"
        );
    }

    #[test]
    fn an_empty_tally_never_switches() {
        let tally = LanguageTally::new("en");
        assert_eq!(tally.disagreement(), None);
        assert_eq!(tally.to_string(), "en still leads over 0 windows");
    }

    #[test]
    fn with_three_languages_the_mean_leader_is_weighed_against_the_lock() {
        let mut logits = vec![-10.0f32; 95];
        logits[30] = 0.0; // en
        logits[9] = 1.5; // hr
        logits[75] = 3.5; // de
        let scores =
            LanguageScores::from_logits(&logits, &configured(&["en", "hr", "de"])).unwrap();
        let mut tally = LanguageTally::new("hr");
        tally.add(&scores);
        assert_eq!(tally.disagreement(), Some("de"));
    }

    #[test]
    fn prepare_audio_trims_leading_silence_and_tiles_short_clips_to_three_seconds() {
        let mut audio = vec![0.0f32; SILENCE_FRAME_SAMPLES * 4];
        let speech_len = TARGET_RATE as usize; // 1.0 s
        let speech: Vec<f32> = (0..speech_len)
            .map(|i| 0.2 * ((i as f32 * 0.05).sin()))
            .collect();
        audio.extend_from_slice(&speech);

        let prepared = prepare_audio(&audio);
        assert_eq!(prepared.len(), MIN_SPEECH_SAMPLES);
        assert_eq!(&prepared[..speech_len], &speech[..]);
        assert_eq!(&prepared[speech_len..speech_len * 2], &speech[..]);
    }

    #[test]
    fn prepare_audio_caps_long_clips_at_four_seconds_and_returns_empty_for_silence() {
        let silent = vec![0.001f32; TARGET_RATE as usize * 2];
        assert!(prepare_audio(&silent).is_empty());

        let long_speech = vec![0.1f32; TARGET_RATE as usize * 6];
        assert_eq!(prepare_audio(&long_speech).len(), MAX_SPEECH_SAMPLES);
    }

    #[test]
    fn ensure_model_downloads_verifies_and_caches() {
        use std::io::BufRead;
        use std::net::TcpListener;

        let body = b"fake-silero-onnx-bytes".to_vec();
        let expected_sha = hex::encode(Sha256::digest(&body));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = body.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    served.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&served);
            }
        });

        let dir = std::env::temp_dir().join(format!("dkt-slid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let url = format!("http://{addr}/model.onnx");

        // Bad hash fails and cleans up .tmp.
        let err = ensure_model_in(&dir, &url, body.len() as u64, &"0".repeat(64));
        assert!(err.is_err());
        assert!(!dir.join(MODEL_FILENAME).exists());
        assert!(!dir.join(MODEL_FILENAME).with_extension("onnx.tmp").exists());

        // Matching hash installs atomically.
        let installed = ensure_model_in(&dir, &url, body.len() as u64, &expected_sha).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), body);

        // Cached file is reused without hitting the network.
        let cached = ensure_model_in(
            &dir,
            "http://127.0.0.1:1/unreachable",
            body.len() as u64,
            &expected_sha,
        )
        .unwrap();
        assert_eq!(cached, installed);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires local Silero 95 ONNX model and eval-own WAV clips"]
    fn real_silero_model_identifies_english_and_croatian_clips() {
        let model_path = std::env::var_os("DIKTAFON_SLID_MODEL")
            .map(PathBuf::from)
            .unwrap_or_else(|| diktafon_protocol::models_dir().join(MODEL_FILENAME));
        let mut slid = LanguageIdentifier::load(&model_path).unwrap();
        let langs = configured(&["en", "hr"]);

        let data_dir = diktafon_protocol::data_dir();
        let mut total = 0usize;
        let mut correct = 0usize;
        for (dir_name, expected) in [("eval-own", "en"), ("eval-own-hr", "hr")] {
            let dir = data_dir.join(dir_name);
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wav"))
                .collect();
            paths.sort();
            for path in paths {
                let samples = crate::recordings::samples(&path).unwrap();
                let detected = slid
                    .score_languages(&samples, &langs)
                    .map_or_else(|| "en".to_string(), |scores| scores.best().to_string());
                let ok = detected == expected;
                eprintln!(
                    "{}: expected={expected} detected={detected} ({:.2}s)",
                    path.display(),
                    samples.len() as f32 / TARGET_RATE as f32
                );
                total += 1;
                if ok {
                    correct += 1;
                }
            }
        }
        assert!(total > 0, "no eval clips found");
        assert!(
            correct * 10 >= total * 9,
            "accuracy too low: {correct}/{total}"
        );
    }
}
