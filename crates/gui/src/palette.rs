//! The command palette (⌘K / Ctrl+K): search tables and views, commands and
//! recent files as you type, and pick one with the keyboard.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use datadrop_core::Catalog;
use egui::text::{LayoutJob, TextFormat};
use egui::{FontId, Key, KeyboardShortcut, Modifiers, RichText, Stroke};
use egui_phosphor::regular as icon;

use crate::app;
use crate::kit;
use crate::native_menu::MenuCommand;
use crate::settings::Theme;
use crate::theme;

/// How many of each kind are listed.
const TABLES_SHOWN: usize = 8;
const COMMANDS_SHOWN: usize = 8;
const FILES_SHOWN: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Table {
        profile: String,
        schema: String,
        name: String,
        view: bool,
    },
    Command(MenuCommand),
    File(PathBuf),
}

/// What the palette was closed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteDone {
    Cancel,
    /// With ⌘Enter / Ctrl+Enter: in a new tab.
    Pick {
        item: Item,
        new_tab: bool,
    },
}

#[derive(Default)]
pub struct Palette {
    pub query: String,
    selected: usize,
    /// Tab: commands only.
    pub commands_only: bool,
    focused: bool,
}

/// Everything the palette lists, before filtering.
pub struct Sources<'a> {
    /// Loaded catalogs, by connection.
    pub catalogs: &'a [(String, Arc<Catalog>)],
    pub files: &'a [PathBuf],
    /// The tab has a connection (the Schema commands need one).
    pub has_schema: bool,
}

/// A command's name, its menu, and the shortcut that runs it.
pub fn describe(cmd: MenuCommand) -> (&'static str, &'static str, Option<KeyboardShortcut>) {
    use MenuCommand::*;
    match cmd {
        NewTab => ("New tab", "File", Some(app::NEW)),
        Open => ("Open…", "File", Some(app::OPEN)),
        Save => ("Save", "File", Some(app::SAVE)),
        SaveAs => ("Save as…", "File", Some(app::SAVE_AS)),
        CloseTab => ("Close tab", "File", Some(app::CLOSE)),
        Quit => ("Quit", "File", None),
        Find => ("Find", "Edit", Some(app::FIND)),
        Replace => ("Replace", "Edit", Some(app::REPLACE)),
        FormatSql => ("Format SQL", "Edit", Some(app::FORMAT)),
        Run => ("Run statement", "Query", Some(app::RUN)),
        RunAll => ("Run all", "Query", Some(app::RUN_ALL)),
        Explain => ("Explain", "Query", Some(app::EXPLAIN)),
        Analyze => ("Explain analyze", "Query", Some(app::ANALYZE)),
        Stop => ("Stop", "Query", None),
        NewTable => ("New table…", "Schema", None),
        Diagram => ("Diagram", "Schema", None),
        Compare => ("Compare schemas…", "Schema", None),
        ShowDdl => ("Show DDL", "Schema", None),
        AddConnection => ("Add a connection…", "Connections", None),
        OpenDatabaseFile => ("Open a database file…", "Connections", None),
        Refresh => ("Refresh connections", "Connections", None),
        Theme(crate::settings::Theme::System) => ("Theme: system", "View", None),
        Theme(crate::settings::Theme::Light) => ("Theme: light", "View", None),
        Theme(crate::settings::Theme::Dark) => ("Theme: dark", "View", None),
        LargerText => ("Larger editor text", "View", None),
        SmallerText => ("Smaller editor text", "View", None),
    }
}

/// Every command the palette offers.
pub const COMMANDS: &[MenuCommand] = &[
    MenuCommand::Run,
    MenuCommand::RunAll,
    MenuCommand::Explain,
    MenuCommand::Analyze,
    MenuCommand::Stop,
    MenuCommand::FormatSql,
    MenuCommand::Find,
    MenuCommand::Replace,
    MenuCommand::NewTab,
    MenuCommand::Open,
    MenuCommand::Save,
    MenuCommand::SaveAs,
    MenuCommand::CloseTab,
    MenuCommand::NewTable,
    MenuCommand::Diagram,
    MenuCommand::Compare,
    MenuCommand::ShowDdl,
    MenuCommand::AddConnection,
    MenuCommand::OpenDatabaseFile,
    MenuCommand::Refresh,
    MenuCommand::Theme(Theme::System),
    MenuCommand::Theme(Theme::Light),
    MenuCommand::Theme(Theme::Dark),
    MenuCommand::LargerText,
    MenuCommand::SmallerText,
    MenuCommand::Quit,
];

