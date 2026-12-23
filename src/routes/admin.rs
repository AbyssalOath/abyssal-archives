//! Admin area: dashboard, project/release CRUD, file import and upload,
//! mirrors, site settings. Every POST verifies the session's CSRF token.
//!
//! Project, release and file handlers are mounted twice: under /admin for
//! administrators (every project) and under /my for members (only their own
//! projects; see docs/MEMBERS.md). They take [`Actor`]; the admin-only ones
//! (import, mirrors, signatures, settings, ...) take [`AdminUser`].

use std::time::{Duration, SystemTime};

use askama::Template;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Form, Multipart, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use futures_util::TryStreamExt;
use serde::Deserialize;
use time::Date;
use tokio::io::AsyncWriteExt;

use super::auth::{Actor, AdminUser};
use crate::audit::{Changes, note};
use crate::config::parse_size;
use crate::config::{Config, validate_base_url};
use crate::dates::{self, DateText};
use crate::db::models::{
    FileRow, ImportBatch, Mirror, Project, Release, Stats, WorkspaceProject, review, status,
};
use crate::db::queries::{self, NewFile, NewMirror, ProjectInput, is_unique_violation};
use crate::error::AppError;
use crate::hashing::{Digests, MultiHasher, hash_reader};
use crate::importer::{self, strip_hash_store};
use crate::incoming;
use crate::mirrors::{
    self, MirrorKind, archive_org_urls, clean_label, github_release_url, status as mirror_status,
    validate_mirror,
};
use crate::net::ClientInfo;
use crate::settings::{self, Require2fa, SiteSettings};
use crate::state::AppState;
use crate::storage::new_key;
use crate::tree::{self, TreeRow};
use crate::util::{human_size, is_valid_slug, release_path, sanitize_filename, slugify};
use crate::views::{Layout, render};

/// Longest description / release notes (forms are capped at 64 KiB).
const MAX_TEXT_BYTES: usize = 60_000;

pub fn routes(config: &Config) -> Router<AppState> {
    Router::new()
        .merge(workspace_routes("/admin", config))
        .merge(workspace_routes("/my", config))
        .route("/my", get(|| async { Redirect::to("/my/projects") }))
        .route("/admin", get(dashboard))
        .route("/admin/integrity", post(integrity_start))
        .route("/admin/releases/{id}/import", post(import_file))
        .route("/admin/releases/{id}/import-all", post(import_all))
        .route("/admin/imports/{id}", get(import_page))
        .route("/admin/log", get(audit_page))
        .route("/admin/releases/{id}/signature", post(release_signature))
        .route("/admin/files/{id}/mirror", post(file_set_mirror))
        .route(
            "/admin/files/{id}/mirrors",
            get(mirrors_page).post(mirror_add),
        )
        .route("/admin/files/{id}/mirrors/quick", post(mirror_quick_add))
        .route("/admin/mirrors/{id}/{action}", post(mirror_action))
        .route("/admin/files/{id}/rehash", post(file_rehash))
        .route("/admin/settings", get(settings_page).post(settings_save))
}

/// Project, release and file management under `prefix` ("/admin" or "/my").
fn workspace_routes(prefix: &str, config: &Config) -> Router<AppState> {
    // Multipart uploads get their own body limit (the hard cap for everyone;
    // members also have their own, lower limits); every other form keeps
    // the small default.
    let upload_limit = usize::try_from(config.max_upload_bytes).unwrap_or(usize::MAX);
    Router::new()
        .route(
            &format!("{prefix}/projects"),
            get(projects_page).post(project_create),
        )
        .route(
            &format!("{prefix}/projects/{{id}}/edit"),
            get(project_edit_page).post(project_update),
        )
        .route(
            &format!("{prefix}/projects/{{id}}/delete"),
            post(project_delete),
        )
        .route(
            &format!("{prefix}/projects/{{id}}/releases"),
            get(releases_page).post(release_create),
        )
        .route(
            &format!("{prefix}/releases/{{id}}/edit"),
            get(release_edit_page).post(release_update),
        )
        .route(
            &format!("{prefix}/releases/{{id}}/delete"),
            post(release_delete),
        )
        .route(&format!("{prefix}/releases/{{id}}/files"), get(files_page))
        .route(
            &format!("{prefix}/releases/{{id}}/publish"),
            post(release_publish),
        )
        .route(
            &format!("{prefix}/releases/{{id}}/upload"),
            post(upload_files).layer(DefaultBodyLimit::max(upload_limit)),
        )
        .route(&format!("{prefix}/files/{{id}}/delete"), post(file_delete))
        .route(
            &format!("{prefix}/files/{{id}}/recommend"),
            post(file_recommend),
        )
        .route(
            &format!("{prefix}/files/{{id}}/download"),
            get(file_download),
        )
}

#[derive(Deserialize)]
struct DeleteForm {
    csrf: String,
    confirm: Option<String>,
    /// Typed confirmation, required for published items.
    #[serde(default)]
    typed: String,
}

/// Unpublished items: the confirmation box. Published ones (anything the
/// public can download): the exact `expected` text must be typed.
fn require_confirm(f: &DeleteForm, published: bool, expected: &str) -> Result<(), AppError> {
    if published {
        if f.typed.trim() != expected {
            return Err(AppError::BadRequest(format!(
                "This is published. To delete it, type {expected} exactly. \
                 (To hide it but keep its files, unpublish it instead.)"
            )));
        }
    } else if f.confirm.is_none() {
        return Err(AppError::BadRequest(
            "Tick the confirmation box to delete.".into(),
        ));
    }
    Ok(())
}

/// [`note`] for deletions, publishing and R2 settings, which also change what
/// may be on R2.
pub(crate) async fn audit(
    st: &AppState,
    actor: &Actor,
    action: &str,
    target: &str,
    detail: Option<&str>,
) {
    crate::r2::wake(st);
    note(st, actor, action, target, detail).await;
}

/// Deletes stored objects after their rows are gone. Failures only leave
/// orphaned bytes behind, so they are logged rather than surfaced.
pub(crate) async fn delete_objects(st: &AppState, objects: Vec<(String, String)>) {
    for (backend, key) in objects {
        let result = match st.storage.get(&backend) {
            Ok(b) => b.delete(&key).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(backend = %backend, key = %key, error = %e, "could not delete stored object");
        }
    }
}

