//! Amazon DynamoDB, through the AWS SDK. Statements are PartiQL, run with
//! `ExecuteStatement` a page at a time. Items have no fixed columns, so a result's
//! columns are every attribute its items have: the table's keys first, then the rest
//! by name.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use aws_config::BehaviorVersion;
use aws_config::environment::{
    EnvironmentVariableCredentialsProvider, EnvironmentVariableRegionProvider,
};
use aws_config::meta::credentials::CredentialsProviderChain;
use aws_config::meta::region::RegionProviderChain;
use aws_config::profile::{ProfileFileCredentialsProvider, ProfileFileRegionProvider};
use aws_config::provider_config::ProviderConfig;
use aws_config::timeout::TimeoutConfig;
use aws_sdk_dynamodb::Client;
use aws_sdk_dynamodb::config::{
    Credentials, ProvideCredentials, Region, SharedCredentialsProvider,
};
use aws_sdk_dynamodb::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_dynamodb::operation::execute_transaction::ExecuteTransactionError;
use aws_sdk_dynamodb::types::{
    AttributeValue, BillingMode, CancellationReason, KeySchemaElement, KeyType,
    ParameterizedStatement, ReturnConsumedCapacity, TableDescription,
};
use aws_smithy_http_client::tls;
use futures::StreamExt;

use crate::command::Scan;
use crate::db::{CONNECT_TIMEOUT, CatalogTable, Column, ColumnInfo, StatementResult, TableKind};
use crate::error::{CoreError, Result};
use crate::export::{ExportWriter, Typed};
use crate::profile::Profile;
use crate::schema::{ColumnModel, Constraint, ConstraintKind, Index, SchemaModel, TableModel};
use crate::sql::{Dialect, Token, TokenKind, tokenize};

type Item = HashMap<String, AttributeValue>;

const SAMPLE_ITEMS: i32 = 20;

/// Tables are described again after this, in case one has been recreated.
const DESCRIBED_FOR: Duration = Duration::from_secs(60);

/// An account and region to send requests to.
#[derive(Clone)]
pub struct DynServer {
    client: Client,
}

pub struct DynConn {
    server: DynServer,
    /// Each table's description, with the time of the lookup.
    described: HashMap<String, (Instant, TableDescription)>,
    warn_scans: bool,
    /// What the last request has to say besides its results, as (severity, text).
    messages: Vec<(String, String)>,
}

