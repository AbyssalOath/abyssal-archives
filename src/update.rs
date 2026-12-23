//! New versions: what /admin/update shows, and asking the host for one.
//!
//! * [`check`] asks GitHub for the newest release, when an administrator
//!   presses the button or every hour if the site is set to. The request says
//!   nothing about this site.
//! * The app cannot update itself: it has no access to Docker. [`Request`] is one
//!   line in a folder that scripts/updater.sh on the host reads. That script
//!   checks everything itself and reports back in status.json, which this
//!   process can only read.

use std::cmp::Ordering;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Deserialize;
use time::OffsetDateTime;

use crate::state::AppState;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// Between two checks by hand.
const MIN_PAUSE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
const MAX_ANSWER: usize = 1 << 20;
const MAX_STATUS: u64 = 256 * 1024;

/// A release version: 1.2.3 or 1.2.3-rc.1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    numbers: [u32; 3],
    pre: Option<String>,
}

impl Version {
    /// The same rule as version_valid in scripts/lib/release.sh.
    pub fn parse(s: &str) -> Option<Self> {
        let (main, pre) = match s.split_once('-') {
            Some((m, p)) => (m, Some(p)),
            None => (s, None),
        };
        let number = |p: &str| {
            let ok = (1..=6).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
            ok.then(|| p.parse().ok()).flatten()
        };
        let parts: Vec<u32> = main.split('.').map(number).collect::<Option<_>>()?;
        let pre_ok = |p: &str| {
            (1..=30).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        };
        if pre.is_some_and(|p| !pre_ok(p)) {
            return None;
        }
        Some(Self {
            numbers: parts.try_into().ok()?,
            pre: pre.map(str::to_string),
        })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let pre = |v: &Self| {
            let parts = v.pre.as_deref().unwrap_or_default().split('.');
            // Numbers compare as numbers and come before words.
            let parts: Vec<_> = parts
                .map(|p| (p.parse::<u64>().unwrap_or(u64::MAX), p.to_string()))
                .collect();
            (v.pre.is_none(), parts)
        };
        (self.numbers, pre(self)).cmp(&(other.numbers, pre(other)))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn is_newer(a: &str, b: &str) -> bool {
    matches!((Version::parse(a), Version::parse(b)), (Some(a), Some(b)) if a > b)
}

/// The last check. In memory: after a restart the site simply asks again.
#[derive(Clone, Debug, Default)]
pub struct Checked {
    pub latest: Option<String>,
    pub at: Option<OffsetDateTime>,
    pub error: Option<String>,
    etag: Option<String>,
    tried: Option<Instant>,
}

impl Checked {
    /// The newest release, if it is newer than this program.
    pub fn newer(&self) -> Option<&str> {
        self.latest.as_deref().filter(|v| is_newer(v, CURRENT))
    }
}

enum Answer {
    Unchanged,
    Latest(String, Option<String>),
    NoRelease,
}

/// Asks GitHub now. False if the last time was less than a minute ago.
pub async fn check(st: &AppState) -> bool {
    let etag = {
        let mut c = st.update.lock().unwrap();
        if c.tried.is_some_and(|t| t.elapsed() < MIN_PAUSE) {
            return false;
        }
        c.tried = Some(Instant::now());
        c.etag.clone()
    };
    let answer = ask(st, etag).await;
    let mut c = st.update.lock().unwrap();
    match answer {
        Ok(a) => {
            c.at = Some(OffsetDateTime::now_utc());
            c.error = None;
            match a {
                Answer::Unchanged => {}
                Answer::Latest(version, etag) => {
                    c.latest = Some(version);
                    c.etag = etag;
                }
                Answer::NoRelease => (c.latest, c.etag) = (None, None),
            }
        }
        Err(e) => {
            tracing::debug!(error = %e, "update check failed");
            c.error = Some(e);
        }
    }
    true
}

async fn ask(st: &AppState, etag: Option<String>) -> Result<Answer, String> {
    use reqwest::{StatusCode, header};
    let proxy = st.config.security.verify_proxy_url.as_deref();
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::limited(3))
        .timeout(Duration::from_secs(20))
        // No version or site name: reveal as little as possible.
        .user_agent("abyssal-archives");
    if let Some(p) = proxy {
        let p = reqwest::Proxy::all(p).map_err(|e| format!("VERIFY_PROXY_URL: {e}"))?;
        builder = builder.proxy(p);
    }
    let client = builder.build().map_err(|e| e.to_string())?;
    let url = format!(
        "{}/repos/{}/releases/latest",
        st.config.update_api, st.config.update_repo
    );
    let mut req = client
        .get(url)
        .header(header::ACCEPT, "application/vnd.github+json");
    if let Some(e) = etag {
        req = req.header(header::IF_NONE_MATCH, e);
    }
    let mut resp = req
        .send()
        .await
        .map_err(|e| format!("GitHub could not be reached ({})", e.without_url()))?;
    match resp.status() {
        StatusCode::OK => {}
        StatusCode::NOT_MODIFIED => return Ok(Answer::Unchanged),
        StatusCode::NOT_FOUND => return Ok(Answer::NoRelease),
        s => return Err(format!("GitHub answered with {s}")),
    }
    let etag = resp.headers().get(header::ETAG);
    let etag = etag.and_then(|v| v.to_str().ok()).map(str::to_string);
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_ANSWER {
            return Err("GitHub's answer is too long".into());
        }
    }
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }
    let release: Release =
        serde_json::from_slice(&body).map_err(|_| "GitHub's answer makes no sense")?;
    let version = release.tag_name.strip_prefix('v').unwrap_or_default();
    if Version::parse(version).is_none() {
        return Err("GitHub's newest release has no usable version".into());
    }
    Ok(Answer::Latest(version.to_string(), etag))
}

