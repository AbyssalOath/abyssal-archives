//! The signed-in user's own account (administrator under /admin, members
//! under /my): password change and (when TOTP_ENABLED) two-factor
//! enrolment (authenticator app, passkeys), recovery codes and removal. Every change needs the current
//! password; a password change ends all other sessions.

use askama::Template;
use axum::Router;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::auth::{
    Actor, check_current_password, hash_password, lockout_note, password_problem, restart_session,
    second_factor_ok,
};
use crate::audit;
use crate::dates::DateText;
use crate::db::queries;
use crate::error::AppError;
use crate::net::ClientInfo;
use crate::passkeys::{self, Pending};
use crate::state::AppState;
use crate::totp;
use crate::views::{Layout, render, render_passkey_prompt};

pub fn routes() -> Router<AppState> {
    let mut router = Router::new();
    for base in ["/admin", "/my"] {
        router = router
            .route(
                &format!("{base}/password"),
                get(password_page).post(password_change),
            )
            .route(&format!("{base}/2fa"), get(twofa_page))
            .route(&format!("{base}/2fa/setup"), post(twofa_setup))
            .route(&format!("{base}/2fa/confirm"), post(twofa_confirm))
            .route(&format!("{base}/2fa/recovery-codes"), post(twofa_recovery))
            .route(&format!("{base}/2fa/disable"), post(twofa_disable))
            .route(&format!("{base}/2fa/passkey/start"), post(passkey_start))
            .route(&format!("{base}/2fa/passkey/finish"), post(passkey_finish))
            .route(&format!("{base}/2fa/passkey/remove"), post(passkey_remove));
    }
    router
}

// ---- password change ---------------------------------------------------------

#[derive(Template)]
#[template(path = "admin/password.html")]
struct PasswordTemplate {
    l: Layout,
    error: Option<String>,
    done: bool,
}

#[derive(Deserialize)]
struct MsgQuery {
    msg: Option<String>,
}

async fn password_page(
    admin: Actor,
    State(st): State<AppState>,
    Query(q): Query<MsgQuery>,
) -> Result<Response, AppError> {
    render(&PasswordTemplate {
        l: st.layout("Change password", Some(&admin)),
        error: None,
        done: q.msg.as_deref() == Some("changed"),
    })
}

#[derive(Deserialize)]
struct PasswordForm {
    csrf: String,
    current: String,
    new: String,
    confirm: String,
}

async fn password_change(
    admin: Actor,
    State(st): State<AppState>,
    client: ClientInfo,
    jar: CookieJar,
    Form(f): Form<PasswordForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let error =
        if !check_current_password(&st, &client, admin.id, &admin.username, &f.current).await? {
            Some("The current password is wrong.".to_string())
        } else if f.new == f.current {
            Some("The new password must differ from the current one.".to_string())
        } else {
            password_problem(&f.new, &f.confirm)
        };
    if let Some(error) = error {
        let page = render(&PasswordTemplate {
            l: st.layout("Change password", Some(&admin)),
            error: Some(error),
            done: false,
        })?;
        return Ok((StatusCode::BAD_REQUEST, page).into_response());
    }
    let hash = hash_password(&st, f.new).await?;
    queries::update_password(&st.db, admin.id, &hash).await?;
    // Every other session ends; this browser gets a fresh one.
    let jar = restart_session(&st, jar, &admin).await?;
    audit::note(&st, &admin, "password-change", "", None).await;
    Ok((
        jar,
        Redirect::to(&format!("{}/password?msg=changed", admin.base())),
    )
        .into_response())
}

// ---- two-factor authentication ------------------------------------------------
// Two methods, in any combination: an authenticator app (TOTP) and passkeys.
// Recovery codes are shared; the first method set up issues them.

struct PasskeyView {
    id: i64,
    name: String,
    created: String,
    last_used: Option<String>,
    /// Set if the passkey belongs to another host name than this one.
    other_host: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/twofa.html")]
struct TwofaTemplate {
    l: Layout,
    /// This account must have 2FA (site setting).
    required: bool,
    totp_on: bool,
    passkeys: Vec<PasskeyView>,
    remaining_codes: i64,
    /// Passkeys can work at this address (HTTPS and PUBLIC_URL).
    passkeys_work: bool,
    max_name: usize,
    v: View,
}

/// What a request adds to the plain 2FA page.
#[derive(Default)]
struct View {
    /// TOTP enrolment in progress: secret (base32) and QR code (inline SVG).
    setup_secret: Option<String>,
    setup_qr: String,
    /// Passkey enrolment in progress: options for the prompt (JSON).
    passkey: Option<String>,
    /// Shown exactly once after enabling / regenerating.
    new_codes: Vec<String>,
    done: Option<&'static str>,
    error: Option<String>,
}

impl View {
    fn error(msg: impl Into<String>) -> Self {
        Self {
            error: Some(msg.into()),
            ..Self::default()
        }
    }

