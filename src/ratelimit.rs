//! Rate limiting, counted in memory (single instance).
//!
//! * [`LoginLimiter`]: failed logins, tracked per client IP AND per username.
//!   After [`FREE_FAILURES`] failures each further failure doubles a lockout
//!   ([`BASE_LOCKOUT`] .. [`MAX_LOCKOUT`]). Per-username tracking stops a
//!   distributed guesser; the cap keeps a deliberate lockout of the admin short.
//!   Second-factor codes have their own counter of this kind, so that a right
//!   password does not clear it.
//! * [`SignupLimiter`]: account requests (/register) per client IP, with
//!   the same backoff: a few are free, then each one doubles the wait.
//! * [`RequestLimiter`]: a generous per-IP requests-per-minute budget for
//!   every route. Forgotten on restart.
//!
//! The first two survive a restart: [`spawn_saver`] writes what changed to
//! sign_in_failures every few seconds, [`save`] does so at shutdown, and
//! [`load`] reads it back. Addresses and names are only ever keyed hashes, in
//! memory and in the database. People sometimes type a password as the name.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::db::queries;
use crate::state::AppState;

pub const FREE_FAILURES: u32 = 5;
pub const BASE_LOCKOUT: Duration = Duration::from_secs(30);
pub const MAX_LOCKOUT: Duration = Duration::from_secs(15 * 60);
/// Failure records older than this are forgotten.
pub const FORGET_AFTER: Duration = Duration::from_secs(24 * 3600);
const MAX_ENTRIES: usize = 50_000;
const SAVE_EVERY: Duration = Duration::from_secs(2);

/// Keyed hash of who is counted (an address or a name).
pub type Subject = [u8; 32];

/// Secret for the hashes. Taken from DATABASE_URL, whose password is not in the
/// database: a copy of the database alone does not give the addresses away.
#[derive(Clone, Copy, Default)]
pub struct Key([u8; 32]);

impl Key {
    pub fn from_database_url(url: &str) -> Self {
        Self(Sha256::digest(format!("filehost sign-in failures\0{url}")).into())
    }

    fn subject(&self, kind: &str, value: &str) -> Subject {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("any key length works");
        mac.update(format!("{kind}\0{value}").as_bytes());
        mac.finalize().into_bytes().into()
    }
}

#[derive(Clone, Copy)]
struct Failures {
    count: u32,
    last: Instant,
    locked_until: Option<Instant>,
}

/// One row of sign_in_failures; the times are Unix seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    pub subject: Subject,
    pub failures: u32,
    pub last_at: i64,
    pub locked_until: i64,
}

/// The same moment on both clocks.
#[derive(Clone, Copy)]
struct Now {
    instant: Instant,
    unix: i64,
}

impl Now {
    fn get() -> Self {
        let unix = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        Self {
            instant: Instant::now(),
            unix,
        }
    }
}

#[derive(Default)]
struct Counts {
    map: HashMap<Subject, Failures>,
    /// Changed since the last save.
    dirty: HashSet<Subject>,
}

impl Counts {
    /// Remaining lockout for `key`, if any.
    fn locked(&self, key: &Subject, now: Instant) -> Option<Duration> {
        let until = self.map.get(key)?.locked_until?;
        (until > now).then(|| until - now)
    }

    fn fail(&mut self, key: Subject, now: Instant) {
        if self.map.len() > MAX_ENTRIES {
            self.map
                .retain(|_, f| now.saturating_duration_since(f.last) < FORGET_AFTER);
        }
        let entry = self.map.entry(key).or_insert(Failures {
            count: 0,
            last: now,
            locked_until: None,
        });
        if now.saturating_duration_since(entry.last) >= FORGET_AFTER {
            entry.count = 0;
        }
        entry.count = entry.count.saturating_add(1);
        entry.last = now;
        if entry.count >= FREE_FAILURES {
            let exp = (entry.count - FREE_FAILURES).min(16);
            let lock = BASE_LOCKOUT.saturating_mul(1 << exp).min(MAX_LOCKOUT);
            entry.locked_until = Some(now + lock);
        }
        self.dirty.insert(key);
    }

    fn reset(&mut self, key: &Subject) {
        if self.map.remove(key).is_some() {
            self.dirty.insert(*key);
        }
    }

