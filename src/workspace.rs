use gtk4::gdk::Display;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, CssProvider, EventControllerMotion,
    EventControllerScroll, EventControllerScrollFlags, Fixed, GestureClick, GestureDrag, IconTheme,
    Image, Label, Orientation, PolicyType, PropagationPhase, ScrolledWindow,
};
use gtk4_layer_shell::{KeyboardMode, Layer, LayerShell};
use niri_ipc::{Action, PositionChange, Request, Response, WorkspaceReferenceArg, socket::Socket};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::BufRead;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

thread_local! {
    static WORKSPACE_WINDOW: RefCell<Option<ApplicationWindow>> = const { RefCell::new(None) };
    static ICON_CACHE: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

const TILE_INNER_W: f64 = 252.0;
const TILE_INNER_H: f64 = 136.0;
const LIST_MAX_HEIGHT: i32 = 560;

#[derive(Clone, Debug, PartialEq)]
struct WinSnap {
    id: u64,
    title: String,
    app_id: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    floating: bool,
    focused: bool,
    col: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
struct WsSnap {
    id: u64,
    idx: u8,
    focused: bool,
    windows: Vec<WinSnap>,
}

fn fetch_snapshot() -> Vec<WsSnap> {
    let Ok(mut sock) = Socket::connect() else {
        return Vec::new();
    };
    let windows = match sock.send(Request::Windows) {
        Ok(Ok(Response::Windows(w))) => w,
        _ => return Vec::new(),
    };
    let workspaces = match sock.send(Request::Workspaces) {
        Ok(Ok(Response::Workspaces(w))) => w,
        _ => return Vec::new(),
    };

    let mut order = workspaces;
    order.sort_by(|a, b| a.output.cmp(&b.output).then(a.idx.cmp(&b.idx)));

    let mut out: Vec<WsSnap> = order
        .iter()
        .map(|ws| WsSnap {
            id: ws.id,
            idx: ws.idx,
            focused: ws.is_focused,
            windows: Vec::new(),
        })
        .collect();

    for w in windows {
        let Some(ws_id) = w.workspace_id else {
            continue;
        };
        let Some(ws) = out.iter_mut().find(|s| s.id == ws_id) else {
            continue;
        };
        let (x, y) = w.layout.tile_pos_in_workspace_view.unwrap_or((0.0, 0.0));
        ws.windows.push(WinSnap {
            id: w.id,
            title: w.title.clone().unwrap_or_default(),
            app_id: w.app_id.clone().unwrap_or_default(),
            x,
            y,
            w: w.layout.window_size.0 as f64,
            h: w.layout.window_size.1 as f64,
            floating: w.is_floating,
            focused: w.is_focused,
            col: w.layout.pos_in_scrolling_layout.map(|p| p.0),
        });
    }

    for ws in &mut out {
        ws.windows.sort_by(|a, b| {
            a.x.partial_cmp(&b.x)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal))
                .then(a.id.cmp(&b.id))
        });
    }
    out
}

fn spawn_overview_watcher() -> mpsc::Receiver<bool> {
    let (tx, rx) = mpsc::channel::<bool>();

    std::thread::spawn(move || {
        loop {
            let child = Command::new("niri")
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

            let mut last: Option<bool> = None;
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(event) = serde_json::from_str::<niri_ipc::Event>(&line) else {
                    continue;
                };
                if let niri_ipc::Event::OverviewOpenedOrClosed { is_open } = event {
                    if last != Some(is_open) {
                        last = Some(is_open);
                        if tx.send(is_open).is_err() {
                            return;
                        }
                    }
                }
            }

            let _ = child.kill();
            std::thread::sleep(Duration::from_millis(500));
        }
    });

    rx
}

fn spawn_data_watcher() -> mpsc::Receiver<Vec<WsSnap>> {
    let (tx, rx) = mpsc::channel::<Vec<WsSnap>>();

    std::thread::spawn(move || {
        let mut last_fetch = Instant::now() - Duration::from_secs(10);
        if tx.send(fetch_snapshot()).is_err() {
            return;
        }

        loop {
            let child = Command::new("niri")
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

            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }

                let elapsed = last_fetch.elapsed();
                if elapsed < Duration::from_millis(60) {
                    std::thread::sleep(Duration::from_millis(60) - elapsed);
                }
                last_fetch = Instant::now();
                if tx.send(fetch_snapshot()).is_err() {
                    return;
                }
            }

            let _ = child.kill();
            std::thread::sleep(Duration::from_millis(500));
        }
    });

    rx
}

