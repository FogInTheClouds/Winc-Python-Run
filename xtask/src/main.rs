use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::NamedTempFile;
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const TARGET: &str = "x86_64-pc-windows-gnu";
const PLUGIN_DIR: &str = "plugins/python-run";
const EXE: &str = "winc-python-run.exe";
const NOTICES: &str = "THIRD-PARTY-NOTICES.txt";
const PLUGIN_FILES: &[&str] = &[
    "plugin.json",
    "run.svg",
    "README.md",
    "LICENSE",
    "LICENSE-MIT.txt",
    "LICENSE-Winc.txt",
    "LICENSE-JetBrainsMono.txt",
];

#[derive(Deserialize)]
struct Metadata {
    target_directory: PathBuf,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    manifest_path: PathBuf,
    license: Option<String>,
    repository: Option<String>,
}

#[derive(Deserialize)]
struct Manifest {
    id: String,
    version: String,
    license: String,
    #[serde(rename = "manifestVersion")]
    manifest_version: u32,
    #[serde(rename = "type")]
    kind: String,
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some("package".as_ref()) {
        return Err("Usage: cargo xtask package [--offline] [--winc PATH]".into());
    }
    let mut winc = PathBuf::from("winc.exe");
    let mut offline = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--offline") => offline = true,
            Some("--winc") => winc = PathBuf::from(args.next().ok_or("--winc requires a path")?),
            Some("--help" | "-h") => {
                println!("Usage: cargo xtask package [--offline] [--winc PATH]");
                return Ok(());
            }
            _ => return Err(format!("Unknown argument: {}", arg.to_string_lossy()).into()),
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("xtask must be in the plugin source tree")?;
    package(root, &winc, offline)
}

fn cargo(root: &Path, subcommand: &str, offline: bool) -> Command {
    let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(root).args([subcommand, "--locked"]);
    if offline {
        command.arg("--offline");
    }
    command
}

fn package(root: &Path, winc: &Path, offline: bool) -> Result<()> {
    let plugin = root.join(PLUGIN_DIR);
    let manifest: Manifest = serde_json::from_slice(&fs::read(plugin.join("plugin.json"))?)?;
    let metadata = cargo(root, "metadata", offline)
        .args(["--format-version", "1", "--filter-platform", TARGET])
        .output()?;
    if !metadata.status.success() {
        return Err(String::from_utf8_lossy(&metadata.stderr)
            .into_owned()
            .into());
    }
    let mut metadata: Metadata = serde_json::from_slice(&metadata.stdout)?;
    let package = metadata
        .packages
        .iter()
        .find(|p| p.name == "winc-python-run")
        .ok_or("Missing winc-python-run package in Cargo metadata")?;
    if package.version != manifest.version
        || package.license.as_deref() != Some(manifest.license.as_str())
        || manifest.id != "fogintheclouds.python-run"
        || manifest.manifest_version != 1
        || manifest.kind != "declarative"
    {
        return Err("Cargo package and Winc manifest metadata do not agree".into());
    }

    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".cargo")))
        .ok_or("Cannot locate Cargo's dependency cache")?;
    let mut flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_else(|_| {
        env::var("RUSTFLAGS")
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("\x1f")
    });
    for (path, replacement) in [
        (cargo_home.as_path(), "/cargo"),
        (metadata.target_directory.as_path(), "/build"),
        (root, "/winc-python-run"),
    ] {
        for spelling in [
            path.to_string_lossy().into_owned(),
            path.to_string_lossy().replace('\\', "/"),
        ] {
            if !flags.is_empty() {
                flags.push('\x1f');
            }
            flags.push_str(&format!("--remap-path-prefix={spelling}={replacement}"));
        }
    }
    run(cargo(root, "build", offline)
        .args([
            "--release",
            "--target",
            TARGET,
            "--bin",
            "winc-python-run",
            "-j",
            "1",
            "--config",
            "profile.release.package.windows.opt-level=0",
            "--config",
            "profile.release.package.windows.codegen-units=64",
        ])
        .env("CARGO_ENCODED_RUSTFLAGS", flags))?;

    let executable = fs::read(
        metadata
            .target_directory
            .join(TARGET)
            .join("release")
            .join(EXE),
    )?;
    for path in [root, cargo_home.as_path()] {
        verify_remapped(&executable, path)?;
    }
    let notices = dependency_notices(&mut metadata.packages)?;

    let staging = tempfile::tempdir()?;
    for name in PLUGIN_FILES {
        fs::copy(plugin.join(name), staging.path().join(name))?;
    }
    fs::write(staging.path().join(EXE), &executable)?;
    fs::write(staging.path().join(NOTICES), &notices)?;
    run(Command::new(winc)
        .args(["plugin", "check"])
        .arg(staging.path()))?;

    let output = root.join("dist");
    fs::create_dir_all(&output)?;
    let stem = format!("Winc-Python-Run-{}", manifest.version);
    let mut binary_entries = PLUGIN_FILES
        .iter()
        .chain([&EXE, &NOTICES])
        .map(|name| (name.to_string(), staging.path().join(name)))
        .collect::<Vec<_>>();
    binary_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut source_entries = [
        ".cargo/config.toml",
        ".gitignore",
        "Cargo.toml",
        "Cargo.lock",
        "README.md",
        "LICENSE",
        "build.rs",
        "xtask/Cargo.toml",
        "xtask/Cargo.lock",
        "xtask/src/main.rs",
    ]
    .into_iter()
    .map(|name| (name.to_string(), root.join(name)))
    .collect::<Vec<_>>();
    source_entries.extend(
        binary_entries
            .iter()
            .filter(|(name, _)| name != EXE)
            .map(|(name, path)| (format!("{PLUGIN_DIR}/{name}"), path.clone())),
    );
    for folder in ["src", "web"] {
        for entry in fs::read_dir(root.join(folder))? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "Invalid source file name")?;
                source_entries.push((format!("{folder}/{name}"), entry.path()));
            }
        }
    }
    source_entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, _) in &mut source_entries {
        *name = format!("winc-python-run/{name}");
    }

    let binary = format!("{stem}.zip");
    let source = format!("{stem}-source.zip");
    let binary_zip = archive(&output, &binary_entries)?;
    let source_zip = archive(&output, &source_entries)?;
    let checksums = format!(
        "{}  {binary}\n{}  {source}\n",
        sha256(binary_zip.path())?,
        sha256(source_zip.path())?,
    );
    binary_zip.persist(output.join(&binary))?;
    source_zip.persist(output.join(&source))?;
    write_file(&output.join("SHA256SUMS.txt"), checksums.as_bytes())?;
    write_file(&plugin.join(NOTICES), notices.as_bytes())?;
    write_file(&plugin.join(EXE), &executable)?;
    print!("{checksums}");
    Ok(())
}

