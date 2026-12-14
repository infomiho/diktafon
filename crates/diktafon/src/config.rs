//! Every user-tunable setting in one place. Still compile-time constants; a
//! config file can replace this later without touching the consumers.

use diktafon_protocol::{
    CROATIAN_POLISHING_MODEL, CROATIAN_TRANSCRIPTION_MODEL, DEFAULT_APPLE_PROMPT,
    DEFAULT_POLISHING_MODEL, DEFAULT_TRANSCRIPTION_MODEL, ModelSelection, SessionConfig,
};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use std::sync::LazyLock;

const CROATIAN: &str = "hr";
pub const AUTO_LANGUAGE: &str = "auto";
pub const NO_POLISHING_MODEL: &str = "";

/// Display names for every ISO 639-1 code a transcription model may list,
/// in picker order.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("ar", "Arabic"),
    ("zh", "Chinese"),
    ("hr", "Croatian"),
    ("nl", "Dutch"),
    ("fr", "French"),
    ("de", "German"),
    ("el", "Greek"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("es", "Spanish"),
    ("vi", "Vietnamese"),
];

pub fn language_name(code: &str) -> &str {
    LANGUAGES
        .iter()
        .find(|(known, _)| *known == code)
        .map_or(code, |(_, name)| name)
}

pub fn model_short_name(id: &str) -> String {
    match id {
        "cohere-transcribe-2-nano-q5-k-m" => "Cohere Nano".into(),
        "canary-1b-flash-q5-k-m" => "Canary 1B Flash".into(),
        "canary-1b-v2-q5-k-m" => "Canary 1B v2".into(),
        "diktafon-dictate-hr-1-q5-k-m" => "Dictate HR 1".into(),
        "s1-mini-q4-k-m" => "S1-mini".into(),
        "apple-intelligence" => "Apple Intelligence".into(),
        "diktafon-polisher-hr-1-q5-k-m" => "Polisher HR 1".into(),
        "" | "none" => "No polishing".into(),
        other => catalog()
            .models
            .iter()
            .find(|model| model.id == other)
            .map(|model| model.name.clone())
            .unwrap_or_else(|| other.to_string()),
    }
}

pub fn model_size_description(model: &CatalogModel) -> String {
    if model.files.is_empty() {
        return "Built into macOS. No download.".to_string();
    }
    format!("Size: {}", format_size(model.size_bytes()))
}

pub fn format_size(bytes: u64) -> String {
    let gb = bytes as f64 / 1_000_000_000.0;
    if gb >= 1.0 {
        format!("{gb:.2} GB")
    } else {
        format!("{} MB", (gb * 1_000.0).round() as u64)
    }
}

/// Per-language model pairing. Empty `polishing_model` means polishing is off
/// or unavailable for this language.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LanguageProfile {
    pub language: String,
    pub transcription_model: String,
    #[serde(default)]
    pub polishing_model: String,
}

impl LanguageProfile {
    pub fn default_for(lang: &str) -> Self {
        if lang == CROATIAN {
            return Self {
                language: CROATIAN.into(),
                transcription_model: CROATIAN_TRANSCRIPTION_MODEL.into(),
                polishing_model: CROATIAN_POLISHING_MODEL.into(),
            };
        }
        if lang == "en" {
            return Self {
                language: "en".into(),
                transcription_model: DEFAULT_TRANSCRIPTION_MODEL.into(),
                polishing_model: DEFAULT_POLISHING_MODEL.into(),
            };
        }
        let models = transcription_models_for(lang);
        let transcription_model = models
            .iter()
            .find(|model| model.id == DEFAULT_TRANSCRIPTION_MODEL)
            .or_else(|| models.first())
            .map(|model| model.id.clone())
            .unwrap_or_else(|| DEFAULT_TRANSCRIPTION_MODEL.into());
        Self {
            language: lang.to_string(),
            transcription_model,
            polishing_model: NO_POLISHING_MODEL.into(),
        }
    }

    pub fn polishing_enabled(&self) -> bool {
        !self.polishing_model.is_empty() && self.polishing_model != "none"
    }

    /// The models this profile needs on disk before it can dictate.
    pub fn selection(&self) -> ModelSelection {
        let polishing = if self.polishing_enabled() {
            self.polishing_model.clone()
        } else {
            NO_POLISHING_MODEL.into()
        };
        ModelSelection {
            transcription: self.transcription_model.clone(),
            polishing,
        }
    }

    pub fn summary_line(&self, apple_available: bool) -> String {
        let asr = model_short_name(&self.transcription_model);
        let has_polisher = !polishing_models_for(&self.language, apple_available).is_empty();
        if !has_polisher || !self.polishing_enabled() {
            format!("{asr} · No polishing")
        } else {
            format!("{asr} + {}", model_short_name(&self.polishing_model))
        }
    }
}

fn default_auto_detect() -> bool {
    true
}

const TEMPLATE_DEFAULT_APPLE_PROMPT: &str = "Touch up the raw transcript slightly so it looks a bit more like written communication.\n\nReturn only the cleaned transcript.\n\nTranscript:\n${output}";

