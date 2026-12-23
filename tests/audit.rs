//! The audit log (/admin/log) against a real MariaDB (TEST_DATABASE_URL):
//! what is recorded, with which address and outcome, and what never is.

mod common;

use axum::http::StatusCode;
use common::*;

const PW: &str = "correct horse battery staple";
/// Typed into the username field by mistake.
const SLIP: &str = "my-secret-password-123";

type Row = (String, Option<String>, String, String, Option<String>, bool);

async fn rows(db: &sqlx::MySqlPool, action: &str) -> Vec<Row> {
    sqlx::query_as(
        "SELECT username, source, action, target, detail, failed FROM audit_log \
         WHERE action = ? ORDER BY id",
    )
    .bind(action)
    .fetch_all(db)
    .await
    .unwrap()
}

/// The newest entry for `action`: (who, from, what, details, failed).
async fn last(db: &sqlx::MySqlPool, action: &str) -> (String, String, String, String, bool) {
    let all = rows(db, action).await;
    let r = all
        .last()
        .unwrap_or_else(|| panic!("no {action} entry"))
        .clone();
    (
        r.0,
        r.1.unwrap_or_default(),
        r.3,
        r.4.unwrap_or_default(),
        r.5,
    )
}

fn client(app: &axum::Router, ip: &str) -> Client {
    let mut c = Client::new(app.clone());
    c.peer = Some(format!("{ip}:4000").parse().unwrap());
    c
}

async fn login(c: &mut Client, user: &str, pw: &str) -> Resp {
    let csrf = csrf_from(&c.get("/login").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", user),
        ("password", pw),
    ];
    c.post_form("/login", &fields).await
}

async fn post(c: &mut Client, page: &str, uri: &str, extra: &[(&str, &str)]) -> Resp {
    let csrf = csrf_from(&c.get(page).await.text());
    let mut fields = vec![("csrf", csrf.as_str())];
    fields.extend_from_slice(extra);
    let r = c.post_form(uri, &fields).await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status == StatusCode::OK,
        "{uri}: {} {}",
        r.status,
        r.text()
    );
    r
}

/// One test function: the scenarios share (and wipe) one database.
#[tokio::test(flavor = "multi_thread")]
async fn audit_log() {
    if std::env::var("TEST_DATABASE_URL").is_err() {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return;
    }
    events().await;
    no_addresses().await;
}

