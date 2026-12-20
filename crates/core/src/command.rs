//! Everything DataDrop can do, as data. The CLI and the desktop app both build these
//! and run them with [`crate::Client::execute`]; `datadrop exec '<json>'` takes one
//! as JSON directly.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::complete::Catalog;
use crate::db::{ColumnInfo, StatementResult, TableInfo};
use crate::diagnose::{self, ErrorSpan};
use crate::diff::{Migration, TableEdit};
use crate::error::CoreError;
use crate::export::ExportFormat;
use crate::history::HistoryEntry;
use crate::import::ImportPreview;
use crate::plan::Plan;
use crate::profile::{Profile, ProfileSummary};
use crate::schema::{ObjectKind, SchemaModel};
use crate::sql::Dialect;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    /// All saved profiles (no passwords).
    ProfileList,
    /// One profile; the password is masked unless `show_password`.
    ProfileGet {
        name: String,
        #[serde(default)]
        show_password: bool,
    },
    /// Save a profile. `previous_name` makes it an edit of that profile (and renames it
    /// if the name changed); without it an existing profile is only replaced with
    /// `overwrite`.
    ProfileSave {
        profile: Profile,
        #[serde(default)]
        previous_name: Option<String>,
        #[serde(default)]
        overwrite: bool,
    },
    ProfileRemove {
        name: String,
    },
    /// Connect with a saved profile and report the server version.
    ProfileTest {
        name: String,
    },
    /// Connect with unsaved settings (the profile form's Test button).
    ConnectionTest {
        profile: Profile,
    },
    /// Schemas (PostgreSQL), databases (MySQL) or attached databases (SQLite), without
    /// the system ones.
    Schemas {
        profile: String,
    },
    /// Tables and views in a schema. Without `schema`: `public` on PostgreSQL, the
    /// profile's database on MySQL, `main` on SQLite.
    Tables {
        profile: String,
        #[serde(default)]
        schema: Option<String>,
    },
    Columns {
        profile: String,
        #[serde(default)]
        schema: Option<String>,
        table: String,
    },
    /// Every table and column, for autocompletion.
    Catalog {
        profile: String,
    },
    /// The DynamoDB `SELECT`s in `sql` that would scan their table or index, unless
    /// the profile turns that warning off. Other databases have none.
    Scans {
        profile: String,
        sql: String,
    },
    /// A schema's structure: tables with their columns, keys, indexes and triggers;
    /// views, routines and sequences.
    Schema {
        profile: String,
        #[serde(default)]
        schema: Option<String>,
    },
    /// The SQL that creates an object (or everything in the schema).
    Ddl {
        profile: String,
        #[serde(default)]
        schema: Option<String>,
        kind: ObjectKind,
        #[serde(default)]
        name: String,
    },
    /// Run SQL: one statement or a script, statement by statement, stopping at the
    /// first error. With a `session` the connection stays open for the next query
    /// with the same session (each editor tab has one); without, it's closed after.
    Query {
        profile: String,
        sql: String,
        #[serde(default)]
        session: Option<String>,
        /// Keep at most this many rows per result (default 10,000).
        #[serde(default)]
        max_rows: Option<usize>,
        /// Set the session's auto-commit first (see `SessionAutocommit`).
        #[serde(default)]
        autocommit: Option<bool>,
    },
    /// Run SQL and write the last statement's rows to a file, however many there are
    /// (no row limit). The format comes from the file's extension unless given.
    Export {
        profile: String,
        sql: String,
        path: PathBuf,
        #[serde(default)]
        format: Option<ExportFormat>,
        #[serde(default)]
        session: Option<String>,
    },
    /// The query plan for one statement. With `analyze` it really runs, to measure
    /// each step; statements that change data are then rolled back (on a separate
    /// connection, so the session's own transaction isn't touched).
    Explain {
        profile: String,
        sql: String,
        #[serde(default)]
        analyze: bool,
        #[serde(default)]
        session: Option<String>,
    },
    /// Save edits made to a result: the statements from `edit::statements`, run in
    /// one transaction on their own connection. Each UPDATE and DELETE must change
    /// exactly one row, or nothing is saved.
    ApplyEdits {
        profile: String,
        statements: Vec<String>,
    },
    /// Trust an SSH server's host key (after checking its fingerprint), so tunnels
    /// through it can connect. The key is in OpenSSH format, as the unknown-host
    /// error gives it.
    SshTrustHost {
        host: String,
        port: u16,
        key: String,
    },
    /// Close a session's connection.
    SessionClose {
        session: String,
    },
    /// Queries run before, newest first.
    HistoryList {
        #[serde(default)]
        profile: Option<String>,
        /// Only queries containing this text (ignoring case).
        #[serde(default)]
        search: Option<String>,
        /// At most this many (default 200).
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Forget the history: all of it, or one profile's.
    HistoryClear {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Whether the OS keychain can be used for passwords here.
    KeychainStatus,
    /// The statements that create a table, or change it into an edited version; run
    /// them too with `apply`.
    AlterTable {
        profile: String,
        edit: TableEdit,
        #[serde(default)]
        apply: bool,
    },
    /// The statements that make the target schema like the source one (on the same
    /// kind of database); run them on the target too with `apply`.
    SchemaDiff {
        source_profile: String,
        #[serde(default)]
        source_schema: Option<String>,
        target_profile: String,
        #[serde(default)]
        target_schema: Option<String>,
        #[serde(default)]
        apply: bool,
    },
    /// A CSV, TSV or JSON file's columns and first rows, before importing it.
    ImportPreview {
        path: PathBuf,
        #[serde(default)]
        format: Option<ExportFormat>,
        /// CSV/TSV: the first row names the columns (default true).
        #[serde(default = "yes")]
        header: bool,
    },
    /// Insert a file's rows into a table, all in one transaction.
    Import {
        profile: String,
        #[serde(default)]
        schema: Option<String>,
        table: String,
        path: PathBuf,
        #[serde(default)]
        format: Option<ExportFormat>,
        #[serde(default = "yes")]
        header: bool,
        /// Empty CSV/TSV fields are NULL (default true).
        #[serde(default = "yes")]
        empty_as_null: bool,
        /// For each of the file's columns, the table column it goes into (null to
        /// leave it out). Default: the file's column names.
        #[serde(default)]
        columns: Option<Vec<Option<String>>>,
    },
    /// Turn auto-commit off (or back on) for a session: with it off, a transaction is
    /// begun before the session's next query and stays open until committed or
    /// rolled back.
    SessionAutocommit {
        session: String,
        autocommit: bool,
    },
    /// Commit or roll back a session's open transaction.
    Transaction {
        profile: String,
        session: String,
        action: TransactionAction,
    },
}

impl Command {
    /// For a command only SQL databases support: the profiles it uses, and what a
    /// refusal calls it.
    pub fn relational_only(&self) -> Option<(Vec<&str>, &'static str)> {
        Some(match self {
            Command::Ddl { profile, .. } => (vec![profile], "DDL"),
            Command::SchemaDiff {
                source_profile,
                target_profile,
                ..
            } => (vec![source_profile, target_profile], "schema diffs"),
            Command::AlterTable { profile, .. } => (vec![profile], "the table editor"),
            Command::Import { profile, .. } => (vec![profile], "import"),
            Command::Explain { profile, .. } => (vec![profile], "query plans"),
            Command::ApplyEdits { profile, .. } => (vec![profile], "editing in the grid"),
            Command::Transaction { profile, .. } => (vec![profile], "transactions"),
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionAction {
    Commit,
    Rollback,
}

pub const DEFAULT_MAX_ROWS: usize = 10_000;

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Output {
    Profiles {
        profiles: Vec<ProfileSummary>,
    },
    Profile {
        profile: Profile,
    },
    ProfileSaved {
        name: String,
    },
    ProfileRemoved {
        name: String,
    },
    Connected {
        server_version: String,
        /// The number of tables, for a SQLite or DuckDB file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tables: Option<u64>,
    },
    Schemas {
        schemas: Vec<String>,
    },
    Tables {
        schema: String,
        tables: Vec<TableInfo>,
    },
    Columns {
        schema: String,
        table: String,
        columns: Vec<ColumnInfo>,
    },
    Query(QueryOutput),
    Catalog(Catalog),
    Scans {
        scans: Vec<Scan>,
    },
    Schema(SchemaModel),
    Ddl {
        sql: String,
    },
    SessionClosed,
    HostTrusted {
        host: String,
    },
    EditsApplied {
        statements: usize,
    },
    Plan(Plan),
    Exported {
        path: String,
        rows: u64,
    },
    History {
        entries: Vec<HistoryEntry>,
    },
    HistoryCleared {
        removed: usize,
    },
    /// A session's transaction state, after a commit, rollback or change of mode.
    Transaction {
        in_transaction: bool,
    },
    Migration {
        migration: Migration,
        applied: bool,
    },
    ImportPreview(ImportPreview),
    Imported {
        rows: u64,
    },
    Keychain {
        /// What it's called here ("the macOS Keychain", ...).
        name: String,
        available: bool,
        /// Why it isn't.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryOutput {
    /// The statements that ran, in order.
    pub results: Vec<StatementResult>,
    /// The statement that failed (the ones after it didn't run).
    pub error: Option<StatementError>,
    pub cancelled: bool,
    /// The session has a transaction open (begun by a statement, or because
    /// auto-commit is off), to commit or roll back.
    #[serde(default)]
    pub in_transaction: bool,
    /// What the server said besides the results (notices, `PRINT`), in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<crate::notices::ServerMessage>,
}

/// A `SELECT` that reads its whole table or index to find its results, or one that
/// might (see `unknown`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scan {
    /// Position in the script, from 0.
    pub statement: usize,
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    /// Unknown when the table can't be described.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<String>,
    /// Why it can't be told whether it scans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
}

impl Scan {
    /// What it reads, as "orders" or "orders's index by-date".
    pub fn source(&self) -> String {
        match &self.index {
            Some(i) => format!("{}'s index {i}", self.table),
            None => self.table.clone(),
        }
    }

    pub fn warning(&self) -> String {
        if let Some(why) = &self.unknown {
            return format!("Couldn't tell whether this scans {}: {why}", self.source());
        }
        let key = match &self.partition_key {
            Some(k) => format!("its partition key, {k},"),
            None => "its partition key".into(),
        };
        format!(
            "Scans {}: DynamoDB can read every item to find the results. Set {key} with = \
             or IN in the WHERE to read only that key's items.",
            self.source()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementError {
    /// Position in the script, from 0.
    pub index: usize,
    pub sql: String,
    pub message: String,
    /// Where `sql` starts in the SQL that was run, in bytes.
    #[serde(default)]
    pub start: usize,
    /// SQLSTATE, or the database's own error number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Where in `sql` it went wrong, when that's known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ErrorSpan>,
}

impl StatementError {
    /// Statement `index` (`sql`, starting at byte `start` of the script) failed
    /// with `e`.
    pub fn new(index: usize, start: usize, sql: &str, e: &CoreError, dialect: Dialect) -> Self {
        let (code, at) = match e {
            CoreError::Rejected { code, at, .. } => (code.clone(), *at),
            _ => (None, None),
        };
        let message = e.to_string();
        let span = match e {
            CoreError::Rejected { .. } | CoreError::Database(_) => {
                diagnose::locate(sql, &message, at, dialect)
            }
            _ => None,
        };
        Self {
            index,
            sql: sql.to_owned(),
            message,
            start,
            code,
            span,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape() {
        let cmd: Command =
            serde_json::from_str(r#"{"command": "query", "profile": "shop", "sql": "select 1"}"#)
                .unwrap();
        assert_eq!(
            cmd,
            Command::Query {
                profile: "shop".into(),
                sql: "select 1".into(),
                session: None,
                max_rows: None,
                autocommit: None,
            }
        );
        let out = serde_json::to_value(Output::ProfileRemoved { name: "x".into() }).unwrap();
        assert_eq!(out["type"], "profile_removed");
    }
}
