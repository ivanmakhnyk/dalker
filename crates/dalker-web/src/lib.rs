//! # dalker-web
//!
//! The agent's HTTP face:
//!
//! | Route              | Auth | Purpose                                   |
//! |--------------------|------|-------------------------------------------|
//! | `GET /`, assets    | no   | embedded web client (`web-ui/`)           |
//! | `POST /api/login`  | no   | `{password}` → session cookie, `{view_only}` |
//! | `POST /api/logout` | yes  | drop the session                          |
//! | `GET /api/info`    | yes  | host/agent info for the UI, `view_only`   |
//! | `POST /api/monitor`| full | `{id}`: stream another monitor            |
//! | `POST /api/offer`  | yes  | `{sdp}` offer → `{sdp}` answer (WebRTC)   |
//!
//! The login password can't be changed over HTTP: only on the host (its settings UI or
//! `dalkerd set-password`). A view-only password, if the host set one, signs in to watch:
//! such a session gets the picture but no input, clipboard or files, and can't choose the
//! monitor or reach the settings API.
//!
//! WebRTC itself lives behind the [`SignalingHandler`] trait so this crate has
//! no media dependencies.

pub mod auth;
pub mod tls;

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

pub use auth::{
    hash_password, verify_password, Authenticator, CookieSecure, Credentials, SignIn, SignOut,
};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Implemented by the agent to plug WebRTC into the HTTP API.
pub trait SignalingHandler: Send + Sync + 'static {
    /// Accepts a complete SDP offer and returns a complete SDP answer. The stream should end
    /// when `sign_in` does (sign-out, expiry, new password), and take no input, clipboard or
    /// files when it is [`SignIn::view_only`].
    fn handle_offer(&self, offer_sdp: String, sign_in: SignIn)
        -> BoxFuture<Result<String, String>>;
    /// Arbitrary JSON shown by the UI (hostname, OS, capture backend...). `monitors` and
    /// `monitor` list the monitors a viewer can choose from and the one streamed now.
    fn info(&self) -> serde_json::Value;
    /// Streams the monitor called `id` (one of `info()["monitors"]`; `None` = the primary
    /// one) to everyone watching.
    fn select_monitor(&self, id: Option<String>) -> Result<(), String> {
        let _ = id;
        Err("this host can't show another monitor".into())
    }
}

#[derive(RustEmbed)]
#[folder = "../../web-ui/"]
struct Assets;

#[derive(Clone)]
struct AppState {
    auth: Arc<Authenticator>,
    signaling: Arc<dyn SignalingHandler>,
    /// Serialises login attempts to blunt online brute force.
    login_gate: Arc<Semaphore>,
}

#[derive(Deserialize)]
struct LoginRequest {
    /// The host's access password; there is no user name. Clients from before that still send
    /// one, which is ignored.
    password: String,
}

#[derive(Deserialize)]
struct MonitorRequest {
    /// `null` = the primary monitor.
    id: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct SdpMessage {
    pub sdp: String,
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ErrorBody { error: msg.into() })).into_response()
}

/// Builds the router (exposed for tests and for embedding).
pub fn router(auth: Arc<Authenticator>, signaling: Arc<dyn SignalingHandler>) -> Router {
    router_with(auth, signaling, Router::new())
}

/// The router plus `extra` routes (the agent's settings API), which check sign-in themselves
/// with [`signed_in`].
pub fn router_with(
    auth: Arc<Authenticator>,
    signaling: Arc<dyn SignalingHandler>,
    extra: Router,
) -> Router {
    let state = AppState {
        auth,
        signaling,
        login_gate: Arc::new(Semaphore::new(1)),
    };
    let main = Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/info", get(info))
        .route("/api/monitor", post(select_monitor))
        .route("/api/offer", post(offer))
        .route("/", get(index))
        .route("/{*path}", get(asset))
        .with_state(state);
    main.merge(extra).layer(DefaultBodyLimit::max(256 * 1024))
}

