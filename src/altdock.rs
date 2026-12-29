use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, DragSource, GestureClick, Image,
    Separator, prelude::*,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::BufRead;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;

use cyri_ipc::{
    Action, PositionChange, Request, Response, SizeChange, WorkspaceReferenceArg, socket::Socket,
};
use serde_json::Value;

use system_tray::client::{ActivateRequest, Client as TrayClient};
use system_tray::item::StatusNotifierItem;
use system_tray::menu::{
    MenuItem as TrayMenuItem, MenuType as TrayMenuType, ToggleState as TrayToggleState, TrayMenu,
};

fn capsule_state() -> Option<String> {
    let out = Command::new("capsule").arg("-D").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn desktop_needs_show() -> bool {
    capsule_state().as_deref() == Some("desktop")
}

fn signal_capsule() {
    match Command::new("pkill").args(["-USR1", "capsule"]).status() {
        Ok(s) if s.success() => {}
        Ok(s) => {
            eprintln!("[altDot] pkill found no capsule process ({s})");
            return;
        }
        Err(e) => {
            eprintln!("[altDot] Failed to show desktop: {e}");
            return;
        }
    }
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(300));
        if capsule_state().as_deref() != Some("desktop") {
            break;
        }
    }
}

#[allow(dead_code)]
fn show_desktop_then(window: &ApplicationWindow, f: impl FnOnce() + 'static) {
    window.set_visible(false);
    glib::timeout_add_local_once(Duration::from_millis(150), move || {
        signal_capsule();
        f();
    });
}

#[derive(Debug, Clone, PartialEq)]
pub struct CyriWindow {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace_id: Option<u64>,
    pub is_focused: bool,
    pub is_floating: bool,
    pub col: Option<usize>,
    pub tile: Option<usize>,
}

fn parse_scroll_pos(layout: &Value) -> (Option<usize>, Option<usize>) {
    let Some(arr) = layout
        .get("pos_in_scrolling_layout")
        .and_then(|p| p.as_array())
    else {
        return (None, None);
    };
    (
        arr.first().and_then(|v| v.as_u64()).map(|v| v as usize),
        arr.get(1).and_then(|v| v.as_u64()).map(|v| v as usize),
    )
}

fn parse_window(v: &Value) -> Option<CyriWindow> {
    let id = v.get("id")?.as_u64()?;
    let title = v
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    let app_id = v
        .get("app_id")
        .and_then(|a| a.as_str())
        .unwrap_or("")
        .to_string();
    let workspace_id = v.get("workspace_id").and_then(|w| w.as_u64());
    let is_focused = v
        .get("is_focused")
        .and_then(|f| f.as_bool())
        .unwrap_or(false);
    let is_floating = v
        .get("is_floating")
        .and_then(|f| f.as_bool())
        .unwrap_or(false);

    let (col, tile) = v
        .get("layout")
        .map(parse_scroll_pos)
        .unwrap_or((None, None));

    Some(CyriWindow {
        id,
        title,
        app_id,
        workspace_id,
        is_focused,
        is_floating,
        col,
        tile,
    })
}

fn windows_sorted(map: &HashMap<u64, CyriWindow>) -> Vec<CyriWindow> {
    let mut list: Vec<CyriWindow> = map.values().cloned().collect();
    list.sort_by(|a, b| {
        a.workspace_id
            .unwrap_or(0)
            .cmp(&b.workspace_id.unwrap_or(0))
            .then(a.is_floating.cmp(&b.is_floating))
            .then(
                a.col
                    .unwrap_or(usize::MAX)
                    .cmp(&b.col.unwrap_or(usize::MAX)),
            )
            .then(
                a.tile
                    .unwrap_or(usize::MAX)
                    .cmp(&b.tile.unwrap_or(usize::MAX)),
            )
            .then(a.id.cmp(&b.id))
    });
    list
}

fn get_cyri_windows_map() -> HashMap<u64, CyriWindow> {
    let mut map = HashMap::new();

    let out = Command::new("cyri").args(["msg", "-j", "windows"]).output();
    let Ok(out) = out else {
        return map;
    };
    if !out.status.success() {
        return map;
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return map;
    };
    let Some(arr) = parsed.as_array() else {
        return map;
    };

    for w in arr {
        if let Some(win) = parse_window(w) {
            map.insert(win.id, win);
        }
    }
    map
}

fn focus_window(id: u64) {
    let _ = Command::new("cyri")
        .args(["msg", "action", "focus-window", "--id", &id.to_string()])
        .spawn();
}

fn get_focused_window_id() -> Option<u64> {
    let out = Command::new("cyri")
        .args(["msg", "-j", "focused-window"])
        .output()
        .ok()?;

    if !out.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let parsed: Value = serde_json::from_str(&text).ok()?;

    if parsed.is_null() {
        return None;
    }

    parsed.get("id")?.as_u64()
}

fn get_window_position(id: u64) -> Option<(f64, f64, bool)> {
    let mut sock = Socket::connect().ok()?;
    match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(windows))) => {
            windows.into_iter().find(|w| w.id == id).and_then(|w| {
                w.layout
                    .tile_pos_in_workspace_view
                    .map(|(x, y)| (x, y, w.is_floating))
            })
        }
        _ => None,
    }
}

fn send_action(action: Action) {
    if let Ok(mut sock) = Socket::connect() {
        let _ = sock.send(Request::Action(action));
    }
}

thread_local! {
    static DRAGGED_WINDOW: Cell<Option<u64>> = const { Cell::new(None) };
    static FOCUS_SHARED: RefCell<std::collections::HashSet<u64>> =
        RefCell::new(std::collections::HashSet::new());
}

#[derive(Debug, Clone)]
struct SnapRecord {
    origin_ws: Option<u64>,
    was_floating: bool,
    focus_mode: bool,
    width: i32,
    height: i32,
    x: Option<f64>,
    y: Option<f64>,
    col: Option<usize>,
}

impl SnapRecord {
    fn capture(w: &cyri_ipc::Window, focus_mode: bool) -> Self {
        SnapRecord {
            origin_ws: w.workspace_id,
            was_floating: w.is_floating,
            focus_mode,
            width: w.layout.window_size.0,
            height: w.layout.window_size.1,
            x: w.layout.tile_pos_in_workspace_view.map(|p| p.0),
            y: w.layout.tile_pos_in_workspace_view.map(|p| p.1),
            col: w.layout.pos_in_scrolling_layout.map(|p| p.0),
        }
    }

    fn to_json(&self) -> Value {
        serde_json::json!({
            "origin_ws": self.origin_ws,
            "was_floating": self.was_floating,
            "focus_mode": self.focus_mode,
            "width": self.width,
            "height": self.height,
            "x": self.x,
            "y": self.y,
            "col": self.col,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(SnapRecord {
            origin_ws: v.get("origin_ws").and_then(|x| x.as_u64()),
            was_floating: v.get("was_floating")?.as_bool()?,
            focus_mode: v
                .get("focus_mode")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            width: v.get("width").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
            height: v.get("height").and_then(|x| x.as_i64()).unwrap_or(0) as i32,
            x: v.get("x").and_then(|x| x.as_f64()),
            y: v.get("y").and_then(|x| x.as_f64()),
            col: v.get("col").and_then(|x| x.as_u64()).map(|c| c as usize),
        })
    }
}

fn snap_file() -> std::path::PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    std::path::PathBuf::from(dir).join("capsule-snap.json")
}

fn snap_load() -> HashMap<u64, SnapRecord> {
    let Ok(text) = std::fs::read_to_string(snap_file()) else {
        return HashMap::new();
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    obj.iter()
        .filter_map(|(k, v)| Some((k.parse::<u64>().ok()?, SnapRecord::from_json(v)?)))
        .collect()
}

fn snap_save(map: &HashMap<u64, SnapRecord>) {
    let obj: serde_json::Map<String, Value> = map
        .iter()
        .map(|(id, r)| (id.to_string(), r.to_json()))
        .collect();
    let path = snap_file();
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, Value::Object(obj).to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn snap_get(id: u64) -> Option<SnapRecord> {
    snap_load().remove(&id)
}

fn snap_is_focus_mode(id: u64) -> bool {
    snap_get(id).map(|r| r.focus_mode).unwrap_or(false)
}

fn snap_put(id: u64, rec: SnapRecord, overwrite: bool) {
    let mut map = snap_load();
    if overwrite || !map.contains_key(&id) {
        map.insert(id, rec);
        snap_save(&map);
    }
}

fn snap_put_focus_keep_origin(w: &cyri_ipc::Window) {
    let mut map = snap_load();
    match map.get_mut(&w.id) {
        Some(rec) => rec.focus_mode = true,
        None => {
            map.insert(w.id, SnapRecord::capture(w, true));
        }
    }
    snap_save(&map);
}

fn snap_take(id: u64) -> Option<SnapRecord> {
    let mut map = snap_load();
    let rec = map.remove(&id);
    if rec.is_some() {
        snap_save(&map);
    }
    rec
}

#[allow(dead_code)]
fn snap_take_split(id: u64) -> Option<SnapRecord> {
    let mut map = snap_load();
    if map.get(&id).map(|r| !r.focus_mode).unwrap_or(false) {
        let rec = map.remove(&id);
        snap_save(&map);
        rec
    } else {
        None
    }
}

fn snap_prune(live: &[u64]) {
    let mut map = snap_load();
    let before = map.len();
    map.retain(|id, _| live.contains(id));
    if map.len() != before {
        snap_save(&map);
    }
}

fn snap_focus_ids() -> Vec<u64> {
    snap_load()
        .into_iter()
        .filter(|(_, r)| r.focus_mode)
        .map(|(id, _)| id)
        .collect()
}

fn move_column_to(id: u64, index: usize) {
    send_action(Action::FocusWindow { id });
    send_action_checked(
        "move-column-to-index",
        Action::MoveColumnToIndex { index, focus: true },
    );
}

fn tile_pair_in_new_workspace(target: u64, dragged: u64) {
    if target == dragged {
        return;
    }
    let Ok(mut sock) = Socket::connect() else {
        return;
    };
    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(w))) => w,
        _ => return,
    };
    let workspaces = match sock.send(Request::Workspaces) {
        Ok(Ok(Response::Workspaces(w))) => w,
        _ => return,
    };

    let (Some(wt), Some(wd)) = (
        windows.iter().find(|w| w.id == target),
        windows.iter().find(|w| w.id == dragged),
    ) else {
        return;
    };

    if !wt.is_floating && !wd.is_floating && wt.workspace_id == wd.workspace_id {
        if let (Some((t_col, _)), Some((d_col, _))) = (
            wt.layout.pos_in_scrolling_layout,
            wd.layout.pos_in_scrolling_layout,
        ) {
            if t_col != d_col {
                snap_put_focus_keep_origin(wt);
                snap_put_focus_keep_origin(wd);
                move_column_to(dragged, t_col);
            }
            return;
        }
    }

