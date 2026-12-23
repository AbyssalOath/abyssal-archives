//! Drafts and renamed projects/releases, against a real MariaDB
//! (TEST_DATABASE_URL): what is hidden, who may publish, and where old
//! links lead.

mod common;

use axum::Router;
use axum::http::{StatusCode, header};
use common::*;

const PW: &str = "correct horse battery staple";

struct Site {
    app: Router,
    db: sqlx::MySqlPool,
    admin: Client,
    anon: Client,
    _dir: tempfile::TempDir,
}

/// A signed-in browser and its CSRF token.
struct User {
    c: Client,
    csrf: String,
    base: &'static str,
}

impl User {
    async fn post(&mut self, path: &str, fields: &[(&str, &str)]) -> Resp {
        let mut all = vec![("csrf", self.csrf.as_str())];
        all.extend_from_slice(fields);
        let uri = format!("{}{path}", self.base);
        self.c.post_form(&uri, &all).await
    }

    /// Posts and expects success (a redirect).
    async fn ok(&mut self, path: &str, fields: &[(&str, &str)]) -> Resp {
        let r = self.post(path, fields).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}: {}", r.text());
        r
    }

    async fn project(&mut self, db: &sqlx::MySqlPool, slug: &str) -> i64 {
        self.ok("/projects", &[("name", slug), ("slug", slug)])
            .await;
        id(db, "SELECT id FROM projects WHERE slug = ?", slug).await
    }

    /// A draft release with one file.
    async fn release(&mut self, project: i64, version: &str) -> i64 {
        let r = self
            .ok(
                &format!("/projects/{project}/releases"),
                &[("version", version)],
            )
            .await;
        let release = r.location().split('/').nth(3).unwrap().parse().unwrap();
        let uri = format!("{}/releases/{release}/upload", self.base);
        let r = self
            .c
            .post_multipart(&uri, &self.csrf, "a b.iso", version.as_bytes())
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.text());
        release
    }

    async fn action(&mut self, release: i64, action: &str) -> Resp {
        self.post(
            &format!("/releases/{release}/publish"),
            &[("action", action)],
        )
        .await
    }

    async fn rename_project(&mut self, project: i64, slug: &str) -> Resp {
        self.post(
            &format!("/projects/{project}/edit"),
            &[("name", slug), ("slug", slug)],
        )
        .await
    }

    async fn rename_release(&mut self, release: i64, version: &str) {
        self.ok(
            &format!("/releases/{release}/edit"),
            &[("version", version)],
        )
        .await;
    }
}