    fn totp_setup(st: &AppState, user: &Actor, secret: &[u8]) -> Self {
        let uri = totp::otpauth_uri(&st.site().name, &user.username, secret);
        Self {
            setup_secret: Some(totp::base32_encode(secret)),
            setup_qr: totp::qr_svg(&uri),
            ..Self::default()
        }
    }
}

fn require_totp(st: &AppState) -> Result<[u8; 32], AppError> {
    match (st.config.security.totp_enabled, st.config.security.totp_key) {
        (true, Some(key)) => Ok(key),
        _ => Err(AppError::NotFound),
    }
}

async fn twofa_render(
    st: &AppState,
    user: &Actor,
    headers: &HeaderMap,
    v: View,
) -> Result<Response, AppError> {
    let rp = passkeys::relying_party(st, headers);
    let here = rp.as_ref().map(|r| r.id.as_str());
    let passkeys = queries::list_passkeys(&st.db, user.id)
        .await?
        .into_iter()
        .map(|p| PasskeyView {
            id: p.id,
            name: p.name,
            created: p.created_at.day_text(),
            last_used: p.last_used_at.map(|t| t.minute_text()),
            other_host: (here != Some(p.rp_id.as_str())).then_some(p.rp_id),
        })
        .collect();
    let status = if v.error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let title = "Two-factor authentication";
    let t = TwofaTemplate {
        l: if v.passkey.is_some() {
            st.layout_with_script(title, Some(user))
        } else {
            st.layout(title, Some(user))
        },
        required: st.requires_2fa(user.is_admin),
        totp_on: queries::get_totp(&st.db, user.id).await?.totp_enabled != 0,
        passkeys,
        remaining_codes: queries::unused_recovery_codes(&st.db, user.id).await?,
        passkeys_work: rp.is_some(),
        max_name: passkeys::MAX_NAME,
        v,
    };
    let page = render_passkey_prompt(&t, &t.l)?;
    Ok((status, page).into_response())
}

async fn twofa_page(
    user: Actor,
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    require_totp(&st)?;
    twofa_render(&st, &user, &headers, View::default()).await
}

/// New recovery codes, replacing any old ones.
async fn issue_codes(st: &AppState, user: &Actor) -> Result<Vec<String>, AppError> {
    let codes = totp::new_recovery_codes();
    let hashes: Vec<String> = codes.iter().map(|c| totp::recovery_hash(c)).collect();
    queries::replace_recovery_codes(&st.db, user.id, &hashes).await?;
    Ok(codes)
}

/// After a method was added: recovery codes, unless some are left from the
/// other method.
async fn codes_if_none(st: &AppState, user: &Actor) -> Result<Vec<String>, AppError> {
    if queries::unused_recovery_codes(&st.db, user.id).await? > 0 {
        return Ok(Vec::new());
    }
    issue_codes(st, user).await
}

const WRONG_PASSWORD: &str = "The password is wrong.";
const STILL_REQUIRED: &str = "This site requires two-factor authentication, so your only method \
                              cannot be removed. Add another one first.";

#[derive(Deserialize)]
struct PasswordOnlyForm {
    csrf: String,
    password: String,
}

/// Generates a secret (stored encrypted, not active yet) and shows it.
async fn twofa_setup(
    user: Actor,
    State(st): State<AppState>,
    client: ClientInfo,
    headers: HeaderMap,
    Form(f): Form<PasswordOnlyForm>,
) -> Result<Response, AppError> {
    let key = require_totp(&st)?;
    user.verify_csrf(&f.csrf)?;
    let v = if !check_current_password(&st, &client, user.id, &user.username, &f.password).await? {
        View::error(WRONG_PASSWORD)
    } else if queries::get_totp(&st.db, user.id).await?.totp_enabled != 0 {
        View::error("An authenticator app is already set up.")
    } else {
        let secret = totp::new_secret();
        queries::set_pending_totp(&st.db, user.id, &totp::encrypt(&key, &secret)).await?;
        View::totp_setup(&st, &user, &secret)
    };
    twofa_render(&st, &user, &headers, v).await
}

#[derive(Deserialize)]
struct ConfirmForm {
    csrf: String,
    code: String,
}

/// Turns TOTP on once a code from the new secret checks out, and shows the
/// recovery codes once.
async fn twofa_confirm(
    user: Actor,
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<ConfirmForm>,
) -> Result<Response, AppError> {
    let key = require_totp(&st)?;
    user.verify_csrf(&f.csrf)?;
    let t = queries::get_totp(&st.db, user.id).await?;
    let Some(secret) = t
        .totp_secret_enc
        .as_deref()
        .filter(|_| t.totp_enabled == 0)
        .and_then(|s| totp::decrypt(&key, s))
    else {
        let v = View::error("Start the setup again.");
        return twofa_render(&st, &user, &headers, v).await;
    };
    let digits: String = f.code.chars().filter(|c| !c.is_whitespace()).collect();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let ok = match totp::verify(&secret, &digits, now, t.totp_last_step) {
        Some(step) => queries::claim_totp_step(&st.db, user.id, step).await?,
        None => false,
    };
    let v = if ok {
        queries::enable_totp(&st.db, user.id).await?;
        audit::note(&st, &user, "2fa-app-add", "", None).await;
        View {
            new_codes: codes_if_none(&st, &user).await?,
            done: Some("Authenticator app added."),
            ..View::default()
        }
    } else {
        View {
            error: Some(
                "That code did not match. Check the time on your device and try the next code."
                    .into(),
            ),
            ..View::totp_setup(&st, &user, &secret)
        }
    };
    twofa_render(&st, &user, &headers, v).await
}

async fn twofa_recovery(
    user: Actor,
    State(st): State<AppState>,
    client: ClientInfo,
    headers: HeaderMap,
    Form(f): Form<PasswordOnlyForm>,
) -> Result<Response, AppError> {
    require_totp(&st)?;
    user.verify_csrf(&f.csrf)?;
    let v = if !check_current_password(&st, &client, user.id, &user.username, &f.password).await? {
        View::error(WRONG_PASSWORD)
    } else if !queries::has_2fa(&st.db, user.id).await? {
        View::error("Set up an authenticator app or a passkey first.")
    } else {
        audit::note(&st, &user, "recovery-codes", "", Some("new ones made")).await;
        View {
            new_codes: issue_codes(&st, &user).await?,
            ..View::default()
        }
    };
    twofa_render(&st, &user, &headers, v).await
}

/// After a method was removed: with none left, 2FA is off and everything
/// about it is deleted; otherwise only the user's other sessions end.
async fn method_removed(
    st: &AppState,
    user: &Actor,
    headers: &HeaderMap,
    done: &'static str,
) -> Result<Response, AppError> {
    if !queries::has_2fa(&st.db, user.id).await? {
        queries::reset_2fa(&st.db, Some(&user.username)).await?;
        audit::note(st, user, "2fa-off", "", Some("last method removed")).await;
        return Ok(Redirect::to("/login").into_response());
    }
    queries::delete_user_sessions(&st.db, user.id, Some(&user.session_hash)).await?;
    tracing::info!("second factor removed");
    let v = View {
        done: Some(done),
        ..View::default()
    };
    twofa_render(st, user, headers, v).await
}

#[derive(Deserialize)]
struct DisableForm {
    csrf: String,
    password: String,
    code: String,
}

/// Removes the authenticator app.
async fn twofa_disable(
    user: Actor,
    State(st): State<AppState>,
    client: ClientInfo,
    headers: HeaderMap,
    Form(f): Form<DisableForm>,
) -> Result<Response, AppError> {
    require_totp(&st)?;
    user.verify_csrf(&f.csrf)?;
    let last = queries::list_passkeys(&st.db, user.id).await?.is_empty();
    if last && st.requires_2fa(user.is_admin) {
        return twofa_render(&st, &user, &headers, View::error(STILL_REQUIRED)).await;
    }
    let password_ok =
        check_current_password(&st, &client, user.id, &user.username, &f.password).await?;
    let limiter = &st.second_factor_limiter;
    if password_ok && let Err(wait) = limiter.attempt(client.ip, &user.username) {
        return Err(AppError::TooManyRequests(format!(
            "Too many failed attempts. Try again in {} seconds.",
            wait.as_secs().max(1)
        )));
    }
    if !password_ok || !second_factor_ok(&st, user.id, &f.code).await? {
        // A wrong password is already in the log.
        if password_ok {
            let detail = lockout_note(limiter, &client, &user.username, "wrong code");
            audit::note_failed(&st, &user, "2fa-app-remove", "", Some(&detail)).await;
        }
        let v = View::error("Password or code is wrong.");
        return twofa_render(&st, &user, &headers, v).await;
    }
    limiter.reset(client.ip, &user.username);
    queries::disable_totp(&st.db, user.id).await?;
    audit::note(&st, &user, "2fa-app-remove", "", None).await;
    method_removed(&st, &user, &headers, "Authenticator app removed.").await
}

// ---- passkeys -------------------------------------------------------------------

#[derive(Deserialize)]
struct PasskeyStartForm {
    csrf: String,
    password: String,
    #[serde(default)]
    name: String,
}

/// Shows the prompt that creates a passkey.
async fn passkey_start(
    user: Actor,
    State(st): State<AppState>,
    client: ClientInfo,
    headers: HeaderMap,
    Form(f): Form<PasskeyStartForm>,
) -> Result<Response, AppError> {
    require_totp(&st)?;
    user.verify_csrf(&f.csrf)?;
    let Some(rp) = passkeys::relying_party(&st, &headers) else {
        return Err(AppError::NotFound);
    };
    let rows = queries::list_passkeys(&st.db, user.id).await?;
    let name = f.name.trim();
    let v = if !check_current_password(&st, &client, user.id, &user.username, &f.password).await? {
        View::error(WRONG_PASSWORD)
    } else if rows.len() >= passkeys::MAX_PASSKEYS {
        View::error("You have the most passkeys allowed. Remove one first.")
    } else if name.chars().count() > passkeys::MAX_NAME {
        View::error("That name is too long.")
    } else {
        let existing: Vec<_> = rows
            .iter()
            .filter(|r| r.rp_id == rp.id)
            .filter_map(|r| serde_json::from_str(&r.credential).ok())
            .collect();
        let (options, state) = rp.start_registration(user.id, &user.username, &existing)?;
        let name = if name.is_empty() { "Passkey" } else { name }.to_string();
        st.passkey_challenges
            .put(&user.session_hash, Pending::Registration { name, state });
        View {
            passkey: Some(options),
            ..View::default()
        }
    };
    twofa_render(&st, &user, &headers, v).await
}

#[derive(Deserialize)]
struct PasskeyFinishForm {
    csrf: String,
    /// The browser's answer as JSON (static/passkeys.js).
    credential: String,
}

/// Stores the new passkey, which turns 2FA on.
async fn passkey_finish(
    user: Actor,
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(f): Form<PasskeyFinishForm>,
) -> Result<Response, AppError> {
    require_totp(&st)?;
    user.verify_csrf(&f.csrf)?;
    let pending = st.passkey_challenges.take(&user.session_hash);
    let (Some(Pending::Registration { name, state }), Some(rp)) =
        (pending, passkeys::relying_party(&st, &headers))
    else {
        let v = View::error("The passkey prompt expired. Start again.");
        return twofa_render(&st, &user, &headers, v).await;
    };
    let passkey = match rp.finish_registration(&f.credential, &state) {
        Ok(p) => p,
        Err(e) => {
            tracing::info!(reason = %e, "new passkey refused");
            let v = View::error("That passkey was not accepted. Start again.");
            return twofa_render(&st, &user, &headers, v).await;
        }
    };
    let json = serde_json::to_string(&passkey).map_err(AppError::internal)?;
    let hash = passkeys::cred_hash(&passkey);
    let v = match queries::add_passkey(&st.db, user.id, &hash, &rp.id, &name, &json).await {
        Ok(()) => {
            audit::note(&st, &user, "passkey-add", &name, None).await;
            View {
                new_codes: codes_if_none(&st, &user).await?,
                done: Some("Passkey added."),
                ..View::default()
            }
        }
        Err(e) if queries::is_unique_violation(&e) => {
            View::error("That passkey is already registered.")
        }
        Err(e) => return Err(e.into()),
    };
    twofa_render(&st, &user, &headers, v).await
}

#[derive(Deserialize)]
struct PasskeyRemoveForm {
    csrf: String,
    password: String,
    id: i64,
}

async fn passkey_remove(
    user: Actor,
    State(st): State<AppState>,
    client: ClientInfo,
    headers: HeaderMap,
    Form(f): Form<PasskeyRemoveForm>,
) -> Result<Response, AppError> {
    require_totp(&st)?;
    user.verify_csrf(&f.csrf)?;
    let rows = queries::list_passkeys(&st.db, user.id).await?;
    let Some(name) = rows.iter().find(|r| r.id == f.id).map(|r| r.name.clone()) else {
        return Err(AppError::NotFound);
    };
    let last = rows.len() == 1 && queries::get_totp(&st.db, user.id).await?.totp_enabled == 0;
    if last && st.requires_2fa(user.is_admin) {
        return twofa_render(&st, &user, &headers, View::error(STILL_REQUIRED)).await;
    }
    if !check_current_password(&st, &client, user.id, &user.username, &f.password).await? {
        return twofa_render(&st, &user, &headers, View::error(WRONG_PASSWORD)).await;
    }
    queries::delete_passkey(&st.db, user.id, f.id).await?;
    audit::note(&st, &user, "passkey-remove", &name, None).await;
    method_removed(&st, &user, &headers, "Passkey removed.").await
}
