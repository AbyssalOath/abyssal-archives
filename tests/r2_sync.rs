//! The R2 sync job end to end: the real job and admin pages against a real
//! MariaDB (TEST_DATABASE_URL) and a minimal in-process S3 server. Skipped
//! when TEST_DATABASE_URL is unset.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use common::{Client, Resp, csrf_from, publish};
use filehost::state::AppState;

const PW: &str = "correct horse battery staple";

/// Stores objects by "bucket/key". Signatures are not checked (unit tests
/// and the MinIO test cover them).
#[derive(Clone, Default)]
struct FakeS3(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    objects: BTreeMap<String, Vec<u8>>,
    /// Uploads received, finished or not.
    puts: Vec<String>,
    /// Uploads wait while this is set.
    hold: bool,
    /// Uploads are stored but answered with an error (a lost answer).
    lose_put_answers: bool,
    refuse_deletes: bool,
    /// Cache-Control by object.
    cache: BTreeMap<String, String>,
    /// In-place copies (header changes) asked for.
    copies: Vec<String>,
    refuse_copies: bool,
}

impl FakeS3 {
    fn has(&self, object: &str) -> bool {
        self.0.lock().unwrap().objects.contains_key(object)
    }
    fn puts(&self) -> Vec<String> {
        self.0.lock().unwrap().puts.clone()
    }
    fn hold(&self, on: bool) {
        self.0.lock().unwrap().hold = on;
    }
    fn lose_put_answers(&self, on: bool) {
        self.0.lock().unwrap().lose_put_answers = on;
    }
    fn refuse_deletes(&self, on: bool) {
        self.0.lock().unwrap().refuse_deletes = on;
    }
    fn cache(&self, object: &str) -> String {
        self.0.lock().unwrap().cache[object].clone()
    }
    /// Objects whose name starts with `prefix`, as (name, content).
    fn list(&self, prefix: &str) -> Vec<(String, String)> {
        let inner = self.0.lock().unwrap();
        inner
            .objects
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), String::from_utf8_lossy(v).into_owned()))
            .collect()
    }
}

async fn s3(State(fake): State<FakeS3>, req: Request) -> StatusCode {
    let object = req.uri().path().trim_start_matches('/').to_string();
    let headers = req.headers().clone();
    let header = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_string());
    let cache = header("cache-control").unwrap_or_default();
    if let Some(source) = header("x-amz-copy-source") {
        assert_eq!(source, format!("/{object}"), "only copied onto itself");
        assert_eq!(header("x-amz-metadata-directive").unwrap(), "REPLACE");
        assert!(header("content-disposition").unwrap().contains("f.iso"));
        let mut inner = fake.0.lock().unwrap();
        inner.copies.push(object.clone());
        if inner.refuse_copies {
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        assert!(inner.objects.contains_key(&object));
        inner.cache.insert(object, cache);
        return StatusCode::OK;
    }
    match *req.method() {
        Method::PUT => {
            let data = to_bytes(req.into_body(), usize::MAX).await.unwrap();
            fake.0.lock().unwrap().puts.push(object.clone());
            while fake.0.lock().unwrap().hold {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let mut inner = fake.0.lock().unwrap();
            inner.cache.insert(object.clone(), cache);
            inner.objects.insert(object, data.to_vec());
            if inner.lose_put_answers {
                return StatusCode::INTERNAL_SERVER_ERROR;
            }
            StatusCode::OK
        }
        Method::DELETE => {
            let mut inner = fake.0.lock().unwrap();
            if inner.refuse_deletes {
                return StatusCode::INTERNAL_SERVER_ERROR;
            }
            inner.objects.remove(&object);
            StatusCode::NO_CONTENT
        }
        _ => StatusCode::METHOD_NOT_ALLOWED,
    }
}

/// Waits (up to 20 s) until `done` holds.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..2000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting until {what}");
}

