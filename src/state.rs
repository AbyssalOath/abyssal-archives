//! Shared application state, cloned cheaply into every handler.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use sqlx::MySqlPool;

use crate::checksums::Algo;
use crate::config::Config;
use crate::db::{self, queries};
use crate::ratelimit::{self, LoginLimiter, RequestLimiter, SignupLimiter};
use crate::sanitize::StripperRegistry;
use crate::settings::{self, SiteSettings};
use crate::storage::StorageRegistry;
use crate::util;

#[derive(Clone)]
pub struct AppState {
    pub db: MySqlPool,
    pub config: Arc<Config>,
    site: Arc<RwLock<SiteSettings>>,
    pub storage: Arc<StorageRegistry>,
    pub login_limiter: Arc<LoginLimiter>,
    /// Second-factor attempts; cleared only by a right one, never by the
    /// password step.
    pub second_factor_limiter: Arc<LoginLimiter>,
    /// Account requests per IP (/register).
    pub signup_limiter: Arc<SignupLimiter>,
    /// Concurrent downloads (DOWNLOAD_MAX_CONCURRENT / _PER_IP).
    pub downloads: Arc<crate::limits::Limiter>,
    /// Background hashing jobs (imports, recomputes, integrity checks)
    /// allowed to run at once (IMPORT_CONCURRENCY); others queue.
    pub job_slots: Arc<tokio::sync::Semaphore>,
    /// Last / running storage integrity check.
    pub integrity: Arc<Mutex<crate::integrity::Report>>,
    /// Per-IP request budget (RATE_LIMIT_PER_MINUTE).
    pub request_limiter: Arc<RequestLimiter>,
    /// Canonical incoming paths with an import in flight (no double imports).
    pub imports_in_flight: Arc<Mutex<HashSet<PathBuf>>>,
    /// Mirror ids with a Verify running (shown in the admin, no duplicates).
    pub verifying: Arc<Mutex<HashSet<i64>>>,
    /// Metadata strippers (none yet; see src/sanitize.rs).
    pub strippers: Arc<StripperRegistry>,
    /// Short content hash of the stylesheet, used for cache busting.
    pub css_version: Arc<str>,
    /// The same for the tab icon.
    pub icon_version: Arc<str>,
    /// The same for static/passkeys.js.
    pub script_version: Arc<str>,
    /// Open passkey prompts.
    pub passkey_challenges: Arc<crate::passkeys::Challenges>,
    /// Optional Cloudflare R2 download origin (src/r2.rs).
    r2: Arc<RwLock<crate::r2::R2Settings>>,
    pub r2_status: Arc<Mutex<crate::r2::SyncStatus>>,
    /// The last look for a new version (src/update.rs).
    pub update: Arc<Mutex<crate::update::Checked>>,
    /// Wakes the R2 sync job.
    pub r2_wake: Arc<tokio::sync::Notify>,
}

impl AppState {
    /// Connects to the database, migrates, syncs settings and opens storage
    /// (the server: also cleans up after an earlier run).
    pub async fn init(config: Config) -> anyhow::Result<Self> {
        Self::build(config, true).await
    }

    /// The same for a command (`filehost import`) running next to the
    /// server: no restart recovery (it would fail the server's running
    /// imports) and no background tasks.
    pub async fn init_for_command(config: Config) -> anyhow::Result<Self> {
        Self::build(config, false).await
    }

    async fn build(config: Config, server: bool) -> anyhow::Result<Self> {
        let db = db::connect_and_migrate(&config.database_url).await?;
        if server {
            Self::recover(&db).await?;
        }
        let site = settings::sync_from_env(&db, &config).await?;
        if site.require_2fa != settings::Require2fa::Off && !config.security.totp_enabled {
            tracing::warn!(
                "two-factor authentication is required in the site settings, but TOTP_ENABLED=false \
                 turns 2FA off: nobody is asked for a second factor"
            );
        }
        let r2 = crate::r2::load(&db, config.security.totp_key).await?;
        let storage = StorageRegistry::from_config(&config).map_err(|e| {
            anyhow::anyhow!(
                "cannot use STORAGE_PATH {}: {e}",
                config.storage_path.display()
            )
        })?;
        if !config.incoming_path.is_dir() {
            tracing::warn!(path = %config.incoming_path.display(), "INCOMING_PATH does not exist; imports are unavailable until it does");
        }
        let rate_limit = config.security.rate_limit_per_minute;
        let sec = config.security.clone();
        if server {
            spawn_cleanup(
                db.clone(),
                config.security.session_idle.as_secs(),
                config.security.audit_retention_days,
            );
        }
        let key = ratelimit::Key::from_database_url(&config.database_url);
        let state = Self {
            db,
            config: Arc::new(config),
            site: Arc::new(RwLock::new(site)),
            storage: Arc::new(storage),
            login_limiter: Arc::new(LoginLimiter::new(key, "login")),
            second_factor_limiter: Arc::new(LoginLimiter::new(key, "code")),
            signup_limiter: Arc::new(SignupLimiter::new(key)),
            request_limiter: Arc::new(RequestLimiter::new(rate_limit)),
            // Downloads are counted per real client (behind a proxy too), so
            // nothing is exempt here.
            downloads: Arc::new(crate::limits::Limiter::new(
                sec.download_max_concurrent,
                sec.download_max_per_ip,
                Vec::new(),
            )),
            job_slots: Arc::new(tokio::sync::Semaphore::new(sec.import_concurrency)),
            integrity: Arc::new(Mutex::new(crate::integrity::Report::default())),
            imports_in_flight: Arc::new(Mutex::new(HashSet::new())),
            strippers: Arc::new(StripperRegistry::new()),
            verifying: Arc::new(Mutex::new(HashSet::new())),
            css_version: util::sha256_hex(crate::routes::public::STYLE_CSS.as_bytes())[..12].into(),
            icon_version: util::sha256_hex(crate::routes::public::ICON_SVG.as_bytes())[..12].into(),
            script_version: util::sha256_hex(crate::passkeys::SCRIPT.as_bytes())[..12].into(),
            passkey_challenges: Arc::default(),
            r2: Arc::new(RwLock::new(r2)),
            r2_status: Arc::new(Mutex::new(crate::r2::SyncStatus::default())),
            update: Arc::default(),
            r2_wake: Arc::new(tokio::sync::Notify::new()),
        };
        if server {
            state.note_new_version().await?;
            ratelimit::load(&state).await?;
        }
        Ok(state)
    }

