//! The SQL editor: a document per tab, the highlighted text area with line numbers,
//! and find / replace.

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use datadrop_core::QueryOutput;
use datadrop_core::complete::{self, Catalog, Completion, ItemKind};
use datadrop_core::diagnose::{self, Missing, MissingKind};
use datadrop_core::sql::{self, Dialect};
use egui::text::{CCursor, CCursorRange, LayoutJob, TextFormat};
use egui::{FontId, Galley, TextBuffer};
use egui::{Key, Modifiers};
use egui_phosphor::regular as icon;

use crate::backend::Task;
use crate::theme;

/// What the results pane shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResultView {
    #[default]
    Results,
    /// The error in full, the server's notices, and what ran earlier.
    Messages,
    Plan,
}

/// A statement that ran in a tab, for the Messages view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// On one line, shortened.
    pub sql: String,
    pub full_sql: String,
    pub elapsed_ms: Option<u64>,
    pub outcome: LogOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogOutcome {
    Rows(usize),
    Affected(u64),
    Failed(String),
    Cancelled,
}

/// A DynamoDB query waiting on whether it scans: `running` is the check until
/// `scans` has the answer, which waits for any other dialog to close.
pub struct ScanCheck {
    pub profile: String,
    pub sql: String,
    pub scans: Option<Vec<datadrop_core::command::Scan>>,
}

/// One editor tab.
pub struct Document {
    /// Unique for the app's lifetime: the tab's widget ids and its database session.
    pub id: u64,
    pub path: Option<PathBuf>,
    /// For untitled tabs: "Untitled 3".
    pub untitled_name: String,
    pub text: String,
    /// The text as last saved (or opened), to know whether there are changes.
    pub saved_text: String,
    pub profile: Option<String>,
    pub output: Option<QueryOutput>,
    /// Which result set is shown when a script returned several.
    pub shown_result: usize,
    pub running: Option<Task>,
    /// Checking whether a DynamoDB query scans, before running it.
    pub scan_check: Option<ScanCheck>,
    /// Editing the shown result.
    pub grid: crate::grid_edit::GridEdit,
    /// The results filtered or sorted by the server.
    pub filter: Option<crate::grid_edit::Filter>,
    /// Auto-commit is off: queries run in a transaction until it's committed.
    pub manual_commit: bool,
    /// The tab's session has a transaction open.
    pub in_transaction: bool,
    /// Committing or rolling back.
    pub tx_task: Option<Task>,
    /// Close the tab once `tx_task` is done.
    pub close_after_tx: bool,
    /// The values last given for the query's placeholders.
    pub param_values: std::collections::HashMap<String, (String, datadrop_core::params::ParamMode)>,
    pub view: ResultView,
    pub plan: Option<datadrop_core::Plan>,
    pub plan_error: Option<String>,
    /// Plan steps folded away (by position in the tree).
    pub plan_collapsed: std::collections::HashSet<String>,
    /// Exporting a result to a file.
    pub exporting: Option<Task>,
    pub run_started: Option<Instant>,
    /// Select this byte range in the editor on the next frame (find, say).
    pub select: Option<Range<usize>>,
    /// Scroll so this byte offset is visible on the next frame.
    pub scroll_to: Option<usize>,
    pub request_focus: bool,
    pub completion: Option<CompletionPopup>,
    /// Show suggestions now, even with nothing typed (Ctrl+Space).
    pub force_completion: bool,
    layout_cache: Option<(u64, Arc<Galley>)>,
    /// Where the cursor was last frame (char index), to scroll when it moves.
    last_cursor: Option<usize>,
    /// Where the next run's SQL starts in the text (the selection, say).
    pub run_from: usize,
    /// The SQL the last run sent, and where it started in the text.
    pub ran: Option<(usize, String)>,
    /// Where the last run failed, while the text is unchanged.
    pub error_mark: Option<ErrorMark>,
    /// The statements run in this tab, oldest first.
    pub log: Vec<LogEntry>,
}

/// A failed statement's place in the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorMark {
    /// Byte range in the text: the token at fault, or its line.
    pub range: Range<usize>,
    /// A token, not just a line.
    pub exact: bool,
    /// The database's message: its first line, without the code.
    pub message: String,
    /// The unknown table or column it's about, to suggest a near name.
    pub missing: Option<Missing>,
}