/// Whether the request carries a valid web client session signed in with the access password
/// (a view-only session doesn't count).
pub fn signed_in(auth: &Authenticator, headers: &HeaderMap) -> bool {
    session_token(headers).is_some_and(|t| auth.has_full_access(&t))
}

/// A file of the embedded web client (`web-ui/`), e.g. `settings.html`.
pub fn static_asset(path: &str) -> Response {
    serve_asset(if path.is_empty() { "index.html" } else { path })
}

/// Serves the router until `shutdown` resolves.
pub async fn serve(
    addr: SocketAddr,
    auth: Arc<Authenticator>,
    signaling: Arc<dyn SignalingHandler>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve_listener(listener, auth, signaling, shutdown).await
}

/// Serves the router on a listener that is already bound until `shutdown` resolves.
pub async fn serve_listener(
    listener: tokio::net::TcpListener,
    auth: Arc<Authenticator>,
    signaling: Arc<dyn SignalingHandler>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    serve_listener_with(listener, auth, signaling, Router::new(), shutdown).await
}

/// [`serve_listener`] with `extra` routes (see [`router_with`]).
pub async fn serve_listener_with(
    listener: tokio::net::TcpListener,
    auth: Arc<Authenticator>,
    signaling: Arc<dyn SignalingHandler>,
    extra: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    serve_listener_tls(listener, None, auth, signaling, extra, shutdown).await
}

/// [`serve_listener_with`] that also takes HTTPS on the same port when `tls` is given.
pub async fn serve_listener_tls(
    listener: tokio::net::TcpListener,
    tls: Option<tls::Tls>,
    auth: Arc<Authenticator>,
    signaling: Arc<dyn SignalingHandler>,
    extra: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let addr = listener.local_addr()?;
    match &tls {
        Some(t) if t.has_certificate() => {
            tracing::info!("web UI on http://{addr} and https://{addr}")
        }
        Some(_) => tracing::warn!(
            "web UI on http://{addr} for this computer only: HTTPS is required and not available yet"
        ),
        None => tracing::info!("web UI on http://{addr}"),
    }
    tls::serve(listener, tls, router_with(auth, signaling, extra), shutdown).await?;
    Ok(())
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(auth::token_from_cookie_header)
        .map(str::to_owned)
}

// The error is the response to send as it is; this runs once per request, so its size doesn't
// matter.
#[allow(clippy::result_large_err)]
fn require_auth(state: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    match session_token(headers) {
        Some(t) if state.auth.is_valid(&t) => Ok(t),
        _ => Err(error(StatusCode::UNAUTHORIZED, "not logged in")),
    }
}

async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    transport: Option<Extension<tls::Transport>>,
    Json(req): Json<LoginRequest>,
) -> Response {
    if !state.auth.has_password() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "No access password is set yet. Choose one on the host, in Dalker Settings.",
        );
    }
    let _permit = state.login_gate.acquire().await;
    let auth = Arc::clone(&state.auth);
    // Argon2 is CPU-heavy; keep it off the async workers.
    let result = tokio::task::spawn_blocking(move || auth.login_with_rights(&req.password))
        .await
        .ok()
        .flatten();
    match result {
        Some((token, view_only)) => {
            if view_only {
                tracing::info!("signed in with the view-only password");
            }
            let cookie = format!(
                "{}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{}",
                auth::COOKIE_NAME,
                state.auth.ttl().as_secs(),
                secure_attr(&state.auth, &headers, transport.is_some_and(|t| t.https))
            );
            let mut resp =
                Json(serde_json::json!({"ok": true, "view_only": view_only})).into_response();
            resp.headers_mut()
                .insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
            resp
        }
        None => {
            tracing::warn!("failed login attempt");
            tokio::time::sleep(Duration::from_millis(750)).await;
            error(StatusCode::UNAUTHORIZED, "wrong password")
        }
    }
}

