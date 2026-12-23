//! The audit log (/admin/log): who did what, from where, and whether it
//! worked. Covers sign-ins and failed attempts, account and 2FA changes,
//! project, release and file changes, downloads of unpublished files, and
//! settings.
//!
//! * Addresses are stored according to LOG_IP_MODE, like in the server log.
//! * What someone types as a username is stored only if that account exists:
//!   people sometimes type their password there.
//! * Attempts refused by the rate limit are not stored one by one; the
//!   failure that starts a lockout says so. That bounds what a guesser can
//!   write.
//! * Entries are deleted after AUDIT_RETENTION_DAYS (0 = never).
//! * A failed write is logged as an error; it does not stop the action.

use sqlx::MySqlPool;

use crate::db::queries::{self, NewAudit};
use crate::net::{ClientInfo, LogIpMode, log_ip};
use crate::routes::auth::Actor;
use crate::state::AppState;

/// Stand-ins for a username. Parentheses are not allowed in real ones.
pub const UNKNOWN: &str = "(unknown account)";
pub const COMMAND_LINE: &str = "(command line)";

/// The address to store for a client; None when LOG_IP_MODE=none.
pub fn source(st: &AppState, client: &ClientInfo) -> Option<String> {
    let mode = st.config.security.log_ip_mode;
    (mode != LogIpMode::None).then(|| log_ip(client.ip, mode))
}

async fn write(db: &MySqlPool, entry: NewAudit<'_>) {
    if let Err(e) = queries::audit(db, &entry).await {
        tracing::error!(error = %e, action = entry.action, "could not write the audit log");
    }
}

/// Something a signed-in user did.
pub async fn note(st: &AppState, actor: &Actor, action: &str, target: &str, detail: Option<&str>) {
    tracing::info!(user = %actor.username, action, target, "audit");
    write(&st.db, by_actor(actor, action, target, detail, false)).await;
}

/// Something a signed-in user tried that failed.
pub async fn note_failed(
    st: &AppState,
    actor: &Actor,
    action: &str,
    target: &str,
    detail: Option<&str>,
) {
    tracing::info!(user = %actor.username, action, target, "audit: failed");
    write(&st.db, by_actor(actor, action, target, detail, true)).await;
}

fn by_actor<'a>(
    actor: &'a Actor,
    action: &'a str,
    target: &'a str,
    detail: Option<&'a str>,
    failed: bool,
) -> NewAudit<'a> {
    NewAudit {
        user_id: Some(actor.id),
        username: &actor.username,
        source: actor.source.as_deref(),
        action,
        target,
        detail,
        failed,
    }
}

/// Signing in and everything else before there is a session. The callers
/// write their own server log line, which never names the account.
pub async fn sign_in(
    st: &AppState,
    client: &ClientInfo,
    user: Option<(i64, &str)>,
    action: &str,
    detail: Option<&str>,
    failed: bool,
) {
    let source = source(st, client);
    let entry = NewAudit {
        user_id: user.map(|u| u.0),
        username: user.map_or(UNKNOWN, |u| u.1),
        source: source.as_deref(),
        action,
        target: "",
        detail,
        failed,
    };
    write(&st.db, entry).await;
}

/// A maintenance command run on the server.
pub async fn command(db: &MySqlPool, action: &str, target: &str, detail: Option<&str>) {
    let entry = NewAudit {
        user_id: None,
        username: COMMAND_LINE,
        source: None,
        action,
        target,
        detail,
        failed: false,
    };
    write(db, entry).await;
}

/// Describes an edit: short fields as "name old -> new", long texts (None)
/// only as "name changed".
#[derive(Default)]
pub struct Changes(Vec<String>);

impl Changes {
    pub fn value(mut self, name: &str, old: &str, new: &str) -> Self {
        if old != new {
            let show = |v: &str| if v.is_empty() { "(blank)" } else { v }.to_string();
            self.0
                .push(format!("{name} {} -> {}", show(old), show(new)));
        }
        self
    }

    pub fn flag(self, name: &str, old: bool, new: bool) -> Self {
        let show = |v| if v { "on" } else { "off" };
        self.value(name, show(old), show(new))
    }

    pub fn text(mut self, name: &str, old: &str, new: &str) -> Self {
        if old != new {
            self.0.push(format!("{name} changed"));
        }
        self
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn summary(&self) -> String {
        if self.0.is_empty() {
            "no changes".into()
        } else {
            self.0.join("; ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_described() {
        let c = Changes::default()
            .value("slug", "a", "b")
            .value("name", "same", "same")
            .value("tagline", "", "x")
            .flag("registration", false, true)
            .text("notes", "long old text", "long new text");
        assert_eq!(
            c.summary(),
            "slug a -> b; tagline (blank) -> x; registration off -> on; notes changed"
        );
        assert!(Changes::default().text("notes", "a", "a").is_empty());
        assert_eq!(Changes::default().summary(), "no changes");
    }
}
