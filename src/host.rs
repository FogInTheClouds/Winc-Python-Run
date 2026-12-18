//! The launcher returns promptly to Winc. Each editor window owns one reusable panel.
use crate::settings::{Request, base, now};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Diagnostics::ToolHelp::*, Threading::*},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::*,
    },
};
use winit::{platform::windows::WindowExtWindows, window::Window};

pub fn raw(w: &Window) -> HWND {
    let RawWindowHandle::Win32(h) = w.window_handle().unwrap().as_raw() else {
        unreachable!()
    };
    h.hwnd.get() as HWND
}
pub fn pid(h: HWND) -> u32 {
    let mut id = 0;
    unsafe {
        GetWindowThreadProcessId(h, &mut id);
    }
    id
}
pub fn image(id: u32) -> Option<PathBuf> {
    unsafe {
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
        if proc.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(proc);
        (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}
pub(crate) fn winc(id: u32) -> bool {
    image(id).is_some_and(|p| {
        p.file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("winc.exe"))
    })
}
fn find_owner() -> isize {
    let mut parent = 0;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap != INVALID_HANDLE_VALUE {
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as _,
                ..std::mem::zeroed()
            };
            let mut ok = Process32FirstW(snap, &mut entry);
            while ok != 0 {
                if entry.th32ProcessID == std::process::id() {
                    parent = entry.th32ParentProcessID;
                    break;
                }
                ok = Process32NextW(snap, &mut entry);
            }
            CloseHandle(snap);
        }
        let fg = GetForegroundWindow();
        if pid(fg) == parent && winc(parent) {
            return fg as isize;
        }
        if !winc(parent) {
            return 0;
        }
        let mut data = (parent, 0isize, 0i64);
        unsafe extern "system" fn each(hwnd: HWND, param: LPARAM) -> i32 {
            let data = unsafe { &mut *(param as *mut (u32, isize, i64)) };
            if pid(hwnd) == data.0
                && unsafe { IsWindowVisible(hwnd) } != 0
                && let Some([_, _, w, h]) = rect(hwnd)
            {
                let area = w as i64 * h as i64;
                if area > data.2 {
                    data.1 = hwnd as isize;
                    data.2 = area
                }
            }
            1
        }
        EnumWindows(Some(each), (&mut data as *mut (u32, isize, i64)) as isize);
        data.1
    }
}
pub fn rect(hwnd: HWND) -> Option<[i32; 4]> {
    let mut r = RECT::default();
    (unsafe { GetWindowRect(hwnd, &mut r) } != 0).then_some([
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
    ])
}
pub fn attach(w: &Window, owner: isize) {
    unsafe {
        SetWindowLongPtrW(raw(w), GWLP_HWNDPARENT, owner);
    }
    sync_taskbar(w, owner != 0);
    w.set_skip_taskbar(owner != 0);
}
pub fn sync_taskbar(w: &Window, docked: bool) {
    // Changing the owner at runtime does not clear WS_EX_APPWINDOW. Winit
    // may also recompute styles on show or restore, so check before writing.
    unsafe {
        let h = raw(w);
        let was = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let new = if docked {
            (was & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW
        } else {
            (was & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW
        };
        if was != new {
            SetWindowLongW(h, GWL_EXSTYLE, new as i32);
        }
    }
}
pub fn place(w: &Window, [x, y, cx, cy]: [i32; 4]) {
    let current = rect(raw(w));
    if current != Some([x, y, cx, cy]) {
        let mut flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER;
        if current.is_some_and(|r| r[2..] == [cx, cy]) {
            flags |= SWP_NOSIZE;
        }
        unsafe {
            SetWindowPos(raw(w), std::ptr::null_mut(), x, y, cx, cy, flags);
        }
    }
}
pub fn monitor_visible(r: [i32; 4]) -> bool {
    use windows_sys::Win32::Graphics::Gdi::*;
    let [x, y, w, _] = r;
    let t = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + 30,
    };
    !unsafe { MonitorFromRect(&t, MONITOR_DEFAULTTONULL) }.is_null()
}
pub fn host_rect(h: isize) -> Option<[i32; 4]> {
    let hwnd = h as HWND;
    if h == 0 || unsafe { IsIconic(hwnd) != 0 || IsWindowVisible(hwnd) == 0 } {
        return None;
    }
    let mut r = RECT::default();
    let mut p = POINT::default();
    unsafe {
        if GetClientRect(hwnd, &mut r) == 0
            || windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut p) == 0
        {
            return None;
        }
    }
    // During a minimize/restore transition Windows can report an offscreen
    // sentinel or a transient zero-sized client area. Never follow those.
    if p.x <= -31000
        || p.y <= -31000
        || r.right < 140
        || r.bottom < 100
        || unsafe { IsIconic(hwnd) != 0 }
    {
        return None;
    }
    Some([p.x, p.y, r.right, r.bottom])
}
// Windows delivers out-of-context notifications to the installing UI thread.
// Coalesce a burst into one wakeup. Always sample the latest client rect in
// about_to_wait, outside the callback, so stale coordinates cannot be replayed.
thread_local! {
    static ROUTE: std::cell::Cell<(isize, isize, bool)> = const { std::cell::Cell::new((0, 0, false)) };
    static OWNER_CAPTURED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static THEME_ACTIVITY: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}
