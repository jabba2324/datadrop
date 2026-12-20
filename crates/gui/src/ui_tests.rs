//! UI tests: the real app in egui's test harness (no window or GPU needed).

use datadrop_core::{Client, Command, ConfigDir, Driver, Keychain, Profile};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use crate::app::{App, ConfirmKind, canonical_db_path};
use crate::editor::ResultView;

/// The keychain the tests use: in memory, shared by every client in a test process.
fn keychain() -> Keychain {
    static K: std::sync::OnceLock<Keychain> = std::sync::OnceLock::new();
    K.get_or_init(Keychain::memory).clone()
}

fn config(dir: &std::path::Path) -> ConfigDir {
    ConfigDir::new(dir).with_keychain(keychain())
}

fn app(dir: &std::path::Path) -> Harness<'static, App> {
    let config = config(dir);
    Harness::builder()
        .with_size(egui::vec2(1200.0, 760.0))
        .build_eframe(move |cc| App::new(&cc.egui_ctx, config))
}

/// Run frames until `done` holds (background commands need real time).
fn until(h: &mut Harness<'static, App>, what: &str, done: impl Fn(&App) -> bool) {
    for _ in 0..400 {
        h.run_steps(1);
        if done(h.state()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

fn save_profile(dir: &std::path::Path, profile: Profile) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let client = Client::new(&config(dir));
    rt.block_on(client.execute(Command::ProfileSave {
        profile,
        previous_name: None,
        overwrite: true,
    }))
    .unwrap();
}

#[test]
fn first_run_offers_to_add_a_connection() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.get_by_label("Welcome to DataDrop");
    h.get_by_label("No connections yet.");
    h.get_by_label("Add a connection").click();
    h.run_steps(3);
    assert!(h.state().form.is_some());
    h.get_by_label("New connection");
}

#[test]
fn welcome_opens_the_form_for_a_url() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.get_by_label("Connect with a URL").click();
    h.run_steps(3);
    let form = h.state().form.as_ref().expect("URL card opens the form");
    assert!(form.use_url);
}

#[test]
fn welcome_opens_a_database_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shop.sqlite");
    std::fs::write(&db, "").unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.state_mut().open_database_path(db.clone());
    until(&mut h, "the file profile", |a| {
        a.profiles.iter().any(|p| p.name == "shop")
    });
    assert!(!h.state().show_welcome());
    assert_eq!(h.state().docs[0].profile.as_deref(), Some("shop"));
    let saved = Client::new(&config(dir.path()))
        .store()
        .get("shop")
        .unwrap();
    assert_eq!(
        std::path::Path::new(&saved.database),
        canonical_db_path(&db).unwrap().as_path()
    );
}

#[test]
fn welcome_hides_after_the_first_connection() {
    let dir = tempfile::tempdir().unwrap();
    save_profile(
        dir.path(),
        Profile {
            name: "Shop".into(),
            driver: Driver::Postgres,
            host: "db.internal".into(),
            ..Profile::default()
        },
    );
    let mut h = app(dir.path());
    until(&mut h, "the profile", |a| {
        a.profiles.iter().any(|p| p.name == "Shop")
    });
    assert!(!h.state().show_welcome());
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(
        Client::new(&config(dir.path())).execute(Command::ProfileRemove {
            name: "Shop".into(),
        }),
    )
    .unwrap();
    h.state_mut().refresh_profiles();
    until(&mut h, "the welcome screen", |a| a.show_welcome());
}

#[test]
fn deleting_a_connection_clears_the_tab() {
    let dir = tempfile::tempdir().unwrap();
    save_profile(
        dir.path(),
        Profile {
            name: "Shop".into(),
            driver: Driver::Postgres,
            host: "db.internal".into(),
            ..Profile::default()
        },
    );
    let mut h = app(dir.path());
    until(&mut h, "the profile", |a| {
        a.profiles.iter().any(|p| p.name == "Shop")
    });
    assert_eq!(h.state().docs[0].profile.as_deref(), Some("Shop"));
    h.state_mut().settings.last_profile = Some("Shop".into());
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(
        Client::new(&config(dir.path())).execute(Command::ProfileRemove {
            name: "Shop".into(),
        }),
    )
    .unwrap();
    h.state_mut().refresh_profiles();
    until(&mut h, "the connection to go", |a| {
        a.profiles.is_empty() && a.docs[0].profile.is_none()
    });
    assert!(h.state().settings.last_profile.is_none());
}

#[test]
fn duckdb_file_is_refused_without_the_feature() {
    if cfg!(feature = "duckdb") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("notes.duckdb");
    std::fs::write(&db, "").unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.state_mut().open_database_path(db);
    h.run_steps(5);
    assert!(h.state().profiles.is_empty());
    assert!(h.state().show_welcome());
}

#[test]
fn welcome_opens_a_recent_sql_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("orders.sql");
    std::fs::write(&file, "select 1;\n").unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.state_mut().settings.recent_files = vec![file.clone()];
    h.run_steps(2);
    h.get_by_label("orders.sql").click();
    h.run_steps(2);
    assert_eq!(h.state().docs[0].path.as_deref(), Some(file.as_path()));
    assert_eq!(h.state().docs[0].text, "select 1;\n");
    assert!(!h.state().show_welcome());
    assert_eq!(h.state().docs.len(), 1);
}

#[test]
fn saving_a_sql_file_leaves_the_welcome_screen() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("orders.sql");
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    {
        let a = h.state_mut();
        a.docs[0].text = "select 1;\n".into();
        a.docs[0].path = Some(file);
        assert!(a.save(0, false));
    }
    h.run_steps(2);
    assert!(!h.state().show_welcome());
    h.state_mut().request_close_tab(0);
    h.run_steps(2);
    assert!(h.state().show_welcome());
    assert_eq!(h.state().docs.len(), 1);
    assert!(h.state().docs[0].is_pristine());
}

#[test]
fn opening_two_database_files_keeps_both() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = dir.path().join("alpha.sqlite");
    let beta = dir.path().join("beta.sqlite");
    std::fs::write(&alpha, "").unwrap();
    std::fs::write(&beta, "").unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.state_mut().open_database_path(alpha);
    h.state_mut().open_database_path(beta);
    until(&mut h, "both files", |a| {
        a.profiles.iter().any(|p| p.name == "alpha") && a.profiles.iter().any(|p| p.name == "beta")
    });
    assert!(!h.state().show_welcome());
}

#[test]
fn opening_a_file_keeps_a_busy_tab_on_its_connection() {
    let dir = tempfile::tempdir().unwrap();
    let shop = dir.path().join("shop.sqlite");
    let other = dir.path().join("other.sqlite");
    std::fs::write(&shop, "").unwrap();
    std::fs::write(&other, "").unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.state_mut().open_database_path(shop);
    until(&mut h, "shop", |a| {
        a.profiles.iter().any(|p| p.name == "shop")
    });
    let i = h.state().active;
    h.state_mut().docs[i].in_transaction = true;
    h.state_mut().open_database_path(other);
    until(&mut h, "other", |a| {
        a.profiles.iter().any(|p| p.name == "other")
    });
    assert_eq!(h.state().docs[i].profile.as_deref(), Some("shop"));
}

#[test]
fn new_tab_leaves_the_welcome_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.state_mut().new_tab(None);
    h.run_steps(2);
    assert!(!h.state().show_welcome());
    assert_eq!(h.state().docs.len(), 2);
    h.state_mut().request_close_tab(0);
    h.run_steps(2);
    assert!(h.state().show_welcome());
    assert_eq!(h.state().docs.len(), 1);
}

