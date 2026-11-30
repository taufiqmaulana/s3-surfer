//! egui front-end. All network work runs on a tokio runtime; results come back
//! through an mpsc channel and are drained at the start of every frame.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use eframe::egui::{self, Align, Key, Layout, RichText, Sense};
use egui_extras::{Column, TableBuilder};

use crate::config::{self, Config, Store};
use crate::s3::{Cancelled, Entry, S3, Transfer, fmt_time, human_size, safe_local_path};

// ----------------------------------------------------------------------------- types

enum Msg {
    Buckets { conn: u64, list: Vec<String> },
    Page { generation: u64, entries: Vec<Entry> },
    ListDone { generation: u64 },
    ListErr { generation: u64, err: String },
    OpDone { status: String, refresh: bool },
    OpFailed { err: String, refresh: bool, cancelled: bool },
    Info { title: String, text: String },
    Copy { text: String, status: String },
}

#[derive(Clone)]
struct Notifier {
    tx: mpsc::Sender<Msg>,
    ctx: egui::Context,
}

impl Notifier {
    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SortCol {
    Name,
    Size,
    Modified,
    Kind,
}

#[derive(Clone)]
enum Action {
    Open,
    Download,
    Delete,
    CopyKey,
    Presign,
    Rename,
    Properties,
    Up,
    Back,
    Forward,
    Refresh,
    UploadFiles,
    UploadFolder,
    NewFolder,
    SelectAll,
    Connections,
    SwitchConnection(String),
    Disconnect,
}

enum Dialog {
    None,
    Info { title: String, text: String },
    ConfirmDelete(Vec<Entry>),
    ConfirmOverwrite { names: Vec<String>, then: Pending },
    Input { title: String, label: String, value: String, kind: InputKind },
    Connections(Manager),
}

/// Working copy of the connection profiles while the manager dialog is open.
/// Nothing is written until the user saves.
struct Manager {
    /// (name when the dialog opened - `None` for new profiles, edited profile)
    items: Vec<(Option<String>, Config)>,
    sel: usize,
    error: Option<String>,
    /// set by the button pressed: connect to the selected profile after saving
    connect: bool,
}

enum Pending {
    UploadFiles(Vec<PathBuf>),
    UploadFolder(PathBuf),
    Rename { src: String, dst: String },
}

enum InputKind {
    NewFolder,
    Rename(Entry),
    Presign(Vec<Entry>),
}

enum Outcome {
    Keep,
    Close,
    Confirm,
}

// ----------------------------------------------------------------------------- app

pub struct App {
    rt: tokio::runtime::Runtime,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    ctx: egui::Context,

    store: Store,
    /// the active connection (empty name when disconnected)
    cfg: Config,
    /// bumped on every (re)connect so late bucket lists from an old connection are ignored
    conn_gen: u64,
    s3: Option<Arc<S3>>,

    buckets: Vec<String>,
    bucket: String,
    prefix: String,
    path_edit: String,
    back: Vec<(String, String)>,
    forward: Vec<(String, String)>,

    entries: Vec<Entry>,
    view: Vec<usize>,
    view_dirty: bool,
    selected: HashSet<String>,
    anchor: Option<String>,
    filter: String,
    sort: SortCol,
    sort_desc: bool,

    loading: bool,
    generation: Arc<AtomicU64>,
    status: String,
    transfer: Option<Arc<Transfer>>,
    dialog: Dialog,
    start_at: Option<(String, String)>,
}

/// Parse `s3://bucket/prefix` (or `bucket/prefix`) from the command line.
fn parse_location(arg: &str) -> Option<(String, String)> {
    let rest = arg.strip_prefix("s3://").unwrap_or(arg);
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    (!bucket.is_empty()).then(|| (bucket.to_string(), prefix.to_string()))
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = mpsc::channel();
        let store = config::load_store();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let mut app = Self {
            rt,
            tx,
            rx,
            ctx: cc.egui_ctx.clone(),
            store,
            cfg: Config::default(),
            conn_gen: 0,
            s3: None,
            buckets: Vec::new(),
            bucket: String::new(),
            prefix: String::new(),
            path_edit: String::new(),
            back: Vec::new(),
            forward: Vec::new(),
            entries: Vec::new(),
            view: Vec::new(),
            view_dirty: false,
            selected: HashSet::new(),
            anchor: None,
            filter: String::new(),
            sort: SortCol::Name,
            sort_desc: false,
            loading: false,
            generation: Arc::new(AtomicU64::new(0)),
            status: "Ready".into(),
            transfer: None,
            dialog: Dialog::None,
            start_at: std::env::args().nth(1).and_then(|a| parse_location(&a)),
        };
        cc.egui_ctx.set_theme(theme_from_str(&app.store.theme));
        match app.store.initial().cloned() {
            Some(c) if c.is_complete() => app.connect_to(c),
            other => app.open_manager(other.map(|c| c.name).as_deref()),
        }
        app
    }

    fn set_theme(&mut self, pref: egui::ThemePreference) {
        self.ctx.set_theme(pref);
        self.store.theme = theme_to_str(pref).into();
        if let Err(e) = self.store.save() {
            self.show_error("Could not save theme", e);
        }
    }

    fn notifier(&self) -> Notifier {
        Notifier { tx: self.tx.clone(), ctx: self.ctx.clone() }
    }

    fn show_error(&mut self, title: &str, err: impl std::fmt::Display) {
        let text = err.to_string();
        self.status = format!("{title}: {}", text.lines().next().unwrap_or(""));
        self.dialog = Dialog::Info { title: title.into(), text };
    }

    // ------------------------------------------------------------------ connection