/// A project the actor may manage: any for administrators, their own for
/// members (404 otherwise, so other members' projects are not revealed).
async fn load_project(st: &AppState, actor: &Actor, id: i64) -> Result<Project, AppError> {
    let p = queries::get_project(&st.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    if !actor.is_admin && p.owner_id != Some(actor.id) {
        return Err(AppError::NotFound);
    }
    Ok(p)
}

async fn load_release(
    st: &AppState,
    actor: &Actor,
    id: i64,
) -> Result<(Project, Release), AppError> {
    let r = queries::get_release(&st.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok((load_project(st, actor, r.project_id).await?, r))
}

async fn load_file(st: &AppState, actor: &Actor, id: i64) -> Result<FileRow, AppError> {
    let f = queries::get_file(&st.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    load_release(st, actor, f.release_id).await?;
    Ok(f)
}

/// `project/version/path` of a file, for the audit log.
async fn file_target(st: &AppState, actor: &Actor, f: &FileRow) -> Result<String, AppError> {
    let (p, r) = load_release(st, actor, f.release_id).await?;
    Ok(format!("{}/{}/{}", p.slug, r.version, f.path))
}

/// An edit's changes, and whether it now waits for review.
fn edit_detail(changes: &Changes, resubmitted: bool) -> String {
    let suffix = if resubmitted { "; sent for review" } else { "" };
    format!("{}{suffix}", changes.summary())
}

/// The review state a member's new or changed project/release gets: pending
/// while "Review member uploads" is on. None = unchanged (administrators,
/// or review off: published directly, but an admin's rejection stands).
fn member_review(st: &AppState, actor: &Actor) -> Option<&'static str> {
    (!actor.is_admin && st.site().review_member_uploads).then_some(review::PENDING)
}

// ---- dashboard -------------------------------------------------------------

#[derive(Template)]
#[template(path = "admin/dashboard.html")]
struct DashboardTemplate {
    l: Layout,
    stats: Stats,
    /// (accounts, projects + releases, limit requests) awaiting a decision.
    pending: (i64, i64, i64),
    total_size: String,
    integrity: crate::integrity::Report,
}

async fn dashboard(admin: AdminUser, State(st): State<AppState>) -> Result<Response, AppError> {
    let stats = queries::stats(&st.db).await?;
    let integrity = st.integrity.lock().unwrap().clone();
    let mut l = st.layout("Admin", Some(&admin));
    if integrity.running {
        l.refresh = Some(5);
    }
    render(&DashboardTemplate {
        l,
        pending: queries::pending_counts(&st.db).await?,
        total_size: human_size(stats.bytes as u64),
        stats,
        integrity,
    })
}

/// Starts the background storage integrity check.
async fn integrity_start(
    admin: AdminUser,
    State(st): State<AppState>,
    Form(f): Form<CsrfOnlyForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    crate::integrity::start(&st);
    note(&st, &admin, "integrity-check", "file storage", None).await;
    Ok(Redirect::to("/admin").into_response())
}

// ---- projects --------------------------------------------------------------

#[derive(Default, Deserialize)]
struct ProjectForm {
    #[serde(default)]
    csrf: String,
    name: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    description_md: String,
}

impl ProjectForm {
    /// Trims, fills in the slug from the name if blank, and validates.
    fn normalize(&mut self) -> Result<(), String> {
        self.name = self.name.trim().to_string();
        self.summary = self.summary.trim().to_string();
        self.slug = self.slug.trim().to_ascii_lowercase();
        if self.slug.is_empty() {
            self.slug = slugify(&self.name);
        }
        if self.name.is_empty() || self.name.chars().count() > 200 {
            return Err("Name is required (at most 200 characters).".into());
        }
        if !is_valid_slug(&self.slug) {
            return Err(
                "Slug may only contain lowercase letters, digits and single dashes (max 64)."
                    .into(),
            );
        }
        if self.summary.chars().count() > 500 {
            return Err("Summary must be at most 500 characters.".into());
        }
        if self.description_md.len() > MAX_TEXT_BYTES {
            return Err("Description is too long.".into());
        }
        Ok(())
    }

    fn input(&self) -> ProjectInput<'_> {
        ProjectInput {
            slug: &self.slug,
            name: &self.name,
            summary: &self.summary,
            description_md: &self.description_md,
        }
    }
}

#[derive(Template)]
#[template(path = "admin/projects.html")]
struct ProjectsTemplate {
    l: Layout,
    projects: Vec<WorkspaceProject>,
    form: ProjectForm,
    error: Option<String>,
    /// Members: "Using X of Y" and the review notice.
    usage: Option<MemberUsage>,
}

/// A member's limits and usage, as shown in the workspace.
pub struct MemberUsage {
    pub used: String,
    pub quota: String,
    pub upload_limit: String,
    pub review: bool,
}

async fn member_usage(st: &AppState, actor: &Actor) -> Result<Option<MemberUsage>, AppError> {
    if actor.is_admin {
        return Ok(None);
    }
    let caps = MemberCaps::load(st, actor.id).await?;
    Ok(Some(MemberUsage {
        used: human_size(caps.used),
        quota: human_size(caps.quota),
        upload_limit: human_size(caps.file_limit),
        review: st.site().review_member_uploads,
    }))
}

async fn render_projects(
    st: &AppState,
    actor: &Actor,
    form: ProjectForm,
    error: Option<String>,
) -> Result<Response, AppError> {
    let owner = (!actor.is_admin).then_some(actor.id);
    let status = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let title = if actor.is_admin {
        "Projects"
    } else {
        "My projects"
    };
    let page = render(&ProjectsTemplate {
        projects: queries::workspace_projects(&st.db, owner).await?,
        l: st.layout(title, Some(actor)),
        form,
        error,
        usage: member_usage(st, actor).await?,
    })?;
    Ok((status, page).into_response())
}

async fn projects_page(actor: Actor, State(st): State<AppState>) -> Result<Response, AppError> {
    render_projects(&st, &actor, ProjectForm::default(), None).await
}

async fn project_create(
    actor: Actor,
    State(st): State<AppState>,
    Form(mut f): Form<ProjectForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let review = member_review(&st, &actor).unwrap_or(review::APPROVED);
    let error = match f.normalize() {
        Err(e) => e,
        Ok(()) => {
            match queries::create_project(&st.db, &f.input(), actor.id, actor.is_admin, review)
                .await
            {
                Ok(Some(id)) => {
                    note(&st, &actor, "create-project", &f.slug, Some(review)).await;
                    return Ok(
                        Redirect::to(&format!("{}/projects/{id}/releases", actor.base()))
                            .into_response(),
                    );
                }
                // An old name of someone else's project counts as taken.
                Ok(None) => format!("The slug '{}' is already taken.", f.slug),
                Err(e) if is_unique_violation(&e) => {
                    format!("The slug '{}' is already taken.", f.slug)
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    render_projects(&st, &actor, f, Some(error)).await
}

#[derive(Template)]
#[template(path = "admin/project_edit.html")]
struct ProjectEditTemplate {
    l: Layout,
    id: i64,
    form: ProjectForm,
    error: Option<String>,
    review_status: String,
    review_note: String,
    /// The edit sends a published project back for review (member, review on).
    resubmits: bool,
    /// Text to type to delete (the slug) while something is published.
    typed_confirm: String,
}

/// The slug, when the project is published with a published release
/// (deleting it then needs the slug typed); "" otherwise.
async fn project_typed_confirm(st: &AppState, p: &Project) -> Result<String, AppError> {
    let published = p.review_status == review::APPROVED
        && queries::list_releases(&st.db, p.id)
            .await?
            .iter()
            .any(|r| r.review_status == review::APPROVED);
    Ok(if published {
        p.slug.clone()
    } else {
        String::new()
    })
}

async fn project_edit_page(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let p = load_project(&st, &actor, id).await?;
    let typed_confirm = project_typed_confirm(&st, &p).await?;
    render(&ProjectEditTemplate {
        typed_confirm,
        l: st.layout(format!("Edit {}", p.name), Some(&actor)),
        id,
        form: ProjectForm {
            csrf: String::new(),
            name: p.name,
            slug: p.slug,
            summary: p.summary,
            description_md: p.description_md,
        },
        error: None,
        review_status: p.review_status,
        review_note: p.review_note.unwrap_or_default(),
        resubmits: member_review(&st, &actor).is_some(),
    })
}

async fn project_update(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(mut f): Form<ProjectForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let p = load_project(&st, &actor, id).await?;
    let review = member_review(&st, &actor);
    let error = match f.normalize() {
        Err(e) => e,
        Ok(()) => match queries::update_project(
            &st.db,
            id,
            &f.input(),
            review,
            (!actor.is_admin).then_some(actor.id),
        )
        .await
        {
            Ok(true) => {
                let changes = Changes::default()
                    .value("slug", &p.slug, &f.slug)
                    .value("name", &p.name, &f.name)
                    .text("summary", &p.summary, &f.summary)
                    .text("description", &p.description_md, &f.description_md);
                let detail = edit_detail(&changes, review.is_some());
                note(&st, &actor, "edit-project", &p.slug, Some(&detail)).await;
                return Ok(Redirect::to(&format!("{}/projects", actor.base())).into_response());
            }
            Ok(false) => format!("The slug '{}' is already taken.", f.slug),
            Err(e) if is_unique_violation(&e) => format!("The slug '{}' is already taken.", f.slug),
            Err(e) => return Err(e.into()),
        },
    };
    let typed_confirm = project_typed_confirm(&st, &p).await?;
    let page = render(&ProjectEditTemplate {
        typed_confirm,
        l: st.layout("Edit project", Some(&actor)),
        id,
        form: f,
        error: Some(error),
        review_status: p.review_status,
        review_note: p.review_note.unwrap_or_default(),
        resubmits: review.is_some(),
    })?;
    Ok((StatusCode::BAD_REQUEST, page).into_response())
}

async fn project_delete(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<DeleteForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let p = load_project(&st, &actor, id).await?;
    let releases = queries::list_releases(&st.db, id).await?;
    let published = p.review_status == review::APPROVED
        && releases.iter().any(|r| r.review_status == review::APPROVED);
    require_confirm(&f, published, &p.slug)?;
    let objects = queries::objects_for_project(&st.db, id).await?;
    queries::delete_project(&st.db, id).await?; // cascades to releases and files
    let detail = format!(
        "{} releases, {} files{}",
        releases.len(),
        objects.len(),
        if published { ", was published" } else { "" }
    );
    audit(&st, &actor, "delete-project", &p.slug, Some(&detail)).await;
    delete_objects(&st, objects).await;
    Ok(Redirect::to(&format!("{}/projects", actor.base())).into_response())
}

// ---- releases --------------------------------------------------------------

#[derive(Deserialize)]
struct ReleaseForm {
    csrf: String,
    version: String,
    #[serde(default)]
    notes_md: String,
    #[serde(default)]
    released_at: String,
    /// Checkbox: present when ticked.
    prerelease: Option<String>,
}

/// Validated release fields.
struct ReleaseValues {
    version: String,
    released_at: Date,
}

impl ReleaseForm {
    fn validate(&self) -> Result<ReleaseValues, String> {
        let version = self.version.trim().to_string();
        if version.is_empty() || version.chars().count() > 64 {
            return Err("Version is required (at most 64 characters).".into());
        }
        // /p/<project>/latest is the newest release.
        if version.eq_ignore_ascii_case("latest") {
            return Err(
                "\"latest\" is reserved (/p/<project>/latest always means the newest release)."
                    .into(),
            );
        }
        if self.notes_md.len() > MAX_TEXT_BYTES {
            return Err("Release notes are too long.".into());
        }
        let date = self.released_at.trim();
        let released_at = if date.is_empty() {
            dates::now().date()
        } else {
            dates::parse_day(date).ok_or("Date must be YYYY-MM-DD.")?
        };
        Ok(ReleaseValues {
            version,
            released_at,
        })
    }
}

/// Release form fields as shown in templates.
#[derive(Default)]
struct ReleaseFields {
    version: String,
    notes_md: String,
    released_at: String,
    prerelease: bool,
}

impl From<&ReleaseForm> for ReleaseFields {
    fn from(f: &ReleaseForm) -> Self {
        Self {
            version: f.version.clone(),
            notes_md: f.notes_md.clone(),
            released_at: f.released_at.clone(),
            prerelease: f.prerelease.is_some(),
        }
    }
}

struct ReleaseRow {
    id: i64,
    version: String,
    date: String,
    prerelease: bool,
    review_status: String,
    review_note: String,
}

#[derive(Template)]
#[template(path = "admin/releases.html")]
struct ReleasesTemplate {
    l: Layout,
    project: Project,
    releases: Vec<ReleaseRow>,
    form: ReleaseFields,
    error: Option<String>,
}

async fn render_releases(
    st: &AppState,
    actor: &Actor,
    project: Project,
    form: ReleaseFields,
    error: Option<String>,
) -> Result<Response, AppError> {
    let releases = queries::list_releases(&st.db, project.id)
        .await?
        .into_iter()
        .map(|r| ReleaseRow {
            id: r.id,
            version: r.version,
            date: r.released_at.day_text(),
            prerelease: r.prerelease,
            review_status: r.review_status,
            review_note: r.review_note.unwrap_or_default(),
        })
        .collect();
    let status = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let page = render(&ReleasesTemplate {
        l: st.layout(format!("Releases of {}", project.name), Some(actor)),
        project,
        releases,
        form,
        error,
    })?;
    Ok((status, page).into_response())
}

async fn releases_page(
    actor: Actor,
    State(st): State<AppState>,
    Path(project_id): Path<i64>,
) -> Result<Response, AppError> {
    let project = load_project(&st, &actor, project_id).await?;
    let form = ReleaseFields {
        released_at: dates::now().day_text(),
        ..Default::default()
    };
    render_releases(&st, &actor, project, form, None).await
}

async fn release_create(
    actor: Actor,
    State(st): State<AppState>,
    Path(project_id): Path<i64>,
    Form(f): Form<ReleaseForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let project = load_project(&st, &actor, project_id).await?;
    let error = match f.validate() {
        Err(e) => e,
        Ok(v) => match queries::create_release(
            &st.db,
            project_id,
            &v.version,
            &f.notes_md,
            v.released_at,
            f.prerelease.is_some(),
        )
        .await
        {
            Ok(id) => {
                let target = format!("{}/{}", project.slug, v.version);
                note(&st, &actor, "create-release", &target, Some("draft")).await;
                return Ok(
                    Redirect::to(&format!("{}/releases/{id}/files", actor.base())).into_response(),
                );
            }
            Err(e) if is_unique_violation(&e) => format!("Version '{}' already exists.", v.version),
            Err(e) => return Err(e.into()),
        },
    };
    render_releases(&st, &actor, project, (&f).into(), Some(error)).await
}

#[derive(Template)]
#[template(path = "admin/release_edit.html")]
struct ReleaseEditTemplate {
    l: Layout,
    project: Project,
    id: i64,
    form: ReleaseFields,
    error: Option<String>,
    /// The edit sends a published release back for review.
    resubmits: bool,
    /// Text to type to delete (the version) while published.
    typed_confirm: String,
}

fn release_typed_confirm(project: &Project, r: &Release) -> String {
    if project.review_status == review::APPROVED && r.review_status == review::APPROVED {
        r.version.clone()
    } else {
        String::new()
    }
}

async fn release_edit_page(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let (project, r) = load_release(&st, &actor, id).await?;
    render(&ReleaseEditTemplate {
        typed_confirm: release_typed_confirm(&project, &r),
        l: st.layout(format!("Edit {} {}", project.name, r.version), Some(&actor)),
        resubmits: member_review(&st, &actor).is_some() && r.review_status != review::DRAFT,
        project,
        id,
        form: ReleaseFields {
            version: r.version,
            notes_md: r.notes_md,
            released_at: r.released_at.day_text(),
            prerelease: r.prerelease,
        },
        error: None,
    })
}

async fn release_update(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<ReleaseForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let (project, old) = load_release(&st, &actor, id).await?;
    let review = member_review(&st, &actor);
    // A draft just stays one.
    let resubmits = review.is_some() && old.review_status != review::DRAFT;
    let error = match f.validate() {
        Err(e) => e,
        Ok(v) => match queries::update_release(
            &st.db,
            id,
            &v.version,
            &f.notes_md,
            v.released_at,
            f.prerelease.is_some(),
            review,
        )
        .await
        {
            Ok(()) => {
                let changes = Changes::default()
                    .value("version", &old.version, &v.version)
                    .value(
                        "date",
                        &old.released_at.day_text(),
                        &v.released_at.day_text(),
                    )
                    .flag("pre-release", old.prerelease, f.prerelease.is_some())
                    .text("notes", &old.notes_md, &f.notes_md);
                let detail = edit_detail(&changes, resubmits);
                let target = format!("{}/{}", project.slug, old.version);
                note(&st, &actor, "edit-release", &target, Some(&detail)).await;
                return Ok(Redirect::to(&format!(
                    "{}/projects/{}/releases",
                    actor.base(),
                    project.id
                ))
                .into_response());
            }
            Err(e) if is_unique_violation(&e) => format!("Version '{}' already exists.", v.version),
            Err(e) => return Err(e.into()),
        },
    };
    let page = render(&ReleaseEditTemplate {
        typed_confirm: release_typed_confirm(&project, &old),
        l: st.layout("Edit release", Some(&actor)),
        project,
        id,
        form: (&f).into(),
        error: Some(error),
        resubmits,
    })?;
    Ok((StatusCode::BAD_REQUEST, page).into_response())
}

async fn release_delete(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<DeleteForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let (project, release) = load_release(&st, &actor, id).await?;
    let published =
        project.review_status == review::APPROVED && release.review_status == review::APPROVED;
    require_confirm(&f, published, &release.version)?;
    let objects = queries::objects_for_release(&st.db, id).await?;
    queries::delete_release(&st.db, id).await?; // cascades to files
    let detail = format!(
        "{} files{}",
        objects.len(),
        if published { ", was published" } else { "" }
    );
    let target = format!("{}/{}", project.slug, release.version);
    audit(&st, &actor, "delete-release", &target, Some(&detail)).await;
    delete_objects(&st, objects).await;
    Ok(Redirect::to(&format!(
        "{}/projects/{}/releases",
        actor.base(),
        project.id
    ))
    .into_response())
}

// ---- files: listing ----------------------------------------------------------

struct AdminFileView {
    id: i64,
    path: String,
    status: String,
    error_message: String,
    size: String,
    sha256: String,
    /// Empty for rows created before SHA-512 existed (shown as "n/a").
    sha512: String,
    downloads: i64,
    download_url: String,
    /// "label (kind, status)" per mirror, for the summary line.
    mirrors: Vec<String>,
    /// Opaque storage key (needed when seeding by hand, see docs/TORRENTS.md).
    storage_key: String,
    /// "Recompute hashes" is offered for ready files and for failed files
    /// that were stored once.
    can_rehash: bool,
    /// The release's recommended file (/p/<project>/latest/download).
    recommended: bool,
}

struct CandidateView {
    rel_path: String,
    size: String,
    modified: String,
    settled: bool,
    in_flight: bool,
}

/// Import candidates under one top-level folder of the incoming folder
/// ("" = files directly inside it).
struct CandidateGroup {
    folder: String,
    files: Vec<CandidateView>,
    /// Settled files not being imported, and their total size.
    ready: usize,
    size: String,
}

struct BatchView {
    id: i64,
    created: String,
    folder: String,
    total: i64,
    done: i64,
    skipped: i64,
    failed: i64,
    running: bool,
}

impl From<ImportBatch> for BatchView {
    fn from(b: ImportBatch) -> Self {
        BatchView {
            id: b.id,
            created: b.created_at.minute_text(),
            running: b.finished_at.is_none(),
            folder: b.folder,
            total: b.total,
            done: b.done,
            skipped: b.skipped,
            failed: b.failed,
        }
    }
}

#[derive(Template)]
#[template(path = "admin/files.html")]
struct FilesTemplate {
    l: Layout,
    project: Project,
    release: Release,
    /// Project and release are both approved (public).
    published: bool,
    /// The project is the viewer's own (or has no owner): plain publish
    /// buttons instead of a review.
    own: bool,
    /// Publishing sends the release to an administrator first.
    needs_review: bool,
    /// Members: limits, usage and the review notice.
    usage: Option<MemberUsage>,
    tree: Vec<TreeRow<AdminFileView>>,
    file_count: usize,
    groups: Vec<CandidateGroup>,
    candidate_count: usize,
    batches: Vec<BatchView>,
    incoming_path: String,
    incoming_error: Option<String>,
    min_age_secs: u64,
    allow_web_upload: bool,
    max_upload: String,
    /// The "stored byte-for-byte" line.
    storage_note: &'static str,
    /// SIGN_CHECKSUMS is on.
    sign_checksums: bool,
    /// "none", "current" or "outdated".
    signature_status: &'static str,
    /// Public SHA256SUMS URL of this release (for the signing commands).
    sums_url: String,
    /// Public release page.
    release_url: String,
    flash: Option<&'static str>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct FlashQuery {
    msg: Option<String>,
}

/// Maps known ?msg= codes to text (arbitrary text is never reflected).
fn flash_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "import-started" => "Import started. This page refreshes until it finishes.",
        "rehash-started" => "Recomputing hashes. This page refreshes until it finishes.",
        "uploaded" => "Upload complete.",
        "deleted" => "File deleted.",
        "published" => "Published.",
        "submitted" => "Submitted. An administrator will check it.",
        "draft" => "This release is a draft now. Every file is kept.",
        "mirror-saved" => "Mirror URL saved.",
        "signature-saved" => "Signature saved; SHA256SUMS.asc is now served for this release.",
        "signature-removed" => "Signature removed.",
        "recommended" => "Recommended file set: /latest/download now serves it.",
        "unrecommended" => "This release has no recommended file now.",
        _ => return None,
    })
}

/// `download_url` is the stable public URL once published, otherwise the
/// workspace link (`base`/files/{id}/download) only the owner and admins
/// can use.
fn file_view(
    st: &AppState,
    f: FileRow,
    all_mirrors: &[Mirror],
    public: Option<(&str, &str)>,
    base: &str,
    recommended: Option<i64>,
) -> AdminFileView {
    AdminFileView {
        mirrors: all_mirrors
            .iter()
            .filter(|m| m.file_id == f.id)
            .map(|m| format!("{} ({}, {})", m.label, m.kind, m.status))
            .collect(),
        storage_key: f.storage_key.clone(),
        download_url: match public {
            Some((slug, version)) => st.release_file_url(slug, version, &f.path),
            None => format!("{base}/files/{}/download", f.id),
        },
        can_rehash: f.status == status::READY
            || (f.status == status::FAILED && !f.sha256.is_empty()),
        recommended: recommended == Some(f.id),
        id: f.id,
        path: f.path,
        status: f.status,
        error_message: f.error_message.unwrap_or_default(),
        size: human_size(f.size_bytes as u64),
        sha256: f.sha256,
        sha512: f.sha512.unwrap_or_default(),
        downloads: f.download_count,
    }
}

fn storage_note(st: &AppState) -> &'static str {
    if st.config.strip_metadata && !st.strippers.is_empty() {
        "Files are stored byte-for-byte unless a metadata stripper ran \
         (images and PDFs only; never disk images, archives or binaries)."
    } else {
        "Files are stored byte-for-byte as uploaded or imported (no metadata stripper is active)."
    }
}

/// Groups scanned candidates by their top-level folder.
fn candidate_groups(st: &AppState, list: Vec<incoming::Candidate>) -> Vec<CandidateGroup> {
    let in_flight = st.imports_in_flight.lock().unwrap().clone();
    let canon_root = st.config.incoming_path.canonicalize().ok();
    let mut groups: std::collections::BTreeMap<String, (Vec<CandidateView>, usize, u64)> =
        std::collections::BTreeMap::new();
    for c in list {
        let folder = match c.rel_path.split_once('/') {
            Some((top, _)) => top.to_string(),
            None => String::new(),
        };
        let in_flight = canon_root
            .as_ref()
            .is_some_and(|r| in_flight.contains(&r.join(&c.rel_path)));
        let entry = groups.entry(folder).or_default();
        if c.settled && !in_flight {
            entry.1 += 1;
            entry.2 += c.size;
        }
        entry.0.push(CandidateView {
            in_flight,
            size: human_size(c.size),
            modified: dates::file_time_text(c.modified),
            settled: c.settled,
            rel_path: c.rel_path,
        });
    }
    groups
        .into_iter()
        .map(|(folder, (files, ready, bytes))| CandidateGroup {
            folder,
            files,
            ready,
            size: human_size(bytes),
        })
        .collect()
}

async fn render_files(
    st: &AppState,
    actor: &Actor,
    release_id: i64,
    flash: Option<&'static str>,
    error: Option<String>,
) -> Result<Response, AppError> {
    let (project, release) = load_release(st, actor, release_id).await?;
    let published =
        project.review_status == review::APPROVED && release.review_status == review::APPROVED;
    let all_mirrors = queries::mirrors_for_release(&st.db, release_id).await?;
    let raw_files = queries::files_for_release(&st.db, release_id).await?;
    let signature_status = match (
        release.sums_signature.is_some(),
        crate::routes::public::current_signature(&release, &raw_files).is_some(),
    ) {
        (false, _) => "none",
        (true, true) => "current",
        (true, false) => "outdated",
    };
    let public_base = st.config.public_url.as_deref().unwrap_or("");
    let version_seg = crate::util::encode_path_segment(&release.version);
    let sums_url = format!("{public_base}/p/{}/{version_seg}/SHA256SUMS", project.slug);
    let release_url = format!("/p/{}/{version_seg}", project.slug);
    let public = published.then_some((project.slug.as_str(), release.version.as_str()));
    let mut views: Vec<AdminFileView> = raw_files
        .into_iter()
        .map(|f| {
            file_view(
                st,
                f,
                &all_mirrors,
                public,
                actor.base(),
                release.recommended_file_id,
            )
        })
        .collect();
    // The recommended file first, then by path.
    views.sort_by_key(|v| !v.recommended);
    let busy = views
        .iter()
        .any(|f| f.status == status::IMPORTING || f.status == status::HASHING);
    let file_count = views.len();
    let tree = tree::build(views.into_iter().map(|v| (v.path.clone(), 0, v)).collect());
    let usage = member_usage(st, actor).await?;

    // Scanning touches the disk; keep it off the async workers. Members
    // never see the incoming folder (it is the admin's).
    let root = st.config.incoming_path.clone();
    let min_age = Duration::from_secs(st.config.import_min_age_secs);
    let scan = if actor.is_admin {
        tokio::task::spawn_blocking(move || incoming::scan(&root, min_age, SystemTime::now()))
            .await
            .map_err(AppError::internal)?
    } else {
        Ok(Vec::new())
    };
    let (groups, incoming_error) = match scan {
        Ok(list) => (candidate_groups(st, list), None),
        Err(e) => (
            Vec::new(),
            Some(format!("Cannot read the incoming folder: {e}")),
        ),
    };
    let candidate_count = groups.iter().map(|g| g.files.len()).sum();
    let batches: Vec<BatchView> = if actor.is_admin {
        queries::recent_batches(&st.db, release_id, 3)
            .await?
            .into_iter()
            .map(BatchView::from)
            .collect()
    } else {
        Vec::new()
    };

    let mut l = st.layout(
        format!("Files of {} {}", project.name, release.version),
        Some(actor),
    );
    if busy || batches.iter().any(|b| b.running) {
        l.refresh = Some(5);
    }
    let status = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let max_upload = match &usage {
        Some(u) => u.upload_limit.clone(),
        None => human_size(st.config.max_upload_bytes),
    };
    let page = render(&FilesTemplate {
        l,
        own: project.owner_id.is_none_or(|o| o == actor.id),
        needs_review: member_review(st, actor).is_some(),
        project,
        release,
        published,
        usage,
        tree,
        file_count,
        groups,
        candidate_count,
        batches,
        incoming_path: st.config.incoming_path.display().to_string(),
        incoming_error,
        min_age_secs: st.config.import_min_age_secs,
        allow_web_upload: st.config.allow_web_upload,
        max_upload,
        storage_note: storage_note(st),
        sign_checksums: st.config.sign_checksums,
        signature_status,
        sums_url,
        release_url,
        flash,
        error,
    })?;
    Ok((status, page).into_response())
}

async fn files_page(
    actor: Actor,
    State(st): State<AppState>,
    Path(release_id): Path<i64>,
    Query(q): Query<FlashQuery>,
) -> Result<Response, AppError> {
    render_files(&st, &actor, release_id, flash_text(q.msg.as_deref()), None).await
}

fn files_redirect(actor: &Actor, release_id: i64, msg: &str) -> Response {
    Redirect::to(&format!(
        "{}/releases/{release_id}/files?msg={msg}",
        actor.base()
    ))
    .into_response()
}

/// Serves a stored file to its owner or an administrator, published or not
/// (for checking before / during review). Never counted as a download.
/// While it is not published, the download is in the audit log.
async fn file_download(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    client: ClientInfo,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let f = load_file(&st, &actor, id).await?;
    if f.status != status::READY {
        return Err(AppError::NotFound);
    }
    let (p, r) = load_release(&st, &actor, f.release_id).await?;
    let published = p.review_status == review::APPROVED && r.review_status == review::APPROVED;
    let target = format!("{}/{}/{}", p.slug, r.version, f.path);
    let get = method == Method::GET;
    let resp = crate::routes::public::serve_file(&st, f, client, method, &headers, false).await?;
    // Not for "not modified" and the like, which send no content.
    if get && !published && resp.status().is_success() {
        // Resumed and segmented downloads are several requests.
        let part = headers
            .get(axum::http::header::RANGE)
            .filter(|_| resp.status() == StatusCode::PARTIAL_CONTENT)
            .and_then(|v| v.to_str().ok());
        note(&st, &actor, "download-unpublished", &target, part).await;
    }
    Ok(resp)
}

#[derive(Deserialize)]
struct PublishForm {
    csrf: String,
    /// "publish" or "draft".
    action: String,
}

/// Publishes a draft, or turns a release back into one. For members,
/// publishing means submitting while review is on; an administrator's "do not
/// publish" can only be answered with a new review.
async fn release_publish(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<PublishForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let (project, release) = load_release(&st, &actor, id).await?;
    let submit = member_review(&st, &actor).is_some();
    let from = release.review_status.as_str();
    let refused = !actor.is_admin && from == review::REJECTED;
    let (to, action, msg) = match f.action.as_str() {
        "publish" if from == review::APPROVED => return Ok(files_redirect(&actor, id, "")),
        "publish" if submit && from == review::PENDING => {
            return Ok(files_redirect(&actor, id, "submitted"));
        }
        "publish" if submit => (review::PENDING, "submit-release", "submitted"),
        "publish" if !refused => (review::APPROVED, "publish-release", "published"),
        "draft" if from == review::DRAFT => return Ok(files_redirect(&actor, id, "draft")),
        "draft" if !refused => (review::DRAFT, "draft-release", "draft"),
        "publish" | "draft" => {
            let msg = "An administrator decided not to publish this release. Please ask them.";
            return render_files(&st, &actor, id, None, Some(msg.into())).await;
        }
        _ => return Err(AppError::BadRequest("Unknown action.".into())),
    };
    if !queries::change_release_status(&st.db, id, from, to).await? {
        let msg = "This release was just changed by someone else. Check it and try again.";
        return render_files(&st, &actor, id, None, Some(msg.into())).await;
    }
    let target = format!("{}/{}", project.slug, release.version);
    let detail = format!("was {from}");
    audit(&st, &actor, action, &target, Some(&detail)).await;
    Ok(files_redirect(&actor, id, msg))
}

/// Marks a ready file as the release's recommended download, or clears the
/// mark when it already is.
async fn file_recommend(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<CsrfOnlyForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let file = load_file(&st, &actor, id).await?;
    let (_, release) = load_release(&st, &actor, file.release_id).await?;
    if file.status != status::READY {
        return render_files(
            &st,
            &actor,
            file.release_id,
            None,
            Some("Only ready files can be recommended.".into()),
        )
        .await;
    }
    let (value, msg) = if release.recommended_file_id == Some(id) {
        (None, "unrecommended")
    } else {
        (Some(id), "recommended")
    };
    queries::set_recommended(&st.db, release.id, value).await?;
    let action = if value.is_some() {
        "recommend-file"
    } else {
        "unrecommend-file"
    };
    let target = file_target(&st, &actor, &file).await?;
    note(&st, &actor, action, &target, None).await;
    Ok(files_redirect(&actor, release.id, msg))
}

// ---- files: import from INCOMING_PATH -----------------------------------------

#[derive(Deserialize)]
struct ImportForm {
    csrf: String,
    path: String,
}

#[derive(Deserialize)]
struct ImportAllForm {
    csrf: String,
    /// Incoming subfolder ("" = everything).
    #[serde(default)]
    folder: String,
}

/// Imports one file (a batch of one). Returns at once; the file is
/// processed in the background (proxies time out long requests).
async fn import_file(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(release_id): Path<i64>,
    Form(f): Form<ImportForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let (project, release) = load_release(&st, &admin, release_id).await?;
    let file = f.path.clone();
    let selection = importer::Selection::File(f.path);
    match importer::queue(&st, release_id, Some(admin.id), "web", selection).await {
        Err(msg) => render_files(&st, &admin, release_id, None, Some(msg)).await,
        Ok(batch) if batch.is_empty() => {
            let msg = batch
                .refused
                .first()
                .map(|(path, why)| format!("Cannot import {path}: {why}"))
                .unwrap_or_else(|| "Nothing to import.".into());
            render_files(&st, &admin, release_id, None, Some(msg)).await
        }
        Ok(batch) => {
            let target = format!("{}/{}", project.slug, release.version);
            let detail = format!("{}: {file}", batch.summary());
            note(&st, &admin, "import-files", &target, Some(&detail)).await;
            tokio::spawn(importer::run(st.clone(), batch, |_| {}));
            Ok(files_redirect(&admin, release_id, "import-started"))
        }
    }
}

/// "Import all": every settled file of the incoming folder or of one
/// subfolder, as one batch; shows the batch's progress page.
async fn import_all(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(release_id): Path<i64>,
    Form(f): Form<ImportAllForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let (project, release) = load_release(&st, &admin, release_id).await?;
    let selection = importer::Selection::Folder(f.folder);
    match importer::queue(&st, release_id, Some(admin.id), "web", selection).await {
        Err(msg) => render_files(&st, &admin, release_id, None, Some(msg)).await,
        Ok(batch) => {
            let id = batch.batch_id;
            let target = format!("{}/{}", project.slug, release.version);
            note(&st, &admin, "import-files", &target, Some(&batch.summary())).await;
            tokio::spawn(importer::run(st.clone(), batch, |_| {}));
            Ok(Redirect::to(&format!("/admin/imports/{id}")).into_response())
        }
    }
}

struct ItemView {
    path: String,
    size: String,
    status: String,
    message: String,
}

#[derive(Template)]
#[template(path = "admin/import.html")]
struct ImportTemplate {
    l: Layout,
    project: Project,
    release: Release,
    batch: BatchView,
    items: Vec<ItemView>,
}

/// A batch's progress, per-file results and failures.
async fn import_page(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let batch = queries::get_batch(&st.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let (project, release) = load_release(&st, &admin, batch.release_id).await?;
    let items = queries::batch_items(&st.db, id)
        .await?
        .into_iter()
        .map(|i| ItemView {
            path: i.path,
            size: human_size(i.size_bytes as u64),
            status: i.status,
            message: i.message.unwrap_or_default(),
        })
        .collect();
    let batch = BatchView::from(batch);
    let mut l = st.layout(format!("Import #{id}"), Some(&admin));
    if batch.running {
        l.refresh = Some(5);
    }
    render(&ImportTemplate {
        l,
        project,
        release,
        batch,
        items,
    })
}

// ---- files: recompute hashes ---------------------------------------------------

#[derive(Deserialize)]
struct CsrfOnlyForm {
    csrf: String,
}

/// Re-reads a stored file in the background and recomputes both hashes
/// (also backfills SHA-512 on rows from before it existed).
async fn file_rehash(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<CsrfOnlyForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let file = queries::get_file(&st.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    if !queries::start_rehash(&st.db, id).await? {
        let msg = "Only ready or failed files can have their hashes recomputed.".to_string();
        return render_files(&st, &admin, file.release_id, None, Some(msg)).await;
    }
    let release_id = file.release_id;
    let target = file_target(&st, &admin, &file).await?;
    note(&st, &admin, "rehash-file", &target, None).await;
    tokio::spawn(run_rehash(st, file));
    Ok(files_redirect(&admin, release_id, "rehash-started"))
}

async fn run_rehash(st: AppState, f: FileRow) {
    let _slot = st.job_slots.clone().acquire_owned().await;
    let result: Result<Digests, String> = async {
        let backend = st.storage.get(&f.storage_backend).map_err(|e| e.to_string())?;
        let size = backend
            .size(&f.storage_key)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the stored file is missing")?;
        if size != f.size_bytes as u64 {
            return Err(format!(
                "size mismatch: the database records {} bytes but storage holds {size} bytes",
                f.size_bytes
            ));
        }
        let reader = backend
            .open(&f.storage_key, 0, size)
            .await
            .map_err(|e| e.to_string())?;
        let d = hash_reader(reader)
            .await
            .map_err(|e| format!("reading the stored file failed: {e}"))?;
        if d.size != size {
            return Err(format!(
                "size mismatch: read {} bytes, expected {size}",
                d.size
            ));
        }
        // A different SHA-256 for the same bytes count means the stored copy
        // changed; publishing a fresh checksum would hide corruption.
        if !f.sha256.is_empty() && f.sha256 != d.sha256 {
            return Err(
                "SHA-256 no longer matches the recorded value; the stored file may be corrupted (re-import it)"
                    .into(),
            );
        }
        Ok(d)
    }
    .await;

    match result {
        Ok(d) => match queries::finish_rehash(&st.db, f.id, &d.sha256, &d.sha512).await {
            Ok(_) => tracing::info!(file_id = f.id, "hash recompute finished"),
            Err(e) => {
                tracing::error!(file_id = f.id, error = %e, "could not save recomputed hashes")
            }
        },
        Err(mut msg) => {
            tracing::warn!(file_id = f.id, error = %msg, "hash recompute failed");
            // The sync keeps the copy of a damaged file: say where it is.
            if let Some(url) = crate::r2::copy_url(&st, f.id).await {
                let hint = format!(
                    ". A copy uploaded earlier is still on R2 ({url}): download it, \
                     compare its SHA-256 with the recorded one, then re-import it"
                );
                // Never store half a URL.
                if msg.len() + hint.len() <= queries::MAX_FILE_ERROR {
                    msg.push_str(&hint);
                }
            }
            if let Err(e) = queries::mark_failed(&st.db, f.id, &msg).await {
                tracing::error!(file_id = f.id, error = %e, "could not mark recompute failed");
            }
        }
    }
}

// ---- files: small web uploads ------------------------------------------------

/// A member's effective limits and current usage.
pub struct MemberCaps {
    /// Largest single file: the member's override or the site default,
    /// never above MAX_UPLOAD_BYTES.
    pub file_limit: u64,
    pub quota: u64,
    pub used: u64,
}

impl MemberCaps {
    pub async fn load(st: &AppState, user_id: i64) -> Result<Self, AppError> {
        let (limit, quota) = queries::user_limits(&st.db, user_id).await?;
        let site = st.site();
        let as_u64 = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok());
        Ok(MemberCaps {
            file_limit: as_u64(limit)
                .unwrap_or(site.member_upload_limit)
                .min(st.config.max_upload_bytes),
            quota: as_u64(quota).unwrap_or(site.member_storage_quota),
            used: u64::try_from(queries::used_bytes(&st.db, user_id).await?).unwrap_or(0),
        })
    }
}

/// Stream error raised when a member's upload passes their limit; carries
/// the message for the 413 page.
#[derive(Debug)]
struct OverLimit(String);

impl std::fmt::Display for OverLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OverLimit {}

/// Turns a stream error into the right response, recognizing the body-size
/// limit (413) inside wrapped multipart errors and member limits.
fn upload_error(e: std::io::Error, too_large: impl Fn() -> AppError) -> AppError {
    if let Some(over) = e.get_ref().and_then(|r| r.downcast_ref::<OverLimit>()) {
        return AppError::PayloadTooLarge(over.0.clone());
    }
    if let Some(me) = e
        .get_ref()
        .and_then(|r| r.downcast_ref::<axum::extract::multipart::MultipartError>())
    {
        if me.status() == StatusCode::PAYLOAD_TOO_LARGE {
            return too_large();
        }
        return AppError::BadRequest(format!("Upload failed: {}", me.body_text()));
    }
    AppError::internal(e)
}

/// The most a member may still upload as one file, and the message when a
/// file goes over it.
fn member_allowance(caps: &MemberCaps) -> (u64, String) {
    let left = caps.quota.saturating_sub(caps.used);
    if caps.file_limit <= left {
        (
            caps.file_limit,
            format!(
                "That file is larger than your upload limit of {}. You can request a higher limit on the Limits page.",
                human_size(caps.file_limit)
            ),
        )
    } else {
        (
            left,
            format!(
                "That file does not fit in your storage quota ({} of {} used). Delete files or request a larger quota on the Limits page.",
                human_size(caps.used),
                human_size(caps.quota)
            ),
        )
    }
}

/// Counts bytes against `limit` (None = no member limit).
fn over_limit(seen: &mut u64, len: usize, limit: &Option<(u64, String)>) -> std::io::Result<()> {
    *seen += len as u64;
    match limit {
        Some((max, msg)) if *seen > *max => Err(std::io::Error::other(OverLimit(msg.clone()))),
        _ => Ok(()),
    }
}

/// Streams multipart file fields to storage, hashing (SHA-256 + SHA-512) on
/// the way. The CSRF field must come before the file fields (it does in our
/// form), so nothing is written for a forged request. If metadata stripping
/// applies, the upload is spooled to a temp file first and goes through the
/// same strip -> hash -> store pipeline as imports.
///
/// Members are held to their upload limit and storage quota while the bytes
/// arrive (an oversized file is dropped, never stored), and with review on,
/// a release they upload to goes back to "awaiting review".
async fn upload_files(
    actor: Actor,
    State(st): State<AppState>,
    Path(release_id): Path<i64>,
    headers: axum::http::HeaderMap,
    mut mp: Multipart,
) -> Result<Response, AppError> {
    if !st.config.allow_web_upload {
        return Err(AppError::NotFound);
    }
    let (project, release) = load_release(&st, &actor, release_id).await?;
    let incoming = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if let Err(msg) = crate::limits::check_free_space(
        &st.config.storage_path,
        incoming,
        st.config.security.storage_min_free_bytes,
    ) {
        return Err(AppError::ServiceUnavailable(msg));
    }
    let mut caps = if actor.is_admin {
        None
    } else {
        let caps = MemberCaps::load(&st, actor.id).await?;
        if caps.used >= caps.quota {
            return Err(AppError::PayloadTooLarge(format!(
                "Your storage quota ({}) is full. Delete files or request a larger quota on the Limits page.",
                human_size(caps.quota)
            )));
        }
        Some(caps)
    };
    let too_large = || {
        AppError::PayloadTooLarge(format!(
            "Uploads through the browser are limited to {}. Copy larger files into the incoming folder and import them instead.",
            human_size(st.config.max_upload_bytes)
        ))
    };
    let multipart_err = |e: axum::extract::multipart::MultipartError| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_large()
        } else {
            AppError::BadRequest(format!("Upload failed: {}", e.body_text()))
        }
    };

    let mut csrf_ok = false;
    let mut uploaded = 0;
    while let Some(mut field) = mp.next_field().await.map_err(multipart_err)? {
        match field.name() {
            Some("csrf") => {
                let token = field.text().await.map_err(multipart_err)?;
                actor.verify_csrf(&token)?;
                csrf_ok = true;
            }
            Some("file") => {
                if !csrf_ok {
                    return Err(AppError::Forbidden("Missing CSRF token.".into()));
                }
                let Some(raw_name) = field
                    .file_name()
                    .map(str::to_string)
                    .filter(|n| !n.is_empty())
                else {
                    continue; // no file chosen
                };
                let filename = sanitize_filename(&raw_name);
                // Uploads land at the top of the release; never overwrite.
                if let Err(e) = release_path(&filename, 1) {
                    return Err(AppError::BadRequest(format!(
                        "Cannot upload {filename}: {e}."
                    )));
                }
                if queries::file_at_path(&st.db, release_id, &filename)
                    .await?
                    .is_some()
                {
                    return Err(AppError::BadRequest(format!(
                        "{filename} already exists in this release. Files are never overwritten: \
                         delete it first to replace it."
                    )));
                }
                let mime = field.content_type().map(str::to_string);
                let backend = st.storage.active();
                let key = new_key();
                let limit = caps.as_ref().map(member_allowance);
                let mut seen = 0u64;

                let strip = st.config.strip_metadata
                    && st.strippers.find(&filename, mime.as_deref()).is_some();
                let digests = if strip {
                    let work_dir = std::env::temp_dir();
                    let spooled = work_dir.join(format!(".upload-{}", new_key()));
                    let spool = async {
                        let mut out = tokio::fs::File::create(&spooled).await?;
                        while let Some(chunk) =
                            field.chunk().await.map_err(std::io::Error::other)?
                        {
                            over_limit(&mut seen, chunk.len(), &limit)?;
                            out.write_all(&chunk).await?;
                        }
                        out.flush().await
                    }
                    .await;
                    let result = match spool {
                        Ok(()) => strip_hash_store(
                            &st,
                            &backend,
                            &key,
                            &spooled,
                            None,
                            &filename,
                            mime.as_deref(),
                            &work_dir,
                        )
                        .await
                        .map_err(AppError::BadRequest),
                        Err(e) => Err(upload_error(e, too_large)),
                    };
                    let _ = tokio::fs::remove_file(&spooled).await;
                    result?
                } else {
                    let mut hasher = MultiHasher::new();
                    let stream = field.map_err(std::io::Error::other).and_then(|chunk| {
                        let checked = over_limit(&mut seen, chunk.len(), &limit).map(|()| {
                            hasher.update(&chunk);
                            chunk
                        });
                        std::future::ready(checked)
                    });
                    match backend.put(&key, Box::pin(stream)).await {
                        Ok(_) => {}
                        Err(crate::storage::StorageError::Io(e)) => {
                            return Err(upload_error(e, too_large));
                        }
                        Err(e) => return Err(e.into()),
                    }
                    hasher.finish()
                };

                // Per file, not once at the end: a later file may fail the
                // request, and an admin may approve the release meanwhile.
                let inserted = queries::insert_file_for_review(
                    &st.db,
                    &NewFile {
                        release_id,
                        filename: &filename,
                        path: &filename,
                        size_bytes: digests.size as i64,
                        sha256: &digests.sha256,
                        sha512: Some(&digests.sha512),
                        storage_backend: backend.name(),
                        storage_key: &key,
                        status: status::READY,
                    },
                    member_review(&st, &actor),
                )
                .await;
                if let Err(e) = inserted {
                    let _ = backend.delete(&key).await;
                    if is_unique_violation(&e) {
                        return Err(AppError::BadRequest(format!(
                            "{filename} already exists in this release. Files are never overwritten."
                        )));
                    }
                    return Err(e.into());
                }
                if let Some(c) = caps.as_mut() {
                    c.used += digests.size;
                }
                let target = format!("{}/{}/{filename}", project.slug, release.version);
                let detail = format!("{}, SHA-256 {}", human_size(digests.size), digests.sha256);
                note(&st, &actor, "upload-file", &target, Some(&detail)).await;
                uploaded += 1;
            }
            _ => {} // unknown fields are ignored (and drained by next_field)
        }
    }
    if !csrf_ok {
        return Err(AppError::Forbidden("Missing CSRF token.".into()));
    }
    if uploaded == 0 {
        return render_files(
            &st,
            &actor,
            release_id,
            None,
            Some("Choose a file to upload.".into()),
        )
        .await;
    }
    Ok(files_redirect(&actor, release_id, "uploaded"))
}