#[test]
fn a_failed_profile_load_keeps_the_editor() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("profiles"), "not a directory").unwrap();
    let mut h = app(dir.path());
    for _ in 0..40 {
        h.run_steps(1);
        assert!(
            !h.state().show_welcome(),
            "a failed load opened the welcome screen"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    h.get_by_label("Untitled 1");
}

#[cfg(unix)]
#[test]
fn the_same_database_file_is_one_connection() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("shop.sqlite");
    std::fs::write(&real, "").unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
    save_profile(
        dir.path(),
        Profile {
            name: "shop".into(),
            driver: Driver::Sqlite,
            database: alias.join("shop.sqlite").display().to_string(),
            ..Profile::default()
        },
    );
    let mut h = app(dir.path());
    until(&mut h, "the profile", |a| {
        a.profiles.iter().any(|p| p.name == "shop")
    });
    h.state_mut().open_database_path(real);
    for _ in 0..40 {
        h.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let names: Vec<_> = h.state().profiles.iter().map(|p| p.name.clone()).collect();
    assert_eq!(names, vec!["shop".to_string()]);
    assert_eq!(h.state().docs[0].profile.as_deref(), Some("shop"));
}

#[test]
fn the_form_saves_a_profile() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = app(dir.path());
    h.run_steps(3);
    h.state_mut().form = Some(crate::profile_form::ProfileForm::new(Ok(())));
    h.run_steps(3);
    // The name field has focus when the form opens.
    h.get_by_label("Name").type_text("Shop");
    h.run_steps(2);
    h.get_by_label("Host").click();
    h.run_steps(1);
    h.get_by_label("Host").type_text("db.internal");
    h.run_steps(1);
    h.get_by_label("Port").click();
    h.run_steps(1);
    h.get_by_label("Port").type_text("6543");
    h.run_steps(1);
    h.get_by_label("Password").click();
    h.run_steps(1);
    h.get_by_label("Password").type_text("pw");
    h.run_steps(1);
    h.get_by_label("Save").click();
    until(&mut h, "the profile to save", |a| {
        a.form.is_none() && a.profiles.iter().any(|p| p.name == "Shop")
    });
    assert!(!h.state().show_welcome());
    let saved = Client::new(&config(dir.path()))
        .store()
        .get("Shop")
        .unwrap();
    assert_eq!(saved.host, "db.internal");
    assert_eq!(saved.port, Some(6543));
    assert_eq!(saved.password.as_deref(), Some("pw"));
    // The password went in the keychain, not the file.
    assert_eq!(saved.passwords, datadrop_core::PasswordStorage::Keychain);
    let file = std::fs::read_to_string(dir.path().join("profiles/Shop.json")).unwrap();
    assert!(!file.contains("\"pw\""), "{file}");
    // New tabs use it.
    assert_eq!(h.state().docs[0].profile.as_deref(), Some("Shop"));
}

#[test]
fn find_and_replace() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = app(dir.path());
    h.run_steps(3);
    h.state_mut().docs[0].text = "select a from t;\nSELECT b from t;".into();
    {
        let a = h.state_mut();
        a.find.open = true;
        a.find.replace = true;
        a.find.query = "select".into();
        a.find.replacement = "SELECT DISTINCT".into();
    }
    h.run_steps(2);
    h.get_by_label("2 found");
    h.get_by_label("Replace all").click();
    h.run_steps(2);
    assert_eq!(
        h.state().docs[0].text,
        "SELECT DISTINCT a from t;\nSELECT DISTINCT b from t;"
    );
    // Match case finds nothing lower-case now.
    h.state_mut().find.match_case = true;
    h.state_mut().find.query = "distinct".into();
    h.run_steps(2);
    h.get_by_label("No matches");
}

#[test]
fn closing_an_unsaved_tab_asks_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = app(dir.path());
    h.run_steps(3);
    h.state_mut().new_tab(None);
    h.state_mut().docs[1].text = "select 1".into();
    h.run_steps(2);
    h.state_mut().request_close_tab(1);
    h.run_steps(2);
    assert!(matches!(
        h.state().confirm.as_ref().map(|c| &c.kind),
        Some(ConfirmKind::CloseTab(_))
    ));
    h.get_by_label("Don't save").click();
    h.run_steps(2);
    assert_eq!(h.state().docs.len(), 1);

    // A tab without changes closes straight away.
    h.state_mut().new_tab(None);
    h.state_mut().request_close_tab(1);
    h.run_steps(2);
    assert!(h.state().confirm.is_none());
    assert_eq!(h.state().docs.len(), 1);
}

#[test]
fn opens_and_saves_files() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.sql");
    std::fs::write(&file, "select 42;\n").unwrap();
    let mut h = app(dir.path());
    h.run_steps(3);
    h.state_mut().open_path(&file);
    h.run_steps(2);
    // It replaced the empty tab.
    assert_eq!(h.state().docs.len(), 1);
    h.get_by_label("report.sql");
    h.state_mut().docs[0].text.push_str("select 43;\n");
    h.run_steps(2);
    assert!(h.state().docs[0].dirty());
    assert!(h.state_mut().save(0, false));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "select 42;\nselect 43;\n"
    );
    assert!(!h.state().docs[0].dirty());
    // Open files come back next time.
    h.run_steps(2);
    drop(h);
    let mut again = app(dir.path());
    again.run_steps(3);
    assert_eq!(again.state().docs[0].path.as_deref(), Some(file.as_path()));
}

/// With a real PostgreSQL (`DATADROP_TEST_POSTGRES_URL`): browse, run, see results.
#[test]
fn runs_queries_against_postgres() {
    let Ok(url) = std::env::var("DATADROP_TEST_POSTGRES_URL") else {
        eprintln!("DATADROP_TEST_POSTGRES_URL isn't set; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    save_profile(
        dir.path(),
        Profile {
            name: "pg".into(),
            driver: Driver::Postgres,
            url: Some(url),
            ..Profile::default()
        },
    );
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    h.state_mut().docs[0].text = "select 1 as a;\nselect 'x' as b, null as c;".into();
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    until(&mut h, "the query", |a| a.docs[0].output.is_some());
    let out = h.state().docs[0].output.clone().unwrap();
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(out.results.len(), 2);
    h.run_steps(3);
    // The last result is shown, NULL included.
    h.get_by_label("Result 2 (1 rows)");
    h.get_by_label("NULL");

    // The schema browser lists the server's schemas when opened.
    h.get_by_label_contains("pg").click();
    until(&mut h, "the schemas", |_| true);
    for _ in 0..80 {
        h.run_steps(1);
        if h.query_by_label_contains("public").is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("the public schema never showed");
}

fn sqlite_profile(dir: &std::path::Path) {
    save_profile(
        dir,
        Profile {
            name: "local".into(),
            driver: Driver::Sqlite,
            database: dir.join("local.db").display().to_string(),
            create_if_missing: true,
            ..Profile::default()
        },
    );
}

/// Run the whole first tab and wait for its output.
fn run_tab(h: &mut Harness<'static, App>, sql: &str) -> datadrop_core::QueryOutput {
    h.state_mut().docs[0].text = sql.into();
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    until(h, "the query", |a| {
        a.docs[0].output.is_some() && a.docs[0].running.is_none()
    });
    h.state().docs[0].output.clone().unwrap()
}

#[test]
fn history_records_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let out = run_tab(
        &mut h,
        "create table fruit (name text); insert into fruit values ('lemon')",
    );
    assert!(out.error.is_none(), "{:?}", out.error);

    h.get_by_label("History").click();
    until(&mut h, "the history", |a| !a.history.entries.is_empty());
    h.run_steps(2);
    let entry = h.state().history.entries[0].clone();
    assert_eq!(entry.profile, "local");
    assert!(entry.sql.starts_with("create table fruit"));
    assert_eq!(entry.statements, 2);

    // Its menu opens it in a new tab, on the same connection.
    h.get_by_label_contains("create table fruit")
        .click_secondary();
    h.run_steps(2);
    h.get_by_label_contains("Open in a new tab").click();
    h.run_steps(3);
    let a = h.state();
    assert_eq!(a.docs.len(), 2);
    assert_eq!(a.docs[1].text, entry.sql);
    assert_eq!(a.docs[1].profile.as_deref(), Some("local"));
}

#[test]
fn exports_results() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    h.state_mut().settings.max_rows = 10;
    let out = run_tab(
        &mut h,
        "with recursive c(n) as (select 1 union all select n + 1 from c where n < 50) \
         select n, n * n as square from c",
    );
    assert!(out.results[0].truncated);
    h.run_steps(2);
    h.get_by_label_contains("Export…");

    // Cut short by the row limit: the query runs again and every row is saved.
    let all = dir.path().join("all.csv");
    h.state_mut().export_result_to(0, 0, all.clone());
    until(&mut h, "the export", |a| a.docs[0].exporting.is_none());
    let csv = std::fs::read_to_string(&all).unwrap();
    assert_eq!(csv.lines().count(), 51);
    assert_eq!(csv.lines().nth(50), Some("50,2500"));

    // A complete result is saved from what's on screen.
    let out = run_tab(&mut h, "select 'a' as x union all select null");
    assert!(!out.results[0].truncated);
    let json = dir.path().join("small.json");
    h.state_mut().export_result_to(0, 0, json.clone());
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(json).unwrap()).unwrap();
    assert_eq!(v, serde_json::json!([{"x": "a"}, {"x": null}]));
}