    /// Drop everything tied to the current connection and invalidate in-flight listings.
    fn reset_browser(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.conn_gen += 1;
        self.s3 = None;
        self.buckets.clear();
        self.bucket.clear();
        self.prefix.clear();
        self.path_edit.clear();
        self.back.clear();
        self.forward.clear();
        self.entries.clear();
        self.view.clear();
        self.selected.clear();
        self.anchor = None;
        self.filter.clear();
        self.view_dirty = true;
        self.loading = false;
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title("S3 Browser".into()));
    }

    fn disconnect(&mut self) {
        self.reset_browser();
        self.cfg = Config::default();
        self.status = "Not connected".into();
    }

    fn connect_to(&mut self, cfg: Config) {
        if self.transfer.is_some() {
            self.dialog = Dialog::Info {
                title: "Busy".into(),
                text: "Wait for the running operation to finish (or cancel it) before switching connections.".into(),
            };
            return;
        }
        self.reset_browser();
        self.cfg = cfg;
        if self.store.last != self.cfg.name {
            self.store.last = self.cfg.name.clone();
            if let Err(e) = self.store.save() {
                self.show_error("Could not save connections", e);
            }
        }
        let s3 = match S3::new(&self.cfg) {
            Ok(s) => Arc::new(s),
            Err(e) => return self.show_error("Connection error", format!("{e:#}")),
        };
        self.s3 = Some(s3.clone());
        self.status = format!("Connecting to {} ({}) ...", self.cfg.name, self.cfg.url);
        let (n, conn) = (self.notifier(), self.conn_gen);
        // Listing buckets is often not permitted; fall back to the configured bucket.
        self.rt.spawn(async move { n.send(Msg::Buckets { conn, list: s3.list_buckets().await.unwrap_or_default() }) });
    }

    fn switch_connection(&mut self, name: &str) {
        match self.store.get(name).cloned() {
            Some(c) if c.is_complete() => self.connect_to(c),
            Some(c) => self.open_manager(Some(&c.name)),
            None => {}
        }
    }

    fn open_manager(&mut self, select: Option<&str>) {
        let mut items: Vec<(Option<String>, Config)> =
            self.store.connections.iter().map(|c| (Some(c.name.clone()), c.clone())).collect();
        if items.is_empty() {
            items.push((None, Config::new_named("New connection")));
        }
        let want = select.unwrap_or(&self.cfg.name);
        let sel = items.iter().position(|(_, c)| c.name == want).unwrap_or(0);
        self.dialog = Dialog::Connections(Manager { items, sel, error: None, connect: false });
    }

    /// Commit the manager's working copy to the store, then reconnect if needed.
    fn save_manager(&mut self, mut m: Manager) {
        for (_, c) in &mut m.items {
            c.name = c.name.trim().to_string();
        }
        let list: Vec<Config> = m.items.iter().map(|(_, c)| c.clone()).collect();
        let error = match config::validate_names(&list) {
            Err(e) => Some(e),
            Ok(()) if m.connect && !list[m.sel].is_complete() => {
                Some("Endpoint URL, access key and secret key are required to connect.".into())
            }
            Ok(()) => None,
        };
        if let Some(e) = error {
            m.error = Some(e);
            self.dialog = Dialog::Connections(m);
            return;
        }
        let renamed = |old: &str| {
            m.items.iter().find(|(o, _)| o.as_deref() == Some(old)).map(|(_, c)| c.clone())
        };
        self.store.last = renamed(&self.store.last).map(|c| c.name).unwrap_or_default();
        let active = (!self.cfg.name.is_empty()).then(|| renamed(&self.cfg.name));
        self.store.connections = list;

        let target = if m.connect {
            Some(m.items[m.sel].1.clone())
        } else {
            match active {
                // the active profile was deleted
                Some(None) => {
                    self.disconnect();
                    None
                }
                // settings of the active profile changed: reconnect, a rename alone does not need it
                Some(Some(c)) if Config { name: c.name.clone(), ..self.cfg.clone() } != c => Some(c),
                Some(Some(c)) => {
                    self.cfg.name = c.name;
                    None
                }
                None => None,
            }
        };
        if let Err(e) = self.store.save() {
            self.show_error("Could not save connections", e);
        }
        match target {
            Some(c) if c.is_complete() => self.connect_to(c),
            Some(_) => self.disconnect(),
            None => self.status = format!("Saved {} connection(s)", self.store.connections.len()),
        }
    }

    fn on_buckets(&mut self, mut list: Vec<String>) {
        let default = self.cfg.bucket.trim().to_string();
        // a location given on the command line wins over the configured default bucket
        let (start, prefix) = self.start_at.take().unwrap_or_else(|| {
            let b = if default.is_empty() { list.first().cloned().unwrap_or_default() } else { default.clone() };
            (b, String::new())
        });
        for b in [&default, &start] {
            if !b.is_empty() && !list.contains(b) {
                list.push(b.clone());
            }
        }
        list.sort();
        self.buckets = list;
        self.back.clear();
        self.forward.clear();
        if start.is_empty() {
            self.status = "Connected. No bucket configured - set a default bucket in File > Connections.".into();
        } else {
            self.bucket = start;
            self.prefix = prefix;
            self.load();
        }
    }

    // ------------------------------------------------------------------ navigation

    fn navigate(&mut self, bucket: String, prefix: String) {
        if bucket.is_empty() {
            return;
        }
        if (&bucket, &prefix) != (&self.bucket, &self.prefix) {
            self.back.push((self.bucket.clone(), self.prefix.clone()));
            self.forward.clear();
        }
        self.bucket = bucket;
        self.prefix = prefix;
        self.filter.clear();
        self.load();
    }

    fn go_back(&mut self) {
        if let Some(loc) = self.back.pop() {
            self.forward.push((self.bucket.clone(), self.prefix.clone()));
            (self.bucket, self.prefix) = loc;
            self.load();
        }
    }

    fn go_forward(&mut self) {
        if let Some(loc) = self.forward.pop() {
            self.back.push((self.bucket.clone(), self.prefix.clone()));
            (self.bucket, self.prefix) = loc;
            self.load();
        }
    }

    fn go_up(&mut self) {
        if self.prefix.is_empty() {
            return;
        }
        let p = self.prefix.strip_suffix('/').unwrap_or(&self.prefix);
        let parent = p.rfind('/').map(|i| p[..=i].to_string()).unwrap_or_default();
        self.navigate(self.bucket.clone(), parent);
    }

    fn load(&mut self) {
        let Some(s3) = self.s3.clone() else { return };
        if self.bucket.is_empty() {
            return;
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.entries.clear();
        self.view.clear();
        self.selected.clear();
        self.anchor = None;
        self.view_dirty = true;
        self.loading = true;
        self.path_edit = self.prefix.clone();
        self.status = format!("Loading s3://{}/{} ...", self.bucket, self.prefix);
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "S3 Browser - {} - s3://{}/{}",
            self.cfg.name, self.bucket, self.prefix
        )));

        let (n, current) = (self.notifier(), self.generation.clone());
        let (bucket, prefix) = (self.bucket.clone(), self.prefix.clone());
        self.rt.spawn(async move {
            let res = s3
                .list_dir(&bucket, &prefix, |entries| {
                    if current.load(Ordering::SeqCst) != generation {
                        return false;
                    }
                    n.send(Msg::Page { generation, entries });
                    true
                })
                .await;
            n.send(match res {
                Ok(()) => Msg::ListDone { generation },
                Err(e) => Msg::ListErr { generation, err: format!("{e:#}") },
            });
        });
    }

    fn is_current(&self, generation: u64) -> bool {
        generation == self.generation.load(Ordering::SeqCst)
    }

    // ------------------------------------------------------------------ messages

    fn drain(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Buckets { conn, list } if conn == self.conn_gen => self.on_buckets(list),
                Msg::Page { generation, entries } if self.is_current(generation) => {
                    self.entries.extend(entries);
                    self.view_dirty = true;
                    self.status = format!("Loading... {} items", self.entries.len());
                }
                Msg::ListDone { generation } if self.is_current(generation) => {
                    self.loading = false;
                    self.status = format!("s3://{}/{}", self.bucket, self.prefix);
                }
                Msg::ListErr { generation, err } if self.is_current(generation) => {
                    self.loading = false;
                    self.show_error("Listing failed", err);
                }
                Msg::OpDone { status, refresh } => {
                    self.transfer = None;
                    self.status = status;
                    if refresh {
                        self.load();
                    }
                }
                Msg::OpFailed { err, refresh, cancelled } => {
                    self.transfer = None;
                    if cancelled {
                        self.status = "Cancelled.".into();
                    } else {
                        self.show_error("Operation failed", err);
                    }
                    if refresh {
                        self.load();
                    }
                }
                Msg::Info { title, text } => {
                    self.status = "Ready".into();
                    self.dialog = Dialog::Info { title, text };
                }
                Msg::Copy { text, status } => {
                    self.ctx.copy_text(text);
                    self.status = status;
                }
                _ => {} // stale listing results or bucket lists from a previous connection
            }
        }
    }

    // ------------------------------------------------------------------ view

    fn rebuild_view(&mut self) {
        let flt = self.filter.trim().to_lowercase();
        let mut view: Vec<usize> = (0..self.entries.len())
            .filter(|&i| flt.is_empty() || self.entries[i].name.to_lowercase().contains(&flt))
            .collect();
        let (col, desc, entries) = (self.sort, self.sort_desc, &self.entries);
        view.sort_by(|&a, &b| {
            let (a, b) = (&entries[a], &entries[b]);
            // folders always first
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let o = match col {
                    SortCol::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    SortCol::Size => a.size.cmp(&b.size),
                    SortCol::Modified => a.modified.cmp(&b.modified),
                    SortCol::Kind => a.kind.to_lowercase().cmp(&b.kind.to_lowercase()),
                };
                if desc { o.reverse() } else { o }
            })
        });
        self.view = view;
        self.view_dirty = false;
    }

