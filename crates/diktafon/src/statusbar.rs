//! Menu bar presence: the app is otherwise invisible when idle and
//! unquittable without pkill. An NSStatusItem whose icon tracks the phase,
//! toggling a GPUI Signal popover anchored below the status item button.

use crate::config::{AUTO_LANGUAGE, SessionSettings, language_name, model_short_name};
use crate::dictation::{Dictation, Phase};
use crate::icons::DiktafonIcon;
use crate::mark;
use crate::theme;
use chrono::Local;
use diktafon_protocol::history::HistoryEntry;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowKind, WindowOptions, div, point, prelude::FluentBuilder, px, rgba, size,
};
use gpui_component::Icon;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSEvent, NSEventMask, NSEventType, NSImage, NSScreen, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSView, NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::OnceCell;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const POPOVER_WIDTH: f64 = 288.0;
const POPOVER_GAP: f64 = 6.0;
const SCREEN_EDGE_MARGIN: f64 = 8.0;
const COPY_DISMISS_DELAY: Duration = Duration::from_millis(450);
const ESCAPE_KEYCODE: u16 = 53;

// Exact vertical budget so the transparent PopUp window fits the card tightly
// without clipping the bottom border or leaving dead transparent area.
const FRAME_CHROME_HEIGHT: f64 = 14.0;
const STATUS_HEADER_HEIGHT: f64 = 24.0;
const COPY_CARD_TOP_MARGIN: f64 = 8.0;
const COPY_CARD_HEIGHT: f64 = 56.0;
const LANG_BLOCK_TOP_MARGIN: f64 = 14.0;
const LANG_LABEL_HEIGHT: f64 = 18.0;
const LANG_BLOCK_GAP: f64 = 2.0;
const LANG_ROW_HEIGHT: f64 = 30.0;
const LANG_ROW_GAP: f64 = 2.0;
const LANG_LIST_MAX_HEIGHT: f64 = 180.0;
const FOOTER_TOP_MARGIN: f64 = 12.0;
const FOOTER_TOP_MARGIN_WITH_LANG: f64 = 16.0;
const FOOTER_ROW_HEIGHT: f64 = 30.0;
const FOOTER_ROW_GAP: f64 = 1.0;

#[derive(Clone, Copy)]
enum MenuAction {
    TogglePopover,
    DismissPopover,
    OpenSettings,
    CheckForUpdates,
    Quit,
}

struct ControllerIvars {
    actions: UnboundedSender<MenuAction>,
    status_item: OnceCell<Retained<NSStatusItem>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ControllerIvars]
    struct MenuController;

    unsafe impl NSObjectProtocol for MenuController {}

    impl MenuController {
        #[unsafe(method(togglePopover:))]
        fn toggle_popover(&self, _sender: &AnyObject) {
            let _ = self.ivars().actions.unbounded_send(MenuAction::TogglePopover);
        }
    }
);