#[test]
fn autocompletes_tables_and_columns() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(&mut h, "create table fruit (name text, ripe boolean)");
    // The table change reloads the catalog; give it a moment.
    for _ in 0..20 {
        h.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    h.state_mut().docs[0].text.clear();
    h.run_steps(2);
    let editor = || egui::accesskit::Role::MultilineTextInput;
    h.get_by_role(editor()).focus();
    h.run_steps(1);
    h.get_by_role(editor()).type_text("select * from fr");
    until(&mut h, "suggestions", |a| a.docs[0].completion.is_some());
    h.run_steps(1);
    h.get_by_label_contains("fruit");
    h.key_press(egui::Key::Tab);
    h.run_steps(2);
    assert_eq!(h.state().docs[0].text, "select * from fruit");
    assert!(h.state().docs[0].completion.is_none());

    h.get_by_role(editor()).type_text(" f where f.r");
    until(&mut h, "column suggestions", |a| {
        a.docs[0].completion.is_some()
    });
    h.key_press(egui::Key::Enter);
    h.run_steps(2);
    assert_eq!(h.state().docs[0].text, "select * from fruit f where f.ripe");

    // Esc closes the list without changing anything.
    h.get_by_role(editor()).type_text(" and f.n");
    until(&mut h, "more suggestions", |a| {
        a.docs[0].completion.is_some()
    });
    h.key_press(egui::Key::Escape);
    h.run_steps(2);
    assert!(h.state().docs[0].completion.is_none());
    assert!(h.state().docs[0].text.ends_with("f.n"));
}

#[test]
fn edits_rows_in_the_grid() {
    use crate::grid_edit::Editability;
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(
        &mut h,
        "create table pets (id integer primary key, name text); \
         insert into pets values (1, 'Rex'), (2, 'Tom'), (3, 'Bo')",
    );
    run_tab(&mut h, "select id, name from pets order by id");
    until(&mut h, "the grid to become editable", |a| {
        a.docs[0].grid.is_editable()
    });

    // Right-click a cell: delete its row.
    h.get_by_label("Tom").click_secondary();
    h.run_steps(2);
    h.get_by_label("Delete the row").click();
    h.run_steps(2);
    // Change another cell (as typing in it would) and add a row.
    {
        let a = h.state_mut();
        let rows = a.docs[0].output.as_ref().unwrap().results[0].rows.clone();
        a.docs[0].grid.set(0, 1, Some("Rex's".into()), &rows);
        a.docs[0].grid.edits.inserted.push(Default::default());
        a.docs[0].grid.set(3, 0, Some("4".into()), &rows);
        a.docs[0].grid.set(3, 1, None, &rows);
    }
    h.run_steps(2);
    h.get_by_label_contains("Review and save (3)").click();
    h.run_steps(3);
    let statements = h.state().docs[0]
        .grid
        .review
        .as_ref()
        .unwrap()
        .statements
        .clone();
    assert_eq!(
        statements,
        [
            "UPDATE \"pets\" SET \"name\" = 'Rex''s' WHERE \"id\" = '1'",
            "DELETE FROM \"pets\" WHERE \"id\" = '2'",
            "INSERT INTO \"pets\" (\"id\", \"name\") VALUES ('4', NULL)",
        ]
    );
    h.get_by_label("Save").click();
    until(&mut h, "the save and the refresh", |a| {
        a.docs[0].grid.review.is_none()
            && a.docs[0].running.is_none()
            && a.docs[0]
                .output
                .as_ref()
                .is_some_and(|o| o.results[0].rows.len() == 3)
    });
    let rows = h.state().docs[0].output.clone().unwrap().results[0]
        .rows
        .clone();
    assert_eq!(
        rows,
        [
            vec![Some("1".to_owned()), Some("Rex's".to_owned())],
            vec![Some("3".to_owned()), Some("Bo".to_owned())],
            vec![Some("4".to_owned()), None],
        ]
    );

    // Running another query with an edit not saved asks first.
    until(&mut h, "the grid to become editable", |a| {
        a.docs[0].grid.is_editable()
    });
    {
        let a = h.state_mut();
        let rows = a.docs[0].output.as_ref().unwrap().results[0].rows.clone();
        a.docs[0].grid.set(0, 1, Some("Max".into()), &rows);
        a.docs[0].text = "select 1".into();
        let ctx = h.ctx.clone();
        h.state_mut().run(&ctx, true);
    }
    h.run_steps(2);
    assert!(h.state().docs[0].running.is_none());
    h.get_by_label("Discard your edits?");
    h.get_by_label("Cancel").click();
    h.run_steps(2);
    assert_eq!(h.state().docs[0].grid.edits.count(), 1);
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    h.run_steps(2);
    h.get_by_label("Discard").click();
    h.run_steps(1);
    assert!(h.state().docs[0].running.is_some());
    until(&mut h, "the query", |a| a.docs[0].running.is_none());
    assert_eq!(h.state().docs[0].grid.edits.count(), 0);

    // A join isn't editable.
    run_tab(
        &mut h,
        "select a.id, b.name from pets a join pets b on a.id = b.id",
    );
    h.run_steps(3);
    assert!(matches!(
        h.state().docs[0].grid.editability,
        Editability::ReadOnly(_)
    ));
}