fn run_actions(actions: Vec<Action>) {
    std::thread::spawn(move || {
        let Ok(mut sock) = Socket::connect() else {
            return;
        };
        for action in actions {
            if let Err(e) = sock.send(Request::Action(action)) {
                eprintln!("[altdock] workspace action failed: {e}");
                break;
            }
        }
    });
}

struct WindowCell {
    id: u64,
    widget: GtkBox,
    col: Option<usize>,
    rect: (f64, f64, f64, f64),
}

struct TileCell {
    ws_id: u64,
    tile: GtkBox,
    fixed: Fixed,
    windows: Vec<WindowCell>,
}

struct DragInfo {
    window_id: u64,
    origin_ws: u64,
    floating: bool,
    start_pointer: (f64, f64),
    pointer: (f64, f64),
    fixed: Fixed,
    origin_pos: (f64, f64),
    size: (f64, f64),
    pos: (f64, f64),
    source: GtkBox,
}

struct Ui {
    card: GtkBox,
    list: GtkBox,
    tiles: RefCell<Vec<TileCell>>,
    drag: RefCell<Option<DragInfo>>,
    snaps: RefCell<Vec<WsSnap>>,
    hovered: Cell<Option<usize>>,
    pointer: Cell<(f64, f64)>,
    highlight: Cell<Option<usize>>,
    scale: Cell<f64>,
    offsets: Cell<(f64, f64)>,
    suppress_click: Cell<bool>,
}

fn bounds_of(
    widget: &impl IsA<gtk4::Widget>,
    target: &impl IsA<gtk4::Widget>,
) -> Option<(f64, f64, f64, f64)> {
    widget.compute_bounds(target).map(|b| {
        (
            b.x() as f64,
            b.y() as f64,
            b.width() as f64,
            b.height() as f64,
        )
    })
}

fn hit_test(
    widget: &impl IsA<gtk4::Widget>,
    target: &impl IsA<gtk4::Widget>,
    p: (f64, f64),
) -> bool {
    bounds_of(widget, target)
        .map(|(x, y, w, h)| p.0 >= x && p.0 <= x + w && p.1 >= y && p.1 <= y + h)
        .unwrap_or(false)
}

fn tile_index_at(ui: &Ui, p: (f64, f64)) -> Option<usize> {
    ui.tiles
        .borrow()
        .iter()
        .position(|t| hit_test(&t.tile, &ui.card, p))
}

fn update_highlight(ui: &Ui, target: Option<usize>) {
    if ui.highlight.get() == target {
        return;
    }
    ui.highlight.set(target);
    for (i, t) in ui.tiles.borrow().iter().enumerate() {
        if Some(i) == target {
            t.tile.add_css_class("miniWorkspaceDrop");
        } else {
            t.tile.remove_css_class("miniWorkspaceDrop");
        }
    }
}

fn compute_view(snaps: &[WsSnap]) -> (f64, f64) {
    let mut mx: f64 = 0.0;
    let mut my: f64 = 0.0;
    for ws in snaps {
        for w in &ws.windows {
            mx = mx.max(w.x + w.w);
            my = my.max(w.y + w.h);
        }
    }
    if mx <= 1.0 || my <= 1.0 {
        (1920.0, 1080.0)
    } else {
        (mx, my)
    }
}

fn icon_name_for(app_id: &str) -> String {
    if let Some(hit) = ICON_CACHE.with(|c| c.borrow().get(app_id).cloned()) {
        return hit;
    }
    let resolved = match Display::default() {
        Some(display) => {
            let theme = IconTheme::for_display(&display);
            let lower = app_id.to_lowercase();
            if theme.has_icon(app_id) {
                app_id.to_string()
            } else if theme.has_icon(&lower) {
                lower
            } else {
                "application-x-executable".to_string()
            }
        }
        None => "application-x-executable".to_string(),
    };
    ICON_CACHE.with(|c| {
        c.borrow_mut().insert(app_id.to_string(), resolved.clone());
    });
    resolved
}