/// The optional hourly check. The first one comes a few minutes after the
/// start, and never at a fixed minute, so that not all sites ask at once.
pub fn spawn_checker(st: AppState) {
    let random = |max: u64| {
        let mut b = [0u8; 8];
        let _ = getrandom::fill(&mut b);
        Duration::from_secs(u64::from_le_bytes(b) % max)
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30) + random(270)).await;
        loop {
            if st.site().update_check_hourly {
                check(&st).await;
            }
            tokio::time::sleep(HOUR + random(300)).await;
        }
    });
}

// ---- the host ---------------------------------------------------------------

/// status.json, written by scripts/lib/snapshot.sh (write_status).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct HostStatus {
    /// The systemd units are installed, so requests are picked up.
    pub service: bool,
    pub running: Option<Running>,
    pub last: Option<Last>,
    pub snapshots: Vec<Snapshot>,
    pub free: u64,
    pub needed: u64,
    pub keep: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Running {
    pub op: String,
    pub step: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Last {
    pub ok: bool,
    pub message: String,
    pub finished: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub version: String,
    /// "update", "undo" (what an undo replaced) or "manual".
    pub kind: String,
    pub created: i64,
}

/// What the host reported last; None if updates are not set up here.
pub async fn host_status(st: &AppState) -> Option<HostStatus> {
    let path = st.config.updates_path.as_ref()?.join("status/status.json");
    let len = tokio::fs::metadata(&path).await.ok()?.len();
    if len > MAX_STATUS {
        return None;
    }
    let text = tokio::fs::read(&path).await.ok()?;
    match serde_json::from_slice(&text) {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!(error = %e, "cannot read the updater's status.json");
            None
        }
    }
}

/// The only things the host does for the website.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Update(String),
    Undo(String),
    Snapshot,
}

impl Request {
    fn line(&self) -> String {
        match self {
            Self::Update(v) => format!("update {v}\n"),
            Self::Undo(id) => format!("undo {id}\n"),
            Self::Snapshot => "snapshot\n".into(),
        }
    }
}

fn request_path(st: &AppState) -> Option<PathBuf> {
    Some(st.config.updates_path.as_ref()?.join("request/request"))
}

/// A request that the host has not picked up yet.
pub async fn is_waiting(st: &AppState) -> bool {
    match request_path(st) {
        Some(p) => tokio::fs::try_exists(p).await.unwrap_or(false),
        None => false,
    }
}

/// Leaves a request for the host.
pub async fn send(st: &AppState, request: &Request) -> std::io::Result<()> {
    let path = request_path(st).ok_or(std::io::ErrorKind::NotFound)?;
    // Complete before it gets the name the host waits for.
    let new = path.with_extension("new");
    tokio::fs::write(&new, request.line()).await?;
    // The host's script runs as another user.
    tokio::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o644)).await?;
    tokio::fs::rename(&new, &path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare() {
        let order = [
            "0.1.0-alpha",
            "0.1.0-rc.1",
            "0.1.0-rc.2",
            "0.1.0-rc.10",
            "0.1.0",
            "0.1.1",
            "0.2.0",
            "0.10.0",
            "1.0.0",
        ];
        for w in order.windows(2) {
            assert!(is_newer(w[1], w[0]), "{} > {}", w[1], w[0]);
            assert!(!is_newer(w[0], w[1]), "{} < {}", w[0], w[1]);
        }
        assert!(!is_newer("1.0.0", "1.0.0"));
        for bad in [
            "",
            "1",
            "1.0",
            "1.0.0.0",
            "v1.0.0",
            "1.0.0-",
            "1.0.0-a b",
            "1.0.x",
            "+1.0.0",
            "1.0.0-../x",
            "1.0.0\n",
            "9999999.0.0",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad:?}");
        }
        assert!(Version::parse(CURRENT).is_some());
    }

    #[test]
    fn requests_are_one_line() {
        assert_eq!(Request::Update("0.2.0".into()).line(), "update 0.2.0\n");
        assert_eq!(Request::Undo("x".into()).line(), "undo x\n");
        assert_eq!(Request::Snapshot.line(), "snapshot\n");
    }
}