/// With an SSH server in front of PostgreSQL (see crates/core/tests/ssh.rs for the
/// environment): an unknown host key brings up the trust prompt, and once trusted
/// queries go through.
#[test]
fn trusts_an_ssh_server_then_runs() {
    let (Ok(host), Ok(db)) = (
        std::env::var("DATADROP_TEST_SSH_HOST"),
        std::env::var("DATADROP_TEST_SSH_DB_URL"),
    ) else {
        eprintln!("DATADROP_TEST_SSH_HOST isn't set; skipping");
        return;
    };
    let var = |k: &str| std::env::var(format!("DATADROP_TEST_SSH_{k}")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    save_profile(
        dir.path(),
        Profile {
            name: "tunnelled".into(),
            driver: Driver::Postgres,
            url: Some(db),
            ssl_mode: datadrop_core::SslMode::Disable,
            ssh: Some(datadrop_core::SshTunnel {
                host,
                port: var("PORT").parse().ok(),
                user: var("USER"),
                auth: datadrop_core::SshAuth::Password {
                    password: var("PASSWORD"),
                },
            }),
            ..Profile::default()
        },
    );
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let out = run_tab(&mut h, "select 'through the tunnel' as how");
    assert!(out.error.is_some());
    until(&mut h, "the trust prompt", |a| a.trust.is_some());
    h.run_steps(2);
    h.get_by_label("Trust this SSH server?");
    h.get_by_label("Trust").click();
    until(&mut h, "trusting", |a| a.trust.is_none());
    for _ in 0..20 {
        h.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = run_tab(&mut h, "select 'through the tunnel' as how");
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(
        out.results[0].rows[0][0].as_deref(),
        Some("through the tunnel")
    );
}

#[test]
fn browses_keys_indexes_and_ddl() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(
        &mut h,
        "create table owners (id integer primary key, name text not null unique); \
         create table pets (id integer primary key, owner integer references owners (id), \
           name text); \
         create index pets_name on pets (name); \
         create view named as select name from pets",
    );
    h.get_by_label_contains("local").click();
    until(&mut h, "the schemas", |_| true);
    h.run_steps(5);
    h.get_by_label_contains("main").click();
    for _ in 0..40 {
        h.run_steps(1);
        if h.query_by_label_contains("Tables (2)").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    h.get_by_label_contains("Views (1)");
    h.get_by_label(&format!("{}  pets", egui_phosphor::regular::TABLE))
        .click();
    h.run_steps(3);
    h.get_by_label_contains("Foreign keys (1)").click();
    h.run_steps(5);
    h.get_by_label_contains("Indexes (1)").click();
    h.run_steps(5);
    h.get_by_label_contains("pets_name");
    h.get_by_label("→ owners(id)");

    let pets = format!("{}  pets", egui_phosphor::regular::TABLE);
    h.get_by_label(&pets).click_secondary();
    h.run_steps(2);
    h.get_by_label_contains("Show DDL").click();
    until(&mut h, "the DDL tab", |a| a.docs.len() == 2);
    let doc = &h.state().docs[1];
    assert_eq!(doc.title(), "pets (DDL)");
    assert!(doc.text.contains("CREATE TABLE pets"), "{}", doc.text);
    assert!(doc.text.contains("CREATE INDEX pets_name"), "{}", doc.text);
    assert!(!doc.dirty());
}

#[test]
fn sorts_and_filters_results() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(
        &mut h,
        "create table nums (id integer primary key, n int, label text); \
         insert into nums (n, label) values (10, 'ten'), (2, 'two'), (33, 'thirty-three'), \
           (NULL, 'none')",
    );
    run_tab(&mut h, "select * from nums");
    h.run_steps(3);

    // Click a header: sorted here, numbers as numbers, NULLs last.
    h.get_by_label("n").click();
    h.run_steps(3);
    assert_eq!(h.state().docs[0].grid.sort, Some((1, false)));
    let shown = |h: &Harness<'static, App>| -> Vec<String> {
        let doc = &h.state().docs[0];
        let rows = &doc.output.as_ref().unwrap().results[0].rows;
        let order = crate::grid_edit::sort_order(rows, 1, false);
        order
            .iter()
            .map(|&i| rows[i][2].clone().unwrap_or_default())
            .collect()
    };
    assert_eq!(shown(&h), ["two", "ten", "thirty-three", "none"]);
    let caret = format!("n {}", egui_phosphor::regular::CARET_UP);
    h.get_by_label(&caret);

    // A filter runs the query again on the server.
    h.state_mut().docs[0].filter.as_mut().unwrap().text = "n > 5".into();
    h.get_by_label("Apply").click();
    until(&mut h, "the filtered rows", |a| {
        a.docs[0].running.is_none()
            && a.docs[0]
                .output
                .as_ref()
                .is_some_and(|o| o.results[0].rows.len() == 2)
    });
    let doc = &h.state().docs[0];
    assert!(
        doc.output.as_ref().unwrap().results[0]
            .sql
            .contains("WHERE n > 5")
    );
    // Still editable: the rows are the table's.
    until(&mut h, "editability", |a| a.docs[0].grid.is_editable());

    // Clear: back to the query as written.
    h.get_by_label_contains("Clear").click();
    until(&mut h, "all the rows again", |a| {
        a.docs[0].running.is_none()
            && a.docs[0]
                .output
                .as_ref()
                .is_some_and(|o| o.results[0].rows.len() == 4)
    });
}

#[test]
fn asks_for_parameter_values() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    h.state_mut().docs[0].text = "select :n * 2 as twice, :who as who".into();
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    h.run_steps(2);
    assert!(h.state().docs[0].running.is_none());
    h.get_by_label("Values for the query");
    h.get_by_label(":n").click();
    h.run_steps(1);
    h.get_by_label(":n").type_text("21");
    h.run_steps(1);
    h.get_by_label(":who").click();
    h.run_steps(1);
    h.get_by_label(":who").type_text("O'Brien");
    h.run_steps(1);
    h.get_by_label("Run").click();
    until(&mut h, "the query", |a| {
        a.docs[0].output.is_some() && a.docs[0].running.is_none()
    });
    let out = h.state().docs[0].output.clone().unwrap();
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(out.results[0].rows[0][0].as_deref(), Some("42"));
    assert_eq!(out.results[0].rows[0][1].as_deref(), Some("O'Brien"));
    // The values are offered again next time.
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    h.run_steps(2);
    assert_eq!(h.state().params.as_ref().unwrap().values[0].0, "21");
}

#[test]
fn manual_commit_mode() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(&mut h, "create table t (n int)");
    h.get_by_label("Manual").click();
    h.run_steps(3);
    assert!(h.state().docs[0].manual_commit);
    run_tab(&mut h, "insert into t values (1)");
    assert!(h.state().docs[0].in_transaction);
    h.run_steps(2);
    h.get_by_label_contains("Transaction");
    h.get_by_label_contains("Roll back").click();
    until(&mut h, "the rollback", |a| !a.docs[0].in_transaction);
    let out = run_tab(&mut h, "select count(*) from t");
    assert_eq!(out.results[0].rows[0][0].as_deref(), Some("0"));

    // Closing with a transaction open asks first; committing then closes.
    run_tab(&mut h, "insert into t values (2)");
    assert!(h.state().docs[0].in_transaction);
    h.state_mut().new_tab(Some("local".into()));
    h.state_mut().request_close_tab(0);
    h.run_steps(2);
    h.get_by_label("Commit the transaction?");
    h.get_by_label("Commit and close").click();
    until(&mut h, "the tab to close", |a| a.docs.len() == 1);
    h.state_mut().active = 0;
    let out = run_tab(&mut h, "select count(*) from t");
    assert_eq!(out.results[0].rows[0][0].as_deref(), Some("1"));
}