    let is_tiled = |w: &cyri_ipc::Window| {
        snap_is_focus_mode(w.id)
            || (!w.is_floating
                && windows
                    .iter()
                    .any(|o| o.id != w.id && !o.is_floating && o.workspace_id == w.workspace_id))
    };
    let join = if is_tiled(wt) {
        Some((wt, wd))
    } else if is_tiled(wd) {
        Some((wd, wt))
    } else {
        None
    };
    if let Some((anchor, mover)) = join {
        let anchor_ws = anchor
            .workspace_id
            .and_then(|id| workspaces.iter().find(|ws| ws.id == id));
        if let Some(ws) = anchor_ws {
            snap_put_focus_keep_origin(anchor);
            snap_put_focus_keep_origin(mover);

            if mover.workspace_id != anchor.workspace_id {
                send_action_checked(
                    "focus-workspace",
                    Action::FocusWorkspace {
                        reference: WorkspaceReferenceArg::Index(ws.idx),
                        skip_animation: false,
                    },
                );
                if mover.is_floating {
                    send_action(Action::MoveWindowToTiling { id: Some(mover.id) });
                }
                move_window_to_ws(mover.id, ws.id, ws.idx);
            } else if mover.is_floating {
                send_action(Action::MoveWindowToTiling { id: Some(mover.id) });
            }
            if snap_is_focus_mode(anchor.id) {
                send_action_checked(
                    "set-window-width",
                    Action::SetWindowWidth {
                        id: Some(anchor.id),
                        change: SizeChange::SetProportion(50.0),
                    },
                );
            }
            send_action_checked(
                "set-window-width",
                Action::SetWindowWidth {
                    id: Some(mover.id),
                    change: SizeChange::SetProportion(50.0),
                },
            );
            if snap_is_focus_mode(anchor.id) {
                FOCUS_SHARED.with(|f| f.borrow_mut().insert(anchor.id));
            }
            send_action(Action::FocusWindow { id: mover.id });
            return;
        }
    }

    let Some(current) = workspaces.iter().find(|ws| ws.is_focused) else {
        eprintln!("[altdock] no focused workspace found for split");
        return;
    };
    let Some((new_ws, new_ws_idx)) = workspaces
        .iter()
        .find(|ws| ws.output == current.output && ws.idx == current.idx + 1)
        .map(|ws| (ws.id, ws.idx))
    else {
        eprintln!(
            "[altdock] no workspace after idx {} to split into",
            current.idx
        );
        return;
    };
    eprintln!(
        "[altdock] split {} + {} -> workspace id {} (idx {})",
        target, dragged, new_ws, new_ws_idx
    );

    snap_put(wt.id, SnapRecord::capture(wt, false), false);
    snap_put(wd.id, SnapRecord::capture(wd, false), false);

    send_action_checked(
        "focus-workspace",
        Action::FocusWorkspace {
            reference: WorkspaceReferenceArg::Index(new_ws_idx),
            skip_animation: false,
        },
    );

    for w in [wt, wd] {
        if w.is_floating {
            send_action(Action::MoveWindowToTiling { id: Some(w.id) });
        }
        move_window_to_ws(w.id, new_ws, new_ws_idx);
        send_action_checked(
            "set-window-width",
            Action::SetWindowWidth {
                id: Some(w.id),
                change: SizeChange::SetProportion(50.0),
            },
        );
    }
    send_action(Action::FocusWindow { id: target });
}

fn restore_split(id: u64) {
    let Ok(mut sock) = Socket::connect() else {
        return;
    };
    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(w))) => w,
        _ => return,
    };
    let workspaces = match sock.send(Request::Workspaces) {
        Ok(Ok(Response::Workspaces(w))) => w,
        _ => return,
    };

    let Some(current_ws) = windows
        .iter()
        .find(|w| w.id == id)
        .and_then(|w| w.workspace_id)
    else {
        return;
    };

    let mut focus_ws: Option<u64> = None;
    for w in windows
        .iter()
        .filter(|w| w.workspace_id == Some(current_ws))
    {
        let Some(origin_ws) = snap_get(w.id)
            .and_then(|r| r.origin_ws)
            .filter(|o| *o != current_ws)
        else {
            continue;
        };
        if !workspaces.iter().any(|ws| ws.id == origin_ws) {
            continue;
        }
        snap_take(w.id);
        FOCUS_SHARED.with(|f| f.borrow_mut().remove(&w.id));
        send_action(Action::MoveWindowToWorkspace {
            window_id: Some(w.id),
            reference: WorkspaceReferenceArg::Id(origin_ws),
            focus: false,
        });
        if w.id == id || focus_ws.is_none() {
            focus_ws = Some(origin_ws);
        }
    }
    if let Some(ws) = focus_ws {
        send_action(Action::FocusWorkspace {
            reference: WorkspaceReferenceArg::Id(ws),
            skip_animation: false,
        });
    }
}

fn send_action_checked(label: &str, action: Action) -> bool {
    let Ok(mut sock) = Socket::connect() else {
        eprintln!("[altdock] {label}: could not connect to cyri socket");
        return false;
    };
    match sock.send(Request::Action(action)) {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            eprintln!("[altdock] {label}: cyri rejected action: {e}");
            false
        }
        Err(e) => {
            eprintln!("[altdock] {label}: ipc error: {e}");
            false
        }
    }
}

fn move_window_to_ws(win_id: u64, ws_id: u64, ws_idx: u8) {
    let ok = send_action_checked(
        "move-window-to-workspace (index)",
        Action::MoveWindowToWorkspace {
            window_id: Some(win_id),
            reference: WorkspaceReferenceArg::Index(ws_idx),
            focus: false,
        },
    );
    if !ok {
        send_action_checked(
            "move-window-to-workspace (id)",
            Action::MoveWindowToWorkspace {
                window_id: Some(win_id),
                reference: WorkspaceReferenceArg::Id(ws_id),
                focus: false,
            },
        );
    }

    if let Ok(mut sock) = Socket::connect() {
        if let Ok(Ok(Response::Windows(ws))) = sock.send(Request::Windows) {
            let now = ws
                .iter()
                .find(|w| w.id == win_id)
                .and_then(|w| w.workspace_id);
            eprintln!(
                "[altdock] window {win_id} now on workspace {:?} (wanted {ws_id})",
                now
            );
        }
    }
}

thread_local! {
    // window id -> (timer id, generation, current y offset from resting position)
    static NUDGES: RefCell<HashMap<u64, (glib::SourceId, u64, f64)>> =
        RefCell::new(HashMap::new());
    static NUDGE_GEN: Cell<u64> = const { Cell::new(0) };
}

fn nudge_window(id: u64, offset_y: f64, on_done: impl Fn() + 'static) {
    // Stop any nudge still running for this window and continue from its current offset.
    let prev = NUDGES.with(|m| m.borrow_mut().remove(&id));
    let start_off = match prev {
        Some((source_id, _, off)) => {
            source_id.remove();
            off
        }
        None => {
            // MoveFloatingWindow SetFixed uses working-area-relative coordinates, but the
            // IPC position is in workspace-view coordinates. Use relative moves only.
            match get_window_position(id) {
                Some((_, _, true)) => 0.0,
                _ => {
                    on_done();
                    return;
                }
            }
        }
    };

    let generation = NUDGE_GEN.with(|g| {
        let next = g.get().wrapping_add(1);
        g.set(next);
        next
    });

    const OUT_STEPS: u32 = 12;
    const BACK_STEPS: u32 = 12;
    const TICK_US: u64 = 6_944;
    let step = Rc::new(Cell::new(0u32));

    let source_id = glib::timeout_add_local(Duration::from_micros(TICK_US), move || {
        // A newer nudge replaced this one.
        if NUDGES.with(|m| {
            m.borrow()
                .get(&id)
                .map_or(true, |(_, g, _)| *g != generation)
        }) {
            return glib::ControlFlow::Break;
        }

        let s = step.get();
        let total = OUT_STEPS + BACK_STEPS;
        if s >= total {
            NUDGES.with(|m| m.borrow_mut().remove(&id));
            on_done();
            return glib::ControlFlow::Break;
        }

        let cur_off = if s < OUT_STEPS {
            let progress = (s + 1) as f64 / OUT_STEPS as f64;
            let t = 1.0 - (1.0 - progress).powi(3);
            start_off + (offset_y - start_off) * t
        } else {
            let progress = (s - OUT_STEPS + 1) as f64 / BACK_STEPS as f64;
            let t = 1.0 - (1.0 - progress).powi(3);
            offset_y + (0.0 - offset_y) * t
        };

        let prev_off = NUDGES.with(|m| {
            let mut map = m.borrow_mut();
            let entry = map.get_mut(&id).unwrap();
            let prev_off = entry.2;
            entry.2 = cur_off;
            prev_off
        });

        send_action(Action::MoveFloatingWindow {
            id: Some(id),
            x: PositionChange::AdjustFixed(0.0),
            y: PositionChange::AdjustFixed(cur_off - prev_off),
        });

        step.set(s + 1);
        glib::ControlFlow::Continue
    });

    NUDGES.with(|m| {
        if let Some((old, _, _)) = m
            .borrow_mut()
            .insert(id, (source_id, generation, start_off))
        {
            old.remove();
        }
    });
}

fn focus_window_animated(id: u64) {
    focus_window_animated_from(get_focused_window_id(), id);
}

fn focus_window_animated_from(orig: Option<u64>, id: u64) {
    if desktop_needs_show() {
        signal_capsule();
        focus_window(id);
        return;
    }

    let Some(orig_id) = orig else {
        focus_window(id);
        return;
    };

    if orig_id == id {
        focus_window(id);
        return;
    }

    nudge_window(orig_id, 300.0, || {});
    nudge_window(id, -300.0, move || {
        focus_window(id);
    });
}

pub fn spawn_cyri_watcher() -> std::sync::mpsc::Receiver<Vec<CyriWindow>> {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<CyriWindow>>();

    std::thread::spawn(move || {
        let mut windows = get_cyri_windows_map();
        if tx.send(windows_sorted(&windows)).is_err() {
            return;
        }

        loop {
            let child = Command::new("cyri")
                .args(["msg", "-j", "event-stream"])
                .stdout(Stdio::piped())
                .spawn();

            let Ok(mut child) = child else {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };
            let Some(stdout) = child.stdout.take() else {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };

            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };

                let mut changed = false;

                if let Some(obj) = val.get("WindowsChanged") {
                    if let Some(arr) = obj.get("windows").and_then(|w| w.as_array()) {
                        windows.clear();
                        for w in arr {
                            if let Some(win) = parse_window(w) {
                                windows.insert(win.id, win);
                            }
                        }
                        changed = true;
                    }
                } else if let Some(obj) = val.get("WindowOpenedOrChanged") {
                    if let Some(w) = obj.get("window") {
                        if let Some(win) = parse_window(w) {
                            if win.is_focused {
                                for (other_id, other) in windows.iter_mut() {
                                    if *other_id != win.id {
                                        other.is_focused = false;
                                    }
                                }
                            }
                            windows.insert(win.id, win);
                            changed = true;
                        }
                    }
                } else if let Some(obj) = val.get("WindowClosed") {
                    if let Some(id) = obj.get("id").and_then(|v| v.as_u64()) {
                        windows.remove(&id);
                        changed = true;
                    }
                } else if let Some(obj) = val.get("WindowLayoutsChanged") {
                    if let Some(changes) = obj.get("changes").and_then(|c| c.as_array()) {
                        for ch in changes {
                            let Some(pair) = ch.as_array() else { continue };
                            let (Some(id), Some(layout)) =
                                (pair.first().and_then(|v| v.as_u64()), pair.get(1))
                            else {
                                continue;
                            };
                            if let Some(w) = windows.get_mut(&id) {
                                let (col, tile) = parse_scroll_pos(layout);
                                if w.col != col || w.tile != tile {
                                    w.col = col;
                                    w.tile = tile;
                                    changed = true;
                                }
                            }
                        }
                    }
                } else if let Some(obj) = val.get("WindowFocusChanged") {
                    let focused_id = obj.get("id").and_then(|v| v.as_u64());
                    for (id, w) in windows.iter_mut() {
                        w.is_focused = Some(*id) == focused_id;
                    }
                    changed = true;
                }

                if changed && tx.send(windows_sorted(&windows)).is_err() {
                    return;
                }
            }

            let _ = child.kill();
            windows = get_cyri_windows_map();
            if tx.send(windows_sorted(&windows)).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });

    rx
}

