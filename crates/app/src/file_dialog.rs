// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! `arke.exe --dialog`: hosts Arke's own full browser window as a file/folder Open or Save dialog
//! for the per-user COM proxy (`arke_dialog.dll`).
//!
//! Reads one JSON [`DialogRequest`] line from stdin, opens a single standalone window reusing
//! Arke's `Workspace` and `Explorer`, docks a themed dialog bar at the bottom, writes one JSON
//! [`DialogReply`] line to stdout when confirmed/cancelled/fallback is chosen, and exits cleanly.

use std::io::{BufRead, Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arke_core::RealFs;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Entity, Focusable, MouseButton, QuitMode,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px, size,
};
use gpui_platform::application;
use rust_i18n::t;
use serde::{Deserialize, Serialize};

use crate::assets::Assets;
use crate::components::{Button, ButtonSize, ButtonVariant};
use crate::explorer::{Explorer, Services};
use crate::platform::{self, SystemShell};
use crate::settings::SettingsStore;
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{self, UiFont as _};
use crate::window_place::{min_window_size, use_mica};
use crate::workspace::Workspace;

/// CLI flag starting Arke in file dialog mode.
pub(crate) const ARG: &str = "--dialog";

/// Which kind of dialog the caller asked for (mirrors `arke_dialog::protocol::DialogMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DialogMode {
    Open,
    Save,
    Folder,
}

/// One file type filter entry (mirrors `arke_dialog::protocol::FileTypeSpec`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileTypeSpec {
    pub(crate) name: String,
    pub(crate) pattern: String,
}

/// Request sent on stdin (mirrors `arke_dialog::protocol::DialogRequest`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors Win32 FILEOPENDIALOGOPTIONS flags"
)]
pub(crate) struct DialogRequest {
    pub(crate) mode: DialogMode,
    pub(crate) owner: Option<isize>,
    pub(crate) title: Option<String>,
    pub(crate) ok_label: Option<String>,
    pub(crate) file_name_label: Option<String>,
    pub(crate) folder: Option<String>,
    pub(crate) default_folder: Option<String>,
    pub(crate) file_name: Option<String>,
    pub(crate) default_ext: Option<String>,
    pub(crate) file_types: Vec<FileTypeSpec>,
    pub(crate) file_type_index: u32,
    pub(crate) multi_select: bool,
    pub(crate) show_hidden: bool,
    pub(crate) overwrite_prompt: bool,
    pub(crate) file_must_exist: bool,
    pub(crate) path_must_exist: bool,
    pub(crate) create_prompt: bool,
    pub(crate) force_filesystem: bool,
    pub(crate) add_to_recent: bool,
}

/// Reply written to stdout (mirrors `arke_dialog::protocol::DialogReply`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum DialogReply {
    Selected {
        paths: Vec<String>,
        file_type_index: u32,
    },
    Cancelled,
    Fallback,
}

/// Active state for an `arke.exe --dialog` window.
pub(crate) struct DialogSession {
    pub(crate) request: DialogRequest,
    active_type: usize,
    input: Entity<TextInput>,
    last_selection: Vec<PathBuf>,
    menu_open: bool,
    confirm_overwrite: Option<PathBuf>,
    error_note: Option<String>,
    replied: bool,
    closing: bool,
}

impl gpui::Global for DialogSession {}

/// Whether this process is running as an `arke.exe --dialog` picker window.
pub(crate) fn is_active(cx: &App) -> bool {
    cx.has_global::<DialogSession>()
}