/// Entries in display order. Bounds-checked: `view` is rebuilt lazily, so never index blindly.
    fn view_entries(&self) -> impl Iterator<Item = &Entry> {
        self.view.iter().filter_map(|&i| self.entries.get(i))
    }

    fn selected_entries(&self) -> Vec<Entry> {
        self.view_entries().filter(|e| self.selected.contains(&e.key)).cloned().collect()
    }

    fn summary(&self) -> String {
        let dirs = self.entries.iter().filter(|e| e.is_dir).count();
        let files = self.entries.len() - dirs;
        let total: u64 = self.entries.iter().map(|e| e.size).sum();
        let mut s = format!("{dirs} folders, {files} files ({})", human_size(total));
        let sel = self.selected_entries();
        if !sel.is_empty() {
            s += &format!("  |  {} selected ({})", sel.len(), human_size(sel.iter().map(|e| e.size).sum()));
        }
        s
    }

    fn clashes(&self, names: &[String]) -> Vec<String> {
        names.iter().filter(|n| self.entries.iter().any(|e| &e.name == *n)).cloned().collect()
    }

    // ------------------------------------------------------------------ operations

    /// Run a long operation with progress + cancel. Only one at a time.
    fn start_op<F, Fut>(&mut self, refresh: bool, f: F)
    where
        F: FnOnce(Arc<S3>, Arc<Transfer>) -> Fut,
        Fut: Future<Output = anyhow::Result<String>> + Send + 'static,
    {
        if self.transfer.is_some() {
            self.dialog = Dialog::Info { title: "Busy".into(), text: "Another operation is still running.".into() };
            return;
        }
        let Some(s3) = self.s3.clone() else { return };
        let t = Arc::new(Transfer::default());
        self.transfer = Some(t.clone());
        let fut = f(s3, t);
        let n = self.notifier();
        self.rt.spawn(async move {
            n.send(match fut.await {
                Ok(status) => Msg::OpDone { status, refresh },
                Err(e) => Msg::OpFailed { cancelled: e.is::<Cancelled>(), err: format!("{e:#}"), refresh },
            })
        });
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Open => self.open_selected(),
            Action::Download => self.download_selected(),
            Action::Delete => {
                let sel = self.selected_entries();
                if !sel.is_empty() {
                    self.dialog = Dialog::ConfirmDelete(sel);
                }
            }
            Action::CopyKey => {
                let text: Vec<String> = self.selected_entries().iter().map(|e| format!("s3://{}/{}", self.bucket, e.key)).collect();
                if !text.is_empty() {
                    self.ctx.copy_text(text.join("\n"));
                    self.status = "Copied to clipboard".into();
                }
            }
            Action::Presign => {
                let files: Vec<Entry> = self.selected_entries().into_iter().filter(|e| !e.is_dir).collect();
                if !files.is_empty() {
                    self.dialog = Dialog::Input {
                        title: "Presigned URL".into(),
                        label: "Valid for how many hours? (max 168)".into(),
                        value: "24".into(),
                        kind: InputKind::Presign(files),
                    };
                }
            }
            Action::Rename => match self.selected_entries().as_slice() {
                [e] if !e.is_dir => {
                    self.dialog = Dialog::Input {
                        title: "Rename".into(),
                        label: "New name:".into(),
                        value: e.name.clone(),
                        kind: InputKind::Rename(e.clone()),
                    }
                }
                _ => {
                    self.dialog = Dialog::Info { title: "Rename".into(), text: "Select a single file to rename.".into() }
                }
            },
            Action::Properties => self.properties(),
            Action::Up => self.go_up(),
            Action::Back => self.go_back(),
            Action::Forward => self.go_forward(),
            Action::Refresh => self.load(),
            Action::UploadFiles => {
                if self.bucket.is_empty() {
                    return;
                }
                if let Some(files) = rfd::FileDialog::new().set_title("Upload files").pick_files() {
                    let names: Vec<String> = files.iter().map(|p| file_name(p)).collect();
                    self.with_overwrite_check(names, Pending::UploadFiles(files));
                }
            }
            Action::UploadFolder => {
                if self.bucket.is_empty() {
                    return;
                }
                if let Some(dir) = rfd::FileDialog::new().set_title("Upload folder").pick_folder() {
                    self.with_overwrite_check(vec![file_name(&dir)], Pending::UploadFolder(dir));
                }
            }
            Action::NewFolder => {
                if !self.bucket.is_empty() {
                    self.dialog = Dialog::Input {
                        title: "New folder".into(),
                        label: "Folder name:".into(),
                        value: String::new(),
                        kind: InputKind::NewFolder,
                    };
                }
            }
            Action::SelectAll => {
                self.selected = self.view_entries().map(|e| e.key.clone()).collect();
            }
            Action::Connections => self.open_manager(None),
            Action::SwitchConnection(name) => self.switch_connection(&name),
            Action::Disconnect => {
                if self.transfer.is_some() {
                    self.dialog = Dialog::Info { title: "Busy".into(), text: "Another operation is still running.".into() };
                } else {
                    self.disconnect();
                }
            }
        }
    }

    fn with_overwrite_check(&mut self, names: Vec<String>, then: Pending) {
        let clash = self.clashes(&names);
        if clash.is_empty() {
            self.run_pending(then);
        } else {
            self.dialog = Dialog::ConfirmOverwrite { names: clash, then };
        }
    }

    fn run_pending(&mut self, p: Pending) {
        let (bucket, prefix) = (self.bucket.clone(), self.prefix.clone());
        match p {
            Pending::UploadFiles(files) => {
                let jobs: Vec<(PathBuf, String)> = files.into_iter().map(|p| { let k = format!("{prefix}{}", file_name(&p)); (p, k) }).collect();
                self.start_op(true, move |s3, t| async move { upload_jobs(&s3, &bucket, jobs, &t).await });
            }
            Pending::UploadFolder(root) => {
                self.start_op(true, move |s3, t| async move {
                    t.set_label("Scanning folder...");
                    let base = format!("{prefix}{}/", file_name(&root));
                    let r = root.clone();
                    let files = tokio::task::spawn_blocking(move || walk_dir(&r)).await??;
                    if files.is_empty() {
                        s3.mkdir(&bucket, &base).await?;
                        return Ok(format!("Created empty folder {base}"));
                    }
                    let jobs = files
                        .into_iter()
                        .map(|p| {
                            let rel = p.strip_prefix(&root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                            (p, format!("{base}{rel}"))
                        })
                        .collect();
                    upload_jobs(&s3, &bucket, jobs, &t).await
                });
            }
            Pending::Rename { src, dst } => {
                self.start_op(true, move |s3, t| async move {
                    t.set_label(format!("Renaming to {dst} ..."));
                    s3.copy(&bucket, &src, &dst).await?;
                    s3.delete_keys(&bucket, &[src]).await?;
                    Ok(format!("Renamed to {dst}"))
                });
            }
        }
    }

    fn open_selected(&mut self) {
        let sel = self.selected_entries();
        let [e] = sel.as_slice() else { return };
        if e.is_dir {
            return self.navigate(self.bucket.clone(), e.key.clone());
        }
        let e = e.clone();
        let bucket = self.bucket.clone();
        let local = safe_local_path(&std::env::temp_dir().join("s3browser"), &e.name)
            .unwrap_or_else(|| std::env::temp_dir().join("s3browser").join("download"));
        self.start_op(false, move |s3, t| async move {
            t.total.store(e.size, Ordering::Relaxed);
            t.set_label(format!("Opening {}", e.name));
            s3.download(&bucket, &e.key, &local, &t).await?;
            open::that_detached(&local)?;
            Ok(format!("Opened {} (temporary copy)", e.name))
        });
    }

    fn download_selected(&mut self) {
        let sel = self.selected_entries();
        if sel.is_empty() {
            return;
        }
        let Some(dest) = rfd::FileDialog::new().set_title("Download to folder").pick_folder() else { return };
        let (bucket, base) = (self.bucket.clone(), self.prefix.clone());
        self.start_op(false, move |s3, t| async move {
            t.set_label("Collecting files...");
            let mut jobs: Vec<(String, PathBuf, u64)> = Vec::new();
            for e in &sel {
                if !e.is_dir {
                    if let Some(p) = safe_local_path(&dest, &e.name) {
                        jobs.push((e.key.clone(), p, e.size));
                    }
                    continue;
                }
                for (key, size) in s3.walk(&bucket, &e.key, Some(&t)).await? {
                    let Some(p) = safe_local_path(&dest, key.get(base.len()..).unwrap_or(&key)) else { continue };
                    if key.ends_with('/') {
                        tokio::fs::create_dir_all(&p).await?;
                    } else {
                        jobs.push((key, p, size));
                    }
                }
            }
            t.total.store(jobs.iter().map(|j| j.2).sum(), Ordering::Relaxed);
            let n = jobs.len();
            for (i, (key, path, _)) in jobs.iter().enumerate() {
                t.check()?;
                t.set_label(format!("Downloading {}/{n}: {}", i + 1, file_name(path)));
                s3.download(&bucket, key, path, &t).await?;
            }
            Ok(format!("Downloaded {n} file(s) to {}", dest.display()))
        });
    }

    fn delete(&mut self, items: Vec<Entry>) {
        let bucket = self.bucket.clone();
        self.start_op(true, move |s3, t| async move {
            let mut keys = Vec::new();
            for e in &items {
                if e.is_dir {
                    t.set_label(format!("Collecting {} ...", e.name));
                    keys.extend(s3.walk(&bucket, &e.key, Some(&t)).await?.into_iter().map(|(k, _)| k));
                } else {
                    keys.push(e.key.clone());
                }
            }
            t.check()?;
            t.set_label(format!("Deleting {} object(s)...", keys.len()));
            s3.delete_keys(&bucket, &keys).await?;
            Ok(format!("Deleted {} object(s)", keys.len()))
        });
    }

    fn properties(&mut self) {
        let sel = self.selected_entries();
        let [e] = sel.as_slice() else { return };
        let (Some(s3), e, bucket, n) = (self.s3.clone(), e.clone(), self.bucket.clone(), self.notifier()) else { return };
        self.status = format!("Reading properties of {} ...", e.name);
        self.rt.spawn(async move {
            let res = if e.is_dir {
                s3.walk(&bucket, &e.key, None).await.map(|objs| {
                    let total: u64 = objs.iter().map(|o| o.1).sum();
                    format!(
                        "Folder: s3://{bucket}/{}\n\nObjects: {}\nTotal size: {} ({total} bytes)",
                        e.key,
                        objs.len(),
                        human_size(total)
                    )
                })
            } else {
                s3.properties(&bucket, &e.key).await
            };
            n.send(match res {
                Ok(text) => Msg::Info { title: "Properties".into(), text },
                Err(err) => Msg::Info { title: "Error".into(), text: format!("{err:#}") },
            });
        });
    }

    fn presign(&mut self, files: Vec<Entry>, hours: f64) {
        let (Some(s3), bucket, n) = (self.s3.clone(), self.bucket.clone(), self.notifier()) else { return };
        let secs = (hours * 3600.0) as u64;
        self.rt.spawn(async move {
            let mut urls = Vec::new();
            for f in &files {
                match s3.presign(&bucket, &f.key, secs).await {
                    Ok(u) => urls.push(u),
                    Err(e) => return n.send(Msg::Info { title: "Error".into(), text: format!("{e:#}") }),
                }
            }
            n.send(Msg::Copy {
                status: format!("Copied {} presigned URL(s), valid {hours} h", urls.len()),
                text: urls.join("\n"),
            });
        });
    }

    fn confirm(&mut self, dialog: Dialog) {
        match dialog {
            Dialog::ConfirmDelete(items) => self.delete(items),
            Dialog::ConfirmOverwrite { then, .. } => self.run_pending(then),
            Dialog::Input { value, kind, .. } => match kind {
                InputKind::NewFolder => {
                    let name = value.trim().trim_matches('/').to_string();
                    if name.is_empty() {
                        return;
                    }
                    let (bucket, key) = (self.bucket.clone(), format!("{}{name}/", self.prefix));
                    self.start_op(true, move |s3, _| async move {
                        s3.mkdir(&bucket, &key).await?;
                        Ok(format!("Created folder {name}"))
                    });
                }
                InputKind::Rename(e) => {
                    let new = value.trim().to_string();
                    if new.is_empty() || new == e.name {
                        return;
                    }
                    let then = Pending::Rename { src: e.key, dst: format!("{}{new}", self.prefix) };
                    self.with_overwrite_check(vec![new], then);
                }
                InputKind::Presign(files) => match value.trim().parse::<f64>() {
                    Ok(h) if h > 0.0 && h <= 168.0 => self.presign(files, h),
                    _ => self.dialog = Dialog::Info { title: "Presigned URL".into(), text: "Enter a number of hours between 0 and 168.".into() },
                },
            },
            Dialog::Connections(m) => self.save_manager(m),
            Dialog::Info { .. } | Dialog::None => {}
        }
    }

    // ------------------------------------------------------------------ drawing

    fn toolbar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let mut go_bucket: Option<String> = None;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let busy = self.transfer.is_some();
            let mut btn = |ui: &mut egui::Ui, enabled: bool, text: &str, tip: &str, a: Action| {
                if ui.add_enabled(enabled, egui::Button::new(text)).on_hover_text(tip).clicked() {
                    actions.push(a);
                }
            };
            btn(ui, !self.back.is_empty(), "⬅", "Back (Alt+Left)", Action::Back);
            btn(ui, !self.forward.is_empty(), "➡", "Forward (Alt+Right)", Action::Forward);
            btn(ui, !self.prefix.is_empty(), "⬆ Up", "Parent folder (Backspace)", Action::Up);
            btn(ui, true, "🔄 Refresh", "Reload (F5)", Action::Refresh);
            ui.separator();
            btn(ui, !busy, "📤 Upload files", "Upload files into this folder", Action::UploadFiles);
            btn(ui, !busy, "📁 Upload folder", "Upload a folder recursively", Action::UploadFolder);
            btn(ui, !busy && !self.selected.is_empty(), "📥 Download", "Download selection", Action::Download);
            btn(ui, !busy, "➕ New folder", "Create a folder here", Action::NewFolder);
            btn(ui, !busy && !self.selected.is_empty(), "🗑 Delete", "Delete selection (Del)", Action::Delete);
            ui.separator();
            ui.label("Bucket");
            egui::ComboBox::from_id_salt("bucket")
                .selected_text(if self.bucket.is_empty() { "-" } else { &self.bucket })
                .width(180.0)
                .show_ui(ui, |ui| {
                    for b in &self.buckets {
                        if ui.selectable_label(*b == self.bucket, b).clicked() {
                            go_bucket = Some(b.clone());
                        }
                    }
                });
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label("Connection");
            let current = if self.cfg.name.is_empty() { "-" } else { self.cfg.name.as_str() };
            egui::ComboBox::from_id_salt("connection").selected_text(current).width(150.0).show_ui(ui, |ui| {
                for c in &self.store.connections {
                    if ui.selectable_label(c.name == self.cfg.name, &c.name).on_hover_text(&c.url).clicked() {
                        actions.push(Action::SwitchConnection(c.name.clone()));
                    }
                }
                ui.separator();
                if ui.button("Manage connections...").clicked() {
                    actions.push(Action::Connections);
                }
            });
            ui.separator();
            ui.label("Prefix");
            let w = (ui.available_width() - 260.0).max(150.0);
            let r = ui.add(egui::TextEdit::singleline(&mut self.path_edit).desired_width(w).hint_text("(bucket root)"));
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                go_bucket = None;
                let p = self.path_edit.clone();
                self.navigate(self.bucket.clone(), p);
            }
            ui.label("Filter");
            if ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("name contains…").desired_width(ui.available_width())).changed() {
                self.view_dirty = true;
            }
        });
        ui.add_space(4.0);
        if let Some(b) = go_bucket {
            self.navigate(b, String::new());
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            if let Some(t) = &self.transfer {
                let (done, total) = (t.done.load(Ordering::Relaxed), t.total.load(Ordering::Relaxed));
                let label = t.label.lock().unwrap().clone();
                if ui.button("Cancel").clicked() {
                    t.cancel.store(true, Ordering::Relaxed);
                }
                if total > 0 {
                    ui.add(egui::ProgressBar::new(done as f32 / total as f32).desired_width(200.0).show_percentage());
                    ui.label(format!("{label}   {} / {}", human_size(done), human_size(total)));
                } else {
                    ui.spinner();
                    ui.label(label);
                }
            } else {
                if self.loading {
                    ui.spinner();
                }
                ui.label(&self.status);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(self.summary()));
        });
        ui.add_space(3.0);
    }

    fn table(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if self.view_dirty {
            self.rebuild_view();
        }
        if self.view.is_empty() {
            ui.centered_and_justified(|ui| {
                if self.loading {
                    ui.spinner();
                } else if self.s3.is_none() {
                    ui.label("Not connected - choose a connection, or File > Connections...");
                } else {
                    ui.weak(if self.filter.is_empty() { "This folder is empty" } else { "No items match the filter" });
                }
            });
            return;
        }

        ui.style_mut().interaction.selectable_labels = false;
        let (entries, view, selected) = (&self.entries, &self.view, &self.selected);
        let (mut clicked, mut double, mut right) = (None, None, None);
        let mut sort_click = None;
        let mut menu: Option<Action> = None;
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;

        TableBuilder::new(ui)
            .striped(true)
            .sense(Sense::click())
            .resizable(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(220.0).clip(true))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::initial(140.0).at_least(80.0))
            .column(Column::initial(90.0).at_least(60.0))
            .header(row_h + 2.0, |mut h| {
                for (col, label) in [(SortCol::Name, "Name"), (SortCol::Size, "Size"), (SortCol::Modified, "Modified"), (SortCol::Kind, "Type")] {
                    h.col(|ui| {
                        let arrow = if self.sort == col { if self.sort_desc { " ⬇" } else { " ⬆" } } else { "" };
                        if ui.add(egui::Button::new(RichText::new(format!("{label}{arrow}")).strong()).frame(false)).clicked() {
                            sort_click = Some(col);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, view.len(), |mut row| {
                    let i = row.index();
                    let Some(e) = view.get(i).and_then(|&v| entries.get(v)) else { return };
                    row.set_selected(selected.contains(&e.key));
                    row.col(|ui| {
                        ui.label(format!("{}  {}", if e.is_dir { "📁" } else { "📄" }, e.name));
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if !e.is_dir {
                                ui.label(human_size(e.size));
                            }
                        });
                    });
                    row.col(|ui| {
                        ui.label(fmt_time(e.modified));
                    });
                    row.col(|ui| {
                        ui.label(&e.kind);
                    });
                    let resp = row.response();
                    if resp.double_clicked() {
                        double = Some(i);
                    } else if resp.clicked() {
                        clicked = Some((i, resp.ctx.input(|inp| inp.modifiers)));
                    }
                    if resp.secondary_clicked() {
                        right = Some(i);
                    }
                    resp.context_menu(|ui| {
                        let file_only = !e.is_dir;
                        for (label, a, enabled) in [
                            ("Open", Action::Open, true),
                            ("Download...", Action::Download, true),
                            ("Copy s3:// path", Action::CopyKey, true),
                            ("Copy presigned URL...", Action::Presign, file_only),
                            ("Rename...", Action::Rename, file_only),
                            ("Properties", Action::Properties, true),
                            ("Delete", Action::Delete, true),
                        ] {
                            if matches!(a, Action::Delete | Action::CopyKey) {
                                ui.separator();
                            }
                            if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                                menu = Some(a);
                                ui.close();
                            }
                        }
                    });
                });
            });

        if let Some(col) = sort_click {
            self.sort_desc = self.sort == col && !self.sort_desc;
            self.sort = col;
            self.view_dirty = true;
        }
        // Row indices are only valid for the view drawn this frame; the anchor is kept as a key
        // so it survives filtering/sorting (an index anchor could point past the end of the list).
        let key_at = |s: &Self, i: usize| s.view.get(i).and_then(|&v| s.entries.get(v)).map(|e| e.key.clone());
        if let Some((i, m)) = clicked
            && let Some(k) = key_at(self, i)
        {
            let anchor_idx = self.anchor.as_ref().and_then(|a| self.view_entries().position(|e| &e.key == a));
            if m.command {
                if !self.selected.remove(&k) {
                    self.selected.insert(k.clone());
                }
                self.anchor = Some(k);
            } else if let (true, Some(a)) = (m.shift, anchor_idx) {
                let (lo, hi) = (a.min(i), a.max(i));
                self.selected = (lo..=hi).filter_map(|j| key_at(self, j)).collect();
            } else {
                self.selected = HashSet::from([k.clone()]);
                self.anchor = Some(k);
            }
        }
        if let Some(k) = right.and_then(|i| key_at(self, i))
            && !self.selected.contains(&k)
        {
            self.selected = HashSet::from([k.clone()]);
            self.anchor = Some(k);
        }
        if let Some(k) = double.and_then(|i| key_at(self, i)) {
            self.selected = HashSet::from([k.clone()]);
            self.anchor = Some(k);
            actions.push(Action::Open);
        }
        if let Some(a) = menu {
            actions.push(a);
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let mut dialog = std::mem::replace(&mut self.dialog, Dialog::None);
        if matches!(dialog, Dialog::None) {
            return;
        }
        let mut outcome = Outcome::Keep;
        let active = self.cfg.name.clone();
        let modal = egui::Modal::new(egui::Id::unique("dialog")).show(ctx, |ui| {
            ui.set_min_width(380.0);
            let buttons = |ui: &mut egui::Ui, ok: &str, cancel: Option<&str>, outcome: &mut Outcome| {
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(c) = cancel {
                        if ui.button(c).clicked() {
                            *outcome = Outcome::Close;
                        }
                    }
                    if ui.button(RichText::new(ok).strong()).clicked() {
                        *outcome = Outcome::Confirm;
                    }
                });
            };
            match &mut dialog {
                Dialog::Info { title, text } => {
                    ui.heading(title.as_str());
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical().max_height(400.0).show(ui, |ui| {
                        ui.add(egui::Label::new(text.as_str()).selectable(true));
                    });
                    buttons(ui, "OK", None, &mut outcome);
                }
                Dialog::ConfirmDelete(items) => {
                    let dirs = items.iter().filter(|e| e.is_dir).count();
                    ui.heading("Delete");
                    ui.add_space(6.0);
                    ui.label(format!("Permanently delete {} item(s)?", items.len()));
                    if dirs > 0 {
                        ui.label(format!("This includes {dirs} folder(s) and everything inside them."));
                    }
                    ui.colored_label(ui.visuals().warn_fg_color, "This cannot be undone.");
                    buttons(ui, "Delete", Some("Cancel"), &mut outcome);
                }
                Dialog::ConfirmOverwrite { names, .. } => {
                    ui.heading("Overwrite?");
                    ui.add_space(6.0);
                    ui.label(format!("{} item(s) already exist:", names.len()));
                    for n in names.iter().take(10) {
                        ui.monospace(n);
                    }
                    if names.len() > 10 {
                        ui.label("…");
                    }
                    buttons(ui, "Overwrite", Some("Cancel"), &mut outcome);
                }
                Dialog::Input { title, label, value, .. } => {
                    ui.heading(title.as_str());
                    ui.add_space(6.0);
                    ui.label(label.as_str());
                    let r = ui.add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY));
                    if ui.memory(|m| m.focused().is_none()) {
                        r.request_focus();
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        outcome = Outcome::Confirm;
                    }
                    buttons(ui, "OK", Some("Cancel"), &mut outcome);
                }
                Dialog::Connections(m) => connection_manager(ui, m, &active, &self.store.path, &mut outcome),
                Dialog::None => {}
            }
        });
        if modal.should_close() && matches!(outcome, Outcome::Keep) {
            outcome = Outcome::Close;
        }
        match outcome {
            Outcome::Keep => self.dialog = dialog,
            Outcome::Close => {}
            Outcome::Confirm => self.confirm(dialog),
        }
    }

    fn keys(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !matches!(self.dialog, Dialog::None) {
            return;
        }
        let typing = ctx.memory(|m| m.focused().is_some());
        ctx.input(|i| {
            if i.key_pressed(Key::F5) {
                actions.push(Action::Refresh);
            }
            if i.modifiers.alt {
                if i.key_pressed(Key::ArrowLeft) {
                    actions.push(Action::Back);
                }
                if i.key_pressed(Key::ArrowRight) {
                    actions.push(Action::Forward);
                }
                if i.key_pressed(Key::ArrowUp) {
                    actions.push(Action::Up);
                }
            }
            if !typing {
                if i.key_pressed(Key::Backspace) {
                    actions.push(Action::Up);
                }
                if i.key_pressed(Key::Delete) {
                    actions.push(Action::Delete);
                }
                if i.key_pressed(Key::Enter) {
                    actions.push(Action::Open);
                }
                if i.modifiers.command && i.key_pressed(Key::A) {
                    actions.push(Action::SelectAll);
                }
            }
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain();
        if self.view_dirty {
            self.rebuild_view();
        }
        let mut actions = Vec::new();
        let mut theme_choice = None;

        egui::Panel::top("menu").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Connections...").clicked() {
                        actions.push(Action::Connections);
                        ui.close();
                    }
                    ui.add_enabled_ui(!self.store.connections.is_empty(), |ui| {
                        ui.menu_button("Switch connection", |ui| {
                            for c in &self.store.connections {
                                if ui.selectable_label(c.name == self.cfg.name, &c.name).clicked() {
                                    actions.push(Action::SwitchConnection(c.name.clone()));
                                    ui.close();
                                }
                            }
                        });
                    });
                    if ui.add_enabled(self.s3.is_some(), egui::Button::new("Disconnect")).clicked() {
                        actions.push(Action::Disconnect);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Exit").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("View", |ui| {
                    ui.menu_button("Theme", |ui| {
                        let current = ctx.options(|o| o.theme_preference);
                        for (pref, label) in [
                            (egui::ThemePreference::System, "Follow system"),
                            (egui::ThemePreference::Light, "Light"),
                            (egui::ThemePreference::Dark, "Dark"),
                        ] {
                            if ui.radio(current == pref, label).clicked() {
                                theme_choice = Some(pref);
                                ui.close();
                            }
                        }
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let dark = ctx.theme() == egui::Theme::Dark;
                    let (icon, tip) = if dark { ("☀", "Switch to light theme") } else { ("🌙", "Switch to dark theme") };
                    if ui.button(icon).on_hover_text(tip).clicked() {
                        theme_choice = Some(if dark { egui::Theme::Light } else { egui::Theme::Dark }.into());
                    }
                });
            });
        });
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui, &mut actions));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        egui::CentralPanel::default().show(ui, |ui| self.table(ui, &mut actions));
        self.dialogs(&ctx);
        self.keys(&ctx, &mut actions);

        if let Some(pref) = theme_choice {
            self.set_theme(pref);
        }
        for a in actions {
            self.act(a);
        }
        if self.loading || self.transfer.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