impl MenuController {
    fn new(mtm: MainThreadMarker, actions: UnboundedSender<MenuAction>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ControllerIvars {
            actions,
            status_item: OnceCell::new(),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn set_phase(&self, phase: Phase) {
        if let Some(item) = self.ivars().status_item.get()
            && let Some(button) = item.button(self.mtm())
        {
            button.setImage(Some(&mark_icon(phase)));
        }
    }

    fn set_highlighted(&self, highlighted: bool) {
        if let Some(item) = self.ivars().status_item.get()
            && let Some(button) = item.button(self.mtm())
        {
            button.highlight(highlighted);
        }
    }

    fn button_geometry(&self) -> Option<(NSRect, NSRect, f64)> {
        let mtm = self.mtm();
        let window = self.ivars().status_item.get()?.button(mtm)?.window()?;
        let button_frame = window.frame();
        let screens = NSScreen::screens(mtm);
        let primary_height = screens.iter().next()?.frame().size.height;
        let screen = window
            .screen()
            .or_else(|| {
                let center = NSPoint::new(
                    button_frame.origin.x + button_frame.size.width / 2.0,
                    button_frame.origin.y + button_frame.size.height / 2.0,
                );
                screens.iter().find(|s| point_in_rect(center, s.frame()))
            })
            .or_else(|| screens.iter().next())?;
        Some((button_frame, screen.frame(), primary_height))
    }
}

fn point_in_rect(point: NSPoint, rect: NSRect) -> bool {
    point.x >= rect.origin.x
        && point.x <= rect.origin.x + rect.size.width
        && point.y >= rect.origin.y
        && point.y <= rect.origin.y + rect.size.height
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PopoverLanguageOption {
    id: String,
    label: String,
    meta: Option<String>,
}

fn popover_language_options(settings: &SessionSettings) -> Vec<PopoverLanguageOption> {
    if settings.languages.len() < 2 {
        return Vec::new();
    }
    let mut options =
        Vec::with_capacity(settings.languages.len() + usize::from(settings.auto_detect));
    if settings.auto_detect {
        options.push(PopoverLanguageOption {
            id: AUTO_LANGUAGE.into(),
            label: "Auto".into(),
            meta: None,
        });
    }
    for profile in &settings.languages {
        options.push(PopoverLanguageOption {
            id: profile.language.clone(),
            label: language_name(&profile.language).to_string(),
            meta: Some(model_short_name(&profile.transcription_model)),
        });
    }
    options
}

fn popover_height(updatable: bool, lang_rows: usize) -> f64 {
    let rows = if updatable { 3.0 } else { 2.0 };
    let footer_height = rows * FOOTER_ROW_HEIGHT + (rows - 1.0) * FOOTER_ROW_GAP;
    let (lang_height, footer_margin) = if lang_rows > 0 {
        let list_height = (lang_rows as f64 * LANG_ROW_HEIGHT
            + (lang_rows.saturating_sub(1) as f64) * LANG_ROW_GAP)
            .min(LANG_LIST_MAX_HEIGHT);
        (
            LANG_BLOCK_TOP_MARGIN + LANG_LABEL_HEIGHT + LANG_BLOCK_GAP + list_height,
            FOOTER_TOP_MARGIN_WITH_LANG,
        )
    } else {
        (0.0, FOOTER_TOP_MARGIN)
    };
    FRAME_CHROME_HEIGHT
        + STATUS_HEADER_HEIGHT
        + COPY_CARD_TOP_MARGIN
        + COPY_CARD_HEIGHT
        + lang_height
        + footer_margin
        + footer_height
}

/// Position the popover below `button` in GPUI top-left primary-screen
/// coordinates, clamped to `screen` so it never clips off an edge.
/// `button` and `screen` are in AppKit bottom-left coordinates.
fn compute_popover_bounds(
    button: NSRect,
    screen: NSRect,
    primary_height: f64,
    width: f64,
    height: f64,
) -> NSRect {
    let min_x = screen.origin.x + SCREEN_EDGE_MARGIN;
    let max_x = (screen.origin.x + screen.size.width - SCREEN_EDGE_MARGIN - width).max(min_x);
    let centered_x = button.origin.x + (button.size.width - width) / 2.0;
    let x = centered_x.clamp(min_x, max_x);

    let screen_top_gpui = primary_height - (screen.origin.y + screen.size.height);
    let screen_bottom_gpui = primary_height - screen.origin.y;
    let desired_y = primary_height - (button.origin.y - POPOVER_GAP);
    let max_y = (screen_bottom_gpui - SCREEN_EDGE_MARGIN - height).max(screen_top_gpui);
    let y = desired_y.clamp(screen_top_gpui, max_y);

    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

fn is_escape(event: &NSEvent) -> bool {
    event.r#type() == NSEventType::KeyDown && event.keyCode() == ESCAPE_KEYCODE
}

fn is_outside_click(event: &NSEvent, popover_frame: NSRect, button_frame: NSRect) -> bool {
    if event.r#type() == NSEventType::KeyDown {
        return false;
    }
    let loc = NSEvent::mouseLocation();
    !point_in_rect(loc, popover_frame) && !point_in_rect(loc, button_frame)
}

/// Removes both AppKit event monitors on drop so dismissal never leaks them.
struct OutsideClickMonitor {
    global: Option<Retained<AnyObject>>,
    local: Option<Retained<AnyObject>>,
}

impl OutsideClickMonitor {
    fn install(
        popover_frame: NSRect,
        button_frame: NSRect,
        actions: UnboundedSender<MenuAction>,
    ) -> Self {
        let mask = NSEventMask::LeftMouseDown
            | NSEventMask::RightMouseDown
            | NSEventMask::OtherMouseDown
            | NSEventMask::KeyDown;

        let global_actions = actions.clone();
        let global_block = block2::RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| {
            let event = unsafe { event.as_ref() };
            if is_escape(event) || is_outside_click(event, popover_frame, button_frame) {
                let _ = global_actions.unbounded_send(MenuAction::DismissPopover);
            }
        });
        let global = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &global_block);

        let local_block = block2::RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| {
            let event_ref = unsafe { event.as_ref() };
            if is_escape(event_ref) {
                let _ = actions.unbounded_send(MenuAction::DismissPopover);
                return std::ptr::null_mut();
            }
            if is_outside_click(event_ref, popover_frame, button_frame) {
                let _ = actions.unbounded_send(MenuAction::DismissPopover);
            }
            event.as_ptr()
        });
        let local =
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &local_block) };

        Self { global, local }
    }
}