/// Writes one JSON reply line to stdout (at most once).
fn emit_reply(reply: &DialogReply) {
    if let Ok(line) = serde_json::to_string(reply) {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
}

/// Maximum time to wait for the dialog proxy to reclaim foreground and close stdin before quitting.
const FOREGROUND_HANDOFF_TIMEOUT: Duration = Duration::from_millis(300);

/// Finishes the dialog session with `reply`, hands foreground back to the owner window before
/// closing so Windows never jumps to another window while the owner is still disabled, and exits.
fn finish(reply: DialogReply, cx: &mut App) {
    let owner = if cx.has_global::<DialogSession>() {
        let session = cx.global_mut::<DialogSession>();
        if session.replied {
            return;
        }
        session.replied = true;
        session.request.owner
    } else {
        return;
    };
    // Grant the host process foreground rights while this dialog window is still active.
    if let Some(hwnd) = owner {
        platform::allow_foreground_for_window(hwnd);
    }
    emit_reply(&reply);
    // Keep the dialog window alive until the host re-enables and activates its own window and
    // closes our stdin pipe (typically < 5 ms), capped by `FOREGROUND_HANDOFF_TIMEOUT`.
    let (done_tx, done_rx) = flume::bounded::<()>(1);
    let _ = std::thread::Builder::new()
        .name("dialog-close-wait".into())
        .spawn(move || {
            let mut byte = [0u8; 1];
            let _ = std::io::stdin().read(&mut byte);
            let _ = done_tx.send(());
        });
    let quit_now = |cx: &mut App| {
        if cx.has_global::<DialogSession>() {
            cx.global_mut::<DialogSession>().closing = true;
        }
        cx.quit();
    };
    cx.spawn(async move |cx| {
        let _ = done_rx.recv_async().await;
        cx.update(quit_now);
    })
    .detach();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(FOREGROUND_HANDOFF_TIMEOUT)
            .await;
        cx.update(quit_now);
    })
    .detach();
}

/// Cancels the dialog if no reply was emitted yet.
pub(crate) fn cancel(cx: &mut App) {
    finish(DialogReply::Cancelled, cx);
}

/// Falls back to Windows' native dialog (`comdlg32.dll`).
pub(crate) fn fallback_to_windows(cx: &mut App) {
    finish(DialogReply::Fallback, cx);
}