fn make_window_box(app_id: &str, focused: bool, width: f64, height: f64) -> GtkBox {
    let mini = GtkBox::new(Orientation::Vertical, 0);
    mini.add_css_class("miniWindow");
    if focused {
        mini.add_css_class("miniWindowFocused");
    }
    mini.set_size_request(width as i32, height as i32);
    mini.set_overflow(gtk4::Overflow::Hidden);

    if width >= 18.0 && height >= 18.0 {
        let size = ((width.min(height) * 0.55).clamp(14.0, 40.0)) as i32;
        let icon = Image::from_icon_name(&icon_name_for(app_id));
        icon.set_pixel_size(size);
        icon.set_halign(gtk4::Align::Center);
        icon.set_valign(gtk4::Align::Center);
        icon.set_hexpand(true);
        icon.set_vexpand(true);
        mini.append(&icon);
    }

    mini
}

fn build_mini_window(w: &WinSnap, scale: f64) -> GtkBox {
    let width = (w.w * scale).max(5.0);
    let height = (w.h * scale).max(5.0);
    let mini = make_window_box(&w.app_id, w.focused, width, height);

    let tip = if w.title.is_empty() {
        w.app_id.clone()
    } else {
        w.title.clone()
    };
    mini.set_tooltip_text(Some(&tip));
    mini
}

fn attach_drag(
    ui: &Rc<Ui>,
    mini: &GtkBox,
    fixed: &Fixed,
    window_id: u64,
    ws_id: u64,
    floating: bool,
) {
    let click = GestureClick::new();
    click.set_button(gtk4::gdk::BUTTON_PRIMARY);
    {
        let ui = ui.clone();
        click.connect_released(move |_, _, _, _| {
            if ui.drag.borrow().is_some() || ui.suppress_click.get() {
                return;
            }
            update_highlight(&ui, None);
            run_actions(vec![Action::FocusWindow { id: window_id }]);
        });
    }
    mini.add_controller(click);

    let drag = GestureDrag::new();
    drag.set_button(gtk4::gdk::BUTTON_PRIMARY);
    {
        let ui = ui.clone();
        let mini_begin = mini.clone();
        let fixed_begin = fixed.clone();
        drag.connect_drag_begin(move |_, sx, sy| {
            let Some((bx, by, bw, bh)) = bounds_of(&mini_begin, &ui.card) else {
                return;
            };
            let Some((fx, fy, _, _)) = bounds_of(&mini_begin, &fixed_begin) else {
                return;
            };
            let pointer = (bx + sx, by + sy);
            ui.pointer.set(pointer);
            mini_begin.add_css_class("miniWindowDragging");

            *ui.drag.borrow_mut() = Some(DragInfo {
                window_id,
                origin_ws: ws_id,
                floating,
                start_pointer: pointer,
                pointer,
                fixed: fixed_begin.clone(),
                origin_pos: (fx, fy),
                size: (bw, bh),
                pos: (fx, fy),
                source: mini_begin.clone(),
            });
        });
    }
    {
        let ui = ui.clone();
        let mini_update = mini.clone();
        drag.connect_drag_update(move |_, _, _| {
            let p = ui.pointer.get();
            let target = tile_index_at(&ui, p);
            update_highlight(&ui, target);

            let moved = ui.drag.borrow_mut().as_mut().and_then(|info| {
                info.pointer = p;
                let dx = p.0 - info.start_pointer.0;
                let dy = p.1 - info.start_pointer.1;
                let max_x = (TILE_INNER_W - info.size.0).max(0.0);
                let max_y = (TILE_INNER_H - info.size.1).max(0.0);
                let pos = (
                    (info.origin_pos.0 + dx).clamp(0.0, max_x),
                    (info.origin_pos.1 + dy).clamp(0.0, max_y),
                );
                if pos == info.pos {
                    return None;
                }
                info.pos = pos;
                Some((info.fixed.clone(), pos))
            });
            if let Some((fixed, pos)) = moved {
                fixed.move_(&mini_update, pos.0, pos.1);
            }
        });
    }
    {
        let ui = ui.clone();
        drag.connect_drag_end(move |_, _, _| finish_drag(&ui));
    }
    {
        let ui = ui.clone();
        let mini_cancel = mini.clone();
        drag.connect_cancel(move |_, _| {
            mini_cancel.remove_css_class("miniWindowDragging");
            if let Some(info) = ui.drag.borrow_mut().take() {
                info.fixed
                    .move_(&mini_cancel, info.origin_pos.0, info.origin_pos.1);
            }
            update_highlight(&ui, None);
        });
    }
    mini.add_controller(drag);
}

