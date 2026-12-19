#![windows_subsystem = "windows"]
mod badge;
mod bridge;
mod console;
mod dock;
mod host;
mod launcher;
mod motion;
mod native;
mod native_view;
mod paint;
mod panels;
mod popup;
mod runner;
mod settings;
mod splitter;
mod terminal;
mod theme;
use native_view::NativeView;
use terminal::Destination;

use runner::{Control, Event, Task};
use serde_json::{Value, json};
use settings::{History, Request, Settings, base, is_exe, key, now};
use std::{
    collections::BTreeMap,
    fs, io,
    path::PathBuf,
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsWindow};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    platform::windows::WindowAttributesExtWindows,
    window::{ResizeDirection, Window, WindowId},
};
mod build_info {
    include!(concat!(env!("OUT_DIR"), "/build_info.rs"));
}
fn report(err: &str) {
    let _ = fs::create_dir_all(base());
    let _ = fs::write(base().join("last-error.txt"), err);
    rfd::MessageDialog::new()
        .set_title("Python Run")
        .set_description(err)
        .set_level(rfd::MessageLevel::Error)
        .show();
}
fn main() {
    std::panic::set_hook(Box::new(|info| {
        let _ = fs::write(base().join("last-error.txt"), info.to_string());
    }));
    if let Err(e) = run() {
        report(&e.to_string());
        std::process::exit(1)
    }
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.as_slice() == ["--build-info"] {
        println!("winc-python-run {} commit {}", env!("CARGO_PKG_VERSION"), build_info::COMMIT);
        return Ok(());
    }
    if let [mode, exe, paths @ ..] = &args[..]
        && mode == "--open-winc"
    {
        return Ok(launcher::open(exe, paths)?);
    }
    if let [mode, action, file, root] = &args[..]
        && mode == "--winc"
    {
        let file = if action == "show" && file == "@panel" {
            PathBuf::new()
        } else {
            PathBuf::from(file)
        };
        let root = if root.is_empty() {
            file.parent().unwrap_or(&file).to_owned()
        } else {
            PathBuf::from(root)
        };
        let req = Request {
            action: action.clone(),
            file,
            root,
        };
        if !req.validate() {
            return Err("仅支持本地 .py / .pyw 文件".into());
        }
        return Ok(host::launch(&req)?);
    }
    let [mode, id, payload] = &args[..] else {
        return Err("请在 Winc 中右键 Python 文件，选择 Run Python。".into());
    };
    let native_mode = mode == "--native";
    if mode != "--panel" && !native_mode {
        return Err("无法识别启动参数".into());
    }
    let owner: isize = id.parse()?;
    let owner_pid = host::pid(owner as HWND);
    // A delayed launch can arrive after the editor has already closed.
    if owner == 0 || owner_pid == 0 {
        return Ok(());
    }
    if native_mode && !native::verify_owner(owner) {
        return Err("独立版 Run 必须位于 Winc 的 Run 子目录中".into());
    }
    let req: Request = serde_json::from_str(payload)?;
    if !req.validate() {
        return Err("无效的运行请求".into());
    }
    let Some(mailbox) = host::Mailbox::claim(owner, &req)? else {
        return Ok(());
    };
    if req.action == "stop" {
        return Ok(());
    }
    let event_loop = EventLoop::<String>::with_user_event().build()?;
    let (send, recv) = mpsc::sync_channel(512);
    let mut settings = Settings::load();
    if native_mode {
        settings.floating = false;
    }
    let mut native = native::Native::default();
    native.active = native_mode;
    let mut app = App {
        bridge: bridge::Bridge::default(),
        native,
        panel: None,
        window: None,
        proxy: event_loop.create_proxy(),
        owner,
        owner_pid,
        mailbox,
        settings,
        ready: false,
        collapsed: true,
        slide: None,
        ui_config: motion::config(owner_pid),
        theme: theme::Watcher::default(),
        follow: None,
        badge: None,
        embed: None,
        panels: panels::Panels::default(),
        switching: None,
        handoff: None,
        terminal: None,
        terminal_size: terminal::initial_size(&req.root).unwrap_or(terminal::Size {
            height: 432,
            maximized: false,
        }),
        folding: None,
        native_opening: None,
        popup: popup::Cutout::default(),
        limit: settings::line_limit(),
        expanded: false,
        first: Some(req),
        allowed: vec![],
        tasks: BTreeMap::new(),
        send,
        recv,
        last_poll: Instant::now(),
        last_save: None,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

struct ActiveTask {
    task: Task,
    at: u64,
}
struct App {
    bridge: bridge::Bridge,
    native: native::Native,
    panel: Option<NativeView>,
    window: Option<Window>,
    proxy: EventLoopProxy<String>,
    owner: isize,
    owner_pid: u32,
    mailbox: host::Mailbox,
    settings: Settings,
    ready: bool,
    // User intent only. Minimizing Winc must never change this flag.
    collapsed: bool,
    slide: Option<motion::Slide>,
    ui_config: Option<PathBuf>,
    theme: theme::Watcher,
    follow: Option<host::Follow>,
    badge: Option<badge::Badge>,
    embed: Option<dock::Dock>,
    panels: panels::Panels,
    switching: Option<panels::Switch>,
    handoff: Option<panels::Handoff>,
    terminal: Option<terminal::Terminal>,
    terminal_size: terminal::Size,
    folding: Option<terminal::Fold>,
    native_opening: Option<(Destination, Instant)>,
    popup: popup::Cutout,
    limit: u64,
    expanded: bool,
    first: Option<Request>,
    allowed: Vec<Request>,
    tasks: BTreeMap<u64, ActiveTask>,
    send: SyncSender<Event>,
    recv: Receiver<Event>,
    last_poll: Instant,
    last_save: Option<Instant>,
}
fn panel_open(w: &Window) -> bool {
    w.is_visible() == Some(true) && w.is_minimized() != Some(true)
}

fn should_collapse(action: &str, open: bool) -> bool {
    action == "show" && open
}
// An explicit detach folds the shared card even if Winc opened it first.
// After the fold completes, the same dock action can reparent Run directly.
fn fold_target(op: &str, reserved: bool, pending: Option<Destination>) -> Option<Destination> {
    if !reserved && pending.is_none() {
        return None;
    }
    match op {
        "dock" => Some(Destination::Detach),
        "terminal" => Some(Destination::Shell),
        "git" if pending == Some(Destination::Git) => Some(Destination::Hidden),
        "git" => Some(Destination::Git),
        _ => None,
    }
}
impl App {
    fn build_panel(&self, w: &Window) -> Result<NativeView, String> {
        NativeView::new(
            host::raw(w),
            self.proxy.clone(),
            self.theme.current().map(|p| p.css.as_str()),
        )
    }
    fn sync_theme(&mut self, system: Option<winit::window::Theme>) {
        let Some(p) = self.theme.poll(
            self.ui_config.as_deref(),
            self.owner,
            system,
            self.follow.as_ref().is_some_and(host::Follow::theme_fast),
        ) else {
            return;
        };
        // Present the new palette directly on the native child before
        // updating the other native decorations.
        if let Some(view) = &self.panel {
            view.receive(json!(["theme", p.css]));
        }
        if let Some(badge) = &mut self.badge {
            badge.set_palette(p);
        }
        splitter::set_color(p.card);
    }
    fn send(&self, msg: Value) {
        if let Some(view) = &self.panel {
            view.receive(msg);
        }
    }
    fn error(&self, e: impl std::fmt::Display) {
        self.send(json!(["error", e.to_string()]));
    }
    fn update(&mut self, f: impl FnOnce(&mut Settings)) {
        if let Err(e) = self.settings.update(f) {
            self.error(format!("保存设置失败：{e}"))
        }
    }
    fn save(&mut self) {
        self.last_save = None;
        let s = &self.settings;
        let (height, geometry, floating, wrap, size) =
            (s.height, s.geometry, s.floating, s.wrap, s.size);
        let integrated = self.native.active;
        self.update(|cfg| {
            cfg.height = height;
            cfg.geometry = geometry;
            if !integrated {
                cfg.floating = floating;
            }
            cfg.wrap = wrap;
            cfg.size = size;
        });
    }
    fn docked(&self) -> bool {
        self.owner != 0 && !self.settings.floating
    }
    fn is_open(&self) -> bool {
        if let Some(dock) = &self.embed {
            return !self.collapsed && dock.visible() && host::host_rect(self.owner).is_some();
        }
        self.window.as_ref().is_some_and(panel_open)
    }
    fn transition(&mut self, open: bool) {
        if self.collapsed != open {
            return;
        }
        let animate = self.embed.is_some()
            && host::host_rect(self.owner).is_some()
            && motion::enabled(self.ui_config.as_deref());
        let now = Instant::now();
        let from = self
            .slide
            .as_ref()
            .map_or(if self.collapsed { 0. } else { 1. }, |s| s.value(now));
        self.slide = animate.then(|| motion::Slide::new(from, open));
        self.collapsed = !open;
    }
    fn finish_slide(&mut self) {
        if self.slide.is_none() {
            return;
        }
        self.slide = None;
        if self.collapsed
            && let (Some(dock), Some(web)) = (&self.embed, &self.panel)
        {
            dock.show(web, false);
        }
    }
    fn layout(&self) {
        if self.native.active || self.bridge.attached {
            return;
        }
        if let Some(bounds) = host::host_rect(self.owner) {
            self.position(bounds);
        }
    }
    fn area(&self) -> dock::Area {
        if let Some(fold) = &self.folding {
            return if fold.layout() == terminal::Layout::Maximized {
                dock::Area::Maximized
            } else {
                dock::Area::Terminal
            };
        }
        match &self.terminal {
            Some(t) if t.layout == terminal::Layout::Maximized => dock::Area::Maximized,
            Some(t) if t.dragging => dock::Area::Shared,
            Some(_) => dock::Area::Terminal,
            None => dock::Area::Overlay,
        }
    }
    fn position(&self, [x, y, width, height]: [i32; 4]) {
        if !self.docked()
            || (self.collapsed && self.slide.is_none())
            || self.terminal.as_ref().is_some_and(|t| t.probing)
        {
            return;
        }
        let Some(w) = self.window.as_ref() else {
            return;
        };
        let scale = terminal::scale(self.owner);
        let px = |v: i32| (v as f64 * scale).round() as i32;
        let bottom = px(popup::STATUS_HEIGHT);
        let resize = self.terminal.as_ref().and_then(terminal::Terminal::resize_frame);
        let layout = resize
            .map(|(h, _)| terminal::Layout::Moving(h))
            .or_else(|| self.terminal.as_ref().map(|t| t.layout))
            .or_else(|| self.folding.as_ref().map(terminal::Fold::layout));
        // As soon as Winc moves into the title row leave the system
        // buttons exposed, without pausing the animation at the tab strip.
        let area = match (resize, layout) {
            (Some((_, 0)), _) if self.terminal.as_ref().is_some_and(|t| t.drag_split().is_some()) => {
                dock::Area::Shared
            }
            (Some((_, progress)), _) => dock::Area::Resizing(progress),
            (_, Some(terminal::Layout::Moving(h))) if height - bottom - h < px(47) => {
                dock::Area::Maximized
            }
            _ => self.area(),
        };
        let full = matches!(area, dock::Area::Maximized | dock::Area::Resizing(_));
        let room = (height - bottom - px(if full { 6 } else { 47 })).max(100);
        let h = if let Some(terminal::Layout::Moving(h)) = layout {
            h.clamp(1, room)
        } else if full || (self.expanded && layout.is_none()) {
            room
        } else if let Some(terminal::Layout::Split(h)) = layout {
            h.clamp(1, (room - px(120)).max(1))
        } else {
            px(if self.settings.height > 0 {
                self.settings.height
            } else {
                442
            })
            .clamp(px(180).min(room), room)
        };
        if let (Some(dock), Some(web)) = (&self.embed, &self.panel) {
            dock.layout(web, [width, height - bottom, room], h, scale, area);
            let share = self.slide.as_ref().map_or(1., |s| s.value(Instant::now()));
            dock.slide(web, h, share);
            return;
        }
        host::place(
            w,
            [
                x + px(5),
                y + height - bottom - h,
                (width - px(10)).max(140),
                h,
            ],
        );
    }
    fn release_terminal(&mut self) {
        if let Some(terminal) = self.terminal.take()
            && !self.owner_gone()
        {
            terminal.release(self.owner, self.owner_pid);
        }
    }
    fn uncover_terminal(&mut self) {
        self.terminal = None;
        self.hide();
        self.finish_slide();
    }
    fn yield_panel(&mut self, bounds: [i32; 4]) {
        if self.terminal.is_some() {
            self.handoff = panels::Handoff::begin(
                self.owner,
                bounds,
                motion::enabled(self.ui_config.as_deref()),
            );
        }
        self.uncover_terminal();
    }
    fn toggle_panel(&mut self) {
        if !self.collapsed
            && self.terminal.is_some()
            && panels::Panels::other_active(self.owner)
            && let Some(bounds) = host::host_rect(self.owner)
        {
            self.yield_panel(bounds);
            self.show();
        } else if self.wants_panel() {
            self.hide();
        } else {
            self.show();
        }
    }
    fn fold_to(&mut self, target: Destination) {
        if let Some(fold) = &mut self.folding {
            fold.target = target;
        } else if let Some(t) = self.terminal.take() {
            self.transition(false);
            self.folding = Some(terminal::Fold::new(
                t,
                target,
                self.slide.is_some(),
            ));
        }
    }
    fn finish_fold(&mut self, target: Destination, el: &ActiveEventLoop) {
        let finished = self.folding.take();
        if matches!(target, Destination::Git | Destination::Shell) {
            // A second click can precede the host's first painted frame.
            self.native_opening = Some((target, Instant::now() + motion::DURATION));
        }
        if target != Destination::Run {
            self.slide = None;
        }
        if target == Destination::Detach {
            self.action(r#"{"op":"dock"}"#, el);
        } else if target == Destination::Run {
            if let Some(t) = finished.and_then(terminal::Fold::resume) {
                self.terminal = Some(t);
                self.reveal();
            } else {
                self.finish_slide();
                self.show();
            }
        } else if let (Some(dock), Some(web)) = (&self.embed, &self.panel) {
            dock.show(web, false);
        }
    }
    fn hide(&mut self) {
        self.switching = None;
        if self.bridge.attached && self.offer(false, false) {
            return;
        }
        if self.native.active && self.docked() {
            self.native.emit("hide");
            return;
        }
        if self.docked() {
            if self.terminal.is_some() || self.folding.is_some() {
                self.fold_to(Destination::Hidden);
                return;
            }
            self.transition(false);
            if self.slide.is_some() {
                return;
            }
        }
        if let Some(w) = &self.window {
            if self.docked() {
                if let (Some(dock), Some(web)) = (&self.embed, &self.panel) {
                    dock.show(web, false);
                } else {
                    host::set_panel_visible(w, false)
                }
            } else {
                w.set_minimized(true);
            }
        }
    }
    fn show(&mut self) {
        if self.folding.is_some() {
            self.fold_to(Destination::Run);
            return;
        }
        if self.offer(true, self.expanded) {
            if !self.collapsed
                && let Some(web) = &self.panel
            {
                let _ = web.focus();
            }
            return;
        }
        if self.native.active && self.docked() {
            if !self.collapsed
                && let Some(web) = &self.panel
            {
                let _ = web.focus();
            }
            return;
        }
        if self.embed.is_some() && self.docked() && self.collapsed {
            if self.switching.is_none() {
                self.switching = panels::Switch::begin(
                    self.owner,
                    motion::enabled(self.ui_config.as_deref()),
                    self.handoff.take(),
                    self.native_opening,
                );
            }
            if self.switching.is_some() {
                return;
            }
        }
        self.reveal();
    }
    fn reveal(&mut self) {
        self.switching = None;
        self.panels.reset();
        self.transition(true);
        if self.embed.is_some() {
            if host::host_rect(self.owner).is_none() {
                return;
            }
            self.layout();
            self.update_clip();
            if let (Some(dock), Some(web)) = (&self.embed, &self.panel) {
                let visible = dock.visible();
                if !visible {
                    dock.show(web, true);
                }
                // The surface is still visible when a close reverses.
                // Do not reactivate the native child in the middle of that slide.
                if !visible || self.slide.is_none() {
                    dock.activate();
                    let _ = web.focus();
                }
            }
            return;
        }
        if let Some(w) = &self.window {
            if self.docked() {
                self.layout();
            }
            host::set_panel_visible(w, true);
            host::focus(w);
            if let Some(p) = &self.panel {
                let _ = p.focus();
            }
        }
    }
    fn prefs(&self) {
        self.send(json!(["prefs",{"dock":self.docked(),"owner":self.owner!=0,"expand":self.expanded,"wrap":self.settings.wrap,
            "limit":self.limit, "maxLines":settings::MAX_LINES, "size":self.settings.size,"history":self.settings.history}]));
    }
    fn request(&mut self, r: Request) {
        if r.action == "stop" {
            self.send(json!(["stop"]));
            return;
        }
        if !self.native.active && should_collapse(&r.action, self.wants_panel()) {
            self.toggle_panel();
            return;
        }
        if r.action == "show"
            && self
                .allowed
                .iter()
                .any(|a| !a.file.as_os_str().is_empty() || a.root == r.root)
        {
            self.show();
            return;
        }
        if r.file.as_os_str().is_empty() && r.root.as_os_str().is_empty() {
            self.show();
            self.prefs();
            return;
        }
        if !self
            .allowed
            .iter()
            .any(|x| x.file == r.file && x.root == r.root)
        {
            self.allowed.push(r.clone());
        }
        let disk = Settings::load();
        self.settings.projects = disk.projects;
        self.settings.custom = disk.custom;
        self.settings.history = disk.history;
        let list = self.settings.choices(&r.root);
        let py = self.settings.selected(&r.root, &list);
        self.show();
        self.prefs();
        self.send(json!(["request", r, list, py]));
    }
    fn valid(&self, r: &Request) -> bool {
        !r.file.as_os_str().is_empty()
            && r.validate()
            && self
                .allowed
                .iter()
                .chain(self.settings.history.iter().map(|h| &h.request))
                .any(|x| x.file == r.file && x.root == r.root)
    }
    fn start(&mut self, id: u64, r: Request) -> io::Result<()> {
        if !self.valid(&r) || self.tasks.contains_key(&id) {
            return Err(io::Error::other("找不到可运行的文件"));
        }
        let disk = Settings::load();
        self.settings.projects = disk.projects;
        self.settings.custom = disk.custom;
        self.settings.history = disk.history;
        let list = self.settings.choices(&r.root);
        let py = self
            .settings
            .selected(&r.root, &list)
            .filter(|p| is_exe(p))
            .ok_or_else(|| io::Error::other("解释器不可用，请重新选择 Python"))?;
        let task = runner::start(&py, &r.file, id, self.send.clone())?;
        let mut at = now();
        self.update(|s| {
            at = at.max(s.history.first().map_or(0, |h| h.at.saturating_add(1)));
            s.record(History {
                at,
                request: r.clone(),
                python: py.clone(),
                code: None,
            });
        });
        self.send(json!(["started", id, task.pid, py, at]));
        self.tasks.insert(id, ActiveTask { task, at });
        self.prefs();
        Ok(())
    }
    fn process_events(&mut self) {
        let mut events = Vec::new();
        let mut total = 0;
        while total < 256 * 1024 && events.len() < 512 {
            let Ok(e) = self.recv.try_recv() else { break };
            match e {
                Event::Text(id, err, s) => {
                    total += s.len();
                    events.push(json!(["text", id, err, s]));
                }
                Event::Reaped(id) => {
                    if let Some(ActiveTask { task, .. }) = self.tasks.get(&id) {
                        task.kill();
                    }
                }
                Event::Exit(id, code) => {
                    if let Some(ActiveTask { at, .. }) = self.tasks.remove(&id) {
                        self.update(|s| {
                            if let Some(h) = s.history.iter_mut().find(|h| h.at == at) {
                                h.code = Some(code);
                            }
                        });
                    }
                    events.push(json!(["exit", id, code]));
                    self.prefs();
                }
            }
        }
        if !events.is_empty() {
            self.send(json!(["batch", events]));
        }
    }
    fn action(&mut self, msg: &str, el: &ActiveEventLoop) {
        let Ok(v) = serde_json::from_str::<Value>(msg) else {
            return;
        };
        let id = v["id"].as_u64().unwrap_or(0);
        let text = v["text"].as_str().unwrap_or_default();
        let request = || serde_json::from_value::<Request>(v["req"].clone()).ok();
        let Some(w) = self.window.as_ref() else {
            return;
        };
        let op = v["op"].as_str().unwrap_or_default();
        let pending = self.folding.as_ref().map(|f| f.target);
        if let Some(target) = fold_target(op, self.terminal.is_some(), pending) {
            self.fold_to(target);
            return;
        }
        match op {
            "bootError" => {
                el.exit();
                report(text);
            }
            "url" => {
                if (text.starts_with("http://") || text.starts_with("https://"))
                    && !text
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace() || c == '"')
                {
                    let url = text.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
                    let rc = unsafe {
                        windows_sys::Win32::UI::Shell::ShellExecuteW(
                            host::raw(w),
                            std::ptr::null(),
                            url.as_ptr(),
                            std::ptr::null(),
                            std::ptr::null(),
                            1,
                        )
                    };
                    if rc as isize <= 32 {
                        self.error("无法打开链接")
                    }
                }
            }
            "ready" => {
                self.ready = true;
                self.native_ready();
                if let Some(req) = self.first.take() {
                    self.request(req);
                }
            }
            "run" => {
                if let Some(req) = request()
                    && let Err(e) = self.start(id, req)
                {
                    self.send(json!(["failed", id, e.to_string()]));
                }
            }
            "again" => {
                if let Some(mut req) = request().filter(|r| self.valid(r)) {
                    req.action = "run".into();
                    self.request(req)
                }
            }
            "stop" | "kill" | "stdin" | "eof" => {
                if let Some(ActiveTask { task, .. }) = self.tasks.get(&id) {
                    match v["op"].as_str() {
                        Some("kill") => task.kill(),
                        Some("stdin") => task.send(Control::Input(text.to_owned())),
                        Some("eof") => task.send(Control::Eof),
                        _ => task.send(Control::Stop),
                    }
                }
            }
            "choose" | "browse" | "refresh" => {
                // A project-only picker may update the interpreter. It is
                // never a valid launch / restart / link dispatch target.
                if let Some(req) = request().filter(|r| {
                    self.valid(r)
                        || (r.action == "show"
                            && r.file.as_os_str().is_empty()
                            && self.allowed.contains(r))
                }) {
                    let browse = v["op"] == "browse";
                    let path = if browse {
                        rfd::FileDialog::new()
                            .set_parent(w)
                            .set_title("选择 Python 解释器")
                            .add_filter("Python", &["exe"])
                            .pick_file()
                    } else if v["op"] == "choose" {
                        Some(PathBuf::from(text))
                    } else {
                        None
                    };
                    let picked = path.is_some();
                    if browse && !picked {
                        return;
                    }
                    if let Some(path) = path {
                        if !is_exe(&path)
                            || (!browse
                                && !self
                                    .settings
                                    .choices(&req.root)
                                    .iter()
                                    .any(|x| key(&x.path) == key(&path)))
                        {
                            self.error("请选择本机 Python 可执行文件");
                            return;
                        }
                        self.native.selected(&path);
                        self.update(|s| s.choose(&req.root, path, browse));
                    }
                    let list = self.settings.choices(&req.root);
                    self.send(json!([
                        "choices",
                        req.root,
                        list,
                        self.settings.selected(&req.root, &list),
                        v["op"] == "refresh",
                        id,
                        v["runAfterPick"] == true && (picked || v["op"] == "refresh")
                    ]));
                }
            }
            "historyClear" => {
                self.update(|s| s.history.clear());
                self.prefs();
            }
            "jump" => {
                if let Some(req) = request().filter(|r| self.valid(r)) {
                    let mut file = PathBuf::from(text);
                    if file.is_relative() {
                        file = req.file.parent().unwrap_or(&req.root).join(file);
                    }
                    if let Err(e) =
                        host::jump(self.owner, &file, v["line"].as_u64().unwrap_or(1) as u32)
                    {
                        self.error(e)
                    }
                }
            }
            "export" => {
                if let Some(p) = rfd::FileDialog::new()
                    .set_parent(w)
                    .set_title("导出运行日志")
                    .set_file_name("run.log")
                    .add_filter("日志", &["log", "txt"])
                    .save_file()
                {
                    if let Err(e) = fs::write(p, text) {
                        self.error(e)
                    } else {
                        self.send(json!(["notice", "日志已保存"]));
                    }
                }
            }
            "print" => {
                if let Err(e) = native_view::print_log(host::raw(w), text) {
                    self.error(e);
                }
            }
            "limit" => {
                let n = v["lines"].as_u64().unwrap_or(0);
                match settings::save_limit(n) {
                    Ok(()) => {
                        self.limit = n;
                        self.prefs();
                    }
                    Err(e) => self.error(format!("未更改输出上限：{e}")),
                }
            }
            "style" => {
                self.settings.wrap = v["wrap"].as_bool().unwrap_or(false);
                self.settings.size = v["size"].as_u64()
                    .unwrap_or(u64::from(settings::DEFAULT_CONSOLE_SIZE)).clamp(10, 28) as u8;
                self.save();
            }
            "drag" => {
                if !self.docked() {
                    let _ = w.drag_window();
                }
            }
            "resize" => {
                if !self.docked() {
                    let d = match text {
                        "n" => ResizeDirection::North,
                        "w" => ResizeDirection::West,
                        "e" => ResizeDirection::East,
                        "s" => ResizeDirection::South,
                        "sw" => ResizeDirection::SouthWest,
                        "ne" => ResizeDirection::NorthEast,
                        "nw" => ResizeDirection::NorthWest,
                        _ => ResizeDirection::SouthEast,
                    };
                    let _ = w.drag_resize_window(d);
                }
            }
            "height" if self.native.active && self.docked() => {
                if let Some(h) = v["height"].as_i64() {
                    self.native.emit(&format!("resize {h}"));
                }
            }
            "height" if self.terminal.is_some() => {}
            "height" => {
                if self.docked() {
                    self.expanded = false;
                    self.settings.height =
                        (v["height"].as_i64().unwrap_or(326) as i32).clamp(180, 2400);
                    if !self.bridge.attached {
                        self.layout();
                    } else {
                        self.offer(true, false);
                    }
                    self.last_save = Some(Instant::now());
                }
            }
            "dock" => {
                self.switching = None;
                self.slide = None;
                if self.owner != 0
                    && let Some(web) = &self.panel
                {
                    self.expanded = false;
                    if let Some(dock) = self.embed.take() {
                        if !dock.release(web, w) {
                            self.embed = Some(dock);
                            self.error("暂时无法切换为浮动窗口");
                            return;
                        }
                        // The clipped viewport is being destroyed. Expanding
                        // it here would cover the editor for one frame.
                        self.popup = popup::Cutout::default();
                    } else {
                        self.popup.clear(host::raw(w));
                    }
                    self.terminal = None;
                    self.bridge = bridge::Bridge::default();
                    self.settings.floating = !self.settings.floating;
                    // Update the native view's hit testing before the
                    // reparent/show sequence. Floating mode has no system
                    // resize frame, so its edge handling depends on this.
                    self.prefs();
                    if self.native.active || self.docked() {
                        self.collapsed = self.docked();
                    }
                    w.set_maximized(false);
                    if self.docked() {
                        self.embed = dock::Dock::mount(web, self.owner, self.proxy.clone());
                        if let Some(dock) = &self.embed {
                            host::set_panel_visible(w, false);
                            // Reactivate the editor before asking Winc to
                            // reserve its bottom panel after a floating click.
                            dock.activate();
                        }
                    }
                    host::attach(w, if self.docked() { self.owner } else { 0 });
                    if !self.docked() {
                        if let Some(saved) =
                            self.settings.geometry.filter(|r| host::monitor_visible(*r))
                        {
                            host::place(w, saved)
                        } else if let Some([x, y, width, height]) = host::host_rect(self.owner) {
                            let (cx, cy) = (width.min(1000), height.min(460));
                            host::place(w, [x + (width - cx) / 2, y + (height - cy) / 2, cx, cy]);
                        }
                    }
                    self.show();
                    self.save();
                    self.prefs();
                }
            }
            "max" if self.native.active && self.docked() => self.native.emit("max"),
            "toggle" if self.native.active && self.docked() => self.native.emit("toggle"),
            "max" if self.bridge.attached => {
                self.offer(true, !self.expanded);
            }
            "max" if self.terminal.is_some() => {
                let animate = motion::enabled(self.ui_config.as_deref());
                if !self.terminal.as_mut().is_some_and(|t| {
                    t.toggle_maximized(self.owner, self.owner_pid, self.terminal_size.height, animate)
                }) {
                    self.send(json!([
                        "notice",
                        "面板正在调整，暂时无法切换大小。"
                    ]));
                }
            }
            "max" => {
                self.expanded = !self.expanded;
                if self.docked() {
                    self.layout()
                } else {
                    w.set_maximized(self.expanded)
                }
                self.prefs();
            }
            "toggle" => self.toggle_panel(),
            "hide" => self.hide(),
            "close" => self.close(el),
            _ => {}
        }
    }
    fn update_clip(&mut self) {
        if let Some(dock) = &self.embed {
            if (!self.collapsed || self.slide.is_some())
                && !self.terminal.as_ref().is_some_and(|t| t.probing)
                && dock.placed()
                && host::host_rect(self.owner).is_some()
            {
                if let Some(web) = &self.panel {
                    dock.before_clip(web);
                }
                if self.slide.is_some() && (self.terminal.is_some() || self.folding.is_some()) {
                    self.popup.slide(self.owner, dock.hwnd, dock.inset());
                } else {
                    if self.terminal.as_ref().is_some_and(terminal::Terminal::moving) {
                        self.popup.moving();
                    }
                    self.popup
                        .sync(self.owner, dock.hwnd, Some(dock.inset()), dock.controls());
                }
                if let Some(web) = &self.panel {
                    dock.present(web);
                }
            }
        } else if let Some(w) = &self.window {
            if self.docked() && panel_open(w) {
                self.popup.sync(self.owner, host::raw(w), None, [0; 2]);
            } else {
                self.popup.clear(host::raw(w))
            }
        }
    }
    fn owner_gone(&self) -> bool {
        // Hidden, minimized and inactive windows still own their jobs.
        let hwnd = self.owner as HWND;
        unsafe { IsWindow(hwnd) == 0 || host::pid(hwnd) != self.owner_pid }
    }
    fn close(&mut self, el: &ActiveEventLoop) {
        if !self.owner_gone()
            && !self.tasks.is_empty()
            && !matches!(
                rfd::MessageDialog::new()
                    .set_title("关闭 Run")
                    .set_description("仍有 Python 任务在运行。停止所有任务并关闭窗口？")
                    .set_buttons(rfd::MessageButtons::YesNo)
                    .show(),
                rfd::MessageDialogResult::Yes
            )
        {
            return;
        }
        self.shutdown(el);
    }
    fn shutdown(&mut self, el: &ActiveEventLoop) {
        if el.exiting() {
            return;
        }
        if self.bridge.attached {
            self.offer(false, false);
        }
        self.release_terminal();
        el.exit();
        // Each task has its own Windows job. Terminate all of this panel's
        // jobs before waiting for any output reader, including child pipes.
        for live in self.tasks.values() {
            live.task.kill();
        }
        if let Some(w) = &self.window {
            host::sync_native_visibility(w, false);
        }
        self.badge = None;
        self.follow = None;
        // Drain final statuses without sending output to a destroyed HWND.
        // The timeout is shared across all tabs. The job handles also have
        // KILL_ON_JOB_CLOSE if the process is still tearing down at exit.
        let deadline = Instant::now() + Duration::from_millis(450);
        let mut finished = BTreeMap::new();
        while !self.tasks.is_empty() && Instant::now() < deadline {
            let wait = deadline.saturating_duration_since(Instant::now());
            let Ok(event) = self.recv.recv_timeout(wait) else {
                break;
            };
            if let Event::Exit(id, code) = event
                && let Some(task) = self.tasks.remove(&id)
            {
                finished.insert(task.at, code);
            }
        }
        if !finished.is_empty() {
            let _ = self.settings.update(|cfg| {
                for h in &mut cfg.history {
                    if let Some(&code) = finished.get(&h.at) {
                        h.code = Some(code);
                    }
                }
            });
        }
        if self.ready {
            self.save();
        }
    }
}

impl ApplicationHandler<String> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.owner_gone() {
            self.shutdown(el);
            return;
        }
        if self.window.is_some() {
            return;
        }
        let icon = badge::app_icon();
        let attrs = Window::default_attributes()
            .with_skip_taskbar(self.docked())
            .with_window_icon(icon.clone())
            .with_taskbar_icon(icon)
            .with_title("Run · Python")
            .with_min_inner_size(LogicalSize::new(400, 180))
            .with_inner_size(LogicalSize::new(975, 365))
            .with_visible(false)
            .with_decorations(false)
            .with_resizable(true);
        let attrs = if self.docked() {
            attrs.with_owner_window(self.owner)
        } else {
            attrs
        };
        let w = el.create_window(attrs).expect("创建窗口失败");
        self.follow = host::Follow::new(self.owner, &w);
        self.theme
            .watch(self.ui_config.as_deref(), self.proxy.clone());
        if !self.native.active {
            self.badge = badge::Badge::new(self.owner, self.proxy.clone());
        }
        if self.docked() {
            host::attach(&w, self.owner);
        } else if let Some(saved) = self.settings.geometry.filter(|r| host::monitor_visible(*r)) {
            host::place(&w, saved)
        }
        self.sync_theme(w.theme());
        let built = self.build_panel(&w);
        match built {
            Ok(p) => {
                let size = w.inner_size();
                let _ = p.set_bounds([0, 0, size.width as i32, size.height as i32]);
                if self.docked() {
                    self.embed = dock::Dock::mount(&p, self.owner, self.proxy.clone());
                    if self.native.active && self.embed.is_none() {
                        el.exit();
                        report("无法把 Run 嵌入 Winc。");
                        return;
                    }
                }
                self.window = Some(w);
                self.panel = Some(p);
            }
            Err(e) => {
                report(&format!("无法创建原生 Run 界面。\n{e}"));
                el.exit();
            }
        }
    }
    fn user_event(&mut self, el: &ActiveEventLoop, msg: String) {
        if el.exiting() || self.owner_gone() {
            self.shutdown(el);
            return;
        }
        if msg == theme::FILE_CHANGED {
            self.theme.invalidate();
            if self.ready {
                self.sync_theme(self.window.as_ref().and_then(Window::theme));
            }
        } else if let Some(line) = msg.strip_prefix("\0host ") {
            self.native_message(line);
        } else if msg == "splitter" {
            if let Some(height) = splitter::take_height()
                && self.docked()
                && !self.collapsed
                && self.terminal.is_none()
            {
                if self.native.active {
                    self.native.emit(&format!("resize {height}"));
                    return;
                }
                self.expanded = false;
                self.slide = None;
                self.settings.height = height.clamp(180, 2400);
                if self.bridge.attached {
                    self.offer(true, false);
                }
                self.last_save = Some(Instant::now());
            }
        } else {
            self.action(&msg, el)
        }
    }
    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => self.close(el),
            WindowEvent::ThemeChanged(theme) => {
                self.theme.invalidate();
                if self.ready {
                    self.sync_theme(Some(theme));
                }
            }
            WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
                if let Some(w) = &self.window {
                    if matches!(ev, WindowEvent::Resized(_))
                        && self.embed.is_none()
                        && let Some(web) = &self.panel
                    {
                        let size = w.inner_size();
                        let _ = web.set_bounds([0, 0, size.width as i32, size.height as i32]);
                    }
                    if !self.docked()
                        && matches!(ev, WindowEvent::Resized(_))
                        && w.is_minimized() != Some(true)
                        && self.expanded != w.is_maximized()
                    {
                        self.expanded = w.is_maximized();
                        self.prefs();
                    }
                    if !self.docked()
                        && self.ready
                        && !w.is_maximized()
                        && w.is_minimized() != Some(true)
                        && let Some(r) = host::rect(host::raw(w))
                            .filter(|r| r[2] >= 360 && r[3] >= 150 && r[0] > -31000)
                    {
                        self.settings.geometry = Some(r);
                        self.last_save = Some(Instant::now());
                    }
                }
            }
            _ => {}
        }
    }
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let frame_start = Instant::now();
        // Detect owner loss even while the native panel is starting, before reading
        // any queued rerun commands or opening another window.
        if el.exiting() || self.owner_gone() {
            self.shutdown(el);
            return;
        }
        if !self.ready && self.last_poll.elapsed() > Duration::from_secs(18) {
            el.exit();
            report("Run 原生窗口未能完成初始化。");
            return;
        }
        if self.ready {
            if !self.terminal.as_ref().is_some_and(terminal::Terminal::moving) {
                self.sync_theme(self.window.as_ref().and_then(Window::theme));
            }
            if let Some(w) = &self.window {
                host::sync_taskbar(w, self.docked());
            }
            if self.follow.as_ref().is_some_and(host::Follow::acknowledge) && !self.collapsed {
                // Winc captures editor clicks even when the embedded edit
                // keeps keyboard focus. A pointer crossing alone never does.
                if let Some(web) = &self.panel {
                    web.dismiss_menu();
                }
                if let Some(dock) = &self.embed && dock.visible() {
                    dock.return_focus();
                    self.panels.capture_started();
                    if let Some(t) = &mut self.terminal {
                        t.capture_start(self.owner, dock.hwnd, dock.inset());
                    }
                }
            }
            self.poll_panel();
            if self
                .handoff
                .as_mut()
                .is_some_and(|h| h.finished(self.owner, self.owner_pid))
            {
                self.handoff = None;
            }
            if self.last_poll.elapsed() >= Duration::from_millis(90) {
                self.last_poll = Instant::now();
                for req in self.mailbox.take() {
                    self.request(req)
                }
            }
            if let Some(fold) = &mut self.folding
                && let Some(target) = fold.poll(self.owner, self.owner_pid)
            {
                self.finish_fold(target, el);
            }
            if let Some(t) = &mut self.terminal {
                if let Some(bounds) = host::host_rect(self.owner) {
                    match t.follow(self.owner, self.owner_pid, bounds) {
                        terminal::State::Ready => {
                            if t.probing {
                                self.slide = None;
                                if let (Some(dock), Some(web)) = (&self.embed, &self.panel)
                                    && dock.visible()
                                {
                                    dock.show(web, false);
                                }
                            }
                            if t.measured {
                                if let Some(height) = t.drag_split().or_else(|| match t.layout {
                                    terminal::Layout::Split(h) => Some(h),
                                    _ => None,
                                }) {
                                    self.terminal_size.maximized = t.layout == terminal::Layout::Maximized;
                                    self.terminal_size.height = (height as f64
                                        / terminal::scale(self.owner))
                                    .round()
                                    .max(96.)
                                        as i32;
                                } else if t.layout == terminal::Layout::Maximized {
                                    self.terminal_size.maximized = true;
                                    if self.expanded {
                                        self.expanded = false;
                                        self.prefs();
                                    }
                                }
                            }
                        }
                        terminal::State::Gone => self.uncover_terminal(),
                        terminal::State::Unavailable => {
                            self.panels.terminal_already_open();
                            self.release_terminal();
                            self.slide = None;
                            self.error("未检测到底部终端分隔条，已切换到兼容布局。");
                        }
                    }
                } else {
                    t.suspend();
                }
            }
            if let Some(switch) = &mut self.switching
                && let Some(result) = switch.poll(self.owner, self.owner_pid, &mut self.terminal_size)
            {
                self.switching = None;
                match result {
                    panels::Reveal::Docked(t) => {
                        self.terminal = Some(t);
                        self.reveal();
                    }
                    panels::Reveal::Overlay => {
                        self.send(json!(["notice", "当前使用兼容布局。"]));
                        self.reveal();
                    }
                    panels::Reveal::Cancelled => {}
                }
            }
            if self
                .slide
                .as_ref()
                .is_some_and(|s| s.done(Instant::now()) || host::host_rect(self.owner).is_none())
            {
                self.finish_slide();
            }
            if !self.native.active
                && !self.bridge.attached
                && self.docked()
                && let Some(w) = &self.window
            {
                // A manual collapse survives minimize/restore. A temporary
                // owner hide only affects the actual window, not user intent.
                let bounds = if self.collapsed && self.slide.is_none() {
                    None
                } else {
                    host::host_rect(self.owner)
                };
                if let Some(bounds) = bounds {
                    self.position(bounds);
                } else if !self.collapsed
                    && let Some(dock) = &self.embed
                {
                    dock.host_transition();
                }
                if self.embed.is_none() {
                    host::sync_native_visibility(w, bounds.is_some());
                }
            }
            if self
                .last_save
                .is_some_and(|t| t.elapsed() > Duration::from_millis(400))
            {
                self.save()
            }
            let moving = self.terminal.as_ref().is_some_and(terminal::Terminal::moving)
                || self.embed.as_ref().is_some_and(|dock| dock.host_dragging());
            if !moving
                && !self.native.active
                && !self.bridge.attached
                && !self.collapsed
                && self.embed.as_ref().is_some_and(|dock| !dock.settling())
                && let Some(bounds) = host::host_rect(self.owner)
                && self
                    .panels
                    .opened(self.owner, bounds, self.terminal.is_some())
            {
                self.yield_panel(bounds);
            }
            self.update_clip();
            if self.slide.as_ref().is_none_or(|s| s.can_start_host(Instant::now()))
                && let Some(t) = &mut self.terminal
                && self.embed.as_ref().is_some_and(|dock| dock.visible())
                && !t.open(self.owner, self.owner_pid)
            {
                self.terminal = None;
                self.panels.terminal_already_open();
                self.slide = None;
                self.layout();
                self.update_clip();
            }
            if !self.collapsed
                && !moving
                && let Some(dock) = &self.embed
                && dock.visible()
                && !dock.settling()
                && self.slide.is_none()
                && let Some(t) = self.terminal.as_mut()
                && t.tab_changed(self.owner, dock.hwnd, dock.inset(), self.popup.tab_header())
            {
                // A new native tab is already occupying the borrowed card.
                // Uncover it without folding it or starting another shell.
                self.uncover_terminal();
            }
            if !self.collapsed
                && !self.terminal.as_ref().is_some_and(|t| t.probing)
                && self.switching.is_none()
                && self.handoff.is_none()
                && self.slide.is_none()
                && let (Some(dock), Some(web)) = (&self.embed, &self.panel)
                && !dock.visible()
                && dock.placed()
                && !dock.settling()
                && host::host_rect(self.owner).is_some()
            {
                dock.show(web, true);
            }
            self.process_events();
            let open = self.is_open();
            self.native
                .state(!self.tasks.is_empty(), (!self.docked()).then_some(open));
            if !moving && let Some(badge) = &mut self.badge {
                badge.sync(self.owner, open, !self.tasks.is_empty());
            }
            if let Some(slide) = &mut self.slide
                && self.folding.as_ref().is_none_or(terminal::Fold::can_slide)
            {
                slide.begin_if_ready(Instant::now());
            }
        }
        if self.terminal.as_ref().is_some_and(terminal::Terminal::moving)
            || self.embed.as_ref().is_some_and(|dock| dock.host_dragging())
        {
            // Include painting in the frame budget. Waiting again after a
            // costly paint adds input lag, especially with a large console.
            let deadline = motion::resize_deadline(frame_start)
                .unwrap_or(frame_start + Duration::from_millis(6));
            el.set_control_flow(ControlFlow::WaitUntil(deadline));
            return;
        }
        let visible = self.is_open() || (self.docked() && !self.collapsed);
        let theme_fast =
            self.theme.fast() || self.follow.as_ref().is_some_and(host::Follow::theme_fast);
        el.set_control_flow(ControlFlow::WaitUntil(
            Instant::now()
                + Duration::from_millis(
                    if theme_fast && visible {
                        4
                    } else if self.slide.is_some()
                        || self.switching.is_some()
                        || self.handoff.is_some()
                        || self.folding.is_some()
                        || self.bridge.fast()
                        || self.terminal.as_ref().is_some_and(terminal::Terminal::fast)
                    {
                        8
                    } else if visible && self.docked() && self.tasks.is_empty()
                        && unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }
                            != self.owner as HWND
                    {
                        // Mouse, geometry and theme notifications still wake
                        // us immediately while another app has focus.
                        95
                    } else if visible {
                        12
                    } else if !self.tasks.is_empty() {
                        22
                    } else {
                        115
                    },
                ),
        ));
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;
    #[test]
    fn detach_folds_any_reserved_card_then_reparents_once() {
        use Destination::*;
        assert_eq!(fold_target("dock", true, None), Some(Detach));
        assert_eq!(fold_target("dock", false, Some(Git)), Some(Detach));
        assert_eq!(fold_target("dock", false, Some(Detach)), Some(Detach));
        assert_eq!(fold_target("dock", false, None), None);
        assert_eq!(fold_target("terminal", true, None), Some(Shell));
        assert_eq!(fold_target("git", true, None), Some(Git));
        assert_eq!(fold_target("git", false, Some(Git)), Some(Hidden));
    }
    #[test]
    fn only_toggle_a_visible_panel() {
        assert!(!should_collapse("show", false));
        assert!(should_collapse("show", true));
        assert!(!should_collapse("run", true));
        assert!(!should_collapse("choose", true));
    }
}