impl Document {
    pub fn untitled(id: u64, n: usize, profile: Option<String>) -> Self {
        Self {
            id,
            path: None,
            untitled_name: format!("Untitled {n}"),
            text: String::new(),
            saved_text: String::new(),
            profile,
            output: None,
            shown_result: 0,
            running: None,
            scan_check: None,
            grid: Default::default(),
            filter: None,
            param_values: Default::default(),
            manual_commit: false,
            in_transaction: false,
            tx_task: None,
            close_after_tx: false,
            view: ResultView::Results,
            plan: None,
            plan_error: None,
            plan_collapsed: Default::default(),
            exporting: None,
            run_started: None,
            select: None,
            scroll_to: None,
            request_focus: true,
            completion: None,
            force_completion: false,
            layout_cache: None,
            last_cursor: None,
            run_from: 0,
            ran: None,
            error_mark: None,
            log: vec![],
        }
    }

    pub fn open(id: u64, path: &Path, profile: Option<String>) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let text = String::from_utf8(bytes).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "the file isn't UTF-8 text")
        })?;
        // Keep line endings as they are; egui handles \r\n.
        let mut doc = Self::untitled(id, 0, profile);
        doc.path = Some(path.to_owned());
        doc.saved_text = text.clone();
        doc.text = text;
        Ok(doc)
    }

    pub fn title(&self) -> String {
        match &self.path {
            Some(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            None => self.untitled_name.clone(),
        }
    }

    pub fn dirty(&self) -> bool {
        self.text != self.saved_text
    }

    /// An untitled tab nobody has typed in: replaced when a file is opened.
    pub fn is_pristine(&self) -> bool {
        self.path.is_none() && self.text.is_empty() && self.output.is_none()
    }

    pub fn save_to(&mut self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("datadrop-tmp");
        std::fs::write(&tmp, self.text.as_bytes())?;
        std::fs::rename(&tmp, path)?;
        self.path = Some(path.to_owned());
        self.saved_text = self.text.clone();
        Ok(())
    }

    /// Mark where the last run failed, if the database said and the SQL that ran
    /// is still where it was in the text.
    pub fn mark_error(&mut self) {
        self.error_mark = self.find_error();
    }

    fn find_error(&self) -> Option<ErrorMark> {
        let e = self.output.as_ref()?.error.as_ref()?;
        let span = e.span.as_ref()?;
        let (origin, sql) = self.ran.as_ref()?;
        if self.text.get(*origin..origin + sql.len()) != Some(sql.as_str())
            || sql.get(e.start..e.start + e.sql.len()) != Some(e.sql.as_str())
        {
            return None;
        }
        let at = origin + e.start;
        Some(ErrorMark {
            range: at + span.range.start..at + span.range.end,
            exact: span.exact,
            message: short_message(&e.message, e.code.as_deref()),
            missing: diagnose::missing(&e.message),
        })
    }

    /// Add the last run's statements to the tab's log.
    pub fn log_run(&mut self) {
        let Some(out) = &self.output else { return };
        let entry = |sql: &str, elapsed_ms, outcome| {
            let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
            LogEntry {
                sql: flat,
                full_sql: sql.trim().to_owned(),
                elapsed_ms,
                outcome,
            }
        };
        for r in &out.results {
            let outcome = if r.returns_rows {
                LogOutcome::Rows(r.rows.len())
            } else {
                LogOutcome::Affected(r.rows_affected)
            };
            self.log.push(entry(&r.sql, Some(r.elapsed_ms), outcome));
        }
        if let Some(e) = &out.error
            && !e.sql.is_empty()
        {
            let outcome = if out.cancelled {
                LogOutcome::Cancelled
            } else {
                LogOutcome::Failed(short_message(&e.message, e.code.as_deref()))
            };
            self.log.push(entry(&e.sql, None, outcome));
        }
        let over = self
            .log
            .len()
            .saturating_sub(crate::messages_view::LOG_LIMIT);
        self.log.drain(..over);
    }

    /// Select where the last run failed, and show it.
    pub fn jump_to_error(&mut self) {
        if let Some(m) = &self.error_mark {
            self.select = Some(m.range.clone());
            self.scroll_to = Some(m.range.start);
            self.request_focus = true;
        }
    }

    /// Line and column (from 1, in characters) of byte `b`.
    pub fn line_col(&self, b: usize) -> (usize, usize) {
        let before = &self.text[..b.min(self.text.len())];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        (line, col)
    }

    pub fn session(&self) -> String {
        format!("tab-{}", self.id)
    }

    pub fn editor_id(&self) -> egui::Id {
        egui::Id::new(("sql-editor", self.id))
    }

    /// The selected text's byte range, if there's a selection.
    pub fn selection(&self, ctx: &egui::Context) -> Option<Range<usize>> {
        let r = self.cursor_range(ctx)?;
        (!r.is_empty()).then_some(r)
    }

    /// The cursor (or selection) as a byte range.
    pub fn cursor_range(&self, ctx: &egui::Context) -> Option<Range<usize>> {
        let state = egui::TextEdit::load_state(ctx, self.editor_id())?;
        let r = state.cursor.char_range()?.as_sorted_char_range();
        Some(char_to_byte(&self.text, r.start.0)..char_to_byte(&self.text, r.end.0))
    }
}