fn insertion_index(ui: &Ui, target: &TileCell, px: f64, exclude: u64) -> usize {
    let mut cols: Vec<(usize, f64)> = Vec::new();
    for w in &target.windows {
        if w.id == exclude {
            continue;
        }
        let Some(col) = w.col else {
            continue;
        };
        if let Some((x, _, width, _)) = bounds_of(&w.widget, &ui.card) {
            let center = x + width / 2.0;
            match cols.iter_mut().find(|(c, _)| *c == col) {
                Some(entry) => {
                    if center < entry.1 {
                        entry.1 = center;
                    }
                }
                None => cols.push((col, center)),
            }
        }
    }
    cols.sort_by_key(|(c, _)| *c);
    cols.iter().filter(|(_, center)| *center < px).count()
}

fn finish_drag(ui: &Rc<Ui>) {
    let Some(drag) = ui.drag.borrow_mut().take() else {
        return;
    };
    drag.source.remove_css_class("miniWindowDragging");
    ui.suppress_click.set(true);
    {
        let ui = ui.clone();
        glib::timeout_add_local_once(Duration::from_millis(200), move || {
            ui.suppress_click.set(false)
        });
    }
    update_highlight(ui, None);

    let mut acted = false;
    if let Some(target_idx) = tile_index_at(ui, drag.pointer) {
        let scale = ui.scale.get().max(0.0001);
        let offsets = ui.offsets.get();

        let (target_ws, target_col, insert_idx) = {
            let tiles = ui.tiles.borrow();
            let target = &tiles[target_idx];
            let over_col = target
                .windows
                .iter()
                .find(|w| w.id != drag.window_id && hit_test(&w.widget, &ui.card, drag.pointer))
                .and_then(|w| w.col);
            let insert = insertion_index(ui, target, drag.pointer.0, drag.window_id);
            (target.ws_id, over_col, insert)
        };

        let drop_x = ((drag.pos.0 - offsets.0) / scale).max(0.0);
        let drop_y = ((drag.pos.1 - offsets.1) / scale).max(0.0);

        if target_ws != drag.origin_ws {
            let mut actions = vec![Action::MoveWindowToWorkspace {
                window_id: Some(drag.window_id),
                reference: WorkspaceReferenceArg::Id(target_ws),
                focus: false,
            }];
            if !drag.floating {
                if let Some(col) = target_col {
                    actions.push(Action::FocusWindow { id: drag.window_id });
                    actions.push(Action::MoveColumnToIndex { index: col });
                }
            }
            run_actions(actions);
            acted = true;
        } else if drag.floating {
            let x = drop_x;
            let y = drop_y;
            run_actions(vec![Action::MoveFloatingWindow {
                id: Some(drag.window_id),
                x: PositionChange::SetFixed(x),
                y: PositionChange::SetFixed(y),
            }]);
            acted = true;
        } else {
            let index = target_col.unwrap_or(insert_idx);
            run_actions(vec![
                Action::FocusWindow { id: drag.window_id },
                Action::MoveColumnToIndex { index },
            ]);
            acted = true;
        }
    }

    if acted {
        let ui = ui.clone();
        glib::timeout_add_local_once(Duration::from_millis(220), move || {
            let snaps = ui.snaps.borrow().clone();
            render(&ui, &snaps);
        });
    } else {
        let ui = ui.clone();
        glib::idle_add_local_once(move || {
            let snaps = ui.snaps.borrow().clone();
            render(&ui, &snaps);
        });
    }
}