impl Drop for OutsideClickMonitor {
    fn drop(&mut self) {
        if let Some(monitor) = self.global.take() {
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
        if let Some(monitor) = self.local.take() {
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LastTranscription {
    text: String,
    preview: String,
    time: String,
}

fn select_last_transcription(entry: &HistoryEntry) -> Option<LastTranscription> {
    let text = if !entry.polished.trim().is_empty() {
        entry.polished.clone()
    } else if !entry.raw.trim().is_empty() {
        entry.raw.clone()
    } else {
        return None;
    };
    let preview = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let time = format_local_time(&entry.at);
    Some(LastTranscription {
        text,
        preview,
        time,
    })
}

fn load_last_transcription() -> Option<LastTranscription> {
    diktafon_protocol::history::recent_matching(1, |entry| {
        !entry.polished.trim().is_empty() || !entry.raw.trim().is_empty()
    })
    .into_iter()
    .next()
    .and_then(|entry| select_last_transcription(&entry))
}

fn format_local_time(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|t| t.with_timezone(&Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

fn phase_dot_color(phase: Phase) -> u32 {
    match phase {
        Phase::Idle | Phase::Polishing => theme::SIGNAL_MAGENTA,
        Phase::Arming | Phase::Recording => theme::SIGNAL_RED,
        Phase::Transcribing => theme::SIGNAL_WHITE,
    }
}

struct OpenPopover {
    handle: WindowHandle<MenuBarPopover>,
    _monitor: OutsideClickMonitor,
}

impl OpenPopover {
    fn close(self, cx: &mut App) {
        let _ = self
            .handle
            .update(cx, |_, window, _| window.remove_window());
    }
}

struct MenuBarPopover {
    dictation: Entity<Dictation>,
    settings: Arc<Mutex<SessionSettings>>,
    language_options: Vec<PopoverLanguageOption>,
    active_language: String,
    hotkey_hint: String,
    last: Option<LastTranscription>,
    copied: bool,
    updatable: bool,
    actions: UnboundedSender<MenuAction>,
    focus_handle: FocusHandle,
}

impl MenuBarPopover {
    fn new(
        dictation: Entity<Dictation>,
        settings: Arc<Mutex<SessionSettings>>,
        last: Option<LastTranscription>,
        updatable: bool,
        actions: UnboundedSender<MenuAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (hotkey_hint, language_options, active_language) = {
            let guard = settings.lock().unwrap();
            (
                crate::keymap::hotkey_caps(&guard.hotkey).join(" "),
                popover_language_options(&guard),
                guard.active_language.clone(),
            )
        };
        cx.observe(&dictation, |this, dictation, cx| {
            if dictation.read(cx).phase == Phase::Idle {
                let next = load_last_transcription();
                if next != this.last {
                    this.last = next;
                    this.copied = false;
                }
            }
            cx.notify();
        })
        .detach();
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        Self {
            dictation,
            settings,
            language_options,
            active_language,
            hotkey_hint,
            last,
            copied: false,
            updatable,
            actions,
            focus_handle,
        }
    }

    fn select_language(&mut self, target: String, cx: &mut Context<Self>) {
        if self.active_language == target {
            return;
        }
        let models = {
            let mut guard = self.settings.lock().unwrap();
            guard.set_active_language(&target);
            if let Err(error) = guard.save() {
                eprintln!("saving active language failed: {error:#}");
            }
            self.active_language = guard.active_language.clone();
            guard.models()
        };
        let services = cx.global::<crate::AppServices>();
        services.downloads.activate(models);
        let signal = services.settings_signal.clone();
        signal.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            let _ = self.actions.unbounded_send(MenuAction::DismissPopover);
        } else if event.keystroke.modifiers.platform && key == "," {
            let _ = self.actions.unbounded_send(MenuAction::OpenSettings);
        } else if event.keystroke.modifiers.platform && key == "q" {
            let _ = self.actions.unbounded_send(MenuAction::Quit);
        }
    }

    fn copy_last(&mut self, cx: &mut Context<Self>) {
        let Some(last) = &self.last else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(last.text.clone()));
        self.copied = true;
        cx.notify();
        let actions = self.actions.clone();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(COPY_DISMISS_DELAY).await;
            let _ = actions.unbounded_send(MenuAction::DismissPopover);
        })
        .detach();
    }

    fn render_status_header(&self, phase: Phase) -> impl IntoElement {
        div()
            .h(px(STATUS_HEADER_HEIGHT as f32))
            .px(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .min_w_0()
                    .child(
                        div()
                            .size(px(6.))
                            .rounded_full()
                            .flex_none()
                            .bg(rgba(phase_dot_color(phase) | 0xFF)),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgba(theme::TEXT_DIM | 0xFF))
                            .whitespace_nowrap()
                            .child(format!("Diktafon: {}", phase_label(phase))),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(11.))
                    .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                    .bg(rgba(theme::HAIRLINE | 0x14))
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .whitespace_nowrap()
                    .flex_none()
                    .child(self.hotkey_hint.clone()),
            )
    }

    fn render_copy_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let base = div()
            .mt(px(COPY_CARD_TOP_MARGIN as f32))
            .w_full()
            .h(px(COPY_CARD_HEIGHT as f32))
            .px(px(10.))
            .rounded(px(8.))
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(3.));

