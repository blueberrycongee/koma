//! `koma --settings`: the short-lived settings panel.
//!
//! This is a separate process on purpose. koma's resident agent never
//! creates a window, because the first window a process ever shows leaves
//! WindowServer/Core Animation state behind for as long as the process
//! lives. The settings UI therefore runs here, in a helper that exits when
//! its last window closes: closing the panel returns every buffer to the
//! system, and the agent keeps its 10–15 MB baseline.
//!
//! Every control writes the config immediately ([`crate::config`]) and
//! bumps the reload stamp; the agent polls that stamp and re-registers its
//! hot key without a restart. `--settings --selftest` opens the panel,
//! exercises a config read/write round trip in a temp directory (never the
//! user's file), then closes itself — the memory gate's mode.
//!
//! The panel follows macOS's grouped inset form: the system's pale gray
//! page, white cards with a hairline, one row per setting (a label, its
//! control on the right), and the system blue and white segmented controls
//! instead of koma's own dark chrome. Nothing here is a label that only
//! explains the implementation: a row exists only if the user can change
//! something with it.

use std::{
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use nsh_base::{button, input};
use nsh_core::{
    Checked,
    desktop::{WindowAttributes, WindowKind},
    element::desktop::{open_window, quit, window},
    file_dialog::OpenDialog,
    prelude::*,
};
use nsh_platform_macos::{
    ActivationPolicy, AppOptions, AppSource, Appearance, Components, Root, perf::ProcessSampler,
};

use crate::{
    annotations::{PRESETS, Weight},
    config::{
        self, Config, DEFAULT_HOTKEY, Hotkey, ImageFormat, MOD_CMD, MOD_CONTROL, MOD_OPTION,
        MOD_SHIFT,
    },
    launch_agent,
};

/// The settings window's id.
const PANEL: &str = "koma-settings";
/// The window's content size in points: three cards fit without scrolling,
/// including the JPEG quality row (which only shows for JPEG).
const PANEL_SIZE: (f32, f32) = (448.0, 468.0);

// The macOS system palette the panel is drawn with.
/// The page: system gray 6 (`#F5F5F7`).
const PAGE: u32 = 0xF5F5F7FF;
/// A group's card.
const CARD: u32 = 0xFFFFFFFF;
/// The card's hairline (`rgba(0, 0, 0, 0.06)`).
const CARD_BORDER: u32 = 0x0000000F;
/// The rule between rows, inset from the card's sides.
const RULE: u32 = 0x0000000F;
/// A label's text: `#1D1D1F`.
const LABEL: u32 = 0x1D1D1FFF;
/// A control's resting text and the group captions: `#6E6E73`.
const SECONDARY: u32 = 0x6E6E73FF;
/// The fill of a secondary control (the hotkey pill, `更改…`, an input).
const CONTROL_BG: u32 = 0xF2F2F7FF;
/// The trough of a segmented control.
const SEGMENT_BG: u32 = 0xEFEFF4FF;
/// A switch that is off.
const SWITCH_OFF: u32 = 0xE5E5EAFF;
/// The system blue: `#007AFF`.
const ACCENT: u32 = 0x007AFFFF;
/// The wash behind the recording hotkey: `rgba(0, 122, 255, 0.08)`.
const ACCENT_WASH: u32 = 0x007AFF14;
/// An input's hairline.
const INPUT_BORDER: u32 = 0x00000014;
/// The row height every setting shares.
const ROW_H: f32 = 38.0;

/// Whether the selftest's config round trip passed; the process' exit code
/// follows it after the window closes.
static SELFTEST_OK: AtomicBool = AtomicBool::new(false);

/// Runs the settings helper. Must be called on the main thread.
pub fn run_settings() -> std::process::ExitCode {
    let selftest = std::env::args().any(|arg| arg == "--selftest");
    if selftest {
        match selftest_config() {
            Ok(()) => SELFTEST_OK.store(true, Ordering::Relaxed),
            Err(error) => log::error!("settings selftest: {error}"),
        }
    }

    let options = AppOptions {
        app_id: "com.blueberrycongee.koma".to_owned(),
        title: "koma 设置".to_owned(),
        size: (1, 1),
        activation_policy: ActivationPolicy::Regular,
        // The panel is drawn with the light system palette (the cards,
        // switches and sample chips assume Aqua).
        appearance: Appearance::Light,
        components: Components::default(),
        ..AppOptions::default()
    };
    let code = nsh_platform_macos::run_app(AppSource::Rust(Root::of::<SettingsApp>()), options);
    if selftest && !SELFTEST_OK.load(Ordering::Relaxed) {
        return std::process::ExitCode::FAILURE;
    }
    code
}

/// The app root: no window of its own, one settings window on start.
#[component]
pub fn SettingsApp() -> impl IntoElement {
    effect(open_on_start);
    view()
}

/// Opens the window as the process starts; closing it quits the process.
fn open_on_start() {
    log_footprint("settings start");
    let window = open_settings_window();
    if std::env::args().any(|arg| arg == "--selftest") {
        let window = window.clone();
        set_timeout(Duration::from_millis(1500), move || {
            log_footprint("settings selftest done");
            if let Some(window) = window {
                window.close();
            }
        });
        // A safety net: a window that cannot close must still not keep the
        // helper (and its ~90 MB engine) alive.
        set_timeout(Duration::from_secs(7), || {
            log::warn!("settings selftest: closing the process after its deadline");
            quit();
        });
    }
}

/// Opens the settings window; it quits the helper when it closes.
fn open_settings_window() -> Option<nsh_core::element::desktop::WindowRef> {
    let mut attributes = WindowAttributes::default();
    attributes.resizable = Some(false);
    attributes.minimizable = Some(false);
    attributes.maximizable = Some(false);
    attributes.close_on_escape = Some(true);
    attributes.activate = Some(true);
    let opened = open_window(
        window()
            .id(PANEL)
            .kind(WindowKind::Dialog)
            .title("koma 设置")
            .default_size(Size::new(Points(PANEL_SIZE.0), Points(PANEL_SIZE.1)))
            .attributes(attributes)
            .on_open_change(|change| {
                log::info!("settings: window open change: {change:?}");
                if !change.open {
                    log_footprint("settings closed");
                    log::info!("settings: quitting after its window closed");
                    quit();
                }
            })
            .content(content),
    );
    if opened.is_none() {
        log::warn!("settings: the window did not open; the helper quits");
        quit();
    }
    opened
}

/// The window's content: three grouped cards, every row one setting.
fn content() -> impl IntoElement {
    let mut config = Config::load();
    config.normalize();
    let state = stored(config.clone());

    let hotkey = signal(config.hotkey.to_string());
    let save_dir = signal(config.save_dir.to_string_lossy().into_owned());
    let prefix = signal(config.file_prefix.clone());
    let format = signal(config.image_format);
    // The segmented control's index for the format and the quality.
    let format_index = signal(u8::from(config.image_format == ImageFormat::Jpeg));
    let quality = signal(config.jpeg_quality);
    let quality_index = signal(quality_index(config.jpeg_quality));
    let color_index = signal(config.default_color);
    let weight_index = signal(config.default_weight);
    let magnifier = signal(config.show_magnifier);
    // The plist, not the remembered preference, is what actually runs at
    // login; show and reuse the real state.
    let launch_at_login = signal(launch_agent::is_enabled());
    let recording = signal(false);
    let recorder = element_ref();

    state.with(|config| config.launch_at_login = launch_at_login.get_untracked());

    // Every control writes the same three lines; one shared closure keeps
    // them from drifting apart.
    let persist: Rc<dyn Fn()> = Rc::new(move || save_now(state));

    let apply_hotkey: Rc<dyn Fn(Hotkey)> = {
        let persist = persist.clone();
        Rc::new(move |next: Hotkey| {
            hotkey.set(next.to_string());
            state.with(|config| config.hotkey = next);
            persist();
            log::info!("settings: hotkey {}", next.label());
        })
    };

    // --- 通用 ------------------------------------------------------------
    let record_pill = {
        let apply = apply_hotkey.clone();
        let label = move || match hotkey.get().parse::<Hotkey>() {
            Ok(hotkey) => hotkey.label(),
            Err(_) => hotkey.get(),
        };
        view()
            .flex_row()
            .h(px(26.0))
            .px(px(10.0))
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .role(AccessibilityRole::Button)
            .label("截图快捷键")
            .bg(move || {
                if recording.get() {
                    AdaptiveColor::from(rgba(ACCENT_WASH))
                } else {
                    AdaptiveColor::from(rgba(CONTROL_BG))
                }
            })
            .border_1()
            .border_color(move || {
                if recording.get() {
                    AdaptiveColor::from(rgba(ACCENT))
                } else {
                    AdaptiveColor::from(rgba(0x00000000))
                }
            })
            .element_ref(&recorder)
            .focusable(true)
            .capture_keys(move || {
                if recording.get() {
                    KeyCapture::All
                } else {
                    KeyCapture::None
                }
            })
            .on_press(move || {
                recording.set(true);
                set_timeout(Duration::from_millis(20), move || recorder.focus());
            })
            .on_key_down(move |event: &KeyEvent| {
                if event.repeat || !recording.get_untracked() {
                    return;
                }
                let code = event.code.as_str();
                if matches!(
                    code,
                    "" | "CapsLock"
                        | "ShiftLeft"
                        | "ShiftRight"
                        | "ControlLeft"
                        | "ControlRight"
                        | "AltLeft"
                        | "AltRight"
                        | "MetaLeft"
                        | "MetaRight"
                ) {
                    // Keep listening: the chord is not complete yet.
                    return;
                }
                if code == "Escape" {
                    recording.set(false);
                    return;
                }
                let mut modifiers = 0;
                if event.modifiers.ctrl {
                    modifiers |= MOD_CONTROL;
                }
                if event.modifiers.alt {
                    modifiers |= MOD_OPTION;
                }
                if event.modifiers.shift {
                    modifiers |= MOD_SHIFT;
                }
                if event.modifiers.cmd {
                    modifiers |= MOD_CMD;
                }
                match Hotkey::from_dom_code(code, modifiers) {
                    Some(next) => {
                        recording.set(false);
                        apply(next);
                    }
                    None => log::info!("settings: `{code}` is not a usable shortcut key"),
                }
            })
            .on_blur(move || recording.set(false))
            .child(
                text(move || {
                    if recording.get() {
                        "按下快捷键…".to_owned()
                    } else {
                        label()
                    }
                })
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || {
                    if recording.get() {
                        AdaptiveColor::from(rgba(ACCENT))
                    } else {
                        AdaptiveColor::from(rgba(LABEL))
                    }
                }),
            )
    };
    let reset = {
        let apply = apply_hotkey.clone();
        when(
            move || hotkey.get() != DEFAULT_HOTKEY.to_string(),
            move || {
                let apply = apply.clone();
                button()
                    .px(px(4.0))
                    .on_press(move || apply(DEFAULT_HOTKEY))
                    .child(
                        text("恢复默认")
                            .text_size(px(11.0))
                            .text_color(rgba(ACCENT)),
                    )
            },
        )
        .into_element()
    };
    let hotkey_control = view()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(record_pill)
        .child(reset)
        .into_element();

    let magnifier_switch = switch(magnifier, "取景放大镜", {
        let persist = persist.clone();
        move |next| {
            state.with(|config| config.show_magnifier = next);
            persist();
        }
    });
    let login_switch = switch(launch_at_login, "登录时启动", {
        let persist = persist.clone();
        move |next| match if next {
            launch_agent::enable()
        } else {
            launch_agent::disable()
        } {
            Ok(()) => {
                state.with(|config| config.launch_at_login = next);
                persist();
            }
            Err(error) => {
                launch_at_login.set(!next);
                state.with(|config| config.launch_at_login = !next);
                log::error!("settings: login item: {error}");
            }
        }
    });

    let general = card(
        vec![
            row("截图快捷键", hotkey_control),
            row("取景放大镜", magnifier_switch),
            row("登录时启动", login_switch),
        ],
        None,
    );

    // --- 保存 ------------------------------------------------------------
    let path_label = text(move || fold_home(&save_dir.get()))
        .w(px(196.0))
        .truncate()
        .text_right()
        .text_size(px(12.5))
        .text_color(rgba(SECONDARY));
    let browse = {
        let persist = persist.clone();
        move || {
            let persist = persist.clone();
            let start = config::expand_tilde(&PathBuf::from(save_dir.get_untracked()));
            spawn(async move {
                let mut dialog = OpenDialog::folders().button_label("选择");
                if start.is_dir() {
                    dialog = dialog.directory(start);
                }
                match pick_paths(dialog).await {
                    Ok(Some(paths)) => {
                        if let Some(path) = paths.first() {
                            let text = path.to_string_lossy().into_owned();
                            save_dir.set(text.clone());
                            state.with(|config| config.save_dir = PathBuf::from(text));
                            persist();
                        }
                    }
                    Ok(None) => {}
                    Err(error) => log::warn!("settings: folder picker: {error}"),
                }
            });
        }
    };
    let path_control = view()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(path_label)
        .child(secondary_button("更改…", browse))
        .into_element();

    let prefix_input = input()
        .value(move || prefix.get())
        .on_change({
            let persist = persist.clone();
            move |value: &str| {
                let value = value.to_owned();
                prefix.set(value.clone());
                state.with(|config| config.file_prefix = value);
                persist();
            }
        })
        .w(px(124.0))
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(rgba(INPUT_BORDER))
        .bg(rgba(PAGE))
        .text_size(px(12.5))
        .text_color(rgba(LABEL));

    let format_control = {
        let persist = persist.clone();
        segmented(
            &["PNG", "JPEG"],
            format_index,
            50.0,
            Rc::new(move |index| {
                let next = if index == 0 {
                    ImageFormat::Png
                } else {
                    ImageFormat::Jpeg
                };
                format_index.set(index);
                format.set(next);
                state.with(|config| config.image_format = next);
                persist();
            }),
        )
    };
    // The quality only means something for JPEG: the row (and its rule)
    // exists only while the format is JPEG, and is built when it appears
    // (a `when` closure runs again each time its condition turns true).
    let quality_row = {
        let persist = persist.clone();
        when(
            move || format.get() == ImageFormat::Jpeg,
            move || {
                let persist = persist.clone();
                let control = segmented(
                    &["70%", "80%", "90%", "95%"],
                    quality_index,
                    44.0,
                    Rc::new(move |index| {
                        let next = QUALITIES[index as usize];
                        quality_index.set(index);
                        quality.set(next);
                        state.with(|config| config.jpeg_quality = next);
                        persist();
                    }),
                );
                view()
                    .flex_col()
                    .w_full()
                    .child(rule())
                    .child(row("图片质量", control))
                    .into_element()
            },
        )
        .into_element()
    };
    let save = card(
        vec![
            row("保存位置", path_control),
            row("文件名前缀", prefix_input.into_element()),
            row("图片格式", format_control),
        ],
        Some(quality_row),
    );

    // --- 标注 ------------------------------------------------------------
    let swatches = swatch_row(color_index, {
        let persist = persist.clone();
        move |index| {
            color_index.set(index);
            state.with(|config| config.default_color = index);
            persist();
        }
    });
    let weights = {
        let persist = persist.clone();
        segmented(
            &["细", "中", "粗"],
            weight_index,
            42.0,
            Rc::new(move |index| {
                weight_index.set(index);
                state.with(|config| config.default_weight = index);
                let weight = Weight::from_index(index as usize);
                log::info!("settings: default weight {}", weight.label());
                persist();
            }),
        )
    };
    let annotate = card(
        vec![row("默认颜色", swatches), row("默认粗细", weights)],
        None,
    );

    view()
        .flex_col()
        .flex_1()
        .w_full()
        .bg(rgba(PAGE))
        .p(px(16.0))
        .gap(px(12.0))
        .child(section("通用", general))
        .child(section("保存", save))
        .child(section("标注", annotate))
}