/// An endpoint on this machine (DynamoDB Local).
fn is_local(endpoint: &str) -> bool {
    match url::Url::parse(endpoint)
        .ok()
        .and_then(|u| u.host().map(|h| h.to_owned()))
    {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn sdk_error<E, R>(e: SdkError<E, R>) -> CoreError
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match (e.code(), e.message()) {
        (Some(code), Some(msg)) => CoreError::Database(format!("{code}: {msg}")),
        (None, Some(msg)) => CoreError::Database(msg.to_owned()),
        _ => CoreError::Database(DisplayErrorContext(&e).to_string()),
    }
}

impl DynServer {
    pub async fn new(p: &Profile) -> Result<Self> {
        let aws = p.aws.clone().unwrap_or_default();
        let http = aws_smithy_http_client::Builder::new()
            .tls_provider(tls::Provider::Rustls(
                tls::rustls_provider::CryptoMode::Ring,
            ))
            .build_https();
        let mut loader = aws_config::defaults(BehaviorVersion::latest())
            .http_client(http.clone())
            .timeout_config(
                TimeoutConfig::builder()
                    .connect_timeout(CONNECT_TIMEOUT)
                    .build(),
            );
        let named = !aws.profile.is_empty();
        if named {
            loader = loader.profile_name(&aws.profile);
        }
        let region = if aws.region.is_empty() {
            // Not EC2's metadata service: off EC2 it takes seconds to time out.
            let mut from_file = ProfileFileRegionProvider::builder();
            if named {
                from_file = from_file.profile_name(&aws.profile);
            }
            let env = EnvironmentVariableRegionProvider::new();
            let chain = if named {
                RegionProviderChain::first_try(from_file.build()).or_else(env)
            } else {
                RegionProviderChain::first_try(env).or_else(from_file.build())
            };
            chain.region().await.ok_or_else(|| {
                CoreError::InvalidProfile(
                    "choose a region: the AWS profile and the environment don't set one".into(),
                )
            })?
        } else {
            Region::new(aws.region.clone())
        };
        loader = loader.region(region.clone());
        let conf = ProviderConfig::without_region()
            .with_http_client(http)
            .with_region(Some(region));
        let mut from_file = ProfileFileCredentialsProvider::builder().configure(&conf);
        if named {
            from_file = from_file.profile_name(&aws.profile);
        }
        let from_file = SharedCredentialsProvider::new(from_file.build());
        if named {
            // Its own credentials: the SDK's chain would take the environment's first.
            loader = loader.credentials_provider(from_file.clone());
        }
        if !aws.endpoint.is_empty() {
            loader = loader.endpoint_url(&aws.endpoint);
        }
        let shared = loader.load().await;
        let mut config = aws_sdk_dynamodb::config::Builder::from(&shared);
        // DynamoDB Local takes any credentials; elsewhere the chain's error stands.
        // Not the SDK's whole chain here: off EC2 its metadata service takes seconds
        // to time out.
        if is_local(&aws.endpoint) {
            let own = if named {
                from_file
            } else {
                SharedCredentialsProvider::new(
                    CredentialsProviderChain::first_try(
                        "Environment",
                        EnvironmentVariableCredentialsProvider::new(),
                    )
                    .or_else("Profile", from_file),
                )
            };
            let found = matches!(
                tokio::time::timeout(CONNECT_TIMEOUT, own.provide_credentials()).await,
                Ok(Ok(_))
            );
            config = config.credentials_provider(if found {
                own
            } else {
                SharedCredentialsProvider::new(Credentials::new(
                    "local", "local", None, None, "datadrop",
                ))
            });
        }
        Ok(Self {
            client: Client::from_conf(config.build()),
        })
    }

    pub async fn tables(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        let mut start: Option<String> = None;
        loop {
            let page = self
                .client
                .list_tables()
                .set_exclusive_start_table_name(start)
                .send()
                .await
                .map_err(sdk_error)?;
            out.extend(page.table_names().iter().cloned());
            start = page.last_evaluated_table_name().map(str::to_owned);
            if start.is_none() {
                return Ok(out);
            }
        }
    }

    async fn description(&self, table: &str) -> Result<TableDescription> {
        let out = self
            .client
            .describe_table()
            .table_name(table)
            .send()
            .await
            .map_err(sdk_error)?;
        out.table()
            .cloned()
            .ok_or_else(|| CoreError::Database(format!("DynamoDB didn't describe {table}")))
    }

    /// The `SELECT`s in `sql` that scan, by their position in it, and those that
    /// might: where the table can't be described.
    pub async fn scans(&self, sql: &str) -> Result<Vec<Scan>> {
        let mut out = vec![];
        for (statement, range) in crate::sql::batches(sql, Dialect::PartiQL)
            .into_iter()
            .enumerate()
        {
            let text = &sql[range];
            let Some((table, index)) = selected(text) else {
                continue;
            };
            match self.description(&table).await {
                // Without a WHERE it scans, whatever the keys.
                Err(e) if !scans(text, None) => out.push(Scan {
                    statement,
                    table,
                    index,
                    partition_key: None,
                    unknown: Some(e.to_string()),
                }),
                d => out.extend(scan_of(statement, text, table, index, d.as_ref().ok())),
            }
        }
        Ok(out)
    }

    async fn sample(&self, table: &str) -> Result<Vec<Item>> {
        Ok(self
            .client
            .scan()
            .table_name(table)
            .limit(SAMPLE_ITEMS)
            .send()
            .await
            .map_err(sdk_error)?
            .items()
            .to_vec())
    }

    /// A table as the explorer shows it. One that can't be described says why in its
    /// comment.
    async fn table_model(&self, name: String) -> TableModel {
        match self.try_table_model(&name).await {
            Ok(t) => t,
            Err(e) => TableModel {
                comment: Some(e.to_string()),
                ..empty_table(name)
            },
        }
    }

    async fn try_table_model(&self, name: &str) -> Result<TableModel> {
        let d = self.description(name).await?;
        Ok(model_of(name, &d, self.sample(name).await))
    }

    pub async fn model(&self, schema: &str) -> Result<SchemaModel> {
        let names = self.tables().await?;
        let tables = futures::stream::iter(names)
            .map(|n| self.table_model(n))
            .buffered(8)
            .collect()
            .await;
        Ok(SchemaModel {
            schema: schema.to_owned(),
            tables,
            routines: vec![],
            sequences: vec![],
        })
    }

    pub async fn columns(&self, table: &str) -> Result<Vec<ColumnInfo>> {
        let d = self.description(table).await?;
        let t = model_of(table, &d, self.sample(table).await);
        let keys = t
            .primary_key()
            .map(|k| k.columns.clone())
            .unwrap_or_default();
        Ok(t.columns
            .into_iter()
            .map(|c| ColumnInfo {
                primary_key: keys.contains(&c.name),
                data_type: match c.comment {
                    Some(_) => format!("{} (sampled)", c.data_type),
                    None => c.data_type,
                },
                name: c.name,
                nullable: c.nullable,
                default: None,
            })
            .collect())
    }

    pub async fn catalog(&self, schema: &str) -> Result<Vec<CatalogTable>> {
        let names = self.tables().await?;
        let tables = futures::stream::iter(names)
            .map(|name| async move {
                let columns = catalog_columns(&name, self.description(&name).await);
                CatalogTable {
                    schema: schema.to_owned(),
                    name,
                    view: false,
                    columns,
                }
            })
            .buffered(8)
            .collect()
            .await;
        Ok(tables)
    }

    /// Run `statements` with `ExecuteTransaction`: all of them, or none if one fails.
    pub async fn transact(&self, statements: &[String]) -> Result<()> {
        let statements = statements
            .iter()
            .map(|s| {
                ParameterizedStatement::builder()
                    .statement(s)
                    .build()
                    .map_err(|e| CoreError::Invalid(e.to_string()))
            })
            .collect::<Result<Vec<_>>>()?;
        match self
            .client
            .execute_transaction()
            .set_transact_statements(Some(statements))
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(match e.as_service_error() {
                Some(ExecuteTransactionError::TransactionCanceledException(t)) => {
                    cancelled(t.cancellation_reasons())
                }
                _ => sdk_error(e),
            }),
        }
    }

    /// The first request fetches credentials, which can hang, so it has a timeout.
    pub async fn reachable(&self) -> Result<()> {
        let request = self.client.list_tables().limit(1).send();
        tokio::time::timeout(CONNECT_TIMEOUT * 2, request)
            .await
            .map_err(|_| CoreError::Database("timed out reaching DynamoDB".into()))?
            .map_err(sdk_error)?;
        Ok(())
    }
}