async fn events() {
    let (app, db, dir) = test_app(&[]).await.unwrap();
    let mut admin = client(&app, "198.51.100.7");
    let csrf = csrf_from(&admin.get("/setup").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "admin"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    admin.post_form("/setup", &fields).await;
    let (who, from, ..) = last(&db, "setup").await;
    assert_eq!(
        (who.as_str(), from.as_str()),
        ("admin", "198.51.100.0/24"),
        "addresses are truncated by default"
    );

    // ---- accounts and settings
    let member = [
        ("username", "alice"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    post(&mut admin, "/admin/users", "/admin/users", &member).await;
    assert_eq!(last(&db, "create-account").await.2, "alice");
    let alice_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'alice'")
        .fetch_one(&db)
        .await
        .unwrap();
    let uri = format!("/admin/users/{alice_id}/limits");
    post(&mut admin, "/admin/users", &uri, &[("upload_limit", "5M")]).await;
    let (_, _, target, detail, _) = last(&db, "account-limits").await;
    assert_eq!(target, "alice");
    assert!(detail.contains("quota default"), "{detail}");
    let site = [
        ("site_name", "Renamed"),
        ("review_member_uploads", "1"),
        ("contact_email", "private@example.org"),
    ];
    post(&mut admin, "/admin/settings", "/admin/settings", &site).await;
    let detail = last(&db, "settings").await.3;
    assert!(detail.contains("-> Renamed"), "{detail}");
    assert!(detail.contains("contact e-mail changed"), "{detail}");
    assert!(!detail.contains("private@example.org"), "{detail}");
    let count = rows(&db, "settings").await.len();
    post(&mut admin, "/admin/settings", "/admin/settings", &site).await;
    assert_eq!(rows(&db, "settings").await.len(), count, "nothing changed");

    // ---- sign-ins
    let mut alice = client(&app, "203.0.113.9");
    login(&mut alice, "alice", "wrong password").await;
    let (who, from, _, detail, failed) = last(&db, "sign-in").await;
    assert_eq!((who.as_str(), from.as_str()), ("alice", "203.0.113.0/24"));
    assert_eq!((detail.as_str(), failed), ("wrong password", true));
    login(&mut alice, SLIP, PW).await;
    let (who, _, _, detail, failed) = last(&db, "sign-in").await;
    assert_eq!(who, "(unknown account)");
    assert_eq!((detail.as_str(), failed), ("no such account", true));
    assert_eq!(login(&mut alice, "alice", PW).await.location(), "/my");
    let (who, _, _, detail, failed) = last(&db, "sign-in").await;
    assert_eq!((who.as_str(), detail.as_str()), ("alice", "password"));
    assert!(!failed);

    // A guesser: the failure that starts the lockout is the last entry.
    let mut guesser = client(&app, "192.0.2.1");
    let before = rows(&db, "sign-in").await.len();
    for _ in 0..12 {
        login(&mut guesser, "nobody", "guess guess guess").await;
    }
    assert_eq!(rows(&db, "sign-in").await.len(), before + 5);
    let detail = last(&db, "sign-in").await.3;
    assert!(detail.contains("further attempts blocked for"), "{detail}");

    // ---- content, as a member under review
    let new = [("name", "Tool <b>"), ("slug", "tool")];
    post(&mut alice, "/my/projects", "/my/projects", &new).await;
    assert_eq!(last(&db, "create-project").await.3, "pending");
    let pid: i64 = sqlx::query_scalar("SELECT id FROM projects")
        .fetch_one(&db)
        .await
        .unwrap();
    let uri = format!("/my/projects/{pid}/edit");
    post(
        &mut alice,
        &uri,
        &uri,
        &[("name", "Tool"), ("slug", "tool2")],
    )
    .await;
    let (_, _, target, detail, _) = last(&db, "edit-project").await;
    assert_eq!(target, "tool", "named as it was before");
    assert_eq!(
        detail,
        "slug tool -> tool2; name Tool <b> -> Tool; sent for review"
    );
    let uri = format!("/my/projects/{pid}/releases");
    post(&mut alice, &uri, &uri, &[("version", "v1")]).await;
    assert_eq!(last(&db, "create-release").await.2, "tool2/v1");
    let rid: i64 = sqlx::query_scalar("SELECT id FROM releases")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(last(&db, "create-release").await.3, "draft");
    let files = format!("/my/releases/{rid}/files");
    let csrf = csrf_from(&alice.get(&files).await.text());
    let r = alice
        .post_files(
            &format!("/my/releases/{rid}/upload"),
            &csrf,
            &[("a.bin", b"aaaa"), ("b.bin", b"bbbb")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.text());
    let up = rows(&db, "upload-file").await;
    assert_eq!(up.len(), 2, "one entry per file");
    assert_eq!(up[0].3, "tool2/v1/a.bin");
    assert!(up[1].4.as_ref().unwrap().contains("SHA-256 "));

    // ---- downloads: only while unpublished
    let fid: i64 = sqlx::query_scalar("SELECT id FROM files WHERE filename = 'a.bin'")
        .fetch_one(&db)
        .await
        .unwrap();
    let r = admin.get(&format!("/admin/files/{fid}/download")).await;
    assert_eq!(r.status, StatusCode::OK);
    let (who, _, target, ..) = last(&db, "download-unpublished").await;
    assert_eq!((who.as_str(), target.as_str()), ("admin", "tool2/v1/a.bin"));
    let uri = format!("/my/files/{fid}/download");
    let r = alice.get_with(&uri, "range", "bytes=1-2").await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(last(&db, "download-unpublished").await.3, "bytes=1-2");
    let csrf = csrf_from(&alice.get(&files).await.text());
    publish(&mut alice, &csrf, "/my", rid).await;
    let (who, _, target, detail, _) = last(&db, "submit-release").await;
    assert_eq!((who.as_str(), target.as_str()), ("alice", "tool2/v1"));
    assert_eq!(detail, "was draft");
    for (what, id) in [("projects", pid), ("releases", rid)] {
        let uri = format!("/admin/{what}/{id}/review");
        post(
            &mut admin,
            "/admin/review",
            &uri,
            &[("decision", "approve")],
        )
        .await;
    }
    assert_eq!(last(&db, "publish-release").await.2, "tool2/v1");
    let count = rows(&db, "download-unpublished").await.len();
    assert_eq!(alice.get(&uri).await.status, StatusCode::OK);
    let public = Client::new(app.clone()).get("/p/tool2/v1/a.bin").await;
    assert_eq!(public.status, StatusCode::OK);
    assert_eq!(
        rows(&db, "download-unpublished").await.len(),
        count,
        "public downloads are never recorded"
    );

    // ---- import, integrity check, mirror
    std::fs::write(dir.path().join("incoming/c.bin"), b"cccc").unwrap();
    let files = format!("/admin/releases/{rid}/files");
    let uri = format!("/admin/releases/{rid}/import");
    post(&mut admin, &files, &uri, &[("path", "c.bin")]).await;
    let (_, _, target, detail, _) = last(&db, "import-files").await;
    assert_eq!(target, "tool2/v1");
    assert!(detail.ends_with(": c.bin"), "{detail}");
    post(&mut admin, "/admin", "/admin/integrity", &[]).await;
    last(&db, "integrity-check").await;
    let uri = format!("/admin/files/{fid}/mirrors");
    let mirror = [("url", "https://example.org/a.bin"), ("kind", "http")];
    post(&mut admin, &uri, &uri, &mirror).await;
    let (_, _, target, detail, _) = last(&db, "mirror-add").await;
    assert_eq!(target, "tool2/v1/a.bin");
    assert_eq!(detail, "https://example.org/a.bin");

    // ---- own password: a wrong one, then a change
    let bad = [("current", "nope"), ("new", "x"), ("confirm", "x")];
    let csrf = csrf_from(&alice.get("/my/password").await.text());
    let mut fields = vec![("csrf", csrf.as_str())];
    fields.extend(bad);
    let r = alice.post_form("/my/password", &fields).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let (who, _, _, _, failed) = last(&db, "password-check").await;
    assert_eq!((who.as_str(), failed), ("alice", true));
    let new = "another long password";
    let good = [("current", PW), ("new", new), ("confirm", new)];
    post(&mut alice, "/my/password", "/my/password", &good).await;
    assert_eq!(last(&db, "password-change").await.0, "alice");
    post(&mut alice, "/my/projects", "/logout", &[]).await;
    assert_eq!(last(&db, "sign-out").await.0, "alice");

    // A disabled account with the right password.
    let uri = format!("/admin/users/{alice_id}/disable");
    post(&mut admin, "/admin/users", &uri, &[]).await;
    assert_eq!(last(&db, "account-disable").await.2, "alice");
    assert_eq!(
        login(&mut alice, "alice", new).await.status,
        StatusCode::FORBIDDEN
    );
    let (_, _, _, detail, failed) = last(&db, "sign-in").await;
    assert!(detail.contains("disabled") && failed, "{detail}");

    // ---- nothing secret, whatever was typed
    let secrets: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE CONCAT_WS(' ', username, target, detail) LIKE ? \
         OR CONCAT_WS(' ', username, target, detail) LIKE ? \
         OR CONCAT_WS(' ', username, target, detail) LIKE ?",
    )
    .bind(format!("%{SLIP}%"))
    .bind(format!("%{PW}%"))
    .bind(format!("%{new}%"))
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(secrets, 0);

    // ---- the page: escaped, filtered, paged, administrators only
    let page = admin.get("/admin/log").await.text();
    assert!(page.contains("Tool &#60;b&#62;") && !page.contains("Tool <b>"));
    assert!(page.contains("203.0.113.0/24"));
    let page = admin
        .get("/admin/log?user=alice&action=sign-in&failed=1")
        .await
        .text();
    assert!(page.contains("wrong password"));
    assert!(!page.contains("no such account") && !page.contains("<td>sign-out</td>"));
    let page = admin.get("/admin/log?user=&action=").await.text();
    assert!(page.contains("<td>sign-out</td>"), "blank filters show all");
    for n in 0..205 {
        sqlx::query("INSERT INTO audit_log (username, action, target) VALUES ('bulk', 'x', ?)")
            .bind(format!("bulk-{n:03}"))
            .execute(&db)
            .await
            .unwrap();
    }
    let page = admin.get("/admin/log?user=bulk").await.text();
    assert!(page.contains("bulk-204") && !page.contains("bulk-004"));
    let start = page.find("/admin/log?before=").expect("older link");
    let link = page[start..].split('"').next().unwrap();
    let link = link.replace("&#38;", "&").replace("&amp;", "&");
    let page = admin.get(&link).await.text();
    assert!(page.contains("bulk-004") && !page.contains("bulk-005"));
    assert!(!page.contains("Older entries"));
    let mut anon = Client::new(app.clone());
    assert_eq!(anon.get("/admin/log").await.location(), "/login");
    let uri = format!("/admin/users/{alice_id}/enable");
    post(&mut admin, "/admin/users", &uri, &[]).await;
    login(&mut alice, "alice", new).await;
    assert_eq!(alice.get("/admin/log").await.status, StatusCode::FORBIDDEN);

    // ---- retention
    sqlx::query("UPDATE audit_log SET created_at = NOW() - INTERVAL 31 DAY WHERE action = 'x'")
        .execute(&db)
        .await
        .unwrap();
    let deleted = filehost::db::queries::delete_old_audit(&db, 32)
        .await
        .unwrap();
    assert_eq!(deleted, 0);
    let deleted = filehost::db::queries::delete_old_audit(&db, 30)
        .await
        .unwrap();
    assert_eq!(deleted, 205);
    assert!(!rows(&db, "sign-in").await.is_empty(), "recent ones stay");

    // ---- the command line
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_filehost"))
        .args(["admin", "reset-2fa", "alice"])
        .env_clear()
        .envs(test_env(dir.path(), &[]))
        .output()
        .unwrap();
    assert!(status.status.success());
    let (who, from, target, ..) = last(&db, "account-reset-2fa").await;
    assert_eq!(
        (who.as_str(), from.as_str(), target.as_str()),
        ("(command line)", "", "alice")
    );
}

/// LOG_IP_MODE=none keeps addresses out of the audit log too.
async fn no_addresses() {
    let (app, db, _dir) = test_app(&[("LOG_IP_MODE", "none".into())]).await.unwrap();
    let mut c = client(&app, "203.0.113.9");
    let csrf = csrf_from(&c.get("/setup").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "admin"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    c.post_form("/setup", &fields).await;
    login(&mut c, "admin", "wrong password").await;
    let with_source: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE source IS NOT NULL")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(with_source, 0);
    assert_eq!(rows(&db, "sign-in").await.len(), 1);
}