#[test]
fn formats_the_tab() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = app(dir.path());
    h.run_steps(2);
    h.state_mut().docs[0].text = "select a, b from t where x = 1 and y = 2".into();
    let ctx = h.ctx.clone();
    h.state_mut().format_sql(&ctx);
    assert_eq!(
        h.state().docs[0].text,
        "SELECT a, b\nFROM t\nWHERE x = 1\n    AND y = 2;\n"
    );
}

#[test]
fn imports_a_csv_file() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(
        &mut h,
        "create table pets (id integer primary key, name text, age int)",
    );
    let csv = dir.path().join("pets.csv");
    std::fs::write(&csv, "Name,ID,colour\nRex,1,brown\n\"Tom, the cat\",2,\n").unwrap();
    {
        let a = h.state_mut();
        let d = crate::import_dialog::ImportDialog::new(
            &a.backend,
            "local".into(),
            "main".into(),
            "pets".into(),
            csv,
        );
        a.import = Some(d);
    }
    for _ in 0..80 {
        h.run_steps(1);
        if h.query_by_label("Rex, Tom, the cat").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    h.get_by_label("Import into pets");
    // Matched by name, whatever the case; colour has nowhere to go (so age is NULL).
    until(&mut h, "the columns to be matched", |a| {
        a.import
            .as_ref()
            .is_some_and(|d| d.targets == [Some("name".to_owned()), Some("id".to_owned()), None])
    });
    h.get_by_label("Import").click();
    until(&mut h, "the import", |a| a.import.is_none());
    let out = run_tab(&mut h, "select id, name, age from pets order by id");
    assert_eq!(
        out.results[0].rows,
        [
            vec![Some("1".into()), Some("Rex".into()), None],
            vec![Some("2".into()), Some("Tom, the cat".into()), None],
        ]
    );
}

#[test]
fn edits_a_table_from_the_form() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(
        &mut h,
        "create table pets (id integer primary key, name text); insert into pets values (1, 'Rex')",
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let Ok(datadrop_core::Output::Schema(m)) =
        rt.block_on(Client::new(&config(dir.path())).execute(Command::Schema {
            profile: "local".into(),
            schema: None,
        }))
    else {
        panic!()
    };
    let mut editor = crate::table_editor::TableEditor::new(
        "local".into(),
        "main".into(),
        datadrop_core::sql::Dialect::Sqlite,
        m.table("pets").cloned(),
    );
    // Opened and left alone: nothing to do.
    assert!(editor.migration().unwrap().statements.is_empty());
    editor.add_column("age", "INTEGER", "0");
    h.state_mut().editor = Some(editor);
    h.run_steps(3);
    h.get_by_label("Edit pets");
    let sql = h
        .state()
        .editor
        .as_ref()
        .unwrap()
        .migration()
        .unwrap()
        .statements;
    assert_eq!(
        sql,
        ["ALTER TABLE \"pets\" ADD COLUMN \"age\" INTEGER DEFAULT 0"]
    );
    h.get_by_label("Apply").click();
    until(&mut h, "the change", |a| a.editor.is_none());
    let out = run_tab(&mut h, "select id, name, age from pets");
    assert_eq!(
        out.results[0].rows[0],
        [Some("1".into()), Some("Rex".into()), Some("0".into())]
    );
}

#[test]
fn compares_two_schemas() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    save_profile(
        dir.path(),
        Profile {
            name: "other".into(),
            driver: Driver::Sqlite,
            database: dir.path().join("other.db").display().to_string(),
            create_if_missing: true,
            ..Profile::default()
        },
    );
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| a.profiles.len() == 2);
    run_tab(
        &mut h,
        "create table pets (id integer primary key, name text)",
    );
    {
        let mut d = crate::diff_dialog::DiffDialog::new("local".into(), "main".into());
        d.target_profile = "other".into();
        d.target_schema = "main".into();
        h.state_mut().diff = Some(d);
    }
    h.run_steps(3);
    h.get_by_label("Compare").click();
    until(&mut h, "the comparison", |a| a.diff.is_none());
    let doc = h.state().docs.last().unwrap();
    assert_eq!(doc.profile.as_deref(), Some("other"));
    assert!(doc.text.contains("CREATE TABLE pets"), "{}", doc.text);
}

#[test]
fn draws_a_diagram() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(
        &mut h,
        "create table owners (id integer primary key, name text); \
         create table pets (id integer primary key, owner integer references owners (id))",
    );
    {
        let a = h.state_mut();
        let d = crate::diagram_view::DiagramView::new(&a.backend, "local".into(), "main".into());
        a.diagrams.push(d);
    }
    until(&mut h, "the schema", |a| a.diagrams[0].loaded());
    h.run_steps(3);
    h.get_by_label_contains("Save as SVG");
    let svg = h.state().diagrams[0].svg();
    assert!(
        svg.contains(">owners</text>") && svg.contains(">pets</text>"),
        "{svg}"
    );
    assert!(svg.contains("<path d=\"M"), "{svg}");
}

/// A file dropped on the window, as the windowing backend hands it over.
#[derive(Debug)]
struct Dropped(std::path::PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

fn drop_file(h: &mut Harness<'static, App>, path: &std::path::Path) {
    h.input_mut()
        .dropped_files
        .push(std::sync::Arc::new(Dropped(path.to_path_buf())));
    h.run_steps(1);
}

/// A SQLite file with one table (made through a client of its own, so the app
/// doesn't see a profile for it).
fn sqlite_file_with_a_table(path: &std::path::Path) {
    let other = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let client = Client::new(&config(other.path()));
    rt.block_on(async {
        client
            .execute(Command::ProfileSave {
                profile: Profile {
                    name: "maker".into(),
                    driver: Driver::Sqlite,
                    database: path.display().to_string(),
                    create_if_missing: true,
                    ..Profile::default()
                },
                previous_name: None,
                overwrite: true,
            })
            .await
            .unwrap();
        client
            .execute(Command::Query {
                profile: "maker".into(),
                sql: "CREATE TABLE orders (id integer PRIMARY KEY)".into(),
                session: None,
                max_rows: None,
                autocommit: None,
            })
            .await
            .unwrap();
    });
}

#[test]
fn dropping_a_database_file_makes_a_connection() {
    let dir = tempfile::tempdir().unwrap();
    let shop = dir.path().join("shop.sqlite");
    sqlite_file_with_a_table(&shop);
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    drop_file(&mut h, &shop);
    until(&mut h, "the connection", |a| {
        a.profiles.iter().any(|p| p.name == "shop")
    });
    let i = h.state().active;
    assert_eq!(h.state().docs[i].profile.as_deref(), Some("shop"));
}

#[test]
fn dropping_a_sql_file_opens_it_in_a_tab() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.sql");
    std::fs::write(&file, "select 1").unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    drop_file(&mut h, &file);
    h.run_steps(2);
    let doc = &h.state().docs[h.state().active];
    assert_eq!(doc.path.as_deref(), Some(file.as_path()));
    assert_eq!(doc.text, "select 1");
}