const FALLBACK_ICON: &str = "image-missing";
const DOCK_ICON_SIZE: i32 = 62;

thread_local! {
    static APP_ICON_CACHE: RefCell<HashMap<String, Option<gio::Icon>>> =
        RefCell::new(HashMap::new());
    static DESKTOP_INFO_CACHE: RefCell<HashMap<String, Option<gio::DesktopAppInfo>>> =
        RefCell::new(HashMap::new());
    static TRAY_THEME_PATHS: RefCell<std::collections::HashSet<String>> =
        RefCell::new(std::collections::HashSet::new());
}

fn default_icon_theme() -> Option<gtk4::IconTheme> {
    gdk::Display::default().map(|d| gtk4::IconTheme::for_display(&d))
}

fn fallback_icon() -> gio::Icon {
    gio::ThemedIcon::new(FALLBACK_ICON).upcast()
}

fn app_id_candidates(app_id: &str) -> Vec<String> {
    let last = app_id.rsplit('.').next().unwrap_or(app_id);
    let mut out: Vec<String> = Vec::new();
    for c in [
        app_id.to_string(),
        app_id.to_lowercase(),
        last.to_string(),
        last.to_lowercase(),
    ] {
        if !c.is_empty() && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

// g_app_info_get_executable/name can return NULL for broken .desktop entries, and the
// gtk-rs wrappers dereference the pointer without a null check. Check first.
fn app_info_executable_name(info: &gio::DesktopAppInfo) -> Option<String> {
    use gtk4::glib::translate::ToGlibPtr;
    unsafe {
        let ptr = gio::ffi::g_app_info_get_executable(
            info.upcast_ref::<gio::AppInfo>().to_glib_none().0,
        );
        if ptr.is_null() {
            return None;
        }
        let path = std::ffi::CStr::from_ptr(ptr).to_string_lossy();
        std::path::Path::new(path.as_ref())
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    }
}

fn app_info_name(info: &gio::DesktopAppInfo) -> String {
    use gtk4::glib::translate::ToGlibPtr;
    unsafe {
        let ptr = gio::ffi::g_app_info_get_name(
            info.upcast_ref::<gio::AppInfo>().to_glib_none().0,
        );
        if ptr.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}

fn find_desktop_info(app_id: &str) -> Option<gio::DesktopAppInfo> {
    if app_id.is_empty() {
        return None;
    }
    if let Some(hit) = DESKTOP_INFO_CACHE.with(|c| c.borrow().get(app_id).cloned()) {
        return hit;
    }

    let found = (|| {
        let cands = app_id_candidates(app_id);
        for c in &cands {
            if let Some(info) = gio::DesktopAppInfo::new(&format!("{c}.desktop")) {
                return Some(info);
            }
        }

        let lower = app_id.to_lowercase();
        let suffix = format!(".{lower}");
        let mut by_id: Option<gio::DesktopAppInfo> = None;
        let mut by_exec: Option<gio::DesktopAppInfo> = None;
        let mut by_name: Option<gio::DesktopAppInfo> = None;

        for app in gio::AppInfo::all() {
            let Some(d) = app.downcast_ref::<gio::DesktopAppInfo>() else {
                continue;
            };

            if let Some(wm) = d.string("StartupWMClass") {
                if wm.eq_ignore_ascii_case(app_id) {
                    return Some(d.clone());
                }
            }

            if by_id.is_none() {
                if let Some(id) = app.id() {
                    let id = id.to_lowercase();
                    let id = id.trim_end_matches(".desktop");
                    if id == lower || id.ends_with(&suffix) {
                        by_id = Some(d.clone());
                    }
                }
            }
            if by_exec.is_none() {
                if app_info_executable_name(d)
                    .map(|n| n.eq_ignore_ascii_case(app_id))
                    .unwrap_or(false)
                {
                    by_exec = Some(d.clone());
                }
            }
            if by_name.is_none() && app_info_name(d).to_lowercase() == lower {
                by_name = Some(d.clone());
            }
        }

        by_id.or(by_exec).or(by_name)
    })();

    DESKTOP_INFO_CACHE.with(|c| c.borrow_mut().insert(app_id.to_string(), found.clone()));
    found
}

fn usable_icon(theme: &gtk4::IconTheme, icon: gio::Icon) -> Option<gio::Icon> {
    if let Some(t) = icon.downcast_ref::<gio::ThemedIcon>() {
        return t
            .names()
            .iter()
            .find(|n| theme.has_icon(n.as_str()))
            .map(|n| gio::ThemedIcon::new(n.as_str()).upcast());
    }
    if let Some(f) = icon.downcast_ref::<gio::FileIcon>() {
        return f
            .file()
            .path()
            .filter(|p| p.is_file())
            .map(|_| icon.clone());
    }
    Some(icon)
}

fn lookup_app_icon(app_id: &str) -> Option<gio::Icon> {
    if app_id.is_empty() {
        return None;
    }
    if let Some(hit) = APP_ICON_CACHE.with(|c| c.borrow().get(app_id).cloned()) {
        return hit;
    }
    let theme = default_icon_theme()?;

    let resolved = find_desktop_info(app_id)
        .and_then(|info| info.icon())
        .and_then(|icon| usable_icon(&theme, icon))
        .or_else(|| {
            app_id_candidates(app_id)
                .into_iter()
                .find(|c| theme.has_icon(c))
                .map(|c| gio::ThemedIcon::new(&c).upcast())
        });

    APP_ICON_CACHE.with(|c| c.borrow_mut().insert(app_id.to_string(), resolved.clone()));
    resolved
}

fn resolve_app_icon(app_id: &str) -> gio::Icon {
    lookup_app_icon(app_id).unwrap_or_else(fallback_icon)
}

fn desktop_for_app_id(app_id: &str) -> Option<std::path::PathBuf> {
    find_desktop_info(app_id).and_then(|info| info.filename())
}

#[derive(Clone)]
struct TrayItemData {
    item: StatusNotifierItem,
    menu: Option<TrayMenu>,
}

enum TrayCommand {
    Activate(ActivateRequest),
    AboutToShow {
        address: String,
        menu_path: String,
        id: i32,
    },
}

type TrayCmdSender = tokio::sync::mpsc::UnboundedSender<TrayCommand>;

fn send_tray_snapshot(
    tx: &std::sync::mpsc::Sender<HashMap<String, TrayItemData>>,
    client: &TrayClient,
) {
    let items = client.items();
    let snapshot: HashMap<String, TrayItemData> = {
        let guard = match items.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .iter()
            .map(|(address, (item, menu))| {
                (
                    address.clone(),
                    TrayItemData {
                        item: item.clone(),
                        menu: menu.clone(),
                    },
                )
            })
            .collect()
    };
    let _ = tx.send(snapshot);
}

fn spawn_tray_watcher() -> (
    std::sync::mpsc::Receiver<HashMap<String, TrayItemData>>,
    TrayCmdSender,
) {
    let (tx, rx) = std::sync::mpsc::channel::<HashMap<String, TrayItemData>>();
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<TrayCommand>();

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("[altdock] failed to start tray runtime: {e}");
                return;
            }
        };

        rt.block_on(async move {
            let client = match TrayClient::new().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[altdock] failed to start tray client: {e}");
                    return;
                }
            };

            let mut events = client.subscribe();
            send_tray_snapshot(&tx, &client);

            loop {
                tokio::select! {
                    ev = events.recv() => {
                        match ev {
                            Ok(_event) => send_tray_snapshot(&tx, &client),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                send_tray_snapshot(&tx, &client);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(TrayCommand::Activate(req)) => {
                                if let Err(e) = client.activate(req).await {
                                    eprintln!("[altdock] tray activate failed: {e}");
                                }
                            }
                            Some(TrayCommand::AboutToShow { address, menu_path, id }) => {
                                let _ = client.about_to_show_menuitem(address, menu_path, id).await;
                            }
                            None => break,
                        }
                    }
                }
            }
        });
    });

    (rx, cmd_tx)
}

fn tray_icon_image(item: &StatusNotifierItem) -> Image {
    let name = item.icon_name.clone().filter(|n| !n.is_empty());

    let icon: gio::Icon = (|| {
        let theme = default_icon_theme()?;

        if let Some(path) = item.icon_theme_path.as_deref().filter(|p| !p.is_empty()) {
            let new_path = TRAY_THEME_PATHS.with(|s| s.borrow_mut().insert(path.to_string()));
            if new_path {
                theme.add_search_path(path);
            }
        }

        if let Some(n) = &name {
            if n.starts_with('/') {
                if std::path::Path::new(n).is_file() {
                    return Some(gio::FileIcon::new(&gio::File::for_path(n)).upcast());
                }
            } else if theme.has_icon(n) {
                return Some(gio::ThemedIcon::new(n).upcast());
            }
        }

        lookup_app_icon(&item.id).or_else(|| {
            name.as_deref()
                .and_then(|n| n.strip_suffix("-symbolic").or(Some(n)))
                .and_then(lookup_app_icon)
        })
    })()
    .unwrap_or_else(|| gio::ThemedIcon::new("image-missing").upcast());

    let image = Image::from_gicon(&icon);
    image.set_pixel_size(32);
    image
}

fn tray_item_tooltip(item: &StatusNotifierItem) -> String {
    item.title
        .clone()
        .filter(|t| !t.is_empty())
        .or_else(|| item.tool_tip.as_ref().map(|t| t.title.clone()))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| item.id.clone())
}

struct TrayMenuLayer {
    container: GtkBox,
    open_address: RefCell<Option<String>>,
    popover: RefCell<Option<GtkBox>>,
    anchor: RefCell<Option<Button>>,
}

impl TrayMenuLayer {
    fn new() -> Rc<Self> {
        let container = GtkBox::new(gtk4::Orientation::Horizontal, 0);
        container.add_css_class("trayMenuLayer");
        Rc::new(Self {
            container,
            open_address: RefCell::new(None),
            popover: RefCell::new(None),
            anchor: RefCell::new(None),
        })
    }

    fn close(&self) {
        while let Some(child) = self.container.first_child() {
            self.container.remove(&child);
        }
        *self.open_address.borrow_mut() = None;
        if let Some(anchor) = self.anchor.borrow_mut().take() {
            anchor.set_visible(true);
        }
        let popover = self.popover.borrow_mut().take();
        if let Some(pop) = popover {
            if let Some(parent) = pop.parent().and_then(|p| p.downcast::<GtkBox>().ok()) {
                parent.remove(&pop);
            }
        }
    }

    fn close_and_resize(&self) {
        self.close();
    }

    fn is_open_for(&self, address: &str) -> bool {
        self.open_address.borrow().as_deref() == Some(address)
    }
}

