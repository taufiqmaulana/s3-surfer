//! egui front-end. All network work runs on a tokio runtime; results come back
//! through an mpsc channel and are drained at the start of every frame.
//!
//! UI-independent state and logic live in `browser` (navigation, listing view,
//! selection), `manager` (connection-manager working copy) and `ops` (the S3
//! operations); this module only wires them to egui.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use eframe::egui::{self, Align, Color32, FontId, Key, Layout, Margin, Rect, RichText, Sense, Stroke, Ui, Vec2, vec2};
use egui_extras::{Column, TableBuilder};

use crate::browser::{self, Click, Listing, Nav, SortCol};
use crate::config::{BucketDef, Config, Store};
use crate::manager::{AfterSave, Manager};
use crate::ops::{self, file_name};
use crate::icons::{self, Icon};
use crate::s3::{Cancelled, Entry, S3, Transfer, fmt_time, human_size};
use crate::theme::{self, Kind, Palette};
use crate::update::{self, Release};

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
    UpdateChecked { result: Result<Option<Release>, String>, manual: bool },
    UpdateDownloaded(Vec<u8>),
    UpdateFailed { err: String, cancelled: bool },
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
    CheckUpdates,
    ShowUpdate,
}

enum Dialog {
    None,
    Info { title: String, text: String },
    ConfirmDelete(Vec<Entry>),
    ConfirmOverwrite { names: Vec<String>, then: Pending },
    Input { title: String, label: String, value: String, kind: InputKind },
    Connections(Manager),
    Update(Release),
    UpdateFailed { text: String, page: String },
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
    /// the dialog's secondary action (e.g. "Skip this version")
    Alt,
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

    buckets: Vec<BucketDef>,
    nav: Nav,
    path_edit: String,
    /// the address bar shows an editable prefix instead of breadcrumbs
    editing_path: bool,
    /// focus the address bar editor on the next frame
    focus_path: bool,
    /// window edge under the pointer, for resizing the borderless window
    resize_edge: Option<egui::ResizeDirection>,
    list: Listing,