#[test]
fn a_file_dropped_on_the_form_says_what_it_found() {
    let dir = tempfile::tempdir().unwrap();
    let shop = dir.path().join("shop.sqlite");
    sqlite_file_with_a_table(&shop);
    let mut h = app(dir.path());
    until(&mut h, "the welcome screen", |a| a.show_welcome());
    h.get_by_label("Add a connection").click();
    h.run_steps(3);
    // Postgres is picked; the file switches the form to SQLite.
    drop_file(&mut h, &shop);
    {
        let form = h.state().form.as_ref().unwrap();
        assert_eq!(form.driver, Driver::Sqlite);
        assert_eq!(form.name, "shop");
        assert_eq!(form.database, shop.display().to_string());
    }
    for _ in 0..400 {
        h.run_steps(1);
        if h.query_by_label_contains("· 1 table").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    h.get_by_label_contains("Opened SQLite");
    // Nothing is saved until the form is.
    assert!(h.state().profiles.is_empty());
}

#[test]
fn a_failed_query_is_marked_in_the_editor() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(&mut h, "create table orders (id integer, total real)");
    let text = "select 1;\nselect id, total\nfrom ordrs";
    let out = run_tab(&mut h, text);
    assert_eq!(out.error.as_ref().map(|e| e.index), Some(1));
    h.run_steps(2);
    let mark = h.state().docs[0]
        .error_mark
        .clone()
        .expect("the error is marked");
    assert_eq!(&text[mark.range.clone()], "ordrs");
    assert!(mark.exact);
    assert_eq!(mark.message, "no such table: ordrs");

    // The results pane says where, and jumps there.
    h.get_by_label_contains("line 3, column 6");
    h.get_by_label("Jump to line").click();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    assert_eq!(
        h.state().docs[0].cursor_range(&ctx),
        Some(mark.range.clone())
    );

    // Typing clears it.
    h.get_by_role(egui::accesskit::Role::MultilineTextInput)
        .type_text("x");
    h.run_steps(2);
    assert!(h.state().docs[0].error_mark.is_none());
}

#[test]
fn an_error_in_a_selection_is_marked_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let text = "select 1;\nselect nope from (select 1 as id);";
    h.state_mut().docs[0].text = text.into();
    let start = text.find("select nope").unwrap();
    h.state_mut().docs[0].select = Some(start..text.len());
    h.run_steps(2);
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, false);
    until(&mut h, "the query", |a| {
        a.docs[0].output.is_some() && a.docs[0].running.is_none()
    });
    h.run_steps(1);
    let mark = h.state().docs[0]
        .error_mark
        .clone()
        .expect("the error is marked");
    assert_eq!(&text[mark.range], "nope");
}

#[test]
fn messages_show_the_error_and_what_ran() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let out = run_tab(&mut h, "create table fruit (name text)");
    assert!(out.error.is_none());
    let text = "insert into fruit values ('lemon');\nselect nme from fruit";
    run_tab(&mut h, text);
    h.run_steps(3);
    // Nothing came back, so it opens on the error.
    assert_eq!(h.state().docs[0].view, ResultView::Messages);
    h.get_by_label_contains("1 error");
    h.get_by_label_contains("ERROR");
    // In the error, and in the list of what ran.
    assert_eq!(
        h.get_all_by_label_contains("no such column: nme").count(),
        2
    );
    h.get_by_label_contains("Statement 2 of 2, line 2, column 8");
    h.get_by_label_contains("EARLIER IN THIS TAB");
    let log: Vec<_> = h.state().docs[0]
        .log
        .iter()
        .map(|e| (e.sql.clone(), e.outcome.clone()))
        .collect();
    use crate::editor::LogOutcome;
    assert_eq!(
        log,
        [
            (
                "create table fruit (name text)".into(),
                LogOutcome::Affected(0)
            ),
            (
                "insert into fruit values ('lemon')".into(),
                LogOutcome::Affected(1)
            ),
            (
                "select nme from fruit".into(),
                LogOutcome::Failed("no such column: nme".into())
            ),
        ]
    );
    h.get_by_label("Jump to line").click();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    let mark = h.state().docs[0].error_mark.clone().unwrap();
    assert_eq!(h.state().docs[0].cursor_range(&ctx), Some(mark.range));

    // A run that works goes back to the results, and the badge goes.
    run_tab(&mut h, "select name from fruit");
    h.run_steps(3);
    assert_eq!(h.state().docs[0].view, ResultView::Results);
    assert!(h.query_by_label_contains("1 error").is_none());
}

/// Run frames until `label` is on screen.
fn shown(h: &mut Harness<'static, App>, label: &str) {
    for _ in 0..200 {
        if h.query_by_label(label).is_some() {
            return;
        }
        h.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("timed out waiting for {label:?} to be shown");
}

/// Right-click the cell showing `cell` and click `item` in its menu. The menu is
/// waited for, and the right-click tried again if it didn't open one (a slow
/// runner can still be laying out the grid).
fn menu_item(h: &mut Harness<'static, App>, cell: &str, item: &str) {
    for _ in 0..5 {
        shown(h, cell);
        h.run_steps(2);
        h.get_by_label(cell).click_secondary();
        for _ in 0..20 {
            h.run_steps(1);
            if h.query_by_label(item).is_some() {
                // A new menu's first frame only sizes it, and takes no clicks.
                h.run_steps(2);
                h.get_by_label(item).click();
                return;
            }
        }
        // No menu: let go of anything that did open and try again.
        h.key_press(egui::Key::Escape);
        h.run_steps(2);
    }
    panic!("right-clicking {cell:?} never showed {item:?}");
}

/// Click `item` in `cell`'s menu; what it copied.
fn copied(h: &mut Harness<'static, App>, cell: &str, item: &str) -> String {
    menu_item(h, cell, item);
    for _ in 0..10 {
        h.step();
        let text = h
            .output()
            .platform_output
            .commands
            .iter()
            .find_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            });
        if let Some(t) = text {
            // Let the menu close before the next one.
            h.run_steps(2);
            return t;
        }
    }
    panic!("{item} copied nothing")
}

/// Run frames until the tab's last run has finished with `rows` rows.
fn rows_shown(h: &mut Harness<'static, App>, rows: usize) {
    until(h, &format!("{rows} rows"), |a| {
        a.docs[0].running.is_none()
            && a.docs[0]
                .output
                .as_ref()
                .is_some_and(|o| o.results.first().is_some_and(|r| r.rows.len() == rows))
    });
}

#[test]
fn the_cell_menu_copies_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    run_tab(
        &mut h,
        "create table fruit (id integer primary key, name text, note text); \
         insert into fruit values (1, 'lemon', 'sour, yellow'), (2, 'lime', NULL), (3, 'fig', 'it''s sweet')",
    );
    run_tab(&mut h, "select * from fruit");
    rows_shown(&mut h, 3);

    assert_eq!(
        copied(&mut h, "lemon", "Copy row as INSERT"),
        "INSERT INTO fruit (id, name, note) VALUES ('1', 'lemon', 'sour, yellow');"
    );
    assert_eq!(
        copied(&mut h, "lemon", "Copy row as CSV"),
        "id,name,note\r\n1,lemon,\"sour, yellow\"\r\n"
    );

    // Pick rows 1 and 3 by their numbers: the menu acts on both.
    // The row number comes before the id cell with the same text.
    h.get_all_by_label("1").next().unwrap().click();
    h.run_steps(1);
    h.get_all_by_label("3")
        .next()
        .unwrap()
        .click_modifiers(egui::Modifiers::COMMAND);
    h.run_steps(2);
    assert_eq!(h.state().docs[0].grid.selected.len(), 2);
    assert_eq!(
        copied(&mut h, "fig", "Copy 2 rows as INSERT"),
        "INSERT INTO fruit (id, name, note) VALUES ('1', 'lemon', 'sour, yellow');\n\
         INSERT INTO fruit (id, name, note) VALUES ('3', 'fig', 'it''s sweet');"
    );

    // Filter on a value: the query runs again with it.
    menu_item(&mut h, "lime", "Filter: name <> 'lime'");
    rows_shown(&mut h, 2);
    // And again, on top of that one.
    menu_item(&mut h, "sour, yellow", "Filter: note = 'sour, yellow'");
    rows_shown(&mut h, 1);
    assert_eq!(
        h.state().docs[0].filter.as_ref().unwrap().applied,
        "(name <> 'lime') AND note = 'sour, yellow'"
    );
}