pub struct Config {
    /// Push-to-talk hotkey.
    pub hotkey_modifiers: Modifiers,
    pub hotkey_code: Code,
    /// ISO 639-1 language hint for the ASR model.
    pub language: &'static str,
    /// S1-mini control line selecting styling, structure, and context.
    pub control_line: &'static str,
    /// Silero speech probability threshold.
    pub speech_threshold: f32,
    /// Consecutive speech frames (30ms each) before speech onset.
    pub onset_frames: usize,
    /// Pre-onset audio kept, in frames.
    pub prefill_frames: usize,
    /// Non-speech frames before a speech segment is declared over.
    pub hangover_frames: usize,
    /// Speech segments shorter than this are merged with the next one. Each
    /// chunk is a whole ASR roundtrip, and a sliver cut out of the middle of
    /// a phrase can send the decoder into a loop: 1.7s of "on the ... and"
    /// decoded as "and" 281 times.
    pub min_chunk_secs: f32,
    /// Speech chunks are held back and sent as one piece until the next would
    /// take the piece past this length. Each chunk is transcribed on its own
    /// and ends as a finished sentence, so a cut at a mid-sentence pause
    /// leaves "do četvrtka, ne. Petka" for the polisher; whole dictations
    /// measured 1.1 points of WER better. Canary is trained on inputs up to
    /// about 40 s, so longer dictations are cut at the pauses that keep pieces
    /// under this. Speech without a pause long enough to end a VAD segment is
    /// cut at its quietest point before reaching this length.
    pub max_piece_secs: f32,
}

/// Handy's tuned Silero values; language and control line match the daemon's
/// own defaults.
pub const CONFIG: Config = Config {
    hotkey_modifiers: Modifiers::ALT,
    hotkey_code: Code::Space,
    language: "en",
    control_line: "[Styling: semi-formal] [Structure: prose] [Context: general]",
    speech_threshold: 0.3,
    onset_frames: 2,
    prefill_frames: 15,
    hangover_frames: 15,
    min_chunk_secs: 3.0,
    max_piece_secs: 40.0,
};

impl Config {
    pub fn hotkey(&self) -> HotKey {
        HotKey::new(Some(self.hotkey_modifiers), self.hotkey_code)
    }
}

/// `None` unless the string is a valid chord with at least one modifier: a
/// bare key would fire on normal typing.
pub fn parse_hotkey(s: &str) -> Option<HotKey> {
    let hotkey = HotKey::try_from(s).ok()?;
    if hotkey.mods.is_empty() {
        return None;
    }
    Some(hotkey)
}

/// In hold-or-press mode, a key that comes back up sooner than this was a
/// press rather than a hold.
pub const HOLD_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(300);

/// How the hotkey starts and stops a dictation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HotkeyBehavior {
    /// Both: a hold pastes on release, and a press shorter than
    /// [`HOLD_THRESHOLD`] keeps recording until the next press.
    #[default]
    #[serde(rename = "hold_or_press")]
    HoldOrPress,
    /// Hold the chord while speaking; releasing it pastes.
    Hold,
    /// Press once to start, press again to paste; releases are ignored.
    Toggle,
}

/// The user-editable subset, persisted as `config.json` in the data dir and
/// edited live from the settings window; the compile-time [`CONFIG`] provides
/// the defaults.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SessionSettings {
    pub language: String,
    pub control_line: String,
    pub apple_prompt: String,
    /// Seconds of daemon idleness before the models are unloaded; passed as
    /// DIKTAFOND_IDLE_SECS when the client spawns the daemon.
    pub idle_unload_secs: u64,
    /// Audible cues: mic live, cancel, error.
    pub sound_cues: bool,
    /// Mute the system's playback while the microphone is live, so music
    /// or call audio does not fight the dictation; restored on session end.
    pub mute_while_recording: bool,
    /// Keep the newest dictations as local WAV audio so a poor transcription
    /// can be heard again, re-transcribed, or used as tuning data. On by
    /// default; clips live under `recordings/` in the data dir.
    pub retain_recordings: bool,
    /// Dictation chord in global-hotkey syntax, e.g. "alt+space".
    pub hotkey: String,
    pub hotkey_behavior: HotkeyBehavior,
    /// Chord that moves a dictation in flight to the next configured
    /// language, in global-hotkey syntax. Registered only while recording
    /// with two or more languages, so it never shadows the key otherwise.
    pub switch_language_hotkey: String,
    /// Name of the microphone to record from; empty follows the system
    /// default input. A named device that is not connected falls back to
    /// the default until it returns.
    pub input_device: String,
    pub transcription_model: String,
    pub polishing_model: String,
    /// Set once the onboarding window has been seen, so it never returns.
    /// Absent in configs written before onboarding existed, which is what
    /// lets an existing install with broken permissions still get it once.
    pub onboarded: bool,
    /// Configured language profiles. Empty on load from a legacy config,
    /// which [`Self::normalize`] migrates from the legacy scalar fields.
    #[serde(default = "Vec::new")]
    pub languages: Vec<LanguageProfile>,
    /// Active language code, or `"auto"` when `auto_detect` is enabled and
    /// two or more languages are configured.
    #[serde(default)]
    pub active_language: String,
    /// Automatically detect the spoken language when 2+ languages exist.
    #[serde(default = "default_auto_detect")]
    pub auto_detect: bool,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            language: CONFIG.language.into(),
            control_line: CONFIG.control_line.into(),
            apple_prompt: DEFAULT_APPLE_PROMPT.into(),
            idle_unload_secs: 300,
            sound_cues: true,
            mute_while_recording: false,
            retain_recordings: true,
            hotkey: "alt+space".into(),
            hotkey_behavior: HotkeyBehavior::HoldOrPress,
            switch_language_hotkey: "alt+tab".into(),
            input_device: String::new(),
            transcription_model: DEFAULT_TRANSCRIPTION_MODEL.into(),
            polishing_model: DEFAULT_POLISHING_MODEL.into(),
            onboarded: false,
            languages: vec![LanguageProfile::default_for(CONFIG.language)],
            active_language: CONFIG.language.into(),
            auto_detect: true,
        }
    }
}