    loading: bool,
    generation: Arc<AtomicU64>,
    status: String,
    transfer: Option<Arc<Transfer>>,
    dialog: Dialog,
    start_at: Option<(String, String)>,
    /// a newer release the user has not skipped; shown as a header button
    update: Option<Release>,
    checking_update: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = mpsc::channel();
        let store = crate::config::load_store();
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
            nav: Nav::default(),
            path_edit: String::new(),
            editing_path: false,
            focus_path: false,
            resize_edge: None,
            list: Listing::default(),
            loading: false,
            generation: Arc::new(AtomicU64::new(0)),
            status: "Ready".into(),
            transfer: None,
            dialog: Dialog::None,
            start_at: std::env::args().nth(1).and_then(|a| browser::parse_location(&a)),
            update: None,
            checking_update: false,
        };
        update::cleanup_old();
        if update::is_due(app.store.update_checked, update::now_secs()) {
            app.check_updates(false);
        }
        theme::install(&cc.egui_ctx);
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

    fn info(&mut self, title: &str, text: &str) {
        self.dialog = Dialog::Info { title: title.into(), text: text.into() };
    }

    // ------------------------------------------------------------------ updates

    /// Looks for a newer release. Automatic checks wait a few seconds so they do
    /// not compete with startup, and stay silent unless an update is found.
    fn check_updates(&mut self, manual: bool) {
        if self.checking_update {
            return;
        }
        self.checking_update = true;
        if manual {
            self.status = "Checking for updates...".into();
        }
        let n = self.notifier();
        self.rt.spawn(async move {
            if !manual {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            let result = update::check().await.map_err(|e| format!("{e:#}"));
            n.send(Msg::UpdateChecked { result, manual });
        });
    }

    fn on_update_checked(&mut self, result: Result<Option<Release>, String>, manual: bool) {
        self.checking_update = false;
        if manual {
            self.status = "Ready".into();
        }
        if result.is_ok() {
            self.store.update_checked = update::now_secs();
            let _ = self.store.save();
        }
        match result {
            Ok(Some(rel)) => {
                if manual || rel.version.to_string() != self.store.skip_version {
                    self.update = Some(rel.clone());
                }
                if manual && matches!(self.dialog, Dialog::None) {
                    self.dialog = Dialog::Update(rel);
                }
            }
            Ok(None) => {
                self.update = None;
                if manual {
                    let text = format!("S3 Surfer {} is the latest version.", update::current_version());
                    self.info("No updates available", &text);
                }
            }
            Err(e) if manual => self.show_error("Could not check for updates", e),
            Err(_) => {}
        }
    }

    /// Downloads and verifies the release in the background (progress in the
    /// status bar, cancellable); `on_update_downloaded` installs it.
    fn start_update(&mut self, rel: Release) {
        if self.transfer.is_some() {
            return self.info("Busy", "Wait for the current operation to finish, then try again.");
        }
        let t = Arc::new(Transfer::default());
        self.transfer = Some(t.clone());
        let n = self.notifier();
        self.rt.spawn(async move {
            n.send(match update::download(&rel, &t).await {
                Ok(bytes) => Msg::UpdateDownloaded(bytes),
                Err(e) => Msg::UpdateFailed { cancelled: e.is::<Cancelled>(), err: format!("{e:#}") },
            })
        });
    }

    fn on_update_downloaded(&mut self, bytes: Vec<u8>) {
        self.transfer = None;
        match update::install(&bytes) {
            Ok(exe) => match std::process::Command::new(&exe).spawn() {
                Ok(_) => self.ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => {
                    self.update = None;
                    self.info("Update installed", &format!("The update was installed but S3 Surfer could not restart ({e}).\nPlease close and start it again."));
                }
            },
            Err(e) => self.update_failed(format!("{e:#}")),
        }
    }

    fn update_failed(&mut self, text: String) {
        self.status = "Update failed".into();
        let page = self.update.as_ref().map(|r| r.page.clone()).unwrap_or_else(update::releases_page);
        self.dialog = Dialog::UpdateFailed { text, page };
    }

    // ------------------------------------------------------------------ connection

    /// Drop everything tied to the current connection and invalidate in-flight listings.
    fn reset_browser(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.conn_gen += 1;
        self.s3 = None;
        self.buckets.clear();
        self.nav.clear();
        self.path_edit.clear();
        self.list.reset();
        self.loading = false;
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title("S3 Surfer".into()));
    }

    /// Display name of the current bucket: its alias if one is configured.
    fn bucket_label(&self) -> &str {
        self.buckets.iter().find(|b| b.name == self.nav.bucket).map(BucketDef::label).unwrap_or(&self.nav.bucket)
    }

    fn disconnect(&mut self) {
        self.reset_browser();
        self.cfg = Config::default();
        self.status = "Not connected".into();
    }

    fn connect_to(&mut self, cfg: Config) {
        if self.transfer.is_some() {
            return self.info("Busy", "Wait for the running operation to finish (or cancel it) before switching connections.");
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
        let m = Manager::new(&self.store.connections, select.unwrap_or(&self.cfg.name));
        self.dialog = Dialog::Connections(m);
    }

    /// Commit the manager's working copy to the store, then reconnect if needed.
    fn save_manager(&mut self, mut m: Manager) {
        let list = match m.validate() {
            Ok(list) => list,
            Err(_) => return self.dialog = Dialog::Connections(m),
        };
        self.store.last = m.renamed(&self.store.last).map(|c| c.name).unwrap_or_default();
        let after = m.after_save(&self.cfg);
        self.store.connections = list;
        if let Err(e) = self.store.save() {
            self.show_error("Could not save connections", e);
        }
        let saved = format!("Saved {} connection(s)", self.store.connections.len());
        match after {
            AfterSave::Connect(c) if c.is_complete() => self.connect_to(c),
            AfterSave::Connect(_) => self.disconnect(),
            // the active profile was deleted
            AfterSave::Disconnect => {
                self.disconnect();
                self.status = saved;
            }
            AfterSave::Renamed(name) => {
                self.cfg.name = name;
                self.status = saved;
            }
            AfterSave::Keep => self.status = saved,
        }
    }

    fn on_buckets(&mut self, list: Vec<String>) {
        let (list, bucket, prefix) = browser::initial_location(list, &self.cfg.buckets, &self.cfg.bucket, self.start_at.take());
        self.buckets = list;
        if bucket.is_empty() {
            self.nav.clear();
            self.status = "Connected. No bucket configured - set a default bucket in File > Connections.".into();
        } else {
            self.nav.reset_to(bucket, prefix);
            self.load();
        }
    }

    // ------------------------------------------------------------------ navigation

    fn navigate(&mut self, bucket: String, prefix: String) {
        if self.nav.go(bucket, prefix) {
            self.list.set_filter("");
            self.load();
        }
    }

    fn load(&mut self) {
        let Some(s3) = self.s3.clone() else { return };
        if self.nav.bucket.is_empty() {
            return;
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.list.clear_entries();
        self.loading = true;
        self.path_edit = self.nav.prefix.clone();
        self.status = format!("Loading {} ...", self.nav.s3_url());
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("S3 Surfer - {} - {}", self.cfg.name, self.nav.s3_url())));

        let (n, current) = (self.notifier(), self.generation.clone());
        let (bucket, prefix) = (self.nav.bucket.clone(), self.nav.prefix.clone());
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
                    self.list.extend(entries);
                    self.status = format!("Loading... {} items", self.list.len());
                }
                Msg::ListDone { generation } if self.is_current(generation) => {
                    self.loading = false;
                    self.status = self.nav.s3_url();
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
                Msg::UpdateChecked { result, manual } => self.on_update_checked(result, manual),
                Msg::UpdateDownloaded(bytes) => self.on_update_downloaded(bytes),
                Msg::UpdateFailed { err, cancelled } => {
                    self.transfer = None;
                    if cancelled {
                        self.status = "Update cancelled.".into();
                    } else {
                        self.update_failed(err);
                    }
                }
                _ => {} // stale listing results or bucket lists from a previous connection
            }
        }
    }

    // ------------------------------------------------------------------ operations

    /// Run a long operation with progress + cancel. Only one at a time.
    fn start_op<F, Fut>(&mut self, refresh: bool, f: F)
    where
        F: FnOnce(Arc<S3>, Arc<Transfer>) -> Fut,
        Fut: Future<Output = anyhow::Result<String>> + Send + 'static,
    {
        if self.transfer.is_some() {
            return self.info("Busy", "Another operation is still running.");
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

    /// Run a quick request without progress; the result is shown by `done`.
    fn spawn_query<T: Send + 'static>(
        &mut self,
        fut: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        done: impl FnOnce(T) -> Msg + Send + 'static,
    ) {
        let n = self.notifier();
        self.rt.spawn(async move {
            n.send(match fut.await {
                Ok(v) => done(v),
                Err(e) => Msg::Info { title: "Error".into(), text: format!("{e:#}") },
            })
        });
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Open => self.open_selected(),
            Action::Download => self.download_selected(),
            Action::Delete => {
                let sel = self.list.selected_entries();
                if !sel.is_empty() {
                    self.dialog = Dialog::ConfirmDelete(sel);
                }
            }
            Action::CopyKey => {
                let text: Vec<String> =
                    self.list.selected_entries().iter().map(|e| format!("s3://{}/{}", self.nav.bucket, e.key)).collect();
                if !text.is_empty() {
                    self.ctx.copy_text(text.join("\n"));
                    self.status = "Copied to clipboard".into();
                }
            }
            Action::Presign => {
                let files: Vec<Entry> = self.list.selected_entries().into_iter().filter(|e| !e.is_dir).collect();
                if !files.is_empty() {
                    self.dialog = Dialog::Input {
                        title: "Presigned URL".into(),
                        label: "Valid for how many hours? (max 168)".into(),
                        value: "24".into(),
                        kind: InputKind::Presign(files),
                    };
                }
            }
            Action::Rename => match self.list.selected_entries().as_slice() {
                [e] if !e.is_dir => {
                    self.dialog = Dialog::Input {
                        title: "Rename".into(),
                        label: "New name:".into(),
                        value: e.name.clone(),
                        kind: InputKind::Rename(e.clone()),
                    }
                }
                _ => self.info("Rename", "Select a single file to rename."),
            },
            Action::Properties => self.properties(),
            Action::CheckUpdates => self.check_updates(true),
            Action::ShowUpdate => {
                if let Some(rel) = self.update.clone() {
                    self.dialog = Dialog::Update(rel);
                }
            }
            Action::Up => {
                if self.nav.up() {
                    self.list.set_filter("");
                    self.load();
                }
            }
            Action::Back => {
                if self.nav.back() {
                    self.load();
                }
            }
            Action::Forward => {
                if self.nav.forward() {
                    self.load();
                }
            }
            Action::Refresh => self.load(),
            Action::UploadFiles => {
                if self.nav.bucket.is_empty() {
                    return;
                }
                if let Some(files) = rfd::FileDialog::new().set_title("Upload files").pick_files() {
                    let names: Vec<String> = files.iter().map(|p| file_name(p)).collect();
                    self.with_overwrite_check(names, Pending::UploadFiles(files));
                }
            }
            Action::UploadFolder => {
                if self.nav.bucket.is_empty() {
                    return;
                }
                if let Some(dir) = rfd::FileDialog::new().set_title("Upload folder").pick_folder() {
                    self.with_overwrite_check(vec![file_name(&dir)], Pending::UploadFolder(dir));
                }
            }
            Action::NewFolder => {
                if !self.nav.bucket.is_empty() {
                    self.dialog = Dialog::Input {
                        title: "New folder".into(),
                        label: "Folder name:".into(),
                        value: String::new(),
                        kind: InputKind::NewFolder,
                    };
                }
            }
            Action::SelectAll => self.list.select_all(),
            Action::Connections => self.open_manager(None),
            Action::SwitchConnection(name) => self.switch_connection(&name),
            Action::Disconnect => {
                if self.transfer.is_some() {
                    self.info("Busy", "Another operation is still running.");
                } else {
                    self.disconnect();
                }
            }
        }
    }

    fn with_overwrite_check(&mut self, names: Vec<String>, then: Pending) {
        let clash = self.list.clashes(&names);
        if clash.is_empty() {
            self.run_pending(then);
        } else {
            self.dialog = Dialog::ConfirmOverwrite { names: clash, then };
        }
    }

    fn run_pending(&mut self, p: Pending) {
        let (bucket, prefix) = (self.nav.bucket.clone(), self.nav.prefix.clone());
        match p {
            Pending::UploadFiles(files) => self.start_op(true, move |s3, t| ops::upload_files(s3, bucket, prefix, files, t)),
            Pending::UploadFolder(root) => self.start_op(true, move |s3, t| ops::upload_folder(s3, bucket, prefix, root, t)),
            Pending::Rename { src, dst } => self.start_op(true, move |s3, t| ops::rename(s3, bucket, src, dst, t)),
        }
    }

    fn open_selected(&mut self) {
        let sel = self.list.selected_entries();
        let [e] = sel.as_slice() else { return };
        if e.is_dir {
            return self.navigate(self.nav.bucket.clone(), e.key.clone());
        }
        let (e, bucket) = (e.clone(), self.nav.bucket.clone());
        self.start_op(false, move |s3, t| ops::open_file(s3, bucket, e, t));
    }

    fn download_selected(&mut self) {
        let sel = self.list.selected_entries();
        if sel.is_empty() {
            return;
        }
        let Some(dest) = rfd::FileDialog::new().set_title("Download to folder").pick_folder() else { return };
        let (bucket, base) = (self.nav.bucket.clone(), self.nav.prefix.clone());
        self.start_op(false, move |s3, t| ops::download(s3, bucket, base, sel, dest, t));
    }

    fn properties(&mut self) {
        let sel = self.list.selected_entries();
        let [e] = sel.as_slice() else { return };
        let Some(s3) = self.s3.clone() else { return };
        self.status = format!("Reading properties of {} ...", e.name);
        let fut = ops::properties(s3, self.nav.bucket.clone(), e.clone());
        self.spawn_query(fut, |text| Msg::Info { title: "Properties".into(), text });
    }

    fn presign(&mut self, files: Vec<Entry>, hours: f64) {
        let Some(s3) = self.s3.clone() else { return };
        let fut = ops::presign(s3, self.nav.bucket.clone(), files, hours);
        self.spawn_query(fut, move |urls| Msg::Copy {
            status: format!("Copied {} presigned URL(s), valid {hours} h", urls.len()),
            text: urls.join("\n"),
        });
    }

    fn confirm(&mut self, dialog: Dialog) {
        match dialog {
            Dialog::ConfirmDelete(items) => {
                let bucket = self.nav.bucket.clone();
                self.start_op(true, move |s3, t| ops::delete(s3, bucket, items, t));
            }
            Dialog::ConfirmOverwrite { then, .. } => self.run_pending(then),
            Dialog::Input { value, kind, .. } => match kind {
                InputKind::NewFolder => {
                    let Some(name) = ops::clean_folder_name(&value) else { return };
                    let (bucket, key) = (self.nav.bucket.clone(), format!("{}{name}/", self.nav.prefix));
                    self.start_op(true, move |s3, _| ops::mkdir(s3, bucket, key, name));
                }
                InputKind::Rename(e) => {
                    let new = value.trim().to_string();
                    if new.is_empty() || new == e.name {
                        return;
                    }
                    let then = Pending::Rename { src: e.key, dst: format!("{}{new}", self.nav.prefix) };
                    self.with_overwrite_check(vec![new], then);
                }
                InputKind::Presign(files) => match ops::parse_presign_hours(&value) {
                    Some(h) => self.presign(files, h),
                    None => self.info("Presigned URL", "Enter a number of hours between 0 and 168."),
                },
            },
            Dialog::Connections(m) => self.save_manager(m),
            Dialog::Update(rel) => self.start_update(rel),
            Dialog::UpdateFailed { page, .. } => {
                let _ = open::that_detached(page);
            }
            Dialog::Info { .. } | Dialog::None => {}
        }
    }

    /// The secondary action of a dialog.
    fn alt(&mut self, dialog: Dialog) {
        if let Dialog::Update(rel) = dialog {
            self.store.skip_version = rel.version.to_string();
            self.update = None;
            if let Err(e) = self.store.save() {
                self.show_error("Could not save settings", e);
            }
        }
    }

    // ------------------------------------------------------------------ drawing

    /// Top bar: brand, navigation, address bar, search and theme switch.
    fn header(&mut self, ui: &mut Ui, actions: &mut Vec<Action>, theme_choice: &mut Option<egui::ThemePreference>) {
        let p = Palette::of(ui.ctx());
        // The whole bar doubles as the window title bar. Registered first so every
        // widget drawn on top of it wins the hit test.
        let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
        let drag = ui.interact(ui.max_rect(), egui::Id::unique("title_drag"), Sense::click_and_drag());
        if drag.double_clicked() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        } else if drag.drag_started_by(egui::PointerButton::Primary) && self.resize_edge.is_none() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        ui.horizontal_centered(|ui| {
            // brand, aligned with the sidebar below
            ui.allocate_ui_with_layout(vec2(SIDEBAR_W - 16.0, 36.0), Layout::left_to_right(Align::Center), |ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::hover());
                icons::logo(ui.painter(), r, p.accent, p.accent2);
                ui.add_space(4.0);
                ui.label(RichText::new("S3").font(theme::semibold(16.0)).color(p.text));
                ui.label(RichText::new("Surfer").font(FontId::proportional(16.0)).color(p.text_dim));
            });

            let busy_nav = self.s3.is_none();
            if theme::icon_button(ui, Icon::Back, "Back  (Alt+Left)", self.nav.can_back()).clicked() {
                actions.push(Action::Back);
            }
            if theme::icon_button(ui, Icon::Forward, "Forward  (Alt+Right)", self.nav.can_forward()).clicked() {
                actions.push(Action::Forward);
            }
            if theme::icon_button(ui, Icon::Up, "Parent folder  (Backspace)", self.nav.can_up()).clicked() {
                actions.push(Action::Up);
            }
            if theme::icon_button(ui, Icon::Refresh, "Reload  (F5)", !busy_nav && !self.nav.bucket.is_empty()).clicked() {
                actions.push(Action::Refresh);
            }
            ui.add_space(4.0);

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // window controls, flush with the top-right corner
                ui.spacing_mut().item_spacing.x = 0.0;
                if theme::window_control(ui, Icon::Close, true).on_hover_text("Close").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                let (icon, tip) = if maximized { (Icon::Restore, "Restore") } else { (Icon::Maximize, "Maximize") };
                if theme::window_control(ui, icon, false).on_hover_text(tip).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                if theme::window_control(ui, Icon::Minimize, false).on_hover_text("Minimize").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(12.0);

                // theme switch
                let pref = ui.ctx().options(|o| o.theme_preference);
                let icon = match pref {
                    egui::ThemePreference::Light => Icon::Sun,
                    egui::ThemePreference::Dark => Icon::Moon,
                    egui::ThemePreference::System => Icon::Monitor,
                };
                let resp = theme::icon_button(ui, icon, "Theme", true);
                egui::Popup::menu(&resp).width(170.0).show(|ui| {
                    for (pr, ic, label) in [
                        (egui::ThemePreference::Light, Icon::Sun, "Light"),
                        (egui::ThemePreference::Dark, Icon::Moon, "Dark"),
                        (egui::ThemePreference::System, Icon::Monitor, "Follow system"),
                    ] {
                        if theme::nav_row(ui, ic, label, pref == pr).clicked() {
                            *theme_choice = Some(pr);
                            ui.close();
                        }
                    }
                });

                // project repository
                if theme::icon_button(ui, Icon::GitHub, "S3 Surfer on GitHub", true).clicked() {
                    let _ = open::that_detached(update::repo_page());
                }
                ui.add_space(4.0);

                // update available
                if let Some(rel) = &self.update {
                    let label = format!("Update to {}", rel.version);
                    if theme::button(ui, Kind::Secondary, Some(Icon::Download), &label, self.transfer.is_none())
                        .on_hover_text("A new version of S3 Surfer is available")
                        .clicked()
                    {
                        actions.push(Action::ShowUpdate);
                    }
                    ui.add_space(4.0);
                }

                // search / filter
                let search_w = (ui.available_width() * 0.32).clamp(180.0, 300.0);
                let id = egui::Id::unique("filter");
                let focused = ui.memory(|m| m.has_focus(id));
                theme::pill(ui, focused, search_w, |ui| {
                    {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        icons::paint(ui.painter(), r, Icon::Search, if focused { p.accent } else { p.text_faint });
                        let clear = !self.list.filter().is_empty();
                        let w = ui.available_width() - if clear { 26.0 } else { 0.0 };
                        let edit = egui::TextEdit::singleline(self.list.filter_mut())
                            .id(id)
                            .frame(egui::Frame::NONE)
                            .hint_text(RichText::new("Filter this folder").color(p.text_faint))
                            .margin(Margin::ZERO)
                            .align(egui::Align2::LEFT_CENTER)
                            .desired_width(w);
                        if ui.add(edit).changed() {
                            self.list.filter_changed();
                        }
                        if clear {
                            let (r, resp) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                            icons::paint(ui.painter(), r.shrink(2.0), Icon::Close, if resp.hovered() { p.text } else { p.text_faint });
                            if resp.clicked() {
                                self.list.set_filter("");
                            }
                        }
                    }
                });
                ui.add_space(4.0);

                // address bar fills the remaining width
                let w = ui.available_width() - 8.0;
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| self.address_bar(ui, w));
            });
        });
    }

    /// Breadcrumb trail of the current location; click the empty part to type a prefix.
    fn address_bar(&mut self, ui: &mut Ui, width: f32) {
        let p = Palette::of(ui.ctx());
        let mut go: Option<String> = None;
        let mut start_edit = false;
        let edit_id = egui::Id::unique("path_edit");
        theme::pill(ui, self.editing_path, width.max(140.0), |ui| {
            {
                ui.spacing_mut().item_spacing.x = 2.0;
                let (r, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                icons::paint(ui.painter(), r, Icon::Bucket, if self.nav.bucket.is_empty() { p.text_faint } else { p.accent });
                ui.add_space(6.0);
                if self.nav.bucket.is_empty() {
                    let msg = if self.s3.is_some() { "No bucket selected" } else { "Not connected" };
                    ui.label(RichText::new(msg).color(p.text_faint));
                    return;
                }
                if self.editing_path {
                    let out = egui::TextEdit::singleline(&mut self.path_edit)
                        .id(edit_id)
                        .frame(egui::Frame::NONE)
                        .prefix(RichText::new(format!("{}/", self.nav.bucket)).color(p.text_faint))
                        .hint_text(RichText::new("folder/subfolder/").color(p.text_faint))
                        .margin(Margin::ZERO)
                        .align(egui::Align2::LEFT_CENTER)
                        .desired_width(ui.available_width())
                        .show(ui);
                    if self.focus_path {
                        out.response.request_focus();
                        self.focus_path = false;
                    } else if out.response.lost_focus() {
                        if ui.input(|i| i.key_pressed(Key::Enter)) {
                            go = Some(self.path_edit.clone());
                        } else {
                            self.path_edit = self.nav.prefix.clone();
                        }
                        self.editing_path = false;
                    }
                    return;
                }

                // crumbs: bucket / seg / seg ... (middle collapsed when deep)
                let segs: Vec<&str> = self.nav.prefix.split('/').filter(|s| !s.is_empty()).collect();
                let last = segs.len();
                let root = crumb(ui, self.bucket_label(), last == 0);
                let root = if self.bucket_label() != self.nav.bucket { root.on_hover_text(&self.nav.bucket) } else { root };
                if root.clicked() {
                    go = Some(String::new());
                }
                let skip_to = last.saturating_sub(3);
                let mut acc = String::new();
                for (i, s) in segs.iter().enumerate() {
                    acc.push_str(s);
                    acc.push('/');
                    if i > 0 && i < skip_to {
                        if i == 1 {
                            chevron(ui, &p);
                            ui.label(RichText::new("…").color(p.text_faint));
                        }
                        continue;
                    }
                    chevron(ui, &p);
                    if crumb(ui, s, i + 1 == last).clicked() {
                        go = Some(acc.clone());
                    }
                }
                // empty remainder switches to editing
                let rest = vec2(ui.available_width(), 22.0);
                let (r, resp) = ui.allocate_exact_size(rest, Sense::click());
                let resp = resp.on_hover_text("Click to type a path");
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
                    let ir = Rect::from_center_size(egui::pos2(r.right() - 10.0, r.center().y), Vec2::splat(14.0));
                    icons::paint(ui.painter(), ir, Icon::Edit, p.text_faint);
                }
                if resp.clicked() {
                    start_edit = true;
                }
            }
        });
        if start_edit {
            self.editing_path = true;
            self.focus_path = true;
            self.path_edit = self.nav.prefix.clone();
        }
        if let Some(prefix) = go {
            self.navigate(self.nav.bucket.clone(), prefix);
        }
    }

    /// Left rail: connection card and bucket list.
    fn sidebar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let p = Palette::of(ui.ctx());
        let mut go_bucket: Option<String> = None;

        // ---- connection card
        let card = egui::Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(theme::RADIUS_LG)
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
                    let connected = self.s3.is_some();
                    ui.painter().rect_filled(r, theme::RADIUS, if connected { p.accent_soft } else { p.raised });
                    icons::paint(ui.painter(), r.shrink(9.0), Icon::Server, if connected { p.accent } else { p.text_faint });
                    let dot = egui::pos2(r.right() - 3.0, r.bottom() - 3.0);
                    ui.painter().circle(dot, 4.5, if connected { p.success } else { p.text_faint }, Stroke::new(2.0, p.surface));
                    ui.add_space(2.0);
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.set_max_width(ui.available_width() - 22.0);
                        let name = if self.cfg.name.is_empty() { "Not connected" } else { &self.cfg.name };
                        ui.add(egui::Label::new(RichText::new(name).font(theme::semibold(13.5)).color(p.text)).truncate());
                        let sub = if self.cfg.url.is_empty() { "Choose a connection" } else { &self.cfg.url };
                        ui.add(egui::Label::new(RichText::new(sub).size(11.5).color(p.text_faint)).truncate());
                    });
                });
            });
        let card_resp = ui.interact(card.response.rect, egui::Id::unique("conn_card"), Sense::click());
        if card_resp.hovered() {
            ui.painter().rect_stroke(card.response.rect, theme::RADIUS_LG, Stroke::new(1.0, p.border_strong), egui::StrokeKind::Inside);
            let r = card.response.rect;
            let ir = Rect::from_center_size(egui::pos2(r.right() - 18.0, r.center().y), Vec2::splat(14.0));
            icons::paint(ui.painter(), ir, Icon::ChevronDown, p.text_dim);
        }
        egui::Popup::menu(&card_resp).width(card.response.rect.width()).show(|ui| {
            theme::caption(ui, "Connections");
            ui.add_space(2.0);
            if self.store.connections.is_empty() {
                ui.label(RichText::new("No saved connections").color(p.text_faint));
            }
            for c in &self.store.connections {
                if theme::nav_row(ui, Icon::Server, &c.name, c.name == self.cfg.name).on_hover_text(&c.url).clicked() {
                    actions.push(Action::SwitchConnection(c.name.clone()));
                    ui.close();
                }
            }
            ui.separator();
            if theme::nav_row(ui, Icon::Sliders, "Manage connections…", false).clicked() {
                actions.push(Action::Connections);
                ui.close();
            }
            if self.s3.is_some() && theme::nav_row(ui, Icon::Power, "Disconnect", false).clicked() {
                actions.push(Action::Disconnect);
                ui.close();
            }
        });

        // ---- buckets
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            theme::caption(ui, "Buckets");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.buckets.is_empty() {
                    ui.label(RichText::new(self.buckets.len().to_string()).size(11.0).color(p.text_faint));
                }
            });
        });
        ui.add_space(4.0);
        let footer_h = 96.0;
        egui::ScrollArea::vertical().max_height(ui.available_height() - footer_h).auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            if self.buckets.is_empty() {
                let msg = if self.s3.is_none() { "Connect to see buckets" } else { "No buckets visible" };
                ui.add_space(6.0);
                ui.label(RichText::new(msg).size(12.5).color(p.text_faint));
            }
            for b in &self.buckets {
                let mut resp = theme::nav_row(ui, Icon::Bucket, b.label(), b.name == self.nav.bucket);
                if b.label() != b.name || !b.description.is_empty() {
                    let tip = [b.name.as_str(), b.description.as_str()].into_iter().filter(|t| !t.is_empty());
                    resp = resp.on_hover_text(tip.collect::<Vec<_>>().join("\n"));
                }
                if resp.clicked() {
                    go_bucket = Some(b.name.clone());
                }
            }
        });

        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.label(RichText::new(format!("Version {}", update::current_version())).size(11.0).color(p.text_faint));
            ui.add_space(2.0);
            let label = if self.checking_update { "Checking for updates..." } else { "Check for updates" };
            if theme::nav_row(ui, Icon::Refresh, label, false).clicked() && !self.checking_update {
                actions.push(Action::CheckUpdates);
            }
            if theme::nav_row(ui, Icon::Sliders, "Manage connections", false).clicked() {
                actions.push(Action::Connections);
            }
        });

        if let Some(b) = go_bucket {
            self.navigate(b, String::new());
        }
    }

    /// Folder title with primary actions, then a contextual selection bar.
    fn action_bar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let p = Palette::of(ui.ctx());
        let busy = self.transfer.is_some();
        let has_bucket = !self.nav.bucket.is_empty() && self.s3.is_some();
        ui.horizontal(|ui| {
            let title = self
                .nav
                .prefix
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(if self.nav.bucket.is_empty() { "Files" } else { self.bucket_label() });
            ui.label(RichText::new(title).font(theme::semibold(22.0)).color(p.text));
            if self.loading {
                ui.add_space(4.0);
                ui.add(egui::Spinner::new().size(14.0).color(p.accent));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let resp = theme::button(ui, Kind::Primary, Some(Icon::Upload), "Upload", has_bucket && !busy);
                egui::Popup::menu(&resp).width(190.0).show(|ui| {
                    if theme::nav_row(ui, Icon::File, "Upload files…", false).clicked() {
                        actions.push(Action::UploadFiles);
                        ui.close();
                    }
                    if theme::nav_row(ui, Icon::Folder, "Upload folder…", false).clicked() {
                        actions.push(Action::UploadFolder);
                        ui.close();
                    }
                });
                if theme::button(ui, Kind::Secondary, Some(Icon::FolderPlus), "New folder", has_bucket && !busy).clicked() {
                    actions.push(Action::NewFolder);
                }
            });
        });
        ui.add_space(10.0);

        // selection bar: always reserves its height so the table does not jump
        let sel = self.list.selected_entries();
        let files = sel.iter().filter(|e| !e.is_dir).count();
        egui::Frame::new()
            .fill(if self.list.has_selection() { p.accent_soft } else { Color32::TRANSPARENT })
            .corner_radius(theme::RADIUS)
            .inner_margin(Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(32.0);
                ui.horizontal_centered(|ui| {
                    if sel.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new(self.list.summary()).size(12.5).color(p.text_faint));
                        return;
                    }
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("{} selected", sel.len())).font(theme::semibold(13.0)).color(p.accent));
                    ui.add_space(8.0);
                    let mut b = |ui: &mut Ui, kind, icon, text: &str, enabled: bool, a: Action| {
                        if theme::button(ui, kind, Some(icon), text, enabled).clicked() {
                            actions.push(a);
                        }
                    };
                    let single_file = sel.len() == 1 && files == 1;
                    b(ui, Kind::Ghost, Icon::Open, "Open", sel.len() == 1 && !busy, Action::Open);
                    b(ui, Kind::Ghost, Icon::Download, "Download", !busy, Action::Download);
                    b(ui, Kind::Ghost, Icon::Copy, "Copy path", true, Action::CopyKey);
                    b(ui, Kind::Ghost, Icon::Link, "Share link", files > 0, Action::Presign);
                    b(ui, Kind::Ghost, Icon::Edit, "Rename", single_file && !busy, Action::Rename);
                    b(ui, Kind::Ghost, Icon::Info, "Properties", sel.len() == 1, Action::Properties);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        b(ui, Kind::Danger, Icon::Trash, "Delete", !busy, Action::Delete);
                    });
                });
            });
        ui.add_space(8.0);
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let p = Palette::of(ui.ctx());
        ui.horizontal_centered(|ui| {
            if let Some(t) = &self.transfer {
                let (done, total) = (t.done.load(Ordering::Relaxed), t.total.load(Ordering::Relaxed));
                let label = t.label.lock().unwrap().clone();
                if total > 0 {
                    theme::progress(ui, done as f32 / total as f32, 180.0);
                    ui.label(
                        RichText::new(format!("{:>3.0}%", 100.0 * done as f64 / total as f64)).font(theme::semibold(12.0)).color(p.accent),
                    );
                    ui.label(RichText::new(format!("{label}  ·  {} / {}", human_size(done), human_size(total))).size(12.0).color(p.text_dim));
                } else {
                    ui.add(egui::Spinner::new().size(12.0).color(p.accent));
                    ui.label(RichText::new(label).size(12.0).color(p.text_dim));
                }
                if ui.add(egui::Button::new(RichText::new("Cancel").size(12.0).color(p.danger)).frame(false)).clicked() {
                    t.cancel.store(true, Ordering::Relaxed);
                }
            } else {
                let color = if self.loading {
                    p.accent
                } else if self.s3.is_some() {
                    p.success
                } else {
                    p.text_faint
                };
                let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 3.5, color);
                ui.label(RichText::new(&self.status).size(12.0).color(p.text_dim));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.cfg.url.is_empty() {
                    ui.label(RichText::new(&self.cfg.url).size(11.5).color(p.text_faint));
                }
            });
        });
    }

    fn table(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let p = Palette::of(ui.ctx());
        self.list.refresh_view();
        let card = egui::Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(theme::RADIUS_LG)
            .inner_margin(Margin { left: 6, right: 6, top: 4, bottom: 4 });

        if self.list.view_len() == 0 {
            card.show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.empty_state(ui, actions);
            });
            return;
        }

        card.show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.style_mut().interaction.selectable_labels = false;
            ui.style_mut().spacing.item_spacing.x = 0.0;
            let list = &self.list;
            let (sort, sort_desc) = list.sort();
            let (mut clicked, mut double, mut right) = (None, None, None);
            let mut sort_click = None;
            let mut menu: Option<Action> = None;
            let row_h = 36.0;

            TableBuilder::new(ui)
                .striped(false)
                .sense(Sense::click())
                .resizable(true)
                .cell_layout(Layout::left_to_right(Align::Center))
                .column(Column::remainder().at_least(240.0).clip(true))
                .column(Column::initial(100.0).at_least(60.0))
                .column(Column::initial(160.0).at_least(90.0))
                .column(Column::initial(130.0).at_least(60.0).clip(true))
                .header(34.0, |mut h| {
                    for (col, label, right_align) in [
                        (SortCol::Name, "Name", false),
                        (SortCol::Size, "Size", true),
                        (SortCol::Modified, "Modified", false),
                        (SortCol::Kind, "Type", false),
                    ] {
                        h.col(|ui| {
                            let layout = if right_align { Layout::right_to_left(Align::Center) } else { Layout::left_to_right(Align::Center) };
                            ui.with_layout(layout, |ui| {
                                ui.add_space(12.0);
                                let active = sort == col;
                                let text = RichText::new(label.to_uppercase())
                                    .font(theme::semibold(10.5))
                                    .extra_letter_spacing(1.0)
                                    .color(if active { p.accent } else { p.text_faint });
                                let resp = ui.add(egui::Label::new(text).sense(Sense::click()));
                                if active {
                                    let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                                    let r = if right_align { r } else { r.translate(vec2(2.0, 0.0)) };
                                    let icon = if sort_desc { Icon::ChevronDown } else { Icon::Up };
                                    icons::paint(ui.painter(), r, icon, p.accent);
                                }
                                if resp.clicked() {
                                    sort_click = Some(col);
                                }
                                ui.add_space(12.0);
                            });
                        });
                    }
                })
                .body(|body| {
                    body.rows(row_h, list.view_len(), |mut row| {
                        let i = row.index();
                        let Some(e) = list.row(i) else { return };
                        let selected = list.is_selected(e);
                        row.set_selected(selected);
                        row.col(|ui| {
                            let cell = ui.max_rect();
                            if selected {
                                let bar = Rect::from_min_size(egui::pos2(cell.left(), cell.top() + 9.0), vec2(3.0, cell.height() - 18.0));
                                ui.painter().rect_filled(bar, 2, p.accent);
                            }
                            ui.add_space(14.0);
                            let (r, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                            if e.is_dir {
                                icons::folder_filled(ui.painter(), r, p.accent);
                            } else {
                                icons::file_badge(ui.painter(), r, p.text_dim, kind_color(&p, &e.name));
                            }
                            ui.add_space(10.0);
                            let font = if e.is_dir { theme::semibold(13.5) } else { FontId::proportional(13.5) };
                            ui.add(egui::Label::new(RichText::new(&e.name).font(font).color(p.text)).truncate());
                        });
                        row.col(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add_space(12.0);
                                let text = if e.is_dir { "—".to_string() } else { human_size(e.size) };
                                ui.label(RichText::new(text).font(FontId::monospace(12.5)).color(p.text_dim));
                            });
                        });
                        row.col(|ui| {
                            ui.add_space(12.0);
                            ui.label(RichText::new(fmt_time(e.modified)).size(13.0).color(p.text_dim));
                        });
                        row.col(|ui| {
                            ui.add_space(12.0);
                            ui.add(egui::Label::new(RichText::new(&e.kind).size(12.5).color(p.text_faint)).truncate());
                        });
                        let resp = row.response();
                        if resp.double_clicked() {
                            double = Some(i);
                        } else if resp.clicked() {
                            let m = resp.ctx.input(|inp| inp.modifiers);
                            clicked = Some((i, Click { toggle: m.command, range: m.shift }));
                        }
                        if resp.secondary_clicked() {
                            right = Some(i);
                        }
                        resp.context_menu(|ui| {
                            ui.set_min_width(200.0);
                            let file_only = !e.is_dir;
                            for (icon, label, a, enabled) in [
                                (Icon::Open, "Open", Action::Open, true),
                                (Icon::Download, "Download…", Action::Download, true),
                                (Icon::Copy, "Copy s3:// path", Action::CopyKey, true),
                                (Icon::Link, "Copy presigned URL…", Action::Presign, file_only),
                                (Icon::Edit, "Rename…", Action::Rename, file_only),
                                (Icon::Info, "Properties", Action::Properties, true),
                                (Icon::Trash, "Delete", Action::Delete, true),
                            ] {
                                if matches!(a, Action::Delete | Action::CopyKey) {
                                    ui.separator();
                                }
                                if ui.add_enabled_ui(enabled, |ui| theme::nav_row(ui, icon, label, false)).inner.clicked() {
                                    menu = Some(a);
                                    ui.close();
                                }
                            }
                        });
                    });
                });

            if let Some(col) = sort_click {
                self.list.sort_by(col);
            }
            if let Some((i, m)) = clicked {
                self.list.click(i, m);
            }
            if let Some(i) = right {
                self.list.context_click(i);
            }
            if let Some(i) = double {
                self.list.select_only(i);
                actions.push(Action::Open);
            }
            if let Some(a) = menu {
                actions.push(a);
            }
        });
    }

    fn empty_state(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let p = Palette::of(ui.ctx());
        let (icon, title, sub, cta): (Icon, &str, String, Option<(&str, Action)>) = if self.loading {
            (Icon::Refresh, "Loading", format!("Listing {} …", self.nav.s3_url()), None)
        } else if self.s3.is_none() {
            (Icon::Server, "No connection", "Pick a saved connection or add a new endpoint.".into(), Some(("Open connections", Action::Connections)))
        } else if self.nav.bucket.is_empty() {
            (Icon::Bucket, "No bucket selected", "Choose a bucket from the sidebar, or set a default bucket for this connection.".into(), None)
        } else if !self.list.filter().is_empty() {
            (Icon::Search, "No matches", format!("Nothing in this folder matches \u{201c}{}\u{201d}.", self.list.filter()), None)
        } else {
            (Icon::Folder, "This folder is empty", "Upload files or create a folder to get started.".into(), Some(("Upload files", Action::UploadFiles)))
        };
        let h = ui.available_height();
        ui.vertical_centered(|ui| {
            ui.add_space((h * 0.5 - 110.0).max(24.0));
            let (r, _) = ui.allocate_exact_size(Vec2::splat(76.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 38.0, p.accent_soft);
            ui.painter().circle_stroke(r.center(), 38.0, Stroke::new(1.0, p.accent.gamma_multiply(0.35)));
            if self.loading {
                let sr = Rect::from_center_size(r.center(), Vec2::splat(30.0));
                ui.put(sr, egui::Spinner::new().size(30.0).color(p.accent));
            } else {
                icons::paint(ui.painter(), Rect::from_center_size(r.center(), Vec2::splat(32.0)), icon, p.accent);
            }
            ui.add_space(16.0);
            ui.label(RichText::new(title).font(theme::semibold(17.0)).color(p.text));
            ui.add_space(2.0);
            ui.label(RichText::new(sub).size(13.0).color(p.text_dim));
            if let Some((label, action)) = cta {
                ui.add_space(14.0);
                let galley_w = 160.0;
                ui.allocate_ui_with_layout(vec2(galley_w, 34.0), Layout::top_down(Align::Center), |ui| {
                    if theme::button(ui, Kind::Primary, None, label, self.transfer.is_none()).clicked() {
                        actions.push(action);
                    }
                });
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let mut dialog = std::mem::replace(&mut self.dialog, Dialog::None);
        if matches!(dialog, Dialog::None) {
            return;
        }
        let p = Palette::of(ctx);
        let mut outcome = Outcome::Keep;
        let active = self.cfg.name.clone();
        let frame = egui::Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border_strong))
            .corner_radius(16)
            .inner_margin(Margin::same(24))
            .shadow(ctx.global_style().visuals.window_shadow);
        let backdrop = Color32::from_black_alpha(if ctx.theme() == egui::Theme::Dark { 150 } else { 90 });
        let modal = egui::Modal::new(egui::Id::unique("dialog")).frame(frame).backdrop_color(backdrop).show(ctx, |ui| {
            ui.set_min_width(400.0);
            ui.set_max_width(560.0);
            let buttons = |ui: &mut Ui, ok: &str, ok_kind: Kind, cancel: Option<&str>, outcome: &mut Outcome| {
                ui.add_space(20.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::button(ui, ok_kind, None, ok, true).clicked() {
                        *outcome = Outcome::Confirm;
                    }
                    if let Some(c) = cancel
                        && theme::button(ui, Kind::Ghost, None, c, true).clicked()
                    {
                        *outcome = Outcome::Close;
                    }
                });
            };
            match &mut dialog {
                Dialog::Info { title, text } => {
                    let error = title.contains("fail") || title.contains("error") || title.contains("Error") || title.contains("Could not");
                    dialog_title(ui, Icon::Info, title, if error { p.danger } else { p.accent });
                    egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(text.as_str()).color(p.text_dim)).selectable(true));
                    });
                    buttons(ui, "OK", Kind::Primary, None, &mut outcome);
                }
                Dialog::ConfirmDelete(items) => {
                    let dirs = items.iter().filter(|e| e.is_dir).count();
                    dialog_title(ui, Icon::Trash, "Delete items", p.danger);
                    let what = match items.as_slice() {
                        [one] => format!("\u{201c}{}\u{201d}", one.name),
                        _ => format!("{} items", items.len()),
                    };
                    ui.label(RichText::new(format!("Permanently delete {what}?")).color(p.text));
                    if dirs > 0 {
                        ui.label(RichText::new(format!("Includes {dirs} folder(s) and everything inside them.")).color(p.text_dim));
                    }
                    ui.add_space(8.0);
                    theme::chip(ui, "This cannot be undone", p.danger);
                    buttons(ui, "Delete", Kind::DangerSolid, Some("Cancel"), &mut outcome);
                }
                Dialog::ConfirmOverwrite { names, .. } => {
                    dialog_title(ui, Icon::Copy, "Replace existing items?", p.warn);
                    ui.label(RichText::new(format!("{} item(s) already exist here:", names.len())).color(p.text_dim));
                    ui.add_space(6.0);
                    egui::Frame::new().fill(p.bg).corner_radius(theme::RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for n in names.iter().take(10) {
                            ui.label(RichText::new(n).font(FontId::monospace(12.5)).color(p.text));
                        }
                        if names.len() > 10 {
                            ui.label(RichText::new(format!("and {} more", names.len() - 10)).color(p.text_faint));
                        }
                    });
                    buttons(ui, "Replace", Kind::Primary, Some("Cancel"), &mut outcome);
                }
                Dialog::Input { title, label, value, kind } => {
                    let icon = match kind {
                        InputKind::NewFolder => Icon::FolderPlus,
                        InputKind::Rename(_) => Icon::Edit,
                        InputKind::Presign(_) => Icon::Link,
                    };
                    dialog_title(ui, icon, title, p.accent);
                    ui.label(RichText::new(label.as_str()).size(12.5).color(p.text_dim));
                    ui.add_space(2.0);
                    let r = ui.add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY).margin(Margin::symmetric(10, 8)));
                    if ui.memory(|m| m.focused().is_none()) {
                        r.request_focus();
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        outcome = Outcome::Confirm;
                    }
                    buttons(ui, "Confirm", Kind::Primary, Some("Cancel"), &mut outcome);
                }
                Dialog::Connections(m) => connection_manager(ui, m, &active, &self.store.path, &mut outcome),
                Dialog::Update(rel) => {
                    dialog_title(ui, Icon::Download, "Update available", p.accent);
                    let text = format!("S3 Surfer {} is available. You have {}.", rel.version, update::current_version());
                    ui.label(RichText::new(text).color(p.text));
                    if !rel.notes.is_empty() {
                        ui.add_space(8.0);
                        egui::Frame::new().fill(p.bg).corner_radius(theme::RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                ui.add(egui::Label::new(RichText::new(rel.notes.as_str()).size(12.5).color(p.text_dim)).selectable(true));
                            });
                        });
                    }
                    ui.add_space(6.0);
                    ui.label(RichText::new("S3 Surfer will restart after the update is installed.").size(12.0).color(p.text_faint));
                    ui.add_space(20.0);
                    ui.horizontal(|ui| {
                        if theme::button(ui, Kind::Ghost, None, "Skip this version", true).clicked() {
                            outcome = Outcome::Alt;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::button(ui, Kind::Primary, Some(Icon::Download), "Update & restart", true).clicked() {
                                outcome = Outcome::Confirm;
                            }
                            if theme::button(ui, Kind::Ghost, None, "Later", true).clicked() {
                                outcome = Outcome::Close;
                            }
                        });
                    });
                }
                Dialog::UpdateFailed { text, .. } => {
                    dialog_title(ui, Icon::Info, "Update failed", p.danger);
                    ui.add(egui::Label::new(RichText::new(text.as_str()).color(p.text_dim)).selectable(true));
                    ui.add_space(6.0);
                    ui.label(RichText::new("You can download the new version from the release page instead.").size(12.5).color(p.text_dim));
                    buttons(ui, "Open release page", Kind::Primary, Some("Close"), &mut outcome);
                }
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
            Outcome::Alt => self.alt(dialog),
        }
    }

    /// Borderless-window chrome: resize from the edges and a hairline outline.
    fn window_frame(&mut self, ctx: &egui::Context, p: &Palette) {
        if let Some(dir) = self.resize_edge {
            use egui::{CursorIcon as C, ResizeDirection as D};
            ctx.set_cursor_icon(match dir {
                D::North | D::South => C::ResizeVertical,
                D::East | D::West => C::ResizeHorizontal,
                D::NorthWest | D::SouthEast => C::ResizeNwSe,
                D::NorthEast | D::SouthWest => C::ResizeNeSw,
            });
            if ctx.input(|i| i.pointer.primary_pressed()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
            }
        }
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if !maximized {
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("window_border")));
            painter.rect_stroke(ctx.content_rect(), 0, Stroke::new(1.0, p.border_strong), egui::StrokeKind::Inside);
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
        if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
            ctx.memory_mut(|m| m.request_focus(egui::Id::unique("filter")));
        }
    }
}