        if let Some(last) = &self.last {
            let copied = self.copied;
            base.id("popover-copy-last")
                .bg(rgba(theme::SURFACE_RAISED | 0xFF))
                .hover(|el| el.bg(rgba(theme::RAISED_HOVER | 0xFF)))
                .active(|el| el.bg(rgba(theme::RAISED_ACTIVE | 0xFF)))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.copy_last(cx)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .line_height(px(18.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                                .child("Copy Last Transcription"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .flex_none()
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .line_height(px(14.))
                                        .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                                        .child(last.time.clone()),
                                )
                                .child(
                                    Icon::new(if copied {
                                        DiktafonIcon::Check
                                    } else {
                                        DiktafonIcon::Copy
                                    })
                                    .size(px(13.))
                                    .text_color(if copied {
                                        rgba(theme::TEXT_PRIMARY | 0xFF)
                                    } else {
                                        rgba(theme::TEXT_FAINT | 0xFF)
                                    }),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .text_color(rgba(theme::TEXT_DIM | 0xFF))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(last.preview.clone()),
                )
        } else {
            base.id("popover-copy-last-empty")
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                        .child("Copy Last Transcription"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .text_color(rgba(theme::TEXT_FAINT | 0xC8))
                        .child("No dictations yet"),
                )
        }
    }

    fn render_language_block(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .mt(px(LANG_BLOCK_TOP_MARGIN as f32))
            .flex()
            .flex_col()
            .gap(px(LANG_BLOCK_GAP as f32))
            .child(
                div()
                    .h(px(LANG_LABEL_HEIGHT as f32))
                    .px(px(10.))
                    .pb(px(3.))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                    .child("Language"),
            )
            .child(
                div()
                    .id("popover-lang-list")
                    .max_h(px(LANG_LIST_MAX_HEIGHT as f32))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(LANG_ROW_GAP as f32))
                    .children(
                        self.language_options
                            .iter()
                            .enumerate()
                            .map(|(index, opt)| {
                                let active = self.active_language == opt.id;
                                let target = opt.id.clone();
                                let label = SharedString::from(opt.label.clone());
                                let meta = opt.meta.clone().map(SharedString::from);
                                div()
                                    .id(("popover-lang", index))
                                    .w_full()
                                    .h(px(LANG_ROW_HEIGHT as f32))
                                    .px(px(10.))
                                    .rounded(px(8.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .cursor_pointer()
                                    .when(active, |el| {
                                        el.bg(rgba(theme::SURFACE_RAISED | 0xFF))
                                            .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                                            .font_weight(FontWeight::MEDIUM)
                                            .hover(|el| el.bg(rgba(theme::RAISED_HOVER | 0xFF)))
                                    })
                                    .when(!active, |el| {
                                        el.text_color(rgba(theme::TEXT_DIM | 0xFF)).hover(|el| {
                                            el.bg(rgba(theme::HAIRLINE | 0x14))
                                                .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                                        })
                                    })
                                    .active(|el| el.bg(rgba(theme::RAISED_ACTIVE | 0xFF)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_language(target.clone(), cx);
                                    }))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_size(px(13.))
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(label),
                                    )
                                    .when(meta.is_some() || active, |row| {
                                        row.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_end()
                                                .gap(px(7.))
                                                .flex_none()
                                                .when_some(meta, |el, meta| {
                                                    el.child(
                                                        div()
                                                            .text_size(px(11.5))
                                                            .font_weight(FontWeight::NORMAL)
                                                            .text_color(rgba(
                                                                theme::TEXT_FAINT | 0xFF,
                                                            ))
                                                            .whitespace_nowrap()
                                                            .child(meta),
                                                    )
                                                })
                                                .when(active, |el| {
                                                    el.child(
                                                        Icon::new(DiktafonIcon::Check)
                                                            .size(px(12.))
                                                            .text_color(rgba(
                                                                theme::ACCENT_TEXT | 0xFF,
                                                            )),
                                                    )
                                                }),
                                        )
                                    })
                            }),
                    ),
            )
    }

    fn render_footer_row(
        &self,
        id: &'static str,
        label: &'static str,
        shortcut: Option<&'static str>,
        action: MenuAction,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let actions = self.actions.clone();
        let mut row = div()
            .id(id)
            .w_full()
            .h(px(FOOTER_ROW_HEIGHT as f32))
            .px(px(10.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .cursor_pointer()
            .hover(|el| el.bg(rgba(theme::HAIRLINE | 0x14)))
            .active(|el| el.bg(rgba(theme::RAISED_ACTIVE | 0xFF)))
            .on_click(cx.listener(move |_, _, _, _| {
                let _ = actions.unbounded_send(action);
            }))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(rgba(theme::TEXT_PRIMARY | 0xFF))
                    .child(label),
            );
        if let Some(kbd) = shortcut {
            row = row.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgba(theme::TEXT_FAINT | 0xFF))
                    .child(kbd),
            );
        }
        row
    }
}

