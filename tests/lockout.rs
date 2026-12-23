//! Guessing second-factor codes with a known password, against a real
//! MariaDB (TEST_DATABASE_URL). The password step must not clear the count.

mod common;

use axum::http::StatusCode;
use base64::Engine;
use common::*;
use filehost::db::queries;
use filehost::ratelimit::FREE_FAILURES;
use filehost::totp;

const PW: &str = "correct horse battery staple";
const TOTP_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

/// A browser with its own address, past the password step.
async fn password_step(app: &axum::Router, ip: &str, user: &str) -> (Client, String) {
    let mut c = Client::new(app.clone());
    c.peer = Some(format!("{ip}:4000").parse().unwrap());
    let csrf = csrf_from(&c.get("/login").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", user),
        ("password", PW),
    ];
    let r = c.post_form("/login", &fields).await;
    assert_eq!(r.location(), "/login/2fa", "{}", r.text());
    let csrf = csrf_from(&c.get("/login/2fa").await.text());
    (c, csrf)
}

/// Signs in with the password again, then tries one code.
async fn guess(app: &axum::Router, ip: &str, user: &str, code: &str) -> StatusCode {
    let (mut c, csrf) = password_step(app, ip, user).await;
    let fields = [("csrf", csrf.as_str()), ("code", code)];
    c.post_form("/login/2fa", &fields).await.status
}

/// Six digits that are not a valid code anywhere near now.
fn wrong_code(secret: &[u8]) -> String {
    let step = time::OffsetDateTime::now_utc().unix_timestamp() / 30;
    let near: Vec<u32> = (-5..=20)
        .map(|n| totp::hotp(secret, (step + n) as u64))
        .collect();
    let code = (0..).find(|c| !near.contains(c)).unwrap();
    format!("{code:06}")
}

