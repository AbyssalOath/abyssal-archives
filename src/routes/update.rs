//! /admin/update: the version, checking for a new one, and asking the host to
//! update, undo or save a snapshot (src/update.rs, docs/UPDATING.md).

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;

use super::auth::{AdminUser, Factor, confirm_identity, passkey_prompt};
use crate::audit::note;
use crate::dates::DateText;
use crate::db::queries;
use crate::error::AppError;
use crate::net::ClientInfo;
use crate::settings;
use crate::state::AppState;
use crate::update::{self, HostStatus, Request};
use crate::util::human_size;
use crate::views::{Layout, render, render_passkey_prompt};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/update", get(page))
        .route("/admin/update/check", post(check))
        .route("/admin/update/hourly", post(hourly))
        .route(
            "/admin/update/confirm/{action}/{target}",
            get(confirm_page).post(confirm),
        )
}

fn unix_text(secs: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(secs)
        .map(|t| t.minute_text())
        .unwrap_or_default()
}

struct SnapshotRow {
    id: String,
    version: String,
    created: String,
    kind: &'static str,
}

#[derive(Template)]
#[template(path = "admin/update.html")]
struct UpdateTemplate {
    l: Layout,
    current: &'static str,
    newer: Option<String>,
    notes_url: String,
    /// When GitHub was last asked successfully ("" = not since the start).
    checked: String,
    check_error: Option<String>,
    hourly: bool,
    /// The host reports its state (install.sh was run).
    host: bool,
    service: bool,
    needed: String,
    free: String,
    enough: bool,
    keep: u32,
    /// What is going on right now.
    busy: Option<&'static str>,
    /// (worked, message, when)
    last: Option<(bool, String, String)>,
    snapshots: Vec<SnapshotRow>,
    /// The newest snapshot made for an update: what "undo" usually means.
    last_update: Option<String>,
    flash: Option<&'static str>,
}

#[derive(Deserialize)]
struct MsgQuery {
    msg: Option<String>,
}

fn busy_text(host: &HostStatus, waiting: bool) -> Option<&'static str> {
    match &host.running {
        Some(r) => Some(match (r.op.as_str(), r.step.as_str()) {
            (_, "snapshot") => "Saving a snapshot.",
            ("undo", _) => "Undoing.",
            _ => "Updating.",
        }),
        None if waiting => Some("Asked the server. It downloads and checks everything first."),
        None => None,
    }
}

async fn page(
    admin: AdminUser,
    State(st): State<AppState>,
    Query(q): Query<MsgQuery>,
) -> Result<Response, AppError> {
    let flash = match q.msg.as_deref() {
        Some("checked") => Some("Asked GitHub for the newest version."),
        Some("wait") => Some("Checked less than a minute ago."),
        Some("saved") => Some("Saved."),
        _ => None,
    };
    let host = update::host_status(&st).await;
    let known = host.is_some();
    let host = host.unwrap_or_default();
    let busy = busy_text(&host, update::is_waiting(&st).await);
    let checked = st.update.lock().unwrap().clone();
    let newer = checked.newer().map(str::to_string);
    let mut l = st.layout("Updates", Some(&admin));
    if busy.is_some() {
        l.refresh = Some(5);
    }
    let reserve = st.config.security.storage_min_free_bytes;
    render(&UpdateTemplate {
        l,
        current: update::CURRENT,
        notes_url: format!(
            "https://github.com/{}/releases/tag/v{}",
            st.config.update_repo,
            newer.as_deref().unwrap_or(update::CURRENT)
        ),
        newer,
        checked: checked.at.map(|t| t.minute_text()).unwrap_or_default(),
        check_error: checked.error,
        hourly: st.site().update_check_hourly,
        host: known,
        service: host.service,
        needed: human_size(host.needed),
        free: human_size(host.free),
        enough: host.needed.saturating_add(reserve) <= host.free,
        keep: host.keep,
        busy,
        last: host.last.map(|l| (l.ok, l.message, unix_text(l.finished))),
        last_update: host
            .snapshots
            .iter()
            .find(|s| s.kind == "update")
            .map(|s| s.id.clone()),
        snapshots: host
            .snapshots
            .into_iter()
            .map(|s| SnapshotRow {
                created: unix_text(s.created),
                kind: match s.kind.as_str() {
                    "update" => "before an update",
                    "undo" => "before an undo",
                    _ => "saved by hand",
                },
                id: s.id,
                version: s.version,
            })
            .collect(),
        flash,
    })
}

#[derive(Deserialize)]
struct CheckForm {
    csrf: String,
}

async fn check(
    admin: AdminUser,
    State(st): State<AppState>,
    Form(f): Form<CheckForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let asked = update::check(&st).await;
    let msg = if asked { "checked" } else { "wait" };
    Ok(Redirect::to(&format!("/admin/update?msg={msg}")).into_response())
}

#[derive(Deserialize)]
struct HourlyForm {
    csrf: String,
    hourly: Option<String>,
}

