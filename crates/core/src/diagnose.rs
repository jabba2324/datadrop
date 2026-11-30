//! Where a failed statement went wrong, from what the database said, and "did you
//! mean …?" for names it doesn't know.
//!
//! Databases report positions differently: PostgreSQL gives a character offset,
//! SQL Server a line, ClickHouse a line and column, DuckDB the line with a caret
//! under it, and MySQL the text from the error onwards and its line. SQLite says
//! only which token it choked on. When there's nothing else, an unknown table or
//! column is found by its name.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::sql::{self, Dialect, TokenKind};

/// What a driver says about where a statement failed, before it's matched up
/// with the statement's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportedAt {
    /// A character offset, from 1 (PostgreSQL).
    Char(usize),
    /// A line, from 1 (SQL Server).
    Line(usize),
}

/// Where in a statement it failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorSpan {
    /// Byte range in the statement: the token at fault, or the whole line when
    /// only the line is known.
    pub range: Range<usize>,
    /// The database pointed at a token (not just a line).
    pub exact: bool,
}

/// Find where `sql` went wrong from the database's `message` and anything it
/// `reported` about the position.
pub fn locate(
    sql: &str,
    message: &str,
    reported: Option<ReportedAt>,
    dialect: Dialect,
) -> Option<ErrorSpan> {
    let point = match reported {
        Some(ReportedAt::Char(c)) if c > 0 => {
            Some(char_offset(sql, c - 1).filter(|&b| b <= sql.len())?)
        }
        Some(ReportedAt::Line(l)) if l > 0 => {
            // A line alone. SQL Server gives the line its statement starts on,
            // so the name it complains about is looked for from there to the
            // end; failing that, the whole line is marked.
            let line = line_range(sql, l)?;
            if let Some(span) = missing(message)
                .and_then(|m| find_name(&sql[line.start..], &m.name, dialect))
                .map(|r| r.start + line.start..r.end + line.start)
            {
                return Some(ErrorSpan {
                    range: span,
                    exact: true,
                });
            }
            return Some(ErrorSpan {
                range: trim_range(sql, line),
                exact: false,
            });
        }
        _ => None,
    };
    let point = point
        .or_else(|| line_col(sql, message))
        .or_else(|| clickhouse_position(sql, message))
        .or_else(|| duckdb_caret(sql, message))
        .or_else(|| mysql_near(sql, message));
    if let Some(at) = point {
        return Some(ErrorSpan {
            range: token_at(sql, at, dialect),
            exact: true,
        });
    }
    // Only a name: SQLite's `near "x"`, or a table or column it doesn't know.
    let name = sqlite_near(message).or_else(|| missing(message).map(|m| m.name))?;
    find_name(sql, &name, dialect).map(|range| ErrorSpan { range, exact: true })
}

/// A table or column the database says doesn't exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    pub kind: MissingKind,
    /// As the database quotes it: maybe `schema.table` or `alias.column`.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingKind {
    Table,
    Column,
}

/// The unknown table or column an error message is about.
pub fn missing(message: &str) -> Option<Missing> {
    use MissingKind::*;
    // (prefix, suffix, kind): the name is between them, quotes trimmed.
    const PATTERNS: &[(&str, &str, MissingKind)] = &[
        // PostgreSQL
        ("relation \"", "\" does not exist", Table),
        ("column \"", "\" does not exist", Column),
        ("column ", " does not exist", Column),
        // MySQL
        ("Table '", "' doesn't exist", Table),
        ("Unknown column '", "' in", Column),
        // SQLite
        ("no such table: ", "", Table),
        ("no such column: ", "", Column),
        // SQL Server
        ("Invalid object name '", "'", Table),
        ("Invalid column name '", "'", Column),
        // ClickHouse
        ("Unknown table expression identifier '", "'", Table),
        ("Unknown expression identifier `", "`", Column),
        ("Unknown expression or function identifier `", "`", Column),
        ("Missing columns: '", "'", Column),
        // DuckDB
        ("Table with name ", " does not exist", Table),
        ("Referenced column \"", "\" not found", Column),
        ("Referenced column ", " not found", Column),
    ];
    for &(prefix, suffix, kind) in PATTERNS {
        let Some(start) = message.find(prefix).map(|i| i + prefix.len()) else {
            continue;
        };
        let rest = &message[start..];
        let end = if suffix.is_empty() {
            rest.find([' ', '\n', '(']).unwrap_or(rest.len())
        } else {
            match rest.find(suffix) {
                Some(e) => e,
                None => continue,
            }
        };
        let name = rest[..end].trim().trim_matches(['"', '\'', '`']);
        if name.is_empty() || name.contains(' ') {
            continue;
        }
        let name = match kind {
            // MySQL names the database too: `shop.order`.
            Table if prefix == "Table '" => name.rsplit('.').next().unwrap_or(name),
            _ => name,
        };
        return Some(Missing {
            kind,
            name: name.to_owned(),
        });
    }
    None
}

