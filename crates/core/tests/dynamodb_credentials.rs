//! Which credentials and region a DynamoDB profile signs with, when the environment
//! names others. A local server records each request's signature; no AWS account or
//! `~/.aws` file is involved.
#![cfg(feature = "dynamodb")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use datadrop_core::{AwsTarget, Client, Command, ConfigDir, Driver, Profile};

/// A server that answers every request as an empty ListTables, keeping the
/// `Credential=` part of each signature (`KEY/date/region/service/aws4_request`).
fn signature_recorder() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("authorization:")
                    && let Some(c) = line.split("Credential=").nth(1)
                {
                    let c = c.split(',').next().unwrap_or_default().to_owned();
                    record.lock().unwrap().push(c);
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let reply = r#"{"TableNames":[]}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-amz-json-1.0\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (endpoint, seen)
}

/// The key and region in the last request's signature.
fn signed_as(seen: &Mutex<Vec<String>>) -> (String, String) {
    let last = seen
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a signed request");
    let parts: Vec<&str> = last.split('/').collect();
    (parts[0].to_owned(), parts[2].to_owned())
}

#[tokio::test]
async fn a_named_aws_profile_wins_over_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let credentials = dir.path().join("credentials");
    std::fs::write(&config, "[profile work]\nregion = eu-west-2\n").unwrap();
    std::fs::write(
        &credentials,
        "[work]\naws_access_key_id = PROFILEKEY\naws_secret_access_key = s\n",
    )
    .unwrap();
    // SAFETY: this test binary has this one test, and sets these before any thread
    // that reads the environment starts.
    unsafe {
        std::env::set_var("AWS_CONFIG_FILE", &config);
        std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", &credentials);
        std::env::set_var("AWS_ACCESS_KEY_ID", "ENVKEY");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "s");
        std::env::set_var("AWS_REGION", "us-east-1");
        for v in [
            "AWS_PROFILE",
            "AWS_DEFAULT_REGION",
            "AWS_SESSION_TOKEN",
            "AWS_ENDPOINT_URL",
        ] {
            std::env::remove_var(v);
        }
    }

    let (endpoint, seen) = signature_recorder();
    let client = Client::new(&ConfigDir::new(dir.path().join("datadrop")));
    let connect = async |name: &str, profile: &str, region: &str| {
        client
            .execute(Command::ProfileSave {
                profile: Profile {
                    name: name.into(),
                    driver: Driver::DynamoDb,
                    aws: Some(AwsTarget {
                        profile: profile.into(),
                        region: region.into(),
                        endpoint: endpoint.clone(),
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
            .execute(Command::ProfileTest { name: name.into() })
            .await
            .unwrap();
        signed_as(&seen)
    };

    assert_eq!(
        connect("named", "work", "").await,
        ("PROFILEKEY".into(), "eu-west-2".into())
    );
    assert_eq!(
        connect("named-region", "work", "ap-south-1").await,
        ("PROFILEKEY".into(), "ap-south-1".into())
    );
    // Without a named profile, the environment is the place to look first.
    assert_eq!(
        connect("default", "", "").await,
        ("ENVKEY".into(), "us-east-1".into())
    );

    // Nothing sets a region: say so rather than guess one.
    std::fs::write(&config, "[profile work]\n").unwrap();
    // SAFETY: as above.
    unsafe { std::env::remove_var("AWS_REGION") };
    client
        .execute(Command::ProfileSave {
            profile: Profile {
                name: "nowhere".into(),
                driver: Driver::DynamoDb,
                aws: Some(AwsTarget {
                    profile: "work".into(),
                    region: String::new(),
                    endpoint: endpoint.clone(),
                    ..AwsTarget::default()
                }),
                ..Profile::default()
            },
            previous_name: None,
            overwrite: true,
        })
        .await
        .unwrap();
    let err = client
        .execute(Command::ProfileTest {
            name: "nowhere".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "choose a region: the AWS profile and the environment don't set one"
    );
}
