//! The capacity a DynamoDB statement consumed. DynamoDB Local doesn't report it, so a
//! local server stands in for DynamoDB, answering a query in two pages.
#![cfg(feature = "dynamodb")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use datadrop_core::{AwsTarget, Client, Command, ConfigDir, Driver, Output, Profile};

const DESCRIBED: &str = r#"{"Table":{"TableName":"t",
  "KeySchema":[{"AttributeName":"pk","KeyType":"HASH"}],
  "AttributeDefinitions":[{"AttributeName":"pk","AttributeType":"S"}]}}"#;

/// A server with one table, `t`. ExecuteStatement reports capacity only when asked
/// for it, as DynamoDB does: 1.5 units for a query's first page, 0.5 for its second,
/// and 1 for a write.
fn fake_dynamodb() -> String {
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
            let body = String::from_utf8_lossy(&body);
            let capacity = |units: &str| {
                if body.contains(r#""ReturnConsumedCapacity":"TOTAL""#) {
                    format!(r#","ConsumedCapacity":{{"TableName":"t","CapacityUnits":{units}}}"#)
                } else {
                    String::new()
                }
            };
            let reply = match operation.as_str() {
                "ListTables" => r#"{"TableNames":["t"]}"#.to_owned(),
                "DescribeTable" => DESCRIBED.to_owned(),
                "ExecuteStatement" if body.contains("DELETE") => {
                    format!(r#"{{"Items":[{{"pk":{{"S":"a"}}}}]{}}}"#, capacity("1"))
                }
                "ExecuteStatement" if body.contains("INSERT") => {
                    format!(r#"{{"Items":[]{}}}"#, capacity("1"))
                }
                "ExecuteStatement" if body.contains("NextToken") => {
                    format!(r#"{{"Items":[{{"pk":{{"S":"b"}}}}]{}}}"#, capacity("0.5"))
                }
                "ExecuteStatement" => format!(
                    r#"{{"Items":[{{"pk":{{"S":"a"}}}}],"NextToken":"more"{}}}"#,
                    capacity("1.5")
                ),
                _ => "{}".to_owned(),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-amz-json-1.0\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    endpoint
}

async fn said(c: &Client, sql: &str) -> Vec<(String, String)> {
    let Output::Query(q) = c
        .execute(Command::Query {
            profile: "t".into(),
            sql: sql.into(),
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
    q.messages
        .into_iter()
        .filter(|m| m.severity == "INFO")
        .map(|m| (m.severity, m.text))
        .collect()
}

#[tokio::test]
async fn consumed_capacity_is_said() {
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
    let c = Client::new(&ConfigDir::new(dir.path().join("config")));
    c.execute(Command::ProfileSave {
        profile: Profile {
            name: "t".into(),
            driver: Driver::DynamoDb,
            aws: Some(AwsTarget {
                region: "us-east-1".into(),
                endpoint: fake_dynamodb(),
                ..AwsTarget::default()
            }),
            ..Profile::default()
        },
        previous_name: None,
        overwrite: true,
    })
    .await
    .unwrap();

    assert_eq!(
        said(&c, "SELECT * FROM t WHERE pk = 'a'").await,
        [("INFO".into(), "Consumed 2 read capacity units".into())]
    );
    assert_eq!(
        said(&c, "INSERT INTO t VALUE {'pk': 'c'}").await,
        [("INFO".into(), "Consumed 1 write capacity unit".into())]
    );
    assert_eq!(
        said(&c, "DELETE FROM t WHERE pk = 'a'").await,
        [("INFO".into(), "Consumed 1 write capacity unit".into())]
    );
}
