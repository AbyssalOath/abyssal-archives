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
use common::{Client, Resp, csrf_from};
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
}

async fn s3(State(fake): State<FakeS3>, req: Request) -> StatusCode {
    let object = req.uri().path().trim_start_matches('/').to_string();
    match *req.method() {
        Method::PUT => {
            let data = to_bytes(req.into_body(), usize::MAX).await.unwrap();
            fake.0.lock().unwrap().puts.push(object.clone());
            while fake.0.lock().unwrap().hold {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let mut inner = fake.0.lock().unwrap();
            inner.objects.insert(object, data.to_vec());
            StatusCode::OK
        }
        Method::DELETE => {
            fake.0.lock().unwrap().objects.remove(&object);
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
}
