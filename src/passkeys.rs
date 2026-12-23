//! Passkeys (WebAuthn) as a second factor after the password. The
//! cryptography and protocol checks are webauthn-rs; this module decides
//! which host passkeys belong to and keeps the pending challenges.
//!
//! No API calls from the browser: the server puts the challenge into the
//! page, static/passkeys.js asks the browser or password manager for a
//! passkey, and an ordinary form submits the answer (so the Origin check,
//! CSRF tokens and `connect-src 'none'` apply as everywhere else).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use url::Url;
pub use webauthn_rs::prelude::Passkey;
use webauthn_rs::prelude::{
    CreationChallengeResponse, PasskeyAuthentication, PasskeyRegistration,
    RequestChallengeResponse, Uuid, Webauthn, WebauthnBuilder,
};

use crate::error::AppError;
use crate::guard;
use crate::state::AppState;
use crate::util::sha256_hex;

/// How long a prompt may stay open.
const CHALLENGE_TTL: Duration = Duration::from_secs(300);
pub const MAX_PASSKEYS: usize = 20;
pub const MAX_NAME: usize = 64;

pub const SCRIPT: &str = include_str!("../static/passkeys.js");

/// The host passkeys are bound to, and the origin a request must come from.
pub struct RelyingParty {
    pub id: String,
    webauthn: Webauthn,
}

/// The origin people sign in at: PUBLIC_URL, or the same scheme (and port)
/// on ADMIN_HOST for requests that arrived there.
fn origin(public_url: &str, admin_host: Option<&str>, host: Option<&str>) -> Option<Url> {
    let mut url = Url::parse(public_url).ok()?;
    if let Some(admin) = admin_host
        && host == Some(admin)
    {
        url.set_host(Some(admin)).ok()?;
    }
    // Browsers offer passkeys only on a named host over HTTPS (or localhost).
    let name = url.domain()?;
    let local = name == "localhost" || name.ends_with(".localhost");
    (url.scheme() == "https" || local).then_some(url)
}

/// None when passkeys cannot work with this configuration.
pub fn relying_party(st: &AppState, headers: &HeaderMap) -> Option<RelyingParty> {
    let admin_host = st.config.security.admin_host.as_deref();
    let host = guard::request_host(headers);
    let origin = origin(
        st.config.public_url.as_deref()?,
        admin_host,
        host.as_deref(),
    )?;
    let id = origin.domain()?.to_string();
    let name = st.site().name;
    let mut builder = WebauthnBuilder::new(&id, &origin)
        .ok()?
        .rp_name(&name)
        .timeout(CHALLENGE_TTL);
    // ADMIN_HOST carries no port, so it may also be served on the default one.
    let mut default_port = origin.clone();
    if admin_host == Some(id.as_str()) && default_port.set_port(None).is_ok() {
        builder = builder.append_allowed_origin(&default_port);
    }
    match builder.build() {
        Ok(webauthn) => Some(RelyingParty { id, webauthn }),
        Err(e) => {
            tracing::error!(error = %e, "passkeys are unavailable");
            None
        }
    }
}

pub fn cred_hash(p: &Passkey) -> String {
    sha256_hex(p.cred_id().as_ref())
}

/// A stable, opaque ID for the account, so enrolling again replaces the
/// account's entry in a password manager instead of adding a second one.
fn user_handle(rp_id: &str, user_id: i64) -> Uuid {
    let hex = sha256_hex(format!("filehost passkey user {rp_id} {user_id}").as_bytes());
    let n = u128::from_str_radix(&hex[..32], 16).expect("sha256_hex is hex");
    Uuid::from_u128(n)
}

impl RelyingParty {
    /// Options for `navigator.credentials.create()` as JSON, and the state
    /// to keep until the answer comes back.
    pub fn start_registration(
        &self,
        user_id: i64,
        username: &str,
        existing: &[Passkey],
    ) -> Result<(String, PasskeyRegistration), AppError> {
        let exclude = existing.iter().map(|p| p.cred_id().clone()).collect();
        let (options, state): (CreationChallengeResponse, _) = self
            .webauthn
            .start_passkey_registration(
                user_handle(&self.id, user_id),
                username,
                username,
                Some(exclude),
            )
            .map_err(AppError::internal)?;
        let mut json = serde_json::to_value(&options).map_err(AppError::internal)?;
        // The library asks for "discouraged", which makes some platforms
        // create a device-bound key instead of a passkey that syncs.
        json["publicKey"]["authenticatorSelection"]["residentKey"] = "preferred".into();
        Ok((json.to_string(), state))
    }