/// The name in `candidates` closest to `name` (ignoring case), if any is close
/// enough to be a likely typo. `None` when `name` is already one of them.
pub fn did_you_mean<'a>(
    name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let wanted = name.to_lowercase();
    let max = (wanted.chars().count() / 3).clamp(1, 3);
    let mut best: Option<(usize, &str)> = None;
    for c in candidates {
        let d = distance(&wanted, &c.to_lowercase());
        if d == 0 {
            return None;
        }
        if d <= max && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, c));
        }
    }
    best.map(|(_, c)| c)
}

/// Levenshtein distance, by characters.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, &cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The byte offset of character `n` (from 0); the end for one past the last.
fn char_offset(text: &str, n: usize) -> Option<usize> {
    text.char_indices()
        .map(|(b, _)| b)
        .chain(std::iter::once(text.len()))
        .nth(n)
}

/// Line `n` (from 1) as a byte range, without its newline.
fn line_range(text: &str, n: usize) -> Option<Range<usize>> {
    let mut start = 0;
    for (i, line) in text.split('\n').enumerate() {
        let end = start + line.len();
        if i + 1 == n {
            return Some(start..end.min(start + line.trim_end_matches('\r').len()));
        }
        start = end + 1;
    }
    None
}

fn trim_range(text: &str, r: Range<usize>) -> Range<usize> {
    let s = &text[r.clone()];
    let lead = s.len() - s.trim_start().len();
    r.start + lead..r.start + s.trim_end().len().max(lead)
}

/// The token starting at (or containing) byte `at`, or an empty range at the end.
fn token_at(sql: &str, at: usize, dialect: Dialect) -> Range<usize> {
    let tokens = sql::tokenize(sql, dialect);
    let found = tokens
        .iter()
        .find(|t| t.range.contains(&at) && t.kind != TokenKind::Whitespace)
        .or_else(|| {
            // In whitespace (or past the end): the next token, else the last one.
            tokens
                .iter()
                .find(|t| t.range.start >= at && !is_blank(t.kind))
                .or_else(|| tokens.iter().rev().find(|t| !is_blank(t.kind)))
        });
    let Some(t) = found else {
        return sql.len()..sql.len();
    };
    // A qualified name (`schema.table`, `t.column`) is marked whole: PostgreSQL
    // points at its start.
    let mut range = t.range.clone();
    if is_name(t.kind) {
        let after = range.end;
        let mut rest = tokens.iter().skip_while(|x| x.range.start < after);
        while let (Some(dot), Some(next)) = (rest.next(), rest.next()) {
            if dot.kind == TokenKind::Punctuation
                && &sql[dot.range.clone()] == "."
                && is_name(next.kind)
            {
                range.end = next.range.end;
            } else {
                break;
            }
        }
    }
    range
}

fn is_name(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Identifier | TokenKind::QuotedIdentifier)
}

fn is_blank(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Whitespace | TokenKind::Comment)
}

/// The one place `name` appears as an identifier (its last part, for `a.b`).
/// `None` if it's nowhere or in several places.
fn find_name(sql: &str, name: &str, dialect: Dialect) -> Option<Range<usize>> {
    let last = name.rsplit('.').next().unwrap_or(name);
    let mut hits = sql::tokenize(sql, dialect).into_iter().filter(|t| {
        matches!(
            t.kind,
            TokenKind::Identifier | TokenKind::QuotedIdentifier | TokenKind::Keyword
        ) && unquote(&sql[t.range.clone()]).eq_ignore_ascii_case(last)
    });
    let first = hits.next()?;
    hits.next().is_none().then_some(first.range)
}

fn unquote(s: &str) -> &str {
    s.trim_matches(['"', '`', '[', ']'])
}

/// ClickHouse: `(line 3, col 7)`.
fn line_col(sql: &str, message: &str) -> Option<usize> {
    let rest = &message[message.find("(line ")? + 6..];
    let (line, rest) = rest.split_once(", col ")?;
    let col = rest.split(')').next()?;
    let line = line_range(sql, line.trim().parse().ok()?)?;
    let col: usize = col.trim().parse().ok()?;
    let off = char_offset(&sql[line.clone()], col.checked_sub(1)?)?;
    Some(line.start + off)
}