const SIDEBAR_W: f32 = 248.0;

/// Which window edge (if any) the pointer is close enough to resize from.
fn window_edge(ctx: &egui::Context) -> Option<egui::ResizeDirection> {
    use egui::ResizeDirection as D;
    const GRIP: f32 = 5.0;
    let (pos, maximized) = ctx.input(|i| (i.pointer.hover_pos(), i.viewport().maximized.unwrap_or(false)));
    if maximized || egui::Popup::is_any_open(ctx) {
        return None;
    }
    let (pos, r) = (pos?, ctx.content_rect());
    let (w, e) = (pos.x - r.left() < GRIP, r.right() - pos.x < GRIP);
    let (n, s) = (pos.y - r.top() < GRIP, r.bottom() - pos.y < GRIP);
    match (n, s, w, e) {
        (true, _, true, _) => Some(D::NorthWest),
        (true, _, _, true) => Some(D::NorthEast),
        (_, true, true, _) => Some(D::SouthWest),
        (_, true, _, true) => Some(D::SouthEast),
        (true, ..) => Some(D::North),
        (_, true, ..) => Some(D::South),
        (.., true, _) => Some(D::West),
        (.., true) => Some(D::East),
        _ => None,
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = Palette::of(&ctx);
        self.drain();
        self.list.refresh_view();
        let mut actions = Vec::new();
        let mut theme_choice = None;
        self.resize_edge = window_edge(&ctx);

        let bar = |fill: Color32, m: Margin| egui::Frame::new().fill(fill).inner_margin(m);
        egui::Panel::top("header")
            .exact_size(56.0)
            .frame(bar(p.surface, Margin { left: 16, right: 0, top: 0, bottom: 0 }))
            .show(ui, |ui| self.header(ui, &mut actions, &mut theme_choice));
        egui::Panel::bottom("status")
            .exact_size(30.0)
            .frame(bar(p.surface, Margin::symmetric(16, 4)))
            .show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("sidebar")
            .exact_size(SIDEBAR_W)
            .resizable(false)
            .frame(bar(p.bg, Margin::same(12)))
            .show(ui, |ui| self.sidebar(ui, &mut actions));
        egui::CentralPanel::default().frame(bar(p.bg, Margin { left: 20, right: 20, top: 18, bottom: 14 })).show(ui, |ui| {
            self.action_bar(ui, &mut actions);
            self.table(ui, &mut actions);
        });
        self.dialogs(&ctx);
        self.keys(&ctx, &mut actions);
        self.window_frame(&ctx, &p);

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

fn connection_manager(ui: &mut Ui, m: &mut Manager, active: &str, store_path: &Path, outcome: &mut Outcome) {
    let p = Palette::of(ui.ctx());
    ui.set_max_width(760.0);
    dialog_title(ui, Icon::Server, "Connections", p.accent);
    ui.horizontal_top(|ui| {
        // ---- profile list
        ui.vertical(|ui| {
            ui.set_width(210.0);
            egui::Frame::new().fill(p.bg).corner_radius(theme::RADIUS_LG).inner_margin(Margin::same(6)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(280.0);
                egui::ScrollArea::vertical().id_salt("conn_list").max_height(280.0).auto_shrink([false, true]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (i, (orig, c)) in m.items.iter().enumerate() {
                        let mut label = if c.name.trim().is_empty() { "(unnamed)".to_string() } else { c.name.clone() };
                        if !active.is_empty() && orig.as_deref() == Some(active) {
                            label += "  \u{25CF}";
                        }
                        if theme::nav_row(ui, Icon::Server, &label, i == m.sel).on_hover_text(&c.url).clicked() {
                            m.sel = i;
                        }
                    }
                });
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if theme::button(ui, Kind::Secondary, Some(Icon::Plus), "New", true).clicked() {
                    m.add_new();
                }
                if theme::icon_button(ui, Icon::Copy, "Duplicate", !m.items.is_empty()).clicked() {
                    m.duplicate();
                }
                if theme::icon_button(ui, Icon::Trash, "Delete", !m.items.is_empty()).clicked() {
                    m.remove_selected();
                }
            });
        });
        // No `ui.separator()` here: in a horizontal layout it stretches to the available height,
        // which is unbounded inside a modal, so the dialog grows off-screen.
        ui.add_space(20.0);
        // ---- selected profile
        ui.vertical(|ui| {
            let c = m.selected_mut();
            let field = |ui: &mut Ui, label: &str, v: &mut String, password: bool, hint: &str, w: f32| {
                ui.vertical(|ui| {
                    ui.set_width(w);
                    ui.label(RichText::new(label).size(12.0).color(p.text_dim));
                    ui.add(
                        egui::TextEdit::singleline(v)
                            .password(password)
                            .hint_text(RichText::new(hint).color(p.text_faint))
                            .margin(Margin::symmetric(10, 7))
                            .desired_width(w),
                    );
                });
            };
            let (full, half) = (460.0, 222.0);
            ui.spacing_mut().item_spacing = vec2(16.0, 12.0);
            ui.horizontal(|ui| {
                field(ui, "Name", &mut c.name, false, "My storage", half);
                field(ui, "Region", &mut c.region, false, "us-east-1", half);
            });
            field(ui, "Endpoint URL", &mut c.url, false, "https://s3.example.com", full);
            ui.horizontal(|ui| {
                field(ui, "Access key", &mut c.access_key, false, "", half);
                field(ui, "Secret key", &mut c.secret_key, true, "", half);
            });
            ui.horizontal(|ui| {
                field(ui, "Default bucket", &mut c.bucket, false, "optional", half);
                field(ui, "Verify SSL", &mut c.verify_ssl, false, "true / false / path to CA .pem", half);
            });
            ui.label(
                RichText::new("Verify SSL: false skips certificate checks, true uses the Windows trust store, or give a path to a CA .pem file.")
                    .size(11.5)
                    .color(p.text_faint),
            );
            bucket_editor(ui, &mut c.buckets, full);
            if !c.is_complete() {
                theme::chip(ui, "Endpoint URL, access key and secret key are required", p.warn);
            }
        });
    });
    if let Some(e) = &m.error {
        ui.add_space(6.0);
        theme::chip(ui, e, p.danger);
    }
    ui.add_space(16.0);
    let can_connect = m.selected().is_complete();
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("Saved to {}", store_path.display())).size(11.0).color(p.text_faint));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::button(ui, Kind::Primary, Some(Icon::Power), "Save & connect", can_connect).clicked() {
                m.connect = true;
                *outcome = Outcome::Confirm;
            }
            if theme::button(ui, Kind::Secondary, None, "Save", true).clicked() {
                m.connect = false;
                *outcome = Outcome::Confirm;
            }
            if theme::button(ui, Kind::Ghost, None, "Cancel", true).clicked() {
                *outcome = Outcome::Close;
            }
        });
    });
}