/// The table and index a `SELECT` reads; `None` for other statements.
fn selected(sql: &str) -> Option<(String, Option<String>)> {
    if crate::sql::first_keyword(sql, Dialect::PartiQL).as_deref() != Some("SELECT") {
        return None;
    }
    select_source(sql)
}

/// A `SELECT` of `table` (or its `index`) as a [`Scan`], if it scans. Without the
/// table's description, its partition key isn't known.
fn scan_of(
    statement: usize,
    sql: &str,
    table: String,
    index: Option<String>,
    described: Option<&TableDescription>,
) -> Option<Scan> {
    let partition_key = described.and_then(|d| partition_key(d, index.as_deref()));
    scans(sql, partition_key.as_deref()).then_some(Scan {
        statement,
        table,
        index,
        partition_key,
        unknown: None,
    })
}

/// The partition key of a table, or of one of its indexes.
fn partition_key(d: &TableDescription, index: Option<&str>) -> Option<String> {
    let schema = match index {
        None => d.key_schema(),
        Some(name) => d
            .global_secondary_indexes()
            .iter()
            .find(|i| i.index_name() == Some(name))
            .map(|i| i.key_schema())
            .or_else(|| {
                d.local_secondary_indexes()
                    .iter()
                    .find(|i| i.index_name() == Some(name))
                    .map(|i| i.key_schema())
            })?,
    };
    key_names(schema).into_iter().next()
}

fn model_of(name: &str, d: &TableDescription, sample: Result<Vec<Item>>) -> TableModel {
    let mut t = empty_table(name.to_owned());
    let keys = key_names(d.key_schema());
    let declared: Vec<(String, String)> = d
        .attribute_definitions()
        .iter()
        .map(|a| {
            (
                a.attribute_name().to_owned(),
                a.attribute_type().as_str().to_owned(),
            )
        })
        .collect();
    let type_of = |n: &str| {
        declared
            .iter()
            .find(|d| d.0 == n)
            .map(|d| d.1.clone())
            .unwrap_or_default()
    };
    for k in &keys {
        t.columns.push(ColumnModel {
            name: k.clone(),
            data_type: type_of(k),
            ..ColumnModel::default()
        });
    }
    for (n, ty) in &declared {
        if !keys.contains(n) {
            t.columns.push(ColumnModel {
                name: n.clone(),
                data_type: ty.clone(),
                nullable: true,
                ..ColumnModel::default()
            });
        }
    }
    let (sampled, _) = table_of(sample.as_deref().unwrap_or_default(), &keys, 0);
    for c in sampled {
        if t.column(&c.name).is_none() {
            t.columns.push(ColumnModel {
                name: c.name,
                data_type: c.type_name,
                nullable: true,
                comment: Some("Seen in a sample of items; others can differ.".into()),
                ..ColumnModel::default()
            });
        }
    }
    if !keys.is_empty() {
        t.constraints.push(Constraint {
            name: "primary key".into(),
            kind: ConstraintKind::PrimaryKey,
            definition: key_text(&keys),
            columns: keys,
            references: None,
        });
    }
    let global = d.global_secondary_indexes().iter().map(|i| {
        (
            "global",
            i.index_name().unwrap_or_default(),
            key_names(i.key_schema()),
        )
    });
    let local = d.local_secondary_indexes().iter().map(|i| {
        (
            "local",
            i.index_name().unwrap_or_default(),
            key_names(i.key_schema()),
        )
    });
    for (scope, name, cols) in global.chain(local) {
        t.indexes.push(Index {
            name: name.to_owned(),
            definition: format!("{scope} secondary index: {}", key_text(&cols)),
            columns: cols,
            unique: false,
            inline: None,
        });
    }
    let billing = match d.billing_mode_summary().and_then(|b| b.billing_mode()) {
        Some(BillingMode::PayPerRequest) => "On-demand",
        _ => "Provisioned",
    };
    let mut comment = match d.item_count() {
        Some(1) => format!("{billing}, about 1 item"),
        Some(n) => format!("{billing}, about {n} items"),
        None => billing.to_owned(),
    };
    if let Err(e) = sample {
        comment.push_str(&format!(
            ". Only the declared attributes show: no items could be read ({e})"
        ));
    }
    t.comment = Some(comment);
    t
}

fn empty_table(name: String) -> TableModel {
    TableModel {
        name,
        kind: TableKind::Table,
        comment: None,
        columns: vec![],
        constraints: vec![],
        indexes: vec![],
        triggers: vec![],
        definition: None,
    }
}

/// The error for a transaction DynamoDB cancels: the first statement it refuses, and why.
fn cancelled(reasons: &[CancellationReason]) -> CoreError {
    let Some((i, r)) = reasons
        .iter()
        .enumerate()
        .find(|(_, r)| r.code().is_some_and(|c| c != "None"))
    else {
        return CoreError::Database("DynamoDB cancelled the transaction, nothing was saved".into());
    };
    let n = i + 1;
    let message = r.message().unwrap_or_default();
    CoreError::Database(match r.code().unwrap_or_default() {
        "ConditionalCheckFailed" => {
            format!("statement {n}'s item no longer exists, so nothing was saved")
        }
        // DynamoDB Local says ValidationError for a duplicate.
        code if code == "DuplicateItem" || message.contains("Duplicate primary key") => {
            format!("statement {n}'s item already exists, so nothing was saved")
        }
        code => format!("statement {n} failed, nothing was saved: {code}: {message}"),
    })
}