/// `; Secure` when the cookie should carry it (see [`CookieSecure`]).
/// `https`: the request came in over the agent's own TLS.
fn secure_attr(auth: &Authenticator, headers: &HeaderMap, https: bool) -> &'static str {
    let https = match auth.cookie_secure() {
        CookieSecure::Always => true,
        CookieSecure::Never => false,
        CookieSecure::Auto => {
            https
                || headers
                    .get("x-forwarded-proto")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.split(',').next())
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"))
        }
    };
    if https {
        "; Secure"
    } else {
        ""
    }
}

async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    transport: Option<Extension<tls::Transport>>,
) -> Response {
    if let Some(t) = session_token(&headers) {
        state.auth.logout(&t);
    }
    let cookie = format!(
        "{}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}",
        auth::COOKIE_NAME,
        secure_attr(&state.auth, &headers, transport.is_some_and(|t| t.https))
    );
    let mut resp = Json(serde_json::json!({"ok": true})).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    resp
}

async fn info(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let token = match require_auth(&state, &headers) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let mut info = state.signaling.info();
    if let Some(map) = info.as_object_mut() {
        map.insert(
            "view_only".into(),
            (!state.auth.has_full_access(&token)).into(),
        );
    }
    Json(info).into_response()
}

async fn select_monitor(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MonitorRequest>,
) -> Response {
    match require_auth(&state, &headers) {
        Ok(t) if !state.auth.has_full_access(&t) => {
            return error(
                StatusCode::FORBIDDEN,
                "signed in to watch only: the monitor can't be changed",
            )
        }
        Ok(_) => {}
        Err(r) => return r,
    }
    match state.signaling.select_monitor(req.id) {
        Ok(()) => Json(serde_json::json!({"ok": true})).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

async fn offer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SdpMessage>,
) -> Response {
    let sign_in = match session_token(&headers).and_then(|t| state.auth.sign_in(&t)) {
        Some(s) => s,
        None => return error(StatusCode::UNAUTHORIZED, "not logged in"),
    };
    match state.signaling.handle_offer(req.sdp, sign_in).await {
        Ok(sdp) => Json(SdpMessage { sdp }).into_response(),
        Err(e) => {
            tracing::warn!("offer rejected: {e}");
            error(StatusCode::BAD_REQUEST, e)
        }
    }
}

async fn index() -> Response {
    serve_asset("index.html")
}

async fn asset(Path(path): Path<String>) -> Response {
    serve_asset(&path)
}

/// Everything the web client and Dalker Settings load comes from the agent itself. Frames only
/// from the same origin: the viewer shows the settings page in its "AI agents" panel.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; \
     style-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; \
     frame-src 'self'; frame-ancestors 'self'; base-uri 'none'; form-action 'self'; \
     object-src 'none'";

fn serve_asset(path: &str) -> Response {
    match Assets::get(path) {
        Some(file) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            (
                [
                    (header::CONTENT_TYPE, mime.as_ref().to_owned()),
                    (header::CACHE_CONTROL, "no-cache".to_owned()),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                    (
                        header::CONTENT_SECURITY_POLICY,
                        CONTENT_SECURITY_POLICY.to_owned(),
                    ),
                    (header::X_FRAME_OPTIONS, "SAMEORIGIN".to_owned()),
                    (header::REFERRER_POLICY, "no-referrer".to_owned()),
                ],
                file.data.into_owned(),
            )
                .into_response()
        }
        None => error(StatusCode::NOT_FOUND, "not found"),
    }
}