/// Waits until `url` redirects and returns where to.
async fn redirect(c: &mut Client, url: &str) -> String {
    for _ in 0..2000 {
        let r = c.get(url).await;
        if r.status == StatusCode::FOUND {
            return r.location();
        }
        assert_eq!(r.status, StatusCode::OK, "{url}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{url} is never redirected");
}

/// Saves the R2 form with uploads and serving on.
async fn save(c: &mut Client, csrf: &str, bucket: &str, url: &str) -> Resp {
    let r = c
        .post_form(
            "/admin/storage",
            &[
                ("csrf", csrf),
                ("account_id", "0123456789abcdef0123456789abcdef"),
                ("bucket", bucket),
                ("access_key_id", "AKID123"),
                ("secret", "s3cret-value"),
                ("public_url", url),
                ("sync", "1"),
                ("serve", "1"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.text());
    r
}

/// Runs one whole sync pass.
async fn sync(c: &mut Client, csrf: &str, state: &AppState) {
    // Twice: a pass that was already running may end first.
    for _ in 0..2 {
        state.r2_status.lock().unwrap().last_finished = None;
        c.post_form("/admin/storage/sync", &[("csrf", csrf)]).await;
        until("a sync pass ends", || {
            state.r2_status.lock().unwrap().last_finished.is_some()
        })
        .await;
    }
}

async fn file_state(state: &AppState, id: i64) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, error_message FROM files WHERE id = ?")
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap()
}

/// Waits for a hash recompute; returns (status, error).
async fn rehashed(state: &AppState, id: i64) -> (String, Option<String>) {
    for _ in 0..2000 {
        let now = file_state(state, id).await;
        if now.0 != "hashing" {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("file {id} is still being hashed");
}

/// The stored object with exactly this content.
fn stored_file(dir: &Path, data: &[u8]) -> PathBuf {
    let mut dirs = vec![dir.join("storage")];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if std::fs::read(&path).unwrap() == data {
                return path;
            }
        }
    }
    panic!("no stored file with that content");
}

#[test]
fn r2_sync() {
    if std::env::var("TEST_DATABASE_URL").is_err() {
        eprintln!("TEST_DATABASE_URL not set; skipping the R2 sync test");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    // SAFETY: the only test in this binary, and no runtime (so no other
    // thread that reads the environment) is running yet.
    unsafe { std::env::set_var("R2_ENDPOINT_OVERRIDE", endpoint) };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let fake = FakeS3::default();
        let server: Router<()> = Router::new().fallback(s3).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, server).await });
        sync_job(fake).await;
    });
}

