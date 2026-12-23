#![cfg_attr(windows, windows_subsystem = "windows")]

use eframe::egui;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

const MAX_LOG_CHARS: usize = 200_000;
const RED: egui::Color32 = egui::Color32::from_rgb(225, 85, 85);
const AMBER: egui::Color32 = egui::Color32::from_rgb(230, 160, 40);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThemeChoice {
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn from_key(k: &str) -> Self {
        match k {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    fn preference(self) -> egui::ThemePreference {
        match self {
            Self::System => egui::ThemePreference::System,
            Self::Light => egui::ThemePreference::Light,
            Self::Dark => egui::ThemePreference::Dark,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Installed,
    Install,
    AddExisting,
    Settings,
}

#[derive(Clone, Default)]
struct AppRow {
    repo: String,
    path: String,
    version: String,
    latest: Option<String>,
    update_available: bool,
}

struct SearchHit {
    full_name: String,
    description: String,
    stars: u64,
}

struct AssetInfo {
    name: String,
    size: u64,
}

struct InstallDialog {
    update: bool,
    repo: String,
    tag: String,
    assets: Vec<AssetInfo>,
    selected: usize,
    loading: bool,
    error: Option<String>,
    prerelease: bool,
    portable: bool,
    interactive: bool,
    force: bool,
}

struct Captured {
    ok: bool,
    stdout: String,
    stderr: String,
}

enum Msg {
    Line(String),
    JobDone(bool),
    SearchDone(Result<Vec<SearchHit>, String>),
    AssetsDone(String, Result<(String, Vec<AssetInfo>), String>),
    TokenStatus(bool),
}

enum Action {
    OpenFolder(String),
    Update(String),
    Uninstall(String),
    OpenInstall(String),
    AddRepo(String, Option<String>),
    AddFolder(String, Option<String>),
    SaveToken,
    ClearToken,
}

struct GuiApp {
    ohub: PathBuf,
    tab: Tab,
    theme: ThemeChoice,
    applied_theme: ThemeChoice,
    uninstall_visible: bool,
    rows: Vec<AppRow>,
    install_input: String,
    search_input: String,
    hits: Vec<SearchHit>,
    search_error: Option<String>,
    add_repo: String,
    add_folder: String,
    token_input: String,
    token_set: Option<bool>,
    log: String,
    status: String,
    busy: bool,
    confirm_uninstall: Option<String>,
    install: Option<InstallDialog>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn locate_ohub() -> (PathBuf, bool) {
    let name = if cfg!(windows) { "ohub.exe" } else { "ohub" };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return (candidate, true);
            }
        }
    }
    (PathBuf::from(name), false)
}

fn settings_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("ObtainHub").join("gui-settings.json"))
}

fn load_theme() -> ThemeChoice {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("theme").and_then(Value::as_str).map(ThemeChoice::from_key))
        .unwrap_or(ThemeChoice::System)
}

fn save_theme(theme: ThemeChoice) {
    if let Some(path) = settings_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, json!({ "theme": theme.key() }).to_string());
    }
}

fn is_uninstaller_name(name: &str) -> bool {
    let s = name.trim().to_ascii_lowercase();
    s.starts_with("unins") || s.contains("uninstall")
}

fn shorten_path(path: &str, max: usize) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= max || max < 16 {
        return path.to_string();
    }
    let head = 10;
    let tail = max - head - 1;
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{start}\u{2026}{end}")
}

fn state_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("ObtainHub").join("state.json"))
}

fn row_from(v: &Value) -> AppRow {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    AppRow {
        repo: text("repo").unwrap_or_default(),
        path: text("install_path").unwrap_or_default(),
        version: text("version").unwrap_or_default(),
        latest: text("latest_version"),
        update_available: v
            .get("update_available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn load_rows() -> Result<Vec<AppRow>, String> {
    let path = state_path().ok_or("no user data directory")?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut rows: Vec<AppRow> = value
        .get("installed")
        .and_then(Value::as_object)
        .map(|m| m.values().map(row_from).collect())
        .unwrap_or_default();
    rows.retain(|r| !r.repo.is_empty() && !is_uninstaller_name(&r.repo));
    rows.sort_by_key(|r| r.repo.to_lowercase());
    Ok(rows)
}

fn safe_arg(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.chars().any(|c| c.is_control())
}

fn valid_repo(s: &str) -> bool {
    let mut parts = s.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let ok = |p: &str| {
        !p.is_empty()
            && !p.starts_with('-')
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    };
    ok(owner) && ok(name)
}

fn valid_token(s: &str) -> bool {
    (20..=255).contains(&s.len()) && s.chars().all(|c| c.is_ascii_graphic())
}

fn folder_target(path: &str) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("No location is recorded for this app".into());
    }
    let p = PathBuf::from(trimmed);
    if !p.is_absolute() {
        return Err(format!("Not an absolute path: {trimmed}"));
    }
    if !p.exists() {
        return Err(format!("This location no longer exists: {trimmed}"));
    }
    Ok(p)
}