impl Render for MenuBarPopover {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let phase = self.dictation.read(cx).phase;
        let has_languages = !self.language_options.is_empty();
        let footer_margin = if has_languages {
            FOOTER_TOP_MARGIN_WITH_LANG
        } else {
            FOOTER_TOP_MARGIN
        };
        let mut footer = div()
            .mt(px(footer_margin as f32))
            .flex()
            .flex_col()
            .gap(px(FOOTER_ROW_GAP as f32))
            .child(self.render_footer_row(
                "popover-settings",
                "Settings…",
                Some("⌘,"),
                MenuAction::OpenSettings,
                cx,
            ));
        if self.updatable {
            footer = footer.child(self.render_footer_row(
                "popover-updates",
                "Check for Updates…",
                None,
                MenuAction::CheckForUpdates,
                cx,
            ));
        }
        footer = footer.child(self.render_footer_row(
            "popover-quit",
            "Quit Diktafon",
            Some("⌘Q"),
            MenuAction::Quit,
            cx,
        ));

        div()
            .id("menubar-popover-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .p(px(6.))
            .rounded(px(14.))
            .bg(rgba(theme::SURFACE | 0xFF))
            .border_1()
            .border_color(rgba(theme::HAIRLINE | 0x22))
            .flex()
            .flex_col()
            .child(self.render_status_header(phase))
            .child(self.render_copy_card(cx))
            .when(has_languages, |el| el.child(self.render_language_block(cx)))
            .child(footer)
    }
}

fn configure_popover_window(window: &Window) -> Option<NSRect> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    if let RawWindowHandle::AppKit(appkit) = handle.as_raw() {
        let ns_view = appkit.ns_view.as_ptr() as *const NSView;
        let ns_window = (unsafe { &*ns_view }).window()?;
        ns_window.setStyleMask(NSWindowStyleMask::NonactivatingPanel);
        ns_window.setHasShadow(false);
        return Some(ns_window.frame());
    }
    None
}

fn open_popover(
    controller: &MenuController,
    dictation: &Entity<Dictation>,
    settings: &Arc<Mutex<crate::config::SessionSettings>>,
    updatable: bool,
    actions: UnboundedSender<MenuAction>,
    cx: &mut App,
) -> Option<OpenPopover> {
    let (button_frame, screen_frame, primary_height) = controller.button_geometry()?;
    let lang_rows = popover_language_options(&settings.lock().unwrap()).len();
    let height = popover_height(updatable, lang_rows);
    let rect = compute_popover_bounds(
        button_frame,
        screen_frame,
        primary_height,
        POPOVER_WIDTH,
        height,
    );
    let bounds = Bounds {
        origin: point(px(rect.origin.x as f32), px(rect.origin.y as f32)),
        size: size(px(rect.size.width as f32), px(rect.size.height as f32)),
    };
    let last = load_last_transcription();
    let dictation = dictation.clone();
    let popover_settings = settings.clone();
    let mut popover_frame = None;
    let close_actions = actions.clone();
    let view_actions = actions.clone();

    let handle = cx
        .open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: None,
                focus: true,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                window_background: WindowBackgroundAppearance::Transparent,
                ..Default::default()
            },
            |window, cx| {
                crate::window_lifecycle::release_view_on_close(window, cx);
                popover_frame = configure_popover_window(window);
                window.on_window_should_close(cx, move |_, _| {
                    let _ = close_actions.unbounded_send(MenuAction::DismissPopover);
                    true
                });
                cx.new(|cx| {
                    MenuBarPopover::new(
                        dictation,
                        popover_settings,
                        last,
                        updatable,
                        view_actions,
                        window,
                        cx,
                    )
                })
            },
        )
        .ok()?;

    let frame = popover_frame.unwrap_or_else(|| {
        // Fallback AppKit frame if window handle wasn't readable.
        NSRect::new(
            NSPoint::new(
                rect.origin.x,
                primary_height - (rect.origin.y + rect.size.height),
            ),
            rect.size,
        )
    });
    let monitor = OutsideClickMonitor::install(frame, button_frame, actions);
    Some(OpenPopover {
        handle,
        _monitor: monitor,
    })
}