/// The first line of a database's message, without the code it ends with.
pub fn short_message(message: &str, code: Option<&str>) -> String {
    let first = message.lines().next().unwrap_or("").trim();
    match code {
        Some(c) => first
            .strip_suffix(&format!(" ({c})"))
            .unwrap_or(first)
            .to_owned(),
        None => first.to_owned(),
    }
}

/// A name in the catalog close to the unknown one: "did you mean …?".
pub fn suggestion(missing: &Missing, catalog: &Catalog) -> Option<String> {
    let name = missing.name.rsplit('.').next().unwrap_or(&missing.name);
    match missing.kind {
        MissingKind::Table => {
            diagnose::did_you_mean(name, catalog.tables.iter().map(|t| t.name.as_str()))
        }
        MissingKind::Column => {
            let mut columns: Vec<&str> = catalog
                .tables
                .iter()
                .flat_map(|t| t.columns.iter().map(String::as_str))
                .collect();
            columns.sort_unstable();
            columns.dedup();
            diagnose::did_you_mean(name, columns)
        }
    }
    .map(str::to_owned)
}

/// What the editor says beside the line that failed.
pub fn error_note(mark: &ErrorMark, catalog: &Catalog) -> String {
    match mark.missing.as_ref().and_then(|m| suggestion(m, catalog)) {
        Some(s) => format!("{} — did you mean \"{s}\"?", mark.message),
        None => mark.message.clone(),
    }
}

pub fn char_to_byte(text: &str, ci: usize) -> usize {
    text.char_indices().nth(ci).map_or(text.len(), |(b, _)| b)
}

pub fn byte_to_char(text: &str, b: usize) -> usize {
    text[..b.min(text.len())].chars().count()
}

/// Find / replace state, shared by all tabs (it acts on the open one).
#[derive(Default)]
pub struct Find {
    pub open: bool,
    pub replace: bool,
    pub query: String,
    pub replacement: String,
    pub match_case: bool,
    /// Focus the search field on the next frame.
    pub focus: bool,
    /// Index into the matches of the one last moved to.
    pub current: Option<usize>,
}

impl Find {
    pub fn matches(&self, text: &str) -> Vec<Range<usize>> {
        if self.open {
            find_all(text, &self.query, self.match_case)
        } else {
            vec![]
        }
    }
}

/// Non-overlapping matches of `query` in `text`, as byte ranges.
pub fn find_all(text: &str, query: &str, match_case: bool) -> Vec<Range<usize>> {
    if query.is_empty() {
        return vec![];
    }
    if match_case {
        return text
            .match_indices(query)
            .map(|(i, m)| i..i + m.len())
            .collect();
    }
    if query.is_ascii() {
        // ASCII-insensitive byte search: can't land inside a multi-byte char, as
        // every byte of the query is ASCII.
        let (t, q) = (text.as_bytes(), query.as_bytes());
        let mut out = vec![];
        let mut i = 0;
        while i + q.len() <= t.len() {
            if t[i..i + q.len()].eq_ignore_ascii_case(q) {
                out.push(i..i + q.len());
                i += q.len();
            } else {
                i += 1;
            }
        }
        return out;
    }
    // Unicode: compare char by char, lower-cased.
    let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mut out = vec![];
    let mut starts = text.char_indices().map(|(i, _)| i).peekable();
    while let Some(start) = starts.next() {
        let mut lowered = text[start..].chars().flat_map(char::to_lowercase);
        if q.iter().all(|c| lowered.next() == Some(*c)) {
            // Find where the match ends in the original text.
            let mut n = 0;
            let mut end = start;
            for c in text[start..].chars() {
                if n >= q.len() {
                    break;
                }
                n += c.to_lowercase().count();
                end += c.len_utf8();
            }
            out.push(start..end);
            while starts.peek().is_some_and(|&s| s < end) {
                starts.next();
            }
        }
    }
    out
}