    pub fn finish_registration(
        &self,
        answer: &str,
        state: &PasskeyRegistration,
    ) -> Result<Passkey, String> {
        let answer = serde_json::from_str(answer).map_err(|e| e.to_string())?;
        self.webauthn
            .finish_passkey_registration(&answer, state)
            .map_err(|e| e.to_string())
    }

    /// Options for `navigator.credentials.get()` as JSON, plus the state.
    pub fn start_login(
        &self,
        passkeys: &[Passkey],
    ) -> Result<(String, PasskeyAuthentication), AppError> {
        let (options, state): (RequestChallengeResponse, _) = self
            .webauthn
            .start_passkey_authentication(passkeys)
            .map_err(AppError::internal)?;
        let json = serde_json::to_string(&options).map_err(AppError::internal)?;
        Ok((json, state))
    }

    /// The passkey that signed, with its counter and flags brought up to date.
    pub fn finish_login(
        &self,
        answer: &str,
        state: &PasskeyAuthentication,
        passkeys: Vec<Passkey>,
    ) -> Result<Passkey, String> {
        let answer = serde_json::from_str(answer).map_err(|e| e.to_string())?;
        let result = self
            .webauthn
            .finish_passkey_authentication(&answer, state)
            .map_err(|e| e.to_string())?;
        passkeys
            .into_iter()
            .find_map(|mut p| p.update_credential(&result).map(|_| p))
            .ok_or_else(|| "the passkey was removed meanwhile".into())
    }
}

/// What a session is waiting for.
pub enum Pending {
    Registration {
        name: String,
        state: PasskeyRegistration,
    },
    Login(PasskeyAuthentication),
}

/// Open challenges by session hash: one per session, each usable once. In
/// memory like the rate limits (single instance); a restart only means
/// starting the prompt again.
#[derive(Default)]
pub struct Challenges {
    map: Mutex<HashMap<String, (Instant, Pending)>>,
}

impl Challenges {
    pub fn put(&self, session: &str, pending: Pending) {
        self.put_at(session, pending, Instant::now());
    }

    pub fn take(&self, session: &str) -> Option<Pending> {
        self.take_at(session, Instant::now())
    }

    fn put_at(&self, session: &str, pending: Pending, now: Instant) {
        let mut map = self.map.lock().unwrap();
        map.retain(|_, (since, _)| now.duration_since(*since) < CHALLENGE_TTL);
        map.insert(session.to_string(), (now, pending));
    }

    fn take_at(&self, session: &str, now: Instant) -> Option<Pending> {
        let (since, pending) = self.map.lock().unwrap().remove(session)?;
        (now.duration_since(since) < CHALLENGE_TTL).then_some(pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_passkeys_work() {
        let o = |public, admin, host| origin(public, admin, host).map(|u| u.to_string());
        let public = "https://files.example.com";
        assert_eq!(
            o(public, None, Some("other.example")).as_deref(),
            Some("https://files.example.com/"),
            "the Host header alone never picks the host"
        );
        let admin = Some("admin.example.com");
        assert_eq!(
            o(public, admin, admin).as_deref(),
            Some("https://admin.example.com/")
        );
        assert_eq!(
            o(public, admin, Some("files.example.com")).as_deref(),
            Some("https://files.example.com/")
        );
        assert!(o("http://localhost:8080", None, None).is_some());
        assert!(o("http://files.example.com", None, None).is_none());
        assert!(o("https://192.168.1.10", None, None).is_none());
    }

    #[test]
    fn challenges_expire_and_work_once() {
        let url = Url::parse("https://files.example.com").unwrap();
        let rp = RelyingParty {
            id: "files.example.com".into(),
            webauthn: WebauthnBuilder::new("files.example.com", &url)
                .unwrap()
                .build()
                .unwrap(),
        };
        let pending = || {
            let (json, state) = rp.start_registration(1, "admin", &[]).unwrap();
            assert!(json.contains("\"residentKey\":\"preferred\""), "{json}");
            assert!(json.contains("\"userVerification\":\"required\""), "{json}");
            Pending::Registration {
                name: "x".into(),
                state,
            }
        };
        let c = Challenges::default();
        let t = Instant::now();
        c.put_at("a", pending(), t);
        assert!(c.take_at("b", t).is_none());
        assert!(c.take_at("a", t).is_some());
        assert!(c.take_at("a", t).is_none(), "single use");
        c.put_at("a", pending(), t);
        assert!(c.take_at("a", t + CHALLENGE_TTL).is_none(), "expired");
    }

    #[test]
    fn user_handles() {
        assert_eq!(user_handle("a.example", 1), user_handle("a.example", 1));
        assert_ne!(user_handle("a.example", 1), user_handle("a.example", 2));
    }
}