/// Key attributes, partition key first, with their types.
fn key_columns(d: &TableDescription) -> Vec<Column> {
    key_names(d.key_schema())
        .into_iter()
        .map(|name| Column {
            type_name: d
                .attribute_definitions()
                .iter()
                .find(|a| a.attribute_name() == name)
                .map(|a| a.attribute_type().as_str().to_owned())
                .unwrap_or_default(),
            name,
        })
        .collect()
}

/// Key attributes, partition key first.
fn key_names(schema: &[KeySchemaElement]) -> Vec<String> {
    let mut keys: Vec<(bool, String)> = schema
        .iter()
        .map(|k| {
            (
                *k.key_type() != KeyType::Hash,
                k.attribute_name().to_owned(),
            )
        })
        .collect();
    keys.sort();
    keys.into_iter().map(|k| k.1).collect()
}

fn key_text(keys: &[String]) -> String {
    match keys {
        [pk] => format!("partition key {pk}"),
        [pk, sk, ..] => format!("partition key {pk}, sort key {sk}"),
        [] => String::new(),
    }
}

impl DynConn {
    pub async fn connect(p: &Profile) -> Result<DynConn> {
        let server = DynServer::new(p).await?;
        server.reachable().await?;
        Ok(DynConn {
            server,
            described: HashMap::new(),
            warn_scans: !p.aws.as_ref().is_some_and(|a| a.skip_scan_warning),
            messages: vec![],
        })
    }

    /// `table`'s description, looked up again once it's a minute old.
    async fn described(&mut self, table: &str) -> Option<TableDescription> {
        if let Some((at, d)) = self.described.get(table)
            && at.elapsed() < DESCRIBED_FOR
        {
            return Some(d.clone());
        }
        match self.server.description(table).await {
            Ok(d) => {
                self.described
                    .insert(table.to_owned(), (Instant::now(), d.clone()));
                Some(d)
            }
            Err(e) => {
                self.messages.push((
                    "WARNING".into(),
                    format!(
                        "{table}'s keys couldn't be looked up, so they aren't listed first: {e}"
                    ),
                ));
                None
            }
        }
    }

    pub fn take_messages(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.messages)
    }

    /// Run `sql`, reading pages until there are more than `limit` items or no more
    /// pages. A query's pages stop at the items still wanted.
    async fn items(&mut self, sql: &str, limit: usize, query: bool) -> Result<Read> {
        let mut read = Read::default();
        let items = &mut read.items;
        let mut token: Option<String> = None;
        loop {
            let wanted = limit.saturating_add(1) - items.len();
            let page = self
                .server
                .client
                .execute_statement()
                .statement(sql)
                .set_limit(query.then(|| i32::try_from(wanted).ok()).flatten())
                .set_next_token(token)
                .return_consumed_capacity(ReturnConsumedCapacity::Total)
                .send()
                .await
                .map_err(sdk_error)?;
            items.extend(page.items().iter().cloned());
            if let Some(units) = page.consumed_capacity().and_then(|c| c.capacity_units()) {
                read.capacity = Some(read.capacity.unwrap_or(0.0) + units);
            }
            if items.len() > limit {
                items.truncate(limit);
                read.truncated = true;
                return Ok(read);
            }
            token = page.next_token().map(str::to_owned);
            if token.is_none() {
                return Ok(read);
            }
        }
    }

    /// The items `sql` returns (up to `max_rows`) and its table's keys, or how many
    /// items a DELETE removes.
    async fn produce(&mut self, sql: &str, max_rows: usize) -> Result<Produced> {
        let first = crate::sql::first_keyword(sql, Dialect::PartiQL);
        // A DELETE succeeds whether or not its item exists; the items it returns
        // say which.
        if first.as_deref() == Some("DELETE") && !has_returning(sql) {
            let deleted = self
                .items(&format!("{sql}\nRETURNING ALL OLD *"), usize::MAX, false)
                .await?;
            return Ok(Produced::Deleted {
                count: deleted.items.len() as u64,
                capacity: deleted.capacity,
            });
        }
        let query = first.as_deref() == Some("SELECT");
        let read = self.items(sql, max_rows, query).await?;
        let (mut keys, mut scan) = (vec![], None);
        if let Some((table, index)) = selected(sql) {
            let described = self.described(&table).await;
            if let Some(d) = &described {
                keys = key_columns(d);
            }
            scan = scan_of(0, sql, table, index, described.as_ref());
        }
        Ok(Produced::Items {
            query,
            read,
            keys,
            scan,
        })
    }

    pub async fn run(&mut self, sql: &str, max_rows: usize) -> Result<StatementResult> {
        let started = Instant::now();
        let mut r = StatementResult {
            sql: sql.to_owned(),
            returns_rows: false,
            columns: vec![],
            rows: vec![],
            truncated: false,
            rows_affected: 0,
            elapsed_ms: 0,
        };
        let (capacity, query) = match self.produce(sql, max_rows).await? {
            Produced::Deleted { count, capacity } => {
                r.rows_affected = count;
                (capacity, false)
            }
            Produced::Items {
                query,
                read,
                keys,
                scan,
            } => {
                if let Some(scan) = scan.filter(|_| self.warn_scans) {
                    self.messages.push(("WARNING".into(), scan.warning()));
                }
                (r.columns, r.rows) = grid(sql, &read.items, keys, max_rows);
                r.returns_rows = query || !read.items.is_empty();
                r.truncated = read.truncated;
                // INSERT and UPDATE fail unless they change their one item.
                r.rows_affected = u64::from(!query && read.items.is_empty());
                (read.capacity, query)
            }
        };
        if let Some(units) = capacity {
            let kind = if query { "read" } else { "write" };
            let plural = if units == 1.0 { "" } else { "s" };
            self.messages.push((
                "INFO".into(),
                format!("Consumed {units} {kind} capacity unit{plural}"),
            ));
        }
        r.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(r)
    }

    /// The columns are only known once every item has been read, so the items are
    /// all held until then.
    pub async fn export<W: std::io::Write + Send>(
        &mut self,
        sql: &str,
        w: &mut ExportWriter<W>,
    ) -> Result<bool> {
        let Produced::Items {
            query,
            read: Read { items, .. },
            keys,
            ..
        } = self.produce(sql, usize::MAX).await?
        else {
            return Ok(false);
        };
        if !query && items.is_empty() {
            return Ok(false);
        }
        let (columns, _) = grid(sql, &items, keys, 0);
        let io = |e: std::io::Error| CoreError::io("writing the export", e);
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        w.columns(&names).map_err(io)?;
        for item in &items {
            let row: Vec<Typed> = columns
                .iter()
                .map(|c| match item.get(&c.name) {
                    Some(v) => Typed {
                        text: text(v),
                        json: json_text(v),
                    },
                    None => Typed {
                        text: None,
                        json: "null".into(),
                    },
                })
                .collect();
            w.typed_row(&row).map_err(io)?;
        }
        Ok(true)
    }
}