async fn hourly(
    admin: AdminUser,
    State(st): State<AppState>,
    Form(f): Form<HourlyForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let mut site = st.site();
    let on = f.hourly.is_some();
    if site.update_check_hourly != on {
        site.update_check_hourly = on;
        settings::save(&st.db, &st.config, &site).await?;
        let what = if on {
            "hourly update check on"
        } else {
            "hourly update check off"
        };
        note(&st, &admin, "settings", "updates", Some(what)).await;
        st.set_site(site);
    }
    Ok(Redirect::to("/admin/update?msg=saved").into_response())
}

// ---- update, undo, snapshot: confirmed with password and second factor -------------

#[derive(Template)]
#[template(path = "admin/update_confirm.html")]
struct ConfirmTemplate {
    l: Layout,
    action: String,
    target: String,
    current: &'static str,
    /// Undo: the snapshot's version and time, and what was added since.
    version: String,
    created: String,
    lost: Vec<String>,
    /// A second factor is needed.
    second: bool,
    totp: bool,
    passkey: Option<String>,
    error: Option<&'static str>,
}

/// The request behind a URL, if it makes sense right now.
async fn wanted(
    st: &AppState,
    action: &str,
    target: &str,
) -> Result<(Request, HostStatus), AppError> {
    let host = update::host_status(st).await.unwrap_or_default();
    let newer = st.update.lock().unwrap().newer().map(str::to_string);
    let request = match action {
        "update" if newer.as_deref() == Some(target) => Request::Update(target.into()),
        "undo" if host.snapshots.iter().any(|s| s.id == target) => Request::Undo(target.into()),
        "snapshot" if target == "now" => Request::Snapshot,
        _ => return Err(AppError::NotFound),
    };
    Ok((request, host))
}

async fn confirm_render(
    st: &AppState,
    admin: &AdminUser,
    headers: &HeaderMap,
    action: String,
    target: String,
    error: Option<&'static str>,
) -> Result<Response, AppError> {
    let (_, host) = wanted(st, &action, &target).await?;
    let snapshot = host.snapshots.iter().find(|s| s.id == target);
    let mut lost = Vec::new();
    if let Some(s) = snapshot {
        let n = queries::created_since(&st.db, s.created).await?;
        for (n, one, many) in [
            (n.0, "project", "projects"),
            (n.1, "release", "releases"),
            (n.2, "file", "files"),
            (n.3, "account", "accounts"),
        ] {
            if n > 0 {
                lost.push(format!("{n} {}", if n == 1 { one } else { many }));
            }
        }
    }
    let second = st.config.security.totp_enabled && queries::has_2fa(&st.db, admin.id).await?;
    let passkey = if second {
        passkey_prompt(st, headers, admin.id, &admin.session_hash).await?
    } else {
        None
    };
    let title = "Confirm";
    let t = ConfirmTemplate {
        l: if passkey.is_some() {
            st.layout_with_script(title, Some(admin))
        } else {
            st.layout(title, Some(admin))
        },
        current: update::CURRENT,
        version: snapshot.map(|s| s.version.clone()).unwrap_or_default(),
        created: snapshot.map(|s| unix_text(s.created)).unwrap_or_default(),
        lost,
        second,
        totp: second && queries::get_totp(&st.db, admin.id).await?.totp_enabled != 0,
        passkey,
        action,
        target,
        error,
    };
    let page = render_passkey_prompt(&t, &t.l)?;
    let code = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    Ok((code, page).into_response())
}

async fn confirm_page(
    admin: AdminUser,
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((action, target)): Path<(String, String)>,
) -> Result<Response, AppError> {
    confirm_render(&st, &admin, &headers, action, target, None).await
}

#[derive(Deserialize)]
struct ConfirmForm {
    csrf: String,
    password: String,
    #[serde(default)]
    code: String,
    /// The browser's answer to the passkey prompt.
    #[serde(default)]
    credential: String,
}

async fn confirm(
    admin: AdminUser,
    State(st): State<AppState>,
    client: ClientInfo,
    headers: HeaderMap,
    Path((action, target)): Path<(String, String)>,
    Form(f): Form<ConfirmForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let (request, host) = wanted(&st, &action, &target).await?;
    let factor = if f.credential.is_empty() {
        Factor::Code(f.code)
    } else {
        Factor::Passkey(f.credential)
    };
    let error = if !host.service {
        Some("Updating from this page is not set up on the server.")
    } else if host.running.is_some() || update::is_waiting(&st).await {
        Some("The server is already working on a request.")
    } else {
        confirm_identity(&st, &client, &headers, &admin, &f.password, factor).await?
    };
    if error.is_some() {
        return confirm_render(&st, &admin, &headers, action, target, error).await;
    }
    let (name, target) = match &request {
        Request::Update(v) => ("update-site", v.as_str()),
        Request::Undo(id) => ("undo-update", id.as_str()),
        Request::Snapshot => ("snapshot-site", ""),
    };
    // First: an undo replaces the database soon after.
    note(&st, &admin, name, target, None).await;
    update::send(&st, &request)
        .await
        .map_err(AppError::internal)?;
    Ok(Redirect::to("/admin/update").into_response())
}