#[test]
fn the_palette_finds_tables_commands_and_files() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    let sql_file = dir.path().join("monthly_report.sql");
    std::fs::write(&sql_file, "select 1").unwrap();
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    h.state_mut().settings.recent_files = vec![sql_file.clone()];
    run_tab(
        &mut h,
        "create table fruit (id integer primary key, name text)",
    );
    h.state_mut().docs[0].text.clear();
    h.state_mut().docs[0].saved_text.clear();

    // ⌘K / Ctrl+K opens it; a table opens in the empty tab.
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    h.run_steps(2);
    assert!(h.state().palette.is_some());
    h.state_mut().palette.as_mut().unwrap().query = "frt".into();
    until(&mut h, "the table", |a| {
        a.palette.is_some() && a.docs[0].profile.is_some()
    });
    for _ in 0..40 {
        h.run_steps(1);
        if h.query_by_label_contains("local · main").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    h.key_press(egui::Key::Enter);
    until(&mut h, "the rows", |a| {
        a.palette.is_none() && a.docs[0].running.is_none() && a.docs[0].output.is_some()
    });
    assert_eq!(h.state().docs.len(), 1);
    assert!(
        h.state().docs[0].text.contains("fruit"),
        "{}",
        h.state().docs[0].text
    );

    // Commands only (Tab), picked with the keyboard.
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    h.run_steps(2);
    h.key_press(egui::Key::Tab);
    h.run_steps(1);
    assert!(h.state().palette.as_ref().unwrap().commands_only);
    h.state_mut().palette.as_mut().unwrap().query = "new tab".into();
    h.run_steps(2);
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(h.state().palette.is_none());
    assert_eq!(h.state().docs.len(), 2);

    // A recent file, and Esc closes without doing anything.
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    h.run_steps(2);
    h.state_mut().palette.as_mut().unwrap().query = "monthly".into();
    h.run_steps(2);
    h.get_by_label_contains("RECENT FILES");
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        h.state()
            .docs
            .iter()
            .any(|d| d.path.as_deref() == Some(sql_file.as_path()))
    );
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    h.run_steps(2);
    h.key_press(egui::Key::Escape);
    h.run_steps(2);
    assert!(h.state().palette.is_none());
}

/// A DynamoDB profile "orders", at an endpoint where nothing answers.
fn dynamodb_profile(dir: &std::path::Path) {
    save_profile(
        dir,
        Profile {
            name: "orders".into(),
            driver: Driver::DynamoDb,
            aws: Some(datadrop_core::AwsTarget {
                region: "us-east-1".into(),
                endpoint: "http://127.0.0.1:9".into(),
                ..Default::default()
            }),
            ..Profile::default()
        },
    );
}

/// The app with the first tab on "orders", showing rows of a DynamoDB table that
/// had more than the row limit.
fn dynamodb_rows(dir: &std::path::Path) -> Harness<'static, App> {
    dynamodb_profile(dir);
    let mut h = app(dir);
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let sql = r#"SELECT * FROM "orders""#;
    let doc = &mut h.state_mut().docs[0];
    doc.profile = Some("orders".into());
    doc.text = sql.into();
    doc.output = Some(datadrop_core::QueryOutput {
        results: vec![datadrop_core::StatementResult {
            sql: sql.into(),
            returns_rows: true,
            columns: vec![
                datadrop_core::Column {
                    name: "pk".into(),
                    type_name: "S".into(),
                },
                datadrop_core::Column {
                    name: "total".into(),
                    type_name: "N".into(),
                },
            ],
            rows: vec![
                vec![Some("b".into()), Some("2".into())],
                vec![Some("a".into()), Some("1".into())],
            ],
            truncated: true,
            rows_affected: 0,
            elapsed_ms: 1,
        }],
        error: None,
        cancelled: false,
        in_transaction: false,
        messages: vec![],
    });
    h.run_steps(3);
    h
}

#[test]
fn dynamodb_edits_are_reviewed_as_partiql() {
    use crate::grid_edit::Editability;
    let dir = tempfile::tempdir().unwrap();
    let mut h = dynamodb_rows(dir.path());
    // It goes on to look up the table's key (which fails here, with no DynamoDB).
    assert!(!matches!(&h.state().docs[0].grid.editability,
            Editability::ReadOnly(m) if m.contains("can't be edited") || m.starts_with("Only")),);
    {
        let a = h.state_mut();
        a.docs[0].grid.editability = Editability::Editable {
            source: datadrop_core::edit::SourceTable {
                schema: None,
                table: "orders".into(),
            },
            key: vec!["pk".into()],
        };
        let rows = a.docs[0].output.as_ref().unwrap().results[0].rows.clone();
        a.docs[0].grid.set(0, 1, Some("3".into()), &rows);
        a.docs[0].grid.edits.deleted.insert(1);
    }
    h.run_steps(2);
    h.get_by_label_contains("Review and save (2)").click();
    h.run_steps(3);
    let review = h.state().docs[0].grid.review.as_ref().unwrap();
    assert_eq!(
        review.statements,
        [
            "UPDATE \"orders\" SET \"total\" = 3 WHERE \"pk\" = 'b'",
            "DELETE FROM \"orders\" WHERE \"pk\" = 'a'",
        ]
    );
    h.get_by_label_contains("one DynamoDB transaction");
}

#[test]
fn dynamodb_results_sort_where_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = dynamodb_rows(dir.path());
    // PartiQL can't wrap the query to sort it, so the rows shown are sorted.
    h.get_by_label("total").click();
    h.run_steps(3);
    assert!(h.state().docs[0].running.is_none());
    assert_eq!(h.state().docs[0].grid.sort, Some((1, false)));
}

#[test]
fn dynamodb_rows_are_not_copied_as_insert() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = dynamodb_rows(dir.path());
    h.get_by_label("b").click_secondary();
    h.run_steps(2);
    h.get_by_label("Copy row").click();
    h.run_steps(2);
    h.get_by_label("b").click_secondary();
    h.run_steps(2);
    h.get_by_label("Copy row as INSERT").click();
    h.step();
    let copied = h
        .output()
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(t) if t.starts_with("INSERT")));
    assert!(
        !copied,
        "PartiQL writes items as VALUE {{...}}, not VALUES (...)"
    );
}

#[test]
fn dynamodb_json_saves_run_the_query_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = dynamodb_rows(dir.path());
    let out = h.state_mut().docs[0].output.as_mut().unwrap();
    out.results[0].truncated = false;
    // The grid has text; the export reads the items again, with their types.
    let json = dir.path().join("rows.json");
    h.state_mut().export_result_to(0, 0, json.clone());
    assert!(h.state().docs[0].exporting.is_some());
    assert!(!json.exists());

    // CSV is the grid's text either way.
    let csv = dir.path().join("rows.csv");
    h.state_mut().docs[0].exporting = None;
    h.state_mut().export_result_to(0, 0, csv.clone());
    assert!(h.state().docs[0].exporting.is_none());
    assert!(csv.exists());
}