fn cycle_stack(ui: &Ui, tile: &TileCell) {
    let mut order: Vec<gtk4::Widget> = Vec::new();
    let mut child = tile.fixed.first_child();
    while let Some(current) = child {
        child = current.next_sibling();
        order.push(current);
    }
    if order.len() < 2 {
        return;
    }
    let top = order.pop().expect("non-empty stack");
    order.insert(0, top);

    let scale = ui.scale.get().max(0.0001);
    let offsets = ui.offsets.get();
    for w in &order {
        tile.fixed.remove(w);
    }
    for w in &order {
        let pos = tile
            .windows
            .iter()
            .find(|c| c.widget.upcast_ref::<gtk4::Widget>() == w)
            .map(|c| (offsets.0 + c.rect.0 * scale, offsets.1 + c.rect.1 * scale))
            .unwrap_or((0.0, 0.0));
        tile.fixed.put(w, pos.0, pos.1);
    }
}

fn stacked(windows: &[WindowCell]) -> bool {
    for (i, a) in windows.iter().enumerate() {
        for b in windows.iter().skip(i + 1) {
            let (ax, ay, aw, ah) = a.rect;
            let (bx, by, bw, bh) = b.rect;
            if ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah {
                return true;
            }
        }
    }
    false
}

fn clear_list(ui: &Ui) {
    while let Some(child) = ui.list.first_child() {
        ui.list.remove(&child);
    }
    ui.tiles.borrow_mut().clear();
    ui.hovered.set(None);
    ui.highlight.set(None);
}

fn render(ui: &Rc<Ui>, snaps: &[WsSnap]) {
    if ui.drag.borrow().is_some() {
        return;
    }
    clear_list(ui);

    let (view_w, view_h) = compute_view(snaps);
    let scale = (TILE_INNER_W / view_w).min(TILE_INNER_H / view_h);
    let offsets = (
        (TILE_INNER_W - view_w * scale) / 2.0,
        (TILE_INNER_H - view_h * scale) / 2.0,
    );
    ui.scale.set(scale);
    ui.offsets.set(offsets);

    for (tile_idx, ws) in snaps.iter().enumerate() {
        let tile = GtkBox::new(Orientation::Vertical, 2);
        tile.add_css_class("miniWorkspace");
        if ws.focused {
            tile.add_css_class("miniWorkspaceFocused");
        }
        tile.set_halign(gtk4::Align::Center);

        let header = Label::builder()
            .label(ws.idx.to_string())
            .xalign(0.0)
            .width_chars(2)
            .css_classes(["miniWorkspaceLabel"])
            .build();
        tile.append(&header);

        let fixed = Fixed::new();
        fixed.set_size_request(TILE_INNER_W as i32, TILE_INNER_H as i32);

        let mut windows = Vec::new();
        for w in &ws.windows {
            let mini = build_mini_window(w, scale);
            fixed.put(&mini, offsets.0 + w.x * scale, offsets.1 + w.y * scale);
            let rect = (w.x, w.y, w.w, w.h);
            attach_drag(ui, &mini, &fixed, w.id, ws.id, w.floating);
            windows.push(WindowCell {
                id: w.id,
                widget: mini,
                col: w.col,
                rect,
            });
        }

        {
            let ui_enter = ui.clone();
            let motion = EventControllerMotion::new();
            motion.connect_enter(move |_, _, _| ui_enter.hovered.set(Some(tile_idx)));
            let ui_leave = ui.clone();
            motion.connect_leave(move |_| {
                if ui_leave.hovered.get() == Some(tile_idx) {
                    ui_leave.hovered.set(None);
                }
            });
            tile.add_controller(motion);
        }

        tile.append(&fixed);
        ui.list.append(&tile);
        ui.tiles.borrow_mut().push(TileCell {
            ws_id: ws.id,
            tile,
            fixed,
            windows,
        });
    }
}