pub struct Follow([HWINEVENTHOOK; 3]);
impl Follow {
    pub fn new(owner: isize, panel: &Window) -> Option<Self> {
        unsafe extern "system" fn changed(
            _: HWINEVENTHOOK,
            event: u32,
            hwnd: HWND,
            object: i32,
            child: i32,
            _: u32,
            _: u32,
        ) {
            if object != OBJID_WINDOW || child != 0 {
                return;
            }
            ROUTE.with(|route| {
                let (host, target, pending) = route.get();
                if host == 0 {
                    return;
                }
                if host != hwnd as isize {
                    // Settings is another native window in the same Winc
                    // process. Capture events give us a short repaint sprint
                    // without a system-wide mouse hook or a localized title.
                    if event != EVENT_SYSTEM_CAPTURESTART && event != EVENT_SYSTEM_CAPTUREEND {
                        return;
                    }
                    THEME_ACTIVITY.set(Some(Instant::now()));
                }
                // The editor handles clicks and selection on one custom
                // surface. It captures the mouse, but Windows can leave
                // keyboard focus in the cross-process WebView child.
                if event == EVENT_SYSTEM_CAPTURESTART && host == hwnd as isize {
                    OWNER_CAPTURED.set(true);
                }
                if !pending {
                    route.set((host, target, true));
                    unsafe {
                        PostMessageW(target as HWND, WM_NULL, 0, 0);
                    }
                }
            });
        }
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(owner as HWND, &mut process) };
        if thread == 0 || process == 0 {
            return None;
        }
        let listen = |first, last| unsafe {
            SetWinEventHook(
                first,
                last,
                std::ptr::null_mut(),
                Some(changed),
                process,
                thread,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        let location = listen(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE);
        if location.is_null() {
            return None;
        }
        ROUTE.with(|route| route.set((owner, raw(panel) as isize, false)));
        Some(Self([
            location,
            listen(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_CAPTURESTART,
                    EVENT_SYSTEM_CAPTUREEND,
                    std::ptr::null_mut(),
                    Some(changed),
                    process,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            },
        ]))
    }
    pub fn acknowledge(&self) -> bool {
        ROUTE.with(|route| {
            let (host, target, _) = route.get();
            route.set((host, target, false));
        });
        OWNER_CAPTURED.replace(false)
    }
    pub fn theme_fast(&self) -> bool {
        THEME_ACTIVITY
            .get()
            .is_some_and(|t| t.elapsed() < Duration::from_millis(350))
    }
}
impl Drop for Follow {
    fn drop(&mut self) {
        ROUTE.with(|r| r.set((0, 0, false)));
        OWNER_CAPTURED.set(false);
        THEME_ACTIVITY.set(None);
        for &hook in &self.0 {
            if !hook.is_null() {
                unsafe {
                    UnhookWinEvent(hook);
                }
            }
        }
    }
}
pub fn scale(owner: isize) -> f64 {
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(owner as HWND) };
    if dpi == 0 { 1.0 } else { dpi as f64 / 96.0 }
}
// Winc minimizes its owned popups independently of winit. Keep this
// transient state out of winit's cached VISIBLE flag in BOTH directions.
// Otherwise a native restore leaves set_visible(false) as a no-op.
pub fn sync_native_visibility(w: &Window, visible: bool) {
    if w.is_visible() != Some(visible) {
        unsafe {
            ShowWindow(raw(w), if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }
}

// Explicit Run actions set the user preference in winit too. Windows may
// already have changed the HWND behind winit's back, so verify the result.
pub fn set_panel_visible(w: &Window, visible: bool) {
    w.set_visible(visible);
    sync_native_visibility(w, visible);
}
pub fn focus(w: &Window) {
    unsafe {
        if IsIconic(raw(w)) != 0 {
            ShowWindow(raw(w), SW_RESTORE);
        }
        SetForegroundWindow(raw(w));
    }
}
pub fn jump(owner: isize, file: &Path, line: u32) -> io::Result<()> {
    if !file.is_file()
        || !file.is_absolute()
        || file.to_string_lossy().starts_with(r"\\")
        || !matches!(
            file.extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "py" | "pyw" | "pyi"
        )
    {
        return Err(io::Error::other("只可定位本机存在的 Python 源文件"));
    }
    let exe = image(pid(owner as HWND))
        .filter(|p| {
            p.file_name()
                .is_some_and(|s| s.eq_ignore_ascii_case("winc.exe"))
        })
        .ok_or_else(|| io::Error::other("请从 Winc 的 Run Python 打开此窗口"))?;
    Command::new(exe)
        .arg("--goto")
        .arg(format!("{}:{}", file.display(), line.max(1)))
        .spawn()?;
    Ok(())
}

pub fn launch(req: &Request) -> io::Result<()> {
    let owner = find_owner();
    if owner == 0 {
        return Ok(());
    }
    // Reuse the panel directly. A second launcher would keep Winc's
    // background-command spinner active for an extra process startup.
    let slot = Mailbox::slot(owner);
    if let Ok(lock) = File::options().read(true).write(true).open(&slot)
        && matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock))
        && Mailbox::post(&slot, req)?
    {
        return Ok(());
    }
    // Winc waits for both output pipes to close. Never forward the launcher's
    // inherited standard handles into the long-lived UI, even as extra handles.
    unsafe {
        use windows_sys::Win32::System::Console::*;
        for name in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let h = GetStdHandle(name);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
    let exe = std::env::current_exe()?;
    Command::new(&exe)
        .current_dir(exe.parent().unwrap())
        .arg("--panel")
        .arg(owner.to_string())
        .arg(serde_json::to_string(req)?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}
pub struct Mailbox {
    _lock: File,
    inbox: PathBuf,
    instance: PathBuf,
}
impl Mailbox {
    fn slot(owner: isize) -> PathBuf {
        base()
            .join("windows")
            .join(format!("{}-{owner}.lock", pid(owner as HWND)))
    }
    fn post(slot: &Path, req: &Request) -> io::Result<bool> {
        // A locked file cannot be read through another handle on Windows.
        let Ok(id) = fs::read_to_string(slot.with_extension("instance")) else {
            return Ok(false);
        };
        let id = id.trim();
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
            return Ok(false);
        }
        let target = slot.with_file_name(id);
        if !target.is_dir() {
            return Ok(false);
        }
        let tmp = target.join(format!("{}-{}.tmp", now(), std::process::id()));
        fs::write(&tmp, serde_json::to_vec(req)?)?;
        fs::rename(&tmp, tmp.with_extension("json"))?;
        Ok(true)
    }
    pub fn claim(owner: isize, req: &Request) -> io::Result<Option<Self>> {
        let dir = base().join("windows");
        fs::create_dir_all(&dir)?;
        let path = Self::slot(owner);
        let mut lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        for _ in 0..50 {
            if lock.try_lock().is_ok() {
                let id = format!("{}-{}", std::process::id(), now());
                let inbox = dir.join(&id);
                fs::create_dir(&inbox)?;
                lock.set_len(0)?;
                lock.write_all(id.as_bytes())?;
                lock.flush()?;
                let tmp = path.with_extension("starting");
                fs::write(&tmp, &id)?;
                fs::rename(tmp, path.with_extension("instance"))?;
                return Ok(Some(Self {
                    _lock: lock,
                    inbox,
                    instance: path.with_extension("instance"),
                }));
            }
            if Self::post(&path, req)? {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(30));
        }
        Err(io::Error::other("Run 窗口未响应，请关闭再试"))
    }
    pub fn take(&self) -> Vec<Request> {
        let Ok(list) = fs::read_dir(&self.inbox) else {
            return vec![];
        };
        let mut paths = list
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|s| s == "json"))
            .collect::<Vec<_>>();
        paths.sort();
        let mut items = Vec::new();
        for p in paths {
            let Ok(bytes) = fs::read(&p) else { continue };
            if fs::remove_file(p).is_ok()
                && let Ok(req) = serde_json::from_slice::<Request>(&bytes)
                && req.validate()
            {
                items.push(req);
            }
        }
        items
    }
}
impl Drop for Mailbox {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.instance);
        let _ = fs::remove_dir(&self.inbox);
    }
}