async fn sync_job(fake: FakeS3) {
    let key = (
        "TOTP_ENCRYPTION_KEY",
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=".to_string(),
    );
    let (state, dir) = common::test_state(&[key]).await.unwrap();
    filehost::r2::spawn_worker(state.clone());
    let app = filehost::app(state.clone());
    let mut c = Client::new(app.clone());
    let mut anon = Client::new(app);
    let pre = csrf_from(&c.get("/setup").await.text());
    c.post_form(
        "/setup",
        &[
            ("csrf", &pre),
            ("username", "admin"),
            ("password", PW),
            ("password_confirm", PW),
        ],
    )
    .await;
    let csrf = csrf_from(&c.get("/admin/projects").await.text());
    c.post_form(
        "/admin/projects",
        &[("csrf", &csrf), ("name", "Demo"), ("slug", "demo")],
    )
    .await;
    c.post_form(
        "/admin/projects/1/releases",
        &[("csrf", &csrf), ("version", "v1")],
    )
    .await;
    publish(&mut c, &csrf, "/admin", 1).await;
    let upload = "/admin/releases/1/upload";
    let r = c.post_multipart(upload, &csrf, "one.iso", b"one").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.text());
    let one = "/p/demo/v1/one.iso";
    let two = "/p/demo/v1/two.iso";

    // ---- first setup
    let r = save(&mut c, &csrf, "bucket-a", "https://a.example.com").await;
    assert_eq!(r.location(), "/admin/storage?msg=saved");
    assert_eq!(
        redirect(&mut anon, one).await,
        "https://a.example.com/demo/v1/one.iso"
    );
    assert!(fake.has("bucket-a/demo/v1/one.iso"));

    // ---- another domain for the same bucket: used at once, nothing copied
    let r = save(&mut c, &csrf, "bucket-a", "https://a2.example.com").await;
    assert_eq!(r.location(), "/admin/storage?msg=saved");
    let r = anon.get(one).await;
    assert_eq!(r.location(), "https://a2.example.com/demo/v1/one.iso");

    // ---- another bucket: served from here until the copy is there
    fake.hold(true);
    let r = save(&mut c, &csrf, "bucket-b", "https://b.example.com").await;
    let r2 = anon.get(one).await;
    assert_eq!(r2.status, StatusCode::OK, "not in bucket-b yet");
    assert_eq!(r2.body, b"one");
    assert_eq!(r.location(), "/admin/storage?msg=bucket");
    let page = c.get(&r.location()).await.text();
    assert!(page.contains("previous bucket"));
    assert!(page.contains("0 / 1</span> published files on R2"));
    fake.hold(false);
    assert_eq!(
        redirect(&mut anon, one).await,
        "https://b.example.com/demo/v1/one.iso"
    );
    assert!(fake.has("bucket-b/demo/v1/one.iso"));
    assert_eq!(
        fake.puts(),
        ["bucket-a/demo/v1/one.iso", "bucket-b/demo/v1/one.iso"],
        "one copy per bucket, none for the new domain"
    );
    assert!(fake.has("bucket-a/demo/v1/one.iso"), "left alone");

    // ---- the bucket changes while a file is on its way to the old one
    fake.hold(true);
    c.post_multipart(upload, &csrf, "two.iso", b"two").await;
    c.post_form("/admin/storage/sync", &[("csrf", &csrf)]).await;
    until("the upload to bucket-b runs", || {
        fake.puts().contains(&"bucket-b/demo/v1/two.iso".into())
    })
    .await;
    save(&mut c, &csrf, "bucket-c", "https://c.example.com").await;
    fake.hold(false);
    for (url, object) in [
        (two, "bucket-c/demo/v1/two.iso"),
        (one, "bucket-c/demo/v1/one.iso"),
    ] {
        let to = redirect(&mut anon, url).await;
        assert!(to.starts_with("https://c.example.com/"), "{to}");
        assert!(fake.has(object), "redirected to a missing {object}");
    }

    // ---- back to an earlier bucket: copied again, never assumed
    save(&mut c, &csrf, "bucket-a", "https://a.example.com").await;
    redirect(&mut anon, two).await;
    assert!(fake.has("bucket-a/demo/v1/two.iso"));

    redirect(&mut anon, one).await;

    // ---- recomputing hashes never touches the copy
    let uploads = fake.puts().len();
    // With every job slot taken the file stays "hashing" during a sync.
    let slots = state.job_slots.available_permits() as u32;
    let busy = state
        .job_slots
        .clone()
        .acquire_many_owned(slots)
        .await
        .unwrap();
    c.post_form("/admin/files/1/rehash", &[("csrf", &csrf)])
        .await;
    assert_eq!(file_state(&state, 1).await.0, "hashing");
    sync(&mut c, &csrf, &state).await;
    assert!(
        fake.has("bucket-a/demo/v1/one.iso"),
        "deleted while hashing"
    );
    drop(busy);
    assert_eq!(rehashed(&state, 1).await.0, "ready");
    assert_eq!(
        anon.get(one).await.location(),
        "https://a.example.com/demo/v1/one.iso",
        "redirected again at once"
    );

    // ---- nor does finding the local file damaged: the copy may be the only
    //      good one left, so the admin is told where it is
    let local = stored_file(dir.path(), b"one");
    std::fs::write(&local, b"0ne").unwrap();
    c.post_form("/admin/files/1/rehash", &[("csrf", &csrf)])
        .await;
    let (status, error) = rehashed(&state, 1).await;
    assert_eq!(status, "failed");
    let error = error.unwrap();
    assert!(
        error.contains("https://a.example.com/demo/v1/one.iso"),
        "{error}"
    );
    sync(&mut c, &csrf, &state).await;
    assert!(
        fake.has("bucket-a/demo/v1/one.iso"),
        "the good copy is gone"
    );
    assert_eq!(anon.get(one).await.status, StatusCode::NOT_FOUND);
    // Repaired: usable again without another upload.
    std::fs::write(&local, b"one").unwrap();
    c.post_form("/admin/files/1/rehash", &[("csrf", &csrf)])
        .await;
    assert_eq!(rehashed(&state, 1).await, ("ready".to_string(), None));
    assert!(
        anon.get(one)
            .await
            .location()
            .starts_with("https://a.example.com/")
    );
    sync(&mut c, &csrf, &state).await;
    assert_eq!(fake.puts().len(), uploads, "nothing was uploaded again");

    // ---- unpublishing still empties the current bucket, damaged files
    //      included
    std::fs::write(stored_file(dir.path(), b"two"), b"tw0").unwrap();
    c.post_form("/admin/files/2/rehash", &[("csrf", &csrf)])
        .await;
    assert_eq!(rehashed(&state, 2).await.0, "failed");
    c.post_form(
        "/admin/releases/1/review",
        &[("csrf", &csrf), ("decision", "reject")],
    )
    .await;
    until("bucket-a is empty", || {
        !fake.has("bucket-a/demo/v1/one.iso") && !fake.has("bucket-a/demo/v1/two.iso")
    })
    .await;

    renames(&mut c, &mut anon, &csrf, &state, &fake).await;
}