/// The editor for a document: line numbers, highlighted text, find matches.
pub fn editor_ui(
    ui: &mut egui::Ui,
    doc: &mut Document,
    dialect: Dialect,
    matches: &[Range<usize>],
    current: Option<usize>,
    font_size: f32,
    catalog: &Catalog,
) {
    let id = doc.editor_id();
    let font = FontId::monospace(font_size);
    let dark = ui.visuals().dark_mode;

    // The suggestions list takes the arrow keys, Enter, Tab and Esc while it's open
    // (before the text area sees them).
    if let Some(popup) = &mut doc.completion {
        let n = popup.items.len();
        let (up, down, accept, close) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::Enter)
                    || i.consume_key(Modifiers::NONE, Key::Tab),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if up {
            popup.selected = (popup.selected + n - 1) % n;
            popup.scroll = true;
        }
        if down {
            popup.selected = (popup.selected + 1) % n;
            popup.scroll = true;
        }
        if accept {
            let i = popup.selected;
            accept_completion(doc, i);
        } else if close {
            doc.completion = None;
        }
    }

    if let Some(sel) = doc.select.take() {
        let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
        let (a, b) = (
            byte_to_char(&doc.text, sel.start),
            byte_to_char(&doc.text, sel.end),
        );
        state
            .cursor
            .set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
        egui::TextEdit::store_state(ui.ctx(), id, state);
    }

    // What happened in the text area this frame: the cursor (char index), whether
    // the text changed, and where the cursor is on screen.
    let mut typed: Option<(Option<usize>, bool, egui::Rect)> = None;
    let margin = egui::Margin {
        left: 12,
        right: 0,
        top: 10,
        bottom: 0,
    };
    // Fill the space, margin included: any bigger and the editor draws over the
    // results pane below it.
    let inside = ui.available_size() - margin.sum();
    let colors = crate::theme::palette(dark);
    egui::Frame::new()
        .fill(colors.bg)
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.set_min_size(inside);
            // Line numbers scroll up and down with the text, but stay put when a long
            // line scrolls sideways.
            egui::ScrollArea::vertical()
                .id_salt(("editor-scroll", doc.id))
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        let lines = doc.text.split('\n').count();
                        let width = lines.to_string().len().max(2);
                        let gutter: String = (1..=lines)
                            .map(|n| format!("{n:>width$} "))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let gutter_color = colors.faint;
                        let gutter_rect = ui
                            .vertical(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(gutter)
                                            .font(font.clone())
                                            .color(gutter_color),
                                    )
                                    .selectable(false)
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                );
                            })
                            .response
                            .rect;
                        ui.add_space(14.0);

                        let Document {
                            text,
                            layout_cache,
                            last_cursor,
                            error_mark,
                            ..
                        } = doc;
                        // A mark that no longer fits the text is dropped.
                        if error_mark.as_ref().is_some_and(|m| {
                            m.range.end > text.len()
                                || !text.is_char_boundary(m.range.start)
                                || !text.is_char_boundary(m.range.end)
                        }) {
                            *error_mark = None;
                        }
                        let note = error_mark.as_ref().map(|m| error_note(m, catalog));
                        let mut error_line_y = None;
                        let mut layouter = |ui: &egui::Ui, buf: &dyn TextBuffer, _wrap: f32| {
                            let text = buf.as_str();
                            let key = {
                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                (text, dark, matches, current, font_size.to_bits()).hash(&mut h);
                                h.finish()
                            };
                            if let Some((k, galley)) = layout_cache.as_ref()
                                && *k == key
                            {
                                return galley.clone();
                            }
                            let job = highlight(text, dialect, matches, current, dark, &font);
                            let galley = ui.fonts_mut(|f| f.layout_job(job));
                            *layout_cache = Some((key, galley.clone()));
                            galley
                        };
                        let width = ui.available_width().max(100.0);
                        let height = (inside.y - 8.0).max(40.0);
                        let request_focus = std::mem::take(&mut doc.request_focus);
                        let scroll_to = doc.scroll_to.take();
                        // The inner (sideways) scroll area swallows vertical scroll requests
                        // too, so the rect to keep in view comes out and is asked for here.
                        let keep_visible = egui::ScrollArea::horizontal()
                            .id_salt(("editor-hscroll", doc.id))
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                let out = egui::TextEdit::multiline(text)
                                    .id(id)
                                    .code_editor()
                                    .font(font.clone())
                                    .frame(egui::Frame::NONE)
                                    .margin(egui::Margin::symmetric(2, 4))
                                    .lock_focus(true)
                                    .desired_width(width)
                                    .min_size(egui::vec2(width, height))
                                    .layouter(&mut layouter)
                                    .show(ui);
                                if request_focus {
                                    out.response.response.request_focus();
                                }
                                let at = |ci: usize| {
                                    out.galley
                                        .pos_from_cursor(CCursor::new(ci))
                                        .translate(out.galley_pos.to_vec2())
                                };
                                if out.response.response.changed() {
                                    *error_mark = None;
                                } else if let (Some(m), Some(note)) = (error_mark.as_ref(), &note) {
                                    let start = at(byte_to_char(text, m.range.start));
                                    error_line_y = Some(start.center().y);
                                    if m.exact {
                                        // Drawn here: egui's own underline runs a
                                        // character past each end.
                                        let stop = at(byte_to_char(text, m.range.end));
                                        let y = start.bottom() - 1.0;
                                        ui.painter().line_segment(
                                            [
                                                egui::pos2(start.left(), y),
                                                egui::pos2(stop.left(), y),
                                            ],
                                            egui::Stroke::new(1.5, colors.bad),
                                        );
                                    }
                                    let line_end = text[m.range.start..]
                                        .find('\n')
                                        .map_or(text.len(), |i| m.range.start + i);
                                    let end = at(byte_to_char(text, line_end));
                                    paint_note(
                                        ui,
                                        note,
                                        end.right() + 18.0,
                                        start.center().y,
                                        &colors,
                                    );
                                }
                                if let Some(b) = scroll_to {
                                    let rect = at(byte_to_char(text, b)).expand(24.0);
                                    ui.scroll_to_rect(rect, Some(egui::Align::Center));
                                    return Some((rect, Some(egui::Align::Center)));
                                }
                                let cursor = out.cursor_range.map(|r| r.primary.index.0);
                                let moved = cursor != *last_cursor;
                                *last_cursor = cursor;
                                if out.response.response.has_focus() {
                                    let anchor = at(cursor.unwrap_or(0));
                                    typed = Some((cursor, out.response.response.changed(), anchor));
                                }
                                match cursor {
                                    Some(ci) if moved || out.response.response.changed() => {
                                        let rect = at(ci).expand2(egui::vec2(8.0, 4.0));
                                        ui.scroll_to_rect(rect, None);
                                        Some((rect, None))
                                    }
                                    _ => None,
                                }
                            })
                            .inner;
                        if let Some((rect, align)) = keep_visible {
                            ui.scroll_to_rect(rect, align);
                        }
                        if let Some(y) = error_line_y {
                            let at = egui::pos2(gutter_rect.left() - 5.0, y);
                            ui.painter().circle_filled(at, 3.0, colors.bad);
                        }
                    });
                });
        });

    update_completion(ui.ctx(), doc, dialect, catalog, typed);
    completion_popup(ui.ctx(), doc);
}