/// ClickHouse, on one line: `failed at position 7 (FORM)`, a character from 1.
fn clickhouse_position(sql: &str, message: &str) -> Option<usize> {
    let rest = &message[message.find("failed at position ")? + 19..];
    let n: usize = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    char_offset(sql, n.checked_sub(1)?)
}

/// DuckDB: `LINE 2: FROM order o` with a `^` under the fault on the next line.
/// Long lines are cut, with `...` at the start.
fn duckdb_caret(sql: &str, message: &str) -> Option<usize> {
    let mut lines = message.lines();
    while let Some(l) = lines.next() {
        let Some(rest) = l.strip_prefix("LINE ") else {
            continue;
        };
        let (n, shown) = rest.split_once(": ")?;
        let prefix = l.len() - shown.len();
        let caret = lines.next()?.find('^')?.checked_sub(prefix)?;
        let (shown, caret) = match shown.strip_prefix("...") {
            Some(s) => (s, caret.checked_sub(3)?),
            None => (shown, caret),
        };
        let shown = shown.strip_suffix("...").unwrap_or(shown);
        let line = line_range(sql, n.parse().ok()?)?;
        let within = sql[line.clone()].find(shown)?;
        return Some(line.start + within + caret.min(shown.len()));
    }
    None
}

/// MySQL: `... near 'order o JOIN ...' at line 6`. The quoted text is the
/// statement from the fault onwards (cut short).
fn mysql_near(sql: &str, message: &str) -> Option<usize> {
    let start = message.find("near '")? + 6;
    let end = message.rfind("' at line ")?;
    let near = message.get(start..end)?;
    let line: usize = message[end + 10..]
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    let line = line_range(sql, line)?;
    let first = near.lines().next().unwrap_or("");
    if first.is_empty() {
        // Nothing after the fault: it's at the end.
        return Some(sql.trim_end().trim_end_matches(';').trim_end().len());
    }
    let from = &sql[line.start..];
    from.find(first).map(|i| line.start + i)
}