#[cfg(windows)]
fn open_in_explorer(p: &Path) -> Result<(), String> {
    let mut cmd = Command::new("explorer.exe");
    if p.is_file() {
        cmd.arg(format!("/select,{}", p.display()));
    } else {
        cmd.arg(p);
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn open_in_explorer(p: &Path) -> Result<(), String> {
    let dir = if p.is_file() { p.parent().unwrap_or(p) } else { p };
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    Command::new(opener)
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn first_json(text: &str, open: char) -> Result<Value, String> {
    let clean = strip_ansi(text);
    let mut offset = 0;
    let mut start = None;
    for line in clean.split_inclusive('\n') {
        if line.trim_start().starts_with(open) {
            start = Some(offset);
            break;
        }
        offset += line.len();
    }
    let start = start.ok_or("the command printed no data")?;
    let mut values = serde_json::Deserializer::from_str(&clean[start..]).into_iter::<Value>();
    values
        .next()
        .ok_or("the command printed no data")?
        .map_err(|e| e.to_string())
}

fn failure_text(c: &Captured) -> String {
    let mut lines: Vec<&str> = c
        .stderr
        .lines()
        .chain(c.stdout.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() > 4 {
        lines = lines.split_off(lines.len() - 4);
    }
    let text = lines.join(" | ");
    if text.is_empty() {
        "the command failed without output".to_string()
    } else {
        text.chars().take(500).collect()
    }
}

fn run_capture(ohub: &Path, args: &[String], stdin_text: Option<&str>) -> Result<Captured, String> {
    let mut cmd = Command::new(ohub);
    cmd.args(args)
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", ohub.display()))?;
    if let Some(text) = stdin_text {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    Ok(Captured {
        ok: out.status.success(),
        stdout: strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        stderr: strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    })
}

fn parse_hits(stdout: &str) -> Result<Vec<SearchHit>, String> {
    if stdout.contains("No repositories found") {
        return Ok(Vec::new());
    }
    let value = first_json(stdout, '[')?;
    let items = value.as_array().ok_or("unexpected search output")?;
    Ok(items
        .iter()
        .filter_map(|v| {
            let name = v.get("full_name")?.as_str()?.to_string();
            Some(SearchHit {
                full_name: name,
                description: v
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                stars: v.get("stargazers_count").and_then(Value::as_u64).unwrap_or(0),
            })
        })
        .collect())
}

fn asset_rank(name: &str) -> u8 {
    let n = name.to_lowercase();
    if n.ends_with(".msi") {
        0
    } else if n.ends_with(".exe") {
        1
    } else if n.ends_with(".zip") {
        2
    } else {
        3
    }
}

fn installable(name: &str) -> bool {
    let n = name.to_lowercase();
    [".msi", ".exe", ".zip", ".tar.gz", ".tgz", ".tar.xz", ".txz"]
        .iter()
        .any(|ext| n.ends_with(ext))
}

fn parse_assets(stdout: &str) -> Result<(String, Vec<AssetInfo>), String> {
    let value = first_json(stdout, '{')?;
    let tag = value
        .get("tag")
        .and_then(Value::as_str)
        .ok_or("the release has no tag")?
        .to_string();
    let mut assets: Vec<AssetInfo> = value
        .get("assets")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|a| {
                    let name = a.get("name")?.as_str()?.to_string();
                    let size = a.get("size").and_then(Value::as_u64).unwrap_or(0);
                    installable(&name).then_some(AssetInfo { name, size })
                })
                .collect()
        })
        .unwrap_or_default();
    assets.sort_by(|a, b| {
        asset_rank(&a.name)
            .cmp(&asset_rank(&b.name))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok((tag, assets))
}

fn install_command(dlg: &InstallDialog) -> Option<Vec<String>> {
    let asset = dlg.assets.get(dlg.selected)?;
    if !valid_repo(&dlg.repo) || !safe_arg(&asset.name) || !safe_arg(&dlg.tag) {
        return None;
    }
    if dlg.update {
        let mut args = strs(&["update", &dlg.repo, "--yes", "--asset", &asset.name]);
        if dlg.prerelease {
            args.push("--prerelease".into());
        }
        if dlg.interactive {
            args.push("--interactive".into());
        }
        if dlg.force {
            args.push("--force".into());
        }
        return Some(args);
    }
    let mut args = strs(&["install", &dlg.repo, "--yes", "--asset", &asset.name, "--version", &dlg.tag]);
    if dlg.portable && asset.name.to_lowercase().ends_with(".exe") {
        args.push("--portable".into());
    }
    if dlg.interactive {
        args.push("--interactive".into());
    }
    if dlg.force {
        args.push("--force".into());
    }
    Some(args)
}

fn pump<R: Read + Send + 'static>(
    mut reader: R,
    tx: Sender<Msg>,
    ctx: egui::Context,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let flush = |line: &mut Vec<u8>| {
            if !line.is_empty() {
                let text = strip_ansi(&String::from_utf8_lossy(line));
                if !text.trim().is_empty() {
                    let _ = tx.send(Msg::Line(text));
                    ctx.request_repaint();
                }
                line.clear();
            }
        };
        let mut buf = [0u8; 4096];
        let mut line: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for &b in &buf[..n] {
                        if b == b'\n' || b == b'\r' {
                            flush(&mut line);
                        } else {
                            line.push(b);
                        }
                    }
                }
            }
        }
        flush(&mut line);
    })
}