// ---- mirrors --------------------------------------------------------------------
// Admin-curated: admin-added mirrors are approved immediately; anything
// discovered/federated (future) starts 'pending'. Public pages show approved
// mirrors only when EXTERNAL_MIRRORS_ENABLED is on.

struct MirrorView {
    id: i64,
    url: String,
    label: String,
    kind: String,
    status: String,
    source: String,
    last_checked: String,
    last_error: String,
    verifying: bool,
}

/// A URL built by a quick-add helper, shown for confirmation.
struct QuickPreview {
    url: String,
    label: String,
    kind: &'static str,
    note: &'static str,
}

#[derive(Default)]
struct MirrorFields {
    url: String,
    label: String,
    kind: String,
}

#[derive(Template)]
#[template(path = "admin/mirrors.html")]
struct MirrorsTemplate {
    l: Layout,
    project: Project,
    release: Release,
    file: FileRow,
    mirrors: Vec<MirrorView>,
    sharing_enabled: bool,
    previews: Vec<QuickPreview>,
    form: MirrorFields,
    flash: Option<&'static str>,
    error: Option<String>,
}

fn mirror_flash(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "added" => "Mirror added (approved).",
        "updated" => "Mirror updated.",
        "deleted" => "Mirror deleted.",
        "verify-started" => {
            "Verifying: downloading the mirror and comparing its SHA-256. This page refreshes until it finishes."
        }
        _ => return None,
    })
}

