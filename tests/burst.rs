//! Password guesses sent at the same moment, against a real MariaDB
//! (TEST_DATABASE_URL): each must be counted before it is checked, or all
//! of them pass the lockout before the first failure is known.

mod common;

use axum::http::StatusCode;
use common::*;
use filehost::ratelimit::FREE_FAILURES;

const PW: &str = "correct horse battery staple";
const BURST: usize = 40;

/// A browser, the address to post to, and the form.
type Guess = (Client, &'static str, Vec<(&'static str, String)>);

/// Sends every request at once; how many got `status`, and how many 429.
async fn send_all(ready: Vec<Guess>, status: StatusCode) -> (usize, usize) {
    let tasks: Vec<_> = ready
        .into_iter()
        .map(|(mut c, uri, fields)| {
            tokio::spawn(async move {
                let fields: Vec<_> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
                c.post_form(uri, &fields).await.status
            })
        })
        .collect();
    let (mut checked, mut blocked) = (0, 0);
    for t in tasks {
        match t.await.unwrap() {
            s if s == status => checked += 1,
            StatusCode::TOO_MANY_REQUESTS => blocked += 1,
            s => panic!("unexpected {s}"),
        }
    }
    (checked, blocked)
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

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_password_guesses() {
    let Some((app, db, _dir)) = test_app(&[]).await else {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return;
    };
    let mut admin = Client::new(app.clone());
    let csrf = csrf_from(&admin.get("/setup").await.text());
    let fields = [
        ("csrf", csrf.as_str()),
        ("username", "admin"),
        ("password", PW),
        ("password_confirm", PW),
    ];
    admin.post_form("/setup", &fields).await;
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    for name in ["alice", "bob"] {
        filehost::db::queries::create_member(&db, name, &hash, "active", None)
            .await
            .unwrap();
    }
    let peer = |ip: String| Some(format!("{ip}:4000").parse().unwrap());

    // Signing in, each guess from its own address.
    let mut ready = Vec::new();
    for n in 0..BURST {
        let mut c = Client::new(app.clone());
        c.peer = peer(format!("192.0.2.{n}"));
        let csrf = csrf_from(&c.get("/login").await.text());
        let fields = vec![
            ("csrf", csrf),
            ("username", "alice".to_string()),
            ("password", format!("wrong guess {n}")),
        ];
        ready.push((c, "/login", fields));
    }
    let sign_in = send_all(ready, StatusCode::UNAUTHORIZED).await;

    // The current password, from a session someone left open.
    let mut bob = Client::new(app.clone());
    bob.peer = peer("198.51.100.1".into());
    assert_eq!(login(&mut bob, "bob").await.location(), "/my");
    let csrf = csrf_from(&bob.get("/my/password").await.text());
    let mut ready = Vec::new();
    for n in 0..BURST {
        let mut c = Client::new(app.clone());
        c.peer = bob.peer;
        c.cookies = bob.cookies.clone();
        let fields = vec![
            ("csrf", csrf.clone()),
            ("current", format!("wrong guess {n}")),
            ("new", "another long password".to_string()),
            ("confirm", "another long password".to_string()),
        ];
        ready.push((c, "/my/password", fields));
    }
    let current = send_all(ready, StatusCode::BAD_REQUEST).await;

    let limit = FREE_FAILURES as usize;
    let expected = (limit, BURST - limit);
    assert_eq!(
        (sign_in, current),
        (expected, expected),
        "(checked, blocked) for signing in and for the current password"
    );

    // Right passwords are not held against anyone, however many.
    let mut c = Client::new(app.clone());
    c.peer = peer("203.0.113.1".into());
    for _ in 0..FREE_FAILURES + 2 {
        assert_eq!(login(&mut c, "admin").await.location(), "/admin");
    }
}