fn build_menu_box(
    items: &[TrayMenuItem],
    address: &str,
    menu_path: &str,
    cmd_tx: &TrayCmdSender,
    layer: &Rc<TrayMenuLayer>,
    stack: &gtk4::Stack,
    page_name: &str,
) -> GtkBox {
    let menu_box = GtkBox::new(gtk4::Orientation::Vertical, 0);

    for item in items {
        if !item.visible {
            continue;
        }

        if matches!(item.menu_type, TrayMenuType::Separator) {
            let sep = Separator::new(gtk4::Orientation::Horizontal);
            sep.add_css_class("trayMenuSeparator");
            sep.set_margin_start(10);
            sep.set_margin_end(10);
            menu_box.append(&sep);
            continue;
        }

        let raw_label = item.label.clone().unwrap_or_default();
        let mut label_text = String::with_capacity(raw_label.len());
        let mut chars = raw_label.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '_' {
                if chars.peek() == Some(&'_') {
                    chars.next();
                    label_text.push('_');
                }
            } else {
                label_text.push(c);
            }
        }
        let has_submenu = !item.submenu.is_empty();
        let clean_label = label_text.clone();
        let is_toggleable = !matches!(
            item.toggle_type,
            system_tray::menu::ToggleType::CannotBeToggled
        );
        if has_submenu || !is_toggleable {
        } else if item.toggle_state == TrayToggleState::On {
            label_text = format!("• {label_text}");
        } else {
            label_text = format!("{label_text}");
        }

        let label = gtk4::Label::builder()
            .label(&label_text)
            .xalign(0.0)
            .hexpand(true)
            .build();
        let row = Button::builder().css_classes(["trayMenuItem"]).build();
        if has_submenu {
            let content = GtkBox::new(gtk4::Orientation::Horizontal, 12);
            content.append(&label);
            let arrow = gtk4::Label::builder().label("›").xalign(1.0).build();
            content.append(&arrow);
            row.set_child(Some(&content));
        } else {
            row.set_child(Some(&label));
        }
        row.set_sensitive(item.enabled);

        if !item.submenu.is_empty() {
            let submenu_items = item.submenu.clone();
            let address = address.to_string();
            let menu_path = menu_path.to_string();
            let cmd_tx = cmd_tx.clone();
            let layer = layer.clone();
            let item_id = item.id;
            let stack_weak = stack.downgrade();
            let parent_page = page_name.to_string();
            let sub_title = clean_label.clone();

            row.connect_clicked(move |_| {
                let Some(stack) = stack_weak.upgrade() else {
                    return;
                };
                let _ = cmd_tx.send(TrayCommand::AboutToShow {
                    address: address.clone(),
                    menu_path: menu_path.clone(),
                    id: item_id,
                });

                let sub_page_name = format!("{parent_page}/{item_id}");
                if stack.child_by_name(&sub_page_name).is_none() {
                    let sub_page = build_menu_box(
                        &submenu_items,
                        &address,
                        &menu_path,
                        &cmd_tx,
                        &layer,
                        &stack,
                        &sub_page_name,
                    );

                    let back_content = GtkBox::new(gtk4::Orientation::Horizontal, 8);
                    back_content.append(&gtk4::Label::new(Some("‹")));
                    back_content.append(
                        &gtk4::Label::builder()
                            .use_markup(true)
                            .label(format!("<b>{}</b>", glib::markup_escape_text(&sub_title)))
                            .xalign(0.0)
                            .hexpand(true)
                            .ellipsize(gtk4::pango::EllipsizeMode::End)
                            .build(),
                    );
                    let back_btn = Button::builder()
                        .css_classes(["trayMenuItem", "trayMenuBack"])
                        .child(&back_content)
                        .build();
                    {
                        let stack_weak = stack.downgrade();
                        let parent_page = parent_page.clone();
                        let sub_page_name = sub_page_name.clone();
                        back_btn.connect_clicked(move |_| {
                            let Some(stack) = stack_weak.upgrade() else {
                                return;
                            };
                            stack.set_visible_child_full(
                                &parent_page,
                                gtk4::StackTransitionType::SlideRight,
                            );
                            let stack_weak = stack.downgrade();
                            let sub_page_name = sub_page_name.clone();
                            glib::timeout_add_local_once(Duration::from_millis(300), move || {
                                if let Some(stack) = stack_weak.upgrade() {
                                    if stack.visible_child_name().as_deref()
                                        != Some(sub_page_name.as_str())
                                    {
                                        if let Some(page) = stack.child_by_name(&sub_page_name) {
                                            stack.remove(&page);
                                        }
                                    }
                                }
                            });
                        });
                    }
                    let back_sep = Separator::new(gtk4::Orientation::Horizontal);
                    back_sep.add_css_class("trayMenuSeparator");
                    back_sep.set_margin_start(10);
                    back_sep.set_margin_end(10);
                    sub_page.prepend(&back_sep);
                    sub_page.prepend(&back_btn);

                    stack.add_named(&sub_page, Some(&sub_page_name));
                }
                stack.set_visible_child_full(&sub_page_name, gtk4::StackTransitionType::SlideLeft);
            });
        } else {
            let address = address.to_string();
            let menu_path = menu_path.to_string();
            let cmd_tx = cmd_tx.clone();
            let layer = layer.clone();
            let item_id = item.id;

            row.connect_clicked(move |_| {
                let _ = cmd_tx.send(TrayCommand::Activate(ActivateRequest::MenuItem {
                    address: address.clone(),
                    menu_path: menu_path.clone(),
                    submenu_id: item_id,
                }));
                layer.close_and_resize();
            });
        }

        menu_box.append(&row);
    }

    menu_box
}

fn show_tray_menu(
    anchor: &Button,
    layer: &Rc<TrayMenuLayer>,
    address: &str,
    menu: &TrayMenu,
    menu_path: &str,
    cmd_tx: &TrayCmdSender,
) {
    close_dock_menu();

    if layer.is_open_for(address) {
        layer.close();
        return;
    }

    layer.close();

    let _ = cmd_tx.send(TrayCommand::AboutToShow {
        address: address.to_string(),
        menu_path: menu_path.to_string(),
        id: 0,
    });

    let popover = GtkBox::builder().css_classes(["trayMenuPopover"]).build();

    let stack = gtk4::Stack::builder()
        .transition_type(gtk4::StackTransitionType::SlideLeftRight)
        .transition_duration(200)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .interpolate_size(true)
        .build();
    let root_page = build_menu_box(
        &menu.submenus,
        address,
        menu_path,
        cmd_tx,
        layer,
        &stack,
        "root",
    );

    let title = anchor
        .tooltip_text()
        .map(|t| t.to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| address.to_string());
    let title_label = gtk4::Label::builder()
        .use_markup(true)
        .label(format!("<b>{}</b>", glib::markup_escape_text(&title)))
        .xalign(0.0)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .css_classes(["trayMenuTitle"])
        .build();
    title_label.set_margin_start(10);
    title_label.set_margin_end(10);
    title_label.set_margin_top(6);
    title_label.set_margin_bottom(6);
    let title_sep = Separator::new(gtk4::Orientation::Horizontal);
    title_sep.add_css_class("trayMenuSeparator");
    title_sep.set_margin_start(10);
    title_sep.set_margin_end(10);
    root_page.prepend(&title_sep);
    root_page.prepend(&title_label);

    stack.add_named(&root_page, Some("root"));
    stack.set_visible_child_name("root");

    let menu_box = GtkBox::new(gtk4::Orientation::Vertical, 0);
    menu_box.set_halign(gtk4::Align::End);
    menu_box.set_hexpand(true);
    menu_box.add_css_class("trayMenuBox");
    menu_box.append(&stack);

    let close_gesture = GestureClick::new();
    close_gesture.set_button(gdk::BUTTON_SECONDARY);
    close_gesture.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let layer = layer.clone();
        close_gesture.connect_released(move |_, _, _, _| {
            let layer = layer.clone();
            glib::idle_add_local_once(move || layer.close_and_resize());
        });
    }
    menu_box.add_controller(close_gesture);

    popover.append(&menu_box);
    popover.set_valign(gtk4::Align::Start);
    popover.set_visible(true);
    match anchor.parent().and_then(|p| p.downcast::<GtkBox>().ok()) {
        Some(tray_box) => tray_box.insert_child_after(&popover, Some(anchor)),
        None => layer.container.append(&popover),
    }
    anchor.set_visible(false);
    *layer.anchor.borrow_mut() = Some(anchor.clone());
    *layer.popover.borrow_mut() = Some(popover);
    *layer.open_address.borrow_mut() = Some(address.to_string());
}

fn make_tray_button(
    address: String,
    layer: &Rc<TrayMenuLayer>,
    data_cell: Rc<RefCell<TrayItemData>>,
    cmd_tx: TrayCmdSender,
) -> Button {
    let (icon, tooltip) = {
        let data = data_cell.borrow();
        (tray_icon_image(&data.item), tray_item_tooltip(&data.item))
    };

    let btn = Button::builder()
        .child(&icon)
        .css_classes(["trayBtn"])
        .tooltip_text(&tooltip)
        .vexpand(true)
        .valign(gtk4::Align::Start)
        .height_request(80)
        .build();

    let click_gesture = GestureClick::new();
    click_gesture.set_button(0);

    let addr = address.clone();
    let btn_weak = btn.downgrade();
    let layer = layer.clone();

    click_gesture.connect_released(move |gesture, _n_press, x, y| {
        let Some(btn) = btn_weak.upgrade() else {
            return;
        };
        let button = gesture.current_button();

        let (item_is_menu, menu_path, menu) = {
            let data = data_cell.borrow();
            (
                data.item.item_is_menu,
                data.item.menu.clone().unwrap_or_default(),
                data.menu.clone(),
            )
        };

        match button {
            gdk::BUTTON_SECONDARY => {
                if let Some(menu) = &menu {
                    show_tray_menu(&btn, &layer, &addr, menu, &menu_path, &cmd_tx);
                }
            }
            gdk::BUTTON_MIDDLE => {
                let _ = cmd_tx.send(TrayCommand::Activate(ActivateRequest::Secondary {
                    address: addr.clone(),
                    x: x as i32,
                    y: y as i32,
                }));
            }
            _ => {
                if item_is_menu {
                    if let Some(menu) = &menu {
                        show_tray_menu(&btn, &layer, &addr, menu, &menu_path, &cmd_tx);
                        return;
                    }
                }
                let _ = cmd_tx.send(TrayCommand::Activate(ActivateRequest::Default {
                    address: addr.clone(),
                    x: x as i32,
                    y: y as i32,
                }));
            }
        }
    });

    btn.add_controller(click_gesture);
    btn
}

#[derive(Default)]
struct TrayState {
    addresses: Vec<String>,
    buttons: HashMap<String, Button>,
    data: HashMap<String, Rc<RefCell<TrayItemData>>>,
}

fn update_traybox(
    tray_box: &GtkBox,
    state: &Rc<RefCell<TrayState>>,
    items: &HashMap<String, TrayItemData>,
    cmd_tx: &TrayCmdSender,
    layer: &Rc<TrayMenuLayer>,
) {
    let mut state = state.borrow_mut();

    let mut incoming: Vec<String> = items.keys().cloned().collect();
    incoming.sort();

    if incoming == state.addresses {
        for (address, data) in items {
            if let Some(btn) = state.buttons.get(address) {
                btn.set_child(Some(&tray_icon_image(&data.item)));
                btn.set_tooltip_text(Some(&tray_item_tooltip(&data.item)));
            }
            if let Some(cell) = state.data.get(address) {
                *cell.borrow_mut() = data.clone();
            }
        }
        return;
    }

    layer.close();

    while let Some(child) = tray_box.first_child() {
        tray_box.remove(&child);
    }
    state.buttons.clear();
    state.data.clear();

    for address in &incoming {
        let data = items[address].clone();
        let data_cell = Rc::new(RefCell::new(data));
        let btn = make_tray_button(address.clone(), layer, data_cell.clone(), cmd_tx.clone());
        tray_box.append(&btn);
        state.buttons.insert(address.clone(), btn);
        state.data.insert(address.clone(), data_cell);
    }
    state.addresses = incoming;
}