/// SQLite: `near "FORM": syntax error`.
fn sqlite_near(message: &str) -> Option<String> {
    let start = message.find("near \"")? + 6;
    let end = message[start..].find('"')? + start;
    let s = &message[start..end];
    (!s.is_empty()).then(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(sql: &str, span: Option<ErrorSpan>) -> Option<(&str, bool)> {
        span.map(|s| (&sql[s.range], s.exact))
    }

    const SQL: &str = "SELECT o.id,\n       o.total\nFROM order o\nWHERE o.status = 'paid'";

    #[test]
    fn postgres_char_offset() {
        let m = r#"relation "order" does not exist (42P01)"#;
        let s = locate(SQL, m, Some(ReportedAt::Char(34)), Dialect::Postgres);
        assert_eq!(at(SQL, s), Some(("order", true)));
    }

    #[test]
    fn a_qualified_name_is_marked_whole() {
        let sql = "select *\nfrom shop.\"Order\" o";
        let m = "relation \"shop.Order\" does not exist (42P01)";
        let s = locate(sql, m, Some(ReportedAt::Char(15)), Dialect::Postgres);
        assert_eq!(at(sql, s), Some(("shop.\"Order\"", true)));
    }

    #[test]
    fn postgres_offset_counts_characters() {
        let sql = "select 'é', nope";
        let s = locate(sql, "", Some(ReportedAt::Char(13)), Dialect::Postgres);
        assert_eq!(at(sql, s), Some(("nope", true)));
    }

    #[test]
    fn sql_server_line_finds_the_name_on_it() {
        let m = "Invalid object name 'order'. (208)";
        let s = locate(SQL, m, Some(ReportedAt::Line(3)), Dialect::SqlServer);
        assert_eq!(at(SQL, s), Some(("order", true)));
        // The line the statement starts on, with the name further down.
        let s = locate(SQL, m, Some(ReportedAt::Line(1)), Dialect::SqlServer);
        assert_eq!(at(SQL, s), Some(("order", true)));
        let s = locate(
            SQL,
            "Incorrect syntax",
            Some(ReportedAt::Line(2)),
            Dialect::SqlServer,
        );
        assert_eq!(at(SQL, s), Some(("o.total", false)));
    }

    #[test]
    fn clickhouse_line_and_column() {
        let m = "Syntax error: failed at position 33 (order) (line 3, col 6): order o";
        assert_eq!(
            at(SQL, locate(SQL, m, None, Dialect::ClickHouse)),
            Some(("order", true))
        );
    }

    #[test]
    fn clickhouse_position_alone() {
        let sql = "SELEC 2";
        let m = "Code: 62. Syntax error: failed at position 1 (SELEC): SELEC 2. Maybe you meant: SELECT. (SYNTAX_ERROR)";
        assert_eq!(
            at(sql, locate(sql, m, None, Dialect::ClickHouse)),
            Some(("SELEC", true))
        );
    }

    #[test]
    fn duckdb_caret() {
        let m = "Catalog Error: Table with name order does not exist!\nDid you mean \"orders\"?\n\nLINE 3: FROM order o\n             ^";
        assert_eq!(
            at(SQL, locate(SQL, m, None, Dialect::Postgres)),
            Some(("order", true))
        );
    }

    #[test]
    fn duckdb_caret_on_a_cut_line() {
        let sql = "select aaaaaaaaaa, bbbbbbbbbb, nope from t";
        let m = "Binder Error: Referenced column \"nope\" not found\n\nLINE 1: ...bbbbbbbbbb, nope from t\n                         ^";
        assert_eq!(
            at(sql, locate(sql, m, None, Dialect::Postgres)),
            Some(("nope", true))
        );
    }

    #[test]
    fn mysql_near() {
        let m = "You have an error in your SQL syntax; check the manual that corresponds to your MySQL server version for the right syntax to use near 'order o\nWHERE o.status = 'paid'' at line 3 (1064)";
        assert_eq!(
            at(SQL, locate(SQL, m, None, Dialect::Mysql)),
            Some(("order", true))
        );
        let sql = "select * from";
        // Cut off: the last word is marked.
        let m = "... to use near '' at line 1 (1064)";
        assert_eq!(
            at(sql, locate(sql, m, None, Dialect::Mysql)),
            Some(("from", true))
        );
    }

    #[test]
    fn mysql_unknown_table_by_name() {
        let m = "Table 'shop.order' doesn't exist (1146)";
        assert_eq!(
            at(SQL, locate(SQL, m, None, Dialect::Mysql)),
            Some(("order", true))
        );
    }

    #[test]
    fn sqlite_near_and_no_such_column() {
        let sql = "select id FORM t";
        let m = r#"near "FORM": syntax error"#;
        assert_eq!(
            at(sql, locate(sql, m, None, Dialect::Sqlite)),
            Some(("FORM", true))
        );
        let m = "no such column: o.totl";
        let sql = "select o.totl from orders o";
        assert_eq!(
            at(sql, locate(sql, m, None, Dialect::Sqlite)),
            Some(("totl", true))
        );
    }

    #[test]
    fn a_name_in_several_places_isnt_guessed() {
        let sql = "select x from t join u on t.x = u.x";
        assert_eq!(
            locate(sql, "no such column: x", None, Dialect::Sqlite),
            None
        );
        assert_eq!(
            locate(sql, "permission denied", None, Dialect::Sqlite),
            None
        );
    }

    #[test]
    fn missing_names() {
        let cases = [
            (
                r#"relation "public.order" does not exist (42P01)"#,
                MissingKind::Table,
                "public.order",
            ),
            (
                r#"column "totl" does not exist (42703)"#,
                MissingKind::Column,
                "totl",
            ),
            (
                "column o.totl does not exist (42703)",
                MissingKind::Column,
                "o.totl",
            ),
            (
                "Unknown column 'totl' in 'field list' (1054)",
                MissingKind::Column,
                "totl",
            ),
            ("no such table: order", MissingKind::Table, "order"),
            (
                "Invalid column name 'totl'. (207)",
                MissingKind::Column,
                "totl",
            ),
            (
                "Unknown table expression identifier 'order' in scope SELECT",
                MissingKind::Table,
                "order",
            ),
            (
                "Catalog Error: Table with name order does not exist!",
                MissingKind::Table,
                "order",
            ),
        ];
        for (m, kind, name) in cases {
            assert_eq!(
                missing(m),
                Some(Missing {
                    kind,
                    name: name.into()
                }),
                "{m}"
            );
        }
        assert_eq!(missing("syntax error at or near \"FORM\""), None);
    }

    #[test]
    fn did_you_mean_picks_the_closest() {
        let names = ["orders", "order_items", "customers"];
        assert_eq!(did_you_mean("order", names), Some("orders"));
        assert_eq!(did_you_mean("Custmers", names), Some("customers"));
        assert_eq!(did_you_mean("invoices", names), None);
        assert_eq!(did_you_mean("ORDERS", names), None);
    }
}
