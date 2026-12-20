//! Against DynamoDB Local: set `DATADROP_TEST_DYNAMODB_ENDPOINT` (e.g.
//! `http://127.0.0.1:8000`). Without it these tests pass without doing anything.
#![cfg(feature = "dynamodb")]

use aws_sdk_dynamodb::Client as Aws;
use aws_sdk_dynamodb::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
    KeyType, Projection, ProjectionType, PutRequest, ScalarAttributeType, WriteRequest,
};
use aws_smithy_http_client::tls;
use datadrop_core::command::Scan;
use datadrop_core::{AwsTarget, Client, Command, ConfigDir, Driver, Output, Profile, QueryOutput};

struct Db {
    client: Client,
    aws: Aws,
    _dir: tempfile::TempDir,
}

/// A client with a profile "test" for DynamoDB Local, and a fresh table `name` keyed
/// by `pk` (S) and `sk` (N), with an index on `owner`.
async fn setup(name: &str) -> Option<Db> {
    let Ok(endpoint) = std::env::var("DATADROP_TEST_DYNAMODB_ENDPOINT") else {
        eprintln!("DATADROP_TEST_DYNAMODB_ENDPOINT isn't set; skipping");
        return None;
    };
    let http = aws_smithy_http_client::Builder::new()
        .tls_provider(tls::Provider::Rustls(
            tls::rustls_provider::CryptoMode::Ring,
        ))
        .build_https();
    let aws = Aws::from_conf(
        aws_sdk_dynamodb::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .http_client(http)
            .region(Region::new("us-east-1"))
            .endpoint_url(&endpoint)
            .credentials_provider(Credentials::new("local", "local", None, None, "test"))
            .build(),
    );
    let _ = aws.delete_table().table_name(name).send().await;
    let key = |n: &str, k: KeyType| {
        KeySchemaElement::builder()
            .attribute_name(n)
            .key_type(k)
            .build()
            .unwrap()
    };
    let attr = |n: &str, t: ScalarAttributeType| {
        AttributeDefinition::builder()
            .attribute_name(n)
            .attribute_type(t)
            .build()
            .unwrap()
    };
    aws.create_table()
        .table_name(name)
        .billing_mode(BillingMode::PayPerRequest)
        .key_schema(key("pk", KeyType::Hash))
        .key_schema(key("sk", KeyType::Range))
        .attribute_definitions(attr("pk", ScalarAttributeType::S))
        .attribute_definitions(attr("sk", ScalarAttributeType::N))
        .attribute_definitions(attr("owner", ScalarAttributeType::S))
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("by-owner")
                .key_schema(key("owner", KeyType::Hash))
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::All)
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(&ConfigDir::new(dir.path()));
    client
        .execute(Command::ProfileSave {
            profile: Profile {
                name: "test".into(),
                driver: Driver::DynamoDb,
                aws: Some(AwsTarget {
                    region: "us-east-1".into(),
                    endpoint,
                    ..AwsTarget::default()
                }),
                ..Profile::default()
            },
            previous_name: None,
            overwrite: true,
        })
        .await
        .unwrap();
    Some(Db {
        client,
        aws,
        _dir: dir,
    })
}

async fn run(client: &Client, sql: &str, max_rows: usize) -> QueryOutput {
    match client
        .execute(Command::Query {
            profile: "test".into(),
            sql: sql.into(),
            session: Some("tab".into()),
            max_rows: Some(max_rows),
            autocommit: None,
        })
        .await
        .unwrap()
    {
        Output::Query(q) => q,
        o => panic!("{o:?}"),
    }
}

fn ok(q: QueryOutput) -> QueryOutput {
    assert!(q.error.is_none(), "query failed: {:?}", q.error);
    q
}

