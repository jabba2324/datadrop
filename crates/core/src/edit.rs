//! Editing results: which results can be edited, and the SQL that saves the edits.
//!
//! Only a plain `SELECT ... FROM one_table` whose rows can be identified by the
//! table's primary key is editable. Edits become `UPDATE`, `INSERT` and `DELETE`
//! statements that are shown before they run, and run in one transaction.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::complete;
use crate::db::Column;
use crate::error::{CoreError, Result};
use crate::sql::{self, Dialect, TokenKind};

/// The table a result came from, if editing it is possible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceTable {
    pub schema: Option<String>,
    pub table: String,
}

/// The single table a statement reads, when it's simple enough to edit its rows:
/// a SELECT from one table, without joins, grouping, DISTINCT or set operations (or,
/// in PartiQL, nested paths).
pub fn source_table(statement: &str, dialect: Dialect) -> Option<SourceTable> {
    if sql::first_keyword(statement, dialect).as_deref() != Some("SELECT") {
        return None;
    }
    let tokens = sql::tokenize(statement, dialect);
    // PartiQL names a nested value by its last step (`m.x` comes back as `x`).
    let nested = dialect == Dialect::PartiQL
        && tokens
            .iter()
            .take_while(|t| !statement[t.range.clone()].eq_ignore_ascii_case("FROM"))
            .any(|t| matches!(&statement[t.range.clone()], "." | "["));
    if nested {
        return None;
    }
    let words: Vec<String> = tokens
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::Keyword | TokenKind::Identifier))
        .map(|t| statement[t.range.clone()].to_ascii_uppercase())
        .collect();
    const NOT_EDITABLE: &[&str] = &[
        "JOIN",
        "GROUP",
        "DISTINCT",
        "UNION",
        "EXCEPT",
        "INTERSECT",
        "HAVING",
        "WINDOW",
        "OVER",
    ];
    if words.iter().any(|w| NOT_EDITABLE.contains(&w.as_str())) {
        return None;
    }
    // Exactly one FROM, at the top level (no subqueries).
    let depth_ok = tokens
        .iter()
        .filter(|t| t.kind == TokenKind::Punctuation && &statement[t.range.clone()] == "(")
        .all(|open| {
            // A bracket is fine unless a SELECT is inside it.
            let rest = &statement[open.range.end..];
            !rest
                .split(')')
                .next()
                .is_some_and(|inner| inner.to_ascii_uppercase().contains("SELECT"))
        });
    if !depth_ok || words.iter().filter(|w| *w == "FROM").count() != 1 {
        return None;
    }
    let refs: Vec<&sql::Token> = tokens.iter().collect();
    let found = complete::table_refs(statement, &refs);
    match found.as_slice() {
        // `"table"."index"`: an index's items are its table's.
        [one] if dialect == Dialect::PartiQL => Some(SourceTable {
            schema: None,
            table: one.schema.clone().unwrap_or_else(|| one.table.clone()),
        }),
        [one] => Some(SourceTable {
            schema: one.schema.clone(),
            table: one.table.clone(),
        }),
        _ => None,
    }
}

/// Changes to a result, by row and column position.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edits {
    /// (row, column) -> new value (`None` is NULL).
    pub cells: BTreeMap<(usize, usize), Option<String>>,
    pub deleted: BTreeSet<usize>,
    /// New rows: column -> value. Columns not set get their default.
    pub inserted: Vec<BTreeMap<usize, Option<String>>>,
}

impl Edits {
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.deleted.is_empty()
            && self.inserted.iter().all(|r| r.is_empty())
    }

    pub fn count(&self) -> usize {
        let rows: BTreeSet<usize> = self
            .cells
            .keys()
            .map(|(r, _)| *r)
            .filter(|r| !self.deleted.contains(r))
            .collect();
        rows.len() + self.deleted.len() + self.inserted.iter().filter(|r| !r.is_empty()).count()
    }
}