/// No copy may stay public under a name the site no longer uses.
async fn renames(c: &mut Client, anon: &mut Client, csrf: &str, state: &AppState, fake: &FakeS3) {
    c.post_form(
        "/admin/projects",
        &[("csrf", csrf), ("name", "Ren"), ("slug", "ren")],
    )
    .await;
    let project: i64 = sqlx::query_scalar("SELECT id FROM projects WHERE slug = 'ren'")
        .fetch_one(&state.db)
        .await
        .unwrap();
    let mut releases = Vec::new();
    for (version, data) in [("v1", b"first"), ("v2", b"other")] {
        c.post_form(
            &format!("/admin/projects/{project}/releases"),
            &[("csrf", csrf), ("version", version)],
        )
        .await;
        let id: i64 =
            sqlx::query_scalar("SELECT id FROM releases WHERE project_id = ? AND version = ?")
                .bind(project)
                .bind(version)
                .fetch_one(&state.db)
                .await
                .unwrap();
        let r = c
            .post_multipart(&format!("/admin/releases/{id}/upload"), csrf, "f.iso", data)
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        publish(c, csrf, "/admin", id).await;
        releases.push(id);
    }
    let copies = |names: &[(&str, &str)]| -> Vec<(String, String)> {
        names
            .iter()
            .map(|(v, data)| (format!("bucket-a/ren/{v}/f.iso"), data.to_string()))
            .collect()
    };
    sync(c, csrf, state).await;
    assert_eq!(
        fake.list("bucket-a/"),
        copies(&[("v1", "first"), ("v2", "other")])
    );

    // ---- the old copy cannot be deleted at first: shown, and retried
    fake.refuse_deletes(true);
    rename(c, csrf, releases[0], "v1.1").await;
    sync(c, csrf, state).await;
    assert_eq!(
        redirect(anon, "/p/ren/v1.1/f.iso").await,
        "https://a.example.com/ren/v1.1/f.iso"
    );
    assert!(fake.has("bucket-a/ren/v1/f.iso"), "refused");
    let waiting = "waiting to be deleted";
    assert!(c.get("/admin/storage").await.text().contains(waiting));
    fake.refuse_deletes(false);
    sync(c, csrf, state).await;
    assert_eq!(
        fake.list("bucket-a/"),
        copies(&[("v1.1", "first"), ("v2", "other")]),
        "the old name is gone"
    );
    assert!(!c.get("/admin/storage").await.text().contains(waiting));

    // ---- the upload under the new name fails (its answer is lost)
    fake.lose_put_answers(true);
    rename(c, csrf, releases[0], "v1.2").await;
    sync(c, csrf, state).await;
    let r = anon.get("/p/ren/v1.2/f.iso").await;
    assert_eq!(
        (r.status, r.body.as_slice()),
        (StatusCode::OK, &b"first"[..])
    );
    assert!(!fake.has("bucket-a/ren/v1.1/f.iso"), "old copy left behind");
    // Renamed again before it ever worked: that name leaves nothing either.
    rename(c, csrf, releases[0], "v1.3").await;
    fake.lose_put_answers(false);
    sync(c, csrf, state).await;
    assert_eq!(
        fake.list("bucket-a/"),
        copies(&[("v1.3", "first"), ("v2", "other")])
    );

    // ---- two releases trade names: each link gets its own file
    rename(c, csrf, releases[0], "tmp").await;
    rename(c, csrf, releases[1], "v1.3").await;
    rename(c, csrf, releases[0], "v2").await;
    sync(c, csrf, state).await;
    assert_eq!(
        fake.list("bucket-a/"),
        copies(&[("v1.3", "other"), ("v2", "first")])
    );
    for v in ["v1.3", "v2"] {
        assert_eq!(
            redirect(anon, &format!("/p/ren/{v}/f.iso")).await,
            format!("https://a.example.com/ren/{v}/f.iso")
        );
    }

    // ---- nothing may stay in Cloudflare's cache after it is unpublished
    let names = ["bucket-a/ren/v1.3/f.iso", "bucket-a/ren/v2/f.iso"];
    for name in names {
        assert_eq!(fake.cache(name), "no-store");
    }
    // Copies from before that: only their headers change, in place.
    sqlx::query("UPDATE r2_objects SET cache_control = ''")
        .execute(&state.db)
        .await
        .unwrap();
    for name in names {
        let old = "public, max-age=86400".to_string();
        fake.0.lock().unwrap().cache.insert(name.into(), old);
    }
    let uploads = fake.puts().len();
    let copies_asked = || fake.0.lock().unwrap().copies.len();
    fake.0.lock().unwrap().refuse_copies = true;
    c.post_form("/admin/storage/sync", &[("csrf", csrf)]).await;
    until("the headers are tried", || copies_asked() >= 2).await;
    // Refused: the copy is still good, and it is not tried every time.
    assert_eq!(
        anon.get("/p/ren/v2/f.iso").await.location(),
        "https://a.example.com/ren/v2/f.iso"
    );
    until("the pass ends", || !state.r2_status.lock().unwrap().running).await;
    let asked = copies_asked();
    state.r2_status.lock().unwrap().last_finished = None;
    filehost::r2::wake(state);
    until("a sync pass ends", || {
        state.r2_status.lock().unwrap().last_finished.is_some()
    })
    .await;
    assert_eq!(copies_asked(), asked, "retried too soon");
    fake.0.lock().unwrap().refuse_copies = false;
    sync(c, csrf, state).await;
    for name in names {
        assert_eq!(fake.cache(name), "no-store");
    }
    let asked = copies_asked();
    sync(c, csrf, state).await;
    assert_eq!(copies_asked(), asked, "once is enough");
    assert_eq!(fake.puts().len(), uploads, "nothing was uploaded again");

    // ---- unpublished while deletes fail: gone once they work again
    fake.refuse_deletes(true);
    for id in releases {
        c.post_form(
            &format!("/admin/releases/{id}/review"),
            &[("csrf", csrf), ("decision", "reject")],
        )
        .await;
    }
    sync(c, csrf, state).await;
    assert_eq!(fake.list("bucket-a/").len(), 2);
    assert!(c.get("/admin/storage").await.text().contains(waiting));
    fake.refuse_deletes(false);
    sync(c, csrf, state).await;
    assert_eq!(fake.list("bucket-a/"), []);
}

async fn rename(c: &mut Client, csrf: &str, release: i64, version: &str) {
    let r = c
        .post_form(
            &format!("/admin/releases/{release}/edit"),
            &[("csrf", csrf), ("version", version)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.text());
}