/// Checks whether a file name matches a semicolon-separated wildcard pattern such as
/// `*.wxml;*.wxss;*.js`. Folders are never filtered out by the caller.
pub(crate) fn matches_filter(name: &str, pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return true;
    }
    let name_lower = name.to_ascii_lowercase();
    for raw in trimmed.split(';') {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() || pat == "*" || pat == "*.*" {
            return true;
        }
        if wildcard_match(&pat, &name_lower) {
            return true;
        }
    }
    false
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((s_pi, s_ti)) = star {
            pi = s_pi + 1;
            let next_ti = s_ti + 1;
            star = Some((s_pi, next_ti));
            ti = next_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Extracts the first concrete extension (without leading dot) from a semicolon-separated
/// wildcard filter such as `"*.png;*.jpg"`. Returns `None` for catch-all patterns like `"*.*"`.
fn first_filter_ext(pattern: &str) -> Option<&str> {
    for raw in pattern.split(';') {
        let pat = raw.trim();
        let Some(ext) = pat.strip_prefix("*.") else {
            continue;
        };
        if !ext.is_empty() && !ext.contains(['*', '?', '.', '\\', '/']) {
            return Some(ext);
        }
    }
    None
}

/// Active wildcard pattern of the dialog session, if filtering files.
pub(crate) fn active_pattern(cx: &App) -> Option<&str> {
    let session = cx.try_global::<DialogSession>()?;
    if session.request.mode == DialogMode::Folder {
        return None;
    }
    session
        .request
        .file_types
        .get(session.active_type)
        .map(|ft| ft.pattern.as_str())
        .filter(|p| {
            let trimmed = p.trim();
            !trimmed.is_empty() && trimmed != "*" && trimmed != "*.*"
        })
}

/// Formats selected file names for the filename input box.
fn format_names(paths: &[PathBuf]) -> String {
    match paths {
        [] => String::new(),
        [one] => one.file_name().map_or_else(
            || one.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        ),
        many => many
            .iter()
            .filter_map(|p| {
                p.file_name()
                    .map(|n| format!("\"{}\"", n.to_string_lossy()))
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Parses the filename box text into one or more paths relative to `dir`.
fn parse_typed_paths(
    text: &str,
    dir: &Path,
    default_ext: Option<&str>,
    is_save: bool,
) -> Vec<PathBuf> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let tokens: Vec<String> = if trimmed.contains('"') {
        let mut list = Vec::new();
        let mut rest = trimmed;
        while let Some(start) = rest.find('"') {
            rest = &rest[start + 1..];
            if let Some(end) = rest.find('"') {
                let item = rest[..end].trim();
                if !item.is_empty() {
                    list.push(item.to_owned());
                }
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        list
    } else {
        vec![trimmed.to_owned()]
    };
    tokens
        .into_iter()
        .map(|token| {
            let raw = PathBuf::from(&token);
            let mut path = if raw.is_absolute() {
                raw
            } else {
                dir.join(raw)
            };
            if is_save
                && path.extension().is_none()
                && let Some(ext) = default_ext
                    .map(|e| e.trim_start_matches('.'))
                    .filter(|e| !e.is_empty())
            {
                let mut name = path.as_os_str().to_os_string();
                name.push(".");
                name.push(ext);
                path = PathBuf::from(name);
            }
            path
        })
        .collect()
}

/// Syncs Explorer selection into the dialog filename box (when the input isn't actively focused).
pub(crate) fn sync_from_explorer(explorer: &Entity<Explorer>, window: &Window, cx: &mut App) {
    let Some((mode, input, input_focused, last_selection)) =
        cx.try_global::<DialogSession>().map(|s| {
            (
                s.request.mode,
                s.input.clone(),
                s.input.read(cx).focus_handle(cx).is_focused(window),
                s.last_selection.clone(),
            )
        })
    else {
        return;
    };
    let selected: Vec<PathBuf> = explorer
        .read(cx)
        .menu_targets()
        .into_iter()
        .filter(|(_, is_dir)| {
            if mode == DialogMode::Folder {
                *is_dir
            } else {
                !*is_dir
            }
        })
        .map(|(path, _)| path)
        .collect();
    if selected == last_selection {
        return;
    }
    cx.global_mut::<DialogSession>()
        .last_selection
        .clone_from(&selected);
    if !input_focused && !selected.is_empty() {
        let formatted = format_names(&selected);
        input.update(cx, |inp, cx| inp.set_text(formatted, cx));
    }
}

/// Called from `Explorer::open_index` / `open_files` / `open_file_elsewhere` when double-clicking
/// or pressing Enter on a file.
pub(crate) fn submit_from_list(mut paths: Vec<PathBuf>, cx: &mut App) {
    let Some(mode) = cx.try_global::<DialogSession>().map(|s| s.request.mode) else {
        return;
    };
    if mode == DialogMode::Folder || paths.is_empty() {
        return;
    }
    let session = cx.global::<DialogSession>();
    if !session.request.multi_select && paths.len() > 1 {
        paths.truncate(1);
    }
    let overwrite = mode == DialogMode::Save && session.request.overwrite_prompt;
    let file_type_index = (session.active_type as u32) + 1;
    if overwrite && let Some(first) = paths.first().filter(|p| p.exists()) {
        cx.global_mut::<DialogSession>().confirm_overwrite = Some(first.clone());
        cx.global_mut::<DialogSession>().error_note = None;
        return;
    }
    finish(
        DialogReply::Selected {
            paths: paths
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            file_type_index,
        },
        cx,
    );
}

fn confirm_folder(
    dir: Option<PathBuf>,
    typed: &str,
    last_selection: &[PathBuf],
    file_type_index: u32,
    cx: &mut App,
) {
    let selected_dir = last_selection.first().cloned().filter(|p| p.is_dir());
    let chosen = if typed.trim().is_empty() {
        let Some(p) = selected_dir.or(dir) else {
            return;
        };
        p
    } else if let Some(selected) = selected_dir
        .as_ref()
        .filter(|_| typed.trim() == format_names(last_selection))
    {
        selected.clone()
    } else {
        let base = dir.unwrap_or_else(platform::paths::home);
        parse_typed_paths(typed, &base, None, false)
            .into_iter()
            .next()
            .unwrap_or(base)
    };
    if !chosen.is_dir() {
        cx.global_mut::<DialogSession>().error_note =
            Some(t!("dialog.folder_missing").into_owned());
        return;
    }
    finish(
        DialogReply::Selected {
            paths: vec![chosen.to_string_lossy().into_owned()],
            file_type_index,
        },
        cx,
    );
}

/// Confirms the current filename box or selection when pressing the primary action button or Enter.
pub(crate) fn confirm_current(explorer: &Entity<Explorer>, cx: &mut App) {
    let dir = explorer.read(cx).current_path().map(Path::to_path_buf);
    let (
        mode,
        typed,
        last_selection,
        save_ext,
        overwrite_prompt,
        file_must_exist,
        path_must_exist,
        file_type_index,
        multi,
    ) = {
        let Some(session) = cx.try_global::<DialogSession>() else {
            return;
        };
        let filter_ext = session
            .request
            .file_types
            .get(session.active_type)
            .and_then(|ft| first_filter_ext(&ft.pattern))
            .map(str::to_owned);
        (
            session.request.mode,
            session.input.read(cx).text().to_owned(),
            session.last_selection.clone(),
            filter_ext.or_else(|| session.request.default_ext.clone()),
            session.request.overwrite_prompt,
            session.request.file_must_exist,
            session.request.path_must_exist,
            (session.active_type as u32) + 1,
            session.request.multi_select,
        )
    };
    if mode == DialogMode::Folder {
        confirm_folder(dir, &typed, &last_selection, file_type_index, cx);
        return;
    }
    let mut paths = if !last_selection.is_empty()
        && (typed.trim().is_empty() || typed.trim() == format_names(&last_selection))
    {
        last_selection
    } else if let Some(dir) = dir {
        parse_typed_paths(&typed, &dir, save_ext.as_deref(), mode == DialogMode::Save)
    } else {
        Vec::new()
    };
    if paths.is_empty() {
        return;
    }
    if !multi && paths.len() > 1 {
        paths.truncate(1);
    }
    if mode == DialogMode::Open {
        if let [only] = paths.as_slice()
            && only.is_dir()
        {
            return;
        }
        if file_must_exist && paths.iter().any(|p| !p.exists()) {
            cx.global_mut::<DialogSession>().error_note =
                Some(t!("dialog.file_missing").into_owned());
            return;
        }
    } else {
        if let Some(target) = paths.first() {
            if target.is_dir() {
                return;
            }
            if path_must_exist && target.parent().is_some_and(|parent| !parent.is_dir()) {
                cx.global_mut::<DialogSession>().error_note =
                    Some(t!("dialog.folder_missing").into_owned());
                return;
            }
        }
        if overwrite_prompt && let Some(existing) = paths.first().filter(|p| p.exists()) {
            cx.global_mut::<DialogSession>().confirm_overwrite = Some(existing.clone());
            cx.global_mut::<DialogSession>().error_note = None;
            return;
        }
    }
    finish(
        DialogReply::Selected {
            paths: paths
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            file_type_index,
        },
        cx,
    );
}

/// Renders the bottom dialog bar (and overwrite confirmation modal) when running `--dialog`.
pub(crate) fn render_bar(
    workspace: &Workspace,
    window: &Window,
    cx: &mut App,
) -> Option<AnyElement> {
    if !cx.has_global::<DialogSession>() {
        return None;
    }
    let explorer_entity = workspace.active_view().clone();
    let (
        mode,
        input,
        file_name_label,
        ok_label,
        file_types,
        active_type,
        menu_open,
        confirm_overwrite,
        error_note,
    ) = {
        let session = cx.global::<DialogSession>();
        let ok = session
            .request
            .ok_label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| match session.request.mode {
                DialogMode::Open => t!("dialog.open").into_owned(),
                DialogMode::Save => t!("dialog.save").into_owned(),
                DialogMode::Folder => t!("dialog.select_folder").into_owned(),
            });
        let label = session
            .request
            .file_name_label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| match session.request.mode {
                DialogMode::Folder => t!("dialog.folder_name").into_owned(),
                DialogMode::Open | DialogMode::Save => t!("dialog.file_name").into_owned(),
            });
        (
            session.request.mode,
            session.input.clone(),
            label,
            ok,
            session.request.file_types.clone(),
            session.active_type,
            session.menu_open,
            session.confirm_overwrite.clone(),
            session.error_note.clone(),
        )
    };
    let pattern = active_pattern(cx).map(str::to_owned);
    explorer_entity.update(cx, |ex, _| ex.sync_dialog_filter(pattern.as_deref()));
    sync_from_explorer(&explorer_entity, window, cx);
    let filter_picker =
        render_filter_picker(mode, &file_types, active_type, menu_open, &explorer_entity);
    let bar = render_dialog_footer(
        error_note,
        file_name_label,
        input,
        filter_picker,
        ok_label,
        explorer_entity,
    );
    let element = if let Some(path) = confirm_overwrite {
        render_overwrite_prompt(bar, &path, active_type)
    } else {
        bar
    };
    Some(element)
}

fn format_filter_label(spec: &FileTypeSpec) -> String {
    let name = spec.name.trim();
    let pattern = spec.pattern.trim();
    if name.is_empty() {
        return pattern.to_owned();
    }
    if pattern.is_empty() || name.contains('(') {
        return name.to_owned();
    }
    format!("{name} ({pattern})")
}

fn render_filter_picker(
    mode: DialogMode,
    file_types: &[FileTypeSpec],
    active_type: usize,
    menu_open: bool,
    explorer_entity: &Entity<Explorer>,
) -> Option<gpui::Div> {
    if mode == DialogMode::Folder || file_types.is_empty() {
        return None;
    }
    let label = file_types
        .get(active_type)
        .map_or_default(format_filter_label);
    let list = file_types.to_vec();
    let explorer = explorer_entity.clone();
    Some(
        div()
            .relative()
            .flex_shrink_0()
            .child(
                div()
                    .id("dialog-filter-btn")
                    .w(px(220.))
                    .h(theme::h_ctl())
                    .px(theme::s_8())
                    .rounded(theme::r_row())
                    .bg(theme::surface())
                    .border_1()
                    .border_color(theme::line())
                    .hover(|s| s.bg(theme::wash()))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_6())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(theme::fs_12())
                            .text_color(theme::text())
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_subtle())
                            .flex_shrink_0()
                            .child("▾"),
                    )
                    .on_click(|_, _, cx| {
                        let open = cx.global::<DialogSession>().menu_open;
                        cx.global_mut::<DialogSession>().menu_open = !open;
                    }),
            )
            .when(menu_open, move |d| {
                d.child(render_filter_menu(list, active_type, explorer))
            }),
    )
}

fn render_filter_menu(
    list: Vec<FileTypeSpec>,
    active_type: usize,
    explorer: Entity<Explorer>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("dialog-filter-menu")
        .occlude()
        .on_mouse_down_out(|_, _, cx| {
            if cx.has_global::<DialogSession>() {
                cx.global_mut::<DialogSession>().menu_open = false;
            }
        })
        .absolute()
        .bottom(px(38.))
        .right_0()
        .w(px(320.))
        .max_h(px(220.))
        .overflow_y_scroll()
        .p(theme::s_4())
        .rounded(theme::r_8())
        .bg(theme::overlay())
        .border_1()
        .border_color(theme::line())
        .shadow(theme::elev_float())
        .flex()
        .flex_col()
        .gap(theme::s_2())
        .children(list.into_iter().enumerate().map(|(ix, spec)| {
            let text = format_filter_label(&spec);
            let active = ix == active_type;
            let explorer_for_click = explorer.clone();
            div()
                .id(("dialog-filter-opt", ix))
                .w_full()
                .px(theme::s_8())
                .py(theme::s_6())
                .rounded(theme::r_row())
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(theme::fs_12())
                .text_color(theme::text())
                .when(active, |el| el.bg(theme::selection()))
                .hover(|s| s.bg(theme::wash()))
                .cursor_pointer()
                .child(text)
                .on_click(move |_, _, cx| {
                    let st = cx.global_mut::<DialogSession>();
                    st.active_type = ix;
                    st.menu_open = false;
                    explorer_for_click.update(cx, |_, cx| cx.notify());
                })
        }))
}

fn render_dialog_footer(
    error_note: Option<String>,
    file_name_label: String,
    input: Entity<TextInput>,
    filter_picker: Option<gpui::Div>,
    ok_label: String,
    explorer_confirm: Entity<Explorer>,
) -> AnyElement {
    div()
        .occlude()
        .w_full()
        .px(theme::s_16())
        .py(theme::s_12())
        .bg(theme::frame_solid())
        .border_t_1()
        .border_color(theme::line())
        .flex()
        .flex_col()
        .gap(theme::s_8())
        .ui_font()
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme::s_8())
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_subtle())
                        .flex_shrink_0()
                        .child(file_name_label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.))
                        .h(theme::h_ctl())
                        .px(theme::s_8())
                        .rounded(theme::r_row())
                        .bg(theme::surface())
                        .border_1()
                        .border_color(theme::line())
                        .flex()
                        .items_center()
                        .child(div().flex_1().min_w_0().child(input)),
                )
                .children(filter_picker),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            Button::new(
                                "dialog-native-fallback",
                                t!("dialog.use_windows").into_owned(),
                            )
                            .variant(ButtonVariant::Quiet)
                            .size(ButtonSize::Small)
                            .on_click(|_, _, cx| fallback_to_windows(cx)),
                        )
                        .when_some(error_note, |d, note| {
                            d.child(
                                div()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::danger())
                                    .child(note),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            Button::new("dialog-cancel", t!("dialog.cancel").into_owned())
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Regular)
                                .on_click(|_, _, cx| cancel(cx)),
                        )
                        .child(
                            Button::new("dialog-confirm", ok_label)
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Regular)
                                .on_click(move |_, _, cx| {
                                    confirm_current(&explorer_confirm, cx);
                                }),
                        ),
                ),
        )
        .into_any_element()
}