/// A value as an SQL literal for the dialect: `'text'` with the needed escapes, or
/// `NULL`. The database converts it to the column's type, as it does for any
/// quoted literal.
pub fn literal(value: Option<&str>, dialect: Dialect) -> String {
    match value {
        None => "NULL".into(),
        // N'...', so text outside the database's code page survives.
        Some(v) if dialect == Dialect::SqlServer => format!("N'{}'", v.replace('\'', "''")),
        Some(v) => {
            let mut s = v.replace('\'', "''");
            if matches!(dialect, Dialect::Mysql | Dialect::ClickHouse) {
                // MySQL and ClickHouse also treat backslashes as escapes in strings.
                s = s.replace('\\', "\\\\");
            }
            format!("'{s}'")
        }
    }
}

/// The statements that save `edits` to `table`, whose primary key is `key`.
/// `columns` and `rows` are the result as shown.
pub fn statements(
    dialect: Dialect,
    table: &SourceTable,
    key: &[String],
    columns: &[String],
    rows: &[Vec<Option<String>>],
    edits: &Edits,
) -> Result<Vec<String>> {
    let q = |name: &str| sql::quote_ident(name, dialect);
    let target = match &table.schema {
        Some(s) => format!("{}.{}", q(s), q(&table.table)),
        None => q(&table.table),
    };
    if key.is_empty() {
        return Err(CoreError::Invalid(format!(
            "{} has no primary key, so its rows can't be told apart to save changes",
            table.table
        )));
    }
    let key_pos: Vec<usize> = key
        .iter()
        .map(|k| {
            columns.iter().position(|c| c == k).ok_or_else(|| {
                CoreError::Invalid(format!(
                    "the result needs the key column {k} to save changes; add it to the SELECT"
                ))
            })
        })
        .collect::<Result<_>>()?;
    let where_key = |row: usize| -> Result<String> {
        let values = rows
            .get(row)
            .ok_or_else(|| CoreError::Invalid(format!("there's no row {}", row + 1)))?;
        let parts: Vec<String> = key
            .iter()
            .zip(&key_pos)
            .map(|(k, &i)| match &values[i] {
                Some(v) => Ok(format!("{} = {}", q(k), literal(Some(v), dialect))),
                None => Err(CoreError::Invalid(format!(
                    "row {} has no value in the key column {k}",
                    row + 1
                ))),
            })
            .collect::<Result<_>>()?;
        Ok(parts.join(" AND "))
    };

    let mut out = vec![];
    // Updates, a statement per row, skipping cells set back to what they were.
    let mut by_row: BTreeMap<usize, Vec<(usize, &Option<String>)>> = BTreeMap::new();
    for ((row, col), value) in &edits.cells {
        if edits.deleted.contains(row) {
            continue;
        }
        if rows.get(*row).and_then(|r| r.get(*col)) == Some(value) {
            continue;
        }
        by_row.entry(*row).or_default().push((*col, value));
    }
    for (row, changes) in by_row {
        let set: Vec<String> = changes
            .iter()
            .map(|(col, v)| format!("{} = {}", q(&columns[*col]), literal(v.as_deref(), dialect)))
            .collect();
        out.push(format!(
            "UPDATE {target} SET {} WHERE {}",
            set.join(", "),
            where_key(row)?
        ));
    }
    for row in &edits.deleted {
        out.push(format!("DELETE FROM {target} WHERE {}", where_key(*row)?));
    }
    for new in &edits.inserted {
        if new.is_empty() {
            continue;
        }
        let names: Vec<String> = new.keys().map(|c| q(&columns[*c])).collect();
        let values: Vec<String> = new
            .values()
            .map(|v| literal(v.as_deref(), dialect))
            .collect();
        out.push(format!(
            "INSERT INTO {target} ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        ));
    }
    Ok(out)
}

/// The most statements DynamoDB's `ExecuteTransaction` takes.
const MAX_TRANSACTION: usize = 100;

/// The PartiQL statements that save `edits` to the DynamoDB table `table`, whose key
/// attributes are `key`. A value keeps its column's DynamoDB type; NULL removes the
/// attribute.
pub fn partiql_statements(
    table: &str,
    key: &[String],
    columns: &[Column],
    rows: &[Vec<Option<String>>],
    edits: &Edits,
) -> Result<Vec<String>> {
    let q = |name: &str| sql::quote_ident(name, Dialect::PartiQL);
    let target = q(table);
    let key_pos: Vec<usize> = key
        .iter()
        .map(|k| {
            columns.iter().position(|c| &c.name == k).ok_or_else(|| {
                CoreError::Invalid(format!(
                    "the result needs the key attribute {k} to save changes; add it to the SELECT"
                ))
            })
        })
        .collect::<Result<_>>()?;
    let value = |col: usize, text: &str| partiql_value(&columns[col], text);
    let where_key = |row: usize| -> Result<String> {
        let values = rows
            .get(row)
            .ok_or_else(|| CoreError::Invalid(format!("there's no row {}", row + 1)))?;
        let parts: Vec<String> = key
            .iter()
            .zip(&key_pos)
            .map(|(k, &i)| match &values[i] {
                Some(v) => Ok(format!("{} = {}", q(k), value(i, v)?)),
                None => Err(CoreError::Invalid(format!(
                    "row {} has no value in the key attribute {k}",
                    row + 1
                ))),
            })
            .collect::<Result<_>>()?;
        Ok(parts.join(" AND "))
    };

    let mut out = vec![];
    let mut by_row: BTreeMap<usize, Vec<(usize, &Option<String>)>> = BTreeMap::new();
    for ((row, col), v) in &edits.cells {
        if edits.deleted.contains(row) || rows.get(*row).and_then(|r| r.get(*col)) == Some(v) {
            continue;
        }
        by_row.entry(*row).or_default().push((*col, v));
    }
    for (row, changes) in by_row {
        let (mut sets, mut removes) = (vec![], vec![]);
        for (col, v) in changes {
            if key_pos.contains(&col) {
                return Err(CoreError::Invalid(format!(
                    "the key attribute {} can't be changed; delete the item and add a new one",
                    columns[col].name
                )));
            }
            let name = q(&columns[col].name);
            match v {
                Some(v) => sets.push(format!("SET {name} = {}", value(col, v)?)),
                None => removes.push(format!("REMOVE {name}")),
            }
        }
        sets.append(&mut removes);
        out.push(format!(
            "UPDATE {target} {} WHERE {}",
            sets.join(" "),
            where_key(row)?
        ));
    }
    for row in &edits.deleted {
        out.push(format!("DELETE FROM {target} WHERE {}", where_key(*row)?));
    }
    for new in edits.inserted.iter().filter(|r| !r.is_empty()) {
        if let Some(k) = key_pos
            .iter()
            .find(|i| new.get(i).is_none_or(Option::is_none))
        {
            return Err(CoreError::Invalid(format!(
                "a new item needs its key attribute {}",
                columns[*k].name
            )));
        }
        let mut pairs = vec![];
        for (col, v) in new {
            if let Some(v) = v {
                let name = columns[*col].name.replace('\'', "''");
                pairs.push(format!("'{name}': {}", value(*col, v)?));
            }
        }
        out.push(format!(
            "INSERT INTO {target} VALUE {{{}}}",
            pairs.join(", ")
        ));
    }
    if out.len() > MAX_TRANSACTION {
        return Err(CoreError::Invalid(format!(
            "DynamoDB saves at most {MAX_TRANSACTION} changes together, and these are {}; \
             save some of them first",
            out.len()
        )));
    }
    Ok(out)
}

/// `text` as a PartiQL literal of `column`'s DynamoDB type: maps, lists and sets are
/// written as JSON, as the grid shows them.
fn partiql_value(column: &Column, text: &str) -> Result<String> {
    let name = &column.name;
    let bad = |what: &str| CoreError::Invalid(format!("{name}: {what}"));
    let json = |what: &str| -> Result<serde_json::Value> {
        serde_json::from_str(text).map_err(|_| bad(&format!("the value isn't {what}")))
    };
    let set = |each: fn(&serde_json::Value) -> bool, of: &str| -> Result<String> {
        let serde_json::Value::Array(items) = json("a JSON array")? else {
            return Err(bad("the value isn't a JSON array"));
        };
        if items.is_empty() {
            return Err(bad("a set can't be empty; set it to NULL to remove it"));
        }
        if !items.iter().all(each) {
            return Err(bad(&format!("a set of {of} can only hold {of}")));
        }
        let list = partiql_json(text);
        Ok(format!("<<{}>>", &list[1..list.len() - 1]))
    };
    Ok(match column.type_name.as_str() {
        "S" => format!("'{}'", text.replace('\'', "''")),
        "N" => {
            let n = text.trim();
            let numeric = n
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'));
            if !numeric || !n.parse::<f64>().is_ok_and(f64::is_finite) {
                return Err(bad(&format!("{n} isn't a number")));
            }
            n.to_owned()
        }
        "BOOL" => match text.trim().to_ascii_lowercase().as_str() {
            b @ ("true" | "false") => b.to_owned(),
            _ => return Err(bad("the value has to be true or false")),
        },
        "M" => match json("a JSON object")? {
            serde_json::Value::Object(_) => partiql_json(text),
            _ => return Err(bad("the value isn't a JSON object")),
        },
        "L" => match json("a JSON array")? {
            serde_json::Value::Array(_) => partiql_json(text),
            _ => return Err(bad("the value isn't a JSON array")),
        },
        "SS" => set(serde_json::Value::is_string, "strings")?,
        "NS" => set(serde_json::Value::is_number, "numbers")?,
        "B" | "BS" => return Err(bad("binary values can't be edited in the grid")),
        "NULL" => {
            return Err(bad(
                "the attribute is only NULL here, so its type isn't known; set it with an \
                 UPDATE statement",
            ));
        }
        t if t.contains('/') => {
            return Err(bad(&format!(
                "the attribute has more than one type here ({t}), so a new value's type isn't \
                 known; set it with an UPDATE statement"
            )));
        }
        t => {
            return Err(bad(&format!(
                "values of type {t} can't be edited in the grid"
            )));
        }
    })
}

/// Valid JSON as PartiQL: strings in single quotes, numbers as written (keeping
/// digits a float would lose).
fn partiql_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut chars = json.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                let mut end = i + 1;
                let mut escaped = false;
                for (j, c) in chars.by_ref() {
                    if !escaped && c == '"' {
                        end = j + 1;
                        break;
                    }
                    escaped = !escaped && c == '\\';
                }
                let s: String =
                    serde_json::from_str(&json[i..end]).expect("a string in valid JSON");
                out.push('\'');
                out.push_str(&s.replace('\'', "''"));
                out.push('\'');
            }
            ':' | ',' => {
                out.push(c);
                out.push(' ');
            }
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    out
}