#[cfg(test)]
mod i18n_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// Made at run time, so no password sits in the source.
    fn random_password() -> String {
        use rand::TryRng as _;
        let mut bytes = [0u8; 12];
        rand::rngs::SysRng.try_fill_bytes(&mut bytes).unwrap();
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    struct EchoSignaling;
    impl SignalingHandler for EchoSignaling {
        fn handle_offer(
            &self,
            offer_sdp: String,
            sign_in: SignIn,
        ) -> BoxFuture<Result<String, String>> {
            let watch = if sign_in.view_only() {
                " (view only)"
            } else {
                ""
            };
            Box::pin(async move { Ok(format!("answer-to:{offer_sdp}{watch}")) })
        }
        fn info(&self) -> serde_json::Value {
            serde_json::json!({"host": "test"})
        }
        fn select_monitor(&self, id: Option<String>) -> Result<(), String> {
            match id.as_deref() {
                None | Some("DP-1") => Ok(()),
                Some(other) => Err(format!("no monitor called {other}")),
            }
        }
    }

    fn app() -> Router {
        let auth = Authenticator::new(
            Credentials {
                password_hash: hash_password("pw").unwrap(),
                view_password_hash: hash_password(&random_password()).unwrap(),
            },
            Duration::from_secs(60),
        )
        .unwrap();
        router(Arc::new(auth), Arc::new(EchoSignaling))
    }

    async fn body_json(r: Response) -> serde_json::Value {
        let body = r.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn the_view_only_password_watches_but_does_not_control() {
        let (control, view) = (random_password(), random_password());
        let auth = Arc::new(
            Authenticator::new(
                Credentials {
                    password_hash: hash_password(&control).unwrap(),
                    view_password_hash: hash_password(&view).unwrap(),
                },
                Duration::from_secs(60),
            )
            .unwrap(),
        );
        let app = router(Arc::clone(&auth), Arc::new(EchoSignaling));
        let sign_in = |password: &str| {
            let app = app.clone();
            let body = format!(r#"{{"password":"{password}"}}"#);
            async move {
                let r = app
                    .oneshot(json_req("POST", "/api/login", &body, None))
                    .await
                    .unwrap();
                assert_eq!(r.status(), StatusCode::OK);
                let cookie = r.headers()[header::SET_COOKIE].to_str().unwrap();
                let cookie = cookie.split(';').next().unwrap().to_owned();
                (cookie, body_json(r).await)
            }
        };
        let (full, login) = sign_in(&control).await;
        assert_eq!(login["view_only"], false);
        let (watch, login) = sign_in(&view).await;
        assert_eq!(login["view_only"], true);

        for (cookie, view_only) in [(&full, false), (&watch, true)] {
            let r = app
                .clone()
                .oneshot(json_req("GET", "/api/info", "", Some(cookie)))
                .await
                .unwrap();
            let info = body_json(r).await;
            assert_eq!(info["view_only"], view_only);
            assert_eq!(info["host"], "test");
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
            assert_eq!(signed_in(&auth, &headers), !view_only, "settings API");
        }
        let r = app
            .clone()
            .oneshot(json_req(
                "POST",
                "/api/monitor",
                r#"{"id":"DP-1"}"#,
                Some(&watch),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = app
            .oneshot(json_req(
                "POST",
                "/api/offer",
                r#"{"sdp":"v=0"}"#,
                Some(&watch),
            ))
            .await
            .unwrap();
        assert_eq!(body_json(r).await["sdp"], "answer-to:v=0 (view only)");
    }

    fn json_req(method: &str, uri: &str, body: &str, cookie: Option<&str>) -> Request<Body> {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        b.body(Body::from(body.to_owned())).unwrap()
    }

    #[tokio::test]
    async fn offer_requires_login_then_works() {
        let app = app();

        let r = app
            .clone()
            .oneshot(json_req("POST", "/api/offer", r#"{"sdp":"x"}"#, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        let r = app
            .clone()
            .oneshot(json_req(
                "POST",
                "/api/login",
                r#"{"password":"nope"}"#,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        let r = app
            .clone()
            .oneshot(json_req("POST", "/api/login", r#"{"password":"pw"}"#, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let set_cookie = r.headers()[header::SET_COOKIE].to_str().unwrap().to_owned();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
        let cookie = set_cookie.split(';').next().unwrap().to_owned();

        let r = app
            .clone()
            .oneshot(json_req(
                "POST",
                "/api/offer",
                r#"{"sdp":"v=0"}"#,
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let body = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), br#"{"sdp":"answer-to:v=0"}"#);

        let r = app
            .clone()
            .oneshot(json_req("POST", "/api/logout", "", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .oneshot(json_req("GET", "/api/info", "", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn choosing_a_monitor_needs_a_sign_in() {
        let app = app();
        let body = r#"{"id":"DP-1"}"#;
        let r = app
            .clone()
            .oneshot(json_req("POST", "/api/monitor", body, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        let r = app
            .clone()
            .oneshot(json_req("POST", "/api/login", r#"{"password":"pw"}"#, None))
            .await
            .unwrap();
        let cookie = r.headers()[header::SET_COOKIE].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_owned();
        for (body, status) in [
            (r#"{"id":"DP-1"}"#, StatusCode::OK),
            (r#"{"id":null}"#, StatusCode::OK),
            (r#"{"id":"HDMI-9"}"#, StatusCode::BAD_REQUEST),
        ] {
            let r = app
                .clone()
                .oneshot(json_req("POST", "/api/monitor", body, Some(&cookie)))
                .await
                .unwrap();
            assert_eq!(r.status(), status, "{body}");
        }
    }

    #[tokio::test]
    async fn cookie_is_secure_behind_an_https_proxy() {
        async fn login(app: Router, proto: Option<&str>) -> String {
            let mut req = json_req("POST", "/api/login", r#"{"password":"pw"}"#, None);
            if let Some(p) = proto {
                req.headers_mut()
                    .insert("x-forwarded-proto", HeaderValue::from_str(p).unwrap());
            }
            let r = app.oneshot(req).await.unwrap();
            r.headers()[header::SET_COOKIE].to_str().unwrap().to_owned()
        }
        assert!(!login(app(), None).await.contains("Secure"));
        assert!(!login(app(), Some("http")).await.contains("Secure"));
        assert!(login(app(), Some("https")).await.contains("; Secure"));
        let hash = hash_password("pw").unwrap();
        let with = |mode| {
            let a = Authenticator::new(
                Credentials {
                    password_hash: hash.clone(),
                    ..Default::default()
                },
                Duration::from_secs(60),
            )
            .unwrap()
            .with_cookie_secure(mode);
            router(Arc::new(a), Arc::new(EchoSignaling))
        };
        assert!(login(with(CookieSecure::Always), None)
            .await
            .contains("; Secure"));
        assert!(!login(with(CookieSecure::Never), Some("https"))
            .await
            .contains("Secure"));
    }

    #[tokio::test]
    async fn old_clients_that_send_a_user_name_still_sign_in() {
        let r = app()
            .oneshot(json_req(
                "POST",
                "/api/login",
                r#"{"username":"anything","password":"pw"}"#,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn password_cannot_be_changed_over_http() {
        let app = app();
        let login = app
            .clone()
            .oneshot(json_req("POST", "/api/login", r#"{"password":"pw"}"#, None))
            .await
            .unwrap();
        let cookie = login.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let r = app
            .clone()
            .oneshot(json_req(
                "POST",
                "/api/password",
                r#"{"current":"pw","new":"whatever-123"}"#,
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert!(r.status().is_client_error(), "got {}", r.status());
        // The old password still works.
        let r = app
            .oneshot(json_req("POST", "/api/login", r#"{"password":"pw"}"#, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn serves_embedded_ui() {
        let r = app()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        let csp = r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'self'") && csp.contains("script-src 'self'"));
        assert_eq!(r.headers()[header::X_FRAME_OPTIONS], "SAMEORIGIN");
        assert_eq!(r.headers()[header::REFERRER_POLICY], "no-referrer");
        let r = app()
            .oneshot(Request::get("/app.js").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app()
            .oneshot(Request::get("/../Cargo.toml").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
}
