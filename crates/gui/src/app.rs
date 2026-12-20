use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use datadrop_core::sql::{self, Dialect};
use datadrop_core::{
    Catalog, Command, ConfigDir, CoreError, Driver, ExportFormat, ObjectKind, Output,
    ProfileSummary, QueryOutput, StatementError, command::TransactionAction,
};
use datadrop_core::{edit, export};
use egui::{FontId, Key, KeyboardShortcut, Margin, Modifiers, RichText, Stroke};
use egui_phosphor::regular as icon;

use crate::backend::{Backend, Task, poll};
use crate::browser::{Browser, BrowserAction};
use crate::diagram_view::DiagramView;
use crate::diff_dialog::{DiffDialog, DiffDone};
use crate::editor::{self, Document, Find, ResultView, ScanCheck};
use crate::grid_edit::{Editability, Review};
use crate::history_view::{HistoryAction, HistoryView};
use crate::import_dialog::{ImportDialog, ImportDone};
use crate::kit::{self, ModalExt};
use crate::native_menu::MenuCommand;
use crate::params_dialog::{ParamPrompt, ParamsDone, Then};
use crate::profile_form::{FormDone, ProfileForm, TrustPrompt};
use crate::results::{self, ResultsAction};
use crate::settings::{Settings, Theme};
use crate::table_editor::{EditorDone, TableEditor};
use crate::theme;
use crate::welcome::{self, WelcomeAction};

pub enum ConfirmKind {
    CloseTab(u64),
    Quit,
    DeleteProfile(String),
    ClearHistory,
    /// The tab has grid edits that weren't saved; then do this.
    DiscardEdits(u64, AfterDiscard),
    /// Closing a tab with a transaction open.
    OpenTransaction(u64),
    /// Running a DynamoDB query in the tab that scans a table.
    Scan {
        doc: u64,
        profile: String,
        sql: String,
    },
}

pub enum AfterDiscard {
    Run(Box<Command>, ResultView),
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LeftView {
    Connections,
    History,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProfileList {
    Pending,
    Ready,
    Failed,
}

struct OpeningFile {
    task: Option<Task>,
    path: PathBuf,
}

enum CatalogState {
    Loading(Option<Task>),
    Ready(Arc<Catalog>),
    Failed,
}

pub struct Confirm {
    pub kind: ConfirmKind,
    pub title: String,
    pub text: String,
}

pub struct App {
    pub backend: Backend,
    pub settings: Settings,
    saved_settings: Settings,
    pub profiles: Vec<ProfileSummary>,
    profiles_task: Option<Task>,
    profile_list: ProfileList,
    opening_file: Option<OpeningFile>,
    pending_db_files: VecDeque<PathBuf>,
    pub docs: Vec<Document>,
    pub active: usize,
    next_id: u64,
    untitled_count: usize,
    pub browser: Browser,
    pub left: LeftView,
    pub history: HistoryView,
    pub find: Find,
    /// Tables and columns per connection, for autocompletion.
    catalogs: HashMap<String, CatalogState>,
    pub form: Option<ProfileForm>,
    pub confirm: Option<Confirm>,
    delete_task: Option<Task>,
    /// Asking for the values of the query's placeholders.
    pub params: Option<ParamPrompt>,
    pub import: Option<ImportDialog>,
    pub editor: Option<TableEditor>,
    pub diff: Option<DiffDialog>,
    /// Open diagram windows.
    pub diagrams: Vec<DiagramView>,
    /// DDL being read, to open in a new tab: (task, profile, tab name).
    pub(crate) ddl_tasks: Vec<(Option<Task>, String, String)>,
    /// An SSH server to trust (its key isn't known yet), and the task trusting it.
    pub trust: Option<TrustPrompt>,
    trusting: Option<Task>,
    pub toasts: egui_notify::Toasts,
    quitting: bool,
    /// The icon in the top bar, loaded the first time it's drawn.
    logo: Option<egui::TextureHandle>,
    /// macOS: the menus in the system menu bar (the window then has none).
    #[cfg(target_os = "macos")]
    native_menu: Option<crate::native_menu::NativeMenu>,
    /// The command palette, while it's open.
    pub palette: Option<crate::palette::Palette>,
}

pub const RUN_ALL: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::Enter);
pub const RUN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Enter);
pub const SAVE_AS: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::S);
pub const SAVE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::S);
pub const OPEN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::O);
pub const NEW: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::N);
pub const CLOSE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::W);
pub const FIND: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::F);
pub const FORMAT: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
pub const ANALYZE: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::E);
pub const EXPLAIN: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::E);
pub const REPLACE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::R);
const FIND_PREV: KeyboardShortcut = KeyboardShortcut::new(Modifiers::SHIFT, Key::F3);
const FIND_NEXT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::NONE, Key::F3);
const COMPLETE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::CTRL, Key::Space);
pub const PALETTE: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::K);

enum Shortcut {
    RunAll,
    Run,
    Analyze,
    Explain,
    SaveAs,
    Save,
    Open,
    New,
    Close,
    Find,
    Format,
    Replace,
    FindPrev,
    FindNext,
    Complete,
    Palette,
}

impl App {
    pub fn new(ctx: &egui::Context, config: ConfigDir) -> Self {
        let settings = Settings::load(config.root());
        theme::install(ctx, settings.theme);
        let backend = Backend::new(ctx.clone(), config);
        let mut app = Self {
            backend,
            saved_settings: settings.clone(),
            settings,
            profiles: vec![],
            profiles_task: None,
            profile_list: ProfileList::Pending,
            opening_file: None,
            pending_db_files: VecDeque::new(),
            docs: vec![],
            active: 0,
            next_id: 1,
            untitled_count: 0,
            browser: Browser::default(),
            left: LeftView::Connections,
            history: HistoryView::default(),
            find: Find::default(),
            catalogs: HashMap::new(),
            form: None,
            confirm: None,
            delete_task: None,
            ddl_tasks: vec![],
            params: None,
            import: None,
            editor: None,
            diff: None,
            diagrams: vec![],
            trust: None,
            trusting: None,
            toasts: egui_notify::Toasts::default(),
            logo: None,
            quitting: false,
            #[cfg(target_os = "macos")]
            native_menu: None,
            palette: None,
        };
        app.refresh_profiles();
        for path in app.settings.open_files.clone() {
            if path.exists() {
                app.open_path(&path);
            }
        }
        if app.docs.is_empty() {
            app.new_tab(None);
        }
        app.active = 0;
        app
    }

    /// The active tab's connection and its default schema.
    fn active_schema(&self) -> Option<(String, String)> {
        let profile = self.docs[self.active].profile.clone()?;
        let p = self
            .backend
            .client
            .store()
            .get_without_secrets(&profile)
            .ok()?;
        Some((profile, p.default_schema()?))
    }

    /// Whether passwords can go in the keychain (checked once).
    fn keychain(&self) -> Result<(), String> {
        self.backend.client.store().keychain().check()
    }

    pub fn refresh_profiles(&mut self) {
        self.profiles_task = Some(self.backend.run(Command::ProfileList));
    }

    fn next_doc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn default_profile(&self) -> Option<String> {
        let known = |n: &String| self.profiles.iter().any(|p| &p.name == n);
        self.settings
            .last_profile
            .clone()
            .filter(known)
            .or_else(|| self.profiles.first().map(|p| p.name.clone()))
    }

    pub fn new_tab(&mut self, profile: Option<String>) -> usize {
        self.untitled_count += 1;
        let id = self.next_doc_id();
        let profile = profile.or_else(|| self.default_profile());
        self.docs
            .push(Document::untitled(id, self.untitled_count, profile));
        self.active = self.docs.len() - 1;
        self.active
    }

    pub fn open_path(&mut self, path: &std::path::Path) {
        if welcome::is_database_file(path) {
            self.open_database_path(path.to_path_buf());
            return;
        }
        if let Some(i) = self
            .docs
            .iter()
            .position(|d| d.path.as_deref() == Some(path))
        {
            self.active = i;
            return;
        }
        let id = self.next_doc_id();
        match Document::open(id, path, self.default_profile()) {
            Ok(doc) => {
                // Opening into an empty, untouched tab replaces it.
                if self
                    .docs
                    .get(self.active)
                    .is_some_and(Document::is_pristine)
                {
                    self.docs[self.active] = doc;
                } else {
                    self.docs.push(doc);
                    self.active = self.docs.len() - 1;
                }
                self.remember_open_files();
                self.remember_recent(path.to_path_buf());
            }
            Err(e) => {
                self.toasts
                    .error(format!("Couldn't open {}: {e}", path.display()));
            }
        }
    }

    fn remember_recent(&mut self, path: PathBuf) {
        if !path.is_file() {
            return;
        }
        self.settings.recent_files.retain(|p| p != &path);
        self.settings.recent_files.insert(0, path);
        self.settings.recent_files.truncate(8);
    }

    fn logo_texture(&mut self, ctx: &egui::Context) -> &egui::TextureHandle {
        self.logo.get_or_insert_with(|| {
            let icon = theme::icon();
            ctx.load_texture(
                "logo",
                egui::ColorImage::from_rgba_unmultiplied(
                    [icon.width as usize, icon.height as usize],
                    &icon.rgba,
                ),
                egui::TextureOptions::LINEAR,
            )
        })
    }

    /// macOS: put the menus in the system menu bar. On the main thread, once.
    #[cfg(target_os = "macos")]
    pub fn install_native_menu(&mut self, ctx: &egui::Context) {
        self.native_menu = Some(crate::native_menu::NativeMenu::install(ctx));
    }

    /// Whether the menus are in the system menu bar rather than the window.
    fn has_native_menu(&self) -> bool {
        #[cfg(target_os = "macos")]
        let native = self.native_menu.is_some();
        #[cfg(not(target_os = "macos"))]
        let native = false;
        native
    }

    /// The commands picked in the system menu bar since the last frame.
    #[cfg(target_os = "macos")]
    fn native_menu_commands(&mut self, ctx: &egui::Context) {
        let has_schema = self.active_schema().is_some();
        let running = self.docs[self.active].running.is_some();
        let theme = self.settings.theme;
        let Some(menu) = &mut self.native_menu else {
            return;
        };
        menu.sync(has_schema, running, theme);
        for cmd in menu.commands() {
            self.menu_command(ctx, cmd);
        }
    }

    /// A menu item picked, in the window's menus or the system menu bar.
    pub(crate) fn menu_command(&mut self, ctx: &egui::Context, cmd: MenuCommand) {
        if self.modal_open() && !cmd.works_over_dialogs() {
            return;
        }
        match cmd {
            MenuCommand::NewTab => {
                self.new_tab(None);
            }
            MenuCommand::Open => self.open_dialog(),
            MenuCommand::Save => {
                self.save(self.active, false);
            }
            MenuCommand::SaveAs => {
                self.save(self.active, true);
            }
            MenuCommand::CloseTab => self.request_close_tab(self.active),
            MenuCommand::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            MenuCommand::Find => self.open_find(ctx, false),
            MenuCommand::Replace => self.open_find(ctx, true),
            MenuCommand::FormatSql => self.format_sql(ctx),
            MenuCommand::Run => self.run(ctx, false),
            MenuCommand::RunAll => self.run(ctx, true),
            MenuCommand::Explain => self.explain(ctx, false),
            MenuCommand::Analyze => self.explain(ctx, true),
            MenuCommand::Stop => {
                if let Some(t) = &self.docs[self.active].running {
                    t.cancel();
                }
            }
            MenuCommand::NewTable
            | MenuCommand::Diagram
            | MenuCommand::Compare
            | MenuCommand::ShowDdl => {
                let Some((profile, schema)) = self.active_schema() else {
                    return;
                };
                self.browser_action(match cmd {
                    MenuCommand::NewTable => BrowserAction::EditTable {
                        profile,
                        schema,
                        table: None,
                    },
                    MenuCommand::Diagram => BrowserAction::Diagram { profile, schema },
                    MenuCommand::Compare => BrowserAction::Compare { profile, schema },
                    _ => BrowserAction::ShowDdl {
                        profile,
                        schema,
                        kind: ObjectKind::Schema,
                        name: String::new(),
                    },
                });
            }
            MenuCommand::AddConnection => {
                self.form = Some(ProfileForm::new(self.keychain()));
            }
            MenuCommand::OpenDatabaseFile => self.open_database_dialog(),
            MenuCommand::Refresh => {
                self.refresh_profiles();
                let names: Vec<_> = self.profiles.iter().map(|p| p.name.clone()).collect();
                for n in names {
                    self.schema_changed(&n);
                }
            }
            MenuCommand::Theme(t) => {
                self.settings.theme = t;
                theme::apply_theme(ctx, t);
            }
            MenuCommand::LargerText => {
                self.settings.editor_font_size = (self.settings.editor_font_size + 1.0).min(28.0);
            }
            MenuCommand::SmallerText => {
                self.settings.editor_font_size = (self.settings.editor_font_size - 1.0).max(9.0);
            }
        }
    }