#[test]
fn dynamodb_schemas_have_no_diagrams_diffs_ddl_or_table_editor() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = dynamodb_rows(dir.path());
    let ctx = h.ctx.clone();
    // As the menu bar and the command palette do, on the tab's connection.
    use crate::native_menu::MenuCommand;
    for cmd in [
        MenuCommand::NewTable,
        MenuCommand::Diagram,
        MenuCommand::Compare,
        MenuCommand::ShowDdl,
    ] {
        h.state_mut().menu_command(&ctx, cmd);
    }
    h.run_steps(2);
    let app = h.state();
    assert_eq!(app.toasts.len(), 4, "each says why");
    assert!(app.editor.is_none());
    assert!(app.diagrams.is_empty());
    assert!(app.diff.is_none());
    assert!(app.ddl_tasks.is_empty());
}

#[test]
fn dynamodb_explorer_menus_leave_out_schema_changes() {
    let dir = tempfile::tempdir().unwrap();
    dynamodb_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let table = datadrop_core::TableModel {
        name: "items".into(),
        kind: datadrop_core::TableKind::Table,
        comment: None,
        columns: vec![],
        constraints: vec![],
        indexes: vec![],
        triggers: vec![],
        definition: None,
    };
    h.state_mut().browser.show_model(
        "orders",
        datadrop_core::SchemaModel {
            schema: datadrop_core::DYNAMODB_SCHEMA.into(),
            tables: vec![table],
            ..Default::default()
        },
    );
    h.get_by_label_contains("orders").click();
    h.run_steps(3);
    h.get_by_label_contains(datadrop_core::DYNAMODB_SCHEMA)
        .click();
    h.run_steps(3);

    h.get_by_label_contains(datadrop_core::DYNAMODB_SCHEMA)
        .click_secondary();
    h.run_steps(2);
    h.get_by_label_contains("Refresh");
    for item in [
        "New table",
        "Diagram",
        "Compare with",
        "Show DDL of everything",
    ] {
        assert!(h.query_by_label_contains(item).is_none(), "{item}");
    }
    h.key_press(egui::Key::Escape);
    h.run_steps(2);

    h.get_by_label_contains("items").click_secondary();
    h.run_steps(2);
    h.get_by_label_contains("Show rows");
    for item in ["Show DDL", "Import data"] {
        assert!(h.query_by_label_contains(item).is_none(), "{item}");
    }
}

#[test]
fn dynamodb_has_no_query_plans() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = dynamodb_rows(dir.path());
    let ctx = h.ctx.clone();
    // As the shortcuts, the menu bar and the command palette do.
    for analyze in [false, true] {
        h.state_mut().explain(&ctx, analyze);
        assert!(h.state().docs[0].running.is_none(), "analyze: {analyze}");
    }
}

#[test]
fn dynamodb_tabs_leave_out_plans_and_transactions() {
    let dir = tempfile::tempdir().unwrap();
    sqlite_profile(dir.path());
    dynamodb_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| a.profiles.len() == 2);

    h.state_mut().new_tab(Some("local".into()));
    h.run_steps(2);
    h.get_by_label_contains("Explain");
    h.get_by_label("Manual");

    h.state_mut().new_tab(Some("orders".into()));
    h.run_steps(2);
    assert!(h.query_by_label_contains("Explain").is_none());
    assert!(h.query_by_label_contains("Analyze").is_none());
    assert!(h.query_by_label("Manual").is_none());
}

/// Start running `sql` in the first tab, on "orders", and wait for the scan warning.
#[cfg(feature = "dynamodb")]
fn scan_asked(h: &mut Harness<'static, App>, sql: &str) {
    let doc = &mut h.state_mut().docs[0];
    doc.profile = Some("orders".into());
    doc.text = sql.into();
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    until(h, "the scan warning", |a| a.confirm.is_some());
    h.run_steps(2);
    h.get_by_label_contains("Scan the whole table?");
    assert!(
        h.state().docs[0].output.is_none(),
        "nothing runs before it's answered"
    );
}

#[cfg(feature = "dynamodb")]
#[test]
fn a_dynamodb_scan_asks_before_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    dynamodb_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let sql = r#"SELECT * FROM "orders""#;

    scan_asked(&mut h, sql);
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert!(h.state().confirm.is_none());
    assert!(h.state().docs[0].running.is_none() && h.state().docs[0].output.is_none());

    scan_asked(&mut h, sql);
    h.get_by_label("Run anyway").click();
    until(&mut h, "the query", |a| a.docs[0].output.is_some());

    h.state_mut().docs[0].output = None;
    scan_asked(&mut h, sql);
    h.get_by_label("Run and stop warning").click();
    until(&mut h, "the query", |a| a.docs[0].output.is_some());
    let p = h.state().backend.client.store().get("orders").unwrap();
    assert!(p.aws.unwrap().skip_scan_warning);
    // Not asked again for this connection: the next scan runs straight away.
    h.state_mut().docs[0].output = None;
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    until(&mut h, "the query", |a| a.docs[0].output.is_some());
    assert!(h.state().confirm.is_none());
}

#[cfg(feature = "dynamodb")]
#[test]
fn a_scan_check_shows_as_running_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    dynamodb_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let doc = &mut h.state_mut().docs[0];
    doc.profile = Some("orders".into());
    doc.text = r#"SELECT * FROM "orders""#.into();
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    let running = h.state().docs[0].running.as_ref().expect("the check runs");
    running.cancel();
    until(&mut h, "the check to stop", |a| a.docs[0].running.is_none());
    h.run_steps(3);
    assert!(h.state().confirm.is_none());
    assert!(h.state().docs[0].output.is_none());
    assert!(h.state().docs[0].scan_check.is_none());
}

#[cfg(feature = "dynamodb")]
#[test]
fn scan_warnings_wait_their_turn() {
    let dir = tempfile::tempdir().unwrap();
    dynamodb_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let sql = r#"SELECT * FROM "orders""#;
    let ctx = h.ctx.clone();
    for _ in 0..2 {
        let i = h.state_mut().new_tab(Some("orders".into()));
        h.state_mut().docs[i].text = sql.into();
        h.state_mut().run(&ctx, true);
    }
    let tabs = [h.state().docs.len() - 2, h.state().docs.len() - 1];
    // Both checks are answered (nothing listens on the endpoint) before either is.
    until(&mut h, "a scan warning", |a| a.confirm.is_some());
    std::thread::sleep(std::time::Duration::from_millis(500));
    h.run_steps(5);
    for _ in tabs {
        until(&mut h, "a scan warning", |a| a.confirm.is_some());
        h.run_steps(2);
        h.get_by_label("Run anyway").click();
        h.run_steps(2);
    }
    until(&mut h, "both queries", |a| {
        tabs.iter().all(|&i| a.docs[i].output.is_some())
    });
}

#[cfg(feature = "dynamodb")]
#[test]
fn a_scan_that_cant_be_checked_says_so() {
    let dir = tempfile::tempdir().unwrap();
    dynamodb_profile(dir.path());
    let mut h = app(dir.path());
    until(&mut h, "the profiles", |a| !a.profiles.is_empty());
    let doc = &mut h.state_mut().docs[0];
    doc.profile = Some("orders".into());
    doc.text = r#"SELECT * FROM "orders" WHERE total > 1"#.into();
    let ctx = h.ctx.clone();
    h.state_mut().run(&ctx, true);
    until(&mut h, "the warning", |a| a.confirm.is_some());
    h.run_steps(2);
    h.get_by_label_contains("Run without the scan check?");
    h.get_by_label_contains("Couldn't tell whether this scans orders");
}