thread_local! {
    static OPEN_DOCK_MENU: RefCell<Option<(u64, GtkBox, Button)>> = const { RefCell::new(None) };
}

thread_local! {
    static DOCK_WINDOW: RefCell<Option<ApplicationWindow>> = const { RefCell::new(None) };
}

fn close_dock_menu_and_resize() {
    close_dock_menu();
}

fn close_dock_menu() {
    let taken = OPEN_DOCK_MENU.with(|m| m.borrow_mut().take());
    if let Some((_, slot, anchor)) = taken {
        while let Some(child) = slot.first_child() {
            slot.remove(&child);
        }
        anchor.set_visible(true);
    }
}

fn cyri_window_pid(id: u64) -> Option<i32> {
    let mut sock = Socket::connect().ok()?;
    match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(ws))) => ws.into_iter().find(|w| w.id == id).and_then(|w| w.pid),
        _ => None,
    }
}

fn force_quit_window(id: u64) {
    let Ok(mut sock) = Socket::connect() else {
        eprintln!("[altdock] force quit: cannot connect to cyri");
        return;
    };
    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(ws))) => ws,
        _ => {
            eprintln!("[altdock] force quit: could not list windows");
            return;
        }
    };
    let Some(pid) = windows.iter().find(|w| w.id == id).and_then(|w| w.pid) else {
        eprintln!("[altdock] force quit: no pid for window {id}");
        return;
    };

    let shared = windows.iter().any(|w| w.id != id && w.pid == Some(pid));

    if shared {
        eprintln!(
            "[altdock] force quit: pid {pid} also owns other windows, closing only window {id}"
        );
        send_action(Action::CloseWindow { id: Some(id) });
        return;
    }

    if let Err(e) = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .spawn()
    {
        eprintln!("[altdock] force quit: failed to kill {pid}: {e}");
    }
}

fn desktop_dir() -> Option<std::path::PathBuf> {
    glib::user_special_dir(glib::UserDirectory::Desktop)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join("Desktop")))
}

fn exec_line_for_pid(pid: i32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).to_string())
        .collect();
    if args.is_empty() {
        return None;
    }
    let quoted: Vec<String> = args
        .iter()
        .map(|a| {
            let a = a.replace('%', "%%");
            if a.chars()
                .any(|c| c.is_whitespace() || "\"'\\$`<>~|&;*?#()".contains(c))
            {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                a
            }
        })
        .collect();
    Some(quoted.join(" "))
}

fn add_to_desktop(id: u64, app_id: &str, title: &str) {
    use std::os::unix::fs::PermissionsExt;

    let Some(dir) = desktop_dir() else {
        eprintln!("[altdock] add to desktop: could not find Desktop directory");
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!(
            "[altdock] add to desktop: cannot create {}: {e}",
            dir.display()
        );
        return;
    }

    let file_name = if app_id.is_empty() {
        format!("window-{id}.desktop")
    } else {
        format!("{app_id}.desktop")
    };
    let dest = dir.join(file_name);

    let result: std::io::Result<()> = if let Some(src) = desktop_for_app_id(app_id) {
        std::fs::copy(&src, &dest).map(|_| ())
    } else {
        let Some(exec) = cyri_window_pid(id).and_then(exec_line_for_pid) else {
            eprintln!("[altdock] add to desktop: no .desktop file or command line for {app_id}");
            return;
        };
        let name = if title.is_empty() { app_id } else { title };
        let icon = gio::prelude::IconExt::to_string(&resolve_app_icon(app_id))
            .map(|s| s.to_string())
            .unwrap_or_else(|| FALLBACK_ICON.to_string());
        let content = format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nIcon={icon}\nTerminal=false\n"
        );
        std::fs::write(&dest, content)
    };

    match result {
        Ok(()) => {
            let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
        }
        Err(e) => eprintln!("[altdock] add to desktop failed: {e}"),
    }
}

fn is_window_tiled(id: u64) -> bool {
    let Ok(mut sock) = Socket::connect() else {
        return false;
    };
    let Ok(Ok(Response::Windows(windows))) = sock.send(Request::Windows) else {
        return false;
    };
    let Some(me) = windows.iter().find(|w| w.id == id) else {
        return false;
    };
    if snap_is_focus_mode(id) {
        return true;
    }
    if me.is_floating {
        return false;
    }
    let has_sibling = windows
        .iter()
        .any(|o| o.id != id && !o.is_floating && o.workspace_id == me.workspace_id);
    has_sibling || TILED_MARK.with(|m| m.borrow().contains(&id))
}

fn snap_to_focus_mode(id: u64) {
    let Ok(mut sock) = Socket::connect() else {
        return;
    };
    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(w))) => w,
        _ => return,
    };
    let Some(win) = windows.iter().find(|w| w.id == id) else {
        return;
    };

    snap_put(id, SnapRecord::capture(win, true), true);
    if win.is_floating {
        send_action(Action::MoveWindowToTiling { id: Some(id) });
    }
    send_action_checked(
        "set-window-width",
        Action::SetWindowWidth {
            id: Some(id),
            change: SizeChange::SetProportion(100.0),
        },
    );
    send_action(Action::FocusWindow { id });
}

fn focus_width_is_full(id: u64) -> Option<bool> {
    if snap_get(id).is_none() {
        return None;
    }
    let mut sock = Socket::connect().ok()?;
    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(w))) => w,
        _ => return None,
    };
    let workspaces = match sock.send(Request::Workspaces) {
        Ok(Ok(Response::Workspaces(w))) => w,
        _ => return None,
    };
    let outputs = match sock.send(Request::Outputs) {
        Ok(Ok(Response::Outputs(o))) => o,
        _ => return None,
    };
    let win = windows.iter().find(|w| w.id == id)?;
    if win.is_floating {
        return None;
    }
    let ws = workspaces
        .iter()
        .find(|ws| Some(ws.id) == win.workspace_id)?;
    let out_w = outputs.get(ws.output.as_ref()?)?.logical.as_ref()?.width as f64;
    if out_w <= 0.0 {
        return None;
    }
    let ratio = win.layout.window_size.0 as f64 / out_w;
    Some(ratio >= 0.75)
}

fn snap_focus_set_width(id: u64, proportion: f64) {
    if proportion < 100.0 {
        FOCUS_SHARED.with(|f| f.borrow_mut().remove(&id));
    }
    send_action_checked(
        "set-window-width",
        Action::SetWindowWidth {
            id: Some(id),
            change: SizeChange::SetProportion(proportion),
        },
    );
    send_action(Action::FocusWindow { id });
}

fn is_alone_on_workspace_live(id: u64) -> bool {
    let Ok(mut sock) = Socket::connect() else {
        return false;
    };
    let Ok(Ok(Response::Windows(windows))) = sock.send(Request::Windows) else {
        return false;
    };
    let Some(me) = windows.iter().find(|w| w.id == id) else {
        return false;
    };
    !me.is_floating
        && !windows
            .iter()
            .any(|o| o.id != id && !o.is_floating && o.workspace_id == me.workspace_id)
}

fn restore_focus_widths(windows: &[CyriWindow]) {
    let shared: Vec<u64> = FOCUS_SHARED.with(|f| f.borrow().iter().copied().collect());
    for id in shared {
        if !snap_is_focus_mode(id) {
            FOCUS_SHARED.with(|f| f.borrow_mut().remove(&id));
            continue;
        }
        let Some(w) = windows.iter().find(|w| w.id == id) else {
            continue;
        };
        let alone = !w.is_floating
            && !windows
                .iter()
                .any(|o| o.id != id && !o.is_floating && o.workspace_id == w.workspace_id);
        if alone && is_alone_on_workspace_live(id) {
            send_action_checked(
                "set-window-width",
                Action::SetWindowWidth {
                    id: Some(id),
                    change: SizeChange::SetProportion(100.0),
                },
            );
            FOCUS_SHARED.with(|f| f.borrow_mut().remove(&id));
        }
    }
}

fn restore_snapped(id: u64, rec: &SnapRecord) {
    if rec.was_floating {
        send_action_checked(
            "move-window-to-floating",
            Action::MoveWindowToFloating { id: Some(id) },
        );
        std::thread::sleep(Duration::from_millis(50));
        if rec.width > 0 {
            send_action_checked(
                "set-window-width",
                Action::SetWindowWidth {
                    id: Some(id),
                    change: SizeChange::SetFixed(rec.width),
                },
            );
        }
        if rec.height > 0 {
            send_action_checked(
                "set-window-height",
                Action::SetWindowHeight {
                    id: Some(id),
                    change: SizeChange::SetFixed(rec.height),
                },
            );
        }
        if let (Some(x), Some(y)) = (rec.x, rec.y) {
            // rec.x/rec.y are in workspace-view coordinates. SetFixed expects working-area
            // coordinates, so compute the delta from the current position instead.
            if let Some((cx, cy, true)) = get_window_position(id) {
                send_action_checked(
                    "move-floating-window",
                    Action::MoveFloatingWindow {
                        id: Some(id),
                        x: PositionChange::AdjustFixed(x - cx),
                        y: PositionChange::AdjustFixed(y - cy),
                    },
                );
            }
        }
    } else {
        if rec.width > 0 {
            send_action_checked(
                "set-window-width",
                Action::SetWindowWidth {
                    id: Some(id),
                    change: SizeChange::SetFixed(rec.width),
                },
            );
        }
        if let Some(col) = rec.col {
            send_action(Action::FocusWindow { id });
            send_action_checked(
                "move-column-to-index",
                Action::MoveColumnToIndex {
                    index: col,
                    focus: true,
                },
            );
        }
    }
    send_action(Action::FocusWindow { id });
}

fn remove_from_tiling(id: u64) {
    if let Some(rec) = snap_take(id) {
        FOCUS_SHARED.with(|f| f.borrow_mut().remove(&id));
        restore_snapped(id, &rec);
        return;
    }
    send_action_checked(
        "move-window-to-floating",
        Action::MoveWindowToFloating { id: Some(id) },
    );
    send_action(Action::FocusWindow { id });
}

fn cli_snapped_windows() -> Option<Vec<(cyri_ipc::Window, &'static str)>> {
    let mut sock = Socket::connect().ok()?;
    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(w))) => w,
        _ => return None,
    };
    let live: Vec<u64> = windows.iter().map(|w| w.id).collect();
    snap_prune(&live);
    let records = snap_load();

    let mut out = Vec::new();
    for w in &windows {
        let kind = match records.get(&w.id) {
            Some(r) if r.focus_mode => "focus",
            Some(_) => "split",
            None => {
                let has_sibling = !w.is_floating
                    && windows.iter().any(|o| {
                        o.id != w.id && !o.is_floating && o.workspace_id == w.workspace_id
                    });
                if has_sibling { "tiled" } else { continue }
            }
        };
        out.push((w.clone(), kind));
    }
    Some(out)
}

pub fn cli_list_snapped() -> i32 {
    let Some(list) = cli_snapped_windows() else {
        eprintln!("capsule: could not talk to cyri");
        return 1;
    };
    for (w, kind) in list {
        println!(
            "{}\t{}\t{}\t{}",
            w.id,
            w.app_id.as_deref().unwrap_or("-"),
            kind,
            w.title.as_deref().unwrap_or("")
        );
    }
    0
}

