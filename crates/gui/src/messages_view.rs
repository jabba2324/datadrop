//! The Messages view under the editor: the last run's error in full, what the
//! server said besides its results (notices, `PRINT`), and what ran earlier in
//! the tab.

use egui::{FontId, Margin, RichText, Stroke};
use egui_phosphor::regular as icon;

use crate::editor::{Document, LogEntry, LogOutcome, short_message};
use crate::kit;
use crate::theme;

/// What was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessagesAction {
    None,
    JumpToError,
}

/// How many statements a tab remembers.
pub const LOG_LIMIT: usize = 200;

/// The error count shown on the Messages tab.
pub fn error_count(doc: &Document) -> usize {
    doc.output
        .as_ref()
        .is_some_and(|o| o.error.is_some() && !o.cancelled) as usize
}

pub fn messages_ui(ui: &mut egui::Ui, doc: &Document, statements: Option<usize>) -> MessagesAction {
    let p = theme::colors(ui);
    let mut action = MessagesAction::None;
    let mono = FontId::monospace(12.5);
    egui::ScrollArea::vertical()
        .id_salt(("messages", doc.id))
        .auto_shrink(false)
        .show(ui, |ui| {
            let out = doc.output.as_ref();
            if let Some(out) = out
                && let Some(e) = &out.error
            {
                ui.add_space(6.0);
                let color = if out.cancelled { p.warn } else { p.bad };
                egui::Frame::new()
                    .fill(theme::alpha(color, 0x14))
                    .stroke(Stroke::new(1.0, theme::alpha(color, 0x66)))
                    .corner_radius(10)
                    .inner_margin(Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            kit::dot(ui, color);
                            let head = if out.cancelled {
                                "CANCELLED".to_owned()
                            } else {
                                match &e.code {
                                    Some(c) => format!("ERROR {c}"),
                                    None => "ERROR".to_owned(),
                                }
                            };
                            ui.label(
                                RichText::new(head)
                                    .font(FontId::new(13.0, theme::semibold()))
                                    .color(p.text),
                            );
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new(short_message(&e.message, e.code.as_deref()))
                                    .font(FontId::new(13.0, theme::semibold()))
                                    .color(p.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if doc.error_mark.is_some()
                                        && ui
                                            .button("Jump to line")
                                            .on_hover_text("Select the error in the editor")
                                            .clicked()
                                    {
                                        action = MessagesAction::JumpToError;
                                    }
                                    if ui
                                        .add(kit::ghost(ui, format!("{} Copy", icon::COPY)))
                                        .on_hover_text("Copy the message")
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(e.message.clone());
                                    }
                                },
                            );
                        });
                        let mut place = format!("Statement {}", e.index + 1);
                        if let Some(n) = statements {
                            place.push_str(&format!(" of {n}"));
                        }
                        if let Some(m) = &doc.error_mark {
                            let (line, col) = doc.line_col(m.range.start);
                            place.push_str(&format!(", line {line}, column {col}"));
                        }
                        ui.label(RichText::new(place).color(p.muted));
                        // The rest of a long message (DuckDB's hints, say).
                        let more: Vec<&str> = e.message.lines().skip(1).collect();
                        if !more.join("").trim().is_empty() {
                            ui.label(RichText::new(more.join("\n").trim()).color(p.muted));
                        }
                        if let Some((line, carets)) = snippet(doc) {
                            ui.add_space(4.0);
                            egui::Frame::new()
                                .fill(p.bg)
                                .stroke(Stroke::new(1.0, p.border))
                                .corner_radius(6)
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(line).font(mono.clone()).color(p.text));
                                    if let Some(c) = carets {
                                        ui.label(RichText::new(c).font(mono.clone()).color(p.bad));
                                    }
                                });
                        }
                    });
            }

            let said = out.map_or(&[][..], |o| &o.messages[..]);
            if !said.is_empty() {
                ui.add_space(10.0);
                kit::caps(ui, "From the server");
                for m in said {
                    ui.horizontal(|ui| {
                        let color = match m.severity.as_str() {
                            "WARNING" => p.warn,
                            "ERROR" => p.bad,
                            _ => p.muted,
                        };
                        kit::dot(ui, color);
                        ui.label(RichText::new(&m.severity).font(mono.clone()).color(p.muted));
                        ui.label(RichText::new(&m.text).font(mono.clone()).color(p.text));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("statement {}", m.statement + 1))
                                    .color(p.faint),
                            );
                        });
                    });
                }
            }

            ui.add_space(10.0);
            kit::caps(ui, "Earlier in this tab");
            if doc.log.is_empty() {
                ui.label(RichText::new("Nothing has run in this tab yet.").color(p.muted));
            }
            for entry in doc.log.iter().rev() {
                log_row(ui, entry, &mono);
            }
        });
    action
}

fn log_row(ui: &mut egui::Ui, entry: &LogEntry, mono: &FontId) {
    let p = theme::colors(ui);
    ui.horizontal(|ui| {
        let (color, detail) = match &entry.outcome {
            LogOutcome::Rows(n) => (p.ok, format!("{n} row{}", if *n == 1 { "" } else { "s" })),
            LogOutcome::Affected(0) => (p.ok, String::new()),
            LogOutcome::Affected(n) => (
                p.ok,
                format!("{n} row{} affected", if *n == 1 { "" } else { "s" }),
            ),
            LogOutcome::Failed(m) => (p.bad, m.clone()),
            LogOutcome::Cancelled => (p.warn, "cancelled".to_owned()),
        };
        kit::dot(ui, color);
        let width = (ui.available_width() - 220.0).max(80.0);
        ui.add_sized(
            [width, ui.spacing().interact_size.y],
            egui::Label::new(RichText::new(&entry.sql).font(mono.clone()).color(p.text)).truncate(),
        )
        .on_hover_text(&entry.full_sql);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(ms) = entry.elapsed_ms {
                ui.label(RichText::new(format!("{ms} ms")).color(p.faint));
            }
            ui.add(
                egui::Label::new(RichText::new(detail).color(if color == p.bad {
                    p.bad
                } else {
                    p.muted
                }))
                .truncate(),
            );
        });
    });
}

/// The failing line, numbered, and carets under the token at fault.
fn snippet(doc: &Document) -> Option<(String, Option<String>)> {
    let m = doc.error_mark.as_ref()?;
    let (line_no, col) = doc.line_col(m.range.start);
    let start = doc.text[..m.range.start].rfind('\n').map_or(0, |i| i + 1);
    let end = doc.text[m.range.start..]
        .find('\n')
        .map_or(doc.text.len(), |i| m.range.start + i);
    let line = doc.text[start..end].trim_end();
    let prefix = format!("{line_no}  ");
    let carets = m.exact.then(|| {
        let width = doc.text[m.range.clone()].chars().count().max(1);
        format!(
            "{}{}",
            " ".repeat(prefix.chars().count() + col - 1),
            "^".repeat(width)
        )
    });
    Some((format!("{prefix}{line}"), carets))
}
