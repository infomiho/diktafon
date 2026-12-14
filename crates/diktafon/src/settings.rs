//! Settings window, opened from the menu bar: a sidebar of sections
//! (General / Models / History / Advanced) with a titled content pane,
//! built from gpui-component widgets. Edits persist to config.json; the
//! prompt and language apply to the next dictation, the idle-unload time
//! when the daemon restarts.

use crate::config::{
    HOLD_THRESHOLD, HotkeyBehavior, LANGUAGES, LanguageProfile, NO_POLISHING_MODEL,
    SessionSettings, format_size, language_name, model_short_name, model_size_description,
    polishing_models_for, selection_models, transcription_models_for,
};
use crate::control_line;
use crate::downloads::DownloadState;
use crate::icons::DiktafonIcon;
use crate::permissions;
use crate::statusbar::DaemonStatus;
use crate::updater::{self, UpdateCheck};
use crate::{autostart, statusbar, theme};
use chrono::{Datelike, Local, NaiveDate};
use diktafon_protocol::{HistoryEntry, ModelSelection};
use gpui::{
    Animation, AnimationExt, App, AppContext, Bounds, ClipboardItem, Context, Div, Entity,
    ParentElement, Render, SharedString, Stateful, TitlebarOptions, Window, WindowBounds,
    WindowHandle, WindowOptions, div, point, prelude::*, px, relative, rems, rgba, size,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::form::{Form, field, v_form};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::label::Label;
use gpui_component::list::ListItem;
use gpui_component::popover::Popover;
use gpui_component::searchable_list::SearchableVec;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::switch::Switch;
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, IndexPath, Root, Selectable, Sizable, StyledExt,
    h_flex, v_flex,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Dropdown rows for a model picker, with each row's id and help line at the
/// same index.
struct ModelOptions {
    ids: Vec<String>,
    labels: Vec<SharedString>,
    descriptions: Vec<String>,
}

fn transcription_options_for(lang: &str, current: &str) -> ModelOptions {
    let mut ids = Vec::new();
    let mut labels = Vec::new();
    let mut descriptions = Vec::new();
    for model in transcription_models_for(lang) {
        descriptions.push(model_size_description(model));
        labels.push(model.name.clone().into());
        ids.push(model.id.clone());
    }
    if !current.is_empty() && !ids.iter().any(|id| id == current) {
        ids.push(current.to_string());
        labels.push(format!("Unknown model ({current})").into());
        descriptions.push("This model is not available. Choose another model.".into());
    }
    ModelOptions {
        ids,
        labels,
        descriptions,
    }
}

fn polishing_options_for(lang: &str, current: &str, apple_available: bool) -> ModelOptions {
    let available = polishing_models_for(lang, apple_available);
    if available.is_empty() {
        return ModelOptions {
            ids: Vec::new(),
            labels: Vec::new(),
            descriptions: Vec::new(),
        };
    }
    let mut ids = Vec::new();
    let mut labels = Vec::new();
    let mut descriptions = Vec::new();
    for model in available {
        descriptions.push(model_size_description(model));
        labels.push(model.name.clone().into());
        ids.push(model.id.clone());
    }
    ids.push(NO_POLISHING_MODEL.into());
    labels.push("Off".into());
    descriptions.push("Pasted as transcribed.".into());
    if !current.is_empty()
        && current != "none"
        && !ids.iter().any(|id| id == current)
        && (current != "apple-intelligence" || apple_available)
    {
        ids.push(current.to_string());
        labels.push(format!("Unknown model ({current})").into());
        descriptions.push("This model is not available. Choose another model.".into());
    }
    ModelOptions {
        ids,
        labels,
        descriptions,
    }
}

/// The summary line of a language whose models are not on disk yet. Sizes
/// cover only what is left to download, never a model that is already here.
fn download_summary(
    models_dir: &std::path::Path,
    selection: &ModelSelection,
    state: DownloadState,
) -> String {
    match state {
        DownloadState::Failed => "Download failed. Check your connection.".to_string(),
        DownloadState::Waiting => {
            let missing = format_size(missing_bytes(models_dir, selection));
            format!("Waiting to download · {missing}")
        }
        DownloadState::Downloading {
            downloaded_bytes,
            total_bytes,
        } => {
            let percent = state.percent().unwrap_or(0);
            let downloaded = format_size(downloaded_bytes);
            let total = format_size(total_bytes);
            format!("Downloading {percent}% · {downloaded} of {total}")
        }
    }
}

/// Size of the selection's models that are not on disk.
fn missing_bytes(models_dir: &std::path::Path, selection: &ModelSelection) -> u64 {
    selection_models(selection)
        .iter()
        .filter(|model| !model.is_downloaded(models_dir))
        .map(|model| model.size_bytes())
        .sum()
}

/// The help line under a model picker while that model is not on disk, or
/// `None` once it is. A selection's missing models download in order, so the
/// first one still missing is the one in progress and the rest wait.
fn model_download_line(
    models_dir: &std::path::Path,
    selection: &ModelSelection,
    model_id: &str,
    state: DownloadState,
) -> Option<String> {
    let missing: Vec<_> = selection_models(selection)
        .into_iter()
        .filter(|model| !model.is_downloaded(models_dir))
        .collect();
    let model = missing.iter().find(|model| model.id == model_id)?;
    let size = format_size(model.size_bytes());
    let waiting = format!("Waiting to download · {size}");
    let (downloaded_bytes, total_bytes) = match state {
        DownloadState::Failed => return Some(format!("Not downloaded · {size}")),
        DownloadState::Waiting => return Some(waiting),
        DownloadState::Downloading {
            downloaded_bytes,
            total_bytes,
        } => (downloaded_bytes, total_bytes),
    };
    let in_progress = missing.first().is_some_and(|first| first.id == model_id);
    if !in_progress {
        return Some(waiting);
    }
    // What this download already finished is the part of its total that is
    // no longer missing.
    let finished_bytes = total_bytes.saturating_sub(missing_bytes(models_dir, selection));
    let model_bytes = downloaded_bytes
        .saturating_sub(finished_bytes)
        .min(model.size_bytes());
    Some(format!(
        "Downloading {} of {size}",
        format_size(model_bytes)
    ))
}

fn all_language_options(current: &str) -> (Vec<String>, Vec<SharedString>, usize) {
    let (codes, labels): (Vec<String>, Vec<SharedString>) = LANGUAGES
        .iter()
        .map(|(code, name)| {
            (
                (*code).to_string(),
                format!("{name} ({})", code.to_uppercase()).into(),
            )
        })
        .unzip();
    let selected = codes.iter().position(|code| code == current).unwrap_or(0);
    (codes, labels, selected)
}

fn remaining_languages(configured: &[LanguageProfile]) -> Vec<(&'static str, &'static str)> {
    LANGUAGES
        .iter()
        .copied()
        .filter(|(code, _)| !configured.iter().any(|profile| profile.language == *code))
        .collect()
}
fn open_third_party_notices() -> std::io::Result<()> {
    let executable = std::env::current_exe()?;
    let bundled = executable
        .parent()
        .and_then(std::path::Path::parent)
        .map(|contents| contents.join("Resources/THIRD_PARTY_NOTICES.md"));
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../THIRD_PARTY_NOTICES.md");
    let path = bundled.filter(|path| path.exists()).unwrap_or(source);
    std::process::Command::new("open").arg(path).spawn()?;
    Ok(())
}

const WINDOW_SIZE: gpui::Size<gpui::Pixels> = size(px(720.), px(500.));
/// How often the open settings window re-reads the daemon's status file.
const DAEMON_POLL: std::time::Duration = std::time::Duration::from_millis(750);
/// How often the Advanced pane re-reads the macOS grants, so a switch
/// flipped in System Settings shows up while the sheet is open.
const PERMISSIONS_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// The first dropdown row, standing for "no preference".
const SYSTEM_DEFAULT_INPUT: &str = "System default";
/// How often the open settings window re-enumerates microphones, so a
/// device plugged in while the window is open shows up without a button.
const MICROPHONE_RESCAN: std::time::Duration = std::time::Duration::from_secs(2);

/// Dropdown rows for the microphone picker: the system default first, then
/// every connected input, then the saved choice if it is not connected so
/// the preference stays visible and selectable. Returns the device names
/// parallel to the labels (empty for the default) and the selected row.
fn microphone_options(
    connected: &[String],
    current: &str,
) -> (Vec<String>, Vec<SharedString>, usize) {
    let mut names = vec![String::new()];
    let mut labels = vec![SharedString::from(SYSTEM_DEFAULT_INPUT)];
    for name in connected {
        names.push(name.clone());
        labels.push(name.clone().into());
    }
    if !current.is_empty() && !connected.iter().any(|name| name == current) {
        names.push(current.to_string());
        labels.push(format!("{current} (not connected)").into());
    }
    let selected = names.iter().position(|name| name == current).unwrap_or(0);
    (names, labels, selected)
}

const IDLE_OPTIONS: &[(u64, &str)] = &[
    (60, "After 1 minute"),
    (300, "After 5 minutes"),
    (900, "After 15 minutes"),
    (3600, "After 1 hour"),
];

/// The line under a hotkey behavior's name.
enum BehaviorDescription {
    Plain(String),
    /// A verb, the hotkey's keycaps, then the rest of the sentence.
    AroundHotkey(&'static str, &'static str),
}

#[derive(Clone, Copy, PartialEq)]
enum Section {
    General,
    Models,
    History,
    Advanced,
}

impl Section {
    const ALL: [Section; 4] = [
        Section::General,
        Section::Models,
        Section::History,
        Section::Advanced,
    ];

    fn title(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::Models => "Models",
            Section::History => "History",
            Section::Advanced => "Advanced",
        }
    }

    fn icon(self) -> DiktafonIcon {
        match self {
            Section::General => DiktafonIcon::Settings,
            Section::Models => DiktafonIcon::Bot,
            Section::History => DiktafonIcon::History,
            Section::Advanced => DiktafonIcon::Tuning,
        }
    }
}

/// The pane is a "what did I just say" surface, not an archive; only the
/// freshest entries are shown. The full file stays intact for recovery.
const HISTORY_CAP: usize = 20;

/// The recorded dictations, newest first. Entries whose polish came out empty
/// have nothing to show or copy, so they never count toward the cap.
fn load_history() -> Vec<HistoryEntry> {
    diktafon_protocol::history::recent_matching(HISTORY_CAP, |entry| {
        !entry.polished.trim().is_empty()
    })
}

/// The local calendar day an entry belongs to, for grouping under one label.
fn local_day(at: &str) -> Option<NaiveDate> {
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|t| t.with_timezone(&Local).date_naive())
}

fn day_label(day: Option<NaiveDate>) -> String {
    let Some(day) = day else {
        return "Earlier".into();
    };
    let today = Local::now().date_naive();
    if day == today {
        "Today".into()
    } else if Some(day) == today.pred_opt() {
        "Yesterday".into()
    } else if day.year() == today.year() {
        day.format("%B %-d").to_string()
    } else {
        day.format("%B %-d, %Y").to_string()
    }
}

fn search_placeholder(count: usize) -> String {
    match count {
        1 => "Search 1 dictation".to_string(),
        n => format!("Search {n} dictations"),
    }
}

fn local_time(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|t| t.with_timezone(&Local).format("%H:%M").to_string())
        .unwrap_or_else(|_| "--:--".into())
}

/// The History pane's state: dictations grouped by day, filtered by the
/// search well. Each row's copy button puts its polished text on the
/// clipboard; rows with retained audio also play and delete the dictation.
struct History {
    /// Everything shown, newest first.
    entries: Vec<HistoryEntry>,
    /// The filtered view: one `(day label, entry indices)` per group.
    days: Vec<(String, Vec<usize>)>,
    query: String,
    /// Entry whose text was just copied; drives the brief check-mark flash.
    copied: Option<usize>,
    /// Recording name playing, if any. Keyed by name, not row: deleting one
    /// row must not silence another.
    playing: Option<String>,
    /// Transient feedback under the list ("Dictation deleted.", failures);
    /// cleared on a timer like the copy flash.
    notice: Option<String>,
    player: crate::playback::RecordingPlayer,
    /// Finished reruns by recording name. Names are stable across history
    /// reloads; entry indices are not.
    reruns: HashMap<String, Rerun>,
    /// Recording name of the rerun in flight, if any. Single-flight: one
    /// rerun at a time, so results cannot be misattributed.
    working: Option<String>,
}

/// One retranscription, shown alongside the entry it reran. The original
/// history result is never touched.
#[derive(Clone)]
struct Rerun {
    text: String,
    raw: String,
    language: String,
    asr_model: String,
    polishing_model: Option<String>,
}

/// Whether the stored chord `stored` is `hotkey`.
fn is_chord(stored: &str, hotkey: global_hotkey::hotkey::HotKey) -> bool {
    crate::config::parse_hotkey(stored).is_some_and(|parsed| parsed.id() == hotkey.id())
}

