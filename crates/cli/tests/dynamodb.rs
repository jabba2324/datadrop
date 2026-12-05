use std::process::Command;

fn datadrop(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_datadrop"))
        .env("DATADROP_HOME", home)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn no_diagram_of_dynamodb_tables() {
    let home = tempfile::tempdir().unwrap();
    let added = datadrop(
        home.path(),
        &[
            "profile",
            "add",
            "orders",
            "--driver",
            "dynamodb",
            "--region",
            "us-east-1",
            "--endpoint",
            "http://127.0.0.1:9",
            "--passwords",
            "file",
        ],
    );
    assert!(added.status.success(), "{added:?}");
    let out = datadrop(home.path(), &["diagram", "orders"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("DataDrop doesn't support diagrams for DynamoDB"),
        "{err}"
    );
}

#[test]
fn the_aws_flags_are_saved_and_kept() {
    let home = tempfile::tempdir().unwrap();
    let add = [
        "profile",
        "add",
        "orders",
        "--driver",
        "dynamodb",
        "--aws-profile",
        "work",
        "--region",
        "eu-west-2",
        "--endpoint",
        "http://127.0.0.1:9",
        "--passwords",
        "file",
    ];
    assert!(datadrop(home.path(), &add).status.success());
    let edit = ["profile", "edit", "orders", "--region", "us-east-1"];
    assert!(datadrop(home.path(), &edit).status.success());
    let shown = datadrop(home.path(), &["--json", "profile", "show", "orders"]);
    let v: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(
        v["profile"]["aws"],
        serde_json::json!({
            "profile": "work",
            "region": "us-east-1",
            "endpoint": "http://127.0.0.1:9"
        })
    );
    let refused = datadrop(
        home.path(),
        &[
            "profile",
            "add",
            "pg",
            "--driver",
            "postgres",
            "--region",
            "eu-west-2",
        ],
    );
    assert!(!refused.status.success());
}
