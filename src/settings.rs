//! User data is outside the installed plugin. No script output or input is persisted.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn base() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("WincPythonRun")
}
pub const DEFAULT_LINES: u64 = 100_000;
pub const DEFAULT_CONSOLE_SIZE: u8 = 12;
pub const MAX_LINES: u64 = 1_000_000;
pub fn valid_limit(n: u64) -> bool {
    (1..=MAX_LINES).contains(&n)
}
// Keep this setting independent of settings.json. An older panel can still be
// running a job and will rewrite settings.json on exit without new fields.
pub fn line_limit() -> u64 {
    fs::read_to_string(base().join("output-limit.json"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|&n| valid_limit(n))
        .unwrap_or(DEFAULT_LINES)
}
pub fn save_limit(n: u64) -> io::Result<()> {
    if !valid_limit(n) {
        return Err(io::Error::other("请输入 1 到 1,000,000 之间的整数"));
    }
    let tmp = base().join(format!("limit-{}.tmp", std::process::id()));
    fs::write(&tmp, n.to_string())?;
    fs::rename(tmp, base().join("output-limit.json"))
}
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub fn key(p: &Path) -> String {
    p.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_lowercase()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub action: String,
    pub file: PathBuf,
    pub root: PathBuf,
}
impl Request {
    pub fn validate(&self) -> bool {
        if self.action == "show" && self.file.as_os_str().is_empty() {
            // A read-only Git comparison can have no local file at all.
            return self.root.as_os_str().is_empty()
                || (self.root.is_absolute() && !self.root.to_string_lossy().starts_with(r"\\"));
        }
        matches!(self.action.as_str(), "run" | "choose" | "show" | "stop")
            && self.file.is_absolute()
            && self.root.is_absolute()
            && !self.root.to_string_lossy().starts_with(r"\\")
            && !self.file.to_string_lossy().starts_with(r"\\")
            && self
                .file
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("py") || s.eq_ignore_ascii_case("pyw"))
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct History {
    pub at: u64,
    pub request: Request,
    pub python: PathBuf,
    pub code: Option<i32>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Python {
    pub name: String,
    pub version: Option<String>,
    pub path: PathBuf,
}
// Read the PE string table, never execute interpreters when listing them.
// CPython encodes the release level in the numeric build field (e.g. 8150).
fn python_version(path: &Path) -> Option<String> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::*;
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let size = unsafe { GetFileVersionInfoSizeW(name.as_ptr(), null_mut()) };
    if !(1..=2_097_152).contains(&size) {
        return None;
    }
    let mut data = vec![0u32; (size as usize).div_ceil(4)];
    let block = data.as_mut_ptr().cast();
    if unsafe { GetFileVersionInfoW(name.as_ptr(), 0, size, block) } == 0 {
        return None;
    }
    let query = |key: &str| {
        let key: Vec<_> = key.encode_utf16().chain([0]).collect();
        let mut raw = null_mut();
        let mut len = 0;
        let ok = unsafe { VerQueryValueW(block, key.as_ptr(), &mut raw, &mut len) };
        (ok != 0 && !raw.is_null()).then_some((raw.cast::<u16>(), len as usize))
    };
    let (lang, len) = query(r"\VarFileInfo\Translation")?;
    if len < 4
        || (lang as usize) < block as usize
        || (lang as usize).checked_add(4)? > block as usize + size as usize
    {
        return None;
    }
    let (lcid, cp) = unsafe { (lang.read_unaligned(), lang.add(1).read_unaligned()) };
    let (ptr, n) = query(&format!(
        r"\StringFileInfo\{lcid:04x}{cp:04x}\ProductVersion"
    ))?;
    if !(4..=64).contains(&n)
        || !(ptr as usize).is_multiple_of(2)
        || (ptr as usize) < block as usize
        || (ptr as usize).checked_add(n * 2)? > block as usize + size as usize
    {
        return None;
    }
    let text = String::from_utf16(unsafe { std::slice::from_raw_parts(ptr, n) }).ok()?;
    let version = text.trim_end_matches('\0').trim();
    let parts = version.split('.').collect::<Vec<_>>();
    (parts.len() == 3
        && ["2", "3"].contains(&parts[0])
        && parts.iter().all(|p| p.parse::<u16>().is_ok()))
    .then(|| version.to_owned())
}
fn default_wrap() -> bool {
    true
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub projects: BTreeMap<String, PathBuf>,
    pub custom: Vec<PathBuf>,
    pub history: Vec<History>,
    pub floating: bool,
    pub geometry: Option<[i32; 4]>,
    pub height: i32,
    #[serde(default = "default_wrap")]
    pub wrap: bool,
    pub size: u8,
    // 1.0.0 also wrote its implicit 14px default when only wrap changed.
    // Remember the migration so a later, explicit choice of 14px survives.
    console_size_migrated: bool,
}
pub fn file_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}
pub fn python_name(p: &Path) -> String {
    let parent = p.parent().unwrap_or(p);
    if file_name(parent).eq_ignore_ascii_case("Scripts") {
        file_name(parent.parent().unwrap_or(parent))
    } else {
        file_name(parent)
    }
}
pub fn is_exe(p: &Path) -> bool {
    p.is_absolute() && p.extension().is_some_and(|s| s.eq_ignore_ascii_case("exe")) && p.is_file()
}
fn candidate(dir: &Path) -> Option<PathBuf> {
    let mut files = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let s = file_name(p).to_lowercase();
            s.strip_prefix("python")
                .and_then(|s| s.strip_suffix(".exe"))
                .is_some_and(|s| s.chars().all(|c| c.is_ascii_digit()))
                && p.is_file()
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|p| {
        (
            file_name(p).eq_ignore_ascii_case("python.exe"),
            file_name(p),
        )
    });
    files.into_iter().next()
}
impl Settings {
    fn normalize_console_size(mut self) -> Self {
        self.size = match self.size {
            0 => DEFAULT_CONSOLE_SIZE,
            14 if !self.console_size_migrated => DEFAULT_CONSOLE_SIZE,
            size => size.clamp(10, 28),
        };
        self.console_size_migrated = true;
        self
    }
    pub fn load() -> Self {
        fs::read(base().join("settings.json"))
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or_else(|| Self {
                wrap: true,
                ..Self::default()
            })
            .normalize_console_size()
    }
    /// Re-read while holding a per-user lock. Different Winc processes can
    /// change their project choices and finish jobs in either order.
    pub fn update(&mut self, f: impl FnOnce(&mut Settings)) -> io::Result<()> {
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(base().join("settings.lock"))?;
        lock.lock()?;
        let mut current = Self::load();
        f(&mut current);
        current.save()?;
        self.custom = current.custom;
        self.history = current.history;
        self.projects = current.projects;
        Ok(())
    }
    fn save(&self) -> io::Result<()> {
        let tmp = base().join(format!("settings-{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, base().join("settings.json"))
    }
    pub fn record(&mut self, rec: History) {
        self.history.insert(0, rec);
        self.history.truncate(40);
    }
    pub fn choices(&self, root: &Path) -> Vec<Python> {
        let mut list = Vec::<Python>::new();
        let mut add = |p: PathBuf| {
            if is_exe(&p) && !list.iter().any(|it| key(&it.path) == key(&p)) {
                list.push(Python {
                    name: python_name(&p),
                    version: python_version(&p),
                    path: p,
                });
            }
        };
        // Project virtual environments take precedence over system installs.
        for d in [".venv", "venv", "env"] {
            add(root.join(d).join("Scripts").join("python.exe"));
        }
        if let Some(p) = self.projects.get(&key(root)) {
            add(p.clone());
        }
        for p in self.custom.iter().chain(self.projects.get(&key(root))) {
            add(p.clone());
        }
        let dir = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("Programs")
            .join("Python");
        let mut system = fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| candidate(&entry.path()))
            .collect::<Vec<_>>();
        system.sort_by_key(|p| key(p));
        for p in system {
            add(p);
        }
        list
    }
    pub fn selected(&self, root: &Path, choices: &[Python]) -> Option<PathBuf> {
        self.projects
            .get(&key(root))
            .cloned()
            .or_else(|| choices.first().map(|p| p.path.clone()))
    }
    pub fn choose(&mut self, root: &Path, p: PathBuf, custom: bool) {
        if custom {
            self.custom.retain(|q| key(q) != key(&p));
            self.custom.insert(0, p.clone());
            self.custom.truncate(32);
        }
        self.projects.insert(key(root), p);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrate_legacy_console_default_once_and_keep_manual_sizes() {
        for (old, expected) in [(0, 12), (11, 11), (14, 12), (18, 18)] {
            let mut prefs = serde_json::from_value::<Settings>(serde_json::json!({"size": old}))
                .unwrap()
                .normalize_console_size();
            assert_eq!(prefs.size, expected);
            prefs.size = 14;
            let saved = serde_json::to_vec(&prefs).unwrap();
            let loaded = serde_json::from_slice::<Settings>(&saved).unwrap().normalize_console_size();
            assert_eq!(loaded.size, 14);
        }
    }
    #[test]
    fn interpreter_version_is_metadata_only() {
        assert!(python_version(Path::new("missing-python.exe")).is_none());
        if let Some(exe) = env::var_os("WINC_TEST_PYTHON") {
            let _ = python_version(&PathBuf::from(exe));
        }
    }
    #[test]
    fn output_limits() {
        assert!(!valid_limit(0));
        assert!(valid_limit(1) && valid_limit(DEFAULT_LINES) && valid_limit(MAX_LINES));
        assert!(!valid_limit(MAX_LINES + 1));
        assert!(!valid_limit(u64::MAX));
    }
    #[test]
    fn selection_is_per_project() {
        let mut s = Settings::default();
        s.choose(Path::new(r"C:\Work"), "specific.exe".into(), true);
        assert_eq!(
            s.selected(Path::new("c:/work/"), &[]),
            Some("specific.exe".into())
        );
        assert_eq!(s.selected(Path::new("c:/other"), &[]), None);
    }
    #[test]
    fn project_virtualenv_is_first_interpreter_choice() {
        let root = env::temp_dir().join(format!("winc-python-run-venv-{}", std::process::id()));
        let python = root.join(".venv").join("Scripts").join("python.exe");
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::write(&python, []).unwrap();
        let choices = Settings::default().choices(&root);
        assert_eq!(choices.first().map(|p| key(&p.path)), Some(key(&python)));
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn request_checks() {
        let mut r = Request {
            action: "run".into(),
            file: r"C:\A B\测试.py".into(),
            root: r"C:\A B".into(),
        };
        assert!(r.validate());
        r.file = r"C:\bad.exe".into();
        assert!(!r.validate());
        r.file = r"\\host\test.py".into();
        assert!(!r.validate());
        r.file.clear();
        for action in ["run", "stop", "choose", "show"] {
            r.action = action.into();
            assert_eq!(r.validate(), action == "show");
        }
        r.root = r"\\host\share".into();
        assert!(!r.validate());
    }
}
