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

use eframe::egui::{self, Align, Key, Layout, RichText, Sense};
use egui_extras::{Column, TableBuilder};

use crate::browser::{self, Click, Listing, Nav, SortCol};
use crate::config::{Config, Store};
use crate::manager::{AfterSave, Manager};
use crate::ops::{self, file_name};
use crate::s3::{Cancelled, Entry, S3, Transfer, fmt_time, human_size};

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
    nav: Nav,
    path_edit: String,
    list: Listing,

    loading: bool,
    generation: Arc<AtomicU64>,
    status: String,
    transfer: Option<Arc<Transfer>>,
    dialog: Dialog,
    start_at: Option<(String, String)>,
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
            list: Listing::default(),
            loading: false,
            generation: Arc::new(AtomicU64::new(0)),
            status: "Ready".into(),
            transfer: None,
            dialog: Dialog::None,
            start_at: std::env::args().nth(1).and_then(|a| browser::parse_location(&a)),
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

    fn info(&mut self, title: &str, text: &str) {
        self.dialog = Dialog::Info { title: title.into(), text: text.into() };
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
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title("S3 Browser".into()));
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
        let (list, bucket, prefix) = browser::initial_location(list, &self.cfg.bucket, self.start_at.take());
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
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("S3 Browser - {} - {}", self.cfg.name, self.nav.s3_url())));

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
            Dialog::Info { .. } | Dialog::None => {}
        }
    }

    // ------------------------------------------------------------------ drawing

    fn toolbar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let mut go_bucket: Option<String> = None;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let busy = self.transfer.is_some();
            let has_sel = self.list.has_selection();
            let mut btn = |ui: &mut egui::Ui, enabled: bool, text: &str, tip: &str, a: Action| {
                if ui.add_enabled(enabled, egui::Button::new(text)).on_hover_text(tip).clicked() {
                    actions.push(a);
                }
            };
            btn(ui, self.nav.can_back(), "⬅", "Back (Alt+Left)", Action::Back);
            btn(ui, self.nav.can_forward(), "➡", "Forward (Alt+Right)", Action::Forward);
            btn(ui, self.nav.can_up(), "⬆ Up", "Parent folder (Backspace)", Action::Up);
            btn(ui, true, "🔄 Refresh", "Reload (F5)", Action::Refresh);
            ui.separator();
            btn(ui, !busy, "📤 Upload files", "Upload files into this folder", Action::UploadFiles);
            btn(ui, !busy, "📁 Upload folder", "Upload a folder recursively", Action::UploadFolder);
            btn(ui, !busy && has_sel, "📥 Download", "Download selection", Action::Download);
            btn(ui, !busy, "➕ New folder", "Create a folder here", Action::NewFolder);
            btn(ui, !busy && has_sel, "🗑 Delete", "Delete selection (Del)", Action::Delete);
            ui.separator();
            ui.label("Bucket");
            egui::ComboBox::from_id_salt("bucket")
                .selected_text(if self.nav.bucket.is_empty() { "-" } else { &self.nav.bucket })
                .width(180.0)
                .show_ui(ui, |ui| {
                    for b in &self.buckets {
                        if ui.selectable_label(*b == self.nav.bucket, b).clicked() {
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
                self.navigate(self.nav.bucket.clone(), p);
            }
            ui.label("Filter");
            let r = egui::TextEdit::singleline(self.list.filter_mut()).hint_text("name contains…").desired_width(ui.available_width());
            if ui.add(r).changed() {
                self.list.filter_changed();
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
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(self.list.summary()));
        });
        ui.add_space(3.0);
    }

    fn table(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        self.list.refresh_view();
        if self.list.view_len() == 0 {
            ui.centered_and_justified(|ui| {
                if self.loading {
                    ui.spinner();
                } else if self.s3.is_none() {
                    ui.label("Not connected - choose a connection, or File > Connections...");
                } else {
                    ui.weak(if self.list.filter().is_empty() { "This folder is empty" } else { "No items match the filter" });
                }
            });
            return;
        }

        ui.style_mut().interaction.selectable_labels = false;
        let list = &self.list;
        let (sort, sort_desc) = list.sort();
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
                        let arrow = if sort == col { if sort_desc { " ⬇" } else { " ⬆" } } else { "" };
                        if ui.add(egui::Button::new(RichText::new(format!("{label}{arrow}")).strong()).frame(false)).clicked() {
                            sort_click = Some(col);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, list.view_len(), |mut row| {
                    let i = row.index();
                    let Some(e) = list.row(i) else { return };
                    row.set_selected(list.is_selected(e));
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
                        let m = resp.ctx.input(|inp| inp.modifiers);
                        clicked = Some((i, Click { toggle: m.command, range: m.shift }));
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
        self.list.refresh_view();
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
                    m.add_new();
                }
                if ui.button("Duplicate").clicked() {
                    m.duplicate();
                }
                if ui.add_enabled(!m.items.is_empty(), egui::Button::new("🗑 Delete")).clicked() {
                    m.remove_selected();
                }
            });
        });
        // No `ui.separator()` here: in a horizontal layout it stretches to the available height,
        // which is unbounded inside a modal, so the dialog grows off-screen.
        ui.add_space(12.0);
        // ---- selected profile
        ui.vertical(|ui| {
            let c = m.selected_mut();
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
    let can_connect = m.selected().is_complete();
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