/// What a statement's pages returned.
#[derive(Default)]
struct Read {
    items: Vec<Item>,
    /// More items remain beyond `items`.
    truncated: bool,
    /// Capacity units consumed, when DynamoDB reports them.
    capacity: Option<f64>,
}

enum Produced {
    Deleted {
        count: u64,
        capacity: Option<f64>,
    },
    Items {
        query: bool,
        read: Read,
        keys: Vec<Column>,
        /// A `SELECT` that scans.
        scan: Option<Scan>,
    },
}

/// An empty `SELECT *` still has its keys as columns.
fn grid(
    sql: &str,
    items: &[Item],
    keys: Vec<Column>,
    max_rows: usize,
) -> (Vec<Column>, Vec<Vec<Option<String>>>) {
    let names: Vec<String> = keys.iter().map(|k| k.name.clone()).collect();
    let (mut columns, rows) = table_of(items, &names, max_rows);
    if items.is_empty() && selects_everything(sql) {
        columns = keys;
    }
    (columns, rows)
}

fn significant_tokens(sql: &str) -> Vec<Token> {
    tokenize(sql, Dialect::PartiQL)
        .into_iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect()
}

/// Whether a statement has a `RETURNING ALL|MODIFIED OLD|NEW *` clause. The word
/// alone isn't enough: it can be an attribute's name.
fn has_returning(sql: &str) -> bool {
    let word = |t: &Token| &sql[t.range.clone()];
    significant_tokens(sql).windows(2).any(|w| {
        word(&w[0]).eq_ignore_ascii_case("RETURNING")
            && ["ALL", "MODIFIED"]
                .iter()
                .any(|k| word(&w[1]).eq_ignore_ascii_case(k))
    })
}

/// A table that can't be described has no columns to complete; the reason is logged.
fn catalog_columns(table: &str, described: Result<TableDescription>) -> Vec<String> {
    match described {
        Ok(d) => model_of(table, &d, Ok(vec![]))
            .columns
            .into_iter()
            .map(|c| c.name)
            .collect(),
        Err(e) => {
            tracing::warn!("no columns to complete for {table}: {e}");
            vec![]
        }
    }
}

fn selects_everything(sql: &str) -> bool {
    let tokens = significant_tokens(sql);
    matches!(
        tokens.as_slice(),
        [select, star, ..] if sql[select.range.clone()].eq_ignore_ascii_case("SELECT")
            && &sql[star.range.clone()] == "*"
    )
}

/// The table a `SELECT` reads, and the index when it names one (`FROM "t"."index"`).
fn select_source(sql: &str) -> Option<(String, Option<String>)> {
    let tokens = significant_tokens(sql);
    let from = tokens.iter().position(|t| {
        t.kind == TokenKind::Keyword && sql[t.range.clone()].eq_ignore_ascii_case("FROM")
    })?;
    let table = name_of(sql, tokens.get(from + 1)?)?;
    let index = match tokens.get(from + 2..from + 4) {
        Some([dot, t]) if &sql[dot.range.clone()] == "." => name_of(sql, t),
        _ => None,
    };
    Some((table, index))
}

fn name_of(sql: &str, t: &Token) -> Option<String> {
    let text = &sql[t.range.clone()];
    match t.kind {
        TokenKind::QuotedIdentifier => {
            let inner = text.strip_prefix('"')?.strip_suffix('"')?;
            Some(inner.replace("\"\"", "\""))
        }
        TokenKind::Identifier | TokenKind::Keyword => Some(text.to_owned()),
        _ => None,
    }
}

/// Whether a `SELECT` reads its whole table or index: every `OR` branch of its
/// `WHERE` has to pin `partition_key` with `=` or `IN` for it not to. Without the
/// key, only a `SELECT` with no `WHERE` is known to scan.
fn scans(sql: &str, partition_key: Option<&str>) -> bool {
    let tokens = significant_tokens(sql);
    let is = |t: &Token, w: &str| sql[t.range.clone()].eq_ignore_ascii_case(w);
    let Some(at) = tokens
        .iter()
        .position(|t| t.kind == TokenKind::Keyword && is(t, "WHERE"))
    else {
        return true;
    };
    let Some(pk) = partition_key else {
        return false;
    };
    let mut condition = &tokens[at + 1..];
    if let Some(end) = condition.iter().position(|t| is(t, ";")) {
        condition = &condition[..end];
    }
    if let Some(end) = split_top(sql, condition, "ORDER").first() {
        condition = end;
    }
    !pins(sql, condition, pk)
}