pub fn cli_unsnap(name: &str) -> i32 {
    let Some(list) = cli_snapped_windows() else {
        eprintln!("capsule: could not talk to cyri");
        return 1;
    };
    let needle = name.to_lowercase();
    let app = |w: &cyri_ipc::Window| w.app_id.clone().unwrap_or_default().to_lowercase();
    let title = |w: &cyri_ipc::Window| w.title.clone().unwrap_or_default().to_lowercase();

    let mut matches: Vec<&cyri_ipc::Window> = list
        .iter()
        .map(|(w, _)| w)
        .filter(|w| app(w) == needle)
        .collect();
    if matches.is_empty() {
        matches = list
            .iter()
            .map(|(w, _)| w)
            .filter(|w| app(w).contains(&needle) || title(w).contains(&needle))
            .collect();
    }
    if matches.is_empty() {
        eprintln!("capsule: no snapped app matching '{name}'");
        return 1;
    }
    for w in matches {
        println!(
            "unsnapping {} ({})",
            w.app_id.as_deref().unwrap_or("-"),
            w.id
        );
        remove_from_tiling(w.id);
    }
    0
}

fn make_menu_item(label: &str, enabled: bool, on_click: impl Fn() + 'static) -> Button {
    let lbl = gtk4::Label::builder().label(label).xalign(0.0).build();
    let item = Button::builder()
        .css_classes(["trayMenuItem", "dockMenuItem"])
        .build();
    item.set_child(Some(&lbl));
    item.set_sensitive(enabled);
    item.connect_clicked(move |_| {
        close_dock_menu_and_resize();
        on_click();
    });
    item
}

fn show_dock_menu(anchor: &Button, id: u64, app_id: &str) {
    let title = anchor
        .tooltip_text()
        .map(|t| t.to_string())
        .unwrap_or_default();

    let same_icon = OPEN_DOCK_MENU.with(|m| {
        m.borrow()
            .as_ref()
            .map(|(open_id, _, _)| *open_id == id)
            .unwrap_or(false)
    });
    close_dock_menu();
    if same_icon {
        return;
    }

    let Some(wrapper) = anchor.parent().and_then(|p| p.downcast::<GtkBox>().ok()) else {
        return;
    };
    let Some(slot) = wrapper
        .last_child()
        .and_then(|c| c.downcast::<GtkBox>().ok())
    else {
        return;
    };

    let menu_box = GtkBox::new(gtk4::Orientation::Vertical, 0);
    menu_box.set_halign(gtk4::Align::Start);
    menu_box.add_css_class("trayMenuBox");

    menu_box.append(&make_menu_item("← Back", true, || {}));

    let close_gesture = GestureClick::new();
    close_gesture.set_button(gdk::BUTTON_SECONDARY);
    close_gesture.set_propagation_phase(gtk4::PropagationPhase::Capture);
    close_gesture.connect_released(|_, _, _, _| {
        glib::idle_add_local_once(close_dock_menu_and_resize);
    });
    menu_box.add_controller(close_gesture);

    {
        let app_id = app_id.to_string();
        menu_box.append(&make_menu_item("Add to desktop", true, move || {
            add_to_desktop(id, &app_id, &title);
        }));
    }
    if is_window_tiled(id) {
        menu_box.append(&make_menu_item("Remove from focus", true, move || {
            remove_from_tiling(id)
        }));
    } else {
        menu_box.append(&make_menu_item("Snap to Focus", true, move || {
            snap_to_focus_mode(id)
        }));
    }
    match focus_width_is_full(id) {
        Some(true) => {
            menu_box.append(&make_menu_item("Snap to Half focus", true, move || {
                snap_focus_set_width(id, 50.0)
            }));
        }
        Some(false) => {
            menu_box.append(&make_menu_item("Snap to Full focus", true, move || {
                snap_focus_set_width(id, 100.0)
            }));
        }
        None => {}
    }
    menu_box.append(&make_menu_item("Quit Application", true, move || {
        force_quit_window(id);
    }));

    let popover = GtkBox::builder().css_classes(["trayMenuPopover"]).build();
    popover.append(&menu_box);
    slot.append(&popover);
    popover.set_visible(true);

    anchor.set_visible(false);
    OPEN_DOCK_MENU.with(|m| *m.borrow_mut() = Some((id, slot, anchor.clone())));
}

fn make_dock_btn(win: &CyriWindow) -> Button {
    let gicon = resolve_app_icon(&win.app_id);

    let icon = Image::from_gicon(&gicon);
    icon.set_pixel_size(DOCK_ICON_SIZE);
    icon.set_halign(gtk4::Align::Start);

    let label_text = if win.title.is_empty() {
        win.app_id.clone()
    } else {
        win.title.clone()
    };

    let btn = Button::builder()
        .child(&icon)
        .css_classes(["dockBtn"])
        .tooltip_text(&label_text)
        .vexpand(false)
        .valign(gtk4::Align::Start)
        .halign(gtk4::Align::Center)
        .build();

    if win.is_focused {
        btn.add_css_class("dockBtnActive");
    }
    btn.set_cursor_from_name(Some("default"));

    let id = win.id;
    let hover_ctrl = gtk4::EventControllerMotion::new();
    let pending: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let prev_preview_handler: Rc<RefCell<Option<glib::SignalHandlerId>>> =
        Rc::new(RefCell::new(None));
    let committed = Rc::new(Cell::new(false));

    let click_gesture = gtk4::GestureClick::new();
    let click_committed = committed.clone();

    click_gesture.connect_pressed(move |_, _, _, _| {
        click_committed.set(true);
    });

    btn.add_controller(click_gesture);

    let click_prev_handler = prev_preview_handler.clone();
    let click_hover_ctrl = hover_ctrl.clone();
    let click_pending = pending.clone();
    let last_click: Rc<Cell<Option<std::time::Instant>>> = Rc::new(Cell::new(None));
    btn.connect_clicked(move |b| {
        click_pending.set(false);
        if let Some(handler_id) = click_prev_handler.borrow_mut().take() {
            click_hover_ctrl.disconnect(handler_id);
        }

        let dbl_ms = b.settings().gtk_double_click_time().max(200) as u128;
        let now = std::time::Instant::now();
        let is_double = last_click
            .get()
            .map(|t| now.duration_since(t).as_millis() <= dbl_ms)
            .unwrap_or(false);
        if is_double {
            last_click.set(None);
            glib::idle_add_local_once(move || {
                if is_window_tiled(id) {
                    remove_from_tiling(id);
                } else {
                    snap_to_focus_mode(id);
                }
            });
            return;
        }
        last_click.set(Some(now));

        if desktop_needs_show() {
            glib::timeout_add_local_once(Duration::from_millis(150), move || {
                signal_capsule();
                focus_window(id);
            });
            return;
        }

        focus_window_animated(id);
    });

    let hint_ctrl = gtk4::DropControllerMotion::new();
    {
        let hint_btn = btn.downgrade();
        hint_ctrl.connect_enter(move |_, _, _| {
            if let Some(b) = hint_btn.upgrade() {
                let dragged = DRAGGED_WINDOW.with(|d| d.get());
                if dragged.is_some() && dragged != Some(id) {
                    b.add_css_class("dockBtnHint");
                    if b.has_css_class("dockBtnTiled") {
                        b.set_halign(gtk4::Align::Fill);
                    }
                }
            }
        });
    }
    {
        let hint_btn = btn.downgrade();
        hint_ctrl.connect_leave(move |_| {
            if let Some(b) = hint_btn.upgrade() {
                b.remove_css_class("dockBtnHint");
            }
        });
    }
    btn.add_controller(hint_ctrl);

    let drop_btn = btn.downgrade();
    let drop_target = gtk4::DropTarget::new(u64::static_type(), gdk::DragAction::MOVE);
    drop_target.connect_drop(move |_, _, _, _| {
        if let Some(b) = drop_btn.upgrade() {
            b.remove_css_class("dockBtnHint");
        }
        let Some(dragged) = DRAGGED_WINDOW.with(|d| d.take()) else {
            return false;
        };
        if dragged == id {
            return false;
        }
        tile_pair_in_new_workspace(id, dragged);
        true
    });
    btn.add_controller(drop_target);

    let restore_gesture = GestureClick::new();
    restore_gesture.set_button(gdk::BUTTON_MIDDLE);
    restore_gesture.connect_released(move |_, _, _, _| restore_split(id));
    btn.add_controller(restore_gesture);

    let menu_gesture = GestureClick::new();
    menu_gesture.set_button(gdk::BUTTON_SECONDARY);
    let menu_btn = btn.downgrade();
    let menu_app_id = win.app_id.clone();
    menu_gesture.connect_released(move |_, _, _, _| {
        let Some(btn) = menu_btn.upgrade() else {
            return;
        };
        show_dock_menu(&btn, id, &menu_app_id);
    });
    btn.add_controller(menu_gesture);

    {
        let drag_source = DragSource::new();
        drag_source.set_actions(gdk::DragAction::MOVE);

        drag_source.connect_prepare(move |_src, _x, _y| {
            Some(gdk::ContentProvider::for_value(&id.to_value()))
        });

        let drag_icon = icon.downgrade();
        let drag_gicon = gicon.clone();

        if let Some(settings) = gtk4::Settings::default() {
            settings.set_gtk_dnd_drag_threshold(24);
        }

        let end_icon = icon.downgrade();
        let end_btn = btn.downgrade();
        drag_source.connect_drag_end(move |_, _, _| {
            if let Some(i) = end_icon.upgrade() {
                i.set_opacity(1.0);
            }
            if let Some(b) = end_btn.upgrade() {
                b.set_cursor_from_name(Some("default"));
            }
            glib::idle_add_local_once(|| {
                DRAGGED_WINDOW.with(|d| d.set(None));
            });
        });

        let begin_btn = btn.downgrade();
        drag_source.connect_drag_begin(move |src, _drag| {
            DRAGGED_WINDOW.with(|d| d.set(Some(id)));
            if let Some(b) = begin_btn.upgrade() {
                b.set_cursor_from_name(Some("none"));
            }
            let Some(img) = drag_icon.upgrade() else {
                return;
            };
            let theme = gtk4::IconTheme::for_display(&img.display());
            let scale = img.scale_factor();
            let size = DOCK_ICON_SIZE;
            let paintable = theme.lookup_by_gicon(
                &drag_gicon,
                size,
                scale,
                gtk4::TextDirection::None,
                gtk4::IconLookupFlags::empty(),
            );
            src.set_icon(Some(&paintable), size / 2, size / 2);
            img.set_opacity(0.4);
        });

        icon.add_controller(drag_source);
    }

    btn
}

thread_local! {
    static TILED_MARK: RefCell<std::collections::HashSet<u64>> =
        RefCell::new(std::collections::HashSet::new());
}