/// A fuzzy match of `query` in `text`: its score (higher is better) and the
/// matched characters' positions. The query's characters must appear in order;
/// runs of them, word starts and an early start score more. Case is ignored.
pub fn fuzzy(query: &str, text: &str) -> Option<(i32, Vec<usize>)> {
    let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Some((0, vec![]));
    }
    let t: Vec<char> = text.chars().collect();
    let lower: Vec<char> = t
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    // Greedy from each start, keeping the best.
    let mut best: Option<(i32, Vec<usize>)> = None;
    for start in 0..lower.len() {
        if lower[start] != q[0] {
            continue;
        }
        let mut hits = vec![start];
        let mut at = start + 1;
        for &c in &q[1..] {
            match lower[at..].iter().position(|&x| x == c) {
                Some(k) => {
                    hits.push(at + k);
                    at += k + 1;
                }
                None => break,
            }
        }
        if hits.len() < q.len() {
            break;
        }
        let mut score = 100 - start as i32;
        for (n, &h) in hits.iter().enumerate() {
            if n > 0 && hits[n - 1] + 1 == h {
                score += 15;
            }
            let word_start = h == 0 || matches!(t[h - 1], ' ' | '_' | '.' | '-' | '/');
            if word_start {
                score += 10;
            }
        }
        score -= (t.len() as i32 - q.len() as i32) / 4;
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, hits));
        }
    }
    best
}

/// One row of the list, with what matched.
struct Row {
    item: Item,
    label: String,
    hits: Vec<usize>,
    detail: String,
    keys: Option<KeyboardShortcut>,
}

impl Palette {
    pub fn new() -> Self {
        Self::default()
    }