// ----------------------------------------------------------------------------- connection manager

fn connection_manager(ui: &mut egui::Ui, m: &mut Manager, active: &str, store_path: &Path, outcome: &mut Outcome) {
    ui.heading("Connections");
    ui.add_space(6.0);
    ui.horizontal_top(|ui| {
        // ---- profile list
        ui.vertical(|ui| {
            ui.set_width(190.0);
            egui::ScrollArea::vertical().id_salt("conn_list").max_height(250.0).auto_shrink([false, true]).show(ui, |ui| {
                for (i, (orig, c)) in m.items.iter().enumerate() {
                    let mut label = if c.name.trim().is_empty() { "(unnamed)".to_string() } else { c.name.clone() };
                    if !active.is_empty() && orig.as_deref() == Some(active) {
                        label += "  ●";
                    }
                    if ui.selectable_label(i == m.sel, label).on_hover_text(&c.url).clicked() {
                        m.sel = i;
                    }
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("➕ New").clicked() {
                    let mut n = 1;
                    let name = loop {
                        let candidate = if n == 1 { "New connection".to_string() } else { format!("New connection {n}") };
                        if !m.items.iter().any(|(_, c)| c.name == candidate) {
                            break candidate;
                        }
                        n += 1;
                    };
                    m.items.push((None, Config::new_named(name)));
                    m.sel = m.items.len() - 1;
                    m.error = None;
                }
                if ui.button("Duplicate").clicked() {
                    let mut c = m.items[m.sel].1.clone();
                    c.name = format!("{} copy", c.name.trim());
                    m.items.push((None, c));
                    m.sel = m.items.len() - 1;
                    m.error = None;
                }
                if ui.add_enabled(!m.items.is_empty(), egui::Button::new("🗑 Delete")).clicked() {
                    m.items.remove(m.sel);
                    if m.items.is_empty() {
                        m.items.push((None, Config::new_named("New connection")));
                    }
                    m.sel = m.sel.min(m.items.len() - 1);
                    m.error = None;
                }
            });
        });
        // No `ui.separator()` here: in a horizontal layout it stretches to the available height,
        // which is unbounded inside a modal, so the dialog grows off-screen.
        ui.add_space(12.0);
        // ---- selected profile
        ui.vertical(|ui| {
            let c = &mut m.items[m.sel].1;
            egui::Grid::new("conn").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                let field = |ui: &mut egui::Ui, label: &str, v: &mut String, password: bool| {
                    ui.label(label);
                    ui.add(egui::TextEdit::singleline(v).password(password).desired_width(360.0));
                    ui.end_row();
                };
                field(ui, "Name", &mut c.name, false);
                field(ui, "Endpoint URL", &mut c.url, false);
                field(ui, "Access key", &mut c.access_key, false);
                field(ui, "Secret key", &mut c.secret_key, true);
                field(ui, "Default bucket", &mut c.bucket, false);
                field(ui, "Region", &mut c.region, false);
                field(ui, "Verify SSL", &mut c.verify_ssl, false);
            });
            ui.add_space(4.0);
            ui.weak("Verify SSL: false = skip certificate checks, true = Windows trust store, or a path to a CA .pem file.");
            if !c.is_complete() {
                ui.colored_label(ui.visuals().warn_fg_color, "Endpoint URL, access key and secret key are required to connect.");
            }
        });
    });
    if let Some(e) = &m.error {
        ui.add_space(4.0);
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    ui.add_space(4.0);
    ui.weak(format!("Saved to {}", store_path.display()));
    ui.add_space(8.0);
    let can_connect = m.items[m.sel].1.is_complete();
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if ui.button("Cancel").clicked() {
            *outcome = Outcome::Close;
        }
        if ui.button("Save").clicked() {
            m.connect = false;
            *outcome = Outcome::Confirm;
        }
        if ui.add_enabled(can_connect, egui::Button::new(RichText::new("Save & Connect").strong())).clicked() {
            m.connect = true;
            *outcome = Outcome::Confirm;
        }
    });
}