fn tiled_window_ids(windows: &[CyriWindow]) -> Vec<u64> {
    let tiled: Vec<&CyriWindow> = windows
        .iter()
        .filter(|w| !w.is_floating && w.workspace_id.is_some())
        .collect();
    let by_rule: Vec<u64> = tiled
        .iter()
        .filter(|w| {
            tiled
                .iter()
                .any(|o| o.id != w.id && o.workspace_id == w.workspace_id)
        })
        .map(|w| w.id)
        .collect();

    if !windows.is_empty() {
        let live: Vec<u64> = windows.iter().map(|w| w.id).collect();
        snap_prune(&live);
    }
    let focus_ids: Vec<u64> = snap_focus_ids();
    if !windows.is_empty() {
        restore_focus_widths(windows);
    }

    TILED_MARK.with(|m| {
        let mut m = m.borrow_mut();
        m.extend(by_rule);
        m.extend(focus_ids.iter().copied());
        if !windows.is_empty() {
            m.retain(|id| windows.iter().any(|w| w.id == *id && !w.is_floating));
        }
        windows
            .iter()
            .filter(|w| m.contains(&w.id))
            .map(|w| w.id)
            .collect()
    })
}

fn apply_dock_btn_classes(btn: &Button, win: &CyriWindow, tiled: bool) {
    if win.is_focused {
        btn.add_css_class("dockBtnActive");
    } else {
        btn.remove_css_class("dockBtnActive");
    }
    if tiled {
        btn.add_css_class("dockBtnTiled");
    } else {
        btn.remove_css_class("dockBtnTiled");
    }
}

#[derive(Default)]
struct DockState {
    buttons: HashMap<u64, Button>,
    order: Vec<u64>,
}

fn clear_dock_hints(state: &Rc<RefCell<DockState>>) {
    if let Ok(st) = state.try_borrow() {
        for btn in st.buttons.values() {
            btn.remove_css_class("dockBtnHint");
        }
    }
}

thread_local! {
    static SWITCH_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static SWITCH_SEL: Cell<Option<u64>> = const { Cell::new(None) };
    static SWITCH_ORIG: Cell<Option<u64>> = const { Cell::new(None) };
}

fn switch_active() -> bool {
    SWITCH_ACTIVE.with(|a| a.get())
}

fn clear_switch_sel(state: &Rc<RefCell<DockState>>) {
    if let Ok(st) = state.try_borrow() {
        for btn in st.buttons.values() {
            btn.remove_css_class("dockBtnSelected");
        }
    }
}

thread_local! {
    static FOCUS_HISTORY: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

fn record_focus(windows: &[CyriWindow]) {
    FOCUS_HISTORY.with(|h| {
        let mut h = h.borrow_mut();
        h.retain(|id| windows.iter().any(|w| w.id == *id));
        if let Some(f) = windows.iter().find(|w| w.is_focused) {
            h.retain(|&id| id != f.id);
            h.insert(0, f.id);
        }
    });
}

fn move_focus_snaps_after_new_window(new_id: u64) {
    let Ok(mut sock) = Socket::connect() else {
        return;
    };

    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(windows))) => windows,
        _ => return,
    };
    let workspaces = match sock.send(Request::Workspaces) {
        Ok(Ok(Response::Workspaces(workspaces))) => workspaces,
        _ => return,
    };

    let Some(new_window) = windows.iter().find(|w| w.id == new_id) else {
        return;
    };
    let Some(current_ws_id) = new_window.workspace_id else {
        return;
    };
    let Some(current_ws) = workspaces.iter().find(|ws| ws.id == current_ws_id) else {
        return;
    };

    let focus_snaps: Vec<u64> = snap_load()
        .into_iter()
        .filter(|(id, record)| {
            *id != new_id
                && record.focus_mode
                && windows
                    .iter()
                    .any(|w| w.id == *id && w.workspace_id == Some(current_ws_id) && !w.is_floating)
        })
        .map(|(id, _)| id)
        .collect();

    if focus_snaps.is_empty() {
        return;
    }

    if let Some(new_app) = new_window.app_id.as_deref().filter(|a| !a.is_empty()) {
        let same_app = focus_snaps.iter().any(|sid| {
            windows
                .iter()
                .find(|w| w.id == *sid)
                .and_then(|w| w.app_id.as_deref())
                .map(|a| a.eq_ignore_ascii_case(new_app))
                .unwrap_or(false)
        });
        if same_app {
            eprintln!(
                "[altdock] new window {new_id} belongs to the focused app ({new_app}), not moving focus snaps"
            );
            return;
        }
    }

    let other_ws_has_floating = windows.iter().any(|w| {
        w.is_floating
            && w.workspace_id != Some(current_ws_id)
            && w.workspace_id
                .and_then(|wid| workspaces.iter().find(|ws| ws.id == wid))
                .map(|ws| ws.output == current_ws.output)
                .unwrap_or(false)
    });
    if other_ws_has_floating {
        eprintln!(
            "[altdock] new window {new_id}: not moving focus snaps, another workspace on {:?} has floating windows",
            current_ws.output
        );
        return;
    }

    let Some(next_ws) = workspaces
        .iter()
        .find(|ws| ws.output == current_ws.output && ws.idx == current_ws.idx + 1)
    else {
        eprintln!(
            "[altdock] cannot move focus snaps: no workspace after idx {} on output {:?}",
            current_ws.idx, current_ws.output
        );
        return;
    };

    eprintln!(
        "[altdock] new window {new_id}: moving focus-snapped windows {:?} from workspace {} to {}",
        focus_snaps, current_ws.id, next_ws.id
    );

    for id in focus_snaps {
        move_window_to_ws(id, next_ws.id, next_ws.idx);
    }
}