/// The app's mark, rendered as a template image so the menu bar recolors it
/// for light/dark and for the pressed state. Geometry comes from `mark` (the
/// single source shared with the app icon and the settings brand row); the
/// phase modulates the face: a hub dot in the dial while recording,
/// alternating grille dot sizes while processing.
fn mark_icon(phase: Phase) -> Retained<NSImage> {
    const WIDTH: f64 = 20.;
    const HEIGHT: f64 = 18.;
    const SCALE: f64 = 0.475;
    // Menu-bar pixels need more meat than a straight scale gives: the holes
    // and the hub get a small optical boost.
    const HOLE_BOOST: f64 = 1.15;
    const HUB_BOOST: f64 = 1.3;
    let handler = block2::RcBlock::new(move |_rect| {
        use objc2_foundation::{NSPoint, NSRect, NSSize};
        let origin = NSPoint::new(
            (WIDTH - f64::from(mark::BODY_W) * SCALE) / 2.,
            (HEIGHT - f64::from(mark::BODY_H) * SCALE) / 2.,
        );
        let oval = |path: &objc2_app_kit::NSBezierPath, x: f32, y: f32, radius: f64| {
            let x = origin.x + f64::from(x - mark::BODY_X) * SCALE;
            let y = origin.y + f64::from(y - mark::BODY_Y) * SCALE;
            let rect = NSRect::new(
                NSPoint::new(x - radius, y - radius),
                NSSize::new(radius * 2., radius * 2.),
            );
            path.appendBezierPathWithOvalInRect(rect);
        };
        objc2_app_kit::NSColor::blackColor().set();

        // Face with the dial and grille punched out via even-odd.
        let body = NSRect::new(
            origin,
            NSSize::new(
                f64::from(mark::BODY_W) * SCALE,
                f64::from(mark::BODY_H) * SCALE,
            ),
        );
        let radius = f64::from(mark::BODY_R) * SCALE;
        let face = objc2_app_kit::NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
            body, radius, radius,
        );
        face.setWindingRule(objc2_app_kit::NSWindingRule::EvenOdd);
        oval(
            &face,
            mark::DIAL_X,
            mark::DIAL_Y,
            f64::from(mark::DIAL_R) * SCALE,
        );
        for (i, (gx, gy)) in mark::grille().enumerate() {
            let dot = f64::from(mark::GRILLE_R) * SCALE * HOLE_BOOST;
            let dot = match phase {
                // Alternating dot sizes read as "working".
                Phase::Transcribing | Phase::Polishing if i % 2 == 0 => dot * 1.3,
                Phase::Transcribing | Phase::Polishing => dot * 0.75,
                _ => dot,
            };
            oval(&face, gx, gy, dot);
        }
        face.fill();

        // The dial hub is the REC light.
        if matches!(phase, Phase::Arming | Phase::Recording) {
            let hub = objc2_app_kit::NSBezierPath::new();
            oval(
                &hub,
                mark::DIAL_X,
                mark::DIAL_Y,
                f64::from(mark::HUB_R) * SCALE * HUB_BOOST,
            );
            hub.fill();
        }
        objc2::runtime::Bool::YES
    });
    let image = NSImage::imageWithSize_flipped_drawingHandler(
        objc2_foundation::NSSize::new(WIDTH, HEIGHT),
        false,
        &handler,
    );
    image.setTemplate(true);
    image
}

fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Idle => "Ready",
        Phase::Arming => "Starting",
        Phase::Recording => "Listening",
        Phase::Transcribing => "Transcribing",
        Phase::Polishing => "Polishing",
    }
}

/// The daemon's state as read from its status.json, for structured display
/// in the settings window.
#[derive(PartialEq)]
pub struct DaemonStatus {
    pub running: bool,
    pub models_loaded: bool,
    pub asr: Option<String>,
    pub llm: Option<String>,
    pub transcription_model_id: Option<String>,
    pub polishing_model_id: Option<String>,
    pub asr_backend: Option<String>,
    pub asr_device: Option<String>,
    pub polishing_availability: Option<String>,
}