/// The suggestions list under the cursor.
pub struct CompletionPopup {
    /// The text the chosen suggestion replaces (bytes).
    pub range: Range<usize>,
    pub items: Vec<Completion>,
    pub selected: usize,
    /// Where it's shown: just under the cursor.
    anchor: egui::Pos2,
    /// The cursor when it opened (char index); moving away closes it.
    cursor: usize,
    scroll: bool,
}

/// Open, refresh or close the suggestions after this frame's typing.
fn update_completion(
    ctx: &egui::Context,
    doc: &mut Document,
    dialect: Dialect,
    catalog: &Catalog,
    typed: Option<(Option<usize>, bool, egui::Rect)>,
) {
    let force = std::mem::take(&mut doc.force_completion);
    let Some((Some(ci), changed, rect)) = typed else {
        // Clicking a suggestion takes focus from the text: keep the list for the click.
        let over_list = ctx.pointer_latest_pos().is_some_and(|pos| {
            ctx.layer_id_at(pos)
                .is_some_and(|l| l.id == egui::Id::new(("completion", doc.id)))
        });
        if !force && !over_list {
            doc.completion = None;
        }
        return;
    };
    let cursor = char_to_byte(&doc.text, ci);
    let before = doc.text[..cursor].chars().next_back();
    let word_char = before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
    let still_here = doc.completion.as_ref().is_some_and(|p| p.cursor == ci);
    if force || (changed && word_char) || (still_here && !changed) {
        if still_here && !changed && !force {
            return; // nothing new
        }
        let (range, items) = complete::complete(&doc.text, dialect, cursor, catalog);
        let typed_something = !range.is_empty() || doc.text[..range.start].ends_with('.');
        if items.is_empty() || !(force || typed_something) {
            doc.completion = None;
            return;
        }
        let keep = doc
            .completion
            .as_ref()
            .map(|p| p.items[p.selected].label.clone());
        let selected = keep
            .and_then(|l| items.iter().position(|i| i.label == l))
            .unwrap_or(0);
        doc.completion = Some(CompletionPopup {
            range,
            items,
            selected,
            anchor: rect.left_bottom() + egui::vec2(0.0, 2.0),
            cursor: ci,
            scroll: true,
        });
        ctx.request_repaint();
    } else {
        // Typed something else, or moved the cursor.
        doc.completion = None;
    }
}

