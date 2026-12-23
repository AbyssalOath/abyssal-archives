//! Shared template plumbing. Every page template has an `l: Layout` field
//! that `templates/base.html` reads, so the site name (and everything else
//! in the header and footer) comes from AppState, never from a template.

use askama::Template;
use axum::http::{HeaderName, HeaderValue, header};
use axum::response::{Html, IntoResponse, Response};

use crate::error::AppError;
use crate::routes::auth::Actor;
use crate::settings::SiteSettings;
use crate::state::AppState;
use crate::util::random_token;

pub struct Layout {
    pub site: SiteSettings,
    /// Page title; the site name is appended by the base template.
    pub title: String,
    pub css_version: String,
    pub icon_version: String,
    /// Where the source code of this site is (SOURCE_URL).
    pub source_url: String,
    pub year: i32,
    /// Present when signed in: the admin or member nav and sign-out form.
    pub nav: Option<Nav>,
    /// Seconds for a `<meta http-equiv="refresh">` (no JavaScript).
    pub refresh: Option<u32>,
    /// Show the 2FA page link (TOTP_ENABLED).
    pub totp_enabled: bool,
    /// Set only on pages with a passkey prompt; see [`render_passkey_prompt`].
    pub script: Option<Script>,
}

impl Layout {
    /// The session CSRF token for forms (empty on public pages).
    pub fn csrf(&self) -> &str {
        self.nav
            .as_ref()
            .map(|n| n.csrf.as_str())
            .unwrap_or_default()
    }

    /// Workspace URL prefix: "/admin" or "/my" ("" on public pages).
    pub fn base(&self) -> &'static str {
        self.nav.as_ref().map(|n| n.base).unwrap_or_default()
    }

    pub fn is_admin(&self) -> bool {
        self.nav.as_ref().is_some_and(|n| n.is_admin)
    }
}

/// static/passkeys.js on one page, allowed by a nonce.
pub struct Script {
    pub nonce: String,
    pub version: String,
}

pub struct Nav {
    pub username: String,
    pub csrf: String,
    pub is_admin: bool,
    pub base: &'static str,
    /// Administrators only: this version, and the newer one if there is one.
    pub version: Option<(&'static str, Option<String>)>,
}

impl AppState {
    pub fn layout(&self, title: impl Into<String>, user: Option<&Actor>) -> Layout {
        Layout {
            site: self.site(),
            title: title.into(),
            css_version: self.css_version.to_string(),
            icon_version: self.icon_version.to_string(),
            source_url: self.config.source_url.clone(),
            year: time::OffsetDateTime::now_utc().year(),
            nav: user.map(|u| Nav {
                username: u.username.clone(),
                csrf: u.csrf.clone(),
                is_admin: u.is_admin,
                base: u.base(),
                version: u.is_admin.then(|| {
                    let newer = self.update.lock().unwrap().newer().map(str::to_string);
                    (crate::update::CURRENT, newer)
                }),
            }),
            refresh: None,
            totp_enabled: self.config.security.totp_enabled,
            script: None,
        }
    }

    /// The layout of a page with a passkey prompt.
    pub fn layout_with_script(&self, title: impl Into<String>, user: Option<&Actor>) -> Layout {
        Layout {
            script: Some(Script {
                nonce: random_token(),
                version: self.script_version.to_string(),
            }),
            ..self.layout(title, user)
        }
    }
}

/// Renders a template into an HTML response.
pub fn render(t: &impl Template) -> Result<Response, AppError> {
    Ok(Html(t.render()?).into_response())
}

/// Renders a page that may hold a passkey prompt. If its layout has a
/// script, this response alone allows that script (by nonce, so nothing
/// else on this origin can run) and the passkey browser features.
pub fn render_passkey_prompt(t: &impl Template, l: &Layout) -> Result<Response, AppError> {
    let mut resp = render(t)?;
    if let Some(script) = &l.script {
        let csp = format!(
            "{}; script-src 'nonce-{}'",
            crate::routes::CSP,
            script.nonce
        );
        let features = crate::routes::PERMISSIONS_POLICY
            .replace("credentials-create=()", "credentials-create=(self)")
            .replace("credentials-get=()", "credentials-get=(self)");
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_str(&csp).map_err(AppError::internal)?,
        );
        h.insert(
            HeaderName::from_static("permissions-policy"),
            HeaderValue::from_str(&features).map_err(AppError::internal)?,
        );
    }
    Ok(resp)
}