#[derive(serde::Deserialize)]
pub struct ModelCatalog {
    pub models: Vec<CatalogModel>,
}

#[derive(serde::Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub category: String,
    pub name: String,
    #[serde(default)]
    pub languages: Vec<String>,
    pub files: Vec<CatalogFile>,
}

#[derive(serde::Deserialize)]
pub struct CatalogFile {
    /// Path relative to the models dir.
    pub path: String,
    pub size: u64,
}

impl CatalogModel {
    pub fn size_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }

    pub fn is_downloaded(&self, models_dir: &std::path::Path) -> bool {
        self.files
            .iter()
            .all(|file| models_dir.join(&file.path).exists())
    }
}

static CATALOG: LazyLock<ModelCatalog> = LazyLock::new(|| {
    serde_json::from_str(diktafon_protocol::MODEL_CATALOG_JSON)
        .expect("bundled model catalog must parse")
});

pub fn catalog() -> &'static ModelCatalog {
    &CATALOG
}

/// The catalog models a selection names, transcription first. An empty or
/// unknown id contributes nothing.
pub fn selection_models(selection: &ModelSelection) -> Vec<&'static CatalogModel> {
    [&selection.transcription, &selection.polishing]
        .into_iter()
        .filter_map(|id| catalog().models.iter().find(|model| &model.id == id))
        .collect()
}

/// Whether every file of the selection is in `models_dir`, so a daemon
/// asked for it can load without fetching anything.
pub fn selection_downloaded(models_dir: &std::path::Path, selection: &ModelSelection) -> bool {
    selection_models(selection)
        .iter()
        .all(|model| model.is_downloaded(models_dir))
}

/// Catalog transcription models that support `lang`.
pub fn transcription_models_for(lang: &str) -> Vec<&'static CatalogModel> {
    catalog()
        .models
        .iter()
        .filter(|model| {
            model.category == "transcription" && model.languages.iter().any(|code| code == lang)
        })
        .collect()
}

/// Catalog polishing models that support `lang`, excluding Apple Intelligence
/// when it is unavailable on this Mac.
pub fn polishing_models_for(lang: &str, apple_available: bool) -> Vec<&'static CatalogModel> {
    catalog()
        .models
        .iter()
        .filter(|model| {
            model.category == "polishing"
                && (model.id != "apple-intelligence" || apple_available)
                && model.languages.iter().any(|code| code == lang)
        })
        .collect()
}

/// Language codes the transcription model's catalog entry lists; empty for
/// an unknown model.
pub fn transcription_languages(model_id: &str) -> Vec<String> {
    catalog()
        .models
        .iter()
        .find(|model| model.id == model_id && model.category == "transcription")
        .map(|model| model.languages.clone())
        .unwrap_or_default()
}

/// The language to keep for a model supporting `supported`: the current one
/// when the model has it, else English, else the model's first language.
pub fn language_for_model(current: &str, supported: &[String]) -> String {
    let is_supported = |code: &str| supported.iter().any(|language| language == code);
    if is_supported(current) {
        return current.to_string();
    }
    if is_supported("en") {
        return "en".to_string();
    }
    supported
        .first()
        .cloned()
        .unwrap_or_else(|| "en".to_string())
}

fn settings_path() -> std::path::PathBuf {
    diktafon_protocol::data_dir().join("config.json")
}

impl SessionSettings {
    /// The microphone to prefer, or `None` for the system default.
    pub fn preferred_input(&self) -> Option<&str> {
        let name = self.input_device.trim();
        (!name.is_empty()).then_some(name)
    }

    /// [`Self::read`] with profiles migrated and normalized against the model
    /// catalog, so an unsupported language or invalid model never reaches the
    /// daemon.
    pub fn load() -> Self {
        let mut settings = Self::read();
        settings.normalize(None);
        settings
    }

    /// Missing or unparseable file falls back to the defaults. A hotkey
    /// string that does not parse is reset in place so every surface (keycaps,
    /// startup line) shows the chord that is actually registered.
    pub fn read() -> Self {
        let mut settings = std::fs::read_to_string(settings_path())
            .ok()
            .and_then(|raw| Self::parse(&raw))
            .unwrap_or_default();
        if parse_hotkey(&settings.hotkey).is_none() {
            settings.hotkey = Self::default().hotkey;
        }
        if parse_hotkey(&settings.switch_language_hotkey).is_none() {
            settings.switch_language_hotkey = Self::default().switch_language_hotkey;
        }
        if settings.apple_prompt == TEMPLATE_DEFAULT_APPLE_PROMPT {
            settings.apple_prompt = DEFAULT_APPLE_PROMPT.into();
        }
        settings
    }