fn accept_completion(doc: &mut Document, i: usize) {
    let Some(popup) = doc.completion.take() else {
        return;
    };
    let Some(item) = popup.items.get(i) else {
        return;
    };
    if popup.range.end > doc.text.len() || !doc.text.is_char_boundary(popup.range.start) {
        return;
    }
    doc.text.replace_range(popup.range.clone(), &item.insert);
    let end = popup.range.start + item.insert.len();
    doc.select = Some(end..end);
}

fn completion_popup(ctx: &egui::Context, doc: &mut Document) {
    let Some(popup) = &mut doc.completion else {
        return;
    };
    let mut clicked = None;
    egui::Area::new(egui::Id::new(("completion", doc.id)))
        .order(egui::Order::Foreground)
        .fixed_pos(popup.anchor)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(240.0);
                ui.set_max_width(420.0);
                let row = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
                let height = (popup.items.len() as f32 * row).min(260.0);
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .min_scrolled_height(height)
                    .auto_shrink([true, true])
                    .show(ui, |ui| {
                        for (i, item) in popup.items.iter().enumerate() {
                            let glyph = match item.kind {
                                ItemKind::Column => icon::COLUMNS,
                                ItemKind::Table => icon::TABLE,
                                ItemKind::View => icon::EYE,
                                ItemKind::Alias => icon::AT,
                                ItemKind::Schema => icon::FOLDER_SIMPLE,
                                ItemKind::Keyword => icon::TEXT_AA,
                            };
                            let selected = i == popup.selected;
                            let resp = ui
                                .horizontal(|ui| {
                                    let r = ui.add(egui::Button::selectable(
                                        selected,
                                        format!("{glyph}  {}", item.label),
                                    ));
                                    if !item.detail.is_empty() {
                                        ui.weak(&item.detail);
                                    }
                                    r
                                })
                                .inner;
                            if selected && popup.scroll {
                                resp.scroll_to_me(None);
                            }
                            if resp.clicked() {
                                clicked = Some(i);
                            }
                        }
                    });
            });
        });
    popup.scroll = false;
    if let Some(i) = clicked {
        accept_completion(doc, i);
        doc.request_focus = true;
    }
}

/// The layout for highlighted SQL: token colours, plus backgrounds for find matches.
/// The error's message in a box beside its line.
fn paint_note(ui: &egui::Ui, note: &str, x: f32, y: f32, colors: &crate::theme::Palette) {
    let painter = ui.painter();
    let galley = painter.layout_no_wrap(note.to_owned(), FontId::proportional(12.0), colors.text);
    let pad = egui::vec2(8.0, 3.0);
    let rect = egui::Rect::from_min_size(
        egui::pos2(x, y - galley.size().y / 2.0 - pad.y),
        galley.size() + pad * 2.0,
    );
    painter.rect(
        rect,
        4.0,
        colors.panel,
        egui::Stroke::new(1.0, colors.bad),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + pad, galley, colors.text);
}