fn pins(sql: &str, condition: &[Token], pk: &str) -> bool {
    split_top(sql, condition, "OR").iter().all(|branch| {
        split_top(sql, branch, "AND")
            .iter()
            .any(|term| pins_term(sql, term, pk))
    })
}

fn pins_term(sql: &str, term: &[Token], pk: &str) -> bool {
    let word = |t: &Token| &sql[t.range.clone()];
    let key = |t: &Token| name_of(sql, t).is_some_and(|n| n == pk);
    let value = |t: &Token| {
        matches!(
            t.kind,
            TokenKind::String | TokenKind::Number | TokenKind::Parameter
        )
    };
    match term {
        [_, inner @ .., _] if bracketed(sql, term, "(") => pins(sql, inner, pk),
        [a, eq, b] if word(eq) == "=" => (key(a) && value(b)) || (value(a) && key(b)),
        [a, op, list @ ..]
            if op.kind == TokenKind::Keyword && word(op).eq_ignore_ascii_case("IN") =>
        {
            key(a) && (bracketed(sql, list, "[") || bracketed(sql, list, "("))
        }
        _ => false,
    }
}

/// Whether `tokens` is one bracketed group opened by `open`: `(a = 1 AND b = 2)` or
/// `['a', 'b']`, not `(a) = (b)` or `['a'] = x`.
fn bracketed(sql: &str, tokens: &[Token], open: &str) -> bool {
    if tokens.first().is_none_or(|t| &sql[t.range.clone()] != open) {
        return false;
    }
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        match &sql[t.range.clone()] {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            return i == tokens.len() - 1;
        }
    }
    false
}