// ----------------------------------------------------------------------------- helpers

fn theme_from_str(s: &str) -> egui::ThemePreference {
    match s.trim().to_ascii_lowercase().as_str() {
        "light" => egui::ThemePreference::Light,
        "dark" => egui::ThemePreference::Dark,
        _ => egui::ThemePreference::System,
    }
}

fn theme_to_str(p: egui::ThemePreference) -> &'static str {
    match p {
        egui::ThemePreference::Light => "light",
        egui::ThemePreference::Dark => "dark",
        egui::ThemePreference::System => "system",
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn walk_dir(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                out.push(entry.path());
            }
        }
    }
    Ok(out)
}

async fn upload_jobs(s3: &Arc<S3>, bucket: &str, jobs: Vec<(PathBuf, String)>, t: &Arc<Transfer>) -> anyhow::Result<String> {
    let mut total = 0;
    for (p, _) in &jobs {
        total += tokio::fs::metadata(p).await?.len();
    }
    t.total.store(total, Ordering::Relaxed);
    let n = jobs.len();
    for (i, (path, key)) in jobs.iter().enumerate() {
        t.check()?;
        t.set_label(format!("Uploading {}/{n}: {}", i + 1, file_name(path)));
        s3.upload(path, bucket, key, t).await?;
    }
    Ok(format!("Uploaded {n} file(s)"))
}
