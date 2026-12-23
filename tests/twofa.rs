//! Passkeys and "Require two-factor authentication", against a real
//! database (TEST_DATABASE_URL) with a software authenticator that signs
//! real WebAuthn answers. Prompts in an actual browser: tests/browser.

mod common;

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use common::*;
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PW: &str = "correct horse battery";
const HOST: &str = "files.example.com";
const TOTP_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

/// Like a password manager's passkey: user verified, synced, no counter.
struct Authenticator {
    key: SigningKey,
    id: Vec<u8>,
    origin: String,
    /// User present and verified; tests clear the "verified" bit.
    flags: u8,
}

impl Authenticator {
    fn new(seed: u8) -> Self {
        Self {
            key: SigningKey::from_slice(&[seed; 32]).unwrap(),
            id: vec![seed; 32],
            origin: format!("https://{HOST}"),
            flags: 0x1d,
        }
    }

    fn client_data(&self, kind: &str, options: &Value) -> Vec<u8> {
        json!({"type": kind, "challenge": options["publicKey"]["challenge"],
               "origin": self.origin, "crossOrigin": false})
        .to_string()
        .into_bytes()
    }

    fn auth_data(&self, extra_flags: u8) -> Vec<u8> {
        let mut d = Sha256::digest(HOST).to_vec();
        d.push(self.flags | extra_flags);
        d.extend([0; 4]);
        d
    }

    fn create(&self, options: &Value) -> String {
        let point = self.key.verifying_key().to_sec1_bytes();
        assert_eq!(point.len(), 65, "uncompressed point");
        let mut data = self.auth_data(0x40);
        data.extend([0; 16]);
        data.extend((self.id.len() as u16).to_be_bytes());
        data.extend(&self.id);
        // COSE key: EC2, ES256, P-256, x, y.
        data.extend([0xa5, 1, 2, 3, 0x26, 0x20, 1, 0x21, 0x58, 32]);
        data.extend(&point[1..33]);
        data.extend([0x22, 0x58, 32]);
        data.extend(&point[33..]);
        let mut object = b"\xa3\x63fmt\x64none\x67attStmt\xa0\x68authData\x58".to_vec();
        object.push(data.len() as u8);
        object.extend(data);
        json!({"id": B64.encode(&self.id), "rawId": B64.encode(&self.id), "type": "public-key",
               "response": {"attestationObject": B64.encode(object),
                            "clientDataJSON": B64.encode(self.client_data("webauthn.create", options))}})
        .to_string()
    }

    fn get(&self, options: &Value) -> String {
        let client = self.client_data("webauthn.get", options);
        let data = self.auth_data(0);
        let mut signed = data.clone();
        signed.extend(Sha256::digest(&client));
        let sig: Signature = self.key.sign(&signed);
        json!({"id": B64.encode(&self.id), "rawId": B64.encode(&self.id), "type": "public-key",
               "response": {"authenticatorData": B64.encode(data), "clientDataJSON": B64.encode(client),
                            "signature": B64.encode(sig.to_der().as_bytes()), "userHandle": null}})
        .to_string()
    }
}

/// The prompt's options from a page.
fn options(html: &str) -> Value {
    let from = html.find("data-options=\"").expect("a passkey prompt") + 14;
    let len = html[from..].find('"').unwrap();
    let text = html[from..from + len]
        .replace("&#34;", "\"")
        .replace("&quot;", "\"");
    serde_json::from_str(&text).unwrap()
}

fn recovery_codes(html: &str) -> Vec<String> {
    let marker = "<li><code class=\"hash\">";
    html.match_indices(marker)
        .map(|(i, m)| html[i + m.len()..i + m.len() + 19].to_string())
        .collect()
}

async fn setup_admin(c: &mut Client) {
    let csrf = csrf_from(&c.get("/setup").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "admin"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    let r = c.post_form("/setup", &fields).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.text());
}

async fn login(c: &mut Client, user: &str) -> Resp {
    let csrf = csrf_from(&c.get("/login").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", user),
        ("password", PW),
    ];
    c.post_form("/login", &fields).await
}

async fn csrf_at(c: &mut Client, page: &str) -> String {
    csrf_from(&c.get(page).await.text())
}

async fn start_passkey(c: &mut Client, base: &str) -> (String, Resp) {
    let csrf = csrf_at(c, &format!("{base}/2fa")).await;
    let fields = [("csrf", csrf.as_str()), ("password", PW), ("name", "Vault")];
    let r = c
        .post_form(&format!("{base}/2fa/passkey/start"), &fields)
        .await;
    (csrf, r)
}