#[tokio::test]
async fn queries_values_and_limits() {
    let Some(db) = setup("dd_queries").await else {
        return;
    };
    let c = &db.client;
    let Output::Connected { server_version, .. } = c
        .execute(Command::ProfileTest {
            name: "test".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(server_version, "Amazon DynamoDB");

    let q = ok(run(
        c,
        "INSERT INTO \"dd_queries\" VALUE {'pk': 'a', 'sk': 1, 'name': 'tab\there', \
         'tags': <<'p', 'q'>>, 'doc': {'n': 1.5, 'l': [1, 'two', null]}, 'ok': true, \
         'gone': null}",
        100,
    )
    .await);
    assert_eq!(q.results[0].rows_affected, 1);
    assert!(!q.results[0].returns_rows);

    let q = ok(run(c, "SELECT * FROM \"dd_queries\" WHERE pk = 'a'", 100).await);
    let r = &q.results[0];
    let cols: Vec<(&str, &str)> = r
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.type_name.as_str()))
        .collect();
    assert_eq!(
        cols,
        [
            ("pk", "S"),
            ("sk", "N"),
            ("doc", "M"),
            ("gone", "NULL"),
            ("name", "S"),
            ("ok", "BOOL"),
            ("tags", "SS"),
        ]
    );
    let row: Vec<Option<&str>> = r.rows[0].iter().map(|v| v.as_deref()).collect();
    assert_eq!(
        row,
        [
            Some("a"),
            Some("1"),
            Some(r#"{"l":[1,"two",null],"n":1.5}"#),
            None,
            Some("tab\there"),
            Some("true"),
            Some(r#"["p","q"]"#),
        ]
    );

    // A SELECT that finds nothing still has the key columns, typed, so an item can
    // be added in the grid.
    let q = ok(run(c, "SELECT * FROM \"dd_queries\" WHERE pk = 'none'", 100).await);
    assert!(q.results[0].returns_rows);
    assert!(q.results[0].rows.is_empty());
    let columns: Vec<(&str, &str)> = q.results[0]
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.type_name.as_str()))
        .collect();
    assert_eq!(columns, [("pk", "S"), ("sk", "N")]);

    // The row limit.
    let mut puts = vec![];
    for i in 0..150 {
        puts.push(
            WriteRequest::builder()
                .put_request(
                    PutRequest::builder()
                        .item("pk", AttributeValue::S("many".into()))
                        .item("sk", AttributeValue::N(i.to_string()))
                        .build()
                        .unwrap(),
                )
                .build(),
        );
    }
    for chunk in puts.chunks(25) {
        db.aws
            .batch_write_item()
            .request_items("dd_queries", chunk.to_vec())
            .send()
            .await
            .unwrap();
    }
    let q = ok(run(c, "SELECT * FROM \"dd_queries\" WHERE pk = 'many'", 100).await);
    assert_eq!(q.results[0].rows.len(), 100);
    assert!(q.results[0].truncated);
    let q = ok(run(c, "SELECT sk FROM \"dd_queries\" WHERE pk = 'many'", 1000).await);
    assert_eq!(q.results[0].rows.len(), 150);
    assert!(!q.results[0].truncated);

    // Changes, and errors.
    ok(run(
        c,
        "UPDATE \"dd_queries\" SET \"name\" = 'renamed' WHERE pk = 'a' AND sk = 1",
        100,
    )
    .await);
    let q = ok(run(c, "SELECT \"name\" FROM \"dd_queries\" WHERE pk = 'a'", 100).await);
    assert_eq!(q.results[0].rows[0][0].as_deref(), Some("renamed"));
    ok(run(
        c,
        "DELETE FROM \"dd_queries\" WHERE pk = 'a' AND sk = 1",
        100,
    )
    .await);
    let q = run(c, "SELECT * FROM \"nope\"", 100).await;
    assert!(q.error.is_some());
}