fn switcher_order(dock_order: &[u64], orig: Option<u64>) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    if let Some(o) = orig {
        if dock_order.contains(&o) {
            out.push(o);
        }
    }
    FOCUS_HISTORY.with(|h| {
        for &id in h.borrow().iter() {
            if dock_order.contains(&id) && !out.contains(&id) {
                out.push(id);
            }
        }
    });
    for &id in dock_order {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn switcher_select(state: &Rc<RefCell<DockState>>, step: isize) {
    let Ok(st) = state.try_borrow() else { return };
    if st.order.is_empty() {
        return;
    }
    let orig = SWITCH_ORIG.with(|o| o.get());
    let list = switcher_order(&st.order, orig);
    let len = list.len() as isize;
    let cur = match SWITCH_SEL.with(|s| s.get()) {
        Some(sel) => list.iter().position(|&x| x == sel).map(|i| i as isize),
        None if orig.is_some() && list.first().copied() == orig => Some(0),
        None => None,
    };
    let next = match cur {
        Some(i) => (i + step).rem_euclid(len),
        None if step > 0 => 0,
        None => len - 1,
    };
    let id = list[next as usize];
    for (bid, btn) in st.buttons.iter() {
        if *bid == id {
            btn.add_css_class("dockBtnSelected");
        } else {
            btn.remove_css_class("dockBtnSelected");
        }
    }
    SWITCH_SEL.with(|s| s.set(Some(id)));
}

thread_local! {
    static DOCK_HOME_MON: RefCell<Option<gdk::Monitor>> = const { RefCell::new(None) };
}

fn focused_output_name() -> Option<String> {
    let mut sock = Socket::connect().ok()?;
    match sock.send(Request::FocusedOutput) {
        Ok(Ok(Response::FocusedOutput(Some(o)))) => Some(o.name),
        _ => None,
    }
}

fn monitor_by_connector(name: &str) -> Option<gdk::Monitor> {
    let display = gdk::Display::default()?;
    let model = display.monitors();
    (0..model.n_items())
        .filter_map(|i| model.item(i))
        .filter_map(|o| o.downcast::<gdk::Monitor>().ok())
        .find(|m| m.connector().as_deref() == Some(name))
}

fn move_dock_to_focused_output(win: &ApplicationWindow) {
    let Some(name) = focused_output_name() else {
        return;
    };
    let Some(target) = monitor_by_connector(&name) else {
        return;
    };
    let current = LayerShell::monitor(win);
    if current.as_ref() == Some(&target) {
        return;
    }
    DOCK_HOME_MON.with(|m| {
        let mut m = m.borrow_mut();
        if m.is_none() {
            *m = current;
        }
    });
    win.set_monitor(Some(&target));
}

fn restore_dock_monitor(win: &ApplicationWindow) {
    if switch_active() {
        return;
    }
    if let Some(home) = DOCK_HOME_MON.with(|m| m.borrow_mut().take()) {
        win.set_monitor(Some(&home));
    }
}

fn switch_modifier_held() -> bool {
    let Some(display) = gdk::Display::default() else {
        return true;
    };
    let Some(seat) = display.default_seat() else {
        return true;
    };
    let Some(kb) = seat.keyboard() else {
        return true;
    };
    kb.modifier_state().intersects(
        gdk::ModifierType::ALT_MASK
            | gdk::ModifierType::SUPER_MASK
            | gdk::ModifierType::META_MASK
            | gdk::ModifierType::CONTROL_MASK,
    )
}

fn start_focus_watchdog(win: ApplicationWindow, finish: Rc<dyn Fn(bool)>) {
    let waited = Cell::new(0u32);
    let active_ticks = Cell::new(0u32);
    glib::timeout_add_local(Duration::from_millis(40), move || {
        if !switch_active() {
            return glib::ControlFlow::Break;
        }
        if win.is_active() {
            let n = active_ticks.get() + 1;
            active_ticks.set(n);
            if n >= 3 && !switch_modifier_held() {
                finish(true);
                return glib::ControlFlow::Break;
            }
            return glib::ControlFlow::Continue;
        }
        waited.set(waited.get() + 1);
        if waited.get() > 50 {
            finish(false);
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
}

fn is_switch_modifier(key: gdk::Key) -> bool {
    matches!(
        key,
        gdk::Key::Alt_L
            | gdk::Key::Alt_R
            | gdk::Key::Meta_L
            | gdk::Key::Meta_R
            | gdk::Key::Super_L
            | gdk::Key::Super_R
            | gdk::Key::Control_L
            | gdk::Key::Control_R
    )
}

fn detach_from_parent(w: &impl IsA<gtk4::Widget>) {
    if let Some(parent) = w.parent() {
        if let Ok(b) = parent.clone().downcast::<GtkBox>() {
            b.remove(w);
        } else {
            w.unparent();
        }
    }
}

fn update_dockbox(
    dockbox: &GtkBox,
    tray_box: &GtkBox,
    tray_menu_layer: &GtkBox,
    state: &Rc<RefCell<DockState>>,
    windows: &[CyriWindow],
) {
    let mut state = state.borrow_mut();
    let new_order: Vec<u64> = windows.iter().map(|w| w.id).collect();
    let tiled = tiled_window_ids(windows);

    if !windows.is_empty() && new_order == state.order {
        for win in windows {
            if let Some(btn) = state.buttons.get(&win.id) {
                apply_dock_btn_classes(btn, win, tiled.contains(&win.id));
                let label_text = if win.title.is_empty() {
                    win.app_id.clone()
                } else {
                    win.title.clone()
                };
                btn.set_tooltip_text(Some(&label_text));
            }
        }
        return;
    }

    close_dock_menu();
    detach_from_parent(tray_box);
    detach_from_parent(tray_menu_layer);
    while let Some(child) = dockbox.first_child() {
        dockbox.remove(&child);
    }
    state.buttons.clear();

    if windows.is_empty() {
        let empty = gtk4::Label::new(Some("No open apps"));
        empty.add_css_class("dockEmpty");
        dockbox.append(&empty);
        state.order.clear();
        dockbox.append(tray_box);
        dockbox.append(tray_menu_layer);
        return;
    }

    for win in windows {
        let btn = make_dock_btn(win);
        apply_dock_btn_classes(&btn, win, tiled.contains(&win.id));

        let wrapper = GtkBox::new(gtk4::Orientation::Vertical, 0);
        wrapper.set_valign(gtk4::Align::Start);
        wrapper.append(&btn);
        let slot = GtkBox::new(gtk4::Orientation::Vertical, 0);
        slot.add_css_class("dockMenuSlot");
        wrapper.append(&slot);

        dockbox.append(&wrapper);
        state.buttons.insert(win.id, btn);
    }
    state.order = new_order;

    let tray_main = GtkBox::builder()
        .spacing(5)
        .orientation(gtk4::Orientation::Vertical)
        .build();

    tray_main.append(tray_box);
    tray_main.append(tray_menu_layer);

    // dockbox.append(tray_box);
    dockbox.append(&tray_main);
}

pub fn spawn_altdock(app: &Application, dockbox: GtkBox) -> ApplicationWindow {
    let win = ApplicationWindow::builder()
        .application(app)
        .title("AltDock")
        .css_classes(["dockOverlay"])
        .build();

    win.init_layer_shell();
    win.set_namespace(Some("AltDock"));
    win.set_layer(Layer::Overlay);
    win.remove_css_class("background");
    win.set_anchor(Edge::Top, true);
    win.set_anchor(Edge::Left, false);
    win.set_anchor(Edge::Right, false);
    win.set_anchor(Edge::Bottom, false);

    let dockbox_clone_anim = dockbox.clone();

    let dockbox_rc = Rc::new(dockbox);
    let dock_state: Rc<RefCell<DockState>> = Rc::new(RefCell::new(DockState::default()));

    let tray_box = GtkBox::new(gtk4::Orientation::Horizontal, 4);
    tray_box.add_css_class("tray");
    tray_box.set_hexpand(true);
    tray_box.set_halign(gtk4::Align::End);

    let tray_state: Rc<RefCell<TrayState>> = Rc::new(RefCell::new(TrayState::default()));
    let tray_menu_layer = TrayMenuLayer::new();

    let initial = windows_sorted(&get_cyri_windows_map());
    record_focus(&initial);
    let known_window_ids: Rc<RefCell<std::collections::HashSet<u64>>> =
        Rc::new(RefCell::new(initial.iter().map(|w| w.id).collect()));
    update_dockbox(
        &dockbox_rc,
        &tray_box,
        &tray_menu_layer.container,
        &dock_state,
        &initial,
    );

    let cyri_rx = Rc::new(RefCell::new(spawn_cyri_watcher()));

    {
        let dockbox_rc = dockbox_rc.clone();
        let tray_box = tray_box.clone();
        let tray_menu_layer = tray_menu_layer.clone();
        let cyri_rx = cyri_rx.clone();
        let dock_state = dock_state.clone();
        let known_window_ids = known_window_ids.clone();

        glib::timeout_add_local(Duration::from_millis(150), move || {
            let rx = cyri_rx.borrow();
            let mut latest: Option<Vec<CyriWindow>> = None;
            while let Ok(windows) = rx.try_recv() {
                latest = Some(windows);
            }
            drop(rx);

            if let Some(windows) = latest {
                let current_ids: std::collections::HashSet<u64> =
                    windows.iter().map(|w| w.id).collect();
                let newly_opened: Vec<u64> = {
                    let known = known_window_ids.borrow();
                    windows
                        .iter()
                        .filter(|w| !known.contains(&w.id))
                        .map(|w| w.id)
                        .collect()
                };
                {
                    let mut known = known_window_ids.borrow_mut();
                    known.retain(|id| current_ids.contains(id));
                    known.extend(current_ids.iter().copied());
                }

                for id in newly_opened {
                    move_focus_snaps_after_new_window(id);
                }

                record_focus(&windows);
                update_dockbox(
                    &dockbox_rc,
                    &tray_box,
                    &tray_menu_layer.container,
                    &dock_state,
                    &windows,
                );
            }

            glib::ControlFlow::Continue
        });
    }

    let (tray_rx, tray_cmd_tx) = spawn_tray_watcher();
    let tray_rx = Rc::new(RefCell::new(tray_rx));

    {
        let tray_box = tray_box.clone();
        let tray_state = tray_state.clone();
        let tray_rx = tray_rx.clone();
        let tray_cmd_tx = tray_cmd_tx.clone();
        let tray_menu_layer = tray_menu_layer.clone();

        glib::timeout_add_local(Duration::from_millis(200), move || {
            let rx = tray_rx.borrow();
            let mut latest: Option<HashMap<String, TrayItemData>> = None;
            while let Ok(items) = rx.try_recv() {
                latest = Some(items);
            }
            drop(rx);

            if let Some(items) = latest {
                update_traybox(
                    &tray_box,
                    &tray_state,
                    &items,
                    &tray_cmd_tx,
                    &tray_menu_layer,
                );
            }

            glib::ControlFlow::Continue
        });
    }

    let hover_ctrl = gtk4::EventControllerMotion::new();
    let pending: Rc<Cell<bool>> = Rc::new(Cell::new(false));

    let show_dock: Rc<dyn Fn()> = {
        let pending = pending.clone();
        let win = win.clone();
        let dockbox = dockbox_rc.clone();
        Rc::new(move || {
            pending.set(false);
            win.remove_css_class("dockleave");
            win.add_css_class("dockcum");
            dockbox.remove_css_class("dockleave");
            dockbox.set_visible(true);
            dockbox.add_css_class("dockcum");
        })
    };

    let hide_dock: Rc<dyn Fn(u64)> = {
        let pending = pending.clone();
        let win = win.clone();
        let dockbox_rc = dockbox_rc.clone();
        let dockbox_anim = dockbox_clone_anim.clone();
        let tray_menu_layer = tray_menu_layer.clone();
        let dock_state = dock_state.clone();
        Rc::new(move |delay_ms| {
            pending.set(true);
            let pop = dockbox_rc.clone();
            let win = win.clone();
            let pending_hide = pending.clone();
            let dockbox_anim = dockbox_anim.clone();
            let tray_menu_layer = tray_menu_layer.clone();
            let dock_state = dock_state.clone();
            glib::timeout_add_local(Duration::from_millis(delay_ms), move || {
                if switch_active() {
                    return glib::ControlFlow::Break;
                }
                if pending_hide.get() {
                    dockbox_anim.remove_css_class("dockcum");
                    dockbox_anim.add_css_class("dockleave");

                    let pop2 = pop.clone();
                    let win2 = win.clone();
                    let pending_hide2 = pending_hide.clone();
                    let tray_menu_layer = tray_menu_layer.clone();
                    let dock_state = dock_state.clone();
                    glib::timeout_add_local(Duration::from_millis(300), move || {
                        if pending_hide2.get() && !switch_active() {
                            clear_dock_hints(&dock_state);
                            pop2.set_visible(false);
                            win2.set_visible(false);
                            win2.set_visible(true);
                            tray_menu_layer.close();
                            close_dock_menu();
                        }
                        glib::ControlFlow::Break
                    });
                }
                glib::ControlFlow::Break
            });
        })
    };

    {
        let hide_dock = hide_dock.clone();
        hover_ctrl.connect_leave(move |_| hide_dock(500));
    }
    {
        let show_dock = show_dock.clone();
        hover_ctrl.connect_enter(move |_, _, _| show_dock());
    }
    win.add_controller(hover_ctrl);

    let dock_shown: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let switch_gen: Rc<Cell<u64>> = Rc::new(Cell::new(0));
    const SHOW_DELAY_MS: u64 = 250;

    let end_switch: Rc<dyn Fn(bool)> = {
        let win = win.clone();
        let dock_state = dock_state.clone();
        let hide_dock = hide_dock.clone();
        let dock_shown = dock_shown.clone();
        let switch_gen = switch_gen.clone();
        Rc::new(move |commit| {
            if !SWITCH_ACTIVE.with(|a| a.replace(false)) {
                return;
            }
            switch_gen.set(switch_gen.get().wrapping_add(1));

            let sel = SWITCH_SEL.with(|s| s.take());
            let orig = SWITCH_ORIG.with(|o| o.take());
            clear_switch_sel(&dock_state);
            win.set_keyboard_mode(KeyboardMode::None);
            if commit {
                if let Some(id) = sel {
                    let exists = dock_state
                        .try_borrow()
                        .map(|st| st.buttons.contains_key(&id))
                        .unwrap_or(false);
                    if exists {
                        glib::timeout_add_local_once(Duration::from_millis(60), move || {
                            focus_window_animated_from(orig, id);
                        });
                    }
                }
            }
            if dock_shown.replace(false) {
                hide_dock(0);
            }
            let win = win.clone();
            glib::timeout_add_local_once(Duration::from_millis(700), move || {
                restore_dock_monitor(&win);
            });
        })
    };

    let switch_step: Rc<dyn Fn(isize)> = {
        let win = win.clone();
        let dock_state = dock_state.clone();
        let show_dock = show_dock.clone();
        let end_switch = end_switch.clone();
        let dock_shown = dock_shown.clone();
        let switch_gen = switch_gen.clone();
        Rc::new(move |step| {
            if !SWITCH_ACTIVE.with(|a| a.replace(true)) {
                SWITCH_SEL.with(|s| s.set(None));
                SWITCH_ORIG.with(|o| o.set(get_focused_window_id()));
                move_dock_to_focused_output(&win);
                win.set_keyboard_mode(KeyboardMode::Exclusive);
                dock_shown.set(false);
                start_focus_watchdog(win.clone(), end_switch.clone());

                let session = switch_gen.get().wrapping_add(1);
                switch_gen.set(session);
                let show_dock = show_dock.clone();
                let dock_shown = dock_shown.clone();
                let switch_gen = switch_gen.clone();
                glib::timeout_add_local_once(Duration::from_millis(SHOW_DELAY_MS), move || {
                    if switch_active() && switch_gen.get() == session {
                        dock_shown.set(true);
                        show_dock();
                    }
                });
            }
            switcher_select(&dock_state, step);
            if SWITCH_SEL.with(|s| s.get()).is_none() {
                end_switch(false);
            }
        })
    };

    {
        let step = switch_step.clone();
        glib::unix_signal_add_local(libc::SIGUSR2, move || {
            step(1);
            glib::ControlFlow::Continue
        });
    }
    {
        let step = switch_step.clone();
        glib::unix_signal_add_local(libc::SIGWINCH, move || {
            step(-1);
            glib::ControlFlow::Continue
        });
    }

    let key_ctrl = gtk4::EventControllerKey::new();
    key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let step = switch_step.clone();
        let end_switch = end_switch.clone();
        key_ctrl.connect_key_pressed(move |_, key, _, state| {
            if !switch_active() {
                return glib::Propagation::Proceed;
            }
            match key {
                gdk::Key::Tab => {
                    let back = state.contains(gdk::ModifierType::SHIFT_MASK);
                    step(if back { -1 } else { 1 });
                }
                gdk::Key::ISO_Left_Tab | gdk::Key::Left | gdk::Key::Up => step(-1),
                gdk::Key::Right | gdk::Key::Down => step(1),
                gdk::Key::Escape => end_switch(false),
                gdk::Key::Return | gdk::Key::KP_Enter => end_switch(true),
                _ => {}
            }
            glib::Propagation::Stop
        });
    }
    {
        let end_switch = end_switch.clone();
        key_ctrl.connect_key_released(move |_, key, _, _| {
            if switch_active() && is_switch_modifier(key) {
                end_switch(true);
            }
        });
    }
    win.add_controller(key_ctrl);

    DOCK_WINDOW.with(|w| *w.borrow_mut() = Some(win.clone()));

    win.present();
    // win.set_visible(false);
    win
}