/// Which chord a hotkey capture control records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HotkeyTarget {
    Dictate,
    SwitchLanguage,
}

/// One entry of a History row's rerun menu.
#[derive(Debug, PartialEq)]
struct RerunChoice {
    language: String,
    label: String,
    /// The language the dictation ran in.
    used: bool,
}

/// A rerun choice per configured language, in profile order. `used` is the
/// dictation's own language, unknown for entries older than the field.
fn rerun_choices(languages: &[LanguageProfile], used: Option<&str>) -> Vec<RerunChoice> {
    languages
        .iter()
        .map(|profile| RerunChoice {
            language: profile.language.clone(),
            label: format!("Rerun in {}", language_name(&profile.language)),
            used: used == Some(profile.language.as_str()),
        })
        .collect()
}

/// The History rerun icon as a popover trigger, lit while its menu is open
/// or its rerun is in flight.
#[derive(IntoElement)]
struct RerunTrigger {
    entry_ix: usize,
    lit: bool,
}

impl Selectable for RerunTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.lit = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.lit
    }
}

impl RenderOnce for RerunTrigger {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        SettingsWindow::history_button(
            ("retranscribe", self.entry_ix),
            DiktafonIcon::Restart,
            self.lit,
            false,
            false,
        )
    }
}

impl History {
    fn new() -> Self {
        let mut history = Self {
            entries: load_history(),
            days: Vec::new(),
            query: String::new(),
            copied: None,
            playing: None,
            notice: None,
            player: crate::playback::RecordingPlayer::new(),
            reruns: HashMap::new(),
            working: None,
        };
        history.regroup();
        history
    }

    fn reload(&mut self) {
        self.entries = load_history();
        // An index into the old entries would flash the wrong row.
        // Playback is stopped only when its own entry is deleted; other rows
        // must keep playing across a reload.
        self.copied = None;
        self.regroup();
    }

    fn regroup(&mut self) {
        self.days.clear();
        for (ix, entry) in self.entries.iter().enumerate() {
            if !self.query.is_empty()
                && !entry.polished.to_lowercase().contains(&self.query)
                && !entry.raw.to_lowercase().contains(&self.query)
            {
                continue;
            }
            let label = day_label(local_day(&entry.at));
            match self.days.last_mut() {
                Some((day, rows)) if *day == label => rows.push(ix),
                _ => self.days.push((label, vec![ix])),
            }
        }
    }
}

pub struct SettingsWindow {
    settings: Arc<Mutex<SessionSettings>>,
    section: Section,
    /// Chosen value per axis of S1-mini's control line, in the order they
    /// appear in it.
    control: [usize; 3],
    languages: Vec<LanguageProfile>,
    active_language: String,
    auto_detect: bool,
    apple_available: bool,
    expanded_lang: Option<String>,
    syncing_selects: bool,
    single_language_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// Codes parallel to the dropdown items. Parallel indexing is only valid
    /// while the selects stay non-searchable: with `.searchable(true)` the
    /// selected index would point into the filtered list.
    single_language_codes: Vec<String>,
    transcription_select: Entity<SelectState<SearchableVec<SharedString>>>,
    transcription_ids: Vec<String>,
    transcription_descriptions: Vec<String>,
    polishing_select: Entity<SelectState<SearchableVec<SharedString>>>,
    polishing_ids: Vec<String>,
    polishing_descriptions: Vec<String>,
    apple_prompt_input: Entity<TextareaState>,
    idle_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// Seconds parallel to the idle dropdown items.
    idle_values: Vec<u64>,
    microphone_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// Device names parallel to the microphone dropdown; empty is the
    /// system default.
    microphone_names: Vec<String>,
    /// Loaded asynchronously: the SMAppService query is a blocking XPC call.
    autostart: bool,
    sound_cues: bool,
    mute_while_recording: bool,
    retain_recordings: bool,
    /// The dictation chord, in global-hotkey syntax.
    hotkey: String,
    hotkey_behavior: HotkeyBehavior,
    /// The chord that moves a dictation to the next language.
    switch_language_hotkey: String,
    /// The chord control waiting for the user to press a new chord, if any.
    capturing: Option<HotkeyTarget>,
    hotkey_focus: gpui::FocusHandle,
    switch_hotkey_focus: gpui::FocusHandle,
    /// Cached at open: reading it does file IO and must not run per render.
    daemon_status: DaemonStatus,
    /// Polled while the Advanced pane shows; the sheet reads it per render.
    permissions: permissions::Status,
    permissions_sheet_open: bool,
    /// Focused while the sheet is open, so Escape reaches it and closing
    /// hands focus back to the pane.
    permissions_focus: gpui::FocusHandle,
    /// Reloaded when the History section is entered.
    history: History,
    /// Sends retranscription requests to the transport; owned by the control
    /// thread's client, so the window never touches the daemon directly.
    reprocess: crate::transport::ReprocessHandle,
    /// The design's search well; drives the history filter.
    history_search: Entity<InputState>,
    /// Keeps the window on the action dispatch path, so the global Cmd+W
    /// binding reaches the CloseWindow handler even with no control focused.
    focus_handle: gpui::FocusHandle,
}