    pub fn show_welcome(&self) -> bool {
        self.profile_list == ProfileList::Ready
            && self.profiles.is_empty()
            && self.opening_file.is_none()
            && self.pending_db_files.is_empty()
            && self.docs.len() == 1
            && self.docs[0].is_pristine()
    }

    fn welcome_action(&mut self, action: WelcomeAction) {
        match action {
            WelcomeAction::AddConnection => {
                self.form = Some(ProfileForm::new(self.keychain()));
            }
            WelcomeAction::OpenDatabaseFile => self.open_database_dialog(),
            WelcomeAction::ConnectUrl => {
                self.form = Some(ProfileForm::new_url(self.keychain()));
            }
            WelcomeAction::OpenRecent(path) => {
                if welcome::is_database_file(&path) {
                    self.open_database_path(path);
                } else {
                    self.open_path(&path);
                }
            }
        }
    }

    fn open_database_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("Database", &["db", "sqlite", "sqlite3", "duckdb", "ddb"]);
        if let Some(dir) = self.current_dir() {
            dialog = dialog.set_directory(dir);
        }
        if let Some(path) = dialog.pick_file() {
            self.open_database_path(path);
        }
    }

    pub fn open_database_path(&mut self, path: PathBuf) {
        let path = match canonical_db_path(&path) {
            Ok(path) if path.is_file() => path,
            Ok(path) => {
                self.toasts
                    .error(format!("{} isn't a file", path.display()));
                return;
            }
            Err(e) => {
                self.toasts
                    .error(format!("Couldn't open {}: {e}", path.display()));
                return;
            }
        };
        let Some(driver) = self.driver_for_db_file(&path) else {
            return;
        };
        if driver == Driver::DuckDb && !cfg!(feature = "duckdb") {
            self.toasts.error("This build was compiled without DuckDB.");
            return;
        }
        if self.profile_list == ProfileList::Ready
            && let Some(name) = self.file_profile_named(&path)
        {
            self.finish_file_open(name, path);
            return;
        }
        if self.profile_list == ProfileList::Pending || self.opening_file.is_some() {
            if !self.pending_db_files.iter().any(|queued| queued == &path) {
                self.pending_db_files.push_back(path);
            }
            return;
        }
        self.start_db_save(path, driver);
    }

    fn start_db_save(&mut self, path: PathBuf, driver: Driver) {
        let name = self.unused_profile_name(&welcome::profile_name_from_path(&path));
        let profile = datadrop_core::Profile {
            name,
            driver,
            database: path.display().to_string(),
            ..datadrop_core::Profile::default()
        };
        self.opening_file = Some(OpeningFile {
            task: Some(self.backend.run(Command::ProfileSave {
                profile,
                previous_name: None,
                overwrite: false,
            })),
            path,
        });
    }

    fn file_profile_named(&self, path: &std::path::Path) -> Option<String> {
        self.profiles
            .iter()
            .find(|p| p.driver.is_file() && same_db_file(&p.target, path))
            .map(|p| p.name.clone())
    }

    fn finish_file_open(&mut self, name: String, path: PathBuf) {
        self.settings.last_profile = Some(name.clone());
        let reuse = self.docs.get(self.active).is_some_and(|d| {
            d.is_pristine() && !d.in_transaction && d.profile.as_deref().is_none_or(|p| p == name)
        });
        if reuse {
            self.docs[self.active].profile = Some(name.clone());
        } else {
            self.new_tab(Some(name.clone()));
        }
        if !self.profiles.iter().any(|p| p.name == name)
            && let Ok(driver) = welcome::driver_for_file(&path)
        {
            self.profiles.push(ProfileSummary {
                name: name.clone(),
                driver,
                target: path.display().to_string(),
            });
        }
        self.remember_recent(path);
        self.left = LeftView::Connections;
        self.browser.reveal(&name);
    }

    fn driver_for_db_file(&mut self, path: &std::path::Path) -> Option<Driver> {
        match welcome::driver_for_file(path) {
            Ok(driver) => Some(driver),
            Err(e) => {
                self.toasts
                    .error(format!("Couldn't open {}: {e}", path.display()));
                None
            }
        }
    }

    fn drain_pending_db_files(&mut self) {
        if self.profile_list == ProfileList::Pending || self.opening_file.is_some() {
            return;
        }
        while let Some(path) = self.pending_db_files.pop_front() {
            if self.profile_list == ProfileList::Ready
                && let Some(name) = self.file_profile_named(&path)
            {
                self.finish_file_open(name, path);
                continue;
            }
            let Some(driver) = self.driver_for_db_file(&path) else {
                continue;
            };
            self.start_db_save(path, driver);
            return;
        }
    }

    fn poll_opening_file(&mut self) {
        let Some(opening) = &mut self.opening_file else {
            return;
        };
        let Some(result) = poll(&mut opening.task) else {
            return;
        };
        let path = opening.path.clone();
        self.opening_file = None;
        match result {
            Ok(Output::ProfileSaved { name }) => {
                self.finish_file_open(name.clone(), path);
                self.refresh_profiles();
                self.toasts.success(format!("Opened {name}"));
            }
            Ok(_) => {}
            Err(e) => {
                self.toasts.error(e.to_string());
            }
        }
        self.drain_pending_db_files();
    }

    fn unused_profile_name(&self, base: &str) -> String {
        let store = self.backend.client.store();
        if !store.exists(base) {
            return base.to_owned();
        }
        (2..1000)
            .map(|n| format!("{base} {n}"))
            .find(|name| !store.exists(name))
            .unwrap_or_else(|| format!("{base} copy"))
    }

    fn remember_open_files(&mut self) {
        self.settings.open_files = self.docs.iter().filter_map(|d| d.path.clone()).collect();
    }

    fn open_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("SQL", &["sql"])
            .add_filter("Database", &["db", "sqlite", "sqlite3", "duckdb", "ddb"])
            .add_filter("All files", &["*"]);
        if let Some(dir) = self.current_dir() {
            dialog = dialog.set_directory(dir);
        }
        if let Some(files) = dialog.pick_files() {
            for f in files {
                self.open_path(&f);
            }
        }
    }

    fn current_dir(&self) -> Option<PathBuf> {
        self.docs
            .get(self.active)
            .and_then(|d| d.path.as_ref())
            .and_then(|p| p.parent())
            .map(|p| p.to_owned())
    }

    /// Save a tab; returns whether it was saved.
    pub fn save(&mut self, i: usize, choose_path: bool) -> bool {
        let path = match (&self.docs[i].path, choose_path) {
            (Some(p), false) => p.clone(),
            _ => {
                let mut dialog = rfd::FileDialog::new()
                    .add_filter("SQL", &["sql"])
                    .set_file_name(format!(
                        "{}.sql",
                        self.docs[i].title().trim_end_matches(".sql")
                    ));
                if let Some(dir) = self.current_dir() {
                    dialog = dialog.set_directory(dir);
                }
                match dialog.save_file() {
                    Some(p) => p,
                    None => return false,
                }
            }
        };
        match self.docs[i].save_to(&path) {
            Ok(()) => {
                self.remember_open_files();
                self.remember_recent(path);
                true
            }
            Err(e) => {
                self.toasts
                    .error(format!("Couldn't save {}: {e}", path.display()));
                false
            }
        }
    }

    pub fn request_close_tab(&mut self, i: usize) {
        let doc = &self.docs[i];
        let edits = doc.grid.edits.count();
        if doc.in_transaction {
            self.active = i;
            self.confirm = Some(Confirm {
                kind: ConfirmKind::OpenTransaction(doc.id),
                title: "Commit the transaction?".into(),
                text: format!(
                    "{} has a transaction open. Closing it without committing rolls back \
                     its changes.",
                    doc.title()
                ),
            });
        } else if edits > 0 {
            self.active = i;
            self.confirm = Some(Confirm {
                kind: ConfirmKind::DiscardEdits(doc.id, AfterDiscard::Close),
                title: "Discard your edits?".into(),
                text: format!(
                    "{} to the results in {} {} not saved yet.",
                    plural(edits, "change"),
                    doc.title(),
                    if edits == 1 { "is" } else { "are" },
                ),
            });
        } else if doc.dirty() {
            self.active = i;
            self.confirm = Some(Confirm {
                kind: ConfirmKind::CloseTab(doc.id),
                title: format!("Save changes to {}?", doc.title()),
                text: "Your changes will be lost if you don't save them.".into(),
            });
        } else {
            self.close_tab(i);
        }
    }

    fn close_tab(&mut self, i: usize) {
        let doc = self.docs.remove(i);
        if let Some(t) = &doc.running {
            t.cancel();
        }
        self.backend.fire(Command::SessionClose {
            session: doc.session(),
        });
        if self.docs.is_empty() {
            self.new_tab(None);
        }
        if self.active >= self.docs.len() || (self.active > i) {
            self.active = self.active.saturating_sub(1).min(self.docs.len() - 1);
        }
        self.remember_open_files();
    }

    fn dialect_of(&self, profile: Option<&str>) -> Dialect {
        self.driver_of(profile).into()
    }

    fn driver_of(&self, profile: Option<&str>) -> Driver {
        profile
            .and_then(|n| self.profiles.iter().find(|p| p.name == n))
            .map_or(Driver::Postgres, |p| p.driver)
    }

    /// The tab's connection and the SQL to run: the whole tab, the selection, or the
    /// statement at the cursor. `None` (after saying why) if there's nothing to run.
    fn sql_to_run(&mut self, ctx: &egui::Context, whole: bool) -> Option<(String, String)> {
        let i = self.active;
        let dialect = self.dialect_of(self.docs[i].profile.as_deref());
        let doc = &self.docs[i];
        if doc.running.is_some() || doc.scan_check.is_some() {
            return None;
        }
        let Some(profile) = doc.profile.clone() else {
            self.toasts
                .warning("Choose a connection for this tab first.");
            return None;
        };
        let range = if whole {
            Some(0..doc.text.len())
        } else if let Some(sel) = doc.selection(ctx) {
            Some(sel)
        } else {
            let cursor = doc.cursor_range(ctx).map_or(0, |r| r.start);
            sql::statement_at(&doc.text, dialect, cursor)
        };
        let run_from = range.as_ref().map_or(0, |r| r.start);
        let sql = range.map(|r| doc.text[r].to_owned());
        let Some(sql) = sql.filter(|s| !sql::split_statements(s, dialect).is_empty()) else {
            self.toasts.info("There's no SQL to run here.");
            return None;
        };
        self.settings.last_profile = Some(profile.clone());
        self.docs[i].run_from = run_from;
        Some((profile, sql))
    }

    /// Run the selection or the statement under the cursor (or the whole tab).
    pub fn run(&mut self, ctx: &egui::Context, whole: bool) {
        let Some((profile, sql)) = self.sql_to_run(ctx, whole) else {
            return;
        };
        self.then(Then::Run, profile, sql);
    }

    /// Show the plan for the selection or the statement under the cursor.
    pub fn explain(&mut self, ctx: &egui::Context, analyze: bool) {
        let driver = self.driver_of(self.docs[self.active].profile.as_deref());
        if !driver.is_relational() {
            self.toasts
                .info(format!("{} has no query plans", driver.label()));
            return;
        }
        let Some((profile, sql)) = self.sql_to_run(ctx, false) else {
            return;
        };
        self.then(Then::Explain { analyze }, profile, sql);
    }

    /// Run or explain `sql` in the active tab, asking for placeholder values first.
    fn then(&mut self, then: Then, profile: String, sql: String) {
        let dialect = self.dialect_of(Some(&profile));
        let doc = &self.docs[self.active];
        if let Some(prompt) = ParamPrompt::new(
            doc.id,
            then,
            profile.clone(),
            sql.clone(),
            dialect,
            &doc.param_values,
        ) {
            self.params = Some(prompt);
            return;
        }
        self.run_sql(self.active, then, profile, sql);
    }

    /// Run or explain `sql` in tab `i`. A DynamoDB query is first checked for scans.
    fn run_sql(&mut self, i: usize, then: Then, profile: String, sql: String) {
        if matches!(then, Then::Run) && self.driver_of(Some(&profile)).is_aws() {
            let doc = &mut self.docs[i];
            doc.running = Some(self.backend.run(Command::Scans {
                profile: profile.clone(),
                sql: sql.clone(),
            }));
            doc.run_started = Some(Instant::now());
            doc.view = ResultView::Results;
            doc.scan_check = Some(ScanCheck {
                profile,
                sql,
                scans: None,
            });
            return;
        }
        self.run_now(i, then, profile, sql);
    }

    /// The scan checks that are done: ask about the scans, one tab at a time, else
    /// run. A stopped check runs nothing.
    fn poll_scan_checks(&mut self) {
        for i in 0..self.docs.len() {
            let doc = &mut self.docs[i];
            if doc.scan_check.as_ref().is_none_or(|c| c.scans.is_some()) {
                continue;
            }
            let stopped = doc.running.as_ref().is_some_and(|t| t.is_cancelling());
            let Some(r) = poll(&mut doc.running) else {
                continue;
            };
            match r {
                _ if stopped => doc.scan_check = None,
                Ok(Output::Scans { scans }) if !scans.is_empty() => {
                    doc.scan_check.as_mut().expect("checked above").scans = Some(scans);
                }
                // A check that failed says nothing; the run says what's wrong.
                _ => {
                    let ScanCheck { profile, sql, .. } =
                        doc.scan_check.take().expect("checked above");
                    self.run_now(i, Then::Run, profile, sql);
                }
            }
        }
        if self.confirm.is_some() {
            return;
        }
        let Some(doc) = self
            .docs
            .iter_mut()
            .find(|d| d.scan_check.as_ref().is_some_and(|c| c.scans.is_some()))
        else {
            return;
        };
        let ScanCheck {
            profile,
            sql,
            scans,
        } = doc.scan_check.take().expect("found above");
        let scans = scans.expect("found above");
        let (known, unknown): (Vec<_>, Vec<_>) = scans.iter().partition(|s| s.unknown.is_none());
        let mut text = vec![];
        if !known.is_empty() {
            let sources: Vec<String> = known.iter().map(|s| s.source()).collect();
            text.push(format!(
                "The WHERE doesn't set the partition key, so DynamoDB can read every item \
                 of {} to find the results, using read capacity for each.",
                sources.join(" and ")
            ));
        }
        text.extend(unknown.iter().map(|s| format!("{}.", s.warning())));
        self.confirm = Some(Confirm {
            kind: ConfirmKind::Scan {
                doc: doc.id,
                profile,
                sql,
            },
            title: if known.is_empty() {
                "Run without the scan check?"
            } else {
                "Scan the whole table?"
            }
            .into(),
            text: text.join("\n\n"),
        });
    }

    /// Turn off the scan warning in `profile`.
    fn stop_scan_warnings(&mut self, profile: &str) {
        let store = self.backend.client.store();
        let saved = store.get(profile).and_then(|mut p| {
            p.aws.get_or_insert_with(Default::default).skip_scan_warning = true;
            store.save(&p, Some(profile), true)
        });
        if let Err(e) = saved {
            self.toasts
                .error(format!("Couldn't turn off the scan warning: {e}"));
        }
    }

    fn run_now(&mut self, i: usize, then: Then, profile: String, sql: String) {
        let doc = &mut self.docs[i];
        doc.ran = Some((doc.run_from, sql.clone()));
        doc.error_mark = None;
        let session = Some(self.docs[i].session());
        let (command, view) = match then {
            Then::Run => (
                Command::Query {
                    profile,
                    sql,
                    session,
                    max_rows: Some(self.settings.max_rows),
                    autocommit: Some(!self.docs[i].manual_commit),
                },
                ResultView::Results,
            ),
            Then::Explain { analyze } => (
                Command::Explain {
                    profile,
                    sql,
                    analyze,
                    session,
                },
                ResultView::Plan,
            ),
        };
        self.start(i, command, view);
    }

    /// Run a command in tab `i`, first asking about grid edits it would throw away.
    fn start(&mut self, i: usize, command: Command, view: ResultView) {
        let doc = &mut self.docs[i];
        let edits = doc.grid.edits.count();
        if edits > 0 {
            self.confirm = Some(Confirm {
                kind: ConfirmKind::DiscardEdits(doc.id, AfterDiscard::Run(Box::new(command), view)),
                title: "Discard your edits?".into(),
                text: format!(
                    "{} to the results {} not saved yet. Running another query throws {} away.",
                    plural(edits, "change"),
                    if edits == 1 { "is" } else { "are" },
                    if edits == 1 { "it" } else { "them" },
                ),
            });
            return;
        }
        doc.running = Some(self.backend.run(command));
        doc.run_started = Some(Instant::now());
        if view == ResultView::Plan {
            doc.plan_error = None;
        }
        doc.view = view;
    }

    /// The catalog for autocompletion on `profile`, loading it if needed (empty until
    /// it arrives, so keywords are still offered).
    fn catalog_for(&mut self, profile: Option<String>) -> Arc<Catalog> {
        let Some(profile) = profile else {
            return Arc::default();
        };
        let state = self.catalogs.entry(profile.clone()).or_insert_with(|| {
            CatalogState::Loading(Some(self.backend.run(Command::Catalog { profile })))
        });
        if let CatalogState::Loading(task) = state {
            match poll(task) {
                Some(Ok(Output::Catalog(c))) => *state = CatalogState::Ready(Arc::new(c)),
                Some(_) => *state = CatalogState::Failed,
                None => {}
            }
        }
        match state {
            CatalogState::Ready(c) => c.clone(),
            _ => Arc::default(),
        }
    }

    /// Something changed a profile's tables (or it was edited): read them again.
    fn schema_changed(&mut self, profile: &str) {
        self.browser.forget(profile);
        self.catalogs.remove(profile);
    }

    fn drop_unknown_profiles(&mut self) {
        let known: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        if self
            .settings
            .last_profile
            .as_deref()
            .is_some_and(|n| !known.iter().any(|k| k == n))
        {
            self.settings.last_profile = None;
        }
        let mut sessions = Vec::new();
        for d in &mut self.docs {
            if d.profile
                .as_deref()
                .is_some_and(|n| !known.iter().any(|k| k == n))
            {
                d.profile = None;
                sessions.push(d.session());
            }
        }
        for session in sessions {
            self.backend.fire(Command::SessionClose { session });
        }
    }

    fn poll_tasks(&mut self) {
        let mut close = vec![];
        for d in &mut self.docs {
            let Some(r) = poll(&mut d.tx_task) else {
                continue;
            };
            match r {
                Ok(Output::Transaction { in_transaction }) => {
                    d.in_transaction = in_transaction;
                    if d.close_after_tx {
                        close.push(d.id);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    d.in_transaction = false;
                    d.close_after_tx = false;
                    self.toasts
                        .error(format!("The transaction ended with an error: {e}"));
                }
            }
        }
        for id in close {
            if let Some(i) = self.docs.iter().position(|d| d.id == id) {
                self.close_tab(i);
            }
        }
        let mut i = 0;
        while i < self.ddl_tasks.len() {
            let Some(r) = poll(&mut self.ddl_tasks[i].0) else {
                i += 1;
                continue;
            };
            let (_, profile, name) = self.ddl_tasks.remove(i);
            match r {
                Ok(Output::Ddl { sql }) => {
                    let t = self.new_tab(Some(profile));
                    let doc = &mut self.docs[t];
                    doc.untitled_name = name;
                    doc.text = sql.clone();
                    doc.saved_text = sql;
                }
                Ok(_) => {}
                Err(e) => {
                    self.toasts.error(format!("Couldn't read the DDL: {e}"));
                }
            }
        }
        if let Some(r) = poll(&mut self.profiles_task) {
            match r {
                Ok(Output::Profiles { profiles }) => {
                    self.profile_list = ProfileList::Ready;
                    self.profiles = profiles;
                    self.drop_unknown_profiles();
                    // Tabs without a connection get one once there is one.
                    let default = self.default_profile();
                    for d in &mut self.docs {
                        if d.profile.is_none() {
                            d.profile = default.clone();
                        }
                    }
                    self.drain_pending_db_files();
                }
                Ok(_) => {
                    if self.profile_list != ProfileList::Ready {
                        self.profile_list = ProfileList::Failed;
                    }
                    self.drain_pending_db_files();
                }
                Err(e) => {
                    if self.profile_list != ProfileList::Ready {
                        self.profile_list = ProfileList::Failed;
                    }
                    self.toasts
                        .error(format!("Couldn't read the connections: {e}"));
                    self.drain_pending_db_files();
                }
            }
        }
        self.poll_opening_file();
        if let Some(r) = poll(&mut self.delete_task) {
            match r {
                Ok(Output::ProfileRemoved { name }) => {
                    self.profiles.retain(|p| p.name != name);
                    self.schema_changed(&name);
                    self.drop_unknown_profiles();
                    self.toasts.success(format!("Deleted {name}"));
                }
                Ok(_) => {}
                Err(e) => {
                    self.toasts.error(e.to_string());
                }
            }
            self.refresh_profiles();
        }
        for doc in &mut self.docs {
            match poll(&mut doc.exporting) {
                Some(Ok(Output::Exported { path, rows })) => {
                    self.toasts.success(format!(
                        "Saved {rows} rows to {}",
                        file_name(std::path::Path::new(&path))
                    ));
                }
                Some(Err(e)) => {
                    self.toasts.error(format!("Export failed: {e}"));
                }
                _ => {}
            }
        }
        for doc in &mut self.docs {
            let Editability::Checking(task, source) = &mut doc.grid.editability else {
                continue;
            };
            let Some(r) = poll(task) else { continue };
            let source = source.clone();
            let result = doc.grid.result.unwrap_or(0);
            let shown: Vec<String> = doc
                .output
                .as_ref()
                .and_then(|o| o.results.get(result))
                .map(|r| r.columns.iter().map(|c| c.name.clone()).collect())
                .unwrap_or_default();
            doc.grid.editability = match r {
                Ok(Output::Columns { columns, .. }) => {
                    let key: Vec<String> = columns
                        .iter()
                        .filter(|c| c.primary_key)
                        .map(|c| c.name.clone())
                        .collect();
                    let missing: Vec<&String> = key.iter().filter(|k| !shown.contains(k)).collect();
                    if columns.is_empty() {
                        Editability::ReadOnly(format!("Couldn't find the table {}.", source.table))
                    } else if key.is_empty() {
                        Editability::ReadOnly(format!(
                            "{} has no primary key, so its rows can't be told apart.",
                            source.table
                        ))
                    } else if !missing.is_empty() {
                        Editability::ReadOnly(format!(
                            "Add the key column{} {} to the SELECT to edit rows.",
                            if missing.len() == 1 { "" } else { "s" },
                            missing
                                .iter()
                                .map(|m| m.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    } else {
                        Editability::Editable { source, key }
                    }
                }
                Ok(_) => Editability::ReadOnly("Unexpected reply.".into()),
                Err(e) => Editability::ReadOnly(e.to_string()),
            };
        }
        self.poll_scan_checks();
        let mut changed_schema = vec![];
        let mut untrusted = None;
        for doc in &mut self.docs {
            if doc.scan_check.is_some() {
                continue;
            }
            let Some(r) = poll(&mut doc.running) else {
                continue;
            };
            if doc.view == ResultView::Plan {
                match r {
                    Ok(Output::Plan(p)) => {
                        doc.plan = Some(p);
                        doc.plan_collapsed.clear();
                    }
                    Ok(_) => {}
                    Err(e) => {
                        doc.plan = None;
                        doc.plan_error = Some(e.to_string());
                    }
                }
                continue;
            }
            doc.shown_result = usize::MAX; // the last result set
            doc.grid = Default::default();
            self.history.stale = true;
            doc.in_transaction = matches!(&r, Ok(Output::Query(q)) if q.in_transaction);
            doc.output = Some(match r {
                Ok(Output::Query(q)) => {
                    let dialect = Dialect::Postgres;
                    let ddl = q.results.iter().any(|r| {
                        matches!(
                            sql::first_keyword(&r.sql, dialect).as_deref(),
                            Some("CREATE" | "DROP" | "ALTER" | "RENAME")
                        )
                    });
                    if ddl && let Some(p) = &doc.profile {
                        changed_schema.push(p.clone());
                    }
                    q
                }
                Ok(_) => QueryOutput::default(),
                Err(e) => QueryOutput {
                    results: vec![],
                    messages: vec![],
                    in_transaction: false,
                    cancelled: {
                        if let Some(t) = TrustPrompt::from_error(&e) {
                            untrusted = Some(t);
                        }
                        matches!(e, CoreError::Cancelled)
                    },
                    error: Some(StatementError {
                        index: 0,
                        sql: String::new(),
                        message: e.to_string(),
                        start: 0,
                        code: None,
                        span: None,
                    }),
                },
            });
            doc.mark_error();
            doc.log_run();
            // A run that failed before returning anything opens on its error.
            if let Some(out) = &doc.output
                && out.error.is_some()
                && !out.cancelled
                && !out.results.iter().any(|r| r.returns_rows)
            {
                doc.view = ResultView::Messages;
            }
        }
        for p in changed_schema {
            self.schema_changed(&p);
        }
        self.browser.poll();
        if let Some(t) = untrusted.or_else(|| self.browser.untrusted.take())
            && self.trust.is_none()
            && self.trusting.is_none()
        {
            self.trust = Some(t);
        }
        if let Some(r) = poll(&mut self.trusting) {
            match r {
                Ok(_) => {
                    self.toasts
                        .success("Trusted. Run the query again, or reopen the connection.");
                    self.browser.forget_all();
                    self.catalogs.clear();
                }
                Err(e) => {
                    self.toasts.error(e.to_string());
                }
            }
        }
        self.history.poll();
    }

    /// A dialog is up: the window's shortcuts and dropped files wait for it.
    fn modal_open(&self) -> bool {
        self.form.is_some()
            || self.confirm.is_some()
            || self.params.is_some()
            || self.import.is_some()
            || self.editor.is_some()
            || self.diff.is_some()
            || self.palette.is_some()
    }

    /// Files dropped on the window: a database file becomes a connection, any other
    /// file opens in a tab (as with "Open with" or the command line). With the
    /// connection form up, the file goes to the form instead.
    fn dropped_files(&mut self, ctx: &egui::Context) {
        let paths: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if paths.is_empty() {
            return;
        }
        if let Some(form) = &mut self.form {
            form.drop_files(&paths);
            return;
        }
        if self.modal_open() {
            return;
        }
        for path in paths {
            if path.is_file() {
                self.open_path(&path);
            } else {
                self.toasts
                    .error(format!("{} isn't a file", path.display()));
            }
        }
    }

    /// While files are dragged over the window: say what dropping them does.
    fn drop_overlay(&self, ctx: &egui::Context) {
        if self.modal_open() || ctx.input(|i| i.raw.hovered_files.is_empty()) {
            return;
        }
        let p = theme::palette(ctx.global_style().visuals.dark_mode);
        let rect = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("drop-overlay"),
        ));
        // Nearly opaque, and the words on a card: the window behind shouldn't show
        // through them.
        painter.rect_filled(rect, 0, p.bg.gamma_multiply(0.94));
        painter.rect_stroke(
            rect.shrink(12.0),
            12,
            Stroke::new(2.0, p.accent),
            egui::StrokeKind::Inside,
        );
        let card = egui::Rect::from_center_size(rect.center(), egui::vec2(520.0, 104.0));
        painter.rect(
            card,
            12,
            p.panel,
            Stroke::new(1.0, p.border),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.center() - egui::vec2(0.0, 12.0),
            egui::Align2::CENTER_CENTER,
            "Drop to open",
            FontId::new(20.0, theme::semibold()),
            p.text,
        );
        painter.text(
            rect.center() + egui::vec2(0.0, 16.0),
            egui::Align2::CENTER_CENTER,
            "A SQLite or DuckDB file becomes a connection; a .sql file opens in a tab",
            FontId::proportional(13.0),
            p.muted,
        );
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.modal_open() {
            return;
        }
        // With the system menu bar, its items have these keys (and send commands).
        let menu_keys = self.has_native_menu();
        let pressed = ctx.input_mut(|i| {
            // The Shift variants first: Ctrl+Enter also matches Ctrl+Shift+Enter.
            [
                (RUN_ALL, Shortcut::RunAll),
                (RUN, Shortcut::Run),
                (ANALYZE, Shortcut::Analyze),
                (EXPLAIN, Shortcut::Explain),
                (SAVE_AS, Shortcut::SaveAs),
                (SAVE, Shortcut::Save),
                (OPEN, Shortcut::Open),
                (NEW, Shortcut::New),
                (CLOSE, Shortcut::Close),
                (FORMAT, Shortcut::Format),
                (FIND, Shortcut::Find),
                (REPLACE, Shortcut::Replace),
                (FIND_PREV, Shortcut::FindPrev),
                (FIND_NEXT, Shortcut::FindNext),
                (COMPLETE, Shortcut::Complete),
                (PALETTE, Shortcut::Palette),
            ]
            .into_iter()
            .filter(|(_, s)| {
                !menu_keys
                    || matches!(
                        s,
                        Shortcut::FindPrev
                            | Shortcut::FindNext
                            | Shortcut::Complete
                            | Shortcut::Palette
                    )
            })
            .find(|(k, _)| i.consume_shortcut(k))
            .map(|(_, s)| s)
        });
        match pressed {
            Some(Shortcut::RunAll) => self.run(ctx, true),
            Some(Shortcut::Run) => self.run(ctx, false),
            Some(Shortcut::Analyze) => self.explain(ctx, true),
            Some(Shortcut::Explain) => self.explain(ctx, false),
            Some(Shortcut::SaveAs) => {
                self.save(self.active, true);
            }
            Some(Shortcut::Save) => {
                self.save(self.active, false);
            }
            Some(Shortcut::Open) => self.open_dialog(),
            Some(Shortcut::New) => {
                self.new_tab(None);
            }
            Some(Shortcut::Close) => self.request_close_tab(self.active),
            Some(Shortcut::Find) => self.open_find(ctx, false),
            Some(Shortcut::Format) => self.format_sql(ctx),
            Some(Shortcut::Replace) => self.open_find(ctx, true),
            Some(Shortcut::FindPrev) => self.find_step(false),
            Some(Shortcut::FindNext) => self.find_step(true),
            Some(Shortcut::Complete) => self.docs[self.active].force_completion = true,
            Some(Shortcut::Palette) => self.palette = Some(crate::palette::Palette::new()),
            None => {}
        }
        if self.find.open && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.find.open = false;
            self.docs[self.active].request_focus = true;
        }
    }

    fn open_find(&mut self, ctx: &egui::Context, replace: bool) {
        let doc = &self.docs[self.active];
        // Search for the selection, if it's a short single line.
        if let Some(sel) = doc.selection(ctx) {
            let s = &doc.text[sel];
            if !s.contains('\n') && s.len() < 200 {
                self.find.query = s.to_owned();
            }
        }
        self.find.open = true;
        self.find.replace = replace;
        self.find.focus = true;
        self.find.current = None;
    }

    /// Move to the next (or previous) match from the cursor.
    pub fn find_step(&mut self, forward: bool) {
        if !self.find.open || self.find.query.is_empty() {
            return;
        }
        let doc = &mut self.docs[self.active];
        let matches = editor::find_all(&doc.text, &self.find.query, self.find.match_case);
        if matches.is_empty() {
            self.find.current = None;
            return;
        }
        let n = matches.len();
        let next = match self.find.current.filter(|&c| c < n) {
            Some(c) if forward => (c + 1) % n,
            Some(c) => (c + n - 1) % n,
            None => {
                let at = doc.select.as_ref().map_or(0, |r| r.start);
                if forward {
                    matches.iter().position(|m| m.start >= at).unwrap_or(0)
                } else {
                    matches.iter().rposition(|m| m.start < at).unwrap_or(n - 1)
                }
            }
        };
        self.find.current = Some(next);
        doc.select = Some(matches[next].clone());
        doc.scroll_to = Some(matches[next].start);
    }

    pub fn replace_one(&mut self) {
        let doc = &mut self.docs[self.active];
        let matches = editor::find_all(&doc.text, &self.find.query, self.find.match_case);
        if let Some(r) = self.find.current.and_then(|c| matches.get(c)).cloned() {
            doc.text.replace_range(r.clone(), &self.find.replacement);
            // Stay at this position: the next match starts after the replacement.
            let after = r.start + self.find.replacement.len();
            let remaining = editor::find_all(&doc.text, &self.find.query, self.find.match_case);
            match remaining.iter().position(|m| m.start >= after) {
                Some(i) => {
                    self.find.current = Some(i);
                    doc.select = Some(remaining[i].clone());
                    doc.scroll_to = Some(remaining[i].start);
                }
                None => self.find.current = None,
            }
        } else {
            self.find_step(true);
        }
    }

    pub fn replace_all(&mut self) {
        let doc = &mut self.docs[self.active];
        let matches = editor::find_all(&doc.text, &self.find.query, self.find.match_case);
        for r in matches.iter().rev() {
            doc.text.replace_range(r.clone(), &self.find.replacement);
        }
        self.find.current = None;
        if !matches.is_empty() {
            self.toasts.info(format!(
                "Replaced {} occurrence{}",
                matches.len(),
                if matches.len() == 1 { "" } else { "s" }
            ));
        }
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.quitting {
            return;
        }
        let unsaved: Vec<String> = self
            .docs
            .iter()
            .filter(|d| d.dirty() || d.grid.edits.count() > 0 || d.in_transaction)
            .map(|d| {
                if d.in_transaction {
                    format!("{} (a transaction that will be rolled back)", d.title())
                } else if d.grid.edits.count() > 0 {
                    format!("{} (unsaved edits to its results)", d.title())
                } else {
                    d.title()
                }
            })
            .collect();
        if unsaved.is_empty() {
            self.quitting = true;
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm = Some(Confirm {
                kind: ConfirmKind::Quit,
                title: "Quit without saving?".into(),
                text: format!("These tabs have unsaved changes: {}.", unsaved.join(", ")),
            });
        }
    }

    /// The menus, in the window (on macOS they're in the system menu bar instead).
    fn menu_bar(&mut self, ui: &mut egui::Ui) -> Option<MenuCommand> {
        let cmd = std::cell::Cell::new(None);
        let target = self.active_schema();
        let theme = self.settings.theme;
        let mut font_size = self.settings.editor_font_size;
        egui::MenuBar::new().ui(ui, |ui| {
            let item = |ui: &mut egui::Ui, text: &str, c: MenuCommand| {
                if ui.button(text).clicked() {
                    cmd.set(Some(c));
                }
            };
            ui.menu_button("File", |ui| {
                item(ui, "New tab", MenuCommand::NewTab);
                item(ui, "Open…", MenuCommand::Open);
                ui.separator();
                item(ui, "Save", MenuCommand::Save);
                item(ui, "Save as…", MenuCommand::SaveAs);
                ui.separator();
                item(ui, "Close tab", MenuCommand::CloseTab);
                item(ui, "Quit", MenuCommand::Quit);
            });
            ui.menu_button("Edit", |ui| {
                item(ui, "Find", MenuCommand::Find);
                item(ui, "Replace", MenuCommand::Replace);
                ui.separator();
                if ui
                    .add(
                        egui::Button::new("Format SQL")
                            .shortcut_text(ui.ctx().format_shortcut(&FORMAT)),
                    )
                    .on_hover_text("The selection, or the whole tab")
                    .clicked()
                {
                    cmd.set(Some(MenuCommand::FormatSql));
                }
            });
            ui.menu_button("Query", |ui| {
                item(ui, "Run statement", MenuCommand::Run);
                item(ui, "Run all", MenuCommand::RunAll);
                item(ui, "Explain", MenuCommand::Explain);
                item(ui, "Explain analyze", MenuCommand::Analyze);
                item(ui, "Stop", MenuCommand::Stop);
            });
            ui.menu_button("Schema", |ui| {
                ui.add_enabled_ui(target.is_some(), |ui| {
                    item(
                        ui,
                        &format!("{} New table…", icon::PLUS),
                        MenuCommand::NewTable,
                    );
                    item(
                        ui,
                        &format!("{} Diagram", icon::GRAPH),
                        MenuCommand::Diagram,
                    );
                    item(
                        ui,
                        &format!("{} Compare with…", icon::ARROWS_LEFT_RIGHT),
                        MenuCommand::Compare,
                    );
                    item(
                        ui,
                        &format!("{} Show DDL", icon::CODE),
                        MenuCommand::ShowDdl,
                    );
                })
                .response
                .on_disabled_hover_text("Choose a connection for this tab first");
                if let Some((p, s)) = &target {
                    ui.separator();
                    ui.weak(format!("{s} on {p}"));
                }
            });
            ui.menu_button("Connections", |ui| {
                item(ui, "Add a connection…", MenuCommand::AddConnection);
                item(ui, "Open a database file…", MenuCommand::OpenDatabaseFile);
                item(ui, "Refresh", MenuCommand::Refresh);
            });
            ui.menu_button("View", |ui| {
                for (t, label) in [
                    (Theme::System, "Theme: system"),
                    (Theme::Light, "Theme: light"),
                    (Theme::Dark, "Theme: dark"),
                ] {
                    if ui.radio(theme == t, label).clicked() {
                        cmd.set(Some(MenuCommand::Theme(t)));
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Editor text size");
                    ui.add(
                        egui::DragValue::new(&mut font_size)
                            .range(9.0..=28.0)
                            .speed(0.2),
                    );
                });
            });
        });
        self.settings.editor_font_size = font_size;
        cmd.get()
    }

    fn tab_strip(&mut self, ui: &mut egui::Ui) {
        let p = theme::colors(ui);
        let mut open_palette = false;
        let mut close = None;
        let mut activate = None;
        let height = 38.0;
        egui::Frame::new().fill(p.panel).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::horizontal()
                .id_salt("tabs")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_height(height);
                        ui.spacing_mut().item_spacing.x = 0.0;
                        for (i, d) in self.docs.iter().enumerate() {
                            let active = i == self.active;
                            let mut title = if d.dirty() {
                                format!("{} {}", d.title(), icon::DOT)
                            } else {
                                d.title()
                            };
                            if d.in_transaction {
                                title = format!("{} {title}", icon::FLAG);
                            }
                            let tip = d
                                .path
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "Not saved yet".into());
                            let driver = d.profile.as_ref().and_then(|name| {
                                self.profiles
                                    .iter()
                                    .find(|p| &p.name == name)
                                    .map(|p| p.driver)
                            });
                            let tab = egui::Frame::new()
                                .fill(if active { p.bg } else { p.panel })
                                .inner_margin(Margin::symmetric(12, 0))
                                .show(ui, |ui| {
                                    ui.set_height(height);
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    if let Some(driver) = driver {
                                        kit::driver_badge(ui, driver, 16.0);
                                    }
                                    let color = if active { p.text } else { p.muted };
                                    let resp = ui
                                        .add(
                                            egui::Button::selectable(
                                                active,
                                                RichText::new(title).color(color),
                                            )
                                            .frame(false),
                                        )
                                        .on_hover_text(tip);
                                    if resp.clicked() {
                                        activate = Some(i);
                                    }
                                    if resp.middle_clicked() {
                                        close = Some(i);
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(icon::X).color(p.faint).size(12.0),
                                            )
                                            .frame_when_inactive(false),
                                        )
                                        .on_hover_text("Close tab")
                                        .clicked()
                                    {
                                        close = Some(i);
                                    }
                                })
                                .response;
                            let r = tab.rect;
                            if active {
                                ui.painter().hline(
                                    r.x_range(),
                                    r.top() + 1.0,
                                    Stroke::new(2.0, p.accent),
                                );
                            } else {
                                ui.painter().vline(
                                    r.right() - 0.5,
                                    (r.top() + 10.0)..=(r.bottom() - 10.0),
                                    Stroke::new(1.0, p.border),
                                );
                            }
                        }
                        ui.add_space(6.0);
                        if ui
                            .add(
                                egui::Button::new(RichText::new(icon::PLUS).color(p.faint))
                                    .frame_when_inactive(false),
                            )
                            .on_hover_text("New tab")
                            .clicked()
                        {
                            self.new_tab(None);
                        }
                    });
                });
            // The command palette, over the strip's right end (the top bar is
            // full). A child UI, so the tabs' layout doesn't move.
            let strip = ui.min_rect();
            let search = format!(
                "{}  Search   {}",
                icon::MAGNIFYING_GLASS,
                ui.ctx().format_shortcut(&PALETTE)
            );
            let width = 150.0;
            let at = egui::Rect::from_center_size(
                egui::pos2(strip.right() - width / 2.0 - 8.0, strip.center().y),
                egui::vec2(width, 26.0),
            );
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(at));
            if child
                .add_sized(
                    at.size(),
                    egui::Button::new(RichText::new(search).color(p.faint)).fill(p.panel),
                )
                .on_hover_text("Search tables, commands and files")
                .clicked()
            {
                open_palette = true;
            }
        });
        if open_palette {
            self.palette = Some(crate::palette::Palette::new());
        }
        let r = ui.min_rect();
        ui.painter()
            .hline(r.x_range(), r.bottom(), Stroke::new(1.0, p.border));
        if let Some(i) = activate {
            self.active = i;
        }
        if let Some(i) = close {
            self.request_close_tab(i);
        }
    }

    /// The top of the window: the app, its menus, and the active tab's connection and
    /// actions.
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let p = theme::colors(ui);
        let i = self.active;
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let logo = self.logo_texture(ui.ctx()).clone();
            ui.add(egui::Image::new(egui::load::SizedTexture::new(
                logo.id(),
                egui::vec2(26.0, 26.0),
            )));
            ui.label(
                RichText::new("DataDrop")
                    .font(FontId::new(14.0, theme::semibold()))
                    .color(p.text),
            );
            ui.add_space(4.0);
            if !self.has_native_menu() {
                // The menu bar takes all the width it's given: give it what the menus need.
                let cmd = ui
                    .allocate_ui_with_layout(
                        egui::vec2(300.0, 28.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| self.menu_bar(ui),
                    )
                    .inner;
                if let Some(cmd) = cmd {
                    self.menu_command(ui.ctx(), cmd);
                }
            }
            ui.add_space(12.0);

            // The connection this tab runs on (each tab has its own).
            ui.label(RichText::new("Runs on").color(p.faint));
            let current = self.docs[i].profile.clone();
            if let Some(driver) = current
                .as_ref()
                .and_then(|n| self.profiles.iter().find(|p| &p.name == n))
                .map(|p| p.driver)
            {
                kit::driver_badge(ui, driver, 18.0);
            }
            let label = current
                .clone()
                .unwrap_or_else(|| "Choose a connection".into());
            let in_tx = self.docs[i].in_transaction;
            ui.add_enabled_ui(!in_tx, |ui| {
                let resp = egui::ComboBox::from_id_salt(("tab-profile", self.docs[i].id))
                    .selected_text(RichText::new(label).font(FontId::new(13.0, theme::medium())))
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        for p in &self.profiles {
                            ui.selectable_value(
                                &mut self.docs[i].profile,
                                Some(p.name.clone()),
                                &p.name,
                            )
                            .on_hover_text(&p.target);
                        }
                        if self.profiles.is_empty() {
                            ui.weak("No connections yet");
                        }
                    });
                resp.response
                    .on_hover_text("The connection this tab runs on")
                    .on_disabled_hover_text("Commit or roll back the transaction first");
            });
            if self.docs[i].profile != current {
                let doc = &mut self.docs[i];
                match &doc.scan_check {
                    Some(c) if c.scans.is_some() => doc.scan_check = None,
                    Some(_) => {
                        if let Some(t) = &doc.running {
                            t.cancel();
                        }
                    }
                    None => {}
                }
                // A different connection: the old session isn't needed.
                self.backend.fire(Command::SessionClose {
                    session: self.docs[i].session(),
                });
            }
            ui.add_space(12.0);

            let running = self.docs[i].running.is_some();
            let relational = self
                .driver_of(self.docs[i].profile.as_deref())
                .is_relational();
            ui.add_enabled_ui(!running, |ui| {
                if ui
                    .add(kit::primary(ui, format!("{} Run", icon::PLAY)))
                    .on_hover_text(format!(
                        "Run the selection, or the statement at the cursor ({})",
                        ui.ctx().format_shortcut(&RUN)
                    ))
                    .clicked()
                {
                    self.run(ui.ctx(), false);
                }
                if ui
                    .button(format!("{} Run all", icon::FAST_FORWARD))
                    .on_hover_text(format!(
                        "Run every statement in the tab ({})",
                        ui.ctx().format_shortcut(&RUN_ALL)
                    ))
                    .clicked()
                {
                    self.run(ui.ctx(), true);
                }
                if relational
                    && ui
                        .button(format!("{} Explain", icon::TREE_STRUCTURE))
                        .on_hover_text(format!(
                            "Show how the database will run the statement, without running it ({})",
                            ui.ctx().format_shortcut(&EXPLAIN)
                        ))
                        .clicked()
                {
                    self.explain(ui.ctx(), false);
                }
                if relational
                    && ui
                        .button(format!("{} Analyze", icon::TIMER))
                        .on_hover_text(format!(
                            "Run the statement and time each step ({}). Changes to data are \
                         rolled back.",
                            ui.ctx().format_shortcut(&ANALYZE)
                        ))
                        .clicked()
                {
                    self.explain(ui.ctx(), true);
                }
            });
            if running
                && ui
                    .add(kit::danger(ui, format!("{} Stop", icon::STOP)))
                    .on_hover_text("Cancel the query on the server")
                    .clicked()
                && let Some(t) = &self.docs[i].running
            {
                t.cancel();
            }
            if relational {
                ui.add_space(12.0);
                self.commit_mode(ui, i);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new(icon::MAGNIFYING_GLASS).color(p.muted))
                            .frame_when_inactive(false),
                    )
                    .on_hover_text(format!(
                        "Find and replace ({})",
                        ui.ctx().format_shortcut(&FIND)
                    ))
                    .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.open_find(&ctx, true);
                }
            });
        });
    }

    /// Format the selection, or the whole tab.
    pub fn format_sql(&mut self, ctx: &egui::Context) {
        let dialect = self.dialect_of(self.docs[self.active].profile.as_deref());
        let doc = &mut self.docs[self.active];
        let range = doc.selection(ctx).unwrap_or(0..doc.text.len());
        let original = &doc.text[range.clone()];
        let mut formatted = datadrop_core::format::format_sql(original, dialect);
        if formatted.is_empty() {
            return;
        }
        // A selection gets back only what it had: no `;` or newline added at the end.
        if range != (0..doc.text.len()) {
            let had_semicolon = original.trim_end().ends_with(';');
            formatted = formatted.trim_end().to_owned();
            if !had_semicolon {
                formatted.pop();
            }
        }
        if formatted == original {
            return;
        }
        doc.text.replace_range(range.clone(), &formatted);
        doc.select = Some(range.start..range.start + formatted.len());
        doc.request_focus = true;
    }

    /// Auto-commit on or off.
    fn commit_mode(&mut self, ui: &mut egui::Ui, i: usize) {
        let doc = &mut self.docs[i];
        // Manual: what runs stays in a transaction until it's committed (or rolled back).
        let picked = kit::segmented(ui, !doc.manual_commit, ["Auto-commit", "Manual"]);
        if let Some(auto) = picked {
            doc.manual_commit = !auto;
            self.backend.fire(Command::SessionAutocommit {
                session: doc.session(),
                autocommit: auto,
            });
        }
    }

    /// While a transaction is open: what that means, and Commit / Roll back.
    fn transaction_bar(&mut self, ui: &mut egui::Ui) {
        let i = self.active;
        let doc = &self.docs[i];
        if !doc.in_transaction {
            return;
        }
        let busy = doc.tx_task.is_some() || doc.running.is_some();
        let p = theme::colors(ui);
        let mut action = None;
        egui::Frame::new()
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                kit::banner(ui, p.warn, |ui| {
                    ui.label(
                        RichText::new("Transaction open")
                            .font(FontId::new(13.0, theme::semibold()))
                            .color(p.text),
                    );
                    ui.label(
                        RichText::new(
                            "Changes made in this tab aren't saved (or seen by others) until you \
                             commit",
                        )
                        .color(p.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_enabled_ui(!busy, |ui| {
                            if ui
                                .add(kit::primary(ui, format!("{} Commit", icon::CHECK)))
                                .clicked()
                            {
                                action = Some(TransactionAction::Commit);
                            }
                            if ui
                                .button(format!("{} Roll back", icon::ARROW_U_UP_LEFT))
                                .clicked()
                            {
                                action = Some(TransactionAction::Rollback);
                            }
                        });
                    });
                });
            });
        if let Some(a) = action {
            self.end_transaction(i, a, false);
        }
    }

    fn end_transaction(&mut self, i: usize, action: TransactionAction, close: bool) {
        let doc = &mut self.docs[i];
        let Some(profile) = doc.profile.clone() else {
            return;
        };
        doc.close_after_tx = close;
        doc.tx_task = Some(self.backend.run(Command::Transaction {
            profile,
            session: doc.session(),
            action,
        }));
    }

    fn find_bar(&mut self, ui: &mut egui::Ui) {
        if !self.find.open {
            return;
        }
        let count = editor::find_all(
            &self.docs[self.active].text,
            &self.find.query,
            self.find.match_case,
        )
        .len();
        let mut step = None;
        let p = theme::colors(ui);
        egui::Frame::new()
            .fill(p.panel)
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let l = ui.label(RichText::new(icon::MAGNIFYING_GLASS).color(p.faint));
                    let field = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.find.query)
                                .hint_text("Find")
                                .desired_width(220.0),
                        )
                        .labelled_by(l.id);
                    if field.changed() {
                        self.find.current = None;
                    }
                    if self.find.focus {
                        field.request_focus();
                        self.find.focus = false;
                    }
                    if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        step = Some(!ui.input(|i| i.modifiers.shift));
                        field.request_focus();
                    }
                    if ui
                        .selectable_label(self.find.match_case, "Aa")
                        .on_hover_text("Match case")
                        .clicked()
                    {
                        self.find.match_case = !self.find.match_case;
                        self.find.current = None;
                    }
                    if ui
                        .small_button(icon::ARROW_UP)
                        .on_hover_text("Previous (Shift+Enter)")
                        .clicked()
                    {
                        step = Some(false);
                    }
                    if ui
                        .small_button(icon::ARROW_DOWN)
                        .on_hover_text("Next (Enter)")
                        .clicked()
                    {
                        step = Some(true);
                    }
                    let status = match (count, self.find.current) {
                        (0, _) if !self.find.query.is_empty() => "No matches".to_owned(),
                        (0, _) => String::new(),
                        (n, Some(c)) if c < n => format!("{} of {n}", c + 1),
                        (n, _) => format!("{n} found"),
                    };
                    ui.weak(status);
                    if !self.find.replace
                        && ui
                            .small_button(icon::CARET_DOWN)
                            .on_hover_text("Replace")
                            .clicked()
                    {
                        self.find.replace = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button(icon::X)
                            .on_hover_text("Close (Esc)")
                            .clicked()
                        {
                            self.find.open = false;
                        }
                    });
                });
                if self.find.replace {
                    ui.horizontal(|ui| {
                        let l = ui.label(RichText::new(icon::SWAP).color(p.faint));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find.replacement)
                                .hint_text("Replace with")
                                .desired_width(220.0),
                        )
                        .labelled_by(l.id);
                        if ui.button("Replace").clicked() {
                            self.replace_one();
                        }
                        if ui.add(kit::ghost(ui, "Replace all")).clicked() {
                            self.replace_all();
                        }
                    });
                }
            });
        let r = ui.min_rect();
        ui.painter()
            .hline(r.x_range(), r.bottom(), Stroke::new(1.0, p.border));
        if let Some(forward) = step {
            self.find_step(forward);
        }
    }

    fn browser_action(&mut self, action: BrowserAction) {
        // The menus leave these out where they don't apply; the command palette and
        // the menu bar act on whatever connection is active.
        let schema_only = match &action {
            BrowserAction::EditTable { profile, .. } => Some((profile, "the table editor")),
            BrowserAction::Diagram { profile, .. } => Some((profile, "diagrams")),
            BrowserAction::Compare { profile, .. } => Some((profile, "schema diffs")),
            BrowserAction::ShowDdl { profile, .. } => Some((profile, "DDL")),
            BrowserAction::Import { profile, .. } => Some((profile, "import")),
            _ => None,
        };
        if let Some((profile, what)) = schema_only {
            let driver = self.driver_of(Some(profile));
            if !driver.is_relational() {
                self.toasts.info(driver.unsupported(what));
                return;
            }
        }
        match action {
            BrowserAction::Add => self.form = Some(ProfileForm::new(self.keychain())),
            BrowserAction::NewTab(p) => {
                self.new_tab(Some(p));
            }
            BrowserAction::Edit(name) => match self.backend.client.store().get(&name) {
                Ok(p) => self.form = Some(ProfileForm::edit(&p, self.keychain())),
                Err(e) => {
                    self.toasts.error(e.to_string());
                }
            },
            BrowserAction::Delete(name) => {
                self.confirm = Some(Confirm {
                    title: format!("Delete the connection {name}?"),
                    text: "Its saved settings and password are removed. Your databases and \
                           .sql files aren't touched."
                        .into(),
                    kind: ConfirmKind::DeleteProfile(name),
                });
            }
            BrowserAction::Diagram { profile, schema } => {
                if !self
                    .diagrams
                    .iter()
                    .any(|d| d.profile == profile && d.schema == schema)
                {
                    self.diagrams
                        .push(DiagramView::new(&self.backend, profile, schema));
                }
            }
            BrowserAction::Compare { profile, schema } => {
                self.diff = Some(DiffDialog::new(profile, schema));
            }
            BrowserAction::EditTable {
                profile,
                schema,
                table,
            } => {
                let dialect = self.dialect_of(Some(&profile));
                self.editor = Some(TableEditor::new(
                    profile,
                    schema,
                    dialect,
                    table.map(|t| *t),
                ));
            }
            BrowserAction::Import {
                profile,
                schema,
                table,
            } => {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Data", &["csv", "tsv", "tab", "txt", "json"])
                    .add_filter("All files", &["*"])
                    .pick_file()
                {
                    self.import = Some(ImportDialog::new(
                        &self.backend,
                        profile,
                        schema,
                        table,
                        path,
                    ));
                }
            }
            BrowserAction::ShowDdl {
                profile,
                schema,
                kind,
                name,
            } => {
                let title = match kind {
                    ObjectKind::Schema => format!("{schema} (DDL)"),
                    _ => format!("{name} (DDL)"),
                };
                let task = self.backend.run(Command::Ddl {
                    profile: profile.clone(),
                    schema: Some(schema),
                    kind,
                    name,
                });
                self.ddl_tasks.push((Some(task), profile, title));
            }
            BrowserAction::OpenTable {
                profile,
                schema,
                table,
            } => {
                let sql = sql::select_rows(&schema, &table, self.dialect_of(Some(&profile)));
                let i = self.new_tab(Some(profile));
                self.docs[i].text = sql.clone();
                self.docs[i].saved_text = sql;
                self.show_rows(i);
            }
        }
    }

    /// Whether a result can be edited: it must come from one table, whose primary
    /// key is in the result.
    fn check_editable(&mut self, doc: usize, result: usize) {
        let dialect = self.dialect_of(self.docs[doc].profile.as_deref());
        let d = &mut self.docs[doc];
        let (Some(out), Some(profile)) = (&d.output, d.profile.clone()) else {
            return;
        };
        let Some(r) = out.results.get(result) else {
            return;
        };
        // A filtered result has the rows of the query as written.
        let sql = match &d.filter {
            Some(f) if f.wrapped == r.sql && !f.base.is_empty() => &f.base,
            _ => &r.sql,
        };
        if dialect == Dialect::ClickHouse {
            d.grid.editability = Editability::ReadOnly(
                "ClickHouse changes rows with ALTER TABLE … UPDATE / DELETE, not one by one."
                    .into(),
            );
            return;
        }
        d.grid.editability = match edit::source_table(sql, dialect) {
            None if dialect == Dialect::PartiQL => Editability::ReadOnly(
                "Only whole attributes of one table's items can be edited (no nested paths \
                 such as m.x or l[0])."
                    .into(),
            ),
            None => Editability::ReadOnly(
                "Only results from a single table can be edited (no joins, grouping, DISTINCT \
                 or subqueries)."
                    .into(),
            ),
            Some(source) => Editability::Checking(
                Some(self.backend.run(Command::Columns {
                    profile,
                    schema: source.schema.clone(),
                    table: source.table.clone(),
                })),
                source,
            ),
        };
    }

    /// Run a result's query again, filtered by the condition typed for it, or sorted by
    /// column `sort` (ascending, descending, then not, as clicks go).
    fn filter_result(&mut self, doc: usize, result: usize, sort: Option<usize>) {
        let dialect = self.dialect_of(self.docs[doc].profile.as_deref());
        let d = &mut self.docs[doc];
        let (Some(r), Some(profile)) = (
            d.output.as_ref().and_then(|o| o.results.get(result)),
            d.profile.clone(),
        ) else {
            return;
        };
        let column = sort.and_then(|c| r.columns.get(c)).map(|c| c.name.clone());
        let sql = r.sql.clone();
        let f = d.filter.get_or_insert_with(Default::default);
        if f.base.is_empty() || f.wrapped != sql {
            f.base = sql;
        }
        if let Some(col) = column {
            f.order = match f.order.take() {
                Some((c, false)) if c == col => Some((col, true)),
                Some((c, true)) if c == col => None,
                _ => Some((col, false)),
            };
        } else {
            f.applied = f.text.trim().to_owned();
        }
        let wrapped = if f.applied.is_empty() && f.order.is_none() {
            f.base.clone()
        } else {
            sql::filtered(
                &f.base,
                &f.applied,
                f.order.as_ref().map(|(c, desc)| (c.as_str(), *desc)),
                dialect,
            )
        };
        f.wrapped = wrapped.clone();
        d.ran = None;
        let command = Command::Query {
            profile,
            sql: wrapped,
            session: Some(d.session()),
            max_rows: Some(self.settings.max_rows),
            autocommit: Some(!d.manual_commit),
        };
        self.start(doc, command, ResultView::Results);
    }

    fn clear_filter(&mut self, doc: usize) {
        if let Some(f) = &mut self.docs[doc].filter {
            f.text.clear();
            f.order = None;
        }
        let result = self.docs[doc].grid.result.unwrap_or(0);
        self.filter_result(doc, result, None);
    }

    /// Show the SQL that saves a result's edits.
    fn review_edits(&mut self, doc: usize, result: usize) {
        let dialect = self.dialect_of(self.docs[doc].profile.as_deref());
        let d = &mut self.docs[doc];
        let Some(r) = d.output.as_ref().and_then(|o| o.results.get(result)) else {
            return;
        };
        let Editability::Editable { source, key } = &d.grid.editability else {
            return;
        };
        let statements = if dialect == Dialect::PartiQL {
            edit::partiql_statements(&source.table, key, &r.columns, &r.rows, &d.grid.edits)
        } else {
            let columns: Vec<String> = r.columns.iter().map(|c| c.name.clone()).collect();
            edit::statements(dialect, source, key, &columns, &r.rows, &d.grid.edits)
        };
        match statements {
            Ok(statements) if statements.is_empty() => {
                self.toasts.info("Nothing has changed.");
            }
            Ok(statements) => {
                d.grid.review = Some(Review {
                    statements,
                    saving: None,
                    error: None,
                    refresh: r.sql.clone(),
                });
            }
            Err(e) => {
                self.toasts.error(e.to_string());
            }
        }
    }

    fn review_dialog(&mut self, ctx: &egui::Context) {
        let i = self.active;
        let Some(profile) = self.docs[i].profile.clone() else {
            return;
        };
        let dynamodb = self.dialect_of(Some(&profile)) == Dialect::PartiQL;
        let Some(review) = &mut self.docs[i].grid.review else {
            return;
        };
        let mut done = None;
        if let Some(r) = poll(&mut review.saving) {
            match r {
                Ok(_) => done = Some(true),
                Err(e) => review.error = Some(e.to_string()),
            }
        }
        let mut close = false;
        let mut save = false;
        egui::Modal::new(egui::Id::new("review-edits"))
            .styled(ctx)
            .show(ctx, |ui| {
                ui.set_width(620.0);
                let n = review.statements.len();
                let plural = if n == 1 { "" } else { "s" };
                let note = if dynamodb {
                    format!(
                        "{n} statement{plural} will run in one DynamoDB transaction. If an \
                         item to change no longer exists, or one to add already does, nothing \
                         is saved."
                    )
                } else {
                    format!(
                        "{n} statement{plural} will run in one transaction. If any of them \
                         doesn't change exactly one row, nothing is saved."
                    )
                };
                kit::sheet_header(ui, "Save changes", Some(&note));
                let mut text = review
                    .statements
                    .iter()
                    .map(|s| format!("{s};"))
                    .collect::<Vec<_>>()
                    .join("\n");
                egui::ScrollArea::vertical()
                    .max_height(280.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut text)
                                .code_editor()
                                .desired_width(f32::INFINITY)
                                .interactive(true),
                        );
                    });
                if let Some(e) = &review.error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                }
                kit::sheet_footer(ui, |ui| {
                    let saving = review.saving.is_some();
                    if ui.add_enabled(!saving, kit::primary(ui, "Save")).clicked() {
                        save = true;
                    }
                    if ui.add_enabled(!saving, kit::ghost(ui, "Cancel")).clicked() {
                        close = true;
                    }
                    if saving {
                        ui.spinner();
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        if ui.button(format!("{} Copy SQL", icon::COPY)).clicked() {
                            ui.ctx().copy_text(text.clone());
                        }
                    });
                });
            });
        if save {
            review.error = None;
            review.saving = Some(self.backend.run(Command::ApplyEdits {
                profile,
                statements: review.statements.clone(),
            }));
        }
        if close {
            self.docs[i].grid.review = None;
        }
        if done == Some(true) {
            let refresh = self.docs[i].grid.review.take().map(|r| r.refresh);
            self.docs[i].grid = Default::default();
            self.toasts.success("Saved");
            if let Some(sql) = refresh {
                self.rerun(i, sql);
            }
        }
    }

    /// Run `sql` in tab `i` (to show a table again after saving, say).
    fn rerun(&mut self, i: usize, sql: String) {
        let doc = &mut self.docs[i];
        doc.ran = None;
        let Some(profile) = doc.profile.clone() else {
            return;
        };
        doc.running = Some(self.backend.run(Command::Query {
            profile,
            sql,
            session: Some(doc.session()),
            max_rows: Some(self.settings.max_rows),
            autocommit: Some(!doc.manual_commit),
        }));
        doc.run_started = Some(Instant::now());
        doc.view = ResultView::Results;
    }

    /// Save a result to a file. If it was cut short by the row limit (and is a query),
    /// the statement runs again with every row streamed into the file.
    fn export_result(&mut self, doc: usize, result: usize) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("CSV", &["csv"])
            .add_filter("Tab-separated", &["tsv"])
            .add_filter("JSON", &["json"])
            .set_file_name("result.csv")
            .save_file()
        else {
            return;
        };
        self.export_result_to(doc, result, path);
    }

    pub fn export_result_to(&mut self, doc: usize, result: usize, path: std::path::PathBuf) {
        let Some(out) = &self.docs[doc].output else {
            return;
        };
        let Some(r) = out.results.get(result).cloned() else {
            return;
        };
        let format = ExportFormat::from_path(&path).unwrap_or(ExportFormat::Csv);
        let dialect = self.dialect_of(self.docs[doc].profile.as_deref());
        let is_query = matches!(
            sql::first_keyword(&r.sql, dialect).as_deref(),
            Some("SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW")
        );
        // The grid holds text, so DynamoDB's JSON types need the items read again.
        let typed = dialect == Dialect::PartiQL && format == ExportFormat::Json;
        if (r.truncated || typed)
            && is_query
            && let Some(profile) = self.docs[doc].profile.clone()
        {
            let d = &mut self.docs[doc];
            d.exporting = Some(self.backend.run(Command::Export {
                profile,
                sql: r.sql,
                path,
                format: Some(format),
                session: Some(d.session()),
            }));
            return;
        }
        let names: Vec<&str> = r.columns.iter().map(|c| c.name.as_str()).collect();
        let written = std::fs::File::create(&path)
            .and_then(|f| export::write_all(std::io::BufWriter::new(f), format, &names, &r.rows));
        match written {
            Ok(n) => {
                self.toasts
                    .success(format!("Saved {n} rows to {}", file_name(&path)));
            }
            Err(e) => {
                self.toasts
                    .error(format!("Couldn't save {}: {e}", path.display()));
            }
        }
    }

    fn history_action(&mut self, ctx: &egui::Context, action: HistoryAction) {
        match action {
            HistoryAction::OpenInTab(e) => {
                let known = self.profiles.iter().any(|p| p.name == e.profile);
                let i = self.new_tab(known.then_some(e.profile));
                self.docs[i].text = e.sql;
            }
            HistoryAction::Insert(sql) => {
                let doc = &mut self.docs[self.active];
                let at = doc.cursor_range(ctx).map_or(doc.text.len(), |r| r.end);
                // On its own line(s).
                let mut text = sql;
                if at > 0 && !doc.text[..at].ends_with('\n') {
                    text.insert(0, '\n');
                }
                if !text.ends_with('\n') && at < doc.text.len() {
                    text.push('\n');
                }
                doc.text.insert_str(at, &text);
                let end = at + text.len();
                doc.select = Some(end..end);
                doc.request_focus = true;
            }
            HistoryAction::Clear => {
                self.confirm = Some(Confirm {
                    kind: ConfirmKind::ClearHistory,
                    title: "Clear the query history?".into(),
                    text: "Every query you've run, from the app and the command line, is \
                           forgotten."
                        .into(),
                });
            }
        }
    }

    fn show_rows(&mut self, i: usize) {
        let doc = &mut self.docs[i];
        doc.ran = Some((0, doc.text.clone()));
        let Some(profile) = doc.profile.clone() else {
            return;
        };
        doc.running = Some(self.backend.run(Command::Query {
            profile,
            sql: doc.text.clone(),
            session: Some(doc.session()),
            max_rows: Some(self.settings.max_rows.min(sql::SHOW_ROWS)),
            autocommit: Some(!doc.manual_commit),
        }));
        doc.run_started = Some(Instant::now());
    }

    fn trust_dialog(&mut self, ctx: &egui::Context) {
        let Some(t) = self.trust.clone() else { return };
        let mut choice = None;
        egui::Modal::new(egui::Id::new("trust-ssh"))
            .styled(ctx)
            .show(ctx, |ui| {
                ui.set_width(500.0);
                kit::sheet_header(
                    ui,
                    "Trust this SSH server?",
                    Some(&format!(
                        "DataDrop hasn't connected to {}:{} before. Its key fingerprint is:",
                        t.host, t.port
                    )),
                );
                kit::card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.monospace(&t.fingerprint);
                });
                ui.add_space(10.0);
                ui.weak(
                    "Check it with the server's admin (or `ssh-keygen -lf` on the server) before \
                 trusting it: a different fingerprint can mean someone is intercepting the \
                 connection.",
                );
                kit::sheet_footer(ui, |ui| {
                    if ui.add(kit::primary(ui, "Trust")).clicked() {
                        choice = Some(true);
                    }
                    if ui.add(kit::ghost(ui, "Cancel")).clicked() {
                        choice = Some(false);
                    }
                });
            });
        match choice {
            Some(true) => {
                self.trusting = Some(self.backend.run(t.command()));
                self.trust = None;
            }
            Some(false) => self.trust = None,
            None => {}
        }
    }

    /// The command palette, and what was picked in it.
    fn palette_ui(&mut self, ctx: &egui::Context) {
        if self.palette.is_none() {
            return;
        }
        // The tables of every connection a tab is on (loading any not read yet).
        let mut profiles: Vec<String> =
            self.docs.iter().filter_map(|d| d.profile.clone()).collect();
        profiles.sort();
        profiles.dedup();
        let catalogs: Vec<(String, Arc<Catalog>)> = profiles
            .into_iter()
            .map(|p| (p.clone(), self.catalog_for(Some(p))))
            .collect();
        let files = self.settings.recent_files.clone();
        let sources = crate::palette::Sources {
            catalogs: &catalogs,
            files: &files,
            has_schema: self.active_schema().is_some(),
        };
        let Some(done) = self.palette.as_mut().and_then(|p| p.ui(ctx, &sources)) else {
            return;
        };
        self.palette = None;
        let crate::palette::PaletteDone::Pick { item, new_tab } = done else {
            return;
        };
        match item {
            crate::palette::Item::Table {
                profile,
                schema,
                name,
                ..
            } => {
                let doc = &self.docs[self.active];
                if !new_tab && doc.text.trim().is_empty() && doc.running.is_none() {
                    // An empty tab shows the rows itself.
                    let sql = sql::select_rows(&schema, &name, self.dialect_of(Some(&profile)));
                    let i = self.active;
                    self.docs[i].profile = Some(profile);
                    self.docs[i].text = sql;
                    self.show_rows(i);
                } else {
                    self.browser_action(BrowserAction::OpenTable {
                        profile,
                        schema,
                        table: name,
                    });
                }
            }
            crate::palette::Item::Command(cmd) => self.menu_command(ctx, cmd),
            crate::palette::Item::File(path) => self.open_path(&path),
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        self.palette_ui(ctx);
        for d in &mut self.diagrams {
            d.ui(ctx, &mut self.toasts);
        }
        self.diagrams.retain(|d| d.open);
        self.review_dialog(ctx);
        if let Some(d) = &mut self.diff
            && let Some(done) = d.ui(ctx, &self.backend, &self.profiles)
        {
            self.diff = None;
            if let DiffDone::Script {
                profile,
                title,
                sql,
            } = done
            {
                let i = self.new_tab(Some(profile));
                self.docs[i].untitled_name = title;
                self.docs[i].text = sql;
            }
        }
        if let Some(e) = &mut self.editor
            && let Some(done) = e.ui(ctx, &self.backend)
        {
            let e = self.editor.take().expect("checked above");
            if let EditorDone::Applied = done {
                self.toasts.success(if e.is_new() {
                    "Table created".to_owned()
                } else {
                    "Table changed".to_owned()
                });
                self.schema_changed(&e.profile);
            }
        }
        if let Some(d) = &mut self.import
            && let Some(done) = d.ui(ctx, &self.backend)
        {
            let d = self.import.take().expect("checked above");
            if let ImportDone::Imported(rows) = done {
                self.toasts.success(format!(
                    "Imported {rows} row{} into {}",
                    if rows == 1 { "" } else { "s" },
                    d.table
                ));
            }
        }
        if let Some(p) = &mut self.params
            && let Some(done) = p.ui(ctx)
        {
            let p = self.params.take().expect("checked above");
            if let ParamsDone::Run(sql, remember) = done
                && let Some(i) = self.docs.iter().position(|d| d.id == p.doc)
            {
                self.docs[i].param_values.extend(remember);
                self.run_sql(i, p.then, p.profile, sql);
            }
        }
        if self.form.is_none() {
            self.trust_dialog(ctx);
        }
        if let Some(form) = &mut self.form
            && let Some(done) = form.ui(ctx, &self.backend)
        {
            if let FormDone::Saved(name) = done {
                if let Some(old) = form.previous.clone() {
                    self.browser.forget(&old);
                    self.catalogs.remove(&old);
                    // Tabs on the old name follow the rename.
                    for d in &mut self.docs {
                        if d.profile.as_deref() == Some(old.as_str()) {
                            d.profile = Some(name.clone());
                        }
                    }
                }
                self.schema_changed(&name);
                self.toasts.success(format!("Saved {name}"));
                if self.settings.last_profile.is_none() {
                    self.settings.last_profile = Some(name.clone());
                }
                if let Ok(p) = self.backend.client.store().get_without_secrets(&name)
                    && p.driver.is_file()
                    && !p.database.is_empty()
                {
                    self.remember_recent(PathBuf::from(p.database));
                }
                self.refresh_profiles();
            }
            self.form = None;
        }

        let Some(c) = &self.confirm else { return };
        let mut choice: Option<&str> = None;
        egui::Modal::new(egui::Id::new("confirm"))
            .styled(ctx)
            .show(ctx, |ui| {
                ui.set_width(420.0);
                let danger = !matches!(c.kind, ConfirmKind::CloseTab(_));
                let p = theme::colors(ui);
                ui.horizontal_top(|ui| {
                    let color = if danger { p.bad } else { p.accent };
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 10, theme::alpha(color, 0x24));
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        if danger { "!" } else { "?" },
                        FontId::new(17.0, theme::semibold()),
                        color,
                    );
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(&c.title)
                                .font(FontId::new(15.0, theme::semibold()))
                                .color(p.text),
                        );
                        ui.label(RichText::new(&c.text).color(p.muted));
                    });
                });
                // The main action lands bottom right; Cancel on the left.
                kit::sheet_footer(ui, |ui| {
                    match &c.kind {
                        ConfirmKind::CloseTab(_) => {
                            if ui.add(kit::primary(ui, "Save")).clicked() {
                                choice = Some("save");
                            }
                            if ui.add(kit::ghost(ui, "Don't save")).clicked() {
                                choice = Some("discard");
                            }
                        }
                        ConfirmKind::Quit => {
                            if ui.add(kit::danger(ui, "Quit without saving")).clicked() {
                                choice = Some("discard");
                            }
                        }
                        ConfirmKind::ClearHistory => {
                            if ui.add(kit::danger(ui, "Clear")).clicked() {
                                choice = Some("delete");
                            }
                        }
                        ConfirmKind::OpenTransaction(_) => {
                            if ui.add(kit::danger(ui, "Roll back and close")).clicked() {
                                choice = Some("rollback");
                            }
                            if ui.button("Commit and close").clicked() {
                                choice = Some("commit");
                            }
                        }
                        ConfirmKind::DiscardEdits(..) => {
                            if ui.add(kit::danger(ui, "Discard")).clicked() {
                                choice = Some("discard");
                            }
                            if ui.button("Review and save").clicked() {
                                choice = Some("review");
                            }
                        }
                        ConfirmKind::DeleteProfile(_) => {
                            if ui.add(kit::danger(ui, "Delete")).clicked() {
                                choice = Some("delete");
                            }
                        }
                        ConfirmKind::Scan { .. } => {
                            if ui.add(kit::primary(ui, "Run anyway")).clicked() {
                                choice = Some("run");
                            }
                            if ui.button("Run and stop warning").clicked() {
                                choice = Some("quiet");
                            }
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        if ui.add(kit::ghost(ui, "Cancel")).clicked() {
                            choice = Some("cancel");
                        }
                    });
                });
            });
        let Some(choice) = choice else { return };
        let c = self.confirm.take().expect("checked above");
        match (c.kind, choice) {
            (ConfirmKind::CloseTab(id), "save") => {
                if let Some(i) = self.docs.iter().position(|d| d.id == id)
                    && self.save(i, false)
                {
                    self.close_tab(i);
                }
            }
            (ConfirmKind::CloseTab(id), "discard") => {
                if let Some(i) = self.docs.iter().position(|d| d.id == id) {
                    self.close_tab(i);
                }
            }
            (ConfirmKind::Quit, "discard") => {
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            (ConfirmKind::ClearHistory, "delete") => {
                self.backend.fire(Command::HistoryClear { profile: None });
                self.history.entries.clear();
                self.history.stale = true;
            }
            (ConfirmKind::OpenTransaction(id), "commit") => {
                if let Some(i) = self.docs.iter().position(|d| d.id == id) {
                    self.end_transaction(i, TransactionAction::Commit, true);
                }
            }
            (ConfirmKind::OpenTransaction(id), "rollback") => {
                if let Some(i) = self.docs.iter().position(|d| d.id == id) {
                    self.end_transaction(i, TransactionAction::Rollback, true);
                }
            }
            (ConfirmKind::DiscardEdits(id, _), "review") => {
                if let Some(i) = self.docs.iter().position(|d| d.id == id) {
                    self.active = i;
                    let result = self.docs[i].grid.result.unwrap_or(0);
                    self.review_edits(i, result);
                }
            }
            (ConfirmKind::DiscardEdits(id, then), "discard") => {
                if let Some(i) = self.docs.iter().position(|d| d.id == id) {
                    self.docs[i].grid = Default::default();
                    match then {
                        AfterDiscard::Run(command, view) => self.start(i, *command, view),
                        AfterDiscard::Close => self.request_close_tab(i),
                    }
                }
            }
            (ConfirmKind::DeleteProfile(name), "delete") => {
                self.delete_task = Some(self.backend.run(Command::ProfileRemove { name }));
            }
            (ConfirmKind::Scan { doc, profile, sql }, "run" | "quiet") => {
                if choice == "quiet" {
                    self.stop_scan_warnings(&profile);
                }
                if let Some(i) = self.docs.iter().position(|d| d.id == doc) {
                    self.run_now(i, Then::Run, profile, sql);
                }
            }
            _ => {}
        }
    }

    fn save_settings_if_changed(&mut self) {
        if self.settings != self.saved_settings {
            match self.settings.save(self.backend.config.root()) {
                Ok(()) => self.saved_settings = self.settings.clone(),
                Err(e) => {
                    self.toasts.error(format!("Couldn't save settings: {e}"));
                    // Don't retry every frame.
                    self.saved_settings = self.settings.clone();
                }
            }
        }
    }
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_tasks();
        self.dropped_files(&ctx);
        #[cfg(target_os = "macos")]
        self.native_menu_commands(&ctx);
        self.shortcuts(&ctx);
        self.handle_close(&ctx);

        let p = theme::colors(ui);
        egui::Panel::top("top")
            .exact_size(48.0)
            .frame(
                egui::Frame::new()
                    .fill(p.panel)
                    .inner_margin(Margin::symmetric(12, 0)),
            )
            .show(ui, |ui| self.top_bar(ui));
        egui::Panel::left("browser")
            .resizable(true)
            .default_size(272.0)
            .min_size(180.0)
            .frame(
                egui::Frame::new()
                    .fill(p.panel)
                    .inner_margin(Margin::same(10)),
            )
            .show(ui, |ui| {
                if let Some(explorer) = kit::segmented(
                    ui,
                    self.left == LeftView::Connections,
                    ["Explorer", "History"],
                ) {
                    self.left = if explorer {
                        LeftView::Connections
                    } else {
                        LeftView::History
                    };
                }
                match self.left {
                    LeftView::Connections => {
                        if let Some(a) = self.browser.ui(ui, &self.profiles, &self.backend) {
                            self.browser_action(a);
                        }
                    }
                    LeftView::History => {
                        if let Some(a) = self.history.ui(ui, &self.backend) {
                            self.history_action(&ctx, a);
                        }
                    }
                }
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.bg))
            .show(ui, |ui| {
                if self.show_welcome() {
                    let logo = self.logo_texture(ui.ctx()).clone();
                    if let Some(action) = welcome::ui(ui, &self.settings.recent_files, &logo) {
                        self.welcome_action(action);
                    }
                    return;
                }
                self.tab_strip(ui);
                self.transaction_bar(ui);
                self.find_bar(ui);
                let i = self.active;
                egui::Panel::bottom("results")
                    .resizable(true)
                    .default_size(320.0)
                    .min_size(80.0)
                    .frame(
                        egui::Frame::new()
                            .fill(p.panel)
                            .inner_margin(Margin::symmetric(12, 8)),
                    )
                    .show(ui, |ui| {
                        // Keep the pane's size whatever it shows.
                        ui.set_min_size(ui.available_size());
                        let dialect = self.dialect_of(self.docs[i].profile.as_deref());
                        match results::results_ui(
                            ui,
                            &mut self.docs[i],
                            dialect,
                            &mut self.settings.max_rows,
                        ) {
                            ResultsAction::Stop => {
                                if let Some(t) = &self.docs[i].running {
                                    t.cancel();
                                }
                            }
                            ResultsAction::Export(r) => self.export_result(i, r),
                            ResultsAction::CheckEditable(r) => self.check_editable(i, r),
                            ResultsAction::Review(r) => self.review_edits(i, r),
                            ResultsAction::Filter(r) => self.filter_result(i, r, None),
                            ResultsAction::Sort(r, col) => self.filter_result(i, r, Some(col)),
                            ResultsAction::ClearFilter => self.clear_filter(i),
                            ResultsAction::JumpToError => self.docs[i].jump_to_error(),
                            ResultsAction::None => {}
                        }
                    });
                let dialect = self.dialect_of(self.docs[i].profile.as_deref());
                let matches = self.find.matches(&self.docs[i].text);
                let current = self.find.current;
                let size = self.settings.editor_font_size;
                let catalog = self.catalog_for(self.docs[i].profile.clone());
                editor::editor_ui(
                    ui,
                    &mut self.docs[i],
                    dialect,
                    &matches,
                    current,
                    size,
                    &catalog,
                );
            });

        self.dialogs(&ctx);
        self.drop_overlay(&ctx);
        self.toasts.show(&ctx);
        let title = format!(
            "{}{} — DataDrop",
            self.docs[self.active].title(),
            if self.docs[self.active].dirty() {
                " ●"
            } else {
                ""
            }
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        self.save_settings_if_changed();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.remember_open_files();
        self.save_settings_if_changed();
        self.backend.shutdown();
    }
}

pub(crate) fn canonical_db_path(path: &std::path::Path) -> std::io::Result<PathBuf> {
    let path = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(path)
}

fn same_db_file(stored: &str, opened: &std::path::Path) -> bool {
    let stored = std::path::Path::new(stored);
    stored == opened || canonical_db_path(stored).is_ok_and(|path| path == opened)
}

/// "1 change", "3 changes".
fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}