    /// The rows for the query, in their groups' order: tables, commands, files.
    fn rows(&self, src: &Sources) -> Vec<(&'static str, Vec<Row>)> {
        let q = self.query.trim();
        let mut groups: Vec<(&'static str, Vec<Row>)> = vec![];
        if !self.commands_only && !q.is_empty() {
            let mut tables: Vec<(i32, Row)> = vec![];
            for (profile, cat) in src.catalogs {
                for t in &cat.tables {
                    if let Some((score, hits)) = fuzzy(q, &t.name) {
                        tables.push((
                            score,
                            Row {
                                item: Item::Table {
                                    profile: profile.clone(),
                                    schema: t.schema.clone(),
                                    name: t.name.clone(),
                                    view: t.view,
                                },
                                label: t.name.clone(),
                                hits,
                                detail: format!(
                                    "{profile} · {}{}",
                                    t.schema,
                                    if t.view { " · view" } else { "" }
                                ),
                                keys: None,
                            },
                        ));
                    }
                }
            }
            tables.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.label.cmp(&b.1.label)));
            groups.push((
                "Tables",
                tables
                    .into_iter()
                    .take(TABLES_SHOWN)
                    .map(|(_, r)| r)
                    .collect(),
            ));
        }
        let mut commands: Vec<(i32, Row)> = COMMANDS
            .iter()
            .filter(|c| {
                src.has_schema
                    || !matches!(
                        c,
                        MenuCommand::NewTable
                            | MenuCommand::Diagram
                            | MenuCommand::Compare
                            | MenuCommand::ShowDdl
                    )
            })
            .filter_map(|&c| {
                let (label, menu, keys) = describe(c);
                let (score, hits) = fuzzy(q, label)?;
                Some((
                    score,
                    Row {
                        item: Item::Command(c),
                        label: label.to_owned(),
                        hits,
                        detail: menu.to_owned(),
                        keys,
                    },
                ))
            })
            .collect();
        // Without a query, in the list's own order.
        if !q.is_empty() {
            commands.sort_by_key(|c| std::cmp::Reverse(c.0));
        }
        let shown = if self.commands_only {
            COMMANDS.len()
        } else {
            COMMANDS_SHOWN
        };
        groups.push((
            "Commands",
            commands.into_iter().take(shown).map(|(_, r)| r).collect(),
        ));
        if !self.commands_only {
            let mut files: Vec<(i32, Row)> = src
                .files
                .iter()
                .filter_map(|p| {
                    let name = p.file_name()?.to_string_lossy().into_owned();
                    let (score, hits) = fuzzy(q, &name)?;
                    Some((
                        score,
                        Row {
                            item: Item::File(p.clone()),
                            label: name,
                            hits,
                            detail: folder(p),
                            keys: None,
                        },
                    ))
                })
                .collect();
            if !q.is_empty() {
                files.sort_by_key(|f| std::cmp::Reverse(f.0));
            }
            groups.push((
                "Recent files",
                files
                    .into_iter()
                    .take(FILES_SHOWN)
                    .map(|(_, r)| r)
                    .collect(),
            ));
        }
        groups.retain(|(_, rows)| !rows.is_empty());
        groups
    }

    pub fn ui(&mut self, ctx: &egui::Context, src: &Sources) -> Option<PaletteDone> {
        let mut done = None;
        let groups = self.rows(src);
        let count: usize = groups.iter().map(|(_, r)| r.len()).sum();
        self.selected = self.selected.min(count.saturating_sub(1));

        // Keys, before the text field sees them.
        let (up, down, enter, new_tab, tab, escape) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::COMMAND, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Tab),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if up && count > 0 {
            self.selected = (self.selected + count - 1) % count;
        }
        if down && count > 0 {
            self.selected = (self.selected + 1) % count;
        }
        if tab {
            self.commands_only = !self.commands_only;
            self.selected = 0;
        }
        if escape {
            return Some(PaletteDone::Cancel);
        }
        if enter || new_tab {
            let picked = groups.iter().flat_map(|(_, r)| r).nth(self.selected);
            if let Some(r) = picked {
                return Some(PaletteDone::Pick {
                    item: r.item.clone(),
                    new_tab,
                });
            }
        }

        let p = theme::palette(ctx.global_style().visuals.dark_mode);
        let area = egui::Modal::default_area(egui::Id::new("palette"))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 72.0));
        let frame = kit::modal_frame(ctx).inner_margin(egui::Margin::same(0));
        let modal = egui::Modal::new(egui::Id::new("palette"))
            .area(area)
            .frame(frame)
            .backdrop_color(kit::backdrop(ctx))
            .show(ctx, |ui| {
                ui.set_width(640.0_f32.min(ctx.content_rect().width() - 40.0));
                ui.spacing_mut().item_spacing.y = 0.0;
                // The search field.
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(icon::MAGNIFYING_GLASS)
                                    .size(16.0)
                                    .color(p.muted),
                            );
                            let hint = if self.commands_only {
                                "Commands…"
                            } else {
                                "Search tables, commands and files…"
                            };
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.query)
                                    .id(egui::Id::new("palette-query"))
                                    .hint_text(hint)
                                    .frame(egui::Frame::NONE)
                                    .font(FontId::proportional(16.0))
                                    .desired_width(ui.available_width() - 50.0),
                            );
                            if !self.focused {
                                resp.request_focus();
                                self.focused = true;
                            }
                            if resp.changed() {
                                self.selected = 0;
                            }
                            kit::pill(ui, "esc", p.muted);
                        });
                    });
                ui.add(egui::Separator::default().spacing(0.0));
                egui::ScrollArea::vertical()
                    .max_height(420.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add_space(6.0);
                        if groups.is_empty() {
                            ui.add_space(10.0);
                            ui.vertical_centered(|ui| {
                                ui.label(RichText::new("Nothing matches").color(p.muted));
                            });
                            ui.add_space(10.0);
                        }
                        let mut n = 0;
                        for (title, rows) in &groups {
                            egui::Frame::new()
                                .inner_margin(egui::Margin {
                                    left: 18,
                                    right: 18,
                                    top: 8,
                                    bottom: 4,
                                })
                                .show(ui, |ui| kit::caps(ui, title));
                            for r in rows {
                                let on = n == self.selected;
                                if row_ui(ui, r, on, &p).clicked() {
                                    done = Some(PaletteDone::Pick {
                                        item: r.item.clone(),
                                        new_tab: ui.input(|i| i.modifiers.command),
                                    });
                                }
                                n += 1;
                            }
                        }
                        ui.add_space(6.0);
                    });
                ui.add(egui::Separator::default().spacing(0.0));
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 16.0;
                            let new_tab = ctx.format_shortcut(&egui::KeyboardShortcut::new(
                                Modifiers::COMMAND,
                                Key::Enter,
                            ));
                            for hint in [
                                "↑↓ move".to_owned(),
                                "↵ open".to_owned(),
                                format!("{new_tab} open in a new tab"),
                                if self.commands_only {
                                    "⇥ everything".to_owned()
                                } else {
                                    "⇥ commands only".to_owned()
                                },
                            ] {
                                ui.label(RichText::new(hint).size(11.5).color(p.faint));
                            }
                        });
                    });
            });
        if modal.should_close() && done.is_none() {
            done = Some(PaletteDone::Cancel);
        }
        done
    }
}

