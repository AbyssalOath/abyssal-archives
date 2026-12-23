//! What a restored database needs before the site starts again
//! (`filehost admin after-restore`, run by scripts/restore.sh).
//!
//! * Every session ends: the backup may hold ones that were signed out since.
//! * R2 is not part of a backup, so its bookkeeping may be wrong either way:
//!   a copy listed here can be gone by now, and newer copies are public in the
//!   bucket without being listed. Copies the replaced database knew as the
//!   same file stay; everything else is listed for deletion and uploaded again.
//! * A copy of the site must not touch the real site's bucket. Unless the
//!   replaced database used the same bucket, the R2 secret is removed, which
//!   stops the sync job until an administrator enters it again.

use std::collections::HashSet;

use sqlx::MySqlPool;

/// What the replaced database knew about R2, as tab-separated lines written by
/// scripts/restore.sh. Empty if there was none.
#[derive(Debug, Default, PartialEq)]
pub struct Replaced {
    /// `T <target>`: the bucket it used.
    target: Option<String>,
    /// `U <target> <object key> <sha256>`: copies in a bucket.
    copies: HashSet<(String, String, String)>,
    /// `D <target> <object key>`: objects still to be deleted.
    deletions: HashSet<(String, String)>,
}

impl Replaced {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut r = Self::default();
        for line in text.lines().filter(|l| !l.is_empty()) {
            match line.split('\t').collect::<Vec<_>>()[..] {
                ["T", target] => r.target = Some(target.into()),
                ["U", target, key, sha256] => {
                    r.copies.insert((target.into(), key.into(), sha256.into()));
                }
                ["D", target, key] => {
                    r.deletions.insert((target.into(), key.into()));
                }
                _ => return Err(format!("unexpected line: {line:?}")),
            }
        }
        Ok(r)
    }
}

#[derive(Debug, PartialEq)]
pub enum R2 {
    /// Not set up in the restored database.
    Unused,
    /// Still connected; this many copies are uploaded again.
    Connected(u64),
    /// The secret was removed.
    Disconnected,
}

/// Cleans up a restored (and migrated) database.
pub async fn after_restore(db: &MySqlPool, replaced: &Replaced) -> sqlx::Result<R2> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM sessions")
        .execute(&mut *tx)
        .await?;

    // The same string as R2Settings::target.
    let (target, has_secret): (String, bool) = sqlx::query_as(
        "SELECT CONCAT( \
           COALESCE((SELECT s.`value` FROM site_settings s WHERE s.`key` = 'r2.account_id'), ''), '/', \
           COALESCE((SELECT NULLIF(s.`value`, '') FROM site_settings s WHERE s.`key` = 'r2.jurisdiction'), 'default'), '/', \
           COALESCE((SELECT s.`value` FROM site_settings s WHERE s.`key` = 'r2.bucket'), '')), \
         EXISTS (SELECT 1 FROM site_settings WHERE `key` = 'r2.secret_enc' AND `value` <> '')",
    )
    .fetch_one(&mut *tx)
    .await?;

    let copies: Vec<(i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT o.file_id, o.target, o.object_key, f.sha256 FROM r2_objects o \
         LEFT JOIN files f ON f.id = o.file_id WHERE o.status = 'uploaded'",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut again = 0;
    let mut kept = HashSet::new();
    for (file_id, target, key, sha256) in copies {
        let copy = (target, key, sha256.unwrap_or_default());
        if replaced.copies.contains(&copy) {
            kept.insert((copy.0, copy.1));
            continue;
        }
        again += 1;
        // Long ago, so the sync job does not wait before trying again.
        sqlx::query(
            "UPDATE r2_objects SET status = 'failed', error = 'to be uploaded again after a restore', \
             updated_at = '2000-01-01' WHERE file_id = ?",
        )
        .bind(file_id)
        .execute(&mut *tx)
        .await?;
        list_for_deletion(&mut tx, &copy.0, &copy.1).await?;
    }
    let known = replaced.copies.iter().map(|(t, k, _)| (t, k));
    let pending = replaced.deletions.iter().map(|(t, k)| (t, k));
    for (target, key) in known.chain(pending) {
        if !kept.contains(&(target.clone(), key.clone())) {
            list_for_deletion(&mut tx, target, key).await?;
        }
    }

    let r2 = if !has_secret {
        R2::Unused
    } else if replaced.target.as_deref() == Some(target.as_str()) {
        R2::Connected(again)
    } else {
        sqlx::query("UPDATE site_settings SET `value` = '' WHERE `key` = 'r2.secret_enc'")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE site_settings SET `value` = 'false' WHERE `key` IN ('r2.sync', 'r2.serve')",
        )
        .execute(&mut *tx)
        .await?;
        R2::Disconnected
    };
    tx.commit().await?;
    Ok(r2)
}

async fn list_for_deletion(
    db: &mut sqlx::MySqlConnection,
    target: &str,
    key: &str,
) -> sqlx::Result<()> {
    sqlx::query("INSERT IGNORE INTO r2_deletions (target, object_key) VALUES (?, ?)")
        .bind(target)
        .bind(key)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_known_lines() {
        let r = Replaced::parse("T\ta/default/b\nU\tt\tp/v/a b\tff\nD\tt\told\n").unwrap();
        assert_eq!(r.target.as_deref(), Some("a/default/b"));
        assert_eq!((r.copies.len(), r.deletions.len()), (1, 1));
        assert_eq!(Replaced::parse("").unwrap(), Replaced::default());
        for bad in ["U\tonly", "x", "T\ta\tb"] {
            assert!(Replaced::parse(bad).is_err(), "{bad}");
        }
    }
}