/// `tokens` split at each `on` keyword outside brackets. The `AND` of a `BETWEEN`
/// doesn't split.
fn split_top<'a>(sql: &str, tokens: &'a [Token], on: &str) -> Vec<&'a [Token]> {
    let mut parts = vec![];
    let (mut depth, mut start, mut between) = (0usize, 0, false);
    for (i, t) in tokens.iter().enumerate() {
        let w = &sql[t.range.clone()];
        match w {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            _ if w.eq_ignore_ascii_case("BETWEEN") => between = true,
            _ if t.kind == TokenKind::Keyword && w.eq_ignore_ascii_case(on) => {
                if on.eq_ignore_ascii_case("AND") && between {
                    between = false;
                } else {
                    parts.push(&tokens[start..i]);
                    start = i + 1;
                }
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

/// Keys first, then the other attributes by name. A column with several types is
/// typed `N/S`.
fn table_of(
    items: &[Item],
    keys: &[String],
    max_rows: usize,
) -> (Vec<Column>, Vec<Vec<Option<String>>>) {
    let mut names: Vec<String> = keys
        .iter()
        .filter(|k| items.iter().any(|i| i.contains_key(*k)))
        .cloned()
        .collect();
    let mut rest: BTreeSet<&str> = BTreeSet::new();
    for item in items {
        for name in item.keys() {
            if !keys.contains(name) {
                rest.insert(name);
            }
        }
    }
    names.extend(rest.into_iter().map(str::to_owned));
    let columns = names
        .iter()
        .map(|n| {
            let mut types: BTreeSet<&str> = items
                .iter()
                .filter_map(|i| i.get(n))
                .map(type_name)
                .collect();
            if types.len() > 1 {
                types.remove("NULL");
            }
            Column {
                name: n.clone(),
                type_name: types.into_iter().collect::<Vec<_>>().join("/"),
            }
        })
        .collect();
    let rows = items
        .iter()
        .take(max_rows)
        .map(|item| names.iter().map(|n| item.get(n).and_then(text)).collect())
        .collect();
    (columns, rows)
}

fn type_name(v: &AttributeValue) -> &'static str {
    match v {
        AttributeValue::S(_) => "S",
        AttributeValue::N(_) => "N",
        AttributeValue::B(_) => "B",
        AttributeValue::Bool(_) => "BOOL",
        AttributeValue::Null(_) => "NULL",
        AttributeValue::M(_) => "M",
        AttributeValue::L(_) => "L",
        AttributeValue::Ss(_) => "SS",
        AttributeValue::Ns(_) => "NS",
        AttributeValue::Bs(_) => "BS",
        _ => "?",
    }
}

/// A value as grid text: strings, numbers and booleans as themselves, binary as `0x…`
/// hex, maps and lists as JSON, sets as JSON arrays. NULL is `None`.
fn text(v: &AttributeValue) -> Option<String> {
    Some(match v {
        AttributeValue::S(s) => s.clone(),
        AttributeValue::N(n) => n.clone(),
        AttributeValue::B(b) => hex(b.as_ref()),
        AttributeValue::Bool(b) => b.to_string(),
        AttributeValue::Null(_) => return None,
        _ => {
            let mut out = String::new();
            json(v, &mut out);
            out
        }
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn json_text(v: &AttributeValue) -> String {
    let mut out = String::new();
    json(v, &mut out);
    out
}

fn json_string(s: &str, out: &mut String) {
    out.push_str(&serde_json::to_string(s).expect("a string serializes"));
}

fn json_array<T>(items: &[T], out: &mut String, each: impl Fn(&T, &mut String)) {
    out.push('[');
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        each(x, out);
    }
    out.push(']');
}

/// Numbers are written as DynamoDB has them, which keeps their precision.
fn json(v: &AttributeValue, out: &mut String) {
    match v {
        AttributeValue::S(s) => json_string(s, out),
        AttributeValue::N(n) => out.push_str(n),
        AttributeValue::B(b) => json_string(&hex(b.as_ref()), out),
        AttributeValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        AttributeValue::M(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_string(k, out);
                out.push(':');
                json(&m[k], out);
            }
            out.push('}');
        }
        AttributeValue::L(l) => json_array(l, out, json),
        AttributeValue::Ss(s) => json_array(s, out, |x, o| json_string(x, o)),
        AttributeValue::Ns(n) => json_array(n, out, |x, o| o.push_str(x)),
        AttributeValue::Bs(b) => json_array(b, out, |x, o| json_string(&hex(x.as_ref()), o)),
        _ => out.push_str("null"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_dynamodb::primitives::Blob;

    fn s(v: &str) -> AttributeValue {
        AttributeValue::S(v.into())
    }

    fn n(v: &str) -> AttributeValue {
        AttributeValue::N(v.into())
    }

    #[test]
    fn values_as_text() {
        assert_eq!(text(&s("hi")).as_deref(), Some("hi"));
        assert_eq!(
            text(&n("12345678901234567890.5")).as_deref(),
            Some("12345678901234567890.5")
        );
        assert_eq!(text(&AttributeValue::Bool(true)).as_deref(), Some("true"));
        assert_eq!(text(&AttributeValue::Null(true)), None);
        assert_eq!(
            text(&AttributeValue::B(Blob::new(vec![0xde, 0xad]))).as_deref(),
            Some("0xdead")
        );
        let map = AttributeValue::M(HashMap::from([
            (
                "b".into(),
                AttributeValue::L(vec![n("1"), s("x\"y"), AttributeValue::Null(true)]),
            ),
            ("a".into(), AttributeValue::Ss(vec!["p".into(), "q".into()])),
        ]));
        assert_eq!(
            text(&map).as_deref(),
            Some(r#"{"a":["p","q"],"b":[1,"x\"y",null]}"#)
        );
        assert_eq!(
            text(&AttributeValue::Ns(vec!["1".into(), "2.5".into()])).as_deref(),
            Some("[1,2.5]")
        );
    }

    #[test]
    fn items_as_a_grid() {
        let items = vec![
            HashMap::from([
                ("pk".into(), s("a")),
                ("z".into(), n("1")),
                ("m".into(), s("x")),
            ]),
            HashMap::from([("pk".into(), s("b")), ("z".into(), s("two"))]),
        ];
        let (columns, rows) = table_of(&items, &["pk".into()], 10);
        let cols: Vec<(&str, &str)> = columns
            .iter()
            .map(|c| (c.name.as_str(), c.type_name.as_str()))
            .collect();
        assert_eq!(cols, [("pk", "S"), ("m", "S"), ("z", "N/S")]);
        assert_eq!(
            rows,
            [
                vec![Some("a".into()), Some("x".into()), Some("1".into())],
                vec![Some("b".into()), None, Some("two".into())],
            ]
        );
        assert_eq!(table_of(&items, &[], 1).1.len(), 1);
    }

    #[test]
    fn an_attribute_that_is_only_null_is_typed_null() {
        let items = vec![
            HashMap::from([("note".into(), AttributeValue::Null(true))]),
            HashMap::from([("other".into(), s("x"))]),
        ];
        let (columns, _) = table_of(&items, &[], 10);
        let types: Vec<(&str, &str)> = columns
            .iter()
            .map(|c| (c.name.as_str(), c.type_name.as_str()))
            .collect();
        assert_eq!(types, [("note", "NULL"), ("other", "S")]);
    }

    #[test]
    fn keys_the_items_lack_are_left_out() {
        let items = vec![HashMap::from([("name".into(), s("x"))])];
        let (columns, rows) = table_of(&items, &["pk".into(), "sk".into()], 10);
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["name"]);
        assert_eq!(rows, [vec![Some("x".to_owned())]]);
    }

    #[test]
    fn a_select_scans_unless_it_pins_the_partition_key() {
        let pk = Some("pk");
        for keyed in [
            "SELECT * FROM t WHERE pk = 'a'",
            "SELECT * FROM t WHERE pk = ?",
            "SELECT * FROM t WHERE 'a' = pk AND n > 3",
            "SELECT * FROM t WHERE n BETWEEN 1 AND 2 AND \"pk\" = 1",
            "SELECT * FROM t WHERE pk IN ['a', 'b']",
            "SELECT * FROM t WHERE (pk = 'a' AND n > 1) OR pk = 'b'",
            "SELECT * FROM t WHERE pk = 'a' ORDER BY sk DESC",
            "SELECT * FROM t WHERE pk = 'a';",
        ] {
            assert!(!scans(keyed, pk), "{keyed}");
        }
        for scanning in [
            "SELECT * FROM t",
            "SELECT * FROM t WHERE n = 1",
            "SELECT * FROM t WHERE pk > 'a'",
            "SELECT * FROM t WHERE pk = n",
            "SELECT * FROM t WHERE pk = 'a' OR n = 1",
            "SELECT * FROM t WHERE NOT pk = 'a'",
            "SELECT * FROM t WHERE PK = 'a'",
            "SELECT * FROM t WHERE begins_with(pk, 'a')",
            "SELECT * FROM t WHERE pk IN ['a'] = false",
            "SELECT * FROM t WHERE pk IN ['a'] IS MISSING",
            "SELECT * FROM t WHERE 'a' = \"",
        ] {
            assert!(scans(scanning, pk), "{scanning}");
        }
        // Without the key, only a SELECT with no WHERE is known to scan.
        assert!(scans("SELECT * FROM t", None));
        assert!(!scans("SELECT * FROM t WHERE n = 1", None));
    }

    #[test]
    fn the_table_and_index_a_select_reads() {
        assert_eq!(
            selected(r#"SELECT * FROM "my-table"."by-date" WHERE pk = ?"#),
            Some(("my-table".into(), Some("by-date".into())))
        );
        assert_eq!(
            selected("select a from Orders"),
            Some(("Orders".into(), None))
        );
        assert_eq!(selected("UPDATE t SET a = 1 WHERE pk = 'x'"), None);
        assert_eq!(selected("SELECT * FROM \""), None);
        assert!(selects_everything("select * from t"));
        assert!(!selects_everything("SELECT a, * FROM t"));
    }

    #[test]
    fn the_partition_key_of_a_table_or_its_index() {
        use aws_sdk_dynamodb::types::{
            GlobalSecondaryIndexDescription, LocalSecondaryIndexDescription,
        };
        let k = |name: &str, kind: KeyType| {
            KeySchemaElement::builder()
                .attribute_name(name)
                .key_type(kind)
                .build()
                .unwrap()
        };
        let d = TableDescription::builder()
            .key_schema(k("sk", KeyType::Range))
            .key_schema(k("pk", KeyType::Hash))
            .global_secondary_indexes(
                GlobalSecondaryIndexDescription::builder()
                    .index_name("by-owner")
                    .key_schema(k("owner", KeyType::Hash))
                    .build(),
            )
            .local_secondary_indexes(
                LocalSecondaryIndexDescription::builder()
                    .index_name("by-date")
                    .key_schema(k("pk", KeyType::Hash))
                    .key_schema(k("date", KeyType::Range))
                    .build(),
            )
            .build();
        assert_eq!(partition_key(&d, None).as_deref(), Some("pk"));
        assert_eq!(
            partition_key(&d, Some("by-owner")).as_deref(),
            Some("owner")
        );
        assert_eq!(partition_key(&d, Some("by-date")).as_deref(), Some("pk"));
        assert_eq!(partition_key(&d, Some("missing")), None);

        let sql = r#"SELECT * FROM "t"."by-owner" WHERE pk = 'a'"#;
        let (table, index) = selected(sql).unwrap();
        let scan = scan_of(0, sql, table, index, Some(&d)).unwrap();
        assert_eq!(scan.partition_key.as_deref(), Some("owner"));
        let sql = r#"SELECT * FROM "t"."by-owner" WHERE owner = 'x'"#;
        let (table, index) = selected(sql).unwrap();
        assert!(scan_of(0, sql, table, index, Some(&d)).is_none());
    }

    #[test]
    fn a_returning_clause_not_an_attribute_named_returning() {
        assert!(has_returning(
            "DELETE FROM t WHERE pk = 'a' RETURNING ALL OLD *"
        ));
        assert!(has_returning(
            "delete from t where pk = 'a' returning modified old *"
        ));
        assert!(!has_returning(
            "DELETE FROM t WHERE pk = 'missing' AND returning = 1"
        ));
        assert!(!has_returning(r#"DELETE FROM t WHERE "returning" = 'ALL'"#));
    }

    #[test]
    fn a_refused_sample_is_said_in_the_comment() {
        let d = TableDescription::builder()
            .key_schema(
                KeySchemaElement::builder()
                    .attribute_name("pk")
                    .key_type(KeyType::Hash)
                    .build()
                    .unwrap(),
            )
            .item_count(3)
            .build();
        let t = model_of(
            "t",
            &d,
            Err(CoreError::Database("AccessDeniedException".into())),
        );
        assert_eq!(
            t.comment.as_deref(),
            Some(
                "Provisioned, about 3 items. Only the declared attributes show: no items could \
                 be read (AccessDeniedException)"
            )
        );
        let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["pk"]);

        let sample = vec![HashMap::from([("pk".into(), s("a")), ("x".into(), n("1"))])];
        let t = model_of("t", &d, Ok(sample));
        assert_eq!(t.comment.as_deref(), Some("Provisioned, about 3 items"));
        let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["pk", "x"]);
    }

    #[test]
    fn only_a_local_endpoint_gets_stand_in_credentials() {
        for local in [
            "http://localhost:8000",
            "http://127.0.0.1:8000",
            "http://127.1.2.3",
            "http://[::1]:8000",
        ] {
            assert!(is_local(local), "{local}");
        }
        for remote in [
            "https://dynamodb-fips.us-east-1.amazonaws.com",
            "https://vpce-1a2b.dynamodb.eu-west-2.vpce.amazonaws.com",
            "http://10.0.0.5:8000",
            "http://localhost.example.com",
            "not a url",
        ] {
            assert!(!is_local(remote), "{remote}");
        }
    }

    #[test]
    fn keys_in_order() {
        let k = |name: &str, kind: KeyType| {
            KeySchemaElement::builder()
                .attribute_name(name)
                .key_type(kind)
                .build()
                .unwrap()
        };
        let keys = key_names(&[k("sk", KeyType::Range), k("pk", KeyType::Hash)]);
        assert_eq!(keys, ["pk", "sk"]);
        assert_eq!(key_text(&keys), "partition key pk, sort key sk");
    }
}
