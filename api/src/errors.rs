//! Error reporting to GlitchTip, the homelab's Sentry-compatible error tracker.
//!
//! Off unless `SENTRY_DSN` is set: with no DSN the SDK is never started, the
//! tracing layer is a no-op and the browser is told reporting is disabled.
//!
//! Two sources, one GlitchTip project:
//!   * the server - every `tracing::error!` and every panic becomes an event;
//!     `info!`/`warn!` lines from this crate ride along as breadcrumbs. The
//!     log-hygiene test already keeps file paths out of those lines.
//!   * the browser - the UI's Sentry SDK posts its envelopes to
//!     `POST /api/error-report` on this server (the SDK's `tunnel` option), and
//!     this module forwards them to GlitchTip. The browser never needs to reach
//!     GlitchTip itself, so this works from wherever the UI is opened.
//!
//! Errors only: no performance tracing, no session tracking, no personal data.

use std::{str::FromStr, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use sentry::types::Dsn;

use crate::AppState;

/// Largest envelope the relay accepts. The browser SDK keeps an event well
/// under this; anything bigger is not an error report.
pub const MAX_ENVELOPE_BYTES: usize = 512 * 1024;

/// How long the relay waits for GlitchTip before giving up on one report.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);

/// What the process knows about error reporting, decided once at startup.
#[derive(Clone, Default)]
pub struct Reporting {
    /// `None` = reporting is off.
    pub dsn: Option<Arc<Dsn>>,
    pub environment: String,
    pub release: String,
    /// Set when `SENTRY_DSN` was present but unusable, so `main` can log it
    /// once logging is up.
    pub problem: Option<String>,
}

/// `web-video-editor@<version>+<commit>` - the same string on both sides, so
/// a browser error and a server error from one build group under one release.
pub fn release() -> String {
    format!(
        "web-video-editor@{}+{}",
        env!("CARGO_PKG_VERSION"),
        option_env!("VEDITOR_COMMIT").unwrap_or("unknown")
    )
}

/// Reads `SENTRY_DSN` and `SENTRY_ENVIRONMENT`. Pure, so it can be tested.
pub fn settings_from(dsn: Option<&str>, environment: Option<&str>) -> Reporting {
    let environment = environment
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .unwrap_or("production")
        .to_string();
    let mut out = Reporting {
        dsn: None,
        environment,
        release: release(),
        problem: None,
    };
    match dsn.map(str::trim).filter(|d| !d.is_empty()) {
        None => {}
        Some(raw) => match Dsn::from_str(raw) {
            Ok(d) => out.dsn = Some(Arc::new(d)),
            // Never echo the value: it carries the project key.
            Err(_) => out.problem = Some("SENTRY_DSN is set but is not a valid DSN".into()),
        },
    }
    out
}

/// Starts the SDK when a DSN is configured. Keep the guard alive for the whole
/// of `main`: dropping it flushes queued events and stops the client.
pub fn init(rep: &Reporting) -> Option<sentry::ClientInitGuard> {
    let dsn = rep.dsn.as_ref()?;
    // Field by field: `ClientOptions` is non-exhaustive. The defaults already
    // send no personal data, sample no traces and track no sessions - errors
    // only - and they are restated here so a future default cannot change that.
    let mut opts = sentry::ClientOptions::default();
    opts.dsn = Some((**dsn).clone());
    opts.release = Some(rep.release.clone().into());
    opts.environment = Some(rep.environment.clone().into());
    opts.send_default_pii = false;
    opts.auto_session_tracking = false;
    Some(sentry::init(opts))
}

/// What a `tracing` event becomes in GlitchTip.
///
/// Browser lines arriving through `/api/client-log` (target
/// `veditor_api::client`) are the browser describing a file it could not play,
/// which is a fact about the media rather than a fault in this program, so they
/// are only breadcrumbs. Lines from other crates (tower-http, hyper) are dropped: some
/// of them carry request URIs, and a URI here can carry a file path.
pub fn classify(level: &tracing::Level, target: &str) -> Route {
    let ours = target == "veditor_api" || target.starts_with("veditor_api::");
    if !ours {
        return Route::Ignore;
    }
    let client = target == "veditor_api::client";
    match *level {
        tracing::Level::ERROR if !client => Route::Event,
        tracing::Level::ERROR | tracing::Level::WARN | tracing::Level::INFO => Route::Breadcrumb,
        _ => Route::Ignore,
    }
}

/// Where [`classify`] sends a `tracing` event.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Route {
    /// An issue in GlitchTip.
    Event,
    /// Context attached to the next event.
    Breadcrumb,
    /// Not sent.
    Ignore,
}

/// The `tracing` layers that feed GlitchTip: one for events, one for
/// breadcrumbs, each fed only what [`classify`] routes to it. Spans are never
/// sent (there is no span layer).
pub fn layer<S>() -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    use sentry::integrations::tracing::{BreadcrumbLayer, ErrorLayer};
    use tracing_subscriber::{filter::filter_fn, Layer};
    let route = |want: Route| filter_fn(move |md| classify(md.level(), md.target()) == want);
    ErrorLayer::new()
        .with_filter(route(Route::Event))
        .and_then(BreadcrumbLayer::new().with_filter(route(Route::Breadcrumb)))
}

// ---------------------------------------------------------------- browser

/// `GET /api/error-report/config` - what the UI needs to start its SDK.
/// The DSN's key is a public ingest key by design (every browser SDK ships
/// it), and it only ever travels back to this server through the relay.
pub async fn get_config(State(st): State<AppState>) -> Json<serde_json::Value> {
    let r = &st.reporting;
    Json(serde_json::json!({
        "enabled": r.dsn.is_some(),
        "dsn": r.dsn.as_ref().map(|d| d.to_string()),
        "environment": r.environment,
        "release": r.release,
    }))
}