/// The JPEG qualities the segmented control offers.
const QUALITIES: [u8; 4] = [70, 80, 90, 95];

/// The segment a quality value highlights. A value set by hand that is not
/// one of the four highlights none of them, rather than lying about it.
fn quality_index(quality: u8) -> u8 {
    QUALITIES
        .iter()
        .position(|option| *option == quality)
        .map_or(u8::MAX, |index| index as u8)
}

/// A path with the home directory folded to `~`, as Finder and the shell
/// show it.
fn fold_home(path: &str) -> String {
    let Some(home) = config::home_dir() else {
        return path.to_owned();
    };
    let home = home.to_string_lossy();
    match path.strip_prefix(home.as_ref()) {
        Some("") => "~".to_owned(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

/// A group's caption and its white card.
fn section(title: &'static str, card: AnyElement) -> AnyElement {
    view()
        .flex_col()
        .w_full()
        .gap(px(6.0))
        .child(
            text(title)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgba(SECONDARY))
                .pl(px(4.0)),
        )
        .child(card)
        .into_element()
}

/// One setting: its label on the left, its control on the right.
fn row(label: &'static str, control: AnyElement) -> AnyElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .h(px(ROW_H))
        .px(px(14.0))
        .child(text(label).text_size(px(13.0)).text_color(rgba(LABEL)))
        .child(control)
        .into_element()
}

/// The hairline between two rows, inset from the card's sides. The padding
/// is on an outer full-width wrapper: a `w_full()` child with margins would
/// keep its 100 % width *after* the margin and poke 14 pt past the card.
fn rule() -> AnyElement {
    view()
        .w_full()
        .px(px(14.0))
        .child(view().w_full().h(px(1.0)).bg(rgba(RULE)))
        .into_element()
}

/// A white card of rows, with a `0.5 pt` hairline between them and an
/// optional reactive row after the last one (the JPEG quality).
fn card(rows: Vec<AnyElement>, trailing: Option<AnyElement>) -> AnyElement {
    let mut card = view()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(rgba(CARD_BORDER))
        .bg(rgba(CARD));
    for (index, row) in rows.into_iter().enumerate() {
        if index > 0 {
            card = card.child(rule());
        }
        card = card.child(row);
    }
    if let Some(trailing) = trailing {
        card = card.child(trailing);
    }
    card.into_element()
}

/// A macOS segmented control: a tinted trough with a white, hairline-edged
/// segment for the choice.
fn segmented(
    labels: &'static [&'static str],
    selected: Signal<u8>,
    width: f32,
    on_select: Rc<dyn Fn(u8)>,
) -> AnyElement {
    let mut control = view()
        .flex_row()
        .items_center()
        .h(px(26.0))
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(rgba(SEGMENT_BG));
    for (index, label) in labels.iter().enumerate() {
        let index = index as u8;
        let on_select = on_select.clone();
        control = control.child(
            button()
                .w(px(width))
                .h(px(22.0))
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .bg(move || {
                    if selected.get() == index {
                        AdaptiveColor::from(rgba(CARD))
                    } else {
                        AdaptiveColor::from(rgba(0x00000000))
                    }
                })
                .border_1()
                .border_color(move || {
                    if selected.get() == index {
                        AdaptiveColor::from(rgba(0x00000014))
                    } else {
                        AdaptiveColor::from(rgba(0x00000000))
                    }
                })
                .shadow_xs()
                .on_press(move || on_select(index))
                .child(
                    text(*label)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            if selected.get() == index {
                                AdaptiveColor::from(rgba(LABEL))
                            } else {
                                AdaptiveColor::from(rgba(0x3C3C43E0))
                            }
                        }),
                ),
        );
    }
    control.into_element()
}