async fn add_passkey(c: &mut Client, base: &str, a: &Authenticator) -> Resp {
    let (csrf, page) = start_passkey(c, base).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    let answer = a.create(&options(&page.text()));
    c.post_form(
        &format!("{base}/2fa/passkey/finish"),
        &[("csrf", &csrf), ("credential", &answer)],
    )
    .await
}

/// Password, then the passkey (the answer may be changed first).
async fn passkey_login(
    c: &mut Client,
    user: &str,
    a: &Authenticator,
    change: impl Fn(String) -> String,
) -> Resp {
    assert_eq!(login(c, user).await.location(), "/login/2fa");
    let page = c.get("/login/2fa").await.text();
    let answer = change(a.get(&options(&page)));
    let csrf = csrf_from(&page);
    c.post_form(
        "/login/2fa/passkey",
        &[("csrf", &csrf), ("credential", &answer)],
    )
    .await
}

async fn require(admin: &mut Client, who: &str) -> Resp {
    let csrf = csrf_at(admin, "/admin/settings").await;
    let fields = [
        ("csrf", csrf.as_str()),
        ("site_name", "2FA Test"),
        ("require_2fa", who),
    ];
    admin.post_form("/admin/settings", &fields).await
}

async fn app(url: &str) -> Option<(axum::Router, sqlx::MySqlPool, tempfile::TempDir)> {
    test_app(&[
        ("TOTP_ENABLED", "true".into()),
        ("TOTP_ENCRYPTION_KEY", TOTP_KEY.into()),
        ("PUBLIC_URL", url.into()),
    ])
    .await
}

/// One test function: the scenarios share (and wipe) one database.
#[tokio::test(flavor = "multi_thread")]
async fn two_factor() {
    if std::env::var("TEST_DATABASE_URL").is_err() {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return;
    }
    passkeys().await;
    requirement().await;
    unavailable().await;
}