/// `schema.table`, quoted as needed.
fn target(table: &SourceTable, dialect: Dialect) -> String {
    let q = |name: &str| complete::quote_if_needed(name, dialect);
    match &table.schema {
        Some(s) => format!("{}.{}", q(s), q(&table.table)),
        None => q(&table.table),
    }
}

/// An `INSERT` for one row of a result (Copy row as INSERT). Values are quoted
/// as for saving edits; the database converts them to the columns' types.
pub fn insert(
    dialect: Dialect,
    table: &SourceTable,
    columns: &[String],
    values: &[Option<String>],
) -> String {
    let names: Vec<String> = columns
        .iter()
        .map(|c| complete::quote_if_needed(c, dialect))
        .collect();
    let values: Vec<String> = values
        .iter()
        .map(|v| literal(v.as_deref(), dialect))
        .collect();
    format!(
        "INSERT INTO {} ({}) VALUES ({});",
        target(table, dialect),
        names.join(", "),
        values.join(", ")
    )
}

/// A filter condition for `column` equal (or not) to `value`. Numbers in a
/// numeric column stay unquoted; NULL is `IS [NOT] NULL`.
pub fn condition(
    dialect: Dialect,
    column: &str,
    value: Option<&str>,
    numeric: bool,
    equal: bool,
) -> String {
    let c = complete::quote_if_needed(column, dialect);
    match value {
        None if equal => format!("{c} IS NULL"),
        None => format!("{c} IS NOT NULL"),
        Some(v) => {
            let v = if numeric && v.trim().parse::<f64>().is_ok() {
                v.trim().to_owned()
            } else {
                literal(Some(v), dialect)
            };
            format!("{c} {} {v}", if equal { "=" } else { "<>" })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_condition() {
        let t = SourceTable {
            schema: Some("shop".into()),
            table: "order items".into(),
        };
        let cols = ["id".to_owned(), "note".to_owned()];
        assert_eq!(
            insert(Dialect::Postgres, &t, &cols, &[Some("1".into()), None]),
            "INSERT INTO shop.\"order items\" (id, note) VALUES ('1', NULL);"
        );
        assert_eq!(
            insert(
                Dialect::Mysql,
                &t,
                &cols,
                &[Some("1".into()), Some("it's \\".into())]
            ),
            "INSERT INTO shop.`order items` (id, note) VALUES ('1', 'it''s \\\\');"
        );
        assert_eq!(
            condition(Dialect::Postgres, "total", Some("12.5"), true, true),
            "total = 12.5"
        );
        assert_eq!(
            condition(Dialect::Postgres, "total", Some("12.5"), false, false),
            "total <> '12.5'"
        );
        assert_eq!(
            condition(Dialect::SqlServer, "name", Some("café"), false, true),
            "name = N'café'"
        );
        assert_eq!(
            condition(Dialect::Sqlite, "Name", None, false, true),
            "Name IS NULL"
        );
        assert_eq!(
            condition(Dialect::Sqlite, "x", None, true, false),
            "x IS NOT NULL"
        );
    }

    fn src(sql: &str) -> Option<(Option<String>, String)> {
        source_table(sql, Dialect::Postgres).map(|t| (t.schema, t.table))
    }

    #[test]
    fn which_results_are_editable() {
        assert_eq!(src("select * from orders"), Some((None, "orders".into())));
        assert_eq!(
            src("SELECT id, total FROM shop.orders o WHERE total > 1 ORDER BY id LIMIT 5"),
            Some((Some("shop".into()), "orders".into()))
        );
        assert_eq!(
            src("select * from \"Odd Name\""),
            Some((None, "Odd Name".into()))
        );
        for not in [
            "select * from a join b on a.id = b.id",
            "select * from a, b",
            "select count(*) from a group by x",
            "select distinct x from a",
            "select * from a union select * from b",
            "select * from (select * from a) s",
            "select * from a where id in (select id from b)",
            "with x as (select 1) select * from x",
            "update a set x = 1",
            "select 1",
        ] {
            assert_eq!(src(not), None, "{not}");
        }
    }

    #[test]
    fn literals() {
        assert_eq!(literal(None, Dialect::Postgres), "NULL");
        assert_eq!(literal(Some("it's"), Dialect::Postgres), "'it''s'");
        assert_eq!(literal(Some("a\\b"), Dialect::Postgres), "'a\\b'");
        assert_eq!(literal(Some("a\\b'"), Dialect::Mysql), "'a\\\\b'''");
    }

    #[test]
    fn generates_statements() {
        let table = SourceTable {
            schema: Some("shop".into()),
            table: "orders".into(),
        };
        let columns: Vec<String> = ["id", "note", "total"].map(String::from).to_vec();
        let rows = vec![
            vec![Some("1".into()), Some("a".into()), Some("10".into())],
            vec![Some("2".into()), None, Some("20".into())],
            vec![Some("3".into()), Some("c".into()), Some("30".into())],
        ];
        let mut e = Edits::default();
        e.cells.insert((0, 1), Some("it's".into()));
        e.cells.insert((0, 2), None);
        e.cells.insert((1, 2), Some("20".into())); // unchanged: no statement
        e.cells.insert((2, 1), Some("gone".into())); // the row is deleted anyway
        e.deleted.insert(2);
        e.inserted
            .push(BTreeMap::from([(0, Some("4".into())), (1, None)]));
        e.inserted.push(BTreeMap::new()); // left empty: nothing
        assert_eq!(e.count(), 4);
        let got = statements(
            Dialect::Postgres,
            &table,
            &["id".into()],
            &columns,
            &rows,
            &e,
        )
        .unwrap();
        assert_eq!(
            got,
            [
                "UPDATE \"shop\".\"orders\" SET \"note\" = 'it''s', \"total\" = NULL WHERE \"id\" = '1'",
                "DELETE FROM \"shop\".\"orders\" WHERE \"id\" = '3'",
                "INSERT INTO \"shop\".\"orders\" (\"id\", \"note\") VALUES ('4', NULL)",
            ]
        );
        // The key has to be in the result, and have values.
        let err = statements(
            Dialect::Postgres,
            &table,
            &["uuid".into()],
            &columns,
            &rows,
            &e,
        )
        .unwrap_err();
        assert!(err.to_string().contains("key column uuid"));
        let err = statements(Dialect::Postgres, &table, &[], &columns, &rows, &e).unwrap_err();
        assert!(err.to_string().contains("no primary key"));
    }

    fn typed(columns: &[(&str, &str)]) -> Vec<Column> {
        columns
            .iter()
            .map(|(name, t)| Column {
                name: (*name).into(),
                type_name: (*t).into(),
            })
            .collect()
    }

    fn row(values: &[Option<&str>]) -> Vec<Option<String>> {
        values.iter().map(|v| v.map(String::from)).collect()
    }

    #[test]
    fn partiql_updates_keep_each_attribute_type() {
        let columns = typed(&[("pk", "S"), ("sk", "N"), ("qty", "N"), ("note", "S")]);
        let rows = vec![row(&[Some("a"), Some("1"), Some("5"), Some("x")])];
        let mut e = Edits::default();
        e.cells.insert((0, 2), None);
        e.cells.insert((0, 3), Some("it's".into()));
        let key = ["pk".to_owned(), "sk".to_owned()];
        assert_eq!(
            partiql_statements("orders", &key, &columns, &rows, &e).unwrap(),
            [
                "UPDATE \"orders\" SET \"note\" = 'it''s' REMOVE \"qty\" WHERE \"pk\" = 'a' AND \"sk\" = 1"
            ]
        );
    }

    /// The UPDATE that sets attribute `name` of type `t` to `text`.
    fn set_one(t: &str, text: &str) -> Result<String> {
        let columns = typed(&[("pk", "S"), ("v", t)]);
        let rows = vec![row(&[Some("a"), Some("old")])];
        let mut e = Edits::default();
        e.cells.insert((0, 1), Some(text.into()));
        partiql_statements("t", &["pk".into()], &columns, &rows, &e).map(|s| {
            s[0].trim_start_matches("UPDATE \"t\" SET \"v\" = ")
                .replace(" WHERE \"pk\" = 'a'", "")
        })
    }

    #[test]
    fn partiql_values_by_type() {
        assert_eq!(set_one("N", " -1.5e3 ").unwrap(), "-1.5e3");
        assert_eq!(set_one("BOOL", "TRUE").unwrap(), "true");
        assert_eq!(
            set_one(
                "M",
                r#"{"a's": [1, "x", true, null, {"n": 12345678901234567890123}]}"#
            )
            .unwrap(),
            "{'a''s': [1, 'x', true, null, {'n': 12345678901234567890123}]}"
        );
        assert_eq!(set_one("L", r#"["\"q\"\n"]"#).unwrap(), "['\"q\"\n']");
        assert_eq!(set_one("SS", r#"["a", "b"]"#).unwrap(), "<<'a', 'b'>>");
        assert_eq!(set_one("NS", "[1, 2.5]").unwrap(), "<<1, 2.5>>");
        for (t, text, says) in [
            ("N", "12abc", "isn't a number"),
            ("N", "NaN", "isn't a number"),
            ("BOOL", "yes", "true or false"),
            ("M", "[1]", "a JSON object"),
            ("M", "{oops", "a JSON object"),
            ("L", "{}", "a JSON array"),
            ("SS", "[1]", "strings"),
            ("NS", r#"["1"]"#, "numbers"),
            ("SS", "[]", "empty"),
            ("B", "0x00", "binary"),
            ("BS", "[]", "binary"),
            ("N/S", "1", "more than one type"),
            ("NULL", "1", "only NULL"),
        ] {
            let e = set_one(t, text).unwrap_err().to_string();
            assert!(e.contains(says), "{t} {text}: {e}");
            assert!(e.contains("v"), "{e}");
        }
    }

    #[test]
    fn partiql_deletes_and_inserts() {
        let columns = typed(&[("pk", "S"), ("sk", "N"), ("tags", "SS"), ("note", "S")]);
        let rows = vec![
            row(&[Some("a"), Some("1"), Some(r#"["x"]"#), None]),
            row(&[Some("b"), Some("2"), None, Some("gone")]),
        ];
        let key = ["pk".to_owned(), "sk".to_owned()];
        let mut e = Edits::default();
        e.cells.insert((1, 3), Some("ignored".into())); // the item is deleted anyway
        e.deleted.insert(1);
        e.inserted.push(BTreeMap::from([
            (0, Some("c".into())),
            (1, Some("3".into())),
            (2, Some(r#"["y", "z"]"#.into())),
            (3, None),
        ]));
        assert_eq!(
            partiql_statements("t", &key, &columns, &rows, &e).unwrap(),
            [
                "DELETE FROM \"t\" WHERE \"pk\" = 'b' AND \"sk\" = 2",
                "INSERT INTO \"t\" VALUE {'pk': 'c', 'sk': 3, 'tags': <<'y', 'z'>>}",
            ]
        );

        let refused = |e: &Edits, cols: &[Column]| {
            partiql_statements("t", &key, cols, &rows, e)
                .unwrap_err()
                .to_string()
        };
        let mut e = Edits::default();
        e.cells.insert((0, 1), Some("9".into()));
        assert!(refused(&e, &columns).contains("key attribute sk can't be changed"));

        let mut e = Edits::default();
        e.inserted.push(BTreeMap::from([(0, Some("c".into()))]));
        assert!(refused(&e, &columns).contains("needs its key attribute sk"));

        let mut e = Edits::default();
        e.deleted.insert(0);
        assert!(refused(&e, &columns[1..]).contains("key attribute pk"));

        let many: Vec<Vec<Option<String>>> = (0..101)
            .map(|i| row(&[Some("a"), Some(&i.to_string()), None, None]))
            .collect();
        let mut e = Edits::default();
        e.deleted.extend(0..101);
        let err = partiql_statements("t", &key, &columns, &many, &e).unwrap_err();
        assert!(err.to_string().contains("at most 100"), "{err}");
    }

    #[test]
    fn partiql_results_edit_their_table() {
        let src = |sql| source_table(sql, Dialect::PartiQL).map(|t| (t.schema, t.table));
        assert_eq!(
            src(r#"SELECT * FROM "orders" WHERE pk = 'a'"#),
            Some((None, "orders".into()))
        );
        // An index's items are its table's.
        assert_eq!(
            src(r#"SELECT pk, sk FROM "orders"."by-owner" WHERE owner = 'x'"#),
            Some((None, "orders".into()))
        );
        assert_eq!(src(r#"UPDATE "orders" SET a = 1 WHERE pk = 'a'"#), None);
        // A nested value comes back named as its last step, so saving it would write
        // a top-level attribute.
        for path in [
            r#"SELECT pk, m.x FROM "orders""#,
            r#"SELECT pk, "m"."x" FROM "orders""#,
            r#"SELECT pk, l[0] FROM "orders""#,
        ] {
            assert_eq!(src(path), None, "{path}");
        }
    }
}
