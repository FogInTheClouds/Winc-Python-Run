//! Optional shortcut entry point. Start the stock editor, then only paint the
//! unloaded status icon for that child process. No WebView, script, project
//! inspection, global hooks or startup registration are needed.
use crate::{badge::Badge, host};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    os::windows::io::AsRawHandle,
    path::Path,
    process::{Command, Stdio},
    ptr::null_mut,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
};

struct Targets {
    pid: u32,
    editors: BTreeSet<isize>,
    loaded: BTreeSet<isize>,
}
fn class_is(hwnd: HWND, name: &str) -> bool {
    let mut buf = [0u16; 48];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    len > 0 && buf[..len as usize].iter().copied().eq(name.encode_utf16())
}

fn targets(pid: u32) -> Targets {
    let mut result = Targets {
        pid,
        editors: BTreeSet::new(),
        loaded: BTreeSet::new(),
    };
    unsafe extern "system" fn each(hwnd: HWND, arg: LPARAM) -> i32 {
        // EnumWindows is synchronous. Only this editor's top-level windows
        // and status surfaces owned by those windows are relevant.
        let targets = unsafe { &mut *(arg as *mut Targets) };
        let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
        if owner.is_null() {
            if host::pid(hwnd) == targets.pid
                && class_is(hwnd, "Window Class")
                && unsafe { IsWindowVisible(hwnd) } != 0
            {
                targets.editors.insert(hwnd as isize);
            }
        } else if host::pid(owner) == targets.pid
            && class_is(hwnd, "WincPythonRunStatus")
            && unsafe { IsWindowVisible(hwnd) } != 0
        {
            targets.loaded.insert(owner as isize);
        }
        1
    }
    unsafe { EnumWindows(Some(each), &mut result as *mut _ as isize) };
    result
}

fn local(path: &Path) -> bool {
    path.is_absolute() && !path.to_string_lossy().starts_with(r"\\")
}
fn valid_editor(path: &Path) -> bool {
    local(path)
        && path
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("winc.exe"))
}

pub fn open(exe: &str, paths: &[String]) -> io::Result<()> {
    let exe = Path::new(exe);
    if !valid_editor(exe) || !exe.is_file() || paths.iter().any(|p| !local(Path::new(p))) {
        return Err(io::Error::other(
            "请指定本机原版 winc.exe 和可选的本地项目或文件路径。",
        ));
    }
    let mut child = Command::new(exe)
        .current_dir(exe.parent().unwrap())
        .arg("--new-instance")
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let pid = child.id();
    let process = child.as_raw_handle();
    let mut previews: BTreeMap<isize, Badge> = BTreeMap::new();
    let start = Instant::now();
    // An out-of-context location event wakes the message wait while Winc is
    // moving. Never paint on the callback stack or inspect another process.
    unsafe extern "system" fn wake(
        _: HWINEVENTHOOK,
        _: u32,
        _: HWND,
        _: i32,
        _: i32,
        _: u32,
        _: u32,
    ) {
    }
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            null_mut(),
            Some(wake),
            pid,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    let mut current = targets(pid);
    let mut next_scan = start + Duration::from_millis(12);
    while child.try_wait()?.is_none() {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    if !hook.is_null() {
                        UnhookWinEvent(hook);
                    }
                    return Ok(());
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let fast = start.elapsed() < Duration::from_secs(2);
        if Instant::now() >= next_scan {
            current = targets(pid);
            previews.retain(|hwnd, _| current.editors.contains(hwnd));
            next_scan = Instant::now() + Duration::from_millis(if fast { 20 } else { 105 });
        }
        let mut awaiting_icon = false;
        for &owner in &current.editors {
            if current.loaded.contains(&owner) || host::pid(owner as HWND) != pid {
                if let Some(badge) = previews.get_mut(&owner) {
                    badge.hide();
                }
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = previews.entry(owner)
                && let Some(badge) = Badge::preview(owner)
            {
                entry.insert(badge);
            }
            if let Some(badge) = previews.get_mut(&owner) {
                awaiting_icon |= !badge.align_preview(owner, fast);
            }
        }
        let wait = next_scan
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(1) as u32;
        // Limit quick retries to startup. Once the mask is ready use
        // the ordinary timer, or a location notification from this Winc.
        let wait = if fast && awaiting_icon {
            wait.min(6)
        } else {
            wait
        };
        let result = unsafe {
            MsgWaitForMultipleObjectsEx(1, &process, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if result == WAIT_OBJECT_0 || result == WAIT_FAILED {
            break;
        }
    }
    if !hook.is_null() {
        unsafe {
            UnhookWinEvent(hook);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_local_editor_and_files() {
        assert!(valid_editor(Path::new(r"E:\Winc folder\WINC.exe")));
        for p in [
            r"winc.exe",
            r"E:\Winc\python.exe",
            r"\\remote\app\winc.exe",
            "--run",
        ] {
            assert!(!valid_editor(Path::new(p)));
        }
        assert!(!local(Path::new("--command")));
        assert!(!local(Path::new(r"\\share\folder\script.py")));
    }
}