/// Reads the daemon state from its status.json (see
/// `diktafon_protocol::status_path`); the pid check guards against a stale
/// file left by a crashed daemon.
pub fn daemon_status() -> DaemonStatus {
    let not_running = DaemonStatus {
        running: false,
        models_loaded: false,
        asr: None,
        llm: None,
        transcription_model_id: None,
        polishing_model_id: None,
        asr_backend: None,
        asr_device: None,
        polishing_availability: None,
    };
    let Ok(raw) = std::fs::read_to_string(diktafon_protocol::status_path()) else {
        // A daemon from before the status file exists only in the pidfile.
        return DaemonStatus {
            running: crate::daemon_process::pid().is_some_and(crate::daemon_process::is_alive),
            ..not_running
        };
    };
    let Ok(status) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return not_running;
    };
    if !crate::daemon_process::is_alive(status["pid"].as_u64().unwrap_or(0) as u32) {
        return not_running;
    }
    DaemonStatus {
        running: true,
        // Idle unload is by design; loads happen on the next dictation.
        models_loaded: status["models_loaded"].as_bool().unwrap_or(false),
        asr: status["asr_model"].as_str().map(str::to_string),
        llm: status["llm_model"].as_str().map(str::to_string),
        transcription_model_id: status["transcription_model_id"]
            .as_str()
            .map(str::to_string),
        polishing_model_id: status["polishing_model_id"].as_str().map(str::to_string),
        asr_backend: status["asr_backend"].as_str().map(str::to_string),
        asr_device: status["asr_device"].as_str().map(str::to_string),
        polishing_availability: status["polishing_availability"]
            .as_str()
            .map(str::to_string),
    }
}

