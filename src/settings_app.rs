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

use std::{
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use nsh_base::{button, input, theme};
use nsh_core::{
    Checked,
    desktop::{WindowAttributes, WindowKind},
    element::desktop::{current_window, open_window, quit, window},
    file_dialog::OpenDialog,
    prelude::*,
};
use nsh_platform_macos::{
    ActivationPolicy, AppOptions, AppSource, Components, Root, perf::ProcessSampler,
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
/// The window's size in points.
const PANEL_SIZE: (f32, f32) = (560.0, 700.0);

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

/// The window's content.
fn content() -> impl IntoElement {
    let mut config = Config::load();
    config.normalize();
    let state = stored(config.clone());

    let hotkey = signal(config.hotkey.to_string());
    let save_dir = signal(config.save_dir.to_string_lossy().into_owned());
    let prefix = signal(config.file_prefix.clone());
    let format = signal(config.image_format);
    let quality = signal(config.jpeg_quality);
    let color_index = signal(config.default_color);
    let weight_index = signal(config.default_weight);
    let magnifier = signal(config.show_magnifier);
    // The plist, not the remembered preference, is what actually runs at
    // login; show and reuse the real state.
    let launch_at_login = signal(launch_agent::is_enabled());
    let recording = signal(false);
    let status = signal("改动即时保存，并在当前 koma 中生效。".to_owned());
    let recorder = element_ref();

    state.with(|config| config.launch_at_login = launch_at_login.get_untracked());

    let save = move || save_now(state, status);

    let apply_hotkey = move |next: Hotkey| {
        hotkey.set(next.to_string());
        state.with(|config| config.hotkey = next);
        save();
        status.set(format!("快捷键已更新为 {}", next.label()));
    };

    let apply_color = move |index: u8| {
        color_index.set(index);
        state.with(|config| config.default_color = index);
        save();
    };

    let apply_weight = move |index: u8| {
        weight_index.set(index);
        state.with(|config| config.default_weight = index);
        save();
    };

    let apply_format = move |next: ImageFormat| {
        format.set(next);
        state.with(|config| config.image_format = next);
        save();
    };

    let apply_quality = move |next: u8| {
        quality.set(next);
        state.with(|config| config.jpeg_quality = next);
        save();
    };

    // The presets: one chip each, lit when it is the configured shortcut.
    let mut hotkey_chips = view().flex_row().flex_wrap().items_center().gap(px(4.0));
    for preset in Hotkey::PRESETS {
        let apply = apply_hotkey;
        hotkey_chips = hotkey_chips.child(chip(
            preset.label(),
            move || hotkey.get() == preset.to_string(),
            move || apply(preset),
        ));
    }
    let current = text(move || match hotkey.get().parse::<Hotkey>() {
        Ok(hotkey) => format!("当前 {}", hotkey.label()),
        Err(_) => format!("当前 {}", hotkey.get()),
    })
    .text_size(px(11.0))
    .text_color(move || theme().muted_foreground);
    let record = chip(
        "录制…",
        move || recording.get(),
        move || {
            recording.set(true);
            set_timeout(Duration::from_millis(20), move || recorder.focus());
        },
    );

    let hotkey_controls = view().flex_col().gap(px(6.0)).child(hotkey_chips).child(
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(current)
            .child(record),
    );

    // Format and JPEG quality.
    let mut format_chips = view().flex_row().items_center().gap(px(4.0));
    for option in [ImageFormat::Png, ImageFormat::Jpeg] {
        let apply = apply_format;
        format_chips = format_chips.child(chip(
            option.as_str().to_uppercase(),
            move || format.get() == option,
            move || apply(option),
        ));
    }
    let mut quality_chips = view().flex_row().items_center().gap(px(4.0));
    for option in [70u8, 80, 90, 95] {
        let apply = apply_quality;
        quality_chips = quality_chips.child(chip(
            option.to_string(),
            move || quality.get() == option,
            move || apply(option),
        ));
    }
    let format_controls = view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(format_chips)
        .child(
            text("质量")
                .text_size(px(11.0))
                .text_color(move || theme().muted_foreground),
        )
        .child(quality_chips);

    // The six preset colours and three weights.
    let mut swatches = view().flex_row().items_center().gap(px(6.0));
    for (index, preset) in PRESETS.iter().enumerate() {
        let index = index as u8;
        let apply = apply_color;
        let hex = ((preset.r as u32) << 16) | ((preset.g as u32) << 8) | preset.b as u32;
        swatches = swatches.child(
            view()
                .size(px(18.0))
                .rounded(px(9.0))
                .border_2()
                .border_color(move || {
                    if color_index.get() == index {
                        theme().foreground
                    } else {
                        theme().border
                    }
                })
                .bg(AdaptiveColor::rgb(hex, hex))
                .role(AccessibilityRole::Button)
                .label(format!("标注颜色 {}", index + 1))
                .focusable(true)
                .on_press(move || apply(index))
                .into_element(),
        );
    }
    let mut weight_chips = view().flex_row().items_center().gap(px(4.0));
    for (index, weight) in Weight::ALL.iter().enumerate() {
        let index = index as u8;
        let label = match weight {
            Weight::Thin => "细",
            Weight::Medium => "中",
            Weight::Thick => "粗",
        };
        let apply = apply_weight;
        weight_chips = weight_chips.child(chip(
            label,
            move || weight_index.get() == index,
            move || apply(index),
        ));
    }
    let annotate_controls = view()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(swatches)
        .child(weight_chips);

    // Toggles write immediately, including the LaunchAgent.
    let magnifier_switch = toggle_switch(
        "放大镜",
        "框选时在选区旁显示像素放大镜。",
        magnifier,
        move |next| {
            state.with(|config| config.show_magnifier = next);
            save();
        },
    );

    let login_switch = toggle_switch(
        "登录时启动",
        "写入 ~/Library/LaunchAgents 的标准 LaunchAgent。",
        launch_at_login,
        move |next| match if next {
            launch_agent::enable()
        } else {
            launch_agent::disable()
        } {
            Ok(()) => {
                state.with(|config| config.launch_at_login = next);
                save();
            }
            Err(error) => {
                launch_at_login.set(!next);
                state.with(|config| config.launch_at_login = !next);
                log::error!("settings: login item: {error}");
                status.set(format!("登录项设置失败：{error}"));
            }
        },
    );

    // The save directory: editable and pickable.
    let path_input = input()
        .value(move || save_dir.get())
        .on_change(move |value: &str| {
            let value = value.to_owned();
            save_dir.set(value.clone());
            state.with(|config| config.save_dir = PathBuf::from(value));
            save();
        })
        .h(px(26.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(move || theme().input)
        .bg(move || theme().background)
        .text_size(px(12.0))
        .text_color(move || theme().foreground)
        .flex_1();
    let browse = move || {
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
                        save_now(state, status);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    log::warn!("settings: folder picker: {error}");
                    status.set(format!("无法打开目录选择器：{error}"));
                }
            }
        });
    };
    let path_controls = view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .child(path_input)
        .child(
            button()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(move || theme().muted)
                .active(|style| style.opacity(0.7))
                .on_press(browse)
                .child(
                    text("选择…")
                        .text_size(px(12.0))
                        .text_color(move || theme().foreground),
                ),
        );

    let prefix_input = input()
        .value(move || prefix.get())
        .on_change(move |value: &str| {
            let value = value.to_owned();
            prefix.set(value.clone());
            state.with(|config| config.file_prefix = value);
            save();
        })
        .w(px(150.0))
        .h(px(26.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(move || theme().input)
        .bg(move || theme().background)
        .text_size(px(12.0))
        .text_color(move || theme().foreground);

    // A footer that says where the config is and whether the last write
    // succeeded.
    let config_path = Config::path();
    let footer = view()
        .flex_col()
        .gap(px(3.0))
        .pt(px(2.0))
        .child(
            text(move || status.get())
                .text_size(px(11.0))
                .text_color(move || theme().muted_foreground),
        )
        .child(
            text(format!("配置文件：{}", config_path.display()))
                .text_size(px(10.0))
                .text_color(move || theme().muted_foreground),
        );

    let done = button()
        .px(px(14.0))
        .py(px(5.0))
        .rounded(px(7.0))
        .bg(move || theme().primary)
        .active(|style| style.opacity(0.7))
        .on_press(|| current_window().close())
        .child(
            text("完成")
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || theme().primary_foreground),
        );

    let mut general_rows = vec![stacked_row(
        "全局快捷键",
        "截图时在任何 app 中都可用；录制时按 Esc 取消。",
        hotkey_controls.into_element(),
    )];
    general_rows.push(
        when(
            move || recording.get(),
            move || record_pad(recorder, recording, status, apply_hotkey),
        )
        .into_element(),
    );
    general_rows.push(stacked_row(
        "保存目录",
        "保存截图时的默认位置（仍可在保存面板中更改）。",
        path_controls.into_element(),
    ));
    general_rows.push(row(
        "文件名前缀",
        Some("保存文件按 前缀-日期-时间 命名。"),
        prefix_input.into_element(),
    ));
    general_rows.push(row(
        "图片格式",
        Some("PNG 无损；JPEG 更小，质量越高越清晰。"),
        format_controls.into_element(),
    ));

    let annotate_rows = vec![
        row(
            "默认颜色",
            Some("新标注使用的颜色。"),
            annotate_controls.into_element(),
        ),
        magnifier_switch,
    ];

    let startup_rows = vec![login_switch];

    view()
        .flex_col()
        .flex_1()
        .bg(move || theme().background)
        .child(
            scroll().flex_1().child(
                view()
                    .flex_col()
                    .gap(px(16.0))
                    .p(px(18.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                text("koma 设置")
                                    .text_size(px(17.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(move || theme().foreground),
                            )
                            .child(done),
                    )
                    .child(section("通用", general_rows))
                    .child(section("标注", annotate_rows))
                    .child(section("启动", startup_rows))
                    .child(footer),
            ),
        )
}

/// The recorder: a focusable field that takes the next chord; Escape
/// cancels. `KeyCapture::All` keeps the panel's buttons from acting on the
/// keys while it is focused.
fn record_pad(
    recorder: ElementRef,
    recording: Signal<bool>,
    status: Signal<String>,
    apply: impl Fn(Hotkey) + 'static,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap_2()
        .p(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(move || theme().ring)
        .bg(move || theme().muted)
        .element_ref(&recorder)
        .focusable(true)
        .capture_keys(KeyCapture::All)
        .on_key_down(move |event: &KeyEvent| {
            if event.repeat {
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
                status.set("请同时按住 ⌃、⌥ 或 ⌘，再按一个键。".to_owned());
                return;
            }
            if code == "Escape" {
                recording.set(false);
                status.set("已取消录制。".to_owned());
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
                None if modifiers & (MOD_CONTROL | MOD_OPTION | MOD_CMD) == 0 => status
                    .set("需要 ⌃、⌥ 或 ⌘ 作为修饰键（只按 Shift 会抢走正常输入）。".to_owned()),
                None => status.set("这个键暂不支持作为全局快捷键。".to_owned()),
            }
        })
        .on_blur(move || recording.set(false))
        .child(
            text("请按下新的快捷键…（Esc 取消）")
                .text_size(px(12.0))
                .text_color(move || theme().foreground),
        )
}

/// A settings block whose control needs the card's full width: the title
/// and explanation, then the control underneath.
fn stacked_row(title: &'static str, detail: &'static str, control: AnyElement) -> AnyElement {
    view()
        .flex_col()
        .gap(px(3.0))
        .py(px(9.0))
        .child(
            text(title)
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || theme().foreground),
        )
        .child(
            text(detail)
                .text_size(px(11.0))
                .text_color(move || theme().muted_foreground),
        )
        .child(view().pt(px(4.0)).child(control))
        .into_element()
}

/// A labelled settings row: a title and an explanation, then the control.
fn row(title: &'static str, detail: Option<&'static str>, control: AnyElement) -> AnyElement {
    view()
        .flex_row()
        .items_center()
        .gap(px(14.0))
        .py(px(9.0))
        .child(
            view()
                .flex_col()
                .gap(px(2.0))
                .flex_1()
                .child(
                    text(title)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || theme().foreground),
                )
                .children(detail.map(|detail| {
                    text(detail)
                        .text_size(px(11.0))
                        .text_color(move || theme().muted_foreground)
                        .into_element()
                })),
        )
        .child(control)
        .into_element()
}

/// A grouped section: a small uppercase-ish heading and a card of rows.
fn section(title: &'static str, rows: Vec<AnyElement>) -> AnyElement {
    view()
        .flex_col()
        .gap(px(5.0))
        .child(
            text(title)
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || theme().muted_foreground),
        )
        .child(
            view()
                .flex_col()
                .px(px(14.0))
                .py(px(2.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(move || theme().border)
                .bg(move || theme().card)
                .children(rows),
        )
        .into_element()
}

/// A compact segmented-control chip.
fn chip(
    label: impl Into<SharedString>,
    selected: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    let label: SharedString = label.into();
    let selected: Rc<dyn Fn() -> bool> = Rc::new(selected);
    let background = selected.clone();
    let foreground = selected;
    button()
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(move || {
            if background() {
                theme().primary
            } else {
                theme().muted
            }
        })
        .active(|style| style.opacity(0.7))
        .on_press(on_press)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || {
                    if foreground() {
                        theme().primary_foreground
                    } else {
                        theme().foreground
                    }
                }),
        )
        .into_element()
}

/// An on/off row with a native-looking switch. The switch is a real
/// `switch` for assistive technologies and takes Space / Return too.
fn toggle_switch(
    title: &'static str,
    detail: &'static str,
    value: Signal<bool>,
    on_change: impl Fn(bool) + 'static,
) -> AnyElement {
    let change: Rc<dyn Fn(bool)> = Rc::new(on_change);
    let pressed = {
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
    row(
        title,
        Some(detail),
        view()
            .flex_row()
            .items_center()
            .w(px(38.0))
            .h(px(22.0))
            .p(px(2.0))
            .rounded(px(11.0))
            .bg(move || {
                if value.get() {
                    theme().primary
                } else {
                    theme().muted
                }
            })
            .border_1()
            .border_color(move || theme().border)
            .role(AccessibilityRole::Switch)
            .label(title)
            .accessibility_state(move || AccessibilityState {
                checked: Some(if value.get() {
                    Checked::True
                } else {
                    Checked::False
                }),
                ..AccessibilityState::default()
            })
            .focusable(true)
            .on_press(pressed)
            .on_key_down(keyed)
            .child(
                view()
                    .size(px(18.0))
                    .rounded(px(9.0))
                    .bg(move || theme().background)
                    .ml(move || if value.get() { px(16.0) } else { px(0.0) }),
            )
            .into_element(),
    )
}

/// Writes the current state to the config and asks the agent to reload.
fn save_now(state: Stored<Config>, status: Signal<String>) {
    let result = state.with(|config| {
        config.normalize();
        config.save()
    });
    match result {
        Ok(()) => match config::notify_reload() {
            Ok(()) => status.set("已保存".to_owned()),
            Err(error) => {
                log::warn!("settings: config saved but reload stamp failed: {error}");
                status.set("已保存（koma 将在下次启动时读取）".to_owned());
            }
        },
        Err(error) => {
            log::error!("settings: cannot save config: {error}");
            status.set(format!("保存失败：{error}"));
        }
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
}