fn highlight(
    text: &str,
    dialect: Dialect,
    matches: &[Range<usize>],
    current: Option<usize>,
    dark: bool,
    font: &FontId,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    // Matches are found on the text before this frame's edit: ignore any that no
    // longer fit it.
    let valid = matches.iter().all(|m| {
        m.end <= text.len() && text.is_char_boundary(m.start) && text.is_char_boundary(m.end)
    });
    let matches: &[Range<usize>] = if valid { matches } else { &[] };
    let mut mi = 0;
    for t in sql::tokenize(text, dialect) {
        let color = theme::token_color(t.kind, dark);
        let mut s = t.range.start;
        while s < t.range.end {
            while mi < matches.len() && matches[mi].end <= s {
                mi += 1;
            }
            let (e, bg) = match matches.get(mi) {
                Some(m) if m.start <= s => (
                    m.end.min(t.range.end),
                    theme::match_bg(current == Some(mi), dark),
                ),
                Some(m) => (m.start.min(t.range.end), egui::Color32::TRANSPARENT),
                None => (t.range.end, egui::Color32::TRANSPARENT),
            };
            job.append(
                &text[s..e],
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color,
                    background: bg,
                    ..TextFormat::default()
                },
            );
            s = e;
        }
    }
    if text.is_empty() {
        job.append(
            "",
            0.0,
            TextFormat {
                font_id: font.clone(),
                ..TextFormat::default()
            },
        );
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found<'a>(text: &'a str, q: &str, case: bool) -> Vec<&'a str> {
        find_all(text, q, case)
            .into_iter()
            .map(|r| &text[r])
            .collect()
    }

    #[test]
    fn finding() {
        assert_eq!(
            found("Select select SELECT", "select", false),
            ["Select", "select", "SELECT"]
        );
        assert_eq!(found("Select select SELECT", "select", true), ["select"]);
        assert_eq!(found("aaaa", "aa", true), ["aa", "aa"]);
        assert_eq!(found("café CAFÉ", "café", false), ["café", "CAFÉ"]);
        assert_eq!(found("ünï", "x", false), Vec::<&str>::new());
        assert!(found("anything", "", false).is_empty());
    }

    #[test]
    fn char_byte_conversion() {
        let t = "aé😀b";
        assert_eq!(char_to_byte(t, 2), 3);
        assert_eq!(char_to_byte(t, 99), t.len());
        assert_eq!(byte_to_char(t, 7), 3);
    }

    #[test]
    fn error_notes() {
        assert_eq!(
            short_message(
                "relation \"order\" does not exist (42P01)\nmore",
                Some("42P01")
            ),
            "relation \"order\" does not exist"
        );
        assert_eq!(short_message("no such table: x", None), "no such table: x");
        let catalog = Catalog {
            tables: vec![datadrop_core::CatalogTable {
                schema: "public".into(),
                name: "orders".into(),
                view: false,
                columns: vec!["total".into(), "placed".into()],
            }],
            ..Catalog::default()
        };
        let mark = |message: &str| ErrorMark {
            range: 0..1,
            exact: true,
            message: short_message(message, None),
            missing: diagnose::missing(message),
        };
        assert_eq!(
            error_note(&mark("relation \"order\" does not exist"), &catalog),
            "relation \"order\" does not exist — did you mean \"orders\"?"
        );
        assert_eq!(
            error_note(&mark("no such column: o.totl"), &catalog),
            "no such column: o.totl — did you mean \"total\"?"
        );
        assert_eq!(error_note(&mark("syntax error"), &catalog), "syntax error");
    }

    #[test]
    fn highlight_covers_all_text() {
        let text = "select 'x' from t -- c";
        let job = highlight(
            text,
            Dialect::Postgres,
            std::slice::from_ref(&(7..10)),
            Some(0),
            true,
            &FontId::monospace(12.0),
        );
        assert_eq!(job.text, text);
        // Stale matches are ignored rather than panicking.
        let job = highlight(
            "é",
            Dialect::Postgres,
            std::slice::from_ref(&(1..2)),
            None,
            true,
            &FontId::monospace(12.0),
        );
        assert_eq!(job.text, "é");
    }
}