pub fn spawn_workspace(app: &Application) {
    let list = GtkBox::new(Orientation::Vertical, 8);
    list.add_css_class("miniWorkspaceList");
    list.set_valign(gtk4::Align::Start);
    list.set_halign(gtk4::Align::Center);

    let scrolled = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(true)
        .max_content_height(LIST_MAX_HEIGHT)
        .child(&list)
        .build();
    scrolled.add_css_class("netListScroll");

    let card = GtkBox::new(Orientation::Vertical, 6);
    card.add_css_class("workspaceBox");
    card.set_halign(gtk4::Align::Center);
    card.set_valign(gtk4::Align::Center);
    card.append(&scrolled);

    let win = ApplicationWindow::builder()
        .application(app)
        .title("AltDock Workspace")
        .css_classes(["workspaceOverlay"])
        .child(&card)
        .visible(false)
        .build();

    win.init_layer_shell();
    win.set_namespace(Some("AltDockWorkspace"));
    win.set_layer(Layer::Overlay);
    win.set_anchor(gtk4_layer_shell::Edge::Right, true);
    win.set_margin_end(10);
    win.remove_css_class("background");
    win.set_keyboard_mode(KeyboardMode::None);

    let ui = Rc::new(Ui {
        card,
        list,
        tiles: RefCell::new(Vec::new()),
        drag: RefCell::new(None),
        snaps: RefCell::new(Vec::new()),
        hovered: Cell::new(None),
        pointer: Cell::new((0.0, 0.0)),
        highlight: Cell::new(None),
        scale: Cell::new(1.0),
        offsets: Cell::new((0.0, 0.0)),
        suppress_click: Cell::new(false),
    });

    {
        let ui_motion = ui.clone();
        let motion = EventControllerMotion::new();
        motion.connect_motion(move |_, x, y| ui_motion.pointer.set((x, y)));
        ui.card.add_controller(motion);
    }

    {
        let ui_scroll = ui.clone();
        let scroll = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
        scroll.set_propagation_phase(PropagationPhase::Capture);
        scroll.connect_scroll(move |_, _, dy| {
            if dy == 0.0 || ui_scroll.drag.borrow().is_some() {
                return glib::Propagation::Proceed;
            }
            let Some(idx) = ui_scroll.hovered.get() else {
                return glib::Propagation::Proceed;
            };
            let tiles = ui_scroll.tiles.borrow();
            let Some(tile) = tiles.get(idx) else {
                return glib::Propagation::Proceed;
            };
            if !stacked(&tile.windows) {
                return glib::Propagation::Proceed;
            }
            cycle_stack(&ui_scroll, tile);
            glib::Propagation::Stop
        });
        win.add_controller(scroll);
    }

    let overview_rx = RefCell::new(spawn_overview_watcher());
    let data_rx = RefCell::new(spawn_data_watcher());
    let win_for_events = win.clone();

    let mut latest_snapshot: Option<Vec<WsSnap>> = None;
    let mut dirty = false;
    let ui_events = ui.clone();

    glib::timeout_add_local(Duration::from_millis(100), move || {
        let mut latest: Option<bool> = None;
        while let Ok(is_open) = overview_rx.borrow().try_recv() {
            latest = Some(is_open);
        }
        if let Some(is_open) = latest {
            if is_open {
                win_for_events.present();
                win_for_events.add_css_class("startingOSD");
            } else if win_for_events.is_visible() {
                win_for_events.set_visible(false);
                win_for_events.remove_css_class("startingOSD");
            }
        }

        let mut snapshot: Option<Vec<WsSnap>> = None;
        while let Ok(s) = data_rx.borrow().try_recv() {
            snapshot = Some(s);
        }
        if let Some(s) = snapshot {
            let changed = latest_snapshot.as_ref() != Some(&s);
            *ui_events.snaps.borrow_mut() = s.clone();
            latest_snapshot = Some(s);
            if changed {
                dirty = true;
            }
        }

        if dirty && ui_events.drag.borrow().is_none() && win_for_events.is_visible() {
            if let Some(snaps) = latest_snapshot.as_ref() {
                render(&ui_events, snaps);
                dirty = false;
            }
        }

        glib::ControlFlow::Continue
    });

    WORKSPACE_WINDOW.with(|w| *w.borrow_mut() = Some(win));
}