/// A secondary, quiet button (`更改…`). A row, not the default column: the
/// label has to be centred on both axes, and a column leaves it at the top.
fn secondary_button(label: &'static str, action: impl Fn() + 'static) -> AnyElement {
    button()
        .flex_row()
        .h(px(26.0))
        .px(px(10.0))
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .bg(rgba(CONTROL_BG))
        .active(|style| style.bg(rgba(0x0000001A)))
        .on_press(action)
        .child(text(label).text_size(px(12.0)).text_color(rgba(LABEL)))
        .into_element()
}

/// The six preset colours: round sample chips, the chosen one ringed in the
/// system blue.
fn swatch_row(selected: Signal<u8>, on_select: impl Fn(u8) + 'static) -> AnyElement {
    let on_select: Rc<dyn Fn(u8)> = Rc::new(on_select);
    let mut row = view().flex_row().items_center().gap(px(9.0));
    for (index, preset) in PRESETS.iter().enumerate() {
        let index = index as u8;
        let on_select = on_select.clone();
        let fill =
            (preset.r as u32) << 24 | (preset.g as u32) << 16 | (preset.b as u32) << 8 | 0xFF;
        // The white sample needs a rim to read as a colour, not a hole.
        let border_color = if preset.r == 0xFF && preset.g == 0xFF && preset.b == 0xFF {
            rgba(0x00000024)
        } else {
            rgba(0x00000000)
        };
        row = row.child(
            button()
                .w(px(22.0))
                .h(px(22.0))
                .items_center()
                .justify_center()
                .rounded(px(11.0))
                .border_2()
                .border_color(move || {
                    if selected.get() == index {
                        AdaptiveColor::from(rgba(ACCENT))
                    } else {
                        AdaptiveColor::from(rgba(0x00000000))
                    }
                })
                .on_press(move || on_select(index))
                .child(
                    view()
                        .size(px(18.0))
                        .rounded(px(9.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(AdaptiveColor::from(rgba(fill))),
                ),
        );
    }
    row.into_element()
}

/// A system switch: a blue capsule when on, the system gray when off, and
/// a white knob that slides. It reports as a switch to VoiceOver and takes
/// Space/Return like one.
fn switch(
    value: Signal<bool>,
    label: &'static str,
    on_change: impl Fn(bool) + 'static,
) -> AnyElement {
    let change: Rc<dyn Fn(bool)> = Rc::new(on_change);
    let toggle = {
        let change = change.clone();
        move || {
            let next = !value.get_untracked();
            value.set(next);
            change(next);
        }
    };
    let keyed = move |event: &KeyEvent| {
        if event.repeat {
            return;
        }
        if event.key.as_str() == " " || event.key.as_str() == "Enter" {
            let next = !value.get_untracked();
            value.set(next);
            change(next);
        }
    };
    view()
        .w(px(38.0))
        .h(px(22.0))
        .p(px(2.0))
        .rounded(px(11.0))
        .bg(move || {
            if value.get() {
                AdaptiveColor::from(rgba(ACCENT))
            } else {
                AdaptiveColor::from(rgba(SWITCH_OFF))
            }
        })
        .role(AccessibilityRole::Switch)
        .label(label)
        .accessibility_state(move || AccessibilityState {
            checked: Some(if value.get() {
                Checked::True
            } else {
                Checked::False
            }),
            ..AccessibilityState::default()
        })
        .focusable(true)
        .on_press(toggle)
        .on_key_down(keyed)
        .child(
            view()
                .size(px(18.0))
                .rounded(px(9.0))
                .bg(rgba(CARD))
                .shadow_xs()
                .ml(move || if value.get() { px(16.0) } else { px(0.0) }),
        )
        .into_element()
}

/// Writes the current state to the config and asks the agent to reload.
fn save_now(state: Stored<Config>) {
    let result = state.with(|config| {
        config.normalize();
        config.save()
    });
    match result {
        Ok(()) => match config::notify_reload() {
            Ok(()) => log::debug!("settings: saved"),
            Err(error) => log::warn!(
                "settings: config saved but reload stamp failed: {error} (the agent reads it next start)"
            ),
        },
        Err(error) => log::error!("settings: cannot save config: {error}"),
    }
}

/// Runs the panel's config round trip in a throwaway directory: defaults,
/// every field written and read back, damaged input tolerated, the reload
/// stamp working. The user's real config is never touched.
fn selftest_config() -> Result<(), String> {
    let directory =
        std::env::temp_dir().join(format!("koma-settings-selftest-{}", std::process::id()));
    let path = directory.join("config.toml");
    let expected = Config {
        hotkey: "Opt+Cmd+K"
            .parse::<Hotkey>()
            .map_err(|error| error.to_string())?,
        save_dir: directory.join("shots"),
        file_prefix: "selftest".to_owned(),
        image_format: ImageFormat::Jpeg,
        jpeg_quality: 81,
        default_color: 3,
        default_weight: 2,
        show_magnifier: false,
        launch_at_login: true,
        ..Config::default()
    };
    expected
        .save_to(&path)
        .map_err(|error| format!("cannot write the selftest config: {error}"))?;
    let loaded = Config::load_from(&path);
    if loaded != expected {
        let _ = std::fs::remove_dir_all(&directory);
        return Err(format!(
            "config round trip differs: {loaded:?} != {expected:?}"
        ));
    }
    // A damaged file must fall back, not fail.
    std::fs::write(&path, "hotkey = \"no\"\nsave_dir = 3\ndefault_color = 99\n")
        .map_err(|error| format!("cannot write the damaged config: {error}"))?;
    let fallback = Config::load_from(&path);
    if fallback.hotkey != DEFAULT_HOTKEY || fallback.default_color != 5 {
        let _ = std::fs::remove_dir_all(&directory);
        return Err(format!("damaged config fell back wrongly: {fallback:?}"));
    }
    config::notify_reload_at(&path)
        .map_err(|error| format!("cannot write the reload stamp: {error}"))?;
    if config::reload_epoch_at(&path) == 0 {
        let _ = std::fs::remove_dir_all(&directory);
        return Err("the reload stamp reads back as 0".to_owned());
    }
    let _ = std::fs::remove_dir_all(&directory);
    log::info!("settings selftest: config read/write/fallback/reload all passed");
    Ok(())
}

/// Logs the process' physical footprint (Activity Monitor's Memory).
fn log_footprint(why: &str) {
    match ProcessSampler::new().sample().memory {
        Some(bytes) => log::info!("{why}: phys_footprint ≈ {:.2} MB", bytes as f64 / 1048576.0),
        None => log::warn!("{why}: phys_footprint unavailable"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_selftest_round_trip_passes() {
        super::selftest_config().expect("the settings selftest must pass");
    }

    #[test]
    fn the_home_directory_folds_to_a_tilde() {
        let Some(home) = crate::config::home_dir() else {
            return;
        };
        let home = home.to_string_lossy();
        assert_eq!(super::fold_home(home.as_ref()), "~");
        assert_eq!(super::fold_home(&format!("{home}/Desktop")), "~/Desktop");
        assert_eq!(super::fold_home("/tmp/shots"), "/tmp/shots");
    }

    #[test]
    fn every_quality_has_a_segment() {
        for (index, quality) in super::QUALITIES.iter().enumerate() {
            assert_eq!(super::quality_index(*quality), index as u8);
        }
        // A hand-edited config value shows no segment rather than the wrong
        // one.
        assert_eq!(super::quality_index(81), u8::MAX);
    }
}
