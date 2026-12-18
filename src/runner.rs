//! Pipe-based runner. Assign the suspended process to a private Windows job before Python runs.
use std::{
    io::{self, Read, Write},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Console::*, Diagnostics::ToolHelp::*, JobObjects::*, Threading::*},
};
pub enum Event {
    Text(u64, bool, String),
    Reaped(u64),
    Exit(u64, i32),
}
pub enum Control {
    Input(String),
    Eof,
    Stop,
    Kill,
}
pub struct Task {
    tx: mpsc::Sender<Control>,
    job: Job,
    pub pid: u32,
}
impl Task {
    pub fn send(&self, c: Control) {
        let _ = self.tx.send(c);
    }
    pub fn kill(&self) {
        self.job.terminate();
        self.send(Control::Kill);
    }
}
struct Job(HANDLE);
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
impl Job {
    fn assign(child: &Child) -> io::Result<Self> {
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Job(h);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                (&info as *const _) as _,
                std::mem::size_of_val(&info) as u32,
            ) == 0
                || AssignProcessToJobObject(h, child.as_raw_handle()) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut e = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as _,
                ..Default::default()
            };
            let mut ok = Thread32First(snap, &mut e);
            let mut resumed = false;
            while ok != 0 {
                if e.th32OwnerProcessID == child.id() {
                    let t = OpenThread(THREAD_SUSPEND_RESUME, 0, e.th32ThreadID);
                    if !t.is_null() {
                        resumed = ResumeThread(t) != u32::MAX;
                        CloseHandle(t);
                    }
                    break;
                }
                ok = Thread32Next(snap, &mut e);
            }
            CloseHandle(snap);
            if !resumed {
                return Err(io::Error::other("无法恢复 Python 主线程"));
            }
            Ok(job)
        }
    }
    fn terminate(&self) {
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}
fn read_stream(mut r: impl Read, id: u64, err: bool, send: SyncSender<Event>) {
    let mut block = [0u8; 16384];
    let mut tail = Vec::new();
    while let Ok(n) = r.read(&mut block) {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&block[..n]);
        let mut end = tail.len();
        // Retain incomplete UTF-8 at a pipe boundary, even following malformed bytes.
        let last_start = tail.iter().rposition(|v| v & 0xc0 != 0x80).unwrap_or(0);
        if let Err(e) = std::str::from_utf8(&tail[last_start..])
            && e.error_len().is_none()
        {
            end = last_start + e.valid_up_to();
        }
        if end != 0 {
            let s = String::from_utf8_lossy(&tail[..end]).into_owned();
            if send.send(Event::Text(id, err, s)).is_err() {
                return;
            }
            tail.drain(..end);
        }
    }
    if !tail.is_empty() {
        let _ = send.send(Event::Text(
            id,
            err,
            String::from_utf8_lossy(&tail).into_owned(),
        ));
    }
}
fn interrupt(pid: u32) {
    // This GUI helper never shares a console with Winc. Attach only to this task's hidden console.
    static CONSOLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let Ok(_guard) = CONSOLE.lock() else { return };
    unsafe {
        if AttachConsole(pid) != 0 {
            SetConsoleCtrlHandler(None, 1);
            GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0);
            thread::sleep(Duration::from_millis(65));
            FreeConsole();
        }
    }
}
pub fn start(python: &Path, file: &Path, id: u64, send: SyncSender<Event>) -> io::Result<Task> {
    if !file.is_file() {
        return Err(io::Error::other("找不到要运行的 Python 文件"));
    }
    let mut child = Command::new(python)
        .arg(file)
        .env("PYTHONUNBUFFERED", "1")
        .current_dir(
            file.parent()
                .ok_or_else(|| io::Error::other("无脚本目录"))?,
        )
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let job = match Job::assign(&child) {
        Ok(job) => job,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut input = child.stdin.take();
    let (tx, rx) = mpsc::channel();
    let (write, lines) = mpsc::channel::<Option<String>>();
    thread::spawn(move || {
        while let Ok(Some(s)) = lines.recv() {
            let Some(ref mut stdin) = input else { break };
            if writeln!(stdin, "{s}").and_then(|_| stdin.flush()).is_err() {
                break;
            }
        }
    });
    let a = send.clone();
    let b = send.clone();
    let out = thread::spawn(move || read_stream(stdout, id, false, a));
    let err = thread::spawn(move || read_stream(stderr, id, true, b));
    // Reaped lets the UI release the job before joining readers. Descendants may hold pipes open.
    thread::spawn(move || {
        let mut stop_at: Option<Instant> = None;
        let code = loop {
            if let Ok(Some(status)) = child.try_wait() {
                break status.code().unwrap_or(-1);
            }
            match rx.recv_timeout(Duration::from_millis(32)) {
                Ok(Control::Input(s)) => {
                    let _ = write.send(Some(s));
                }
                Ok(Control::Eof) => {
                    let _ = write.send(None);
                }
                Ok(Control::Stop) => {
                    interrupt(pid);
                    stop_at = Some(Instant::now());
                }
                Ok(Control::Kill) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = child.kill();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if stop_at.is_some_and(|t| t.elapsed() > Duration::from_millis(1800)) {
                let _ = child.kill();
                stop_at = None;
            }
        };
        drop(write);
        let _ = send.send(Event::Reaped(id));
        let _ = out.join();
        let _ = err.join();
        let _ = send.send(Event::Exit(id, code));
    });
    Ok(Task { tx, job, pid })
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Bytes(Vec<u8>);
    impl Read for Bytes {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            b[0] = self.0.remove(0);
            Ok(1)
        }
    }
    #[test]
    fn split_utf8() {
        let (tx, rx) = mpsc::sync_channel(32);
        read_stream(Bytes("中😃文".as_bytes().to_vec()), 1, false, tx);
        assert_eq!(
            rx.iter()
                .map(|ev| if let Event::Text(_, _, s) = ev {
                    s
                } else {
                    String::new()
                })
                .collect::<String>(),
            "中😃文"
        );
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;
    use std::{env, fs, path::PathBuf};
    fn fixture(name: &str, src: &str) -> (PathBuf, PathBuf) {
        let dir = env::temp_dir().join(format!("Winc Run 中文 {name} {}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a b.py");
        fs::write(&file, src).unwrap();
        (env::var_os("WINC_TEST_PYTHON").unwrap().into(), file)
    }
    fn drain(task: &Task, rx: std::sync::mpsc::Receiver<Event>) -> (String, String, i32) {
        let (mut out, mut err) = (String::new(), String::new());
        loop {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                Event::Text(_, false, s) => out += &s,
                Event::Text(_, true, s) => err += &s,
                Event::Reaped(_) => task.kill(),
                Event::Exit(_, code) => return (out, err, code),
            }
        }
    }
    #[test]
    #[ignore = "needs WINC_TEST_PYTHON"]
    fn input_unicode_exit_and_streams() {
        let (py, p) = fixture(
            "io",
            "import os,sys\nprint(os.getcwd())\nprint(input())\nprint('错误',file=sys.stderr)\nsys.exit(17)",
        );
        let (tx, rx) = mpsc::sync_channel(32);
        let t = start(&py, &p, 1, tx).unwrap();
        t.send(Control::Input("汉字 Test 😃".into()));
        let (out, err, code) = drain(&t, rx);
        assert_eq!(code, 17);
        assert!(out.contains("汉字 Test 😃") && out.contains("Winc Run 中文"));
        assert_eq!(err.trim(), "错误");
        fs::remove_file(&p).unwrap();
        let _ = fs::remove_dir(p.parent().unwrap());
    }
    #[test]
    #[ignore = "needs WINC_TEST_PYTHON"]
    fn terminate_tree() {
        let (py, p) = fixture(
            "tree",
            "import subprocess,sys,time\ns=subprocess.Popen([sys.executable,'-c','import time;time.sleep(30)'])\nprint(s.pid)\ntime.sleep(30)",
        );
        let (tx, rx) = mpsc::sync_channel(32);
        let t = start(&py, &p, 2, tx).unwrap();
        let Event::Text(_, false, s) = rx.recv_timeout(Duration::from_secs(7)).unwrap() else {
            panic!()
        };
        let id = s.trim().parse::<u32>().unwrap();
        assert!(crate::host::image(id).is_some());
        t.kill();
        let (_, _, code) = drain(&t, rx);
        assert_ne!(code, 0);
        std::thread::sleep(Duration::from_millis(130));
        assert!(crate::host::image(id).is_none());
        fs::remove_file(&p).unwrap();
        let _ = fs::remove_dir(p.parent().unwrap());
    }
    #[test]
    #[ignore = "needs WINC_TEST_PYTHON"]
    fn stop_and_eof() {
        let (py, p) = fixture(
            "stop",
            "import sys,time\nprint('READY')\nif not sys.stdin.readline():print('EOF')\ntime.sleep(30)",
        );
        let (tx, rx) = mpsc::sync_channel(32);
        let t = start(&py, &p, 3, tx).unwrap();
        let wait = |word: &str| {
            let mut out = String::new();
            while !out.contains(word) {
                let Event::Text(_, false, s) = rx.recv_timeout(Duration::from_secs(7)).unwrap()
                else {
                    panic!("Expected {word}")
                };
                out.push_str(&s);
            }
        };
        wait("READY");
        t.send(Control::Eof);
        wait("EOF");
        t.send(Control::Stop);
        let (_, _, code) = drain(&t, rx);
        assert_ne!(code, 0);
        fs::remove_file(&p).unwrap();
        let _ = fs::remove_dir(p.parent().unwrap());
    }
}