    /// What to write and what to delete since the last call.
    fn take_changes(&mut self, now: Now) -> Changes {
        let mut c = Changes::default();
        for subject in std::mem::take(&mut self.dirty) {
            match self.map.get(&subject) {
                None => c.delete.push(subject),
                Some(f) => {
                    let ago = now.instant.saturating_duration_since(f.last).as_secs();
                    let left = f
                        .locked_until
                        .map_or(0, |t| t.saturating_duration_since(now.instant).as_secs());
                    c.write.push(Saved {
                        subject,
                        failures: f.count,
                        last_at: now.unix - ago as i64,
                        locked_until: now.unix + left as i64,
                    });
                }
            }
        }
        c
    }

    fn restore(&mut self, row: &Saved, now: Now) {
        // A clock that was changed must not lock anyone out for longer.
        let ago = Duration::from_secs((now.unix - row.last_at).max(0) as u64);
        let left = Duration::from_secs((row.locked_until - now.unix).max(0) as u64);
        if ago >= FORGET_AFTER {
            return;
        }
        let f = Failures {
            count: row.failures,
            last: now.instant.checked_sub(ago).unwrap_or(now.instant),
            locked_until: Some(now.instant + left.min(MAX_LOCKOUT)),
        };
        self.map.insert(row.subject, f);
    }
}

#[derive(Default)]
struct Changes {
    write: Vec<Saved>,
    delete: Vec<Subject>,
}

/// Failed-login tracking per IP and per (lowercased) username.
#[derive(Default)]
pub struct LoginLimiter {
    key: Key,
    /// Keeps the counts of two limiters apart in the database.
    kind: &'static str,
    counts: Mutex<Counts>,
}

impl LoginLimiter {
    pub fn new(key: Key, kind: &'static str) -> Self {
        Self {
            key,
            kind,
            counts: Mutex::default(),
        }
    }

    fn subjects(&self, ip: IpAddr, username: &str) -> [Subject; 2] {
        let kind = self.kind;
        [
            self.key.subject(&format!("{kind}-ip"), &ip.to_string()),
            self.key
                .subject(&format!("{kind}-user"), &username.trim().to_lowercase()),
        ]
    }

    /// Ok, or how long the caller must wait. Only looks: before checking a
    /// password or code, use [`attempt`](Self::attempt).
    pub fn check(&self, ip: IpAddr, username: &str) -> Result<(), Duration> {
        self.check_at(ip, username, Instant::now())
    }

    /// Like [`check`](Self::check), but also counts the attempt as failed
    /// right away, in one step: many at the same moment cannot all pass
    /// before the first is counted. Call [`reset`](Self::reset) if it succeeds.
    pub fn attempt(&self, ip: IpAddr, username: &str) -> Result<(), Duration> {
        self.attempt_at(ip, username, Instant::now())
    }

    pub fn reset(&self, ip: IpAddr, username: &str) {
        let subjects = self.subjects(ip, username);
        let mut counts = self.counts.lock().unwrap();
        for s in &subjects {
            counts.reset(s);
        }
    }

    fn check_at(&self, ip: IpAddr, username: &str, now: Instant) -> Result<(), Duration> {
        let [ip, user] = self.subjects(ip, username);
        let counts = self.counts.lock().unwrap();
        let wait = counts.locked(&ip, now).max(counts.locked(&user, now));
        wait.map_or(Ok(()), Err)
    }

    fn attempt_at(&self, ip: IpAddr, username: &str, now: Instant) -> Result<(), Duration> {
        let [ip, user] = self.subjects(ip, username);
        let mut counts = self.counts.lock().unwrap();
        let wait = counts.locked(&ip, now).max(counts.locked(&user, now));
        if let Some(wait) = wait {
            return Err(wait);
        }
        counts.fail(ip, now);
        counts.fail(user, now);
        Ok(())
    }

    #[cfg(test)]
    fn fail_at(&self, ip: IpAddr, username: &str, now: Instant) {
        let mut counts = self.counts.lock().unwrap();
        for s in self.subjects(ip, username) {
            counts.fail(s, now);
        }
    }
}

/// Account requests per client IP.
#[derive(Default)]
pub struct SignupLimiter {
    key: Key,
    counts: Mutex<Counts>,
}

impl SignupLimiter {
    pub fn new(key: Key) -> Self {
        Self {
            key,
            counts: Mutex::default(),
        }
    }

    fn subject(&self, ip: IpAddr) -> Subject {
        self.key.subject("signup-ip", &ip.to_string())
    }

    /// Ok, or how long this address must wait before the next request.
    pub fn check(&self, ip: IpAddr) -> Result<(), Duration> {
        let wait = self
            .counts
            .lock()
            .unwrap()
            .locked(&self.subject(ip), Instant::now());
        wait.map_or(Ok(()), Err)
    }