/// A row: the icon, the name with its matched characters underlined, what it is,
/// and its shortcut.
fn row_ui(ui: &mut egui::Ui, r: &Row, on: bool, p: &theme::Palette) -> egui::Response {
    let (glyph, color) = match &r.item {
        Item::Table { view: true, .. } => (icon::EYE, p.accent),
        Item::Table { .. } => (icon::TABLE, p.accent),
        Item::Command(_) => (icon::CARET_RIGHT, p.muted),
        Item::File(_) => (icon::FILE_SQL, p.muted),
    };
    let height = 32.0;
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    let inner = rect.shrink2(egui::vec2(8.0, 1.0));
    if on || resp.hovered() {
        ui.painter().rect_filled(
            inner,
            6.0,
            if on {
                theme::alpha(p.accent, 0x2A)
            } else {
                p.hover
            },
        );
    }
    let mut x = inner.left() + 12.0;
    let cy = inner.center().y;
    let painter = ui.painter();
    let g = painter.layout_no_wrap(glyph.to_owned(), FontId::proportional(14.0), color);
    painter.galley(egui::pos2(x, cy - g.size().y / 2.0), g, color);
    x += 26.0;

    // The name, matched characters underlined.
    let mut job = LayoutJob::default();
    for (i, ch) in r.label.chars().enumerate() {
        let hit = r.hits.contains(&i);
        job.append(
            &ch.to_string(),
            0.0,
            TextFormat {
                font_id: FontId::proportional(14.0),
                color: p.text,
                underline: if hit {
                    Stroke::new(1.5, p.accent)
                } else {
                    Stroke::NONE
                },
                ..Default::default()
            },
        );
    }
    let name = painter.layout_job(job);
    let name_w = name.size().x;
    painter.galley(egui::pos2(x, cy - name.size().y / 2.0), name, p.text);
    x += name_w + 14.0;
    let detail = painter.layout_no_wrap(r.detail.clone(), FontId::proportional(12.5), p.faint);
    painter.galley(egui::pos2(x, cy - detail.size().y / 2.0), detail, p.faint);

    let right = match (&r.keys, on, &r.item) {
        (Some(k), _, _) => Some(ui.ctx().format_shortcut(k)),
        (None, true, _) => Some("↵ open".to_owned()),
        _ => None,
    };
    if let Some(text) = right {
        let g = painter.layout_no_wrap(text, FontId::proportional(11.5), p.muted);
        let pos = egui::pos2(inner.right() - 12.0 - g.size().x, cy - g.size().y / 2.0);
        let bg = egui::Rect::from_min_size(pos, g.size()).expand2(egui::vec2(6.0, 3.0));
        painter.rect_filled(bg, 4.0, p.hover);
        painter.galley(pos, g, p.muted);
    }
    resp
}

/// The file's folder, with the home folder as `~`.
fn folder(path: &Path) -> String {
    let dir = path.parent().unwrap_or(path);
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(rest) = dir.strip_prefix(&home)
    {
        return Path::new("~").join(rest).display().to_string();
    }
    dir.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matching() {
        assert_eq!(fuzzy("ord", "orders").map(|m| m.1), Some(vec![0, 1, 2]));
        assert_eq!(fuzzy("oi", "order_items").map(|m| m.1), Some(vec![0, 6]));
        assert!(fuzzy("xyz", "orders").is_none());
        // A run, and a word start, beat scattered letters.
        let a = fuzzy("fmt", "Format SQL").unwrap().0;
        let run = fuzzy("form", "Format SQL").unwrap().0;
        assert!(run > a);
        let start = fuzzy("sql", "Format SQL").unwrap().0;
        let middle = fuzzy("sql", "mysqlx").unwrap().0;
        assert!(start > middle);
        // Case doesn't matter.
        assert!(fuzzy("EXP", "Explain").is_some());
    }

    #[test]
    fn every_command_is_described() {
        for &c in COMMANDS {
            let (label, menu, _) = describe(c);
            assert!(!label.is_empty() && !menu.is_empty());
        }
    }
}