/// Open the settings window, or bring the existing one to the front.
pub fn open(
    existing: Option<WindowHandle<Root>>,
    settings: Arc<Mutex<SessionSettings>>,
    reprocess: crate::transport::ReprocessHandle,
    cx: &mut App,
) -> Option<WindowHandle<Root>> {
    if let Some(handle) = existing
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        cx.activate(true);
        return Some(handle);
    }
    let bounds = Bounds::centered(None, WINDOW_SIZE, cx);
    let handle = cx
        .open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // The titlebar is transparent and full-size-content: the pane
                // extends to the window's top edge and the traffic lights
                // float over the sidebar.
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from("Diktafon Settings")),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(16.), px(16.))),
                }),
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            |window, cx| {
                crate::window_lifecycle::release_view_on_close(window, cx);
                force_dark_titlebar(window);
                let view = cx.new(|cx| SettingsWindow::new(settings, reprocess, window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .ok()?;
    cx.activate(true);
    Some(handle)
}

/// The window content is Signal-dark regardless of system appearance (see
/// theme::apply_settings_theme), so the native titlebar must match or it
/// renders as a light strip over the dark pane.
pub fn force_dark_titlebar(window: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    if let RawWindowHandle::AppKit(appkit) = handle.as_raw() {
        let ns_view = appkit.ns_view.as_ptr() as *const objc2_app_kit::NSView;
        let appearance = objc2_app_kit::NSAppearance::appearanceNamed(unsafe {
            objc2_app_kit::NSAppearanceNameDarkAqua
        });
        if let Some(ns_window) = (unsafe { &*ns_view }).window() {
            use objc2_app_kit::NSAppearanceCustomization;
            ns_window.setAppearance(appearance.as_deref());
        }
    }
}

impl SettingsWindow {
    fn new(
        settings: Arc<Mutex<SessionSettings>>,
        reprocess: crate::transport::ReprocessHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut current = settings.lock().unwrap().clone();
        let mut daemon_status = statusbar::daemon_status();
        if daemon_status.polishing_availability.is_none() {
            daemon_status.polishing_availability =
                crate::apple_intelligence_available().then(|| "Available".to_string());
        }
        let apple_available = daemon_status.polishing_availability.as_deref() == Some("Available");
        let before = current.clone();
        current.normalize(Some(apple_available));
        if current != before {
            if let Err(error) = current.save() {
                eprintln!("saving normalized settings failed: {error:#}");
            }
            *settings.lock().unwrap() = current.clone();
            cx.global::<crate::AppServices>()
                .downloads
                .activate(current.models());
        }

        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let permissions_focus = cx.focus_handle();

        let hotkey_focus = cx.focus_handle();
        let switch_hotkey_focus = cx.focus_handle();
        for (focus, target) in [
            (&hotkey_focus, HotkeyTarget::Dictate),
            (&switch_hotkey_focus, HotkeyTarget::SwitchLanguage),
        ] {
            cx.on_focus_out(focus, window, move |view, _, _, cx| {
                if view.capturing == Some(target) {
                    view.end_capture(cx);
                    cx.notify();
                }
            })
            .detach();
        }
        // Closing the window mid-capture must not leave the hotkey suspended.
        cx.on_release(|view: &mut Self, cx| {
            if view.capturing.is_some() {
                cx.global::<crate::AppServices>().hotkey.resume();
            }
        })
        .detach();

        let history = History::new();
        let history_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(search_placeholder(history.entries.len()))
        });

        let control = control_line::AXES.map(|axis| axis.index_in(&current.control_line));
        let expanded_profile = current
            .languages
            .first()
            .cloned()
            .unwrap_or_else(|| LanguageProfile::default_for("en"));
        let expanded_lang = Some(expanded_profile.language.clone());

        let (single_language_codes, single_language_items, single_language_index) =
            all_language_options(&expanded_profile.language);
        let single_language_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(single_language_items),
                Some(IndexPath::new(single_language_index)),
                window,
                cx,
            )
        });

        let ModelOptions {
            ids: transcription_ids,
            labels: transcription_items,
            descriptions: transcription_descriptions,
        } = transcription_options_for(
            &expanded_profile.language,
            &expanded_profile.transcription_model,
        );
        let transcription_index = transcription_ids
            .iter()
            .position(|id| id == &expanded_profile.transcription_model)
            .unwrap_or(0);
        let transcription_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(transcription_items),
                (!transcription_ids.is_empty()).then(|| IndexPath::new(transcription_index)),
                window,
                cx,
            )
        });

        let ModelOptions {
            ids: polishing_ids,
            labels: polishing_items,
            descriptions: polishing_descriptions,
        } = polishing_options_for(
            &expanded_profile.language,
            &expanded_profile.polishing_model,
            apple_available,
        );
        let polishing_index = polishing_ids
            .iter()
            .position(|id| id == &expanded_profile.polishing_model)
            .unwrap_or(0);
        let polishing_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(polishing_items),
                (!polishing_ids.is_empty()).then(|| IndexPath::new(polishing_index)),
                window,
                cx,
            )
        });
        let apple_prompt_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(4, 8)
                .placeholder("Describe how the transcript should be polished.")
                .default_value(current.apple_prompt.clone())
        });

        let mut idle_values: Vec<u64> = IDLE_OPTIONS.iter().map(|(secs, _)| *secs).collect();
        let mut idle_items: Vec<SharedString> = IDLE_OPTIONS
            .iter()
            .map(|(_, label)| (*label).into())
            .collect();
        // A hand-edited value outside the presets stays selectable.
        let idle_index = match idle_values
            .iter()
            .position(|secs| *secs == current.idle_unload_secs)
        {
            Some(index) => index,
            None => {
                idle_values.push(current.idle_unload_secs);
                idle_items.push(format!("After {} seconds", current.idle_unload_secs).into());
                idle_items.len() - 1
            }
        };
        let idle_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(idle_items),
                Some(IndexPath::new(idle_index)),
                window,
                cx,
            )
        });

        let (microphone_names, microphone_items, microphone_index) =
            microphone_options(&crate::capture::input_device_names(), &current.input_device);
        let microphone_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(microphone_items),
                Some(IndexPath::new(microphone_index)),
                window,
                cx,
            )
        });
        cx.spawn_in(window, async move |view, cx| {
            loop {
                cx.background_executor().timer(MICROPHONE_RESCAN).await;
                let showing = view.read_with(cx, |view: &Self, _| view.section == Section::General);
                match showing {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(_) => return,
                }
                let connected = cx
                    .background_executor()
                    .spawn(async { crate::capture::input_device_names() })
                    .await;
                let updated = view.update_in(cx, |view: &mut Self, window, cx| {
                    view.refresh_microphones(&connected, window, cx);
                });
                if updated.is_err() {
                    return;
                }
            }
        })
        .detach();

        cx.spawn(async move |view, cx| {
            let enabled = cx
                .background_executor()
                .spawn(async { autostart::is_enabled() })
                .await;
            let _ = view.update(cx, |view: &mut Self, cx| {
                view.autostart = enabled;
                cx.notify();
            });
        })
        .detach();

        // The daemon starts, loads its models and exits on idle while this
        // window is open, and it reports that through a file rather than to
        // us, so the card is polled. Reading it is a small file plus a pid
        // check; the loop ends with the window, when the update fails.
        cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor().timer(DAEMON_POLL).await;
                let status = cx
                    .background_executor()
                    .spawn(async { statusbar::daemon_status() })
                    .await;
                let updated = view.update(cx, |view: &mut Self, cx| {
                    if view.daemon_status != status {
                        view.daemon_status = status;
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
        })
        .detach();

        cx.spawn_in(window, async move |view, cx| {
            loop {
                cx.background_executor().timer(PERMISSIONS_POLL).await;
                let showing =
                    view.read_with(cx, |view: &Self, _| view.section == Section::Advanced);
                match showing {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(_) => return,
                }
                let status = cx
                    .background_executor()
                    .spawn(async { permissions::Status::read() })
                    .await;
                let updated = view.update(cx, |view: &mut Self, cx| {
                    if view.permissions != status {
                        view.permissions = status;
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
        })
        .detach();

        // Sparkle reports its findings whenever a check finishes, including
        // the automatic one at launch, so the Updates card re-renders on it.
        if let Some(status) = updater::status(cx) {
            cx.observe(&status, |_, _, cx| cx.notify()).detach();
        }

        let settings_signal = cx.global::<crate::AppServices>().settings_signal.clone();
        cx.observe_in(&settings_signal, window, |view, _, window, cx| {
            view.sync_from_shared(window, cx);
        })
        .detach();

        let downloads_signal = cx.global::<crate::AppServices>().downloads_signal.clone();
        cx.observe(&downloads_signal, |_, _, cx| cx.notify())
            .detach();

        // Settings apply as they change, macOS-style; there is no Save button.

        cx.subscribe(&history_search, |view, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                view.history.query = input.read(cx).value().trim().to_lowercase();
                view.history.regroup();
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(
            &single_language_select,
            window,
            |view, _, event: &SelectEvent<SearchableVec<SharedString>>, window, cx| {
                if view.syncing_selects {
                    return;
                }
                let SelectEvent::Confirm(_) = event;
                if let Some(code) = view
                    .single_language_select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| view.single_language_codes.get(index.row).cloned())
                {
                    view.swap_single_language(&code, window, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &idle_select,
            window,
            |view, _, event: &SelectEvent<SearchableVec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(_) = event;
                view.save(window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &microphone_select,
            window,
            |view, _, event: &SelectEvent<SearchableVec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(_) = event;
                view.save(window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &transcription_select,
            window,
            |view, _, event: &SelectEvent<SearchableVec<SharedString>>, window, cx| {
                if view.syncing_selects {
                    return;
                }
                let SelectEvent::Confirm(_) = event;
                if let Some(id) = view
                    .transcription_select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| view.transcription_ids.get(index.row).cloned())
                {
                    view.set_expanded_transcription_model(id, window, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &polishing_select,
            window,
            |view, _, event: &SelectEvent<SearchableVec<SharedString>>, window, cx| {
                if view.syncing_selects {
                    return;
                }
                let SelectEvent::Confirm(_) = event;
                if let Some(id) = view
                    .polishing_select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| view.polishing_ids.get(index.row).cloned())
                {
                    view.set_expanded_polishing_model(id, window, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &apple_prompt_input,
            window,
            |view, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    view.save(window, cx);
                }
            },
        )
        .detach();

        let view = Self {
            settings,
            section: Section::General,
            control,
            languages: current.languages,
            active_language: current.active_language,
            auto_detect: current.auto_detect,
            apple_available,
            expanded_lang,
            syncing_selects: false,
            single_language_select,
            single_language_codes,
            transcription_select,
            transcription_ids,
            transcription_descriptions,
            polishing_select,
            polishing_ids,
            polishing_descriptions,
            apple_prompt_input,
            idle_select,
            idle_values,
            microphone_select,
            microphone_names,
            autostart: false,
            sound_cues: current.sound_cues,
            mute_while_recording: current.mute_while_recording,
            retain_recordings: current.retain_recordings,
            hotkey: current.hotkey.clone(),
            hotkey_behavior: current.hotkey_behavior,
            switch_language_hotkey: current.switch_language_hotkey.clone(),
            capturing: None,
            hotkey_focus,
            switch_hotkey_focus,
            daemon_status,
            permissions: permissions::Status::read(),
            permissions_sheet_open: false,
            permissions_focus: permissions_focus.clone(),
            history,
            reprocess,
            history_search,
            focus_handle,
        };
        // A finished clip reports itself through `is_playing`; poll it so the
        // row drops its playing state with no task per click. Ends with the
        // window: a closed view fails the update and breaks the loop.
        cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(500))
                    .await;
                let gone = view
                    .update(cx, |view: &mut Self, cx| {
                        if view.history.playing.is_some() && !view.history.player.is_playing() {
                            view.history.playing = None;
                            cx.notify();
                        }
                    })
                    .is_err();
                if gone {
                    break;
                }
            }
        })
        .detach();
        view
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let defaults = SessionSettings::default();
        let control_line = control_line::compose(self.control[0], self.control[1], self.control[2]);
        let idle_unload_secs = self
            .idle_select
            .read(cx)
            .selected_index(cx)
            .and_then(|index| self.idle_values.get(index.row).copied())
            .unwrap_or(defaults.idle_unload_secs);
        let shared = self.settings.lock().unwrap().clone();
        let mut updated = SessionSettings {
            language: shared.language,
            control_line,
            apple_prompt: self.apple_prompt_input.read(cx).value().to_string(),
            idle_unload_secs,
            sound_cues: self.sound_cues,
            mute_while_recording: self.mute_while_recording,
            retain_recordings: self.retain_recordings,
            hotkey: self.hotkey.clone(),
            hotkey_behavior: self.hotkey_behavior,
            switch_language_hotkey: self.switch_language_hotkey.clone(),
            input_device: self.selected_microphone(cx),
            transcription_model: shared.transcription_model,
            polishing_model: shared.polishing_model,
            onboarded: shared.onboarded,
            languages: self.languages.clone(),
            active_language: self.active_language.clone(),
            auto_detect: self.auto_detect,
        };
        updated.normalize(Some(self.apple_available));
        self.languages = updated.languages.clone();
        self.active_language = updated.active_language.clone();
        self.auto_detect = updated.auto_detect;
        self.refresh_expanded_selects(window, cx);
        let models = updated.models();
        if let Err(e) = updated.save() {
            eprintln!("saving settings failed: {e:#}");
            return;
        }
        *self.settings.lock().unwrap() = updated;
        // The active selection first, so it is ahead of the rest in the queue.
        let downloads = &cx.global::<crate::AppServices>().downloads;
        downloads.activate(models);
        for profile in &self.languages {
            downloads.ensure(&profile.selection());
        }
        cx.notify();
    }

    /// Re-reads language state when another surface (such as the menu bar
    /// popover) updates `SessionSettings` while this window is open.
    fn sync_from_shared(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shared = self.settings.lock().unwrap().clone();
        if self.languages == shared.languages
            && self.active_language == shared.active_language
            && self.auto_detect == shared.auto_detect
        {
            return;
        }
        self.languages = shared.languages;
        self.active_language = shared.active_language;
        self.auto_detect = shared.auto_detect;
        self.refresh_expanded_selects(window, cx);
        cx.notify();
    }

    fn refresh_expanded_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(expanded) = &self.expanded_lang
            && !self
                .languages
                .iter()
                .any(|profile| &profile.language == expanded)
        {
            self.expanded_lang = self.languages.first().map(|p| p.language.clone());
        }
        let Some(lang) = self.expanded_lang.clone() else {
            return;
        };
        let Some(profile) = self
            .languages
            .iter()
            .find(|profile| profile.language == lang)
            .cloned()
        else {
            return;
        };
        self.syncing_selects = true;

        let (single_codes, single_items, single_index) = all_language_options(&profile.language);
        self.single_language_codes = single_codes;
        self.single_language_select.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(single_items), window, cx);
            select.set_selected_index(Some(IndexPath::new(single_index)), window, cx);
        });

        let asr = transcription_options_for(&profile.language, &profile.transcription_model);
        let asr_index = asr
            .ids
            .iter()
            .position(|id| id == &profile.transcription_model)
            .unwrap_or(0);
        self.transcription_ids = asr.ids;
        self.transcription_descriptions = asr.descriptions;
        self.transcription_select.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(asr.labels), window, cx);
            select.set_selected_index(
                (!self.transcription_ids.is_empty()).then(|| IndexPath::new(asr_index)),
                window,
                cx,
            );
        });

        let pol = polishing_options_for(
            &profile.language,
            &profile.polishing_model,
            self.apple_available,
        );
        let pol_index = pol
            .ids
            .iter()
            .position(|id| id == &profile.polishing_model)
            .unwrap_or(0);
        self.polishing_ids = pol.ids;
        self.polishing_descriptions = pol.descriptions;
        self.polishing_select.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(pol.labels), window, cx);
            select.set_selected_index(
                (!self.polishing_ids.is_empty()).then(|| IndexPath::new(pol_index)),
                window,
                cx,
            );
        });

        self.syncing_selects = false;
    }

    fn toggle_expand_language(
        &mut self,
        lang: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.expanded_lang.as_deref() == Some(lang.as_str()) {
            self.expanded_lang = None;
        } else {
            self.expanded_lang = Some(lang);
            self.refresh_expanded_selects(window, cx);
        }
        cx.notify();
    }

    fn mutate_languages(&mut self, mutate: impl FnOnce(&mut SessionSettings) -> bool) -> bool {
        let mut next = self.settings.lock().unwrap().clone();
        next.languages = self.languages.clone();
        next.active_language = self.active_language.clone();
        next.auto_detect = self.auto_detect;
        if !mutate(&mut next) {
            return false;
        }
        self.languages = next.languages;
        self.active_language = next.active_language;
        self.auto_detect = next.auto_detect;
        true
    }

    fn swap_single_language(&mut self, lang: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.mutate_languages(|s| {
            s.swap_single_language(lang);
            true
        });
        self.expanded_lang = Some(lang.to_string());
        self.save(window, cx);
    }

    fn add_language(&mut self, lang: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.mutate_languages(|s| s.add_language(lang)) {
            return;
        }
        self.expanded_lang = Some(lang.to_string());
        self.save(window, cx);
    }

    fn remove_language(&mut self, lang: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.mutate_languages(|s| s.remove_language(lang)) {
            return;
        }
        self.expanded_lang = self.languages.first().map(|p| p.language.clone());
        self.save(window, cx);
    }

    fn set_auto_detect(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.mutate_languages(|s| {
            s.set_auto_detect(enabled);
            true
        });
        self.save(window, cx);
    }

    fn set_expanded_transcription_model(
        &mut self,
        model_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(lang) = self.expanded_lang.clone() else {
            return;
        };
        if let Some(profile) = self.languages.iter_mut().find(|p| p.language == lang)
            && profile.transcription_model != model_id
        {
            profile.transcription_model = model_id;
            self.save(window, cx);
        }
    }

    fn set_expanded_polishing_model(
        &mut self,
        model_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(lang) = self.expanded_lang.clone() else {
            return;
        };
        if let Some(profile) = self.languages.iter_mut().find(|p| p.language == lang)
            && profile.polishing_model != model_id
        {
            profile.polishing_model = model_id;
            self.save(window, cx);
        }
    }

    /// The device name behind the dropdown's selection; empty for the
    /// system default.
    fn selected_microphone(&self, cx: &App) -> String {
        self.microphone_select
            .read(cx)
            .selected_index(cx)
            .and_then(|index| self.microphone_names.get(index.row).cloned())
            .unwrap_or_default()
    }

    /// Rebuild the microphone rows around the current choice when the set
    /// of connected devices changed.
    fn refresh_microphones(
        &mut self,
        connected: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.selected_microphone(cx);
        let (names, items, index) = microphone_options(connected, &current);
        if names == self.microphone_names {
            return;
        }
        self.microphone_names = names;
        self.microphone_select.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(items), window, cx);
            select.set_selected_index(Some(IndexPath::new(index)), window, cx);
        });
        cx.notify();
    }

    /// Optimistic flip, reverted if the change fails; failure is the normal
    /// case outside the app bundle.
    fn set_autostart(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.autostart = enabled;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { autostart::set(enabled) })
                .await;
            if let Err(e) = result {
                eprintln!("autostart change failed: {e:#}");
                let _ = view.update(cx, |view: &mut Self, cx| {
                    view.autostart = !enabled;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn brand_row(cx: &App) -> impl IntoElement {
        h_flex()
            .items_center()
            .gap(px(9.))
            .px_3()
            .pb(px(14.))
            // The canonical mark SVG, served by the app's asset source.
            .child(gpui::img(crate::assets::MARK_FLAT).w(px(32.5)).h(px(18.)))
            .child(
                div()
                    .font_family(theme::FONT_DISPLAY)
                    .text_size(px(16.))
                    .font_semibold()
                    .text_color(cx.theme().foreground)
                    .child("diktafon"),
            )
    }

    /// Hand-rolled nav row on the shared control height: the kit's
    /// SidebarMenuItem hardcodes a 28px compact height that would sit
    /// undersized next to the 40px controls.
    fn nav_item(&self, entry: Section, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.section == entry;
        let theme = cx.theme();
        h_flex()
            .id(entry.title())
            .h(theme::CONTROL_HEIGHT)
            .px_3()
            .gap_3()
            .rounded_lg()
            .text_color(if active {
                theme.sidebar_accent_foreground
            } else {
                theme.sidebar_foreground
            })
            .when(active, |el| el.bg(theme.sidebar_accent))
            .when(!active, {
                let hover_bg = theme.sidebar_accent.opacity(0.5);
                move |el| el.hover(move |el| el.bg(hover_bg))
            })
            .on_click(cx.listener(move |view, _, window, cx| {
                // Dictations land while the window is open; entering the
                // pane rereads them.
                if entry == Section::History {
                    view.history.reload();
                    let count = view.history.entries.len();
                    view.history_search.update(cx, |input, cx| {
                        input.set_placeholder(search_placeholder(count), window, cx);
                    });
                }
                view.section = entry;
                cx.notify();
            }))
            .child(Icon::new(entry.icon()).small())
            .child(entry.title())
    }

    /// A titled row with a muted description on the left and a control on
    /// the right; the layout for switches and static values.
    fn control_row(
        label: &'static str,
        description: impl Into<SharedString>,
        control: impl IntoElement,
        cx: &App,
    ) -> impl IntoElement {
        let description: SharedString = description.into();
        h_flex()
            .justify_between()
            .items_center()
            .gap_6()
            .py_1()
            .child(
                // The text column yields to the control: without a min width
                // a long help line pushes the control off the pane instead of
                // wrapping.
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(Label::new(label).font_medium())
                    .when(!description.is_empty(), |el| {
                        el.child(
                            Label::new(description)
                                .text_sm()
                                .text_color(cx.theme().muted_foreground),
                        )
                    }),
            )
            .child(div().flex_shrink_0().child(control))
    }

    /// The hotkey as keycap chips.
    fn keycaps(keys: Vec<String>) -> impl IntoElement {
        h_flex().gap_1p5().children(keys.into_iter().map(|key| {
            div()
                .hover(|el| el.border_color(rgba(theme::HAIRLINE | 0x59)))
                .h(px(28.))
                .min_w(px(28.))
                .px(px(10.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(rgba(theme::SURFACE_RAISED | 0xFF))
                .border_1()
                .border_b_2()
                .border_color(rgba(theme::HAIRLINE | 0x22))
                .text_size(px(13.))
                .font_medium()
                .child(key)
        }))
    }

    /// The hotkey leads: it is what the app is about, and the behavior rows
    /// under it are the first-visit explainer. Then the other input setting,
    /// then the two switches.
    fn general_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_8()
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(Self::control_row(
                        "Hotkey",
                        "Click the keys to record a new hotkey.",
                        self.hotkey_control(HotkeyTarget::Dictate, cx),
                        cx,
                    ))
                    .child(self.hotkey_behavior_options(cx)),
            )
            .when(self.languages.len() >= 2, |pane| {
                pane.child(Self::control_row(
                    "Switch language",
                    "Press while dictating to redo it in your next language.",
                    self.hotkey_control(HotkeyTarget::SwitchLanguage, cx),
                    cx,
                ))
            })
            .child(Self::control_row(
                "Microphone",
                "Follows System Settings unless you pick one.",
                Select::new(&self.microphone_select).large().w(px(220.)),
                cx,
            ))
            .child(Self::control_row(
                "Sound cues",
                "Play a sound when a dictation starts, is canceled, or fails.",
                Switch::new("sound-cues")
                    .large()
                    .checked(self.sound_cues)
                    .on_click(cx.listener(|view, checked: &bool, window, cx| {
                        view.sound_cues = *checked;
                        view.save(window, cx);
                        cx.notify();
                    })),
                cx,
            ))
            .child(Self::control_row(
                "Mute while recording",
                "Silence playback until the dictation ends. Replaces the start sound.",
                Switch::new("mute-while-recording")
                    .large()
                    .checked(self.mute_while_recording)
                    .on_click(cx.listener(|view, checked: &bool, window, cx| {
                        view.mute_while_recording = *checked;
                        view.save(window, cx);
                        cx.notify();
                    })),
                cx,
            ))
            .child(Self::control_row(
                "Keep recordings",
                "Save dictation audio on this Mac so it can be replayed. Latest 20 kept.",
                Switch::new("keep-recordings")
                    .large()
                    .checked(self.retain_recordings)
                    .on_click(cx.listener(|view, checked: &bool, window, cx| {
                        view.retain_recordings = *checked;
                        view.save(window, cx);
                        cx.notify();
                    })),
                cx,
            ))
            .child(Self::control_row(
                "Open at login",
                "Open Diktafon when you log in.",
                Switch::new("autostart")
                    .large()
                    .checked(self.autostart)
                    .on_click(
                        cx.listener(|view, checked: &bool, _, cx| view.set_autostart(*checked, cx)),
                    ),
                cx,
            ))
    }

    /// The two ways the hotkey can drive a dictation, as radio rows that
    /// name the gesture and its result with the current chord inline, so the
    /// choice explains itself (docs/mockups/settings.html).
    fn hotkey_behavior_options(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let caps = crate::keymap::hotkey_caps(&self.hotkey);
        let both_work = format!(
            "Both work. Under {} ms counts as a press.",
            HOLD_THRESHOLD.as_millis()
        );
        let options = [
            (
                HotkeyBehavior::HoldOrPress,
                "Hold or press",
                BehaviorDescription::Plain(both_work),
            ),
            (
                HotkeyBehavior::Hold,
                "Hold only",
                BehaviorDescription::AroundHotkey("Hold", "while you speak. Release to paste."),
            ),
            (
                HotkeyBehavior::Toggle,
                "Press only",
                BehaviorDescription::AroundHotkey("Press", "to start. Press again to paste."),
            ),
        ];
        v_flex()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgba(theme::SURFACE | 0xFF))
            .overflow_hidden()
            .children(options.into_iter().enumerate().map(
                |(index, (behavior, name, description))| {
                    let selected = self.hotkey_behavior == behavior;
                    let description_line = h_flex()
                        .mt(px(2.))
                        .flex_wrap()
                        .items_center()
                        .gap(px(5.))
                        .line_height(px(20.))
                        .text_size(px(13.))
                        .text_color(cx.theme().muted_foreground);
                    let description_line = match description {
                        BehaviorDescription::Plain(text) => description_line.child(text),
                        BehaviorDescription::AroundHotkey(verb, rest) => description_line
                            .child(verb)
                            .children(Self::mini_keycaps(caps.clone(), selected))
                            .child(rest),
                    };
                    h_flex()
                        .id(("hotkey-behavior", index))
                        .items_start()
                        .gap_3()
                        .px(px(14.))
                        .py(px(12.))
                        .when(index > 0, |row| {
                            row.border_t_1().border_color(cx.theme().border)
                        })
                        .when(selected, |row| row.bg(rgba(theme::SURFACE_RAISED | 0xFF)))
                        .when(!selected, |row| {
                            row.hover(|row| row.bg(rgba(theme::SURFACE_RAISED | 0x99)))
                        })
                        .child(Self::radio(selected))
                        .child(
                            v_flex()
                                .child(
                                    div()
                                        .text_size(px(15.))
                                        .line_height(px(22.))
                                        .font_medium()
                                        .child(name),
                                )
                                .child(description_line),
                        )
                        .on_click(cx.listener(move |view, _, window, cx| {
                            if view.hotkey_behavior != behavior {
                                view.hotkey_behavior = behavior;
                                view.save(window, cx);
                                cx.notify();
                            }
                        }))
                },
            ))
    }

    /// A radio indicator: an outlined ring, filled with the accent and a
    /// white dot when selected.
    fn radio(selected: bool) -> impl IntoElement {
        div()
            .size(px(16.))
            .mt(px(3.))
            .flex_shrink_0()
            .rounded_full()
            .border_1()
            .flex()
            .items_center()
            .justify_center()
            .when(selected, |el| {
                el.border_color(rgba(theme::ACCENT | 0xFF))
                    .bg(rgba(theme::ACCENT | 0xFF))
                    .child(
                        div()
                            .size(px(6.))
                            .rounded_full()
                            .bg(rgba(theme::TEXT_PRIMARY | 0xFF)),
                    )
            })
            .when(!selected, |el| {
                el.border_color(rgba(theme::RING_IDLE | 0xFF))
            })
    }

    /// Keycaps sized for inline use in a description line. On a raised row
    /// they sit on the window background so they still read as keys.
    fn mini_keycaps(keys: Vec<String>, on_raised: bool) -> impl Iterator<Item = impl IntoElement> {
        let background = if on_raised {
            rgba(theme::BACKGROUND | 0xFF)
        } else {
            rgba(theme::SURFACE_RAISED | 0xFF)
        };
        keys.into_iter().map(move |key| {
            div()
                .h(px(20.))
                .min_w(px(20.))
                .px(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .bg(background)
                .border_1()
                .border_color(rgba(theme::HAIRLINE | 0x22))
                .text_size(px(12.))
                .font_medium()
                .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                .child(key)
        })
    }

    /// Leave capture without a new chord, giving the dictation chord back
    /// its registration if it was the one being recorded.
    fn end_capture(&mut self, cx: &mut Context<Self>) {
        if self.capturing.take().is_some() {
            cx.global::<crate::AppServices>().hotkey.resume();
        }
    }

    fn capture_hotkey(
        &mut self,
        target: HotkeyTarget,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = keystroke.modifiers;
        if keystroke.key == "escape" && !mods.modified() {
            self.end_capture(cx);
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        let mut parts: Vec<&str> = Vec::new();
        if mods.control {
            parts.push("ctrl");
        }
        if mods.alt {
            parts.push("alt");
        }
        if mods.shift {
            parts.push("shift");
        }
        if mods.platform {
            parts.push("cmd");
        }
        if parts.is_empty() {
            // A bare key would fire on normal typing; keep waiting.
            return;
        }
        // Global hotkeys register by physical position while gpui reports the
        // layout's character; a character key must resolve through the layout
        // (e.g. "z" on QWERTZ is the KeyY position) or Z would fire on the
        // wrong key. Named keys (space, f5) type the same everywhere.
        let key = keystroke.key.as_str();
        let token = if key.chars().count() == 1 {
            match crate::keymap::positional_token_for_char(key.chars().next().unwrap()) {
                Some(token) => token.to_string(),
                None => return,
            }
        } else {
            key.to_string()
        };
        let candidate = format!("{}+{}", parts.join("+"), token);
        let Some(hotkey) = crate::config::parse_hotkey(&candidate) else {
            return;
        };
        // The two chords must differ; keep waiting for another.
        let other = match target {
            HotkeyTarget::Dictate => &self.switch_language_hotkey,
            HotkeyTarget::SwitchLanguage => &self.hotkey,
        };
        if is_chord(other, hotkey) {
            return;
        }
        let services = cx.global::<crate::AppServices>();
        match target {
            HotkeyTarget::Dictate => {
                if let Err(e) = services.hotkey.commit(hotkey) {
                    eprintln!("hotkey rebind failed: {e:#}");
                    return;
                }
                self.hotkey = candidate;
            }
            HotkeyTarget::SwitchLanguage => {
                services.hotkey.resume();
                self.switch_language_hotkey = candidate;
            }
        }
        self.capturing = None;
        self.save(window, cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Keycaps for `target`'s chord; clicking them records a new one.
    fn hotkey_control(
        &self,
        target: HotkeyTarget,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let capturing = self.capturing == Some(target);
        let (id, focus, chord) = match target {
            HotkeyTarget::Dictate => ("hotkey-capture", &self.hotkey_focus, &self.hotkey),
            HotkeyTarget::SwitchLanguage => (
                "switch-hotkey-capture",
                &self.switch_hotkey_focus,
                &self.switch_language_hotkey,
            ),
        };
        let caps = crate::keymap::hotkey_caps(chord);
        let prompt = div()
            .h(px(28.))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded_md()
            .border_1()
            .border_dashed()
            .border_color(rgba(theme::HAIRLINE | 0x44))
            .text_size(px(13.))
            .text_color(cx.theme().muted_foreground)
            .child("Press new keys");
        div()
            .id(id)
            .track_focus(focus)
            .rounded_md()
            .when(!capturing, |el| {
                el.on_click(cx.listener(move |view, _, window, cx| {
                    let services = cx.global::<crate::AppServices>();
                    // Unregistering a chord that is currently held would
                    // swallow its release and strand the session.
                    if services.dictation.read(cx).phase != crate::dictation::Phase::Idle {
                        return;
                    }
                    view.end_capture(cx);
                    // Suspended for either target: a registered dictation
                    // chord would be consumed before the capture sees it.
                    cx.global::<crate::AppServices>().hotkey.suspend();
                    let focus = match target {
                        HotkeyTarget::Dictate => &view.hotkey_focus,
                        HotkeyTarget::SwitchLanguage => &view.switch_hotkey_focus,
                    };
                    focus.clone().focus(window, cx);
                    view.capturing = Some(target);
                    cx.notify();
                }))
            })
            .when(capturing, |el| {
                el.on_key_down(
                    cx.listener(move |view, event: &gpui::KeyDownEvent, window, cx| {
                        // The chord is being recorded, not typed: without this a
                        // captured Cmd+W would also close the window.
                        cx.stop_propagation();
                        view.capture_hotkey(target, &event.keystroke, window, cx);
                    }),
                )
            })
            .child(Self::steady_slot(capturing, prompt, Self::keycaps(caps)))
    }

    /// Shows one of the two capture states while the other stays laid out at
    /// zero height, so the slot keeps the wider one's width. Swapping them
    /// outright resizes the control, which rewraps the description beside it
    /// and shifts every row below.
    fn steady_slot(
        capturing: bool,
        prompt: impl IntoElement,
        keycaps: impl IntoElement,
    ) -> impl IntoElement {
        let (shown, held) = if capturing {
            (prompt.into_any_element(), keycaps.into_any_element())
        } else {
            (keycaps.into_any_element(), prompt.into_any_element())
        };
        v_flex()
            .items_end()
            .child(shown)
            .child(div().h_0().overflow_hidden().child(held))
    }

    /// The one form recipe every pane shares, so the kit's field labels
    /// match the hand-rolled `control_row` labels (15px medium): the kit's
    /// default label is text_sm, a step too small next to 40px controls.
    fn form() -> Form {
        v_form().large().label_text_size(rems(1.))
    }

    fn polishing_prompt(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Self::form()
            .child(field().label("Tone").child(self.segmented(0, cx)))
            .child(
                field().child(
                    h_flex()
                        .gap_6()
                        .items_start()
                        .child(
                            v_flex()
                                .flex_1()
                                .gap_2()
                                .child(Self::field_label("Structure"))
                                .child(self.segmented(1, cx)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .gap_2()
                                .child(Self::field_label("Context"))
                                .child(self.segmented(2, cx)),
                        ),
                ),
            )
    }

    fn apple_prompt(&self) -> impl IntoElement {
        Self::form().child(field().label("Instructions").child(
            Textarea::new(&self.apple_prompt_input).aria_label("Apple Intelligence instructions"),
        ))
    }

    /// A row of choices with the current one raised, for axes with a handful
    /// of values: a dropdown hides two options behind a click and reads busy
    /// next to the rest of the pane.
    fn segmented(&self, slot: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let axis = &control_line::AXES[slot];
        let selected = self.control[slot];
        let theme = cx.theme();
        let (raised, muted, chosen) = (
            rgba(theme::SURFACE_RAISED | 0xFF),
            theme.muted_foreground,
            theme.foreground,
        );
        h_flex()
            .w_full()
            // Concentric: the inner radius plus this padding is the outer one.
            .p(px(3.))
            .gap(px(2.))
            .rounded(px(8.))
            .bg(rgba(theme::SURFACE_SUNKEN | 0xFF))
            .border_1()
            .border_color(rgba(theme::HAIRLINE | 0x22))
            .children((0..axis.values.len()).map(|index| {
                let active = index == selected;
                div()
                    .id(("segment", slot * 16 + index))
                    .flex_1()
                    .h(px(30.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.))
                    .text_size(px(13.))
                    .when(active, |el| el.bg(raised).text_color(chosen).font_medium())
                    .when(!active, |el| {
                        el.text_color(muted)
                            .hover(|el| el.bg(rgba(theme::HAIRLINE | 0x14)))
                    })
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if view.control[slot] != index {
                            view.control[slot] = index;
                            view.save(window, cx);
                            cx.notify();
                        }
                    }))
                    .child(axis.label(index))
            }))
    }

    /// The kit's field label and help text, for rows built by hand.
    fn field_label(text: &'static str) -> impl IntoElement {
        div().text_size(px(15.)).font_medium().child(text)
    }

    /// A muted label on the left, a truncating mono value on the right; the
    /// row layout inside the daemon card.
    fn daemon_row(label: &'static str, value: String, cx: &App) -> impl IntoElement {
        h_flex()
            .gap_6()
            .items_center()
            .justify_between()
            .child(
                Label::new(label)
                    .text_sm()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .min_w_0()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(13.))
                    .truncate()
                    .child(value),
            )
    }

    /// The daemon as a status card: a liveness dot and word, model residency,
    /// and the model names as label/value rows. Replaces the raw one-line
    /// summary that overflowed the pane.
    fn daemon_card(&self, cx: &App) -> impl IntoElement {
        let status = &self.daemon_status;
        // Magenta = alive, dim idle = not; the dot never glows (glow means live
        // signal, and a resident daemon is not one).
        let (dot, word) = if status.running {
            (rgba(theme::SIGNAL_MAGENTA | 0xFF), "Running")
        } else {
            (rgba(theme::RING_IDLE | 0x80), "Not running")
        };
        let residency = match (status.running, status.models_loaded) {
            (false, _) => None,
            (true, true) => Some("Models loaded"),
            (true, false) => Some("Loading models"),
        };
        let card = v_flex()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgba(theme::SURFACE | 0xFF))
            .p_4()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .mb_1()
                    .items_center()
                    .child(div().size(px(8.)).rounded_full().bg(dot))
                    .child(Label::new(word).font_medium())
                    .when_some(residency, |el, residency| {
                        el.child(div().flex_1()).child(
                            Label::new(residency)
                                .text_sm()
                                .text_color(cx.theme().muted_foreground),
                        )
                    }),
            );
        card.when_some(status.asr.clone(), |card, asr| {
            card.child(Self::daemon_row("Transcription model", asr, cx))
        })
        .when_some(status.llm.clone(), |card, llm| {
            card.child(Self::daemon_row("Polishing model", llm, cx))
        })
        .when_some(status.asr_backend.clone(), |card, backend| {
            let runtime = match &status.asr_device {
                Some(device) => format!("{backend} on {device}"),
                None => backend,
            };
            card.child(Self::daemon_row("Transcription runtime", runtime, cx))
        })
        .when_some(
            status.polishing_availability.clone(),
            |card, availability| {
                card.child(Self::daemon_row("Apple Intelligence", availability, cx))
            },
        )
    }

    fn close_permissions_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.permissions_sheet_open = false;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// The Permissions sheet: a backdrop over the whole window with a
    /// centered card holding both grants, their state, and the one action
    /// that fixes each. It reads the polled status, so it updates live.
    fn permissions_sheet(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let card = v_flex()
            .id("permissions-sheet")
            // Clicks on the card stay on the card; only the backdrop closes.
            .occlude()
            .track_focus(&self.permissions_focus)
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    view.close_permissions_sheet(window, cx);
                }
            }))
            .w(px(600.))
            .p_6()
            .gap_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgba(theme::SURFACE | 0xFF))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_family(theme::FONT_DISPLAY)
                            .text_2xl()
                            .font_semibold()
                            .child("Permissions"),
                    )
                    .child(
                        // A 28px square target; the kit's small ghost button
                        // is only as big as its glyph.
                        div()
                            .id("close-permissions")
                            .size(px(28.))
                            .mr(px(-6.))
                            .rounded_md()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                            .hover(|el| {
                                el.bg(rgba(theme::SURFACE_RAISED | 0xFF))
                                    .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.close_permissions_sheet(window, cx)
                            }))
                            .child(Icon::new(DiktafonIcon::CloseCircle).size_4()),
                    ),
            )
            .child(crate::permission_ui::permission_list(self.permissions, cx));
        let backdrop = div()
            .id("permissions-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(cx.theme().overlay)
            .on_click(cx.listener(|view, _, window, cx| view.close_permissions_sheet(window, cx)))
            .child(card);
        if cx.reduce_motion() {
            backdrop.into_any_element()
        } else {
            backdrop
                .with_animation(
                    "permissions-sheet-in",
                    Animation::new(std::time::Duration::from_millis(150))
                        .with_easing(gpui::ease_out_quint()),
                    |layer, delta| layer.opacity(delta),
                )
                .into_any_element()
        }
    }

    /// The running version with the outcome of Sparkle's last check, a button
    /// that opens Sparkle's window, and the automatic-check switch. A build
    /// that does not update itself shows only the version.
    fn updates_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let check = updater::status(cx).map(|status| status.read(cx).clone());
        let (detail, emphasized) = match &check {
            None => ("This build does not update itself.".to_string(), false),
            Some(UpdateCheck::Unknown) => ("Not checked yet.".to_string(), false),
            Some(UpdateCheck::UpToDate) => ("Up to date.".to_string(), false),
            Some(UpdateCheck::Available(version)) => {
                (format!("Diktafon {version} is ready to install."), true)
            }
            Some(UpdateCheck::Skipped(version)) => (format!("Version {version} skipped."), false),
        };
        let action = match &check {
            Some(UpdateCheck::Available(_)) => "Install update",
            _ => "Check for updates",
        };
        let detail_color = if emphasized {
            cx.theme().foreground
        } else {
            cx.theme().muted_foreground
        };
        let version_row = h_flex()
            .gap_6()
            .items_center()
            .justify_between()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        Label::new(format!("Version {}", env!("CARGO_PKG_VERSION"))).font_medium(),
                    )
                    .child(Label::new(detail).text_sm().text_color(detail_color)),
            )
            .when(check.is_some(), |row| {
                row.child(
                    Button::new("check-for-updates")
                        .label(action)
                        .outline()
                        .h(theme::CONTROL_HEIGHT)
                        .on_click(|_, _, cx| updater::check_for_updates(cx)),
                )
            });
        v_flex()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgba(theme::SURFACE | 0xFF))
            .p_4()
            .gap_4()
            .child(version_row)
            .when_some(updater::automatic_checks(cx), |card, enabled| {
                card.child(
                    div()
                        .pt_4()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(Self::control_row(
                            "Check for updates automatically",
                            "Once a day. You choose when to install.",
                            Switch::new("automatic-updates")
                                .large()
                                .checked(enabled)
                                .on_click(cx.listener(|_, checked: &bool, _, cx| {
                                    updater::set_automatic_checks(*checked, cx);
                                    cx.notify();
                                })),
                            cx,
                        )),
                )
            })
    }

    fn eyebrow(title: &'static str, cx: &App) -> impl IntoElement {
        div()
            .text_size(px(12.))
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child(title.to_uppercase())
    }

    /// A determinate progress line along the bottom edge of a `relative`
    /// row. `fraction` is 0 to 1.
    fn progress_line(fraction: f32) -> impl IntoElement {
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(2.))
            .bg(rgba(theme::SURFACE_RAISED | 0xFF))
            .child(
                div()
                    .h_full()
                    .w(relative(fraction.clamp(0., 1.)))
                    .bg(rgba(theme::ACCENT_TEXT | 0xFF)),
            )
    }

    fn language_row_body(
        &self,
        profile: &LanguageProfile,
        multi: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selection = profile.selection();
        let download = cx
            .global::<crate::AppServices>()
            .downloads
            .state(&selection);
        let models_dir = diktafon_protocol::models_dir();
        let download_line = |model_id: &str| {
            download.and_then(|state| model_download_line(&models_dir, &selection, model_id, state))
        };
        let transcription_description = download_line(&profile.transcription_model)
            .or_else(|| {
                self.transcription_select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| self.transcription_descriptions.get(index.row))
                    .cloned()
            })
            .unwrap_or_default();
        let has_polishers =
            !polishing_models_for(&profile.language, self.apple_available).is_empty();
        let polishing_description = download_line(&profile.polishing_model)
            .or_else(|| {
                self.polishing_select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| self.polishing_descriptions.get(index.row))
                    .cloned()
            })
            .unwrap_or_default();
        let uses_s1_prompt = has_polishers && profile.polishing_model == "s1-mini-q4-k-m";
        let uses_apple_prompt = has_polishers && profile.polishing_model == "apple-intelligence";
        let remove_lang = profile.language.clone();
        let lang_display = language_name(&profile.language).to_string();

        let mut body = v_flex()
            .p(px(16.))
            .gap(px(16.))
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(rgba(theme::BACKGROUND | 0x7A));

        if !multi {
            body = body.child(
                Self::form().child(
                    field()
                        .label("Language")
                        .child(Select::new(&self.single_language_select).large()),
                ),
            );
        }

        let transcription_block = v_flex()
            .gap(px(12.))
            .when(!multi, |el| {
                el.pt(px(14.)).border_t_1().border_color(cx.theme().border)
            })
            .child(Self::eyebrow("Transcription", cx))
            .child(
                Self::form().child(
                    field()
                        .label("Transcription model")
                        .description(transcription_description)
                        .child(Select::new(&self.transcription_select).large()),
                ),
            );

        let mut polishing_block = v_flex()
            .gap(px(12.))
            .pt(px(14.))
            .border_t_1()
            .border_color(cx.theme().border)
            .child(Self::eyebrow("Polishing", cx));

        if has_polishers {
            polishing_block = polishing_block
                .child(
                    Self::form().child(
                        field()
                            .label("Polishing model")
                            .description(polishing_description)
                            .child(Select::new(&self.polishing_select).large()),
                    ),
                )
                .when(uses_s1_prompt, |block| {
                    block.child(self.polishing_prompt(cx))
                })
                .when(uses_apple_prompt, |block| block.child(self.apple_prompt()));
        } else {
            polishing_block = polishing_block.child(
                div()
                    .px(px(14.))
                    .py(px(12.))
                    .rounded_md()
                    .bg(rgba(theme::BACKGROUND | 0xFF))
                    .border_1()
                    .border_color(cx.theme().border)
                    .text_size(px(13.))
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "{lang_display} is pasted as transcribed. Polishing is not available for this language yet."
                    )),
            );
        }

        body = body.child(transcription_block).child(polishing_block);

        if multi {
            body = body.child(
                h_flex().justify_end().child(
                    div()
                        .id(SharedString::from(format!("remove-lang-{remove_lang}")))
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .text_size(px(13.))
                        .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                        .cursor_pointer()
                        .hover(|el| {
                            el.text_color(rgba(theme::SIGNAL_RED | 0xFF))
                                .bg(rgba(theme::SIGNAL_RED | 0x1A))
                        })
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.remove_language(&remove_lang, window, cx);
                        }))
                        .child(format!("Remove {lang_display}")),
                ),
            );
        }

        body
    }

    fn models_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let multi = self.languages.len() >= 2;
        let remaining = remaining_languages(&self.languages);
        let can_add = !remaining.is_empty();

        let downloads = cx.global::<crate::AppServices>().downloads.clone();
        let models_dir = diktafon_protocol::models_dir();

        let mut stack = v_flex().gap(px(20.));

        if multi {
            stack = stack.child(Self::control_row(
                "Detect language automatically",
                "Switches while you speak. Only one language stays in memory at a time.",
                Switch::new("auto-detect")
                    .large()
                    .checked(self.auto_detect)
                    .on_click(cx.listener(|view, checked: &bool, window, cx| {
                        view.set_auto_detect(*checked, window, cx);
                    })),
                cx,
            ));
        }

        let lang_list = v_flex()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgba(theme::SURFACE | 0xFF))
            .overflow_hidden()
            .children(self.languages.iter().enumerate().map(|(index, profile)| {
                let expanded = self.expanded_lang.as_deref() == Some(profile.language.as_str());
                let code_upper = profile.language.to_uppercase();
                let name = language_name(&profile.language).to_string();
                let selection = profile.selection();
                let download = downloads.state(&selection);
                let summary = match download {
                    Some(state) => download_summary(&models_dir, &selection, state),
                    None => profile.summary_line(self.apple_available),
                };
                let summary_color = match download {
                    Some(DownloadState::Failed) => theme::SIGNAL_AMBER,
                    _ => theme::TEXT_DIM,
                };
                let download_fraction = download
                    .and_then(|state| state.percent())
                    .map(|percent| percent as f32 / 100.);
                let retry = (download == Some(DownloadState::Failed)).then(|| {
                    let downloads = downloads.clone();
                    Button::new(("retry-download", index))
                        .label("Retry")
                        .outline()
                        .small()
                        .on_click(move |_, _, cx| {
                            // The row behind the button expands on click.
                            cx.stop_propagation();
                            downloads.retry(&selection);
                        })
                });
                let toggle_code = profile.language.clone();

                v_flex()
                    .when(index > 0, |el| {
                        el.border_t_1().border_color(cx.theme().border)
                    })
                    .child(
                        h_flex()
                            .id(("lang-row", index))
                            .relative()
                            .w_full()
                            .px(px(16.))
                            .py(px(14.))
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .cursor_pointer()
                            .hover(|el| el.bg(rgba(theme::SURFACE_RAISED | 0xFF)))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.toggle_expand_language(toggle_code.clone(), window, cx);
                            }))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(px(15.))
                                                    .font_medium()
                                                    .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                                                    .child(name),
                                            )
                                            .child(Self::tag(code_upper, false)),
                                    )
                                    .child(
                                        div()
                                            .font_family(theme::FONT_MONO)
                                            .text_size(px(12.))
                                            .text_color(rgba(summary_color | 0xFF))
                                            .truncate()
                                            .child(summary),
                                    ),
                            )
                            .children(retry)
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(px(14.))
                                .text_color(rgba(theme::TEXT_FAINT | 0xFF)),
                            )
                            .children(download_fraction.map(Self::progress_line)),
                    )
                    .when(expanded, |row| {
                        row.child(self.language_row_body(profile, multi, cx))
                    })
            }));

        let settings_entity = cx.entity().downgrade();
        let add_button = Button::new("add-language-btn")
            .label("Add language")
            .outline()
            .h(theme::CONTROL_HEIGHT)
            .disabled(!can_add);

        let add_block =
            h_flex().child(if can_add {
                Popover::new("add-language-popover")
                    .p(px(6.))
                    .trigger(add_button)
                    .content(move |_, _window, cx| {
                        let remaining = remaining.clone();
                        let settings_entity = settings_entity.clone();
                        div()
                            .id("add-language-picker")
                            .w(px(228.))
                            .max_h(px(220.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(remaining.into_iter().enumerate().map(
                                |(index, (code, name))| {
                                    let settings_entity = settings_entity.clone();
                                    Self::menu_item(("pick-add-lang", index), name)
                                        .on_click(cx.listener(move |popover, _, window, cx| {
                                            popover.dismiss(window, cx);
                                            let _ = settings_entity.update(cx, |view, cx| {
                                                view.add_language(code, window, cx);
                                            });
                                        }))
                                        .child(
                                            div()
                                                .font_family(theme::FONT_MONO)
                                                .text_size(px(11.))
                                                .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                                                .child(code.to_uppercase()),
                                        )
                                },
                            ))
                    })
                    .into_any_element()
            } else {
                add_button.into_any_element()
            });

        stack.child(lang_list).child(add_block)
    }

    fn advanced_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_8()
            .child(Self::control_row(
                "Permissions",
                self.permissions.summary(),
                Button::new("review-permissions")
                    .label("Review…")
                    .outline()
                    .h(theme::CONTROL_HEIGHT)
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.permissions_sheet_open = true;
                        view.permissions_focus.focus(window, cx);
                        cx.notify();
                    })),
                cx,
            ))
            .child(
                Self::form().child(
                    field()
                        .label("Unload models when idle")
                        .description(
                            "Frees memory between dictations. The next one starts a moment slower while models reload.",
                        )
                        .child(Select::new(&self.idle_select).large()),
                ),
            )
            .child(Self::form().child(field().label("Daemon").child(self.daemon_card(cx))))
            .child(Self::form().child(field().label("Updates").child(self.updates_card(cx))))
            .child(
                h_flex().child(
                    Button::new("open-third-party-notices")
                        .label("Third-party notices")
                        .link()
                        .small()
                        .on_click(|_, _, _| {
                            if let Err(error) = open_third_party_notices() {
                                eprintln!("opening third-party notices failed: {error}");
                            }
                        }),
                ),
            )
    }

    fn day_header(label: &str, first: bool, cx: &App) -> impl IntoElement {
        div()
            .when(!first, |el| el.pt(px(20.)))
            .pb(px(4.))
            .px(px(10.))
            .text_size(px(13.))
            .font_medium()
            .text_color(cx.theme().muted_foreground)
            .child(SharedString::from(label.to_string()))
    }

    /// A mono tag for a short technical value such as a language code.
    /// `sunken` is for a tag on a raised surface or a hover-raised row.
    fn tag(text: impl Into<SharedString>, sunken: bool) -> Div {
        let ground = if sunken {
            theme::SURFACE
        } else {
            theme::SURFACE_RAISED
        };
        div()
            .flex_none()
            .font_family(theme::FONT_MONO)
            .text_size(px(11.))
            .text_color(rgba(theme::TEXT_DIM | 0xFF))
            .bg(rgba(ground | 0xFF))
            .border_1()
            .border_color(rgba(theme::HAIRLINE | 0x22))
            .rounded(px(4.))
            .px(px(6.))
            .py(px(1.))
            .child(text.into())
    }

    /// One 32px choice in a popover menu. Callers add the click handler and
    /// an optional trailing child.
    fn menu_item(id: (&'static str, usize), label: impl Into<SharedString>) -> Stateful<Div> {
        div()
            .id(id)
            .w_full()
            .h(px(32.))
            .px(px(10.))
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(13.))
            .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
            .cursor_pointer()
            .hover(|el| el.bg(rgba(theme::RAISED_HOVER | 0xFF)))
            .child(label.into())
    }

    /// A 28px History row icon button. `active` tints it the polishing
    /// magenta, `danger` turns the hover red, `accent` paints it the action
    /// accent for the primary row decision.
    fn history_button(
        id: (&'static str, usize),
        icon: impl Into<Icon>,
        active: bool,
        danger: bool,
        accent: bool,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .size(px(28.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .text_color(if active {
                rgba(theme::SIGNAL_MAGENTA | 0xFF)
            } else if accent {
                rgba(theme::ACCENT_TEXT | 0xFF)
            } else {
                rgba(theme::TEXT_FAINT | 0xFF)
            })
            .hover(|el| {
                let hovered = if accent {
                    el.bg(rgba(theme::ACCENT | 0x2E))
                        .text_color(rgba(theme::ACCENT_TEXT | 0xFF))
                } else {
                    el.bg(rgba(theme::HAIRLINE | 0x22))
                        .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                };
                if danger {
                    hovered.text_color(rgba(theme::SIGNAL_RED | 0xFF))
                } else {
                    hovered
                }
            })
            .child(Icon::new(icon).small())
    }

    fn rerun_caption(rerun: &Rerun) -> String {
        let asr = model_short_name(&rerun.asr_model);
        match &rerun.polishing_model {
            Some(polishing_model) => format!("{asr} + {}", model_short_name(polishing_model)),
            None => asr,
        }
    }

    /// Word-level diff of the rerun against the original: rerun-side words
    /// the original does not have are flagged, so differences pop without
    /// reading both texts twice.
    fn diff_tokens(original: &str, rerun: &str) -> Vec<(String, bool)> {
        let a: Vec<&str> = original.split_whitespace().collect();
        let b: Vec<&str> = rerun.split_whitespace().collect();
        let mut lcs = vec![vec![0; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                lcs[i][j] = if a[i] == b[j] {
                    lcs[i + 1][j + 1] + 1
                } else {
                    lcs[i + 1][j].max(lcs[i][j + 1])
                };
            }
        }
        let mut out = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            if a[i] == b[j] {
                out.push((b[j].to_string(), false));
                i += 1;
                j += 1;
            } else if lcs[i + 1][j] >= lcs[i][j + 1] {
                i += 1;
            } else {
                out.push((b[j].to_string(), true));
                j += 1;
            }
        }
        while j < b.len() {
            out.push((b[j].to_string(), true));
            j += 1;
        }
        out
    }

    /// Play `name`, or stop it when it is the one playing. Failures report in
    /// the notice; the row keeps whatever state shows the truth.
    fn toggle_playback(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.history.playing.as_deref() == Some(name) {
            self.history.player.stop();
            self.history.playing = None;
            return;
        }
        let Some(path) = crate::recordings::path(name) else {
            self.set_notice("Audio file is missing.".into(), cx);
            return;
        };
        match self.history.player.play(&path) {
            Ok(()) => {
                self.history.playing = Some(name.to_string());
                self.history.notice = None;
            }
            Err(e) => self.set_notice(format!("Could not play the recording: {e:#}"), cx),
        }
    }

    /// Rerun the entry's retained clip through `language`'s models.
    /// Single-flight; the original result is never touched and neither
    /// history nor audio is written. Every outcome reports in place.
    fn retranscribe(&mut self, entry_ix: usize, language: String, cx: &mut Context<Self>) {
        let Some(entry) = self.history.entries.get(entry_ix).cloned() else {
            return;
        };
        let Some(name) = entry.recording.clone() else {
            return;
        };
        if self.history.working.is_some() {
            self.set_notice("A rerun is already in progress.".into(), cx);
            return;
        }
        if self.history.playing.as_deref() == Some(&name) {
            self.history.player.stop();
            self.history.playing = None;
        }
        let Some(path) = crate::recordings::path(&name) else {
            self.set_notice("Audio file is missing.".into(), cx);
            return;
        };
        let samples = match crate::recordings::samples(&path) {
            Ok(samples) => samples,
            Err(e) => {
                self.set_notice(format!("Could not read the recording: {e:#}"), cx);
                return;
            }
        };
        let Some(profile) = self.settings.lock().unwrap().profile(&language).cloned() else {
            self.set_notice(
                format!("{} is no longer set up.", language_name(&language)),
                cx,
            );
            return;
        };
        let downloads = &cx.global::<crate::AppServices>().downloads;
        if let Some(state) = downloads.state(&profile.selection()) {
            self.set_notice(crate::session::unready_message(&language, state), cx);
            return;
        }
        let mut config = self.settings.lock().unwrap().session_for(&profile);
        config.no_history = true;
        config.recording = String::new();
        let models = SessionSettings::models_for(profile);
        let (asr_model, polishing_model) = (models.transcription.clone(), models.polishing.clone());
        let Some(reply_rx) = self.reprocess.request(samples, config, models) else {
            self.set_notice("Dictation client is gone.".into(), cx);
            return;
        };
        self.history.working = Some(name.clone());
        cx.notify();
        cx.spawn(async move |view, cx| {
            let answer = cx
                .background_executor()
                .spawn(async move { reply_rx.recv() })
                .await;
            let _ = view.update(cx, |view: &mut Self, cx| {
                // A delete or reload may have cleared the working state;
                // only the matching rerun may claim the answer.
                if view.history.working.as_deref() != Some(&name) {
                    return;
                }
                view.history.working = None;
                match answer {
                    Ok(Ok(result)) if !result.polished.trim().is_empty() => {
                        view.history.reruns.insert(
                            name.clone(),
                            Rerun {
                                text: result.polished,
                                raw: result.raw,
                                language: language.clone(),
                                asr_model: asr_model.clone(),
                                polishing_model: result
                                    .polish_ms
                                    .is_some()
                                    .then(|| polishing_model.clone()),
                            },
                        );
                    }
                    Ok(Ok(_)) => {
                        view.set_notice("The rerun came back empty.".into(), cx);
                    }
                    Ok(Err(reason)) => {
                        view.set_notice(reason, cx);
                    }
                    Err(_) => {
                        view.set_notice("Retranscription was interrupted.".into(), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Accept the rerun: copy its text for use elsewhere and dismiss the
    /// card. The original history entry is left untouched.
    fn accept_rerun(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(entry) = self
            .history
            .entries
            .iter()
            .find(|entry| entry.recording.as_deref() == Some(name))
            .cloned()
        else {
            return;
        };
        let Some(rerun) = self.history.reruns.remove(name) else {
            return;
        };
        let mut adopted = entry.clone();
        adopted.raw = rerun.raw.clone();
        adopted.polished = rerun.text.clone();
        adopted.transcription_model = Some(rerun.asr_model.clone());
        adopted.polishing_model = rerun.polishing_model.clone();
        adopted.language = Some(rerun.language.clone());
        match diktafon_protocol::history::replace_matching(
            &diktafon_protocol::history::path(),
            &entry,
            adopted,
        ) {
            Ok(true) => {
                self.history.reload();
                cx.write_to_clipboard(ClipboardItem::new_string(rerun.text));
                self.set_notice("Rerun accepted. Copied to clipboard.".into(), cx);
            }
            Ok(false) => {
                self.set_notice("Dictation is already gone.".into(), cx);
            }
            Err(e) => {
                self.set_notice(format!("Could not update history: {e:#}"), cx);
            }
        }
    }

    /// Dismiss the rerun without using it. Silent: the disappearing card is
    /// the feedback.
    fn reject_rerun(&mut self, name: &str) {
        self.history.reruns.remove(name);
    }

    /// Delete the whole dictation: its retained audio, if any, then its
    /// history line. Audio goes first, so a half-failure leaves a transcript
    /// with a gracefully handled dangling reference rather than an orphaned
    /// clip. Either failure keeps the row and reports in the notice.
    fn delete_entry(&mut self, entry_ix: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.history.entries.get(entry_ix).cloned() else {
            return;
        };
        if self.history.working.is_some() {
            self.set_notice("Wait for the rerun to finish.".into(), cx);
            return;
        }
        if self.history.playing == entry.recording {
            self.history.player.stop();
            self.history.playing = None;
        }
        if let Some(name) = entry.recording.as_deref()
            && let Err(e) = crate::recordings::delete(name)
        {
            self.set_notice(format!("Could not delete the recording: {e:#}"), cx);
            return;
        }
        match diktafon_protocol::history::remove_matching(
            &diktafon_protocol::history::path(),
            &entry,
        ) {
            Ok(true) => {
                self.history.reload();
                self.set_notice("Dictation deleted.".into(), cx);
            }
            Ok(false) => {
                self.history.reload();
                self.set_notice("Dictation is already gone.".into(), cx);
            }
            Err(e) => self.set_notice(format!("Could not delete the dictation: {e:#}"), cx),
        }
    }

    /// Show transient feedback under the list, cleared after a few seconds
    /// like the copy flash. Only the latest notice survives: a stale timer
    /// for an older one must not clear its replacement.
    fn set_notice(&mut self, text: String, cx: &mut Context<Self>) {
        self.history.notice = Some(text.clone());
        cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(2500))
                .await;
            let _ = view.update(cx, |view: &mut Self, cx| {
                if view.history.notice.as_deref() == Some(&text) {
                    view.history.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The rerun button. With one language it reruns at once; with more it
    /// opens a menu asking which language the dictation should have been.
    fn rerun_control(
        &self,
        entry_ix: usize,
        working: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let used = self.history.entries[entry_ix].language.as_deref();
        let choices = rerun_choices(&self.languages, used);
        if let [only] = choices.as_slice() {
            let language = only.language.clone();
            return Self::history_button(
                ("retranscribe", entry_ix),
                DiktafonIcon::Restart,
                working,
                false,
                false,
            )
            .on_click(cx.listener(move |view, _, _, cx| {
                view.retranscribe(entry_ix, language.clone(), cx);
                cx.notify();
            }))
            .into_any_element();
        }
        let settings_entity = cx.entity().downgrade();
        let choices = Arc::new(choices);
        Popover::new(("rerun-menu", entry_ix))
            .p(px(6.))
            .trigger(RerunTrigger {
                entry_ix,
                lit: working,
            })
            .content(move |_, _window, cx| {
                let settings_entity = settings_entity.clone();
                v_flex()
                    .w(px(200.))
                    .gap(px(2.))
                    .children(choices.iter().enumerate().map(|(index, choice)| {
                        let settings_entity = settings_entity.clone();
                        let language = choice.language.clone();
                        Self::menu_item(("rerun-in", index), choice.label.clone())
                            .on_click(cx.listener(move |popover, _, window, cx| {
                                popover.dismiss(window, cx);
                                let language = language.clone();
                                let _ = settings_entity.update(cx, |view, cx| {
                                    view.retranscribe(entry_ix, language, cx);
                                    cx.notify();
                                });
                            }))
                            .when(choice.used, |el| {
                                el.child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                                        .child("used"),
                                )
                            })
                    }))
            })
            .into_any_element()
    }

    fn history_row(&self, entry_ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let entry = &self.history.entries[entry_ix];
        let copied = self.history.copied == Some(entry_ix);
        let copy_text = entry.polished.clone();
        // Play pairs with the clip; delete removes the whole dictation, so
        // every row gets one — transcript-only entries are deletable too,
        // and a missing file leaves copy and delete.
        let play_name = entry
            .recording
            .clone()
            .filter(|name| crate::recordings::exists(name));
        let playing = play_name
            .as_deref()
            .is_some_and(|name| self.history.playing.as_deref() == Some(name));
        let rerun = entry
            .recording
            .as_deref()
            .and_then(|name| self.history.reruns.get(name))
            .cloned();
        // A rerun in flight replaces the row's result display until it lands;
        // the stale text would read as the answer meanwhile.
        let working_here = entry
            .recording
            .as_deref()
            .is_some_and(|name| self.history.working.as_deref() == Some(name));
        let rerun = rerun.filter(|_| !working_here);
        ListItem::new(("dictation", entry_ix))
            .px(px(10.))
            .py(px(10.))
            .rounded(px(8.))
            .child(
                h_flex()
                    .items_start()
                    .gap(px(14.))
                    .w_full()
                    .child(
                        v_flex()
                            .w(px(40.))
                            .flex_none()
                            .items_start()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                                    .child(local_time(&entry.at)),
                            )
                            .when_some(entry.language.as_deref(), |el, language| {
                                el.child(Self::tag(language.to_uppercase(), true))
                            }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .line_height(relative(1.5))
                                    .line_clamp(2)
                                    .child(SharedString::from(entry.polished.clone())),
                            )
                            .child(
                                h_flex()
                                    .gap(px(2.))
                                    .items_center()
                                    .when_some(play_name.clone(), |el, name| {
                                        el.child(
                                            Self::history_button(
                                                ("play", entry_ix),
                                                if playing {
                                                    DiktafonIcon::Pause
                                                } else {
                                                    DiktafonIcon::Play
                                                },
                                                playing,
                                                false,
                                                false,
                                            )
                                            .on_click(
                                                cx.listener(move |view, _, _, cx| {
                                                    view.toggle_playback(&name, cx);
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                    })
                                    .when_some(play_name, |el, name| {
                                        let working =
                                            self.history.working.as_deref() == Some(&name);
                                        el.child(self.rerun_control(entry_ix, working, cx))
                                    })
                                    .child(
                                        div()
                                            .id(("copy", entry_ix))
                                            .size(px(28.))
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(6.))
                                            .text_color(if copied {
                                                rgba(theme::SIGNAL_MAGENTA | 0xFF)
                                            } else {
                                                rgba(theme::TEXT_FAINT | 0xFF)
                                            })
                                            .hover(|el| {
                                                el.bg(rgba(theme::HAIRLINE | 0x22))
                                                    .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                                            })
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_text.clone(),
                                                ));
                                                view.history.copied = Some(entry_ix);
                                                cx.notify();
                                                cx.spawn(async move |view, cx| {
                                                    cx.background_executor()
                                                        .timer(std::time::Duration::from_millis(
                                                            1500,
                                                        ))
                                                        .await;
                                                    let _ =
                                                        view.update(cx, |view: &mut Self, cx| {
                                                            if view.history.copied == Some(entry_ix)
                                                            {
                                                                view.history.copied = None;
                                                                cx.notify();
                                                            }
                                                        });
                                                })
                                                .detach();
                                            }))
                                            .child(
                                                Icon::new(if copied {
                                                    DiktafonIcon::Check
                                                } else {
                                                    DiktafonIcon::Copy
                                                })
                                                .small(),
                                            ),
                                    )
                                    .child(
                                        Self::history_button(
                                            ("delete", entry_ix),
                                            DiktafonIcon::TrashBin,
                                            false,
                                            true,
                                            false,
                                        )
                                        .on_click(
                                            cx.listener(move |view, _, _, cx| {
                                                view.delete_entry(entry_ix, cx);
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            .when(working_here, |el| {
                                el.child(
                                    div()
                                        .mt(px(8.))
                                        .py(px(12.))
                                        .px(px(14.))
                                        .rounded(px(8.))
                                        .bg(rgba(theme::SURFACE | 0xFF))
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .text_color(cx.theme().muted_foreground)
                                                .child("Retranscribing…"),
                                        )
                                        .child(
                                            v_flex()
                                                .mt(px(8.))
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .h(px(14.))
                                                        .rounded(px(4.))
                                                        .bg(rgba(theme::SURFACE_RAISED | 0xFF)),
                                                )
                                                .child(
                                                    div()
                                                        .h(px(14.))
                                                        .rounded(px(4.))
                                                        .bg(rgba(theme::SURFACE_RAISED | 0xFF)),
                                                ),
                                        ),
                                )
                            })
                            .when_some(rerun, |el, rerun| {
                                let caption = SharedString::from(Self::rerun_caption(&rerun));
                                let words = Self::diff_tokens(&entry.polished, &rerun.text);
                                el.child(
                                    div()
                                        .mt(px(8.))
                                        .py(px(12.))
                                        .px(px(14.))
                                        .rounded(px(8.))
                                        .bg(rgba(theme::SURFACE | 0xFF))
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .text_size(px(15.))
                                                .line_height(relative(1.5))
                                                .children(words.into_iter().map(
                                                    |(word, changed)| {
                                                        div()
                                                            .when(changed, |el| {
                                                                el.bg(rgba(
                                                                    theme::SIGNAL_GREEN | 0x38,
                                                                ))
                                                                .rounded(px(3.))
                                                                .px(px(1.))
                                                            })
                                                            .child(SharedString::from(format!(
                                                                "{word}\u{a0}"
                                                            )))
                                                    },
                                                )),
                                        )
                                        .child(
                                            h_flex()
                                                .mt(px(8.))
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    h_flex()
                                                        .gap(px(8.))
                                                        .items_center()
                                                        .text_size(px(13.))
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(Self::tag(
                                                            rerun.language.to_uppercase(),
                                                            true,
                                                        ))
                                                        .child(caption),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap(px(2.))
                                                        .items_center()
                                                        .child(
                                                            Self::history_button(
                                                                ("accept-rerun", entry_ix),
                                                                DiktafonIcon::Check,
                                                                false,
                                                                false,
                                                                true,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |view, _, _, cx| {
                                                                    // Reborrowed per click: the map
                                                                    // may have changed since render.
                                                                    if let Some(name) = view
                                                                        .history
                                                                        .entries
                                                                        .get(entry_ix)
                                                                        .and_then(|entry| {
                                                                            entry.recording.clone()
                                                                        })
                                                                    {
                                                                        view.accept_rerun(
                                                                            &name, cx,
                                                                        );
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            Self::history_button(
                                                                ("reject-rerun", entry_ix),
                                                                DiktafonIcon::X,
                                                                false,
                                                                true,
                                                                false,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |view, _, _, cx| {
                                                                    if let Some(name) = view
                                                                        .history
                                                                        .entries
                                                                        .get(entry_ix)
                                                                        .and_then(|entry| {
                                                                            entry.recording.clone()
                                                                        })
                                                                    {
                                                                        view.reject_rerun(&name);
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                        ),
                                                ),
                                        ),
                                )
                            }),
                    ),
            )
    }

    fn history_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        for (label, rows) in self.history.days.clone() {
            let first = items.is_empty();
            items.push(Self::day_header(&label, first, cx).into_any_element());
            for entry_ix in rows {
                items.push(self.history_row(entry_ix, cx).into_any_element());
            }
        }

        let body: gpui::AnyElement = if items.is_empty() {
            let text = if self.history.entries.is_empty() {
                "No dictations yet"
            } else {
                "No matches"
            };
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_size(px(15.))
                .text_color(cx.theme().muted_foreground)
                .child(text)
                .into_any_element()
        } else {
            v_flex().gap(px(6.)).children(items).into_any_element()
        };

        v_flex()
            .size_full()
            .gap(px(20.))
            .child(Input::new(&self.history_search).large().cleanable(true))
            .child(
                div()
                    .id("history-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .when_some(self.history.notice.clone(), |el, text| {
                el.child(
                    div()
                        .px(px(2.))
                        .text_size(px(13.))
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(text)),
                )
            })
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let section = self.section;
        let theme = cx.theme();
        let sidebar = v_flex()
            .w(px(200.))
            .h_full()
            .flex_shrink_0()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            // Clears the traffic lights floating over the sidebar's top-left.
            .pt(px(48.))
            .px_3()
            .gap_1p5()
            .child(Self::brand_row(cx))
            .children({
                let mut items = Vec::new();
                for entry in Section::ALL {
                    items.push(self.nav_item(entry, cx).into_any_element());
                }
                items
            });

        let pane: gpui::AnyElement = match section {
            Section::General => self.general_pane(cx).into_any_element(),
            Section::Models => self.models_pane(cx).into_any_element(),
            Section::History => self.history_pane(cx).into_any_element(),
            Section::Advanced => self.advanced_pane(cx).into_any_element(),
        };

        h_flex()
            .size_full()
            .relative()
            .track_focus(&self.focus_handle)
            .bg(cx.theme().background)
            .on_action(cx.listener(|view, _: &crate::CloseWindow, window, cx| {
                view.save(window, cx);
                window.remove_window();
            }))
            .child(sidebar)
            .child(
                v_flex()
                    .flex_1()
                    // Without a min width the long descriptions push the pane
                    // past the window's right edge.
                    .min_w_0()
                    .h_full()
                    .p_8()
                    .child(
                        div()
                            .font_family(theme::FONT_DISPLAY)
                            .text_2xl()
                            .font_semibold()
                            .child(section.title()),
                    )
                    // Panes are taller than the fixed window; without this the
                    // last field is simply cut off.
                    .child(
                        div()
                            .id("pane-scroll")
                            .mt_8()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(pane),
                    ),
            )
            .when(self.permissions_sheet_open, |el| {
                el.child(self.permissions_sheet(cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::catalog;

    #[test]
    fn diff_flags_only_rerun_side_changes() {
        let unchanged = SettingsWindow::diff_tokens("a b c", "a b c");
        assert!(unchanged.iter().all(|(_, changed)| !changed));

        // "anodamone" splits into two words; both flag, neighbours do not.
        let fixed = SettingsWindow::diff_tokens("keep anodamone removal", "keep a daemon removal");
        let changed: Vec<&str> = fixed
            .iter()
            .filter(|(_, changed)| *changed)
            .map(|(word, _)| word.as_str())
            .collect();
        assert_eq!(changed, vec!["a", "daemon"]);

        // Trailing additions flag; empty reruns flag nothing.
        let appended = SettingsWindow::diff_tokens("a b", "a b c d");
        assert_eq!(
            appended.iter().filter(|(_, c)| *c).count(),
            2,
            "{appended:?}"
        );
        assert!(
            SettingsWindow::diff_tokens("a b", "")
                .iter()
                .all(|(_, c)| !c)
        );
    }

    #[test]
    fn model_names_fall_back_to_ids() {
        assert_eq!(
            model_short_name("canary-1b-flash-q5-k-m"),
            "Canary 1B Flash"
        );
        assert_eq!(model_short_name("no-such-model"), "no-such-model");
    }

    #[test]
    fn a_chord_matches_however_it_was_spelled() {
        let option_tab = crate::config::parse_hotkey("alt+tab").unwrap();
        assert!(is_chord("option+Tab", option_tab));
        assert!(!is_chord("alt+space", option_tab));
        assert!(!is_chord("garbage", option_tab));
    }

    #[test]
    fn rerun_choices_offer_every_language_and_mark_the_one_used() {
        let languages = [
            LanguageProfile::default_for("en"),
            LanguageProfile::default_for("hr"),
        ];
        let choices = rerun_choices(&languages, Some("en"));
        let labels: Vec<(&str, bool)> = choices
            .iter()
            .map(|choice| (choice.label.as_str(), choice.used))
            .collect();
        assert_eq!(
            labels,
            [("Rerun in English", true), ("Rerun in Croatian", false)]
        );
        assert_eq!(choices[1].language, "hr");

        // An entry older than the language field marks nothing.
        assert!(
            rerun_choices(&languages, None)
                .iter()
                .all(|choice| !choice.used)
        );
    }

    #[test]
    fn every_catalog_transcription_language_has_a_name() {
        let transcription_models = catalog()
            .models
            .iter()
            .filter(|model| model.category == "transcription");
        for model in transcription_models {
            for language in &model.languages {
                assert!(
                    LANGUAGES.iter().any(|(code, _)| code == language),
                    "{} lists {language} without a display name",
                    model.id
                );
            }
        }
    }

    #[test]
    fn every_polisher_lists_named_languages() {
        let polishers = catalog()
            .models
            .iter()
            .filter(|model| model.category == "polishing");
        for model in polishers {
            assert!(
                !model.languages.is_empty(),
                "{} lists no languages",
                model.id
            );
            for language in &model.languages {
                assert!(
                    LANGUAGES.iter().any(|(code, _)| code == language),
                    "{} lists {language} without a display name",
                    model.id
                );
            }
        }
    }

    #[test]
    fn polishing_options_filter_by_language_and_append_off() {
        let en = polishing_options_for("en", diktafon_protocol::DEFAULT_POLISHING_MODEL, true);
        assert!(en.ids.iter().any(|id| id == "s1-mini-q4-k-m"));
        assert!(en.ids.iter().any(|id| id == "apple-intelligence"));
        assert!(
            !en.ids
                .iter()
                .any(|id| id == "diktafon-polisher-hr-1-q5-k-m")
        );
        assert_eq!(en.ids.last().map(String::as_str), Some(NO_POLISHING_MODEL));
        assert_eq!(en.labels.last().map(AsRef::as_ref), Some("Off"));

        let hr = polishing_options_for("hr", diktafon_protocol::CROATIAN_POLISHING_MODEL, true);
        assert_eq!(
            hr.ids,
            vec![
                diktafon_protocol::CROATIAN_POLISHING_MODEL.to_string(),
                NO_POLISHING_MODEL.to_string()
            ]
        );

        let de = polishing_options_for("de", NO_POLISHING_MODEL, true);
        assert!(de.ids.is_empty());
    }

    fn empty_models_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dkt-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn put_on_disk(models_dir: &std::path::Path, model_id: &str) {
        let model = catalog().models.iter().find(|m| m.id == model_id).unwrap();
        for file in &model.files {
            let path = models_dir.join(&file.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
        }
    }

    #[test]
    fn a_language_row_summarizes_what_is_left_to_download() {
        let models_dir = empty_models_dir("summary");
        let selection = LanguageProfile::default_for("hr").selection();
        let halfway = DownloadState::Downloading {
            downloaded_bytes: 594_000_000,
            total_bytes: 1_414_662_208,
        };
        assert_eq!(
            download_summary(&models_dir, &selection, halfway),
            "Downloading 41% · 594 MB of 1.41 GB"
        );
        assert_eq!(
            download_summary(&models_dir, &selection, DownloadState::Failed),
            "Download failed. Check your connection."
        );
        assert_eq!(
            download_summary(&models_dir, &selection, DownloadState::Waiting),
            "Waiting to download · 1.41 GB"
        );

        put_on_disk(&models_dir, &selection.polishing);
        assert_eq!(
            download_summary(&models_dir, &selection, DownloadState::Waiting),
            "Waiting to download · 837 MB"
        );
    }

    #[test]
    fn each_missing_model_reports_its_own_share_of_the_download() {
        let models_dir = empty_models_dir("share");
        let selection = LanguageProfile::default_for("hr").selection();
        let (transcription, polishing) = (&selection.transcription, &selection.polishing);
        let line = |model_id: &str, downloaded_bytes: u64| {
            let state = DownloadState::Downloading {
                downloaded_bytes,
                total_bytes: 1_414_662_208,
            };
            model_download_line(&models_dir, &selection, model_id, state)
        };
        let some = |text: &str| Some(text.to_string());

        assert_eq!(
            line(transcription, 312_000_000),
            some("Downloading 312 MB of 837 MB")
        );
        assert_eq!(
            line(polishing, 312_000_000),
            some("Waiting to download · 578 MB")
        );
        assert_eq!(
            model_download_line(&models_dir, &selection, polishing, DownloadState::Failed),
            some("Not downloaded · 578 MB")
        );

        put_on_disk(&models_dir, transcription);
        assert_eq!(line(transcription, 936_664_032), None);
        assert_eq!(
            line(polishing, 936_664_032),
            some("Downloading 100 MB of 578 MB")
        );
    }

    #[test]
    fn remaining_languages_excludes_configured_profiles() {
        let configured = vec![
            LanguageProfile::default_for("en"),
            LanguageProfile::default_for("hr"),
        ];
        let remaining = remaining_languages(&configured);
        assert!(
            !remaining
                .iter()
                .any(|(code, _)| *code == "en" || *code == "hr")
        );
        assert!(remaining.iter().any(|(code, _)| *code == "de"));
    }

    #[test]
    fn all_language_options_preserve_order_and_select_current() {
        let (codes, labels, selected) = all_language_options("hr");
        assert_eq!(codes[selected], "hr");
        assert_eq!(labels[selected].as_ref(), "Croatian (HR)");
    }

    #[test]
    fn microphone_rows_keep_a_disconnected_choice_selectable() {
        let connected = vec!["MacBook Pro Microphone".to_string()];
        let (names, labels, selected) = microphone_options(&connected, "");
        assert_eq!(names, vec!["", "MacBook Pro Microphone"]);
        assert_eq!(labels[0].as_ref(), SYSTEM_DEFAULT_INPUT);
        assert_eq!(selected, 0);

        let (names, labels, selected) = microphone_options(&connected, "AirPods");
        assert_eq!(names[2], "AirPods");
        assert_eq!(labels[2].as_ref(), "AirPods (not connected)");
        assert_eq!(selected, 2);

        let (_, labels, selected) = microphone_options(&connected, "MacBook Pro Microphone");
        assert_eq!(labels.len(), 2);
        assert_eq!(selected, 1);
    }

    #[test]
    fn apple_intelligence_is_only_offered_when_available() {
        let unavailable =
            polishing_options_for("en", diktafon_protocol::DEFAULT_POLISHING_MODEL, false).ids;
        assert!(!unavailable.iter().any(|id| id == "apple-intelligence"));

        let available =
            polishing_options_for("en", diktafon_protocol::DEFAULT_POLISHING_MODEL, true).ids;
        assert!(available.iter().any(|id| id == "apple-intelligence"));
    }

    #[test]
    fn model_descriptions_are_brief() {
        let descriptions =
            transcription_options_for("en", diktafon_protocol::DEFAULT_TRANSCRIPTION_MODEL)
                .descriptions;
        assert!(
            descriptions
                .iter()
                .all(|description| !description.contains(';')
                    && description.split_whitespace().count() <= 6)
        );

        let ModelOptions {
            ids, descriptions, ..
        } = polishing_options_for("en", "apple-intelligence", true);
        let apple = ids
            .iter()
            .position(|id| id == "apple-intelligence")
            .unwrap();
        assert_eq!(descriptions[apple], "Built into macOS. No download.");
    }
}