#[tokio::test(flavor = "multi_thread")]
async fn second_factor_guessing() {
    let env = [
        ("TOTP_ENABLED", "true".to_string()),
        ("TOTP_ENCRYPTION_KEY", TOTP_KEY.to_string()),
    ];
    let Some((app, db, _dir)) = test_app(&env).await else {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return;
    };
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
    let key: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(TOTP_KEY)
        .unwrap()
        .try_into()
        .unwrap();
    let secret = totp::new_secret();
    let mut ids = Vec::new();
    for name in ["alice", "bob", "carol"] {
        let id = queries::create_member(&db, name, &hash, "active", None)
            .await
            .unwrap();
        queries::set_pending_totp(&db, id, &totp::encrypt(&key, &secret))
            .await
            .unwrap();
        queries::enable_totp(&db, id).await.unwrap();
        ids.push(id);
    }
    let recovery: Vec<String> = totp::new_recovery_codes();
    let hashes: Vec<String> = recovery.iter().map(|c| totp::recovery_hash(c)).collect();
    for id in &ids {
        queries::replace_recovery_codes(&db, *id, &hashes)
            .await
            .unwrap();
    }
    let wrong = wrong_code(&secret);

    // A full sign-in clears the count...
    let tries = FREE_FAILURES - 1;
    for n in 0..tries {
        let ip = format!("203.0.113.{n}");
        assert_eq!(
            guess(&app, &ip, "alice", &wrong).await,
            StatusCode::UNAUTHORIZED
        );
    }
    let ok = guess(&app, "198.51.100.1", "alice", &recovery[0]).await;
    assert_eq!(ok, StatusCode::SEE_OTHER);
    // ...the password alone does not, from any address.
    for n in 0..FREE_FAILURES {
        let ip = format!("203.0.113.{}", 20 + n);
        assert_eq!(
            guess(&app, &ip, "alice", &wrong).await,
            StatusCode::UNAUTHORIZED
        );
    }
    for code in [&wrong, &recovery[1]] {
        assert_eq!(
            guess(&app, "203.0.113.99", "alice", code).await,
            StatusCode::TOO_MANY_REQUESTS,
            "locked, even for a right code"
        );
    }
    let ok = guess(&app, "198.51.100.2", "bob", &recovery[0]).await;
    assert_eq!(ok, StatusCode::SEE_OTHER, "other accounts are not affected");
    let detail: String = sqlx::query_scalar(
        "SELECT detail FROM audit_log WHERE action = 'second-factor' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(detail.contains("further attempts blocked"), "{detail}");

    // Many guesses at the same moment do not slip past the count.
    let mut waiting = Vec::new();
    for n in 0..24 {
        waiting.push(password_step(&app, &format!("192.0.2.{n}"), "carol").await);
    }
    let tasks: Vec<_> = waiting
        .into_iter()
        .map(|(mut c, csrf)| {
            let code = wrong.clone();
            tokio::spawn(async move {
                let fields = [("csrf", csrf.as_str()), ("code", code.as_str())];
                c.post_form("/login/2fa", &fields).await.status
            })
        })
        .collect();
    let mut checked = 0;
    for t in tasks {
        if t.await.unwrap() == StatusCode::UNAUTHORIZED {
            checked += 1;
        }
    }
    assert_eq!(checked, FREE_FAILURES);

    // Removing the authenticator app from a signed-in session.
    let (mut bob, csrf) = password_step(&app, "198.51.100.3", "bob").await;
    let fields = [("csrf", csrf.as_str()), ("code", recovery[1].as_str())];
    assert_eq!(bob.post_form("/login/2fa", &fields).await.location(), "/my");
    let csrf = csrf_from(&bob.get("/my/2fa").await.text());
    for n in 0..=FREE_FAILURES {
        let code = if n < FREE_FAILURES {
            &wrong
        } else {
            &recovery[2]
        };
        let fields = [
            ("csrf", csrf.as_str()),
            ("password", PW),
            ("code", code.as_str()),
        ];
        let r = bob.post_form("/my/2fa/disable", &fields).await;
        let expected = if n < FREE_FAILURES {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        assert_eq!(r.status, expected, "attempt {n}");
    }
    assert!(queries::has_2fa(&db, ids[1]).await.unwrap());

    // One database, so one after the other.
    lockout_survives_a_restart().await;
}

/// Restarting the site must not give a guesser a fresh start.
async fn lockout_survives_a_restart() {
    let (state, dir) = test_state(&[]).await.unwrap();
    let ip = "203.0.113.7".parse().unwrap();
    for _ in 0..FREE_FAILURES {
        state.login_limiter.attempt(ip, "alice").unwrap();
    }
    state.second_factor_limiter.attempt(ip, "alice").unwrap();
    filehost::ratelimit::save(&state).await;

    let env = test_env(dir.path(), &[]);
    let config = || filehost::config::Config::from_lookup(|k| env.get(k).cloned()).unwrap();
    let restarted = filehost::state::AppState::init(config()).await.unwrap();
    let other = "198.51.100.7".parse().unwrap();
    assert!(restarted.login_limiter.check(other, "alice").is_err());
    assert!(restarted.login_limiter.check(ip, "bob").is_err());
    assert!(restarted.login_limiter.check(other, "bob").is_ok());
    assert!(restarted.second_factor_limiter.check(ip, "alice").is_ok());

    // Signing in clears it for good.
    restarted.login_limiter.reset(ip, "alice");
    filehost::ratelimit::save(&restarted).await;
    let again = filehost::state::AppState::init(config()).await.unwrap();
    assert!(again.login_limiter.check(ip, "alice").is_ok());

    // Neither the address nor the name is in the database.
    let rows: Vec<(Vec<u8>,)> = sqlx::query_as("SELECT subject FROM sign_in_failures")
        .fetch_all(&state.db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2, "the second-factor count is still there");
    assert!(rows.iter().all(|r| r.0.len() == 32));
}