/// Editable table of a profile's predefined buckets (name, alias, description).
fn bucket_editor(ui: &mut Ui, buckets: &mut Vec<BucketDef>, width: f32) {
    let p = Palette::of(ui.ctx());
    ui.vertical(|ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Predefined buckets").size(12.0).color(p.text_dim));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::button(ui, Kind::Ghost, Some(Icon::Plus), "Add bucket", true).clicked() {
                    buckets.push(BucketDef::default());
                }
            });
        });
        if buckets.is_empty() {
            ui.label(
                RichText::new("Always shown in the sidebar, even when the server does not allow listing buckets. Add an alias or description to label them.")
                    .size(11.5)
                    .color(p.text_faint),
            );
            return;
        }
        let gap = 8.0;
        let trash = 28.0;
        let (name_w, alias_w) = (140.0, 120.0);
        let desc_w = width - name_w - alias_w - trash - gap * 3.0;
        let mut remove = None;
        egui::ScrollArea::vertical().id_salt("bucket_defs").max_height(150.0).auto_shrink([false, true]).show(ui, |ui| {
            for (i, b) in buckets.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    let cell = |ui: &mut Ui, v: &mut String, hint: &str, w: f32| {
                        ui.add(
                            egui::TextEdit::singleline(v)
                                .hint_text(RichText::new(hint).color(p.text_faint))
                                .margin(Margin::symmetric(8, 6))
                                .desired_width(w),
                        );
                    };
                    cell(ui, &mut b.name, "bucket-name", name_w);
                    cell(ui, &mut b.alias, "alias", alias_w);
                    cell(ui, &mut b.description, "description", desc_w);
                    if theme::icon_button(ui, Icon::Trash, "Remove", true).clicked() {
                        remove = Some(i);
                    }
                });
            }
        });
        if let Some(i) = remove {
            buckets.remove(i);
        }
    });
}