    /// Puts a change of the program's version in the audit log.
    async fn note_new_version(&self) -> sqlx::Result<()> {
        const KEY: &str = "app.version";
        let rows = queries::all_settings(&self.db).await?;
        let before = rows.into_iter().find(|(k, _)| k == KEY).map(|(_, v)| v);
        let now = crate::update::CURRENT;
        if before.as_deref() == Some(now) {
            return Ok(());
        }
        if let Some(before) = before {
            let what = format!("{before} -> {now}");
            crate::audit::command(&self.db, "version-changed", &what, None).await;
        }
        queries::set_setting(&self.db, KEY, now).await
    }

    /// Imports and recomputes cannot survive a restart.
    async fn recover(db: &MySqlPool) -> anyhow::Result<()> {
        let (failed, rehashed) = queries::recover_interrupted_jobs(db).await?;
        if failed > 0 {
            tracing::warn!(
                count = failed,
                "marked imports interrupted by restart as failed"
            );
        }
        if rehashed > 0 {
            tracing::warn!(
                count = rehashed,
                "hash recomputes interrupted by restart; files left as they were"
            );
        }
        let items = queries::recover_interrupted_batches(db).await?;
        if items > 0 {
            tracing::warn!(count = items, "queued imports interrupted by restart");
        }
        Ok(())
    }

    /// The current R2 settings (secret included; never log them).
    pub fn r2(&self) -> crate::r2::R2Settings {
        self.r2.read().unwrap().clone()
    }

    pub fn set_r2(&self, s: crate::r2::R2Settings) {
        *self.r2.write().unwrap() = s;
    }

    pub fn site(&self) -> SiteSettings {
        self.site.read().unwrap().clone()
    }

    /// Must this kind of account have 2FA set up?
    pub fn requires_2fa(&self, is_admin: bool) -> bool {
        self.config.security.totp_enabled
            && self.site.read().unwrap().require_2fa.applies_to(is_admin)
    }

    pub fn set_site(&self, s: SiteSettings) {
        *self.site.write().unwrap() = s;
    }

    /// The one helper every template link goes through:
    /// `{DOWNLOAD_BASE_URL}/download/{id}`, or `/download/{id}` when blank.
    pub fn download_url(&self, file_id: i64) -> String {
        util::build_download_url(&self.site.read().unwrap().download_base_url, file_id)
    }

    /// The stable download URL of a file in a release:
    /// `{DOWNLOAD_BASE_URL}/p/<slug>/<version>/<path>` (relative when blank).
    pub fn release_file_url(&self, slug: &str, version: &str, path: &str) -> String {
        util::build_release_file_url(
            &self.site.read().unwrap().download_base_url,
            slug,
            version,
            path,
        )
    }

    /// Per-file checksum link, e.g. `/download/7/sha256`.
    pub fn checksum_url(&self, file_id: i64, algo: Algo) -> String {
        let suffix = match algo {
            Algo::Sha256 => "sha256",
            Algo::Sha512 => "sha512",
        };
        format!("{}/{suffix}", self.download_url(file_id))
    }

    /// Absolute URL for a torrent's BEP 19 web seed (needs DOWNLOAD_BASE_URL
    /// or PUBLIC_URL to be set).
    pub fn download_url_for_torrent(&self, file_id: i64) -> Option<String> {
        util::build_torrent_web_seed_url(
            &self.site.read().unwrap().download_base_url,
            self.config.public_url.as_deref(),
            file_id,
        )
    }
}

/// Purges expired and idle sessions, old failed sign-in counts, and audit log
/// entries past AUDIT_RETENTION_DAYS (0 keeps them), every 10 minutes.
fn spawn_cleanup(db: MySqlPool, idle_secs: u64, audit_days: u32) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(600));
        loop {
            tick.tick().await;
            match queries::delete_expired_sessions(&db, idle_secs).await {
                Ok(0) => {}
                Ok(n) => tracing::debug!(count = n, "expired sessions purged"),
                Err(e) => tracing::warn!(error = %e, "session cleanup failed"),
            }
            let forget = ratelimit::FORGET_AFTER.as_secs();
            if let Err(e) = queries::delete_old_sign_in_failures(&db, forget).await {
                tracing::warn!(error = %e, "cleanup of failed sign-in counts failed");
            }
            if audit_days > 0 {
                match queries::delete_old_audit(&db, audit_days).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(count = n, "old audit log entries deleted"),
                    Err(e) => tracing::warn!(error = %e, "audit log cleanup failed"),
                }
            }
        }
    });
}