fn run_streaming(ohub: &Path, args: &[String], tx: &Sender<Msg>, ctx: &egui::Context) -> bool {
    let mut cmd = Command::new(ohub);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Msg::Line(format!("Could not start {}: {e}", ohub.display())));
            ctx.request_repaint();
            return false;
        }
    };
    let mut handles = Vec::new();
    if let Some(out) = child.stdout.take() {
        handles.push(pump(out, tx.clone(), ctx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        handles.push(pump(err, tx.clone(), ctx.clone()));
    }
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    for h in handles {
        let _ = h.join();
    }
    ok
}

fn section(ui: &mut egui::Ui, text: &str) {
    ui.add_space(14.0);
    ui.label(egui::RichText::new(text).strong().size(17.0));
    ui.add_space(4.0);
}

impl GuiApp {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let (ohub, found) = locate_ohub();
        let mut app = Self {
            ohub,
            tab: Tab::Installed,
            theme: ThemeChoice::System,
            applied_theme: ThemeChoice::System,
            uninstall_visible: false,
            rows: Vec::new(),
            install_input: String::new(),
            search_input: String::new(),
            hits: Vec::new(),
            search_error: None,
            add_repo: String::new(),
            add_folder: String::new(),
            token_input: String::new(),
            token_set: None,
            log: String::new(),
            status: String::new(),
            busy: false,
            confirm_uninstall: None,
            install: None,
            tx,
            rx,
        };
        if !found {
            app.status = "ohub.exe was not found next to ohub-gui.exe; falling back to PATH".into();
        }
        app.theme = load_theme();
        app.applied_theme = app.theme;
        ctx.set_theme(app.theme.preference());
        app.reload();
        app.refresh_token_status(ctx);
        app
    }

    fn reload(&mut self) {
        match load_rows() {
            Ok(rows) => self.rows = rows,
            Err(e) => self.status = format!("Could not read state: {e}"),
        }
    }

    fn refresh_token_status(&self, ctx: &egui::Context) {
        let ohub = self.ohub.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let stored = run_capture(&ohub, &strs(&["config", "get", "github_token"]), None)
                .map(|c| c.ok && c.stdout.contains("[stored]"))
                .unwrap_or(false);
            let _ = tx.send(Msg::TokenStatus(stored));
            ctx.request_repaint();
        });
    }

    fn drain(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Line(l) => {
                    self.log.push_str(&l);
                    self.log.push('\n');
                }
                Msg::JobDone(ok) => {
                    self.busy = false;
                    self.status = if ok {
                        "Done".into()
                    } else {
                        "Finished with errors, see the log below".into()
                    };
                    self.reload();
                }
                Msg::SearchDone(result) => {
                    self.busy = false;
                    match result {
                        Ok(hits) => {
                            self.status = format!("{} result(s)", hits.len());
                            self.search_error = None;
                            self.hits = hits;
                        }
                        Err(e) => {
                            self.status = "Search failed".into();
                            self.search_error = Some(e);
                        }
                    }
                }
                Msg::AssetsDone(repo, result) => {
                    if let Some(dlg) = self.install.as_mut() {
                        if dlg.repo == repo {
                            dlg.loading = false;
                            match result {
                                Ok((tag, assets)) => {
                                    dlg.error = if assets.is_empty() {
                                        Some(format!(
                                            "Release {tag} has no installable files (.exe, .msi, .zip, .tar.gz, .tar.xz)"
                                        ))
                                    } else {
                                        None
                                    };
                                    dlg.tag = tag;
                                    dlg.assets = assets;
                                    dlg.selected = 0;
                                }
                                Err(e) => {
                                    dlg.error = Some(e);
                                    dlg.assets.clear();
                                }
                            }
                        }
                    }
                }
                Msg::TokenStatus(stored) => self.token_set = Some(stored),
            }
        }
        if self.log.len() > MAX_LOG_CHARS {
            let mut cut = self.log.len() - MAX_LOG_CHARS / 2;
            while !self.log.is_char_boundary(cut) {
                cut += 1;
            }
            self.log.drain(..cut);
        }
    }

    fn start_job(&mut self, ctx: &egui::Context, title: &str, commands: Vec<Vec<String>>) {
        if self.busy || commands.is_empty() {
            return;
        }
        self.busy = true;
        self.status = title.to_string();
        self.log.push_str(&format!("\n== {title} ==\n"));
        let ohub = self.ohub.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut all_ok = true;
            for args in commands {
                let _ = tx.send(Msg::Line(format!("> ohub {}", args.join(" "))));
                ctx.request_repaint();
                if !run_streaming(&ohub, &args, &tx, &ctx) {
                    all_ok = false;
                }
            }
            let _ = tx.send(Msg::JobDone(all_ok));
            ctx.request_repaint();
        });
    }

    fn start_search(&mut self, ctx: &egui::Context, query: String) {
        if self.busy || query.trim().is_empty() {
            return;
        }
        self.busy = true;
        self.search_error = None;
        self.status = format!("Searching for {}", query.trim());
        let ohub = self.ohub.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut args = strs(&["--format", "json", "search", "--limit", "20", "--"]);
            args.push(query.trim().to_string());
            let result = match run_capture(&ohub, &args, None) {
                Ok(c) if !c.ok => Err(failure_text(&c)),
                Ok(c) => parse_hits(&c.stdout).map_err(|e| format!("{e}: {}", failure_text(&c))),
                Err(e) => Err(e),
            };
            let _ = tx.send(Msg::SearchDone(result));
            ctx.request_repaint();
        });
    }

    fn start_assets(&mut self, ctx: &egui::Context) {
        let Some(dlg) = self.install.as_mut() else {
            return;
        };
        dlg.loading = true;
        dlg.error = None;
        let repo = dlg.repo.clone();
        let prerelease = dlg.prerelease;
        let ohub = self.ohub.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut args = strs(&["--format", "json", "assets", &repo]);
            if prerelease {
                args.push("--prerelease".into());
            }
            let result = match run_capture(&ohub, &args, None) {
                Ok(c) if !c.ok => Err(failure_text(&c)),
                Ok(c) => parse_assets(&c.stdout).map_err(|e| format!("{e}: {}", failure_text(&c))),
                Err(e) => Err(e),
            };
            let _ = tx.send(Msg::AssetsDone(repo, result));
            ctx.request_repaint();
        });
    }

    fn start_token_job(&mut self, ctx: &egui::Context, token: Option<String>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = if token.is_some() {
            "Saving token".into()
        } else {
            "Removing token".into()
        };
        let ohub = self.ohub.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let input = match &token {
                Some(t) => format!("{t}\n"),
                None => "\n".to_string(),
            };
            let args = strs(&["config", "set", "github_token", "--stdin"]);
            let ok = match run_capture(&ohub, &args, Some(&input)) {
                Ok(c) if c.ok => {
                    let _ = tx.send(Msg::Line(
                        if token.is_some() { "GitHub token saved" } else { "GitHub token removed" }.to_string(),
                    ));
                    true
                }
                Ok(c) => {
                    let _ = tx.send(Msg::Line(format!("Token update failed: {}", failure_text(&c))));
                    false
                }
                Err(e) => {
                    let _ = tx.send(Msg::Line(format!("Token update failed: {e}")));
                    false
                }
            };
            let stored = run_capture(&ohub, &strs(&["config", "get", "github_token"]), None)
                .map(|c| c.ok && c.stdout.contains("[stored]"))
                .unwrap_or(false);
            let _ = tx.send(Msg::TokenStatus(stored));
            let _ = tx.send(Msg::JobDone(ok));
            ctx.request_repaint();
        });
    }

    fn open_install(&mut self, ctx: &egui::Context, repo: String, update: bool) {
        if !valid_repo(&repo) {
            self.status = "Enter the repository as owner/repo".into();
            return;
        }
        self.install = Some(InstallDialog {
            update,
            repo,
            tag: String::new(),
            assets: Vec::new(),
            selected: 0,
            loading: false,
            error: None,
            prerelease: false,
            portable: false,
            interactive: false,
            force: false,
        });
        self.start_assets(ctx);
    }

    fn run_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Update(repo) if valid_repo(&repo) => self.open_install(ctx, repo, true),
            Action::Update(repo) if safe_arg(&repo) => {
                let title = format!("Updating {repo}");
                self.start_job(ctx, &title, vec![strs(&["update", &repo, "--yes"])]);
            }
            Action::Uninstall(repo) if safe_arg(&repo) => {
                self.confirm_uninstall = Some(repo);
            }
            Action::OpenFolder(path) => {
                self.status = match folder_target(&path).and_then(|p| open_in_explorer(&p)) {
                    Ok(()) => format!("Opened {path}"),
                    Err(e) => e,
                };
            }
            Action::OpenInstall(repo) => self.open_install(ctx, repo, false),
            Action::AddRepo(repo, folder) if valid_repo(&repo) => {
                let mut args = strs(&["add", &repo, "--yes"]);
                if let Some(f) = folder.filter(|f| safe_arg(f)) {
                    args.push("--path".into());
                    args.push(f);
                }
                let title = format!("Adding {repo}");
                self.start_job(ctx, &title, vec![args]);
            }
            Action::AddFolder(folder, repo) if safe_arg(&folder) => {
                let mut args = strs(&["add", &folder, "--add-type", "folder", "--yes"]);
                if let Some(r) = repo.filter(|r| valid_repo(r)) {
                    args.push("--repo-arg".into());
                    args.push(r);
                }
                let title = format!("Adding folder {folder}");
                self.start_job(ctx, &title, vec![args]);
            }
            Action::SaveToken => {
                let token = self.token_input.trim().to_string();
                if valid_token(&token) {
                    self.token_input.clear();
                    self.start_token_job(ctx, Some(token));
                } else {
                    self.status = "That does not look like a GitHub token".into();
                }
            }
            Action::ClearToken => self.start_token_job(ctx, None),
            _ => self.status = "Refused: that value is not valid".into(),
        }
    }
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain();
        let spacing = egui::vec2(10.0, 9.0);
        if ctx.style().spacing.item_spacing != spacing {
            ctx.style_mut(|style| {
                style.spacing.item_spacing = spacing;
                style.spacing.button_padding = egui::vec2(14.0, 7.0);
                style.spacing.interact_size.y = 30.0;
            });
        }
        let busy = self.busy;
        let panel_fill = ctx.style().visuals.panel_fill;
        let mut action: Option<Action> = None;
        let mut check_all = false;
        let mut update_all = false;
        let mut refresh = false;
        let mut search = false;

        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::none()
                    .fill(panel_fill)
                    .inner_margin(egui::Margin::symmetric(20.0, 14.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("ObtainHub");
                    ui.add_space(20.0);
                    ui.selectable_value(&mut self.tab, Tab::Installed, "Installed");
                    ui.selectable_value(&mut self.tab, Tab::Install, "Find & install");
                    ui.selectable_value(&mut self.tab, Tab::AddExisting, "Add existing app");
                    ui.selectable_value(&mut self.tab, Tab::Settings, "Settings");
                    if busy {
                        ui.add_space(8.0);
                        ui.spinner();
                    }
                });
                ui.add_space(6.0);
                ui.label(&self.status);
            });

        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .min_height(110.0)
            .default_height(170.0)
            .frame(
                egui::Frame::none()
                    .fill(panel_fill)
                    .inner_margin(egui::Margin::symmetric(20.0, 12.0)),
            )
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("Log").strong());
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut text: &str = &self.log;
                        ui.add(
                            egui::TextEdit::multiline(&mut text)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY),
                        );
                    });
            });

        let tab = self.tab;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(panel_fill)
                    .inner_margin(egui::Margin::same(20.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match tab {
                        Tab::Installed => {
                            ui.horizontal(|ui| {
                                if ui.add_enabled(!busy, egui::Button::new("Refresh")).clicked() {
                                    refresh = true;
                                }
                                if ui
                                    .add_enabled(
                                        !busy && !self.rows.is_empty(),
                                        egui::Button::new("Check for updates"),
                                    )
                                    .clicked()
                                {
                                    check_all = true;
                                }
                                let outdated = self.rows.iter().filter(|r| r.update_available).count();
                                if ui
                                    .add_enabled(
                                        !busy && outdated > 0,
                                        egui::Button::new(format!("Update all ({outdated})")),
                                    )
                                    .clicked()
                                {
                                    update_all = true;
                                }
                            });
                            section(ui, "Installed apps");
                            if self.rows.is_empty() {
                                ui.label("Nothing is tracked yet. Use Find & install, or Add existing app.");
                            } else {
                                egui::Grid::new("apps")
                                    .striped(true)
                                    .num_columns(5)
                                    .spacing([22.0, 12.0])
                                    .show(ui, |ui| {
                                        ui.strong("Repository");
                                        ui.strong("Version");
                                        ui.strong("Status");
                                        ui.strong("");
                                        ui.strong("Location");
                                        ui.end_row();
                                        for row in &self.rows {
                                            ui.label(egui::RichText::new(&row.repo).strong());
                                            ui.label(&row.version);
                                            if row.update_available {
                                                let latest = row.latest.as_deref().unwrap_or("newer");
                                                ui.colored_label(AMBER, format!("update available: {latest}"));
                                            } else {
                                                ui.label("");
                                            }
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        !busy && row.update_available,
                                                        egui::Button::new("Update"),
                                                    )
                                                    .clicked()
                                                {
                                                    action = Some(Action::Update(row.repo.clone()));
                                                }
                                                if ui
                                                    .add_enabled(!row.path.is_empty(), egui::Button::new("Open folder"))
                                                    .clicked()
                                                {
                                                    action = Some(Action::OpenFolder(row.path.clone()));
                                                }
                                                if ui
                                                    .add_enabled(!busy, egui::Button::new("Uninstall"))
                                                    .clicked()
                                                {
                                                    action = Some(Action::Uninstall(row.repo.clone()));
                                                }
                                            });
                                            if row.path.is_empty() {
                                                ui.label(egui::RichText::new("location unknown").small().weak());
                                            } else {
                                                ui.label(egui::RichText::new(shorten_path(&row.path, 40)).small().weak())
                                                    .on_hover_text(&row.path);
                                            }
                                            ui.end_row();
                                        }
                                    });
                            }
                        }
                        Tab::Install => {
                            section(ui, "Install from GitHub");
                            ui.label("Type owner/repo, then pick the release file you want.");
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.install_input)
                                        .hint_text("owner/repo")
                                        .desired_width(300.0),
                                );
                                let can = !busy && valid_repo(self.install_input.trim());
                                if ui
                                    .add_enabled(can, egui::Button::new("Choose version and installer..."))
                                    .clicked()
                                {
                                    action = Some(Action::OpenInstall(self.install_input.trim().to_string()));
                                }
                            });

                            section(ui, "Search GitHub");
                            ui.horizontal(|ui| {
                                let edit = ui.add(
                                    egui::TextEdit::singleline(&mut self.search_input)
                                        .hint_text("app name")
                                        .desired_width(300.0),
                                );
                                let enter =
                                    edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                let can = !busy && !self.search_input.trim().is_empty();
                                if (ui.add_enabled(can, egui::Button::new("Search")).clicked() || enter) && can {
                                    search = true;
                                }
                            });
                            if let Some(err) = &self.search_error {
                                ui.add_space(6.0);
                                ui.colored_label(RED, format!("Search failed: {err}"));
                                if self.token_set != Some(true) {
                                    ui.label("Tip: GitHub limits searches without a token. Add one in Settings.");
                                }
                            }
                            ui.add_space(8.0);
                            for hit in &self.hits {
                                ui.horizontal(|ui| {
                                    if ui.add_enabled(!busy, egui::Button::new("Install...")).clicked() {
                                        action = Some(Action::OpenInstall(hit.full_name.clone()));
                                    }
                                    ui.label(egui::RichText::new(&hit.full_name).strong());
                                    ui.label(format!("{} stars", hit.stars));
                                });
                                if !hit.description.is_empty() {
                                    ui.small(&hit.description);
                                }
                                ui.add_space(8.0);
                            }
                        }
                        Tab::AddExisting => {
                            section(ui, "Track an app you already installed");
                            ui.label("ObtainHub will check this GitHub repository for new releases of the app.");
                            ui.add_space(10.0);
                            egui::Grid::new("add").num_columns(2).spacing([16.0, 12.0]).show(ui, |ui| {
                                ui.label("GitHub repository");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.add_repo)
                                        .hint_text("owner/repo")
                                        .desired_width(340.0),
                                );
                                ui.end_row();
                                ui.label("App folder (optional)");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.add_folder)
                                        .hint_text("C:\\Program Files\\MyApp")
                                        .desired_width(340.0),
                                );
                                ui.end_row();
                            });
                            ui.add_space(10.0);
                            let repo = self.add_repo.trim().to_string();
                            let folder = self.add_folder.trim().to_string();
                            let folder_opt = if folder.is_empty() { None } else { Some(folder.clone()) };
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(!busy && valid_repo(&repo), egui::Button::new("Track this repository"))
                                    .clicked()
                                {
                                    action = Some(Action::AddRepo(repo.clone(), folder_opt.clone()));
                                }
                                if ui
                                    .add_enabled(!busy && !folder.is_empty(), egui::Button::new("Track the folder"))
                                    .clicked()
                                {
                                    let linked = if valid_repo(&repo) { Some(repo.clone()) } else { None };
                                    action = Some(Action::AddFolder(folder.clone(), linked));
                                }
                            });
                            ui.add_space(8.0);
                            ui.small("Leave the folder empty to let ObtainHub find the app in Windows' installed programs.");
                        }
                        Tab::Settings => {
                            section(ui, "GitHub token");
                            ui.label("A personal access token raises GitHub's rate limit. No permissions are needed.");
                            ui.add_space(6.0);
                            match self.token_set {
                                Some(true) => ui.colored_label(egui::Color32::from_rgb(90, 190, 110), "A token is saved"),
                                Some(false) => ui.colored_label(AMBER, "No token saved"),
                                None => ui.label("Checking..."),
                            };
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.token_input)
                                        .password(true)
                                        .hint_text("ghp_... or github_pat_...")
                                        .desired_width(340.0),
                                );
                                if ui
                                    .add_enabled(!busy && !self.token_input.trim().is_empty(), egui::Button::new("Save"))
                                    .clicked()
                                {
                                    action = Some(Action::SaveToken);
                                }
                                if ui
                                    .add_enabled(!busy && self.token_set == Some(true), egui::Button::new("Remove"))
                                    .clicked()
                                {
                                    action = Some(Action::ClearToken);
                                }
                            });
                            ui.add_space(8.0);
                            ui.small("The token is stored in Windows Credential Manager by ohub.exe. It is never written to the log.");
                            section(ui, "Appearance");
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut self.theme, ThemeChoice::System, "System");
                                ui.radio_value(&mut self.theme, ThemeChoice::Light, "Light");
                                ui.radio_value(&mut self.theme, ThemeChoice::Dark, "Dark");
                            });
                            section(ui, "About");
                            ui.label(format!("ohub: {}", self.ohub.display()));
                        }
                    });
            });

        let mut confirmed: Option<String> = None;
        let mut cancelled = false;
        if let Some(repo) = self.confirm_uninstall.clone() {
            egui::Window::new("Confirm uninstall")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!("Uninstall {repo}?"));
                    ui.add_space(8.0);
                    ui.radio_value(&mut self.uninstall_visible, false, "Uninstall in the background (silent)");
                    ui.radio_value(&mut self.uninstall_visible, true, "Show the uninstaller window");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Uninstall").clicked() {
                            confirmed = Some(repo.clone());
                        }
                        if ui.button("Cancel").clicked() {
                            cancelled = true;
                        }
                    });
                });
        }

        let mut install_cmd: Option<Vec<String>> = None;
        let mut install_close = false;
        let mut install_reload = false;
        if let Some(dlg) = self.install.as_mut() {
            let title = format!("{} {}", if dlg.update { "Update" } else { "Install" }, dlg.repo);
            egui::Window::new(title)
                .collapsible(false)
                .resizable(true)
                .default_width(560.0)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.add_space(4.0);
                    if dlg.loading {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Loading release files...");
                        });
                    }
                    if let Some(err) = &dlg.error {
                        ui.colored_label(RED, err);
                    }
                    if !dlg.assets.is_empty() {
                        ui.label(egui::RichText::new(format!("Release {}", dlg.tag)).strong());
                        ui.add_space(6.0);
                        egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                            for (i, a) in dlg.assets.iter().enumerate() {
                                ui.radio_value(
                                    &mut dlg.selected,
                                    i,
                                    format!("{}   ({})", a.name, human_size(a.size)),
                                );
                            }
                        });
                        if let Some(a) = dlg.assets.get(dlg.selected) {
                            let n = a.name.to_lowercase();
                            ui.add_space(6.0);
                            if n.ends_with(".msi") {
                                ui.small("An .msi is run as an installer. Windows will ask for administrator rights.");
                            } else if n.ends_with(".exe") && dlg.update {
                                ui.small("An .exe is run as an installer. Windows will ask for administrator rights.");
                            } else if n.ends_with(".exe") {
                                ui.small("An .exe is run as an installer unless you tick the portable option.");
                            } else {
                                ui.small("An archive is unpacked into ObtainHub's own folder as a portable app.");
                            }
                        }
                    }
                    ui.add_space(10.0);
                    if ui.checkbox(&mut dlg.prerelease, "Include pre-releases").changed() {
                        install_reload = true;
                    }
                    if !dlg.update {
                        ui.checkbox(&mut dlg.portable, "Keep an .exe as a portable app (do not run it)");
                    }
                    ui.add_space(4.0);
                    ui.label("How to run the installer");
                    ui.radio_value(&mut dlg.interactive, false, "In the background (silent)");
                    ui.radio_value(&mut dlg.interactive, true, "Show the installer window");
                    ui.add_space(4.0);
                    if dlg.update {
                        ui.checkbox(&mut dlg.force, "Reinstall even if this version is already installed");
                    } else {
                        ui.checkbox(&mut dlg.force, "Reinstall even if ObtainHub already has this app");
                    }
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        let ready = !busy && !dlg.loading && !dlg.assets.is_empty();
                        let label = if dlg.update { "Update" } else { "Install" };
                        if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
                            install_cmd = install_command(dlg);
                        }
                        if ui.button("Cancel").clicked() {
                            install_close = true;
                        }
                    });
                });
        }

        if self.theme != self.applied_theme {
            self.applied_theme = self.theme;
            ctx.set_theme(self.theme.preference());
            save_theme(self.theme);
        }
        if refresh {
            self.reload();
        }
        if check_all {
            let commands: Vec<Vec<String>> = self
                .rows
                .iter()
                .filter(|r| safe_arg(&r.repo))
                .map(|r| strs(&["check", &r.repo, "--outdated-only"]))
                .collect();
            self.start_job(ctx, "Checking for updates", commands);
        }
        if update_all {
            let commands: Vec<Vec<String>> = self
                .rows
                .iter()
                .filter(|r| r.update_available && safe_arg(&r.repo))
                .map(|r| strs(&["update", &r.repo, "--yes"]))
                .collect();
            self.start_job(ctx, "Updating all", commands);
        }
        if search {
            let query = self.search_input.clone();
            self.start_search(ctx, query);
        }
        if let Some(a) = action {
            self.run_action(ctx, a);
        }
        if install_reload {
            self.start_assets(ctx);
        }
        if let Some(cmd) = install_cmd {
            self.install = None;
            let verb = if cmd.first().map(String::as_str) == Some("update") { "Updating" } else { "Installing" };
            let title = format!("{verb} {}", cmd.get(1).cloned().unwrap_or_default());
            self.start_job(ctx, &title, vec![cmd]);
        }
        if install_close {
            self.install = None;
        }
        if cancelled {
            self.confirm_uninstall = None;
        }
        if let Some(repo) = confirmed {
            self.confirm_uninstall = None;
            let title = format!("Uninstalling {repo}");
            let mut args = strs(&["uninstall", &repo, "--yes"]);
            if self.uninstall_visible {
                args.push("--interactive".into());
            }
            self.start_job(ctx, &title, vec![args]);
        }
    }
}