// ----------------------------------------------------------------------------- helpers

fn dialog_title(ui: &mut Ui, icon: Icon, title: &str, color: Color32) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
        ui.painter().rect_filled(r, 10, color.gamma_multiply(0.15));
        icons::paint(ui.painter(), r.shrink(9.0), icon, color);
        ui.add_space(6.0);
        ui.label(RichText::new(title).font(theme::semibold(18.0)).color(Palette::of(ui.ctx()).text));
    });
    ui.add_space(14.0);
}

fn crumb(ui: &mut Ui, text: &str, current: bool) -> egui::Response {
    let p = Palette::of(ui.ctx());
    let font = if current { theme::semibold(13.5) } else { FontId::proportional(13.5) };
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(10.0, 6.0), Sense::click());
    let color = if resp.hovered() {
        p.accent
    } else if current {
        p.text
    } else {
        p.text_dim
    };
    if resp.hovered() {
        ui.painter().rect_filled(rect, 6, p.raised);
    }
    ui.painter().galley_with_override_text_color(rect.center() - galley.size() / 2.0, galley, color);
    resp
}

fn chevron(ui: &mut Ui, p: &Palette) {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
    icons::paint(ui.painter(), r, Icon::ChevronRight, p.text_faint);
}

/// Accent colour hinting at a file's type in the listing.
fn kind_color(p: &Palette, name: &str) -> Color32 {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" => Color32::from_rgb(0xF4, 0x72, 0xB6),
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "mp3" | "wav" | "flac" => Color32::from_rgb(0xFB, 0x92, 0x3C),
        "zip" | "gz" | "tgz" | "tar" | "7z" | "rar" | "bz2" | "xz" | "zst" => Color32::from_rgb(0xFA, 0xCC, 0x15),
        "csv" | "xlsx" | "xls" | "parquet" | "json" | "xml" | "yaml" | "yml" | "sql" | "db" => p.success,
        "pdf" | "doc" | "docx" | "txt" | "md" | "ppt" | "pptx" | "rtf" => Color32::from_rgb(0x60, 0xA5, 0xFA),
        "rs" | "py" | "js" | "ts" | "go" | "java" | "c" | "cpp" | "h" | "sh" | "ps1" | "html" | "css" => p.accent2,
        _ => p.text_faint,
    }
}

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