    pub fn record(&self, ip: IpAddr) {
        let subject = self.subject(ip);
        self.counts.lock().unwrap().fail(subject, Instant::now());
    }
}

fn all_counts(st: &AppState) -> [&Mutex<Counts>; 3] {
    [
        &st.login_limiter.counts,
        &st.second_factor_limiter.counts,
        &st.signup_limiter.counts,
    ]
}

/// Startup: continues where the last run stopped.
pub async fn load(st: &AppState) -> sqlx::Result<()> {
    let now = Now::get();
    let oldest = now.unix - FORGET_AFTER.as_secs() as i64;
    let rows = queries::sign_in_failures(&st.db, oldest, MAX_ENTRIES as i64).await?;
    // A hash belongs to one limiter only; the others never look for it.
    for counts in all_counts(st) {
        let mut counts = counts.lock().unwrap();
        for row in &rows {
            counts.restore(row, now);
        }
    }
    Ok(())
}

/// Writes what changed since the last call. If that fails, the next call tries
/// again.
pub async fn save(st: &AppState) {
    for counts in all_counts(st) {
        let changes = counts.lock().unwrap().take_changes(Now::get());
        if changes.write.is_empty() && changes.delete.is_empty() {
            continue;
        }
        let saved = queries::save_sign_in_failures(&st.db, &changes.write, &changes.delete).await;
        if let Err(e) = saved {
            tracing::warn!(error = %e, "could not save the failed sign-in counts");
            let written = changes.write.iter().map(|w| w.subject);
            let all = written.chain(changes.delete.iter().copied());
            counts.lock().unwrap().dirty.extend(all);
        }
    }
}

pub fn spawn_saver(st: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SAVE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            save(&st).await;
        }
    });
}