#[tokio::test]
async fn browsing() {
    let Some(db) = setup("dd_browse").await else {
        return;
    };
    let c = &db.client;
    ok(run(
        c,
        "INSERT INTO \"dd_browse\" VALUE {'pk': 'a', 'sk': 1, 'owner': 'me', 'colour': 'red'}",
        100,
    )
    .await);

    let Output::Schemas { schemas } = c
        .execute(Command::Schemas {
            profile: "test".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(schemas, [datadrop_core::DYNAMODB_SCHEMA]);

    let Output::Tables { tables, .. } = c
        .execute(Command::Tables {
            profile: "test".into(),
            schema: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(tables.iter().any(|t| t.name == "dd_browse"));

    let Output::Schema(m) = c
        .execute(Command::Schema {
            profile: "test".into(),
            schema: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let t = m.table("dd_browse").unwrap();
    let cols: Vec<(&str, &str, bool)> = t
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.data_type.as_str(), c.comment.is_some()))
        .collect();
    assert_eq!(
        cols,
        [
            ("pk", "S", false),
            ("sk", "N", false),
            ("owner", "S", false),
            ("colour", "S", true),
        ]
    );
    assert_eq!(t.primary_key().unwrap().columns, ["pk", "sk"]);
    assert_eq!(t.indexes[0].name, "by-owner");
    assert_eq!(t.indexes[0].columns, ["owner"]);
    assert!(t.comment.as_deref().unwrap().starts_with("On-demand"));

    let Output::Columns { columns, .. } = c
        .execute(Command::Columns {
            profile: "test".into(),
            schema: None,
            table: "dd_browse".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let cols: Vec<(&str, &str, bool)> = columns
        .iter()
        .map(|c| (c.name.as_str(), c.data_type.as_str(), c.primary_key))
        .collect();
    assert_eq!(
        cols,
        [
            ("pk", "S", true),
            ("sk", "N", true),
            ("owner", "S", false),
            ("colour", "S (sampled)", false),
        ]
    );

    let Output::Catalog(cat) = c
        .execute(Command::Catalog {
            profile: "test".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    // Autocompletion reads no items: the keys and the declared attributes.
    let t = cat.tables.iter().find(|t| t.name == "dd_browse").unwrap();
    assert_eq!(t.columns, ["pk", "sk", "owner"]);
}

#[tokio::test]
async fn export_holds_every_attribute() {
    let Some(db) = setup("dd_export").await else {
        return;
    };
    let c = &db.client;
    ok(run(
        c,
        "INSERT INTO \"dd_export\" VALUE {'pk': 'a', 'sk': 1, 'x': 'one'}",
        100,
    )
    .await);
    ok(run(
        c,
        "INSERT INTO \"dd_export\" VALUE {'pk': 'a', 'sk': 2, 'y': 2}",
        100,
    )
    .await);
    let path = db._dir.path().join("out.csv");
    c.execute(Command::Export {
        profile: "test".into(),
        sql: "SELECT * FROM \"dd_export\" WHERE pk = 'a'".into(),
        path: path.clone(),
        format: None,
        session: None,
    })
    .await
    .unwrap();
    let csv = std::fs::read_to_string(&path).unwrap();
    assert_eq!(csv.replace("\r\n", "\n"), "pk,sk,x,y\na,1,one,\na,2,,2\n");

    // JSON keeps DynamoDB's types; a missing attribute is null.
    ok(run(
        c,
        "INSERT INTO \"dd_export\" VALUE {'pk': 'b', 'sk': 1, 'doc': {'ok': true, 'l': [1.5]}}",
        100,
    )
    .await);
    ok(run(
        c,
        "INSERT INTO \"dd_export\" VALUE {'pk': 'b', 'sk': 2}",
        100,
    )
    .await);
    let path = db._dir.path().join("out.json");
    c.execute(Command::Export {
        profile: "test".into(),
        sql: "SELECT * FROM \"dd_export\" WHERE pk = 'b'".into(),
        path: path.clone(),
        format: None,
        session: None,
    })
    .await
    .unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        json,
        serde_json::json!([
            {"pk": "b", "sk": 1, "doc": {"l": [1.5], "ok": true}},
            {"pk": "b", "sk": 2, "doc": null}
        ])
    );
}

fn refused(r: datadrop_core::Result<Output>, what: &str) {
    match r {
        Err(datadrop_core::CoreError::Invalid(m)) => {
            assert_eq!(m, format!("DataDrop doesn't support {what} for DynamoDB"))
        }
        r => panic!("{what} should be refused for DynamoDB, got {r:?}"),
    }
}

#[tokio::test]
async fn relational_commands_are_refused() {
    let Some(db) = setup("dd_refused").await else {
        return;
    };
    let c = &db.client;
    let Output::Schema(m) = c
        .execute(Command::Schema {
            profile: "test".into(),
            schema: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let table = m.table("dd_refused").unwrap().clone();
    let csv = db._dir.path().join("rows.csv");
    std::fs::write(&csv, "pk,sk\nx,1\n").unwrap();

    let ddl = c
        .execute(Command::Ddl {
            profile: "test".into(),
            schema: None,
            kind: datadrop_core::ObjectKind::Table,
            name: "dd_refused".into(),
        })
        .await;
    refused(ddl, "DDL");
    let diff = c
        .execute(Command::SchemaDiff {
            source_profile: "test".into(),
            source_schema: None,
            target_profile: "test".into(),
            target_schema: None,
            apply: false,
        })
        .await;
    refused(diff, "schema diffs");
    let alter = c
        .execute(Command::AlterTable {
            profile: "test".into(),
            edit: datadrop_core::diff::TableEdit {
                schema: datadrop_core::DYNAMODB_SCHEMA.into(),
                old: Some(table.clone()),
                new: table,
                renamed_columns: vec![],
            },
            apply: false,
        })
        .await;
    refused(alter, "the table editor");
    let import = c
        .execute(Command::Import {
            profile: "test".into(),
            schema: None,
            table: "dd_refused".into(),
            path: csv,
            format: None,
            header: true,
            empty_as_null: true,
            columns: None,
        })
        .await;
    refused(import, "import");
    for analyze in [false, true] {
        let plan = c
            .execute(Command::Explain {
                profile: "test".into(),
                sql: "UPDATE \"dd_refused\" SET a = 1 WHERE pk = 'x' AND sk = 1".into(),
                analyze,
                session: None,
            })
            .await;
        refused(plan, "query plans");
    }
    let tx = c
        .execute(Command::Transaction {
            profile: "test".into(),
            session: "tab".into(),
            action: datadrop_core::command::TransactionAction::Commit,
        })
        .await;
    refused(tx, "transactions");
}

#[tokio::test]
async fn manual_commit_is_ignored() {
    let Some(db) = setup("dd_manual").await else {
        return;
    };
    let q = db
        .client
        .execute(Command::Query {
            profile: "test".into(),
            sql: "SELECT * FROM \"dd_manual\"".into(),
            session: Some("tab".into()),
            max_rows: Some(10),
            autocommit: Some(false),
        })
        .await
        .unwrap();
    let Output::Query(q) = q else { panic!() };
    let q = ok(q);
    assert!(!q.in_transaction);
}

#[tokio::test]
async fn deletes_count_what_they_removed() {
    let Some(db) = setup("dd_deletes").await else {
        return;
    };
    let c = &db.client;
    ok(run(
        c,
        "INSERT INTO \"dd_deletes\" VALUE {'pk': 'a', 'sk': 1}",
        10,
    )
    .await);
    let q = ok(run(
        c,
        "DELETE FROM \"dd_deletes\" WHERE pk = 'zzz' AND sk = 9",
        10,
    )
    .await);
    assert_eq!(q.results[0].rows_affected, 0);
    assert!(!q.results[0].returns_rows);
    let q = ok(run(
        c,
        "DELETE FROM \"dd_deletes\" WHERE pk = 'a' AND sk = 1 -- the one",
        10,
    )
    .await);
    assert_eq!(q.results[0].rows_affected, 1);
    assert!(!q.results[0].returns_rows);

    // Asked for, the old item is the result.
    ok(run(
        c,
        "INSERT INTO \"dd_deletes\" VALUE {'pk': 'b', 'sk': 2}",
        10,
    )
    .await);
    let q = ok(run(
        c,
        "DELETE FROM \"dd_deletes\" WHERE pk = 'b' AND sk = 2 RETURNING ALL OLD *",
        10,
    )
    .await);
    assert!(q.results[0].returns_rows);
    assert_eq!(
        q.results[0].rows,
        [vec![Some("b".into()), Some("2".into())]]
    );
}

#[tokio::test]
async fn results_span_pages() {
    let Some(db) = setup("dd_pages").await else {
        return;
    };
    // About 2MB: DynamoDB pages at 1MB.
    let pad = "x".repeat(7000);
    let mut puts = vec![];
    for i in 0..300 {
        puts.push(
            WriteRequest::builder()
                .put_request(
                    PutRequest::builder()
                        .item("pk", AttributeValue::S("p".into()))
                        .item("sk", AttributeValue::N(i.to_string()))
                        .item("pad", AttributeValue::S(pad.clone()))
                        .build()
                        .unwrap(),
                )
                .build(),
        );
    }
    for chunk in puts.chunks(25) {
        db.aws
            .batch_write_item()
            .request_items("dd_pages", chunk.to_vec())
            .send()
            .await
            .unwrap();
    }
    let sql = "SELECT pk, sk FROM \"dd_pages\" WHERE pk = 'p'";
    let q = ok(run(&db.client, sql, 1000).await);
    assert_eq!(q.results[0].rows.len(), 300);
    assert!(!q.results[0].truncated);
    let q = ok(run(&db.client, "SELECT * FROM \"dd_pages\" WHERE pk = 'p'", 200).await);
    assert_eq!(q.results[0].rows.len(), 200);
    assert!(q.results[0].truncated);
}

#[tokio::test]
async fn stop_and_carry_on() {
    let Some(db) = setup("dd_stop").await else {
        return;
    };
    let c = &db.client;
    ok(run(c, "INSERT INTO \"dd_stop\" VALUE {'pk': 'a', 'sk': 1}", 10).await);
    let stopped = c
        .execute_cancellable(
            Command::Query {
                profile: "test".into(),
                sql: "SELECT * FROM \"dd_stop\"".into(),
                session: Some("tab".into()),
                max_rows: Some(10),
                autocommit: None,
            },
            &{
                let t = datadrop_core::CancellationToken::new();
                t.cancel();
                t
            },
        )
        .await
        .unwrap();
    let Output::Query(q) = stopped else { panic!() };
    assert!(q.cancelled);
    let q = ok(run(c, "SELECT * FROM \"dd_stop\"", 10).await);
    assert_eq!(q.results[0].rows.len(), 1);
}

async fn scans(client: &Client, sql: &str) -> Vec<Scan> {
    match client
        .execute(Command::Scans {
            profile: "test".into(),
            sql: sql.into(),
        })
        .await
        .unwrap()
    {
        Output::Scans { scans } => scans,
        o => panic!("{o:?}"),
    }
}

fn warnings(q: &QueryOutput) -> Vec<&str> {
    q.messages
        .iter()
        .filter(|m| m.severity == "WARNING")
        .map(|m| m.text.as_str())
        .collect()
}

#[tokio::test]
async fn scans_are_warned_about() {
    let Some(db) = setup("dd_scans").await else {
        return;
    };
    let c = &db.client;
    assert_eq!(scans(c, "SELECT * FROM dd_scans WHERE pk = 'a'").await, []);
    assert_eq!(
        scans(
            c,
            "SELECT * FROM dd_scans WHERE sk = 1;\n\
             SELECT * FROM \"dd_scans\".\"by-owner\" WHERE owner = 'x';\n\
             SELECT * FROM \"dd_scans\".\"by-owner\" WHERE pk = 'a'"
        )
        .await,
        [
            Scan {
                statement: 0,
                table: "dd_scans".into(),
                index: None,
                partition_key: Some("pk".into()),
                unknown: None,
            },
            Scan {
                statement: 2,
                table: "dd_scans".into(),
                index: Some("by-owner".into()),
                partition_key: Some("owner".into()),
                unknown: None,
            },
        ]
    );
    assert_eq!(
        scans(c, "INSERT INTO dd_scans VALUE {'pk': 'a', 'sk': 1}").await,
        []
    );

    let q = ok(run(c, "SELECT * FROM dd_scans WHERE sk = 1", 10).await);
    assert_eq!(
        warnings(&q),
        [
            "Scans dd_scans: DynamoDB can read every item to find the results. Set its \
          partition key, pk, with = or IN in the WHERE to read only that key's items."
        ]
    );
    let q = ok(run(c, "SELECT * FROM dd_scans WHERE pk = 'a'", 10).await);
    assert_eq!(warnings(&q), Vec::<&str>::new());

    // Turned off for the connection: no scans reported, and no warning.
    let Output::Profile { mut profile } = c
        .execute(Command::ProfileGet {
            name: "test".into(),
            show_password: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    profile.aws.as_mut().unwrap().skip_scan_warning = true;
    c.execute(Command::ProfileSave {
        profile,
        previous_name: Some("test".into()),
        overwrite: true,
    })
    .await
    .unwrap();
    assert_eq!(scans(c, "SELECT * FROM dd_scans").await, []);
    let q = ok(run(c, "SELECT * FROM dd_scans", 10).await);
    assert_eq!(warnings(&q), Vec::<&str>::new());
}

async fn apply(client: &Client, statements: Vec<String>) -> datadrop_core::Result<Output> {
    client
        .execute(Command::ApplyEdits {
            profile: "test".into(),
            statements,
        })
        .await
}

/// Each item's attributes as grid text, by name.
async fn items(client: &Client, table: &str) -> Vec<Vec<(String, Option<String>)>> {
    let q = ok(run(client, &format!("SELECT * FROM \"{table}\""), 100).await);
    let r = &q.results[0];
    let mut items: Vec<Vec<(String, Option<String>)>> = r
        .rows
        .iter()
        .map(|row| {
            r.columns
                .iter()
                .zip(row)
                .filter(|(_, v)| v.is_some())
                .map(|(c, v)| (c.name.clone(), v.clone()))
                .collect()
        })
        .collect();
    items.sort();
    items
}

fn attrs(pairs: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), Some((*v).into())))
        .collect()
}

#[tokio::test]
async fn grid_edits_save_together() {
    use datadrop_core::edit::{self, Edits};
    use std::collections::BTreeMap;

    let Some(db) = setup("dd_edits").await else {
        return;
    };
    let c = &db.client;
    for item in [
        "{'pk': 'a', 'sk': 1, 'note': 'x', 'doc': {'n': [1, 'two']}, 'qty': 3}",
        "{'pk': 'b', 'sk': 2, 'note': 'y'}",
    ] {
        ok(run(c, &format!("INSERT INTO \"dd_edits\" VALUE {item}"), 1).await);
    }
    let q = ok(run(c, "SELECT * FROM \"dd_edits\" WHERE pk IN ['a', 'b']", 100).await);
    let r = &q.results[0];
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let row = |pk: &str| {
        r.rows
            .iter()
            .position(|row| row[0].as_deref() == Some(pk))
            .unwrap()
    };

    let mut e = Edits::default();
    e.cells.insert((row("a"), col("note")), Some("it's".into()));
    e.cells.insert(
        (row("a"), col("doc")),
        Some(r#"{"n": [2], "m": {"t": true}}"#.into()),
    );
    e.cells.insert((row("a"), col("qty")), None);
    e.deleted.insert(row("b"));
    e.inserted.push(BTreeMap::from([
        (col("pk"), Some("c".into())),
        (col("sk"), Some("3".into())),
        (col("qty"), Some("7".into())),
    ]));
    let key = ["pk".to_owned(), "sk".to_owned()];
    let statements = edit::partiql_statements("dd_edits", &key, &r.columns, &r.rows, &e).unwrap();
    match apply(c, statements).await.unwrap() {
        Output::EditsApplied { statements } => assert_eq!(statements, 3),
        o => panic!("{o:?}"),
    }
    assert_eq!(
        items(c, "dd_edits").await,
        [
            attrs(&[
                ("pk", "a"),
                ("sk", "1"),
                ("doc", r#"{"m":{"t":true},"n":[2]}"#),
                ("note", "it's"),
            ]),
            attrs(&[("pk", "c"), ("sk", "3"), ("qty", "7")]),
        ]
    );

    // An item changed or added meanwhile saves nothing, and says which statement.
    let before = items(c, "dd_edits").await;
    let gone = apply(
        c,
        vec![
            "UPDATE \"dd_edits\" SET \"note\" = 'z' WHERE \"pk\" = 'a' AND \"sk\" = 1".into(),
            "UPDATE \"dd_edits\" SET \"note\" = 'z' WHERE \"pk\" = 'b' AND \"sk\" = 2".into(),
        ],
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        gone.contains("statement 2") && gone.contains("no longer exists"),
        "{gone}"
    );
    let exists = apply(
        c,
        vec!["INSERT INTO \"dd_edits\" VALUE {'pk': 'c', 'sk': 3}".into()],
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        exists.contains("statement 1") && exists.contains("already exists"),
        "{exists}"
    );
    assert_eq!(items(c, "dd_edits").await, before);
}