fn run(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(format!("{:?} returned {status}", command.get_program()).into());
    }
    Ok(())
}

fn verify_remapped(binary: &[u8], path: &Path) -> Result<()> {
    let text = path.to_string_lossy().to_ascii_lowercase();
    let binary = binary.to_ascii_lowercase();
    for spelling in [&text, &text.replace('\\', "/")] {
        let wide = spelling
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        if [spelling.as_bytes(), &wide].iter().any(|needle| {
            !needle.is_empty() && binary.windows(needle.len()).any(|part| part == *needle)
        }) {
            return Err("The release executable still contains a local build path".into());
        }
    }
    Ok(())
}

fn dependency_notices(packages: &mut [Package]) -> Result<String> {
    let mut sections = vec![concat!(
        "Python Run is an independently developed, unofficial plugin. ",
        "The combined distribution is GPL-3.0-or-later. Original plugin code is also ",
        "available under MIT (LICENSE-MIT.txt). Python is a registered trademark of ",
        "the Python Software Foundation. The project is not affiliated ",
        "with Winc, JetBrains, or the Python Software Foundation.\n\n",
        "Winc v0.3.601 theme color data (web/palettes.json)\n",
        "https://github.com/DEEIX-AI/Winc/tree/v0.3.601/crates/winc-app/src/theme\n",
        "Selected palette entries converted to JSON for Python Run and first distributed ",
        "on 2026-12-19 (UTC+08:00). ",
        "GPL-3.0-or-later. See LICENSE-Winc.txt and the matching Python Run source archive.\n\n",
        "The PY file mark follows Winc v0.3.798's file icon design.\n",
        "https://github.com/DEEIX-AI/Winc/blob/v0.3.798/crates/winc-app/src/icons/files.rs\n",
        "See LICENSE-Winc.txt for the upstream license.",
    ).to_owned()];
    packages.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    for pkg in packages.iter().filter(|pkg| pkg.name != "winc-python-run") {
        let dir = pkg
            .manifest_path
            .parent()
            .ok_or("Missing dependency directory")?;
        let mut files = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_file()
                && ["LICENSE", "LICENCE", "COPYING", "NOTICE"]
                    .iter()
                    .any(|prefix| {
                        name.to_string_lossy()
                            .to_ascii_uppercase()
                            .starts_with(prefix)
                    })
            {
                files.push(entry.path());
            }
        }
        if files.is_empty() {
            return Err(format!("No license notices for {} {}", pkg.name, pkg.version).into());
        }
        files.sort();
        sections.push(format!(
            "{}\n{} {}\n{}\n{}",
            "=".repeat(72),
            pkg.name,
            pkg.version,
            pkg.license.as_deref().unwrap_or_default(),
            pkg.repository.as_deref().unwrap_or_default(),
        ));
        for path in files {
            let content = fs::read(&path)?;
            let name = path.file_name().ok_or("Missing license file name")?;
            let content = String::from_utf8_lossy(&content);
            sections.push(format!(
                "{}\n{}",
                name.to_string_lossy(),
                content
                    .trim_start_matches('\u{feff}')
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
            ));
        }
    }
    Ok(sections.join("\n\n"))
}

fn archive(directory: &Path, entries: &[(String, PathBuf)]) -> Result<NamedTempFile> {
    let mut temp = NamedTempFile::new_in(directory)?;
    let mut zip = ZipWriter::new(temp.as_file_mut());
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, path) in entries {
        zip.start_file(name, options)?;
        io::copy(&mut File::open(path)?, &mut zip)?;
    }
    zip.finish()?;
    let mut zip = ZipArchive::new(temp.reopen()?)?;
    if zip.len() != entries.len() {
        return Err("ZIP entry count does not match its input".into());
    }
    for (name, path) in entries {
        let mut contents = Vec::new();
        zip.by_name(name)?.read_to_end(&mut contents)?;
        if contents != fs::read(path)? {
            return Err(format!("ZIP verification failed for {name}").into());
        }
    }
    Ok(temp)
}

fn sha256(path: &Path) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(fs::read(path)?)))
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().ok_or("Missing output directory")?)?;
    temp.write_all(bytes)?;
    temp.persist(path)?;
    Ok(())
}