/// Fixed one-minute window per client IP.
pub struct RequestLimiter {
    per_minute: u32,
    map: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl RequestLimiter {
    /// `per_minute` = 0 disables the limit.
    pub fn new(per_minute: u32) -> Self {
        Self {
            per_minute,
            map: Mutex::new(HashMap::new()),
        }
    }

    pub fn allow(&self, ip: IpAddr) -> bool {
        self.allow_at(ip, Instant::now())
    }

    fn allow_at(&self, ip: IpAddr, now: Instant) -> bool {
        if self.per_minute == 0 {
            return true;
        }
        let window = Duration::from_secs(60);
        let mut map = self.map.lock().unwrap();
        if map.len() > MAX_ENTRIES {
            map.retain(|_, (start, _)| now.duration_since(*start) < window);
        }
        let entry = map.entry(ip).or_insert((now, 0));
        if now.duration_since(entry.0) >= window {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= self.per_minute
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn exponential_backoff_per_ip() {
        let l = LoginLimiter::default();
        let t0 = Instant::now();
        for i in 0..FREE_FAILURES - 1 {
            assert!(l.check_at(ip("10.0.0.1"), &format!("u{i}"), t0).is_ok());
            l.fail_at(ip("10.0.0.1"), &format!("u{i}"), t0);
        }
        assert!(l.check_at(ip("10.0.0.1"), "x", t0).is_ok());
        l.fail_at(ip("10.0.0.1"), "x", t0); // 5th failure: 30 s lockout
        assert_eq!(l.check_at(ip("10.0.0.1"), "y", t0), Err(BASE_LOCKOUT));
        assert!(
            l.check_at(ip("10.0.0.2"), "y", t0).is_ok(),
            "other IPs unaffected"
        );
        let t1 = t0 + BASE_LOCKOUT;
        assert!(l.check_at(ip("10.0.0.1"), "y", t1).is_ok());
        l.fail_at(ip("10.0.0.1"), "z", t1); // 6th: 60 s
        assert_eq!(l.check_at(ip("10.0.0.1"), "y", t1), Err(BASE_LOCKOUT * 2));
        for _ in 0..20 {
            l.fail_at(ip("10.0.0.1"), "z", t1);
        }
        assert_eq!(
            l.check_at(ip("10.0.0.1"), "y", t1),
            Err(MAX_LOCKOUT),
            "capped"
        );
    }

    #[test]
    fn attempts_count_before_their_result() {
        let l = LoginLimiter::default();
        let t0 = Instant::now();
        for _ in 0..FREE_FAILURES {
            assert!(l.attempt_at(ip("10.0.0.1"), "a", t0).is_ok());
        }
        assert_eq!(l.attempt_at(ip("10.0.0.2"), "A", t0), Err(BASE_LOCKOUT));
        assert_eq!(l.attempt_at(ip("10.0.0.1"), "b", t0), Err(BASE_LOCKOUT));
        // Refused attempts do not lengthen the lockout.
        let t1 = t0 + BASE_LOCKOUT;
        assert!(l.attempt_at(ip("10.0.0.2"), "a", t1).is_ok());
        l.reset(ip("10.0.0.2"), "a");
        assert!(l.attempt_at(ip("10.0.0.3"), "a", t1).is_ok());
    }

    #[test]
    fn per_username_limit_stops_distributed_guessing() {
        let l = LoginLimiter::default();
        let t0 = Instant::now();
        for i in 0..FREE_FAILURES {
            l.fail_at(ip(&format!("198.51.100.{i}")), "Admin", t0);
        }
        // A fresh IP is still locked out for that username (case-insensitive)...
        assert!(l.check_at(ip("203.0.113.9"), "admin", t0).is_err());
        // ...but not for others.
        assert!(l.check_at(ip("203.0.113.9"), "someone", t0).is_ok());
        l.reset(ip("203.0.113.9"), "ADMIN");
        assert!(l.check_at(ip("203.0.113.9"), "admin", t0).is_ok());
    }

    #[test]
    fn counts_survive_a_restart() {
        let key = Key::from_database_url("mysql://u:p@db/x");
        let a = LoginLimiter::new(key, "login");
        let now = Now::get();
        for _ in 0..FREE_FAILURES {
            a.fail_at(ip("10.0.0.1"), "Alice", now.instant);
        }
        let changes = a.counts.lock().unwrap().take_changes(now);
        assert_eq!((changes.write.len(), changes.delete.len()), (2, 0));
        assert!(a.counts.lock().unwrap().take_changes(now).write.is_empty());

        let restart = |later: i64| {
            let b = LoginLimiter::new(key, "login");
            let now = Now {
                instant: now.instant,
                unix: now.unix + later,
            };
            for row in &changes.write {
                b.counts.lock().unwrap().restore(row, now);
            }
            b
        };
        let b = restart(10);
        let wait = Err(BASE_LOCKOUT - Duration::from_secs(10));
        assert_eq!(b.check_at(ip("10.0.0.1"), "x", now.instant), wait);
        assert_eq!(b.check_at(ip("10.0.0.2"), "ALICE", now.instant), wait);
        // The count goes on: the next failure doubles the wait.
        let b = restart(31);
        assert!(b.attempt_at(ip("10.0.0.2"), "alice", now.instant).is_ok());
        let wait = b.check_at(ip("10.0.0.3"), "alice", now.instant);
        assert_eq!(wait, Err(BASE_LOCKOUT * 2));
        // Forgotten after a day; a clock set back does not lock for longer.
        let b = restart(FORGET_AFTER.as_secs() as i64);
        assert!(b.counts.lock().unwrap().map.is_empty());
        let wait = restart(-1_000_000).check_at(ip("10.0.0.1"), "x", now.instant);
        assert_eq!(wait, Err(MAX_LOCKOUT));
        // A right password removes the rows too.
        a.reset(ip("10.0.0.1"), "alice");
        assert_eq!(a.counts.lock().unwrap().take_changes(now).delete.len(), 2);
    }

    #[test]
    fn hashes_depend_on_key_and_kind() {
        let (k1, k2) = (Key::from_database_url("a"), Key::from_database_url("b"));
        let one = k1.subject("login-ip", "10.0.0.1");
        assert_ne!(one, k2.subject("login-ip", "10.0.0.1"));
        assert_ne!(one, k1.subject("code-ip", "10.0.0.1"));
        assert_eq!(one, k1.subject("login-ip", "10.0.0.1"));
    }

    #[test]
    fn request_limiter_window() {
        let r = RequestLimiter::new(3);
        let t0 = Instant::now();
        assert!((0..3).all(|_| r.allow_at(ip("10.0.0.1"), t0)));
        assert!(!r.allow_at(ip("10.0.0.1"), t0));
        assert!(r.allow_at(ip("10.0.0.2"), t0));
        assert!(r.allow_at(ip("10.0.0.1"), t0 + Duration::from_secs(60)));
        assert!((0..1000).all(|_| RequestLimiter::new(0).allow_at(ip("10.0.0.1"), t0)));
    }
}
