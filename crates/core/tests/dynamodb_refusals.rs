//! What a DynamoDB connection shows when the account refuses some calls: a local
//! server stands in for DynamoDB, refusing DescribeTable or Scan.
#![cfg(feature = "dynamodb")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use datadrop_core::command::Scan;
use datadrop_core::{AwsTarget, Client, Command, ConfigDir, Driver, Output, Profile};

const DESCRIBED: &str = r#"{"Table":{"TableName":"t","ItemCount":1,
  "KeySchema":[{"AttributeName":"pk","KeyType":"HASH"}],
  "AttributeDefinitions":[{"AttributeName":"pk","AttributeType":"S"}]}}"#;

/// A server with one table, `t`, holding one item; `refused` names the operations it
/// answers with AccessDeniedException.
fn fake_dynamodb(refused: &'static [&'static str]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut length, mut operation) = (0, String::new());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                if let Some(v) = line.split("DynamoDB_20120810.").nth(1) {
                    operation = v.trim().to_owned();
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let (status, reply) = if refused.contains(&operation.as_str()) {
                (
                    "400 Bad Request",
                    format!(
                        r#"{{"__type":"com.amazonaws.dynamodb.v20120810#AccessDeniedException","message":"no {operation}"}}"#
                    ),
                )
            } else {
                let reply = match operation.as_str() {
                    "ListTables" => r#"{"TableNames":["t"]}"#,
                    "DescribeTable" => DESCRIBED,
                    "ExecuteStatement" => r#"{"Items":[{"pk":{"S":"a"},"x":{"N":"1"}}]}"#,
                    "Scan" => r#"{"Items":[{"pk":{"S":"a"},"x":{"N":"1"}}],"Count":1}"#,
                    _ => "{}",
                };
                ("200 OK", reply.to_owned())
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/x-amz-json-1.0\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    endpoint
}

async fn client_for(dir: &std::path::Path, name: &str, endpoint: String) -> Client {
    let client = Client::new(&ConfigDir::new(dir.join(name)));
    client
        .execute(Command::ProfileSave {
            profile: Profile {
                name: "t".into(),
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
    client
}

#[tokio::test]
async fn refused_calls_are_said_not_hidden() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("aws"), "").unwrap();
    // SAFETY: this test binary has this one test, and sets these before any thread
    // that reads the environment starts. They keep `~/.aws` out of it.
    unsafe {
        std::env::set_var("AWS_CONFIG_FILE", dir.path().join("aws"));
        std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", dir.path().join("aws"));
        for v in ["AWS_PROFILE", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] {
            std::env::remove_var(v);
        }
    }

    // No DescribeTable: results come without the keys first, saying why, and
    // completion has the table without its columns. With no WHERE, it still scans.
    let c = client_for(dir.path(), "no-describe", fake_dynamodb(&["DescribeTable"])).await;
    let Output::Query(q) = c
        .execute(Command::Query {
            profile: "t".into(),
            sql: "SELECT * FROM \"t\"".into(),
            session: None,
            max_rows: Some(10),
            autocommit: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(q.error.is_none(), "{:?}", q.error);
    let names: Vec<&str> = q.results[0]
        .columns
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, ["pk", "x"]);
    let said: Vec<(&str, &str)> = q
        .messages
        .iter()
        .map(|m| (m.severity.as_str(), m.text.as_str()))
        .collect();
    assert_eq!(
        said,
        [
            (
                "WARNING",
                "t's keys couldn't be looked up, so they aren't listed first: \
                 AccessDeniedException: no DescribeTable"
            ),
            (
                "WARNING",
                "Scans t: DynamoDB can read every item to find the results. Set its \
                 partition key with = or IN in the WHERE to read only that key's items."
            )
        ]
    );
    // Whether a query scans can't be told without the keys, and that's said.
    let Output::Scans { scans } = c
        .execute(Command::Scans {
            profile: "t".into(),
            sql: "SELECT * FROM t WHERE x = 1".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        scans,
        [Scan {
            statement: 0,
            table: "t".into(),
            index: None,
            partition_key: None,
            unknown: Some("AccessDeniedException: no DescribeTable".into()),
        }]
    );
    let Output::Catalog(catalog) = c
        .execute(Command::Catalog {
            profile: "t".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(catalog.tables.len(), 1);
    assert!(catalog.tables[0].columns.is_empty());

    // No Scan: the declared attributes, and the explorer says why there are no more.
    let c = client_for(dir.path(), "no-scan", fake_dynamodb(&["Scan"])).await;
    let Output::Columns { columns, .. } = c
        .execute(Command::Columns {
            profile: "t".into(),
            schema: None,
            table: "t".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["pk"]);
    let Output::Schema(m) = c
        .execute(Command::Schema {
            profile: "t".into(),
            schema: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        m.table("t").unwrap().comment.as_deref(),
        Some(
            "Provisioned, about 1 item. Only the declared attributes show: no items could \
             be read (AccessDeniedException: no Scan)"
        )
    );
}
