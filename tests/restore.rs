//! What a restored database must forget (src/restore.rs), against a real
//! MariaDB (TEST_DATABASE_URL). The scripts themselves: tests/backup_restore.py.

mod common;

use filehost::restore::{R2, Replaced, after_restore};
use sqlx::MySqlPool;

const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";

async fn run(db: &MySqlPool, sql: &'static str) {
    sqlx::query(sql).execute(db).await.unwrap();
}

/// One release, three files with a copy in the bucket, a session.
async fn site() -> (MySqlPool, tempfile::TempDir) {
    let (_app, db, dir) = common::test_app(&[]).await.unwrap();
    run(
        &db,
        "INSERT INTO users (id, username, password_hash) VALUES (1, 'admin', 'x')",
    )
    .await;
    run(&db, "INSERT INTO sessions (id, user_id, csrf_token, expires_at) VALUES ('s', 1, 'c', '2099-01-01')").await;
    run(&db, "INSERT INTO projects (id, slug, name, summary, description_md) VALUES (1, 'p', 'P', '', '')").await;
    run(&db, "INSERT INTO releases (id, project_id, version, notes_md, released_at) VALUES (1, 1, 'v', '', '2026-01-01')").await;
    run(&db, "INSERT INTO files (id, release_id, filename, path, sha256, storage_backend, storage_key) VALUES \
         (1, 1, 'a', 'a', 'aa', 'local', '1'), (2, 1, 'b', 'b', 'bb', 'local', '2'), (3, 1, 'c', 'c', 'cc', 'local', '3')").await;
    run(&db, "INSERT INTO r2_objects (file_id, target, object_key, size_bytes, status) VALUES \
         (1, 't/default/bucket', 'p/v/a', 1, 'uploaded'), (2, 't/default/bucket', 'p/v/b', 1, 'uploaded'), \
         (3, 't/default/bucket', 'p/v/c', 1, 'uploaded')").await;
    for (k, v) in [
        ("r2.account_id", ACCOUNT),
        ("r2.bucket", "bucket"),
        ("r2.secret_enc", "sealed"),
        ("r2.sync", "true"),
        ("r2.serve", "true"),
    ] {
        filehost::db::queries::set_setting(&db, k, v).await.unwrap();
    }
    (db, dir)
}

async fn strings(db: &MySqlPool, sql: &'static str) -> Vec<String> {
    sqlx::query_scalar(sql).fetch_all(db).await.unwrap()
}

#[tokio::test]
async fn restored_database() {
    if std::env::var("TEST_DATABASE_URL").is_err() {
        eprintln!("TEST_DATABASE_URL not set; skipping");
        return;
    }
    const UPLOADED: &str =
        "SELECT object_key FROM r2_objects WHERE status = 'uploaded' ORDER BY object_key";
    const LISTED: &str = "SELECT object_key FROM r2_deletions ORDER BY object_key";
    const SETTINGS: &str = "SELECT CONCAT(`key`, '=', `value`) FROM site_settings \
        WHERE `key` IN ('r2.secret_enc', 'r2.serve', 'r2.sync') ORDER BY `key`";

    // The same site: "a" is unchanged; "b" is another file under the same
    // name; "c" is gone from the bucket; "new" came after the backup.
    let (db, _dir) = site().await;
    let replaced = Replaced::parse(&format!(
        "T\t{ACCOUNT}/default/bucket\n\
         U\tt/default/bucket\tp/v/a\taa\n\
         U\tt/default/bucket\tp/v/b\tother\n\
         U\tt/default/bucket\tp/v/new\tdd\n\
         D\tt/default/bucket\tp/v/leftover\n"
    ))
    .unwrap();
    assert_eq!(
        after_restore(&db, &replaced).await.unwrap(),
        R2::Connected(2)
    );
    assert!(strings(&db, "SELECT id FROM sessions").await.is_empty());
    assert_eq!(strings(&db, UPLOADED).await, ["p/v/a"]);
    assert_eq!(
        strings(&db, LISTED).await,
        ["p/v/b", "p/v/c", "p/v/leftover", "p/v/new"],
        "the good copy stays, everything uncertain goes"
    );
    assert_eq!(
        strings(&db, SETTINGS).await,
        ["r2.secret_enc=sealed", "r2.serve=true", "r2.sync=true"]
    );

    // Another machine, or one that used another bucket: hands off.
    for replaced in ["", "T\tsomeone/default/else\n"] {
        let (db, _dir) = site().await;
        let replaced = Replaced::parse(replaced).unwrap();
        assert_eq!(
            after_restore(&db, &replaced).await.unwrap(),
            R2::Disconnected
        );
        assert_eq!(
            strings(&db, SETTINGS).await,
            ["r2.secret_enc=", "r2.serve=false", "r2.sync=false"]
        );
        assert!(strings(&db, UPLOADED).await.is_empty());
    }

    // No R2 at all.
    let (_app, db, _dir) = common::test_app(&[]).await.unwrap();
    let none = Replaced::default();
    assert_eq!(after_restore(&db, &none).await.unwrap(), R2::Unused);
}