fn main() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([640.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "ObtainHub",
        options,
        Box::new(|cc| Ok(Box::new(GuiApp::new(&cc.egui_ctx)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(assets: &[&str]) -> InstallDialog {
        InstallDialog {
            update: false,
            repo: "o/r".into(),
            tag: "v1.0".into(),
            assets: assets
                .iter()
                .map(|n| AssetInfo { name: n.to_string(), size: 1 })
                .collect(),
            selected: 0,
            loading: false,
            error: None,
            prerelease: false,
            portable: false,
            interactive: false,
            force: false,
        }
    }

    #[test]
    fn valid_repo_rejects_options_and_extra_segments() {
        assert!(valid_repo("owner/repo"));
        assert!(valid_repo("a-b_c.d/e.f"));
        assert!(!valid_repo("--yes/repo"));
        assert!(!valid_repo("owner/--repo"));
        assert!(!valid_repo("owner/repo/extra"));
        assert!(!valid_repo("owner"));
        assert!(!valid_repo("own er/repo"));
    }

    #[test]
    fn safe_arg_blocks_leading_dash_and_control_chars() {
        assert!(safe_arg("Mozilla Firefox"));
        assert!(!safe_arg("-rf"));
        assert!(!safe_arg(""));
        assert!(!safe_arg("a\nb"));
    }

    #[test]
    fn token_check_rejects_spaces_and_short_values() {
        assert!(valid_token("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(!valid_token("short"));
        assert!(!valid_token("ghp_abcdefghijklmnop qrstuvwxyz"));
    }

    #[test]
    fn strip_ansi_removes_colour_codes() {
        assert_eq!(strip_ansi("\u{1b}[32mok\u{1b}[0m done"), "ok done");
    }

    #[test]
    fn parse_hits_skips_log_lines_before_the_json() {
        let out = "\u{1b}[32m INFO\u{1b}[0m Searching for: x\n[\n  {\"full_name\":\"a/b\",\"description\":null,\"stargazers_count\":5}\n]\n";
        let hits = parse_hits(out).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].full_name, "a/b");
        assert_eq!(hits[0].stars, 5);
        assert!(parse_hits("No repositories found for 'x'.").unwrap().is_empty());
        assert!(parse_hits("garbage").is_err());
    }

    #[test]
    fn parse_assets_keeps_installable_files_and_prefers_msi() {
        let out = "{\"tag\":\"v2\",\"prerelease\":false,\"assets\":[{\"name\":\"a.zip\",\"size\":3},{\"name\":\"a.sha256\",\"size\":1},{\"name\":\"a.exe\",\"size\":2},{\"name\":\"a.msi\",\"size\":9}]}";
        let (tag, assets) = parse_assets(out).unwrap();
        assert_eq!(tag, "v2");
        let names: Vec<&str> = assets.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["a.msi", "a.exe", "a.zip"]);
    }

    #[test]
    fn install_command_pins_asset_and_release() {
        let mut d = dialog(&["setup.exe", "app.zip"]);
        let args = install_command(&d).unwrap();
        assert_eq!(
            args,
            strs(&["install", "o/r", "--yes", "--asset", "setup.exe", "--version", "v1.0"])
        );
        d.portable = true;
        d.force = true;
        let args = install_command(&d).unwrap();
        assert!(args.contains(&"--portable".to_string()));
        assert!(args.contains(&"--force".to_string()));
        d.selected = 1;
        assert!(!install_command(&d).unwrap().contains(&"--portable".to_string()));
    }

    #[test]
    fn update_command_uses_update_and_the_chosen_asset() {
        let mut d = dialog(&["setup.exe"]);
        d.update = true;
        d.portable = true;
        assert_eq!(
            install_command(&d).unwrap(),
            strs(&["update", "o/r", "--yes", "--asset", "setup.exe"])
        );
        d.force = true;
        d.prerelease = true;
        let args = install_command(&d).unwrap();
        assert!(args.contains(&"--force".to_string()));
        assert!(args.contains(&"--prerelease".to_string()));
        assert!(!args.contains(&"--portable".to_string()));
    }

    #[test]
    fn install_command_refuses_option_like_names() {
        let d = dialog(&["--evil.exe"]);
        assert!(install_command(&d).is_none());
    }

    #[test]
    fn folder_target_rejects_empty_relative_and_missing_paths() {
        assert!(folder_target("").is_err());
        assert!(folder_target("   ").is_err());
        assert!(folder_target("relative/dir").is_err());
        assert!(folder_target("--help").is_err());
        let here = std::env::current_dir().unwrap();
        assert!(folder_target(&here.to_string_lossy()).is_ok());
    }

    #[test]
    fn row_from_reads_the_install_path() {
        let v: Value = serde_json::from_str(r#"{"repo":"a/b","install_path":"D:/Apps/b"}"#).unwrap();
        assert_eq!(row_from(&v).path, "D:/Apps/b");
    }

    #[test]
    fn uninstaller_names_are_recognised_but_real_apps_are_not() {
        for name in ["unins000", "Uninstall", "uninstaller", "Uninstall Foo", "app-uninstall"] {
            assert!(is_uninstaller_name(name), "{name}");
        }
        for name in ["unison", "irori-app/irori", "setup", ""] {
            assert!(!is_uninstaller_name(name), "{name}");
        }
    }

    #[test]
    fn shorten_path_keeps_the_ends_and_the_limit() {
        let long = "C:\\Users\\Gamer\\AppData\\Roaming\\ObtainHub\\repos\\o\\r";
        let short = shorten_path(long, 30);
        assert_eq!(short.chars().count(), 30);
        assert!(short.starts_with("C:\\Users\\G"));
        assert!(short.ends_with("o\\r"));
        assert_eq!(shorten_path("C:\\a", 30), "C:\\a");
    }

    #[test]
    fn theme_keys_round_trip_and_default_to_system() {
        for t in [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark] {
            assert!(ThemeChoice::from_key(t.key()) == t);
        }
        assert!(ThemeChoice::from_key("nonsense") == ThemeChoice::System);
    }

    #[test]
    fn row_from_tolerates_missing_fields() {
        let v: Value = serde_json::from_str(r#"{"repo":"a/b"}"#).unwrap();
        let r = row_from(&v);
        assert_eq!(r.repo, "a/b");
        assert!(!r.update_available);
        assert!(r.latest.is_none());
    }
}