fn render_overwrite_prompt(bar: AnyElement, path: &Path, active_type: usize) -> AnyElement {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let file_type_index = (active_type as u32) + 1;
    let path_text = path.to_string_lossy().into_owned();
    div()
        .relative()
        .w_full()
        .child(bar)
        .child(
            div()
                .occlude()
                .absolute()
                .inset_0()
                .bg(theme::scrim())
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_, _, _| {})
                .child(
                    div()
                        .w(px(360.))
                        .p(theme::s_16())
                        .rounded(theme::r_8())
                        .bg(theme::overlay())
                        .border_1()
                        .border_color(theme::line())
                        .shadow(theme::elev_float())
                        .flex()
                        .flex_col()
                        .gap(theme::s_12())
                        .ui_font()
                        .child(
                            div()
                                .text_size(theme::fs_14())
                                .text_color(theme::text())
                                .child(t!("dialog.overwrite_title", name = name).into_owned()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(theme::s_8())
                                .child(
                                    Button::new(
                                        "dialog-overwrite-cancel",
                                        t!("dialog.cancel").into_owned(),
                                    )
                                    .variant(ButtonVariant::Standard)
                                    .size(ButtonSize::Regular)
                                    .on_click(|_, _, cx| {
                                        cx.global_mut::<DialogSession>().confirm_overwrite = None;
                                    }),
                                )
                                .child(
                                    Button::new(
                                        "dialog-overwrite-confirm",
                                        t!("dialog.replace").into_owned(),
                                    )
                                    .variant(ButtonVariant::Primary)
                                    .size(ButtonSize::Regular)
                                    .on_click(
                                        move |_, _, cx| {
                                            finish(
                                                DialogReply::Selected {
                                                    paths: vec![path_text.clone()],
                                                    file_type_index,
                                                },
                                                cx,
                                            );
                                        },
                                    ),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

fn init_dialog_services(cx: &mut App) -> Services {
    crate::follow_settings::start_type_names(cx);
    platform::sys::sync_ui_settings(cx);
    crate::components::set_snap_to_default(
        cx,
        crate::components::SnapToDefault {
            enabled: platform::sys::snap_to_default_button,
            move_to: platform::sys::move_cursor_to,
        },
    );
    let store = SettingsStore::init(crate::settings::default_path(), cx);
    crate::commands::init(&store, cx);
    crate::folder_views::FolderViewStore::init(crate::folder_views::default_path(), cx);
    crate::search_history::SearchHistory::init(crate::search_history::default_path(), cx);
    crate::saved_workspaces::WorkspaceStore::init(crate::saved_workspaces::default_path(), cx);
    crate::shelf::ShelfStore::init(crate::shelf::default_path(), cx);
    crate::follow_settings::follow_language_setting(&store, cx);
    let remotes = crate::remote_shell::start(&store, cx);
    let system: Arc<dyn crate::shell::Shell> = Arc::new(SystemShell);
    let archives = crate::remote_shell::start_archives(Arc::clone(&system), &remotes, cx);
    let files = arke_remote::RoutingFs::new(Arc::new(RealFs), Arc::clone(&remotes));
    let shell = crate::remote_shell::RemoteShell::new(system, Arc::clone(&remotes));
    let listed = Arc::clone(&archives);
    let services = Services {
        fs: Arc::new(files.with_archives(listed)),
        shell: Arc::new(shell.with_archives(archives)),
        remotes,
    };
    let disk = (Arc::clone(&services.fs), Arc::clone(&services.shell));
    crate::tags::TagStore::init(crate::tags::default_path(), Some(disk), cx);
    crate::follow_settings::follow_drive_removals(cx, &services);
    crate::recycle_bin::follow_bin_held(Arc::clone(&services.shell), Arc::clone(&services.fs), cx);
    crate::global_search::GlobalSearch::init(
        Arc::clone(&services.fs),
        Arc::clone(&services.shell),
        crate::global_search::Roots::LocalDrives,
        crate::global_search::default_cache_path(),
        cx,
    );
    crate::finish_first::init(services.clone(), cx);
    services
}

fn dialog_window_options(title: String, cx: &App) -> WindowOptions {
    let window_bounds =
        WindowBounds::Windowed(Bounds::centered(None, size(px(1020.), px(660.)), cx));
    WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            appears_transparent: true,
            ..Default::default()
        }),
        window_decorations: Some(crate::chrome::DECORATIONS),
        focus: true,
        window_min_size: Some(min_window_size(None, cx)),
        window_background: if theme::mica() {
            gpui::WindowBackgroundAppearance::MicaBackdrop
        } else {
            gpui::WindowBackgroundAppearance::Opaque
        },
        ..Default::default()
    }
}

fn init_dialog_session(request: DialogRequest, cx: &mut App) -> Entity<TextInput> {
    let initial_name = request.file_name.as_deref().map_or_default(|s| {
        Path::new(s)
            .file_name()
            .map_or_else(|| s.to_owned(), |n| n.to_string_lossy().into_owned())
    });
    let active_type = request
        .file_type_index
        .saturating_sub(1)
        .min(request.file_types.len().saturating_sub(1) as u32) as usize;
    let input = cx.new(|cx| {
        let mut inp = TextInput::new("", cx);
        inp.set_text(initial_name, cx);
        inp
    });
    cx.set_global(DialogSession {
        request,
        active_type,
        input: input.clone(),
        last_selection: Vec::new(),
        menu_open: false,
        confirm_overwrite: None,
        error_note: None,
        replied: false,
        closing: false,
    });
    cx.on_app_quit(|cx| {
        if cx.has_global::<DialogSession>() {
            let session = cx.global_mut::<DialogSession>();
            if !session.replied {
                session.replied = true;
                emit_reply(&DialogReply::Cancelled);
            }
        }
        async {}
    })
    .detach();
    input
}

fn open_dialog_window(
    request: DialogRequest,
    initial_dir: PathBuf,
    title: String,
    started_at: Instant,
    services: Services,
    cx: &mut App,
) {
    let is_save = request.mode == DialogMode::Save;
    let input = init_dialog_session(request, cx);
    let input_sub_entity = input.clone();
    let input_focus_entity = input;
    let opened = cx.open_window(dialog_window_options(title, cx), move |window, cx| {
        if let Some(hwnd) = crate::shell::window_ref(window) {
            platform::sys::label_app_window(hwnd);
        }
        window.on_window_should_close(cx, |_, cx| {
            let closing = cx
                .try_global::<DialogSession>()
                .is_none_or(|session| session.closing);
            if closing {
                return true;
            }
            cancel(cx);
            false
        });
        let ws = cx.new(|cx| {
            let mut workspace = Workspace::new(
                services,
                initial_dir,
                false,
                None,
                None,
                started_at,
                window,
                cx,
            );
            workspace.mark_opened_on_folder();
            workspace.list_in_first_frame(cx);
            workspace
        });
        let ws_obs = ws.clone();
        cx.observe_global::<DialogSession>(move |cx| {
            ws_obs.update(cx, |_, cx| cx.notify());
        })
        .detach();
        let ws_for_input = ws.clone();
        cx.subscribe(
            &input_sub_entity,
            move |_, event: &InputEvent, cx| match event {
                InputEvent::Confirm => {
                    let explorer = ws_for_input.read(cx).active_view().clone();
                    confirm_current(&explorer, cx);
                }
                InputEvent::Cancel => cancel(cx),
                InputEvent::Changed => {
                    if cx.has_global::<DialogSession>() {
                        cx.global_mut::<DialogSession>().error_note = None;
                    }
                }
            },
        )
        .detach();
        if is_save {
            let focus_handle = input_focus_entity.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
        ws
    });
    match opened {
        Ok(handle) => {
            let _ = handle.update(cx, |_, window, _| {
                crate::app_windows::bring_to_front(window, None);
            });
        }
        Err(_) => fallback_to_windows(cx),
    }
}

/// Entry point of `arke.exe --dialog`.
pub(crate) fn run_cli() -> std::process::ExitCode {
    let mut line = String::new();
    let request = std::io::stdin()
        .lock()
        .read_line(&mut line)
        .ok()
        .and_then(|_| serde_json::from_str::<DialogRequest>(line.trim()).ok());
    let Some(request) = request else {
        emit_reply(&DialogReply::Fallback);
        return std::process::ExitCode::SUCCESS;
    };
    crate::crashlog::init();
    platform::sys::refresh_ui_settings();
    rust_i18n::set_locale(&platform::sys::ui_locale());
    theme::set_mica_available(use_mica());
    let initial_dir = initial_folder(&request);
    arke_core::fs::mark_ui_thread();
    arke_core::archive::set_free_space(platform::sys::free_space);
    arke_core::fs::set_windows_share_check(platform::sys::is_windows_share);
    let ahead = crate::explorer::ahead::ColdStart::begin(&initial_dir);
    let started_at = Instant::now();
    let title = request
        .title
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| match request.mode {
            DialogMode::Open => t!("dialog.open").into_owned(),
            DialogMode::Save => t!("dialog.save_as").into_owned(),
            DialogMode::Folder => t!("dialog.select_folder").into_owned(),
        });
    let app = application().with_assets(Assets);
    app.run(move |cx| {
        cx.set_quit_mode(QuitMode::LastWindowClosed);
        let services = init_dialog_services(cx);
        if let Some(ahead) = &ahead {
            ahead.hand_to(cx);
        }
        open_dialog_window(request, initial_dir, title, started_at, services, cx);
        crate::explorer::ahead::end(cx);
        crate::child_hosts::prewarm_shell_host();
        let settings = &SettingsStore::global(cx).read(cx).settings;
        let own = crate::custom_commands::keys(&settings.commands).into_iter();
        let mut pinned = settings.menu_pinned.clone();
        pinned.extend(own.map(str::to_owned));
        let _ = std::thread::Builder::new()
            .name("menu-icons-load".into())
            .spawn(move || {
                crate::menu_pin_looks::load(&pinned);
                crate::menu_rows::load();
            });
        cx.activate(true);
    });
    std::process::ExitCode::SUCCESS
}

fn initial_folder(request: &DialogRequest) -> PathBuf {
    for candidate in [
        request.folder.as_deref(),
        request.default_folder.as_deref(),
        request
            .file_name
            .as_deref()
            .and_then(|p| Path::new(p).parent().and_then(Path::to_str)),
    ] {
        if let Some(raw) = candidate
            && !raw.is_empty()
        {
            let path = PathBuf::from(raw);
            if path.is_dir() {
                return path;
            }
        }
    }
    platform::paths::home()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_wildcard_lists() {
        assert!(matches_filter("page.wxml", "*.wxml;*.wxss;*.js"));
        assert!(matches_filter("STYLE.WXSS", "*.wxml;*.wxss;*.js"));
        assert!(!matches_filter("notes.txt", "*.wxml;*.wxss;*.js"));
        assert!(matches_filter("anything.bin", "*.*"));
        assert!(matches_filter("anything.bin", "*"));
        assert!(matches_filter("a.png", "?.png"));
        assert!(!matches_filter("ab.png", "?.png"));
    }

    #[test]
    fn parses_single_and_quoted_multi_names() {
        let dir = Path::new(r"C:\Work");
        assert_eq!(
            parse_typed_paths("report", dir, Some("docx"), true),
            vec![PathBuf::from(r"C:\Work\report.docx")]
        );
        assert_eq!(
            parse_typed_paths(r#""a.txt" "b.txt""#, dir, None, false),
            vec![
                PathBuf::from(r"C:\Work\a.txt"),
                PathBuf::from(r"C:\Work\b.txt"),
            ]
        );
        assert_eq!(first_filter_ext("*.webp;*.png"), Some("webp"));
        assert_eq!(first_filter_ext("*.*"), None);
        assert_eq!(first_filter_ext("*"), None);
    }

    #[test]
    fn reply_round_trips_matching_proxy_schema() {
        let reply = DialogReply::Selected {
            paths: vec![r"C:\Work\a.txt".into()],
            file_type_index: 2,
        };
        let json = serde_json::to_string(&reply).unwrap();
        assert!(json.contains("\"status\":\"selected\""));
        assert_eq!(serde_json::from_str::<DialogReply>(&json).unwrap(), reply);
    }
}