async fn render_mirrors(
    st: &AppState,
    admin: &Actor,
    file_id: i64,
    flash: Option<&'static str>,
    error: Option<String>,
    previews: Vec<QuickPreview>,
    form: MirrorFields,
) -> Result<Response, AppError> {
    let file = queries::get_file(&st.db, file_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let (project, release) = load_release(st, admin, file.release_id).await?;
    let verifying = st.verifying.lock().unwrap().clone();
    let mirrors: Vec<MirrorView> = queries::mirrors_for_file(&st.db, file_id)
        .await?
        .into_iter()
        .map(|m| MirrorView {
            verifying: verifying.contains(&m.id),
            id: m.id,
            url: m.url,
            label: m.label,
            kind: m.kind,
            status: m.status,
            source: m.source,
            last_checked: m
                .last_checked_at
                .map(|t| t.minute_text())
                .unwrap_or_default(),
            last_error: m.last_error.unwrap_or_default(),
        })
        .collect();
    let mut l = st.layout(format!("Mirrors of {}", file.filename), Some(admin));
    if mirrors.iter().any(|m| m.verifying) {
        l.refresh = Some(5);
    }
    let code = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let page = render(&MirrorsTemplate {
        l,
        project,
        release,
        file,
        mirrors,
        sharing_enabled: st.site().external_mirrors_enabled,
        previews,
        form,
        flash,
        error,
    })?;
    Ok((code, page).into_response())
}

fn mirrors_redirect(file_id: i64, msg: &str) -> Response {
    Redirect::to(&format!("/admin/files/{file_id}/mirrors?msg={msg}")).into_response()
}

async fn mirrors_page(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(file_id): Path<i64>,
    Query(q): Query<FlashQuery>,
) -> Result<Response, AppError> {
    let flash = mirror_flash(q.msg.as_deref());
    render_mirrors(
        &st,
        &admin,
        file_id,
        flash,
        None,
        Vec::new(),
        MirrorFields::default(),
    )
    .await
}

#[derive(Deserialize)]
struct AddMirrorForm {
    csrf: String,
    url: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    kind: String,
}

/// Validates and stores an admin-added mirror (approved immediately).
async fn add_admin_mirror(
    st: &AppState,
    admin: &Actor,
    file: &FileRow,
    kind: &str,
    url: &str,
    label: &str,
) -> Result<Result<(), String>, AppError> {
    let Some(kind) = MirrorKind::parse(kind) else {
        return Ok(Err("Choose a mirror kind.".into()));
    };
    let url = match validate_mirror(kind, url) {
        Ok(u) => u,
        Err(e) => return Ok(Err(e)),
    };
    let label = match clean_label(label, &url) {
        Ok(l) => l,
        Err(e) => return Ok(Err(e)),
    };
    queries::insert_mirror(
        &st.db,
        &NewMirror {
            file_id: file.id,
            url: &url,
            label: &label,
            kind: kind.as_str(),
            status: mirror_status::APPROVED,
            source: "admin",
        },
    )
    .await?;
    let target = file_target(st, admin, file).await?;
    note(st, admin, "mirror-add", &target, Some(&url)).await;
    Ok(Ok(()))
}

async fn mirror_add(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(file_id): Path<i64>,
    Form(f): Form<AddMirrorForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let file = queries::get_file(&st.db, file_id)
        .await?
        .ok_or(AppError::NotFound)?;
    match add_admin_mirror(&st, &admin, &file, &f.kind, &f.url, &f.label).await? {
        Ok(()) => Ok(mirrors_redirect(file_id, "added")),
        Err(e) => {
            let form = MirrorFields {
                url: f.url,
                label: f.label,
                kind: f.kind,
            };
            render_mirrors(&st, &admin, file_id, None, Some(e), Vec::new(), form).await
        }
    }
}

#[derive(Deserialize)]
struct QuickAddForm {
    csrf: String,
    /// "archive" or "github".
    source: String,
    #[serde(default)]
    identifier: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    asset: String,
}

/// Builds mirror URLs from an Archive.org identifier or a GitHub release
/// (string templating only, no network) and shows them for confirmation.
async fn mirror_quick_add(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(file_id): Path<i64>,
    Form(f): Form<QuickAddForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let file = queries::get_file(&st.db, file_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let pick = |s: &str| {
        if s.trim().is_empty() {
            file.filename.clone()
        } else {
            s.trim().to_string()
        }
    };
    let built = match f.source.as_str() {
        "archive" => archive_org_urls(&f.identifier, &pick(&f.filename)).map(|(http, torrent)| {
            vec![
                QuickPreview {
                    url: http,
                    label: "Archive.org".into(),
                    kind: "http",
                    note: "Direct download of this file from the Archive.org item.",
                },
                QuickPreview {
                    url: torrent,
                    label: "Archive.org".into(),
                    kind: "torrent",
                    note: "The torrent Archive.org generates for the whole item (it may contain other files too).",
                },
            ]
        }),
        "github" => github_release_url(&f.owner, &f.repo, &f.tag, &pick(&f.asset)).map(|url| {
            vec![QuickPreview {
                url,
                label: "GitHub".into(),
                kind: "http",
                note: "GitHub release asset download (GitHub does not generate torrents).",
            }]
        }),
        _ => Err("Unknown quick-add source.".into()),
    };
    match built {
        Ok(previews) => {
            render_mirrors(
                &st,
                &admin,
                file_id,
                None,
                None,
                previews,
                MirrorFields::default(),
            )
            .await
        }
        Err(e) => {
            render_mirrors(
                &st,
                &admin,
                file_id,
                None,
                Some(e),
                Vec::new(),
                MirrorFields::default(),
            )
            .await
        }
    }
}

/// Approve / reject / delete / verify a mirror.
async fn mirror_action(
    admin: AdminUser,
    State(st): State<AppState>,
    Path((id, action)): Path<(i64, String)>,
    Form(f): Form<CsrfOnlyForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let m = queries::get_mirror(&st.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let msg = match action.as_str() {
        "approve" => {
            queries::set_mirror_status(&st.db, id, mirror_status::APPROVED).await?;
            "updated"
        }
        "reject" => {
            queries::set_mirror_status(&st.db, id, mirror_status::REJECTED).await?;
            "updated"
        }
        "delete" => {
            queries::delete_mirror(&st.db, id).await?;
            "deleted"
        }
        "verify" => return start_verify(&st, &admin, m).await,
        _ => return Err(AppError::NotFound),
    };
    note_mirror(&st, &admin, &action, &m).await?;
    Ok(mirrors_redirect(m.file_id, msg))
}

async fn note_mirror(
    st: &AppState,
    admin: &Actor,
    action: &str,
    m: &Mirror,
) -> Result<(), AppError> {
    let file = queries::get_file(&st.db, m.file_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let target = file_target(st, admin, &file).await?;
    note(
        st,
        admin,
        &format!("mirror-{action}"),
        &target,
        Some(&m.url),
    )
    .await;
    Ok(())
}

/// Starts an explicit, admin-triggered Verify of an http mirror.
async fn start_verify(st: &AppState, admin: &Actor, m: Mirror) -> Result<Response, AppError> {
    let err = |msg: &str| {
        render_mirrors(
            st,
            admin,
            m.file_id,
            None,
            Some(msg.to_string()),
            Vec::new(),
            MirrorFields::default(),
        )
    };
    if m.kind != "http" {
        return err("Only http mirrors can be verified; torrent links stay unverified.").await;
    }
    let file = queries::get_file(&st.db, m.file_id)
        .await?
        .ok_or(AppError::NotFound)?;
    if file.status != status::READY || file.sha256.is_empty() {
        return err("The file must be ready (with a SHA-256) before its mirrors can be verified.")
            .await;
    }
    if !st.verifying.lock().unwrap().insert(m.id) {
        return err("A verification of this mirror is already running.").await;
    }
    if let Err(e) = note_mirror(st, admin, "verify", &m).await {
        st.verifying.lock().unwrap().remove(&m.id);
        return Err(e);
    }
    let (state, file_id) = (st.clone(), m.file_id);
    tokio::spawn(async move {
        let result = mirrors::verify_http_mirror(
            &m.url,
            file.size_bytes as u64,
            &file.sha256,
            state.config.security.verify_proxy_url.as_deref(),
        )
        .await;
        let db_result = match &result {
            Ok(()) => {
                tracing::info!(mirror_id = m.id, "mirror verified");
                queries::mirror_verified(&state.db, m.id).await
            }
            Err(e) => {
                tracing::warn!(mirror_id = m.id, error = %e, "mirror verification failed");
                queries::mirror_verify_failed(&state.db, m.id, &e.to_string()).await
            }
        };
        if let Err(e) = db_result {
            tracing::error!(mirror_id = m.id, error = %e, "could not record verification result");
        }
        state.verifying.lock().unwrap().remove(&m.id);
    });
    Ok(mirrors_redirect(file_id, "verify-started"))
}

#[derive(Deserialize)]
struct LegacyMirrorForm {
    csrf: String,
    #[serde(default)]
    mirror_url: String,
}

/// Old single-mirror form (POST /admin/files/{id}/mirror), kept as an alias:
/// a non-blank URL is added as an approved http mirror.
async fn file_set_mirror(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<LegacyMirrorForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let file = queries::get_file(&st.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    if f.mirror_url.trim().is_empty() {
        return Ok(mirrors_redirect(id, "updated"));
    }
    match add_admin_mirror(&st, &admin, &file, "http", &f.mirror_url, "").await? {
        Ok(()) => Ok(mirrors_redirect(id, "added")),
        Err(e) => {
            render_mirrors(
                &st,
                &admin,
                id,
                None,
                Some(e),
                Vec::new(),
                MirrorFields::default(),
            )
            .await
        }
    }
}

// ---- release signature (SHA256SUMS.asc) -------------------------------------------

#[derive(Deserialize)]
struct SignatureForm {
    csrf: String,
    #[serde(default)]
    signature: String,
}

/// Stores the admin's detached signature of this release's current
/// SHA256SUMS (made on their own machine), or clears it when blank.
async fn release_signature(
    admin: AdminUser,
    State(st): State<AppState>,
    Path(release_id): Path<i64>,
    Form(f): Form<SignatureForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let (project, release) = load_release(&st, &admin, release_id).await?;
    let target = format!("{}/{}", project.slug, release.version);
    if f.signature.trim().is_empty() {
        queries::set_release_signature(&st.db, release_id, None).await?;
        note(&st, &admin, "signature-remove", &target, None).await;
        return Ok(files_redirect(&admin, release_id, "signature-removed"));
    }
    let sig = match crate::checksums::validate_armored(&f.signature, "PGP SIGNATURE", 16 * 1024) {
        Ok(s) => s,
        Err(e) => {
            return render_files(
                &st,
                &admin,
                release_id,
                None,
                Some(format!("Signature: {e}")),
            )
            .await;
        }
    };
    let files = queries::files_for_release(&st.db, release_id).await?;
    let sums = crate::checksums::build_sums(&files, crate::checksums::Algo::Sha256);
    if sums.is_empty() {
        return render_files(
            &st,
            &admin,
            release_id,
            None,
            Some("This release has no ready files to sign.".into()),
        )
        .await;
    }
    let digest = crate::util::sha256_hex(sums.as_bytes());
    queries::set_release_signature(&st.db, release_id, Some((&sig, &digest))).await?;
    note(&st, &admin, "signature-save", &target, None).await;
    Ok(files_redirect(&admin, release_id, "signature-saved"))
}

// ---- files: delete ---------------------------------------------------------------

async fn file_delete(
    actor: Actor,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<DeleteForm>,
) -> Result<Response, AppError> {
    actor.verify_csrf(&f.csrf)?;
    let file = load_file(&st, &actor, id).await?;
    let (project, release) = load_release(&st, &actor, file.release_id).await?;
    let published = file.status == status::READY
        && project.review_status == review::APPROVED
        && release.review_status == review::APPROVED;
    if let Err(e) = require_confirm(&f, published, &file.path) {
        let AppError::BadRequest(msg) = e else {
            return Err(e);
        };
        return render_files(&st, &actor, file.release_id, None, Some(msg)).await;
    }
    if file.status == status::IMPORTING {
        return render_files(
            &st,
            &actor,
            file.release_id,
            None,
            Some("Wait for the import to finish (or fail) before deleting.".into()),
        )
        .await;
    }
    queries::delete_file(&st.db, id).await?;
    let target = format!("{}/{}/{}", project.slug, release.version, file.path);
    let detail = format!(
        "{}, SHA-256 {}{}",
        human_size(file.size_bytes as u64),
        file.sha256,
        if published { ", was published" } else { "" }
    );
    audit(&st, &actor, "delete-file", &target, Some(&detail)).await;
    delete_objects(&st, vec![(file.storage_backend, file.storage_key)]).await;
    Ok(files_redirect(&actor, file.release_id, "deleted"))
}

// ---- audit log ---------------------------------------------------------------

#[derive(Template)]
#[template(path = "admin/log.html")]
struct AuditTemplate {
    l: Layout,
    entries: Vec<crate::db::models::AuditEntry>,
    actions: Vec<String>,
    /// The filter in use.
    user: String,
    action: String,
    failed: bool,
    /// Link to the next page, if there is one.
    older: Option<String>,
    retention_days: u32,
}

#[derive(Deserialize)]
struct AuditQuery {
    #[serde(default)]
    user: String,
    #[serde(default)]
    action: String,
    failed: Option<String>,
    /// Only entries before this one (paging).
    before: Option<i64>,
}

const AUDIT_PAGE: usize = 200;

/// The audit log ([`crate::audit`]), newest first.
async fn audit_page(
    admin: AdminUser,
    State(st): State<AppState>,
    Query(q): Query<AuditQuery>,
) -> Result<Response, AppError> {
    let (user, action, failed) = (q.user.trim(), q.action.trim(), q.failed.is_some());
    let before = q.before.unwrap_or(i64::MAX);
    // One more than shown tells whether there is another page.
    let limit = AUDIT_PAGE as i64 + 1;
    let mut entries = queries::audit_entries(&st.db, user, action, failed, before, limit).await?;
    let more = entries.len() > AUDIT_PAGE;
    entries.truncate(AUDIT_PAGE);
    let older = entries.last().filter(|_| more).map(|e| {
        let mut p = url::form_urlencoded::Serializer::new(String::new());
        p.append_pair("before", &e.id.to_string());
        for (k, v) in [("user", user), ("action", action)] {
            if !v.is_empty() {
                p.append_pair(k, v);
            }
        }
        if failed {
            p.append_pair("failed", "1");
        }
        format!("/admin/log?{}", p.finish())
    });
    render(&AuditTemplate {
        l: st.layout("Log", Some(&admin)),
        entries,
        actions: queries::audit_actions(&st.db).await?,
        user: user.to_string(),
        action: action.to_string(),
        failed,
        older,
        retention_days: st.config.security.audit_retention_days,
    })
}

// ---- settings --------------------------------------------------------------

#[derive(Deserialize)]
struct SettingsForm {
    csrf: String,
    site_name: String,
    #[serde(default)]
    site_tagline: String,
    #[serde(default)]
    footer_text: String,
    #[serde(default)]
    download_base_url: String,
    // Checkboxes: present when ticked.
    external_mirrors_enabled: Option<String>,
    torrent_dht_enabled: Option<String>,
    mirror_discovery_enabled: Option<String>,
    federation_enabled: Option<String>,
    #[serde(default)]
    gpg_public_key: String,
    registration_open: Option<String>,
    #[serde(default)]
    contact_email: String,
    review_member_uploads: Option<String>,
    #[serde(default)]
    member_upload_limit: String,
    #[serde(default)]
    member_storage_quota: String,
    /// Missing while 2FA is unavailable (the field is disabled then).
    require_2fa: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/settings.html")]
struct SettingsTemplate {
    l: Layout,
    form: SiteSettings,
    /// The member size fields as typed / as "100M" style text.
    member_upload_limit: String,
    member_storage_quota: String,
    max_upload: String,
    error: Option<String>,
    saved: bool,
}

/// A byte count as short input text that [`parse_size`] reads back: "100M",
/// "2G", or plain bytes.
pub fn size_input(bytes: u64) -> String {
    for (unit, shift) in [("T", 40), ("G", 30), ("M", 20), ("K", 10)] {
        if bytes > 0 && bytes.is_multiple_of(1u64 << shift) {
            return format!("{}{unit}", bytes >> shift);
        }
    }
    bytes.to_string()
}

fn settings_template(
    st: &AppState,
    admin: &Actor,
    form: SiteSettings,
    sizes: Option<(String, String)>,
    error: Option<String>,
    saved: bool,
) -> SettingsTemplate {
    let (member_upload_limit, member_storage_quota) = sizes.unwrap_or_else(|| {
        (
            size_input(form.member_upload_limit),
            size_input(form.member_storage_quota),
        )
    });
    SettingsTemplate {
        l: st.layout("Settings", Some(admin)),
        form,
        member_upload_limit,
        member_storage_quota,
        max_upload: human_size(st.config.max_upload_bytes),
        error,
        saved,
    }
}

async fn settings_page(admin: AdminUser, State(st): State<AppState>) -> Result<Response, AppError> {
    render(&settings_template(
        &st,
        &admin,
        st.site(),
        None,
        None,
        false,
    ))
}

/// Accepts a plain e-mail address (shown as text, never as a link target
/// other than mailto:) or nothing.
fn valid_contact_email(e: &str) -> bool {
    e.is_empty()
        || (e.len() <= 254
            && e.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && domain.contains('.') && !domain.starts_with('.')
            })
            && e.chars()
                .all(|c| c.is_ascii_alphanumeric() || "@.!#$%&'*+/=?^_`{|}~-".contains(c)))
}

async fn settings_save(
    admin: AdminUser,
    State(st): State<AppState>,
    Form(f): Form<SettingsForm>,
) -> Result<Response, AppError> {
    admin.verify_csrf(&f.csrf)?;
    let mut new = SiteSettings {
        name: f.site_name.trim().to_string(),
        tagline: f.site_tagline.trim().to_string(),
        footer: f.footer_text.trim().to_string(),
        download_base_url: f.download_base_url.trim().to_string(),
        external_mirrors_enabled: f.external_mirrors_enabled.is_some(),
        torrent_dht_enabled: f.torrent_dht_enabled.is_some(),
        mirror_discovery_enabled: f.mirror_discovery_enabled.is_some(),
        federation_enabled: f.federation_enabled.is_some(),
        update_check_hourly: st.site().update_check_hourly,
        gpg_public_key: f.gpg_public_key.trim().to_string(),
        registration_open: f.registration_open.is_some(),
        contact_email: f.contact_email.trim().to_string(),
        review_member_uploads: f.review_member_uploads.is_some(),
        member_upload_limit: 0,
        member_storage_quota: 0,
        // Missing or unavailable keeps the current value.
        require_2fa: st.site().require_2fa,
    };
    let sizes = (
        f.member_upload_limit.trim().to_string(),
        f.member_storage_quota.trim().to_string(),
    );
    let before = new.require_2fa;
    let mut twofa_error = None;
    if let Some(v) = f.require_2fa.as_deref()
        && st.config.security.totp_enabled
    {
        match Require2fa::parse(v) {
            Some(r) => new.require_2fa = r,
            None => twofa_error = Some("Choose who must use two-factor authentication.".into()),
        }
        // Nobody locks themselves out with one click.
        if new.require_2fa != before
            && new.require_2fa.applies_to(true)
            && !queries::has_2fa(&st.db, admin.id).await?
        {
            twofa_error = Some(
                "Set up two-factor authentication for your own account first (2FA in the menu)."
                    .to_string(),
            );
        }
    }
    let error = if new.name.is_empty() || new.name.chars().count() > 100 {
        Some("Site name is required (at most 100 characters).".to_string())
    } else if new.tagline.chars().count() > 200 {
        Some("Tagline must be at most 200 characters.".to_string())
    } else if new.footer.chars().count() > 500 {
        Some("Footer text must be at most 500 characters.".to_string())
    } else {
        match validate_base_url(&new.download_base_url) {
            Ok(url) => {
                new.download_base_url = url;
                None
            }
            Err(e) => Some(format!("Download base URL {e}.")),
        }
    };
    let error = error.or_else(|| {
        if !valid_contact_email(&new.contact_email) {
            return Some("Contact e-mail must be a plain address like admin@example.com.".into());
        }
        // Blank keeps the current value.
        let current = st.site();
        let size = |v: &str, cur: u64| {
            if v.is_empty() {
                Some(cur)
            } else {
                parse_size(v)
            }
        };
        match (
            size(&sizes.0, current.member_upload_limit),
            size(&sizes.1, current.member_storage_quota),
        ) {
            (Some(limit), Some(quota)) if limit > 0 && quota > 0 => {
                new.member_upload_limit = limit;
                new.member_storage_quota = quota;
                None
            }
            _ => {
                Some("Member upload limit and storage quota must be sizes like 100M or 2G.".into())
            }
        }
    });
    let error = error.or_else(|| {
        if new.gpg_public_key.is_empty() {
            return None;
        }
        match crate::checksums::validate_armored(
            &new.gpg_public_key,
            "PGP PUBLIC KEY BLOCK",
            32 * 1024,
        ) {
            Ok(k) => {
                new.gpg_public_key = k;
                None
            }
            Err(e) => Some(format!("Public key: {e}")),
        }
    });
    let error = error.or(twofa_error);
    if let Some(error) = error {
        let page = render(&settings_template(
            &st,
            &admin,
            new,
            Some(sizes),
            Some(error),
            false,
        ))?;
        return Ok((StatusCode::BAD_REQUEST, page).into_response());
    }
    settings::save(&st.db, &st.config, &new).await?;
    if new.require_2fa != before {
        let detail = format!("was {}", before.as_str());
        audit(
            &st,
            &admin,
            "require-2fa",
            new.require_2fa.as_str(),
            Some(&detail),
        )
        .await;
    }
    let old = st.site();
    let changes = Changes::default()
        .value("site name", &old.name, &new.name)
        .value("tagline", &old.tagline, &new.tagline)
        .text("footer", &old.footer, &new.footer)
        .value(
            "download base URL",
            &old.download_base_url,
            &new.download_base_url,
        )
        .flag(
            "mirrors",
            old.external_mirrors_enabled,
            new.external_mirrors_enabled,
        )
        .flag(
            "public torrents",
            old.torrent_dht_enabled,
            new.torrent_dht_enabled,
        )
        .flag(
            "mirror discovery",
            old.mirror_discovery_enabled,
            new.mirror_discovery_enabled,
        )
        .flag("federation", old.federation_enabled, new.federation_enabled)
        .text("public key", &old.gpg_public_key, &new.gpg_public_key)
        .flag(
            "account requests",
            old.registration_open,
            new.registration_open,
        )
        .text("contact e-mail", &old.contact_email, &new.contact_email)
        .flag(
            "review member uploads",
            old.review_member_uploads,
            new.review_member_uploads,
        )
        .value(
            "member upload limit",
            &human_size(old.member_upload_limit),
            &human_size(new.member_upload_limit),
        )
        .value(
            "member quota",
            &human_size(old.member_storage_quota),
            &human_size(new.member_storage_quota),
        );
    // Require 2FA has its own entry above.
    if !changes.is_empty() {
        note(&st, &admin, "settings", "site", Some(&changes.summary())).await;
    }
    st.set_site(new);
    render(&settings_template(&st, &admin, st.site(), None, None, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_input_round_trips() {
        for (bytes, text) in [
            (100 << 20, "100M"),
            (1 << 30, "1G"),
            (3 << 40, "3T"),
            (1536, "1536"),
            (512 << 10, "512K"),
            (0, "0"),
        ] {
            assert_eq!(size_input(bytes), text);
            assert_eq!(parse_size(text), Some(bytes));
        }
    }

    #[test]
    fn contact_email_rules() {
        for ok in ["", "admin@example.com", "files+access@sub.example.org"] {
            assert!(valid_contact_email(ok), "{ok}");
        }
        for bad in [
            "admin",
            "@example.com",
            "admin@localhost",
            "admin@.example.com",
            "a b@example.com",
            "x@example.com\"><script>",
            "javascript:alert(1)@x.y",
        ] {
            assert!(!valid_contact_email(bad), "{bad}");
        }
    }
}