async fn id(db: &sqlx::MySqlPool, sql: &'static str, value: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(value)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn status_of(db: &sqlx::MySqlPool, release: i64) -> String {
    sqlx::query_scalar("SELECT review_status FROM releases WHERE id = ?")
        .bind(release)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn site() -> (Site, User) {
    let (app, db, dir) = test_app(&[]).await.unwrap();
    let mut c = Client::new(app.clone());
    let csrf = csrf_from(&c.get("/setup").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "admin"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    c.post_form("/setup", &fields).await;
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    for name in ["alice", "bob"] {
        filehost::db::queries::create_member(&db, name, &hash, "active", None)
            .await
            .unwrap();
    }
    let admin = sign_in(&app, "admin", "/admin").await;
    let site = Site {
        anon: Client::new(app.clone()),
        admin: Client::new(app.clone()),
        app,
        db,
        _dir: dir,
    };
    (site, admin)
}

async fn sign_in(app: &Router, name: &str, base: &'static str) -> User {
    let mut c = Client::new(app.clone());
    let csrf = csrf_from(&c.get("/login").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", name),
        ("password", PW),
    ];
    c.post_form("/login", &fields).await;
    let csrf = csrf_from(&c.get(&format!("{base}/projects")).await.text());
    User { c, csrf, base }
}

async fn review_setting(admin: &mut User, on: bool) {
    let mut fields = vec![("site_name", "Drafts")];
    if on {
        fields.push(("review_member_uploads", "1"));
    }
    let r = admin.post("/settings", &fields).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}

/// One test function: the scenarios share (and wipe) one database.
#[tokio::test(flavor = "multi_thread")]
async fn drafts_and_old_names() {
    if std::env::var("TEST_DATABASE_URL").is_err() {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return;
    }
    drafts().await;
    old_names().await;
    name_ownership().await;
    prereleases().await;
    footer_and_icon().await;
}

async fn drafts() {
    let (mut s, mut admin) = site().await;
    let tool = admin.project(&s.db, "tool").await;
    let v1 = admin.release(tool, "v1").await;
    let file = id(&s.db, "SELECT id FROM files WHERE release_id = ?", "1").await;
    let public = [
        "/p/tool/v1".to_string(),
        "/p/tool/v1/a%20b.iso".into(),
        "/p/tool/v1/SHA256SUMS".into(),
        "/p/tool/v1/files.json".into(),
        "/p/tool/latest".into(),
        format!("/download/{file}"),
        format!("/download/{file}/sha256"),
    ];

    // Hidden everywhere, for the administrator's own releases too.
    for path in &public {
        assert_eq!(
            s.anon.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let page = s.anon.get("/p/tool").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.text().contains("v1"), "not listed");
    assert!(!s.anon.get("/").await.text().contains("v1"));
    let files = format!("/admin/releases/{v1}/files");
    let page = admin.c.get(&files).await.text();
    assert!(page.contains("status-draft") && page.contains(">Publish</button>"));
    let page = admin.c.get("/admin/review").await.text();
    assert!(!page.contains(&files), "drafts wait for nobody");

    // Editing and uploading keep it a draft.
    admin.rename_release(v1, "v1").await;
    assert_eq!(status_of(&s.db, v1).await, "draft");
    let r = admin.action(v1, "publish").await;
    assert!(r.location().ends_with("msg=published"));
    for path in &public {
        let st = s.anon.get(path).await.status;
        assert!(
            st.is_success() || st == StatusCode::SEE_OTHER,
            "{path}: {st}"
        );
    }
    // Back to draft: hidden again, files kept.
    admin.action(v1, "draft").await;
    assert_eq!(s.anon.get("/p/tool/v1").await.status, StatusCode::NOT_FOUND);
    let own = format!("/admin/files/{file}/download");
    assert_eq!(admin.c.get(&own).await.status, StatusCode::OK);
    let r = admin.action(v1, "nonsense").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // Members, review on: publishing means submitting.
    review_setting(&mut admin, true).await;
    let mut alice = sign_in(&s.app, "alice", "/my").await;
    let mut bob = sign_in(&s.app, "bob", "/my").await;
    let own = alice.project(&s.db, "own").await;
    let r1 = alice.release(own, "1.0").await;
    alice.rename_release(r1, "1.1").await;
    assert_eq!(status_of(&s.db, r1).await, "draft", "edits and uploads");
    let r = bob.action(r1, "publish").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "someone else's");
    let r = alice.action(r1, "publish").await;
    assert!(r.location().ends_with("msg=submitted"));
    assert_eq!(status_of(&s.db, r1).await, "pending");
    alice.action(r1, "publish").await;
    assert_eq!(status_of(&s.db, r1).await, "pending", "not published");
    alice.action(r1, "draft").await;
    assert_eq!(status_of(&s.db, r1).await, "draft", "taken back");

    // Review off: members publish, but a rejection stands.
    alice.action(r1, "publish").await;
    let no = [("decision", "reject"), ("note", "no thanks")];
    admin.ok(&format!("/releases/{r1}/review"), &no).await;
    review_setting(&mut admin, false).await;
    for action in ["publish", "draft"] {
        let r = alice.action(r1, action).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{action}");
        assert_eq!(status_of(&s.db, r1).await, "rejected", "{action}");
    }
    let r2 = alice.release(own, "2.0").await;
    alice.action(r2, "publish").await;
    assert_eq!(status_of(&s.db, r2).await, "approved");
    // Review on again: a rejected release can be submitted, not published.
    review_setting(&mut admin, true).await;
    alice.action(r1, "publish").await;
    assert_eq!(status_of(&s.db, r1).await, "pending");
    // No CSRF token, no change.
    let uri = format!("/admin/releases/{v1}/publish");
    let r = admin
        .c
        .post_form(&uri, &[("csrf", "x"), ("action", "publish")])
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(s.admin.get("/admin").await.location(), "/login");
}

async fn old_names() {
    let (mut s, mut admin) = site().await;
    let a = admin.project(&s.db, "first").await;
    let v1 = admin.release(a, "v1").await;
    admin.action(v1, "publish").await;
    let file = id(&s.db, "SELECT id FROM files WHERE release_id = ?", "1").await;
    admin.ok(&format!("/files/{file}/recommend"), &[]).await;

    // Both renamed, the project twice: always one redirect to the end.
    assert_eq!(
        admin.rename_project(a, "second").await.status,
        StatusCode::SEE_OTHER
    );
    admin.rename_release(v1, "v1/final").await;
    admin.rename_project(a, "third").await;
    for (old, new) in [
        ("/p/first", "/p/third"),
        ("/p/second", "/p/third"),
        ("/p/first/v1", "/p/third/v1%2Ffinal"),
        ("/p/third/v1", "/p/third/v1%2Ffinal"),
        ("/p/second/v1%2Ffinal", "/p/third/v1%2Ffinal"),
        ("/p/first/v1/a%20b.iso", "/p/third/v1%2Ffinal/a%20b.iso"),
        ("/p/first/v1/SHA256SUMS", "/p/third/v1%2Ffinal/SHA256SUMS"),
        ("/p/first/v1/files.json", "/p/third/v1%2Ffinal/files.json"),
        ("/p/first/latest", "/p/third/latest"),
        ("/p/first/latest/download", "/p/third/latest/download"),
    ] {
        let r = s.anon.get(old).await;
        assert_eq!(r.status, StatusCode::FOUND, "{old}");
        assert_eq!(r.location(), new, "{old}");
        assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");
        let r = s.anon.get(new).await;
        assert!(
            r.status == StatusCode::OK || r.status == StatusCode::SEE_OTHER,
            "{new}: {}",
            r.status
        );
    }
    let r = s.anon.get("/p/third/v1%2Ffinal/a%20b.iso").await;
    assert_eq!(r.body, b"v1");
    // HEAD and resumed downloads are redirected as well.
    for method in ["HEAD", "GET"] {
        let req = axum::http::Request::builder()
            .method(method)
            .uri("/p/first/v1/a%20b.iso")
            .header(header::RANGE, "bytes=1-")
            .body(axum::body::Body::empty())
            .unwrap();
        let r = tower::ServiceExt::oneshot(s.app.clone(), req)
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FOUND, "{method}");
        assert_eq!(
            r.headers()[header::LOCATION],
            "/p/third/v1%2Ffinal/a%20b.iso"
        );
    }
    // Really missing things stay a 404, without a loop.
    for path in [
        "/p/third/v1%2Ffinal/nope.iso",
        "/p/third/nope",
        "/p/nope",
        "/p/first/nope",
        "/p/%ff",
        "/p/first/%ff",
    ] {
        let st = s.anon.get(path).await.status;
        assert!(
            st == StatusCode::NOT_FOUND || st == StatusCode::BAD_REQUEST,
            "{path}: {st}"
        );
    }

    // Hidden: old links say nothing about the new name.
    admin.action(v1, "draft").await;
    assert_eq!(
        s.anon.get("/p/first/v1").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(s.anon.get("/p/first").await.location(), "/p/third");
    admin.action(v1, "publish").await;
    let hide = [("decision", "reject")];
    admin.ok(&format!("/projects/{a}/review"), &hide).await;
    for path in ["/p/first", "/p/first/v1", "/p/first/latest"] {
        assert_eq!(
            s.anon.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    // Renamed while hidden: the name was public, so its links still work.
    admin.rename_project(a, "fourth").await;
    let show = [("decision", "approve")];
    admin.ok(&format!("/projects/{a}/review"), &show).await;
    assert_eq!(s.anon.get("/p/third").await.location(), "/p/fourth");
    assert_eq!(s.anon.get("/p/first").await.location(), "/p/fourth");

    // A version name used again: the old link moves over when the new
    // release is published, not while it is a draft.
    let again = admin.release(a, "v1").await;
    assert_eq!(
        s.anon.get("/p/fourth/v1").await.location(),
        "/p/fourth/v1%2Ffinal"
    );
    admin.action(again, "publish").await;
    assert_eq!(s.anon.get("/p/fourth/v1").await.status, StatusCode::OK);
    assert_eq!(
        s.anon.get("/p/first/v1").await.location(),
        "/p/fourth/v1",
        "old project name, new release"
    );
    admin.action(again, "draft").await;
    assert_eq!(
        s.anon.get("/p/fourth/v1").await.status,
        StatusCode::NOT_FOUND,
        "does not fall back to the other release"
    );

    // Renamed back: the page is served, nothing points in circles.
    admin.rename_project(a, "first").await;
    assert_eq!(s.anon.get("/p/first").await.status, StatusCode::OK);
    assert_eq!(s.anon.get("/p/fourth").await.location(), "/p/first");

    // Deleting forgets the old names.
    admin
        .ok(&format!("/projects/{a}/delete"), &[("typed", "first")])
        .await;
    assert_eq!(s.anon.get("/p/third").await.status, StatusCode::NOT_FOUND);
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM project_old_names) + (SELECT COUNT(*) FROM release_old_names)",
    )
    .fetch_one(&s.db)
    .await
    .unwrap();
    assert_eq!(left, 0);
}

/// Nobody takes over the links of someone else's project.
async fn name_ownership() {
    let (mut s, mut admin) = site().await;
    review_setting(&mut admin, false).await;
    let mut alice = sign_in(&s.app, "alice", "/my").await;
    let mut bob = sign_in(&s.app, "bob", "/my").await;
    let a = alice.project(&s.db, "popular").await;
    alice.rename_project(a, "popular-tool").await;
    assert_eq!(s.anon.get("/p/popular").await.location(), "/p/popular-tool");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects")
        .fetch_one(&s.db)
        .await
        .unwrap();
    let r = bob
        .post("/projects", &[("name", "x"), ("slug", "popular")])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text().contains("already taken"));
    let b = bob.project(&s.db, "bobs").await;
    let r = bob.rename_project(b, "popular").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text().contains("already taken"));
    let now: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects")
        .fetch_one(&s.db)
        .await
        .unwrap();
    assert_eq!(now, count + 1, "the refused project was not stored");
    assert_eq!(s.anon.get("/p/bobs").await.status, StatusCode::OK);
    assert_eq!(s.anon.get("/p/popular").await.location(), "/p/popular-tool");

    // The owner may use the name again.
    let c = alice.project(&s.db, "popular").await;
    assert_eq!(s.anon.get("/p/popular").await.status, StatusCode::OK);
    alice
        .ok(&format!("/projects/{c}/delete"), &[("confirm", "yes")])
        .await;
    // An administrator may take over anyone's.
    bob.rename_project(b, "bobs-new").await;
    admin.project(&s.db, "bobs").await;
    assert_eq!(s.anon.get("/p/bobs").await.status, StatusCode::OK);

    // Names that were never public are not kept: renaming reserves nothing.
    review_setting(&mut admin, true).await;
    let d = alice.project(&s.db, "squat-1").await;
    for slug in ["squat-2", "squat-3"] {
        alice.rename_project(d, slug).await;
    }
    bob.project(&s.db, "squat-1").await;
    bob.project(&s.db, "squat-2").await;
}

