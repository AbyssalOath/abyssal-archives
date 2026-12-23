//! /admin/update against a real MariaDB (TEST_DATABASE_URL), with a stand-in for
//! GitHub and for the host's side of the updates folder.

mod common;

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use common::*;
use filehost::totp;

const PW: &str = "correct horse battery staple";
const SNAP: &str = "20260102-030405-v0.0.9";

fn status(service: bool, running: &str) -> String {
    format!(
        r#"{{"service":{service},"running":{running},"last":{{"op":"update","from":"0.0.9","to":"0.1.0","ok":true,"message":"Updated from 0.0.9 to 0.1.0.","finished":1767323045}},"snapshots":[{{"id":"{SNAP}","version":"0.0.9","kind":"update","created":1767323045,"bytes":5}}],"free":5000000000000,"needed":4000000,"keep":3}}"#
    )
}

/// What the stand-in for GitHub answers, and the headers it was sent.
type Github = Arc<Mutex<(StatusCode, String, Vec<HeaderMap>)>>;

async fn github() -> (String, Github) {
    let shared: Github = Arc::new(Mutex::new((StatusCode::NOT_FOUND, "{}".into(), vec![])));
    let state = shared.clone();
    let app = axum::Router::new().route(
        "/repos/AbyssalOath/abyssal-archives/releases/latest",
        axum::routing::get(move |h: HeaderMap| async move {
            let mut s = state.lock().unwrap();
            let known = h.get("if-none-match").is_some_and(|v| v == "\"e1\"");
            s.2.push(h);
            if known {
                return StatusCode::NOT_MODIFIED.into_response();
            }
            (s.0, [("etag", "\"e1\"")], s.1.clone()).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, shared)
}

#[tokio::test]
async fn update_page() {
    let (api, github) = github().await;
    let updates = tempfile::tempdir().unwrap();
    std::fs::create_dir(updates.path().join("request")).unwrap();
    std::fs::create_dir(updates.path().join("status")).unwrap();
    let request = updates.path().join("request/request");
    let status_file = updates.path().join("status/status.json");
    let env = [
        ("TOTP_ENABLED", "true".to_string()),
        (
            "TOTP_ENCRYPTION_KEY",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".to_string(),
        ),
        ("UPDATE_API_OVERRIDE", api),
        ("UPDATES_PATH", updates.path().display().to_string()),
    ];
    let Some((state, _dir)) = test_state(&env).await else {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return;
    };
    let db = state.db.clone();
    let app = filehost::app(state.clone());
    let mut admin = Client::new(app.clone());
    let csrf = csrf_from(&admin.get("/setup").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "admin"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    admin.post_form("/setup", &fields).await;
    let current = env!("CARGO_PKG_VERSION");

    // The version is for administrators only.
    let page = admin.get("/admin/update").await.text();
    let csrf = csrf_from(&page);
    assert!(page.contains(&format!(
        "<a class=\"version\" href=\"/admin/update\">v{current}</a>"
    )));
    let mut visitor = Client::new(app.clone());
    let home = visitor.get("/").await.text();
    assert!(!home.contains("class=\"version") && !home.contains(&format!("v{current}")));
    assert_eq!(
        visitor.get("/admin/update").await.status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(github.lock().unwrap().2.len(), 0, "nothing asked by itself");

    // No release yet; then not again within a minute.
    let only_csrf = [("csrf", csrf.as_str())];
    let r = admin.post_form("/admin/update/check", &only_csrf).await;
    assert_eq!(r.location(), "/admin/update?msg=checked");
    let r = admin.post_form("/admin/update/check", &only_csrf).await;
    assert_eq!(r.location(), "/admin/update?msg=wait");
    {
        let g = github.lock().unwrap();
        assert_eq!(g.2.len(), 1);
        // Nothing about this site.
        let sent = format!("{:?}", g.2[0]);
        assert!(
            !sent.contains(current) && !sent.contains("Security Test"),
            "{sent}"
        );
        assert_eq!(g.2[0]["user-agent"], "abyssal-archives");
    }
    assert!(
        admin
            .get("/admin/update")
            .await
            .text()
            .contains("newest version")
    );

    // Odd answers are errors, never a version.
    for (code, body) in [
        (StatusCode::OK, r#"{"tag_name":"v9.9.9<script>"}"#),
        (StatusCode::OK, "not json"),
        (StatusCode::FORBIDDEN, "{}"),
    ] {
        *github.lock().unwrap() = (code, body.into(), vec![]);
        *state.update.lock().unwrap() = Default::default();
        filehost::update::check(&state).await;
        let c = state.update.lock().unwrap().clone();
        assert!(c.error.is_some() && c.latest.is_none(), "{body}");
    }

    // A newer one, then an unchanged answer.
    *github.lock().unwrap() = (StatusCode::OK, r#"{"tag_name":"v9.9.9"}"#.into(), vec![]);
    *state.update.lock().unwrap() = Default::default();
    filehost::update::check(&state).await;
    let notice = format!("v{current} -&gt; v9.9.9 update available");
    assert!(admin.get("/admin").await.text().contains(&notice));
    assert!(!visitor.get("/").await.text().contains("9.9.9"));

    // Without the host's part, the page says what to run instead.
    let page = admin.get("/admin/update").await.text();
    assert!(page.contains("scripts/update.sh apply") && !page.contains("Update now"));
    std::fs::write(&status_file, status(true, "null")).unwrap();
    let page = admin.get("/admin/update").await.text();
    assert!(page.contains("Update now") && page.contains("Undo this update"));
    assert!(page.contains("Updated from 0.0.9 to 0.1.0."));

    // Only what makes sense can be confirmed.
    for bad in [
        "update/9.9.8",
        "update/0.0.1",
        "undo/20260102-030405-v0.0.8",
        "undo/..%2F..%2Fetc",
        "snapshot/x",
        "shell/now",
    ] {
        let r = admin.get(&format!("/admin/update/confirm/{bad}")).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{bad}");
    }
    let url = "/admin/update/confirm/update/9.9.9";
    let wrong = [("csrf", csrf.as_str()), ("password", "wrong")];
    let r = admin.post_form(url, &wrong).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let right = [("csrf", csrf.as_str()), ("password", PW)];
    let no_csrf = [("csrf", "x"), ("password", PW)];
    assert_eq!(
        admin.post_form(url, &no_csrf).await.status,
        StatusCode::FORBIDDEN
    );
    assert!(!request.exists());
    assert_eq!(
        admin.post_form(url, &right).await.location(),
        "/admin/update"
    );
    assert_eq!(std::fs::read_to_string(&request).unwrap(), "update 9.9.9\n");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&request).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644, "the host's user can read it");

    // One at a time.
    assert!(
        admin
            .get("/admin/update")
            .await
            .text()
            .contains("Asked the server")
    );
    assert_eq!(
        admin.post_form(url, &right).await.status,
        StatusCode::BAD_REQUEST
    );
    std::fs::remove_file(&request).unwrap();
    std::fs::write(
        &status_file,
        status(true, r#"{"op":"update","step":"start"}"#),
    )
    .unwrap();
    assert!(
        admin
            .get("/admin/update")
            .await
            .text()
            .contains("Updating.")
    );
    assert_eq!(
        admin.post_form(url, &right).await.status,
        StatusCode::BAD_REQUEST
    );
    std::fs::write(&status_file, status(false, "null")).unwrap();
    assert_eq!(
        admin.post_form(url, &right).await.status,
        StatusCode::BAD_REQUEST
    );
    std::fs::write(&status_file, status(true, "null")).unwrap();
    assert!(!request.exists());

    // Undo names what gets lost, and asks for the second factor if there is one.
    let codes = totp::new_recovery_codes();
    let hashes: Vec<String> = codes.iter().map(|c| totp::recovery_hash(c)).collect();
    let id: i64 = sqlx::query_scalar("SELECT id FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    filehost::db::queries::replace_recovery_codes(&db, id, &hashes)
        .await
        .unwrap();
    filehost::db::queries::set_pending_totp(&db, id, b"x")
        .await
        .unwrap();
    filehost::db::queries::enable_totp(&db, id).await.unwrap();
    let url = format!("/admin/update/confirm/undo/{SNAP}");
    let page = admin.get(&url).await.text();
    assert!(
        page.contains("Return to v0.0.9") && page.contains("<li>1 account</li>"),
        "{page}"
    );
    assert_eq!(
        admin.post_form(&url, &right).await.status,
        StatusCode::BAD_REQUEST
    );
    assert!(!request.exists(), "the password alone is not enough");
    let with_code = [
        ("csrf", csrf.as_str()),
        ("password", PW),
        ("code", codes[0].as_str()),
    ];
    assert_eq!(
        admin.post_form(&url, &with_code).await.location(),
        "/admin/update"
    );
    assert_eq!(
        std::fs::read_to_string(&request).unwrap(),
        format!("undo {SNAP}\n")
    );
    std::fs::remove_file(&request).unwrap();
    let with_code = [
        ("csrf", csrf.as_str()),
        ("password", PW),
        ("code", codes[1].as_str()),
    ];
    let r = admin
        .post_form("/admin/update/confirm/snapshot/now", &with_code)
        .await;
    assert_eq!(r.location(), "/admin/update");
    assert_eq!(std::fs::read_to_string(&request).unwrap(), "snapshot\n");

    // The hourly switch is kept, and saving the other settings leaves it alone.
    let on = [("csrf", csrf.as_str()), ("hourly", "1")];
    admin.post_form("/admin/update/hourly", &on).await;
    assert!(state.site().update_check_hourly);
    let site = filehost::settings::load(&db).await.unwrap();
    assert!(site.update_check_hourly);

    // All of it is in the log, failures too; a new version as well.
    let log: Vec<(String, String, i8)> =
        sqlx::query_as("SELECT action, target, failed FROM audit_log")
            .fetch_all(&db)
            .await
            .unwrap();
    for (action, target, failed) in [
        ("update-site", "9.9.9", 0),
        ("undo-update", SNAP, 0),
        ("snapshot-site", "", 0),
        ("password-check", "", 1),
        ("second-factor", "", 1),
        ("settings", "updates", 0),
    ] {
        let entry = (action.to_string(), target.to_string(), failed);
        assert!(log.contains(&entry), "{entry:?} in {log:?}");
    }
    assert!(!log.iter().any(|l| l.0 == "version-changed"), "a new site");
    filehost::db::queries::set_setting(&db, "app.version", "0.0.9")
        .await
        .unwrap();
    let env = test_env(_dir.path(), &env);
    let config = filehost::config::Config::from_lookup(|k| env.get(k).cloned()).unwrap();
    filehost::state::AppState::init(config).await.unwrap();
    let what: String =
        sqlx::query_scalar("SELECT target FROM audit_log WHERE action = 'version-changed'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(what, format!("0.0.9 -> {current}"));
}