/// Why an envelope is refused before it is forwarded.
#[derive(Debug, PartialEq)]
pub enum Refused {
    Empty,
    BadHeader,
}

/// A Sentry envelope starts with one line of JSON. Checking that much keeps
/// the relay from forwarding arbitrary bytes; the rest is GlitchTip's to parse.
pub fn check_envelope(body: &[u8]) -> Result<(), Refused> {
    if body.is_empty() {
        return Err(Refused::Empty);
    }
    let first = body.split(|b| *b == b'\n').next().unwrap_or_default();
    match serde_json::from_slice::<serde_json::Value>(first) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        _ => Err(Refused::BadHeader),
    }
}

/// `POST /api/error-report` - the browser SDK's tunnel.
///
/// Always forwards to the project in `SENTRY_DSN`, whatever DSN the envelope
/// names, so this can never be used to send data anywhere else.
pub async fn post_envelope(State(st): State<AppState>, body: Bytes) -> Response {
    let Some(dsn) = st.reporting.dsn.clone() else {
        // Reporting is off; the UI should not have sent anything. Accept and drop
        // so a stale tab does not retry.
        return StatusCode::NO_CONTENT.into_response();
    };
    if body.len() > MAX_ENVELOPE_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    if check_envelope(&body).is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let url = dsn.envelope_api_url().to_string();
    let auth = dsn.to_auth(Some("veditor-relay/1")).to_string();
    let sent = tokio::task::spawn_blocking(move || forward(&url, &auth, &body)).await;

    match sent {
        Ok(Ok((status, limits))) => {
            let mut resp = StatusCode::from_u16(status)
                .unwrap_or(StatusCode::BAD_GATEWAY)
                .into_response();
            // The SDK backs off on its own when GlitchTip says so.
            if let Some(v) = limits.and_then(|l| HeaderValue::from_str(&l).ok()) {
                resp.headers_mut().insert("x-sentry-rate-limits", v);
            }
            resp
        }
        Ok(Err(e)) => {
            st.metrics.error("error_report_relay");
            tracing::warn!("could not forward a browser error report to GlitchTip: {e}");
            StatusCode::BAD_GATEWAY.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// One blocking POST to GlitchTip. Returns its status and rate-limit header.
fn forward(url: &str, auth: &str, body: &[u8]) -> Result<(u16, Option<String>), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(FORWARD_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let resp = agent
        .post(url)
        .header("X-Sentry-Auth", auth)
        .header("Content-Type", "application/x-sentry-envelope")
        .send(body)
        // ureq's error text names the host and the failure, never the body.
        .map_err(|e| e.to_string())?;
    let limits = resp
        .headers()
        .get("x-sentry-rate-limits")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok((resp.status().as_u16(), limits))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DSN: &str = "http://0123456789abcdef0123456789abcdef@glitchtip.lan:8000/2";

    #[test]
    fn no_dsn_means_off() {
        for v in [None, Some(""), Some("   ")] {
            let r = settings_from(v, None);
            assert!(r.dsn.is_none());
            assert!(r.problem.is_none());
        }
    }

    #[test]
    fn bad_dsn_is_off_and_reported_without_the_value() {
        let r = settings_from(Some("not a dsn"), None);
        assert!(r.dsn.is_none());
        let p = r.problem.unwrap();
        assert!(!p.contains("not a dsn"));
    }

    #[test]
    fn good_dsn_and_environment() {
        let r = settings_from(Some(DSN), Some("dev"));
        let d = r.dsn.unwrap();
        assert_eq!(d.project_id().to_string(), "2");
        assert_eq!(
            d.envelope_api_url().to_string(),
            "http://glitchtip.lan:8000/api/2/envelope/"
        );
        assert_eq!(r.environment, "dev");
        assert!(r.release.starts_with("web-video-editor@"));
    }

    #[test]
    fn environment_defaults_to_production() {
        assert_eq!(settings_from(Some(DSN), None).environment, "production");
        assert_eq!(
            settings_from(Some(DSN), Some(" ")).environment,
            "production"
        );
    }

    #[test]
    fn classify_levels_and_targets() {
        use tracing::Level;
        assert!(matches!(
            classify(&Level::ERROR, "veditor_api"),
            Route::Event
        ));
        assert!(matches!(
            classify(&Level::ERROR, "veditor_api::export"),
            Route::Event
        ));
        assert!(matches!(
            classify(&Level::WARN, "veditor_api"),
            Route::Breadcrumb
        ));
        assert!(matches!(
            classify(&Level::DEBUG, "veditor_api"),
            Route::Ignore
        ));
        // A browser's playback report is a breadcrumb, never an event.
        assert!(matches!(
            classify(&Level::ERROR, "veditor_api::client"),
            Route::Breadcrumb
        ));
        // Other crates' lines can carry URIs: dropped.
        assert!(matches!(
            classify(&Level::ERROR, "tower_http::trace"),
            Route::Ignore
        ));
        assert!(matches!(
            classify(&Level::ERROR, "veditor_apix"),
            Route::Ignore
        ));
    }

    #[test]
    fn envelope_check() {
        assert_eq!(check_envelope(b""), Err(Refused::Empty));
        assert_eq!(check_envelope(b"hello\n{}"), Err(Refused::BadHeader));
        assert_eq!(check_envelope(b"[1]\n{}"), Err(Refused::BadHeader));
        assert!(check_envelope(b"{\"event_id\":\"x\"}\n{\"type\":\"event\"}\n{}").is_ok());
        assert!(check_envelope(b"{}").is_ok());
    }
}