async fn passkeys() {
    let (app, db, _dir) = app("https://files.example.com").await.unwrap();
    let mut c = Client::new(app.clone());
    setup_admin(&mut c).await;
    let vault = Authenticator::new(1);

    // The script is allowed only where a prompt shows, and only by nonce.
    let plain = c.get("/admin/2fa").await;
    assert!(!plain.text().contains("<script"));
    let csp = |r: &Resp| {
        r.headers["content-security-policy"]
            .to_str()
            .unwrap()
            .to_string()
    };
    assert!(!csp(&plain).contains("script-src"));
    let (csrf, prompt) = start_passkey(&mut c, "/admin").await;
    let policy = csp(&prompt);
    let nonce = policy.split("script-src 'nonce-").nth(1).expect("nonce");
    let nonce = nonce.trim_end_matches('\'');
    assert!(
        prompt
            .text()
            .contains(&format!("<script nonce=\"{nonce}\""))
    );
    assert!(policy.contains("connect-src 'none'"));
    let features = prompt.headers["permissions-policy"].to_str().unwrap();
    assert!(features.contains("publickey-credentials-create=(self)"));
    assert!(features.contains("publickey-credentials-get=(self)"));

    // Refused: wrong password, another site's answer, no user verification,
    // an answer without a prompt, and an answer used twice.
    let wrong = c
        .post_form(
            "/admin/2fa/passkey/start",
            &[("csrf", &csrf), ("password", "wrong password")],
        )
        .await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST);
    let mut phished = Authenticator::new(1);
    phished.origin = "https://files.example.net".into();
    let mut unverified = Authenticator::new(1);
    unverified.flags = 0x19;
    for bad in [&phished, &unverified] {
        let r = add_passkey(&mut c, "/admin", bad).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    }
    let stale = vault.create(&options(&prompt.text()));
    let r = c
        .post_form(
            "/admin/2fa/passkey/finish",
            &[("csrf", &csrf), ("credential", &stale)],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let count = "SELECT COUNT(*) FROM user_passkeys";
    let n: i64 = sqlx::query_scalar(count).fetch_one(&db).await.unwrap();
    assert_eq!(n, 0);

    let added = add_passkey(&mut c, "/admin", &vault).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.text());
    let codes = recovery_codes(&added.text());
    assert_eq!(codes.len(), 10);
    let again = add_passkey(&mut c, "/admin", &vault).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST, "same passkey twice");

    // Signing in: the password alone is not enough, the passkey is.
    let mut b = Client::new(app.clone());
    let same = |a: String| a;
    let ok = passkey_login(&mut b, "admin", &vault, same).await;
    assert_eq!(ok.location(), "/admin");
    assert_eq!(b.get("/admin").await.status, StatusCode::OK);
    let used: Option<time::PrimitiveDateTime> =
        sqlx::query_scalar("SELECT last_used_at FROM user_passkeys")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(used.is_some());

    // Refused: another key, another site, a broken signature, no answer.
    let mut other_key = Authenticator::new(2);
    other_key.id = vault.id.clone();
    let mut wrong_site = Authenticator::new(1);
    wrong_site.origin = "https://evil.example".into();
    let garble = |a: String| {
        let mut v: Value = serde_json::from_str(&a).unwrap();
        v["response"]["authenticatorData"] = B64.encode([0; 37]).into();
        v.to_string()
    };
    let mut d = Client::new(app.clone());
    for r in [
        passkey_login(&mut d, "admin", &other_key, same).await,
        passkey_login(&mut d, "admin", &wrong_site, same).await,
        passkey_login(&mut d, "admin", &vault, garble).await,
        passkey_login(&mut d, "admin", &vault, |_| "{}".into()).await,
    ] {
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        assert!(r.text().contains("not accepted"));
    }
    assert_eq!(d.get("/admin").await.location(), "/login/2fa");

    // An answer cannot be replayed in another sign-in.
    let mut first = Client::new(app.clone());
    login(&mut first, "admin").await;
    let page = first.get("/login/2fa").await.text();
    let answer = vault.get(&options(&page));
    let csrf1 = csrf_from(&page);
    let r = first
        .post_form(
            "/login/2fa/passkey",
            &[("csrf", &csrf1), ("credential", &answer)],
        )
        .await;
    assert_eq!(r.location(), "/admin");
    let mut second = Client::new(app.clone());
    login(&mut second, "admin").await;
    let csrf2 = csrf_at(&mut second, "/login/2fa").await;
    let r = second
        .post_form(
            "/login/2fa/passkey",
            &[("csrf", &csrf2), ("credential", &answer)],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "replay");

    // A recovery code stands in for a lost passkey.
    let r = second
        .post_form("/login/2fa", &[("csrf", &csrf2), ("code", &codes[0])])
        .await;
    assert_eq!(r.location(), "/admin");

    // Removing one of two passkeys keeps 2FA on and the recovery codes.
    let backup = Authenticator::new(3);
    let r = add_passkey(&mut c, "/admin", &backup).await;
    assert!(recovery_codes(&r.text()).is_empty(), "codes stay valid");
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM user_passkeys ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    let csrf = csrf_at(&mut c, "/admin/2fa").await;
    let id = &ids[0].to_string();
    let r = c
        .post_form(
            "/admin/2fa/passkey/remove",
            &[("csrf", &csrf), ("password", PW), ("id", id)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(b.get("/admin").await.location(), "/login", "others ended");
    let mut e = Client::new(app.clone());
    let r = passkey_login(&mut e, "admin", &vault, same).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "removed passkey");

    // Removing the last one turns 2FA off completely.
    let id = &ids[1].to_string();
    let r = c
        .post_form(
            "/admin/2fa/passkey/remove",
            &[("csrf", &csrf), ("password", PW), ("id", id)],
        )
        .await;
    assert_eq!(r.location(), "/login");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_recovery_codes")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

async fn requirement() {
    let (app, db, _dir) = app("https://files.example.com").await.unwrap();
    let mut admin = Client::new(app.clone());
    setup_admin(&mut admin).await;
    let csrf = csrf_at(&mut admin, "/admin/users").await;
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "alice"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    admin.post_form("/admin/users", &fields).await;
    let mut alice = Client::new(app.clone());
    assert_eq!(login(&mut alice, "alice").await.location(), "/my");

    // The admin cannot require what they have not set up themselves.
    let r = require(&mut admin, "admins").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text().contains("your own account first"));
    assert_eq!(
        require(&mut admin, "nonsense").await.status,
        StatusCode::BAD_REQUEST
    );
    let vault = Authenticator::new(1);
    add_passkey(&mut admin, "/admin", &vault).await;

    // Administrators only: members are not affected.
    assert_eq!(require(&mut admin, "admins").await.status, StatusCode::OK);
    assert_eq!(alice.get("/my/projects").await.status, StatusCode::OK);

    // Everyone: Alice's running session is held at the 2FA page at once.
    assert_eq!(require(&mut admin, "everyone").await.status, StatusCode::OK);
    for path in ["/my/limits", "/my/projects", "/my/password"] {
        let r = alice.get(path).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(r.location(), "/my/2fa", "{path}");
    }
    let page = alice.get("/my/2fa").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("requires two-factor authentication"));
    let csrf = csrf_from(&page.text());
    let r = alice
        .post_form("/my/projects", &[("csrf", &csrf), ("name", "Sneaky")])
        .await;
    assert_eq!(r.location(), "/my/2fa", "changes are held too");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let mut fresh = Client::new(app.clone());
    login(&mut fresh, "alice").await;
    assert_eq!(fresh.get("/my/projects").await.location(), "/my/2fa");
    let out = fresh.post_form("/logout", &[("csrf", "x")]).await;
    assert_eq!(out.status, StatusCode::FORBIDDEN, "/logout is reachable");

    // Setting one up releases her; she cannot remove her only method.
    let key = Authenticator::new(9);
    let r = add_passkey(&mut alice, "/my", &key).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let codes = recovery_codes(&r.text());
    assert_eq!(alice.get("/my/projects").await.status, StatusCode::OK);
    let id: i64 = sqlx::query_scalar(
        "SELECT k.id FROM user_passkeys k JOIN users u ON u.id = k.user_id WHERE u.username = 'alice'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let id = id.to_string();
    let r = alice
        .post_form(
            "/my/2fa/passkey/remove",
            &[("csrf", &csrf), ("password", PW), ("id", &id)],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.text().contains("cannot be removed"));

    // Both methods: either one can go while the other stays.
    let page = alice
        .post_form("/my/2fa/setup", &[("csrf", &csrf), ("password", PW)])
        .await;
    assert!(page.text().contains("<svg"));
    let sealed: Vec<u8> =
        sqlx::query_scalar("SELECT totp_secret_enc FROM users WHERE username = 'alice'")
            .fetch_one(&db)
            .await
            .unwrap();
    let totp_key: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(TOTP_KEY)
        .unwrap()
        .try_into()
        .unwrap();
    let secret = filehost::totp::decrypt(&totp_key, &sealed).unwrap();
    let step = time::OffsetDateTime::now_utc().unix_timestamp() / 30;
    let code = format!("{:06}", filehost::totp::hotp(&secret, step as u64));
    let r = alice
        .post_form("/my/2fa/confirm", &[("csrf", &csrf), ("code", &code)])
        .await;
    assert!(r.text().contains("Authenticator app added"), "{}", r.text());
    assert!(recovery_codes(&r.text()).is_empty(), "codes stay valid");
    let remove_app = [
        ("csrf", csrf.as_str()),
        ("password", PW),
        ("code", &codes[0]),
    ];
    let r = alice.post_form("/my/2fa/disable", &remove_app).await;
    assert!(r.text().contains("Authenticator app removed"));
    let same = |a: String| a;
    let r = passkey_login(&mut fresh, "alice", &key, same).await;
    assert_eq!(r.location(), "/my", "the passkey still works");

    // Nor someone else's.
    let theirs: i64 = sqlx::query_scalar("SELECT MIN(id) FROM user_passkeys")
        .fetch_one(&db)
        .await
        .unwrap();
    let r = alice
        .post_form(
            "/my/2fa/passkey/remove",
            &[
                ("csrf", &csrf),
                ("password", PW),
                ("id", &theirs.to_string()),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // After a reset the password works, but only to set 2FA up again.
    filehost::db::queries::reset_2fa(&db, Some("admin"))
        .await
        .unwrap();
    let mut back = Client::new(app.clone());
    assert_eq!(login(&mut back, "admin").await.location(), "/admin");
    assert_eq!(back.get("/admin").await.location(), "/admin/2fa");

    // Policy changes are in the audit log.
    let log: Vec<(String, String)> =
        sqlx::query_as("SELECT target, detail FROM audit_log WHERE action = 'require-2fa'")
            .fetch_all(&db)
            .await
            .unwrap();
    let expected = [("admins", "was off"), ("everyone", "was admins")];
    assert_eq!(log, expected.map(|(a, b)| (a.to_string(), b.to_string())));
}

/// Plain HTTP (not localhost): no passkeys, authenticator apps still work.
async fn unavailable() {
    let (app, _db, _dir) = app("http://files.example.com").await.unwrap();
    let mut c = Client::new(app.clone());
    setup_admin(&mut c).await;
    assert!(c.get("/admin/2fa").await.text().contains("Not available"));
    let (_, r) = start_passkey(&mut c, "/admin").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}