    /// A config written before hold-or-press existed keeps the hold behavior
    /// it was running with; only an install without a config gets the new
    /// default.
    fn parse(raw: &str) -> Option<Self> {
        let stored: serde_json::Value = serde_json::from_str(raw).ok()?;
        let predates_hotkey_behavior = stored.get("hotkey_behavior").is_none();
        let mut settings: Self = serde_json::from_value(stored).ok()?;
        if predates_hotkey_behavior {
            settings.hotkey_behavior = HotkeyBehavior::Hold;
        }
        Some(settings)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = settings_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    /// The push-to-talk chord; an unparseable or modifier-less string falls
    /// back to the compile-time default.
    pub fn hotkey(&self) -> HotKey {
        parse_hotkey(&self.hotkey).unwrap_or_else(|| CONFIG.hotkey())
    }

    /// The language-switch chord, falling back to the default when the
    /// stored one does not parse.
    pub fn switch_language_hotkey(&self) -> HotKey {
        parse_hotkey(&self.switch_language_hotkey)
            .or_else(|| parse_hotkey(&Self::default().switch_language_hotkey))
            .expect("the default switch chord parses")
    }

    /// The language after `current` in profile order, wrapping around.
    /// `None` with fewer than two languages; an unknown `current` starts
    /// the cycle at the first one.
    pub fn next_language(&self, current: &str) -> Option<String> {
        if self.languages.len() < 2 {
            return None;
        }
        let next = self
            .languages
            .iter()
            .position(|profile| profile.language == current)
            .map_or(0, |ix| (ix + 1) % self.languages.len());
        Some(self.languages[next].language.clone())
    }

    /// The profile currently used for dictation. When `active_language` is
    /// `"auto"`, resolves to the last-used configured profile (or the first
    /// one) until mid-speech detection overrides it.
    pub fn active_profile(&self) -> LanguageProfile {
        if self.languages.is_empty() {
            return LanguageProfile {
                language: self.language.clone(),
                transcription_model: self.transcription_model.clone(),
                polishing_model: self.polishing_model.clone(),
            };
        }
        if self.active_language != AUTO_LANGUAGE
            && let Some(profile) = self
                .languages
                .iter()
                .find(|profile| profile.language == self.active_language)
        {
            return profile.clone();
        }
        self.languages
            .iter()
            .find(|profile| profile.language == self.language)
            .or_else(|| self.languages.first())
            .cloned()
            .unwrap_or_else(|| LanguageProfile::default_for(CONFIG.language))
    }

    /// The configured profile for `lang`, if it is one of the languages.
    pub fn profile(&self, lang: &str) -> Option<&LanguageProfile> {
        self.languages
            .iter()
            .find(|profile| profile.language == lang)
    }

    pub fn session(&self) -> SessionConfig {
        self.session_for(&self.active_profile())
    }

    /// Session settings for dictating in `profile`'s language.
    pub fn session_for(&self, profile: &LanguageProfile) -> SessionConfig {
        SessionConfig {
            language: profile.language.clone(),
            control_line: self.control_line.clone(),
            apple_prompt: self.apple_prompt.clone(),
            recording: String::new(),
            no_history: false,
        }
    }

    pub fn models(&self) -> ModelSelection {
        Self::models_for(self.active_profile())
    }

    /// The models `profile` dictates with, each falling back to its
    /// language's default when the catalog does not know it.
    pub fn models_for(profile: LanguageProfile) -> ModelSelection {
        let catalog = catalog();
        let valid = |id: &str, category: &str| {
            catalog
                .models
                .iter()
                .any(|model| model.id == id && model.category == category)
        };
        let transcription = if valid(&profile.transcription_model, "transcription") {
            profile.transcription_model.clone()
        } else {
            LanguageProfile::default_for(&profile.language).transcription_model
        };
        let polishing = if !profile.polishing_enabled() {
            NO_POLISHING_MODEL.into()
        } else if valid(&profile.polishing_model, "polishing") {
            profile.polishing_model
        } else {
            LanguageProfile::default_for(&profile.language).polishing_model
        };
        ModelSelection {
            transcription,
            polishing,
        }
    }

    /// Migrates legacy single-language configs into `languages`, validates
    /// each profile against the catalog, normalizes `active_language`, and
    /// syncs the legacy scalar fields to the active profile.
    pub fn normalize(&mut self, apple_available: Option<bool>) {
        if self.languages.is_empty() {
            let mut legacy = LanguageProfile {
                language: self.language.clone(),
                transcription_model: self.transcription_model.clone(),
                polishing_model: self.polishing_model.clone(),
            };
            let supported = transcription_languages(&legacy.transcription_model);
            if !supported.is_empty() {
                legacy.language = language_for_model(&legacy.language, &supported);
            }
            self.languages.push(legacy);
        }

        let check_apple = apple_available.unwrap_or(true);
        let mut seen = std::collections::HashSet::new();
        let mut normalized = Vec::with_capacity(self.languages.len());
        for mut profile in std::mem::take(&mut self.languages) {
            if !seen.insert(profile.language.clone()) {
                continue;
            }
            let asr_models = transcription_models_for(&profile.language);
            if asr_models.is_empty() {
                continue;
            }
            if !asr_models
                .iter()
                .any(|model| model.id == profile.transcription_model)
            {
                profile.transcription_model =
                    LanguageProfile::default_for(&profile.language).transcription_model;
            }
            let polishers = polishing_models_for(&profile.language, check_apple);
            if !profile.polishing_enabled() || polishers.is_empty() {
                profile.polishing_model = NO_POLISHING_MODEL.into();
            } else if !polishers
                .iter()
                .any(|model| model.id == profile.polishing_model)
            {
                let fallback = LanguageProfile::default_for(&profile.language).polishing_model;
                profile.polishing_model = if polishers.iter().any(|model| model.id == fallback) {
                    fallback
                } else {
                    polishers[0].id.clone()
                };
            }
            normalized.push(profile);
        }
        if normalized.is_empty() {
            normalized.push(LanguageProfile::default_for(CONFIG.language));
        }
        self.languages = normalized;
        self.normalize_active_language();
        self.sync_active_fields();
    }

    fn normalize_active_language(&mut self) {
        if self.languages.len() <= 1 {
            self.active_language = self
                .languages
                .first()
                .map(|p| p.language.clone())
                .unwrap_or_else(|| CONFIG.language.into());
            return;
        }
        if self.active_language == AUTO_LANGUAGE {
            if !self.auto_detect {
                self.active_language = self.languages[0].language.clone();
            }
            return;
        }
        let known = self
            .languages
            .iter()
            .any(|profile| profile.language == self.active_language);
        if !known {
            self.active_language = if self.auto_detect {
                AUTO_LANGUAGE.into()
            } else {
                self.languages[0].language.clone()
            };
        }
    }

    /// Keeps legacy scalar fields aligned with the active profile.
    pub fn sync_active_fields(&mut self) {
        let active = self.active_profile();
        self.language = active.language;
        self.transcription_model = active.transcription_model;
        self.polishing_model = active.polishing_model;
    }

    /// Adds a language with smart defaults. Returns `false` if already present.
    pub fn add_language(&mut self, lang: &str) -> bool {
        if self.languages.iter().any(|p| p.language == lang) {
            return false;
        }
        let was_single = self.languages.len() == 1;
        self.languages.push(LanguageProfile::default_for(lang));
        if was_single && self.auto_detect {
            self.active_language = AUTO_LANGUAGE.into();
        }
        self.normalize_active_language();
        self.sync_active_fields();
        true
    }

    /// Removes a configured language. Never removes the last remaining one.
    pub fn remove_language(&mut self, lang: &str) -> bool {
        if self.languages.len() <= 1 {
            return false;
        }
        let before = self.languages.len();
        self.languages.retain(|p| p.language != lang);
        if self.languages.len() == before {
            return false;
        }
        self.normalize_active_language();
        self.sync_active_fields();
        true
    }

    /// Swaps the sole language in place with smart defaults.
    pub fn swap_single_language(&mut self, lang: &str) {
        self.languages = vec![LanguageProfile::default_for(lang)];
        self.active_language = lang.to_string();
        self.sync_active_fields();
    }

    /// Switches the active language (or `"auto"` when auto-detect is enabled
    /// with 2+ languages).
    pub fn set_active_language(&mut self, target: &str) {
        if target == AUTO_LANGUAGE && self.languages.len() >= 2 && self.auto_detect {
            self.active_language = AUTO_LANGUAGE.into();
        } else if self.languages.iter().any(|p| p.language == target) {
            self.active_language = target.to_string();
        }
        self.sync_active_fields();
    }

    /// Toggles automatic language detection and keeps `active_language` valid.
    pub fn set_auto_detect(&mut self, enabled: bool) {
        self.auto_detect = enabled;
        if enabled && self.languages.len() >= 2 {
            self.active_language = AUTO_LANGUAGE.into();
        } else if !enabled && self.active_language == AUTO_LANGUAGE {
            self.active_language = self
                .languages
                .first()
                .map(|p| p.language.clone())
                .unwrap_or_else(|| CONFIG.language.into());
        }
        self.sync_active_fields();
    }

    /// True when spoken language detection should run for dictations.
    pub fn is_auto_detect_active(&self) -> bool {
        self.languages.len() >= 2 && self.auto_detect && self.active_language == AUTO_LANGUAGE
    }

    /// Updates the last-used language and model pair to the detected profile
    /// while keeping `active_language` in auto mode. Returns `true` if the
    /// active pair changed.
    pub fn record_detected_language(&mut self, lang: &str) -> bool {
        if !self.is_auto_detect_active() {
            return false;
        }
        let Some(profile) = self
            .languages
            .iter()
            .find(|profile| profile.language == lang)
            .cloned()
        else {
            return false;
        };
        let changed = self.language != profile.language
            || self.transcription_model != profile.transcription_model
            || self.polishing_model != profile.polishing_model;
        self.language = profile.language;
        self.transcription_model = profile.transcription_model;
        self.polishing_model = profile.polishing_model;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_is_downloaded_once_every_file_is_on_disk() {
        let models_dir = std::env::temp_dir().join(format!("dkt-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&models_dir);
        let selection = LanguageProfile::default_for("en").selection();
        assert_eq!(selection, ModelSelection::default());
        assert!(!selection_downloaded(&models_dir, &selection));

        for file in selection_models(&selection).iter().flat_map(|m| &m.files) {
            let path = models_dir.join(&file.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
        }
        assert!(selection_downloaded(&models_dir, &selection));
        std::fs::remove_dir_all(&models_dir).unwrap();
    }

    #[test]
    fn a_profile_without_polishing_selects_only_its_transcription_model() {
        let selection = LanguageProfile::default_for("de").selection();
        assert_eq!(selection.polishing, NO_POLISHING_MODEL);
        assert_eq!(selection_models(&selection).len(), 1);
    }

    #[test]
    fn smart_defaults_pick_expected_models_for_en_hr_and_de() {
        let en = LanguageProfile::default_for("en");
        assert_eq!(en.language, "en");
        assert_eq!(en.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(en.polishing_model, DEFAULT_POLISHING_MODEL);
        assert_eq!(en.summary_line(true), "Cohere Nano + S1-mini");

        let hr = LanguageProfile::default_for("hr");
        assert_eq!(hr.language, "hr");
        assert_eq!(hr.transcription_model, CROATIAN_TRANSCRIPTION_MODEL);
        assert_eq!(hr.polishing_model, CROATIAN_POLISHING_MODEL);
        assert_eq!(hr.summary_line(true), "Dictate HR 1 + Polisher HR 1");

        let de = LanguageProfile::default_for("de");
        assert_eq!(de.language, "de");
        assert_eq!(de.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(de.polishing_model, NO_POLISHING_MODEL);
        assert!(!de.polishing_enabled());
        assert_eq!(de.summary_line(true), "Cohere Nano · No polishing");
    }

    #[test]
    fn catalog_filtering_matches_language_support_and_apple_availability() {
        let hr_asr: Vec<&str> = transcription_models_for("hr")
            .into_iter()
            .map(|m| m.id.as_str())
            .collect();
        assert!(hr_asr.contains(&CROATIAN_TRANSCRIPTION_MODEL));
        assert!(hr_asr.contains(&"canary-1b-v2-q5-k-m"));
        assert!(!hr_asr.contains(&DEFAULT_TRANSCRIPTION_MODEL));

        let en_pol_with_apple: Vec<&str> = polishing_models_for("en", true)
            .into_iter()
            .map(|m| m.id.as_str())
            .collect();
        assert!(en_pol_with_apple.contains(&DEFAULT_POLISHING_MODEL));
        assert!(en_pol_with_apple.contains(&"apple-intelligence"));

        let en_pol_no_apple: Vec<&str> = polishing_models_for("en", false)
            .into_iter()
            .map(|m| m.id.as_str())
            .collect();
        assert!(en_pol_no_apple.contains(&DEFAULT_POLISHING_MODEL));
        assert!(!en_pol_no_apple.contains(&"apple-intelligence"));

        assert!(polishing_models_for("de", true).is_empty());
    }

    #[test]
    fn legacy_config_migrates_into_single_language_profile() {
        let mut settings: SessionSettings = serde_json::from_str(
            r#"{
                "language": "hr",
                "transcription_model": "diktafon-dictate-hr-1-q5-k-m",
                "polishing_model": "diktafon-polisher-hr-1-q5-k-m"
            }"#,
        )
        .unwrap();
        assert!(settings.languages.is_empty());
        settings.normalize(Some(true));
        assert_eq!(settings.languages.len(), 1);
        assert_eq!(settings.languages[0].language, "hr");
        assert_eq!(
            settings.languages[0].transcription_model,
            CROATIAN_TRANSCRIPTION_MODEL
        );
        assert_eq!(
            settings.languages[0].polishing_model,
            CROATIAN_POLISHING_MODEL
        );
        assert_eq!(settings.active_language, "hr");
        assert_eq!(settings.session().language, "hr");
        assert_eq!(
            settings.models(),
            ModelSelection {
                transcription: CROATIAN_TRANSCRIPTION_MODEL.into(),
                polishing: CROATIAN_POLISHING_MODEL.into(),
            }
        );
    }

    #[test]
    fn legacy_german_config_clears_unsupported_polisher() {
        let mut settings = SessionSettings::parse(
            r#"{"language":"de","control_line":"custom","idle_unload_secs":60,"sound_cues":false,"hotkey":"alt+d"}"#,
        )
        .unwrap();
        settings.normalize(Some(true));
        assert_eq!(settings.languages.len(), 1);
        assert_eq!(settings.languages[0].language, "de");
        assert_eq!(
            settings.languages[0].transcription_model,
            DEFAULT_TRANSCRIPTION_MODEL
        );
        assert_eq!(settings.languages[0].polishing_model, NO_POLISHING_MODEL);
        assert_eq!(settings.polishing_model, NO_POLISHING_MODEL);
        assert_eq!(settings.models().polishing, NO_POLISHING_MODEL);
        assert_eq!(settings.apple_prompt, DEFAULT_APPLE_PROMPT);
        assert_eq!(settings.hotkey_behavior, HotkeyBehavior::Hold);
        assert_eq!(settings.preferred_input(), None);
    }

    #[test]
    fn adding_and_removing_languages_updates_active_language_and_models() {
        let mut settings = SessionSettings::default();
        assert_eq!(settings.languages.len(), 1);
        assert_eq!(settings.active_language, "en");

        assert!(!settings.add_language("en"));
        assert!(settings.add_language("hr"));
        assert_eq!(settings.languages.len(), 2);
        assert_eq!(settings.active_language, AUTO_LANGUAGE);
        // Auto resolves cleanly to the last-used/first configured profile.
        assert_eq!(settings.session().language, "en");

        settings.set_active_language("hr");
        assert_eq!(settings.active_language, "hr");
        assert_eq!(settings.session().language, "hr");
        assert_eq!(
            settings.models().transcription,
            CROATIAN_TRANSCRIPTION_MODEL
        );
        assert_eq!(settings.models().polishing, CROATIAN_POLISHING_MODEL);

        settings.set_active_language(AUTO_LANGUAGE);
        assert_eq!(settings.active_language, AUTO_LANGUAGE);
        // Keeps last-used profile while in auto until Slice 3 audio detection.
        assert_eq!(settings.session().language, "hr");

        assert!(settings.remove_language("hr"));
        assert_eq!(settings.languages.len(), 1);
        assert_eq!(settings.active_language, "en");
        assert_eq!(settings.session().language, "en");

        // Cannot remove the last language.
        assert!(!settings.remove_language("en"));
        assert_eq!(settings.languages.len(), 1);
    }

    #[test]
    fn toggling_auto_detect_switches_active_language_cleanly() {
        let mut settings = SessionSettings::default();
        settings.add_language("hr");
        assert_eq!(settings.active_language, AUTO_LANGUAGE);

        settings.set_auto_detect(false);
        assert!(!settings.auto_detect);
        assert_eq!(settings.active_language, "en");

        settings.set_auto_detect(true);
        assert!(settings.auto_detect);
        assert_eq!(settings.active_language, AUTO_LANGUAGE);
    }

    #[test]
    fn unavailable_apple_intelligence_falls_back_during_normalize() {
        let mut settings = SessionSettings::default();
        settings.languages[0].polishing_model = "apple-intelligence".into();
        settings.normalize(Some(false));
        assert_eq!(
            settings.languages[0].polishing_model,
            DEFAULT_POLISHING_MODEL
        );
        assert_eq!(settings.polishing_model, DEFAULT_POLISHING_MODEL);
    }

    #[test]
    fn explicitly_off_polishing_stays_off_through_normalize() {
        let mut settings = SessionSettings::default();
        settings.languages[0].polishing_model = NO_POLISHING_MODEL.into();
        settings.normalize(Some(true));
        assert_eq!(settings.languages[0].polishing_model, NO_POLISHING_MODEL);
        assert_eq!(settings.models().polishing, NO_POLISHING_MODEL);
    }

    #[test]
    fn hotkey_strings_parse_and_bare_keys_are_rejected() {
        assert_eq!(
            parse_hotkey("alt+space").unwrap().id(),
            CONFIG.hotkey().id()
        );
        assert!(parse_hotkey("ctrl+shift+a").is_some());
        assert!(parse_hotkey("cmd+f5").is_some());
        assert!(parse_hotkey("space").is_none());
        assert!(parse_hotkey("alt+nonsense").is_none());
        assert!(parse_hotkey("").is_none());
    }

    #[test]
    fn settings_hotkey_falls_back_to_default() {
        let settings = SessionSettings {
            hotkey: "garbage".into(),
            ..Default::default()
        };
        assert_eq!(settings.hotkey().id(), CONFIG.hotkey().id());
    }

    #[test]
    fn the_switch_hotkey_defaults_to_option_tab_and_survives_garbage() {
        let default = SessionSettings::default();
        assert_eq!(
            default.switch_language_hotkey().id(),
            HotKey::new(Some(Modifiers::ALT), Code::Tab).id()
        );
        let garbled = SessionSettings {
            switch_language_hotkey: "tab".into(),
            ..Default::default()
        };
        assert_eq!(
            garbled.switch_language_hotkey().id(),
            default.switch_language_hotkey().id()
        );
        let old: SessionSettings = serde_json::from_str(r#"{"hotkey":"alt+space"}"#).unwrap();
        assert_eq!(old.switch_language_hotkey, "alt+tab");
    }

    #[test]
    fn the_next_language_cycles_in_profile_order() {
        let mut settings = SessionSettings::default();
        assert_eq!(settings.next_language("en"), None, "one language");
        settings.add_language("hr");
        assert_eq!(settings.next_language("en").as_deref(), Some("hr"));
        assert_eq!(settings.next_language("hr").as_deref(), Some("en"));
        settings.add_language("de");
        assert_eq!(settings.next_language("hr").as_deref(), Some("de"));
        assert_eq!(settings.next_language("de").as_deref(), Some("en"));
        assert_eq!(settings.next_language("fr").as_deref(), Some("en"));
    }

    #[test]
    fn mute_while_recording_is_opt_in() {
        assert!(!SessionSettings::default().mute_while_recording);
        let settings: SessionSettings =
            serde_json::from_str(r#"{"mute_while_recording":true}"#).unwrap();
        assert!(settings.mute_while_recording);
    }

    #[test]
    fn recordings_are_retained_by_default_and_can_be_opted_out() {
        assert!(SessionSettings::default().retain_recordings);
        let settings: SessionSettings =
            serde_json::from_str(r#"{"retain_recordings":false}"#).unwrap();
        assert!(!settings.retain_recordings);
        // A config written before retention existed keeps it on.
        let old: SessionSettings = serde_json::from_str(r#"{"sound_cues":false}"#).unwrap();
        assert!(old.retain_recordings);
    }

    #[test]
    fn unknown_or_wrong_category_models_fall_back_independently() {
        let settings = SessionSettings {
            languages: vec![LanguageProfile {
                language: "en".into(),
                transcription_model: "missing".into(),
                polishing_model: DEFAULT_TRANSCRIPTION_MODEL.into(),
            }],
            active_language: "en".into(),
            ..Default::default()
        };
        assert_eq!(settings.models(), ModelSelection::default());
    }

    #[test]
    fn a_blank_input_device_means_the_system_default() {
        let settings = SessionSettings {
            input_device: "  ".into(),
            ..Default::default()
        };
        assert_eq!(settings.preferred_input(), None);
        let settings = SessionSettings {
            input_device: "AirPods Pro".into(),
            ..Default::default()
        };
        assert_eq!(settings.preferred_input(), Some("AirPods Pro"));
    }

    #[test]
    fn hotkey_behavior_round_trips_as_a_lowercase_word() {
        let settings: SessionSettings =
            serde_json::from_str(r#"{"hotkey_behavior":"toggle"}"#).unwrap();
        assert_eq!(settings.hotkey_behavior, HotkeyBehavior::Toggle);
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains(r#""hotkey_behavior":"toggle""#));
    }

    #[test]
    fn hold_or_press_is_the_default_only_without_an_existing_config() {
        assert_eq!(
            SessionSettings::default().hotkey_behavior,
            HotkeyBehavior::HoldOrPress
        );
        let older_config = SessionSettings::parse(r#"{"hotkey":"alt+space"}"#).unwrap();
        assert_eq!(older_config.hotkey_behavior, HotkeyBehavior::Hold);
        let chosen = SessionSettings::parse(r#"{"hotkey_behavior":"hold_or_press"}"#).unwrap();
        assert_eq!(chosen.hotkey_behavior, HotkeyBehavior::HoldOrPress);
        assert!(
            serde_json::to_string(&chosen)
                .unwrap()
                .contains(r#""hotkey_behavior":"hold_or_press""#)
        );
    }

    #[test]
    fn an_explicitly_empty_apple_prompt_stays_empty() {
        let settings: SessionSettings = serde_json::from_str(r#"{"apple_prompt":""}"#).unwrap();
        assert!(settings.apple_prompt.is_empty());
    }

    fn codes(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| code.to_string()).collect()
    }

    #[test]
    fn a_supported_language_is_kept() {
        assert_eq!(language_for_model("de", &codes(&["en", "de"])), "de");
    }

    #[test]
    fn an_unsupported_language_resets_to_english() {
        assert_eq!(language_for_model("hr", &codes(&["de", "en"])), "en");
    }

    #[test]
    fn without_english_the_first_listed_language_is_chosen() {
        assert_eq!(language_for_model("hr", &codes(&["fr", "de"])), "fr");
    }

    #[test]
    fn an_empty_language_list_means_english() {
        assert_eq!(language_for_model("hr", &[]), "en");
    }

    #[test]
    fn normalizing_legacy_config_resets_a_language_the_model_lacks() {
        let mut settings: SessionSettings = serde_json::from_str(
            r#"{"language":"hr","transcription_model":"canary-1b-flash-q5-k-m"}"#,
        )
        .unwrap();
        settings.normalize(Some(true));
        assert_eq!(settings.language, "en");
        assert_eq!(settings.transcription_model, "canary-1b-flash-q5-k-m");
    }

    #[test]
    fn normalizing_legacy_config_keeps_a_language_the_model_supports() {
        let mut settings: SessionSettings = serde_json::from_str(
            r#"{"language":"hr","transcription_model":"canary-1b-v2-q5-k-m","polishing_model":"diktafon-polisher-hr-1-q5-k-m"}"#,
        )
        .unwrap();
        settings.normalize(Some(true));
        assert_eq!(settings.language, "hr");
        assert_eq!(settings.transcription_model, "canary-1b-v2-q5-k-m");
    }

    #[test]
    fn normalizing_an_unknown_model_falls_back_to_language_default() {
        let mut settings: SessionSettings =
            serde_json::from_str(r#"{"language":"hr","transcription_model":"missing"}"#).unwrap();
        settings.normalize(Some(true));
        assert_eq!(settings.language, "hr");
        assert_eq!(settings.transcription_model, CROATIAN_TRANSCRIPTION_MODEL);
    }

    #[test]
    fn auto_detect_state_and_detected_language_update_preserve_auto_mode() {
        let mut settings = SessionSettings::default();
        assert!(!settings.is_auto_detect_active());

        settings.add_language("hr");
        assert!(settings.is_auto_detect_active());

        assert!(settings.record_detected_language("hr"));
        assert!(!settings.record_detected_language("hr"));
        assert_eq!(settings.active_language, AUTO_LANGUAGE);
        assert_eq!(settings.language, "hr");
        assert_eq!(
            settings.models().transcription,
            CROATIAN_TRANSCRIPTION_MODEL
        );
        assert_eq!(settings.models().polishing, CROATIAN_POLISHING_MODEL);

        settings.set_active_language("en");
        assert!(!settings.is_auto_detect_active());
        assert!(!settings.record_detected_language("hr"));
        assert_eq!(settings.language, "en");
    }
}