/// Create the status item and keep it (and its controller) alive for the
/// app's lifetime via the phase observer's clone.
pub fn install(
    cx: &mut App,
    dictation: &Entity<Dictation>,
    settings: Arc<Mutex<crate::config::SessionSettings>>,
    reprocess: crate::transport::ReprocessHandle,
) {
    let mtm = MainThreadMarker::new().expect("not on the main thread");
    let (actions_tx, mut actions_rx) = unbounded();
    let controller = MenuController::new(mtm, actions_tx.clone());
    let updatable = crate::updater::active(cx);

    let status_bar = NSStatusBar::systemStatusBar();
    let item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        unsafe {
            button.setTarget(Some(controller.as_ref()));
            button.setAction(Some(sel!(togglePopover:)));
        }
    }
    let _ = controller.ivars().status_item.set(item);
    controller.set_phase(Phase::Idle);

    cx.observe(dictation, {
        let controller = controller.clone();
        move |dictation, cx| controller.set_phase(dictation.read(cx).phase)
    })
    .detach();

    let dictation = dictation.clone();
    cx.spawn(async move |cx| {
        let mut settings_window = None;
        let mut popover: Option<OpenPopover> = None;
        let close = |popover: &mut Option<OpenPopover>, cx: &mut gpui::AsyncApp| {
            if let Some(open) = popover.take() {
                controller.set_highlighted(false);
                cx.update(|cx| open.close(cx));
            }
        };
        while let Some(action) = actions_rx.next().await {
            match action {
                MenuAction::TogglePopover => {
                    if popover.is_some() {
                        close(&mut popover, cx);
                    } else {
                        let opened = cx.update(|cx| {
                            open_popover(
                                &controller,
                                &dictation,
                                &settings,
                                updatable,
                                actions_tx.clone(),
                                cx,
                            )
                        });
                        if let Some(open) = opened {
                            controller.set_highlighted(true);
                            popover = Some(open);
                        }
                    }
                }
                MenuAction::DismissPopover => close(&mut popover, cx),
                MenuAction::OpenSettings => {
                    close(&mut popover, cx);
                    let settings = settings.clone();
                    let reprocess = reprocess.clone();
                    cx.update(|cx| {
                        settings_window =
                            crate::settings::open(settings_window, settings, reprocess, cx);
                    });
                }
                MenuAction::CheckForUpdates => {
                    close(&mut popover, cx);
                    cx.update(crate::updater::check_for_updates);
                }
                // Quit takes the daemon down too: with exit-on-idle there
                // is nothing worth keeping warm after the client leaves.
                MenuAction::Quit => {
                    close(&mut popover, cx);
                    crate::transport::disable_daemon_spawn();
                    crate::daemon_process::stop_running();
                    cx.update(|cx| cx.quit());
                }
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(raw: &str, polished: &str) -> HistoryEntry {
        let mut item = HistoryEntry::now(raw, polished);
        item.at = "2026-10-01T12:30:00Z".into();
        item
    }

    #[test]
    fn last_transcription_prefers_polished_and_falls_back_to_raw() {
        let both = select_last_transcription(&entry("raw text", "Polished text.")).unwrap();
        assert_eq!(both.text, "Polished text.");
        assert_eq!(both.preview, "Polished text.");

        let raw_only = select_last_transcription(&entry("raw fallback\nline two", "   ")).unwrap();
        assert_eq!(raw_only.text, "raw fallback\nline two");
        assert_eq!(raw_only.preview, "raw fallback line two");

        assert_eq!(select_last_transcription(&entry("  ", "")), None);
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    #[test]
    fn popover_bounds_centers_below_button_and_clamps_to_screen() {
        let primary = rect(0.0, 0.0, 1440.0, 900.0);
        let centered =
            compute_popover_bounds(rect(700.0, 872.0, 28.0, 28.0), primary, 900.0, 288.0, 175.0);
        assert_eq!(centered.origin.x, 570.0);
        assert_eq!(centered.origin.y, 34.0);

        // Button near the right edge clamps to keep an 8px margin.
        let clamped_right = compute_popover_bounds(
            rect(1380.0, 872.0, 28.0, 28.0),
            primary,
            900.0,
            288.0,
            175.0,
        );
        assert_eq!(clamped_right.origin.x, 1440.0 - SCREEN_EDGE_MARGIN - 288.0);
        assert_eq!(clamped_right.origin.y, 34.0);

        // Button near the left edge clamps to keep an 8px margin.
        let clamped_left =
            compute_popover_bounds(rect(10.0, 872.0, 28.0, 28.0), primary, 900.0, 288.0, 175.0);
        assert_eq!(clamped_left.origin.x, SCREEN_EDGE_MARGIN);
    }

    #[test]
    fn popover_bounds_handles_secondary_displays() {
        // Secondary display positioned above primary (primary height = 900).
        let upper = rect(0.0, 900.0, 2560.0, 1440.0);
        let placed_upper =
            compute_popover_bounds(rect(2480.0, 2312.0, 28.0, 28.0), upper, 900.0, 288.0, 175.0);
        assert_eq!(placed_upper.origin.x, 2560.0 - SCREEN_EDGE_MARGIN - 288.0);
        assert_eq!(placed_upper.origin.y, -1406.0);

        // Secondary display to the right and shifted vertically.
        let right_screen = rect(1440.0, -200.0, 1920.0, 1080.0);
        let placed_right = compute_popover_bounds(
            rect(3300.0, 852.0, 28.0, 28.0),
            right_screen,
            900.0,
            288.0,
            175.0,
        );
        assert_eq!(
            placed_right.origin.x,
            1440.0 + 1920.0 - SCREEN_EDGE_MARGIN - 288.0
        );
        assert_eq!(placed_right.origin.y, 54.0);
    }

    #[test]
    fn popover_language_options_hide_for_single_language_and_include_auto_when_enabled() {
        let mut settings = SessionSettings::default();
        assert!(popover_language_options(&settings).is_empty());

        settings.add_language("hr");
        let with_auto = popover_language_options(&settings);
        assert_eq!(with_auto.len(), 3);
        assert_eq!(with_auto[0].id, AUTO_LANGUAGE);
        assert_eq!(with_auto[0].label, "Auto");
        assert_eq!(with_auto[0].meta, None);
        assert_eq!(with_auto[1].id, "en");
        assert_eq!(with_auto[1].label, "English");
        assert_eq!(with_auto[1].meta.as_deref(), Some("Cohere Nano"));
        assert_eq!(with_auto[2].id, "hr");
        assert_eq!(with_auto[2].label, "Croatian");
        assert_eq!(with_auto[2].meta.as_deref(), Some("Dictate HR 1"));

        settings.set_auto_detect(false);
        let without_auto = popover_language_options(&settings);
        assert_eq!(without_auto.len(), 2);
        assert_eq!(without_auto[0].id, "en");
        assert_eq!(without_auto[1].id, "hr");
    }

    #[test]
    fn popover_height_grows_with_languages_and_caps_scroll_area() {
        let single = popover_height(false, 0);
        let three = popover_height(false, 3);
        let ten = popover_height(false, 10);
        let twenty = popover_height(false, 20);
        assert!(three > single);
        assert!(ten > three);
        assert_eq!(ten, twenty);
    }
}