/// "latest" never leads to a test version while there is a normal release.
async fn prereleases() {
    let (mut s, mut admin) = site().await;
    let tool = admin.project(&s.db, "tool").await;
    let public = |v: &str| format!("/p/tool/{v}");
    let mut releases = Vec::new();
    for (version, date, pre) in [
        ("v1-rc", "2026-01-01", true),
        ("v2-rc", "2026-02-01", true),
        ("v1", "2026-01-15", false),
    ] {
        let id = admin.release(tool, version).await;
        let mut fields = vec![("version", version), ("released_at", date)];
        if pre {
            fields.push(("prerelease", "1"));
        }
        admin.ok(&format!("/releases/{id}/edit"), &fields).await;
        let file: i64 = sqlx::query_scalar("SELECT id FROM files WHERE release_id = ?")
            .bind(id)
            .fetch_one(&s.db)
            .await
            .unwrap();
        releases.push((id, file));
    }
    let [rc1, rc2, v1] = releases[..] else {
        unreachable!()
    };

    // Only pre-releases: the newest of them.
    for (id, file) in [rc1, rc2] {
        admin.ok(&format!("/files/{file}/recommend"), &[]).await;
        admin.action(id, "publish").await;
    }
    assert_eq!(
        s.anon.get("/p/tool/latest").await.location(),
        public("v2-rc")
    );
    let r = s.anon.get("/p/tool/latest/download").await;
    assert_eq!(r.location(), "/p/tool/v2-rc/a%20b.iso");

    // A normal release wins although it is older, everywhere.
    admin.action(v1.0, "publish").await;
    assert_eq!(s.anon.get("/p/tool/latest").await.location(), public("v1"));
    let home = s.anon.get("/").await.text();
    assert!(home.contains(">v1<") && !home.contains("v2-rc"), "{home}");
    // Without a recommended file there: nothing, rather than a test version.
    let r = s.anon.get("/p/tool/latest/download").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    admin.ok(&format!("/files/{}/recommend", v1.1), &[]).await;
    let r = s.anon.get("/p/tool/latest/download").await;
    assert_eq!(r.location(), "/p/tool/v1/a%20b.iso");

    // Still public, and labelled.
    let page = s.anon.get(&public("v2-rc")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("Pre-release") && page.text().contains("test version"));
    assert_eq!(
        s.anon
            .get("/p/tool")
            .await
            .text()
            .matches("Pre-release")
            .count(),
        2
    );
    assert!(
        !s.anon
            .get(&public("v1"))
            .await
            .text()
            .contains("Pre-release")
    );
    let json = |t: String| serde_json::from_str::<serde_json::Value>(&t).unwrap();
    let j = json(s.anon.get("/p/tool/v2-rc/files.json").await.text());
    assert_eq!(j["prerelease"], true);
    let j = json(s.anon.get("/p/tool/v1/files.json").await.text());
    assert_eq!(j["prerelease"], false);

    // The form shows it, and unticking it promotes the release.
    let edit = format!("/releases/{}/edit", rc2.0);
    let form = admin.c.get(&format!("/admin{edit}")).await.text();
    assert!(
        form.contains(r#"name="prerelease" value="1" checked"#),
        "{form}"
    );
    let fields = [("version", "v2-rc"), ("released_at", "2026-02-01")];
    admin.ok(&edit, &fields).await;
    assert_eq!(
        s.anon.get("/p/tool/latest").await.location(),
        public("v2-rc")
    );
    let log = admin.c.get("/admin/log").await.text();
    assert!(log.contains("pre-release on"), "{log}");

    // Set when creating a release, too.
    let fields = [("version", "v3-beta"), ("prerelease", "1")];
    admin
        .ok(&format!("/projects/{tool}/releases"), &fields)
        .await;
    let sql = "SELECT prerelease FROM releases WHERE version = ?";
    assert_eq!(id(&s.db, sql, "v3-beta").await, 1);
}

/// On every page, and without telling visitors which version runs here.
async fn footer_and_icon() {
    let (mut s, mut admin) = site().await;
    let link = r#"<a href="https://github.com/AbyssalOath/abyssal-archives" rel="noopener noreferrer">Source code</a>"#;
    let settings = [("site_name", "Drafts"), ("footer_text", "My own footer")];
    admin.post("/settings", &settings).await;
    for path in ["/", "/login", "/no-such-page"] {
        let html = s.anon.get(path).await.text();
        assert!(
            html.contains(link) && html.contains("My own footer"),
            "{path}: {html}"
        );
        assert!(!html.contains(env!("CARGO_PKG_VERSION")), "{path}");
    }
    assert!(admin.c.get("/admin").await.text().contains(link));

    for (path, kind) in [
        ("/favicon.ico", "image/x-icon"),
        ("/static/favicon.svg", "image/svg+xml"),
    ] {
        let r = s.anon.get(path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(r.headers[header::CONTENT_TYPE], kind);
        let etag = r.headers[header::ETAG].to_str().unwrap().to_string();
        let r = s.anon.get_with(path, "if-none-match", &etag).await;
        assert_eq!(r.status, StatusCode::NOT_MODIFIED, "{path}");
    }
}
