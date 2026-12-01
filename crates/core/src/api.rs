//! The map UI and its JSON API, shared by `imhp serve` and the desktop app.
//!
//! The same [`router`] is mounted two ways:
//!
//! * **`imhp serve`** ([`Access::Token`]) - over TCP on 127.0.0.1. Because the
//!   server can move a real phone's GPS:
//!   - it binds to 127.0.0.1 only (never 0.0.0.0);
//!   - every API/tile call needs a random per-run token (constant-time
//!     compared) that only appears in the URL printed to your terminal;
//!   - `Host` must be 127.0.0.1/localhost on our port (blocks DNS rebinding);
//!   - a cross-site `Origin` is rejected on all API requests.
//! * **Desktop app** ([`Access::Desktop`]) - handed requests in-process through
//!   a private URL scheme of the app's own webview. There is no socket, so no
//!   token is needed.
//!
//! In both, all code and assets are bundled (no CDN), a strict CSP applies, and
//! map tiles are fetched by the backend ([`crate::tiles`]) so API keys never
//! reach the page.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, Notify};
use tokio::task::AbortHandle;

use crate::device::{self, Selector};
use crate::geo::Coord;
use crate::library::{Library, SavedRoute};
use crate::potter::{self, Potter};
use crate::route::{RoutePlayer, parse_gpx, to_gpx};
use crate::session::{self, Session};
use crate::tiles::Tiles;

/// Every static file the UI needs, embedded at compile time.
const ASSETS: &[(&str, &str, &[u8])] = &[
    ("/", "text/html; charset=utf-8", include_bytes!("../../../web/index.html")),
    ("/app.js", "text/javascript; charset=utf-8", include_bytes!("../../../web/app.js")),
    ("/app.css", "text/css; charset=utf-8", include_bytes!("../../../web/app.css")),
    (
        "/vendor/leaflet/leaflet.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../web/vendor/leaflet/leaflet.js"),
    ),
    (
        "/vendor/leaflet/leaflet.css",
        "text/css; charset=utf-8",
        include_bytes!("../../../web/vendor/leaflet/leaflet.css"),
    ),
    (
        "/vendor/leaflet/images/marker-icon.png",
        "image/png",
        include_bytes!("../../../web/vendor/leaflet/images/marker-icon.png"),
    ),
    (
        "/vendor/leaflet/images/marker-icon-2x.png",
        "image/png",
        include_bytes!("../../../web/vendor/leaflet/images/marker-icon-2x.png"),
    ),
    (
        "/vendor/leaflet/images/marker-shadow.png",
        "image/png",
        include_bytes!("../../../web/vendor/leaflet/images/marker-shadow.png"),
    ),
    ("/vendor/leaflet/images/layers.png", "image/png", include_bytes!("../../../web/vendor/leaflet/images/layers.png")),
    (
        "/vendor/leaflet/images/layers-2x.png",
        "image/png",
        include_bytes!("../../../web/vendor/leaflet/images/layers-2x.png"),
    ),
];

/// Everything is same-origin: no CDN, and tiles come through our own proxy.
const CSP: &str = "default-src 'none'; \
    script-src 'self'; \
    style-src 'self'; \
    img-src 'self' data: blob:; \
    connect-src 'self'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// How the router is reached, which decides what it must defend against.
#[derive(Debug, Clone)]
pub enum Access {
    /// `imhp serve`: TCP on 127.0.0.1 with a per-run token.
    Token { token: String, port: u16 },
    /// Desktop app: requests arrive in-process from the app's own webview.
    Desktop,
}

/// Saves a file somewhere the user chooses (desktop: a native Save dialog).
/// Resolves to the saved path, or `None` if the user cancelled.
pub type Saver =
    Arc<dyn Fn(String, Vec<u8>) -> Pin<Box<dyn Future<Output = Result<Option<PathBuf>>> + Send>> + Send + Sync>;

pub struct AppConfig {
    pub selector: Selector,
    pub opts: session::Options,
    pub library_path: PathBuf,
    pub access: Access,
    pub saver: Option<Saver>,
}

/// Shared state behind the UI: device sessions, playbacks, library, tiles.
pub struct App {
    access: Access,
    selector: Selector,
    opts: session::Options,
    library_path: PathBuf,
    saver: Option<Saver>,
    tiles: Tiles,
    /// Serialises read-modify-write cycles on the library file.
    library_lock: Mutex<()>,
    sessions: Mutex<HashMap<String, Session>>,
    playback: Mutex<HashMap<String, Playback>>,
    next_playback_id: AtomicU64,
    last: Mutex<HashMap<String, Coord>>,
}

type Shared = Arc<App>;

impl App {
    pub fn new(cfg: AppConfig) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            access: cfg.access,
            selector: cfg.selector,
            opts: cfg.opts,
            library_path: cfg.library_path,
            saver: cfg.saver,
            tiles: Tiles::from_env()?,
            library_lock: Mutex::default(),
            sessions: Mutex::default(),
            playback: Mutex::default(),
            next_playback_id: AtomicU64::new(1),
            last: Mutex::default(),
        }))
    }

    /// True if any device is currently being spoofed.
    pub async fn any_spoofing(&self) -> bool {
        !self.last.lock().await.is_empty()
    }

    /// Pauses or resumes every running route/potter. Returns how many changed.
    pub async fn pause_all(&self, paused: bool) -> usize {
        let playback = self.playback.lock().await;
        let mut n = 0;
        for pb in playback.values().filter(|p| !p.abort.is_finished()) {
            let mut st = lock(&pb.state);
            if st.paused != paused {
                st.set_paused(paused);
                n += 1;
            }
            drop(st);
            pb.wake.notify_one();
        }
        n
    }

    /// Stops everything and returns every device to its real GPS.
    pub async fn stop_all(&self) {
        for (_, pb) in self.playback.lock().await.drain() {
            pb.abort.abort();
        }
        for s in self.sessions.lock().await.values() {
            let _ = s.clear().await;
        }
        self.last.lock().await.clear();
    }

    /// Clears every simulated location and closes device connections (on exit).
    pub async fn shutdown(&self) {
        for (_, pb) in self.playback.lock().await.drain() {
            pb.abort.abort();
        }
        for s in self.sessions.lock().await.drain().map(|(_, s)| s) {
            s.shutdown().await;
        }
        self.last.lock().await.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum PlayKind {
    Route,
    Potter,
}

/// Live progress of a route or potter run, updated every tick.
#[derive(Debug, Clone)]
struct PlayState {
    position: Coord,
    heading_deg: f64,
    /// Potter only: current turn rate, so the UI can extrapolate the arc.
    turn_rate_deg_s: f64,
    /// Route only: distance along the current lap.
    travelled_m: f64,
    laps_done: u32,
    updated: Instant,
    /// Paused runs hold their position (the session keeps re-asserting it).
    paused: bool,
    paused_since: Option<Instant>,
    paused_total: Duration,
    /// One-second steps requested while paused.
    steps_pending: u32,
}

impl PlayState {
    fn set_paused(&mut self, paused: bool) {
        match (self.paused, paused) {
            (false, true) => self.paused_since = Some(Instant::now()),
            (true, false) => {
                if let Some(since) = self.paused_since.take() {
                    self.paused_total += since.elapsed();
                }
                self.steps_pending = 0;
            }
            _ => {}
        }
        self.paused = paused;
    }

    /// Whether this tick should advance: always when running, once per requested step when paused.
    fn should_advance(&mut self) -> bool {
        if !self.paused {
            return true;
        }
        if self.steps_pending > 0 {
            self.steps_pending -= 1;
            return true;
        }
        false
    }

    fn paused_for(&self) -> Duration {
        self.paused_total + self.paused_since.map(|s| s.elapsed()).unwrap_or_default()
    }
}

/// A running (or finished) route/potter task for one device.
struct Playback {
    id: u64,
    kind: PlayKind,
    speed_mps: f64,
    repeat: bool,
    /// Route only: the full lap path and its length.
    path: Option<Arc<Vec<Coord>>>,
    lap_m: f64,
    interval: Duration,
    started: Instant,
    state: Arc<StdMutex<PlayState>>,
    abort: AbortHandle,
    /// Wakes the run loop early (e.g. a Step while paused on a long interval).
    wake: Arc<Notify>,
}

/// Fixed parameters of a new playback.
struct PlaySpec {
    kind: PlayKind,
    speed_mps: f64,
    repeat: bool,
    path: Option<Arc<Vec<Coord>>>,
    lap_m: f64,
    start: Coord,
    /// Time between position updates sent to the phone.
    interval: Duration,
}

/// What the UI sees about a playback.
#[derive(Debug, Clone, Serialize)]
struct PlayStatus {
    id: u64,
    kind: PlayKind,
    running: bool,
    paused: bool,
    position: Coord,
    heading_deg: f64,
    speed_mps: f64,
    turn_rate_deg_s: f64,
    travelled_m: f64,
    lap_m: f64,
    laps_done: u32,
    repeat: bool,
    interval_s: f64,
    elapsed_s: f64,
    /// How old `position` is, so the UI can dead-reckon between polls.
    age_ms: u64,
}

impl Playback {
    fn status(&self) -> PlayStatus {
        let st = lock(&self.state).clone();
        PlayStatus {
            id: self.id,
            kind: self.kind,
            running: !self.abort.is_finished(),
            paused: st.paused,
            position: st.position,
            heading_deg: st.heading_deg,
            speed_mps: self.speed_mps,
            turn_rate_deg_s: st.turn_rate_deg_s,
            travelled_m: st.travelled_m,
            lap_m: self.lap_m,
            laps_done: st.laps_done,
            repeat: self.repeat,
            interval_s: self.interval.as_secs_f64(),
            // Moving time only: paused time doesn't count.
            elapsed_s: self.started.elapsed().saturating_sub(st.paused_for()).as_secs_f64(),
            age_ms: st.updated.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        }
    }
}

/// Poison-tolerant lock: a panicked tick shouldn't wedge the UI.
fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Builds the UI + API router for `app`, applying the guards its [`Access`] needs.
pub fn router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route("/env", get(api_env))
        .route("/devices", get(api_devices))
        .route("/devmode", get(api_devmode_status))
        .route("/devmode/reveal", post(api_devmode_reveal))
        .route("/location", post(api_set))
        .route("/clear", post(api_clear))
        .route("/library", get(api_library))
        .route("/presets/{name}", put(api_preset_put).delete(api_preset_remove))
        .route("/routes/{name}", put(api_route_put).delete(api_route_remove))
        .route("/route/play", post(api_route_play))
        .route("/potter/start", post(api_potter_start))
        .route("/playback/stop", post(api_playback_stop))
        .route("/playback/pause", post(api_playback_pause))
        .route("/playback/step", post(api_playback_step))
        .route("/playback/path", get(api_playback_path))
        .route("/gpx/import", post(api_gpx_import))
        .route("/gpx/export", post(api_gpx_export))
        .route("/gpx/save", post(api_gpx_save))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), require_token));

    Router::new()
        .nest("/api", api)
        .route("/tiles/{z}/{x}/{y}", get(tile))
        .fallback(get(static_asset))
        .layer(middleware::from_fn_with_state(app.clone(), guard_host))
        .with_state(app)
}

/// `imhp serve`: the UI over TCP on 127.0.0.1, until Ctrl-C.
pub async fn serve(
    port: u16,
    open_browser: bool,
    selector: Selector,
    opts: session::Options,
    library_path: PathBuf,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .with_context(|| format!("binding 127.0.0.1:{port}"))?;
    let port = listener.local_addr()?.port();
    let token = random_token()?;

    let app = App::new(AppConfig {
        selector,
        opts,
        library_path,
        access: Access::Token { token: token.clone(), port },
        saver: None,
    })?;
    eprintln!("Map tiles: {}", app.tiles.provider_name());

    let url = format!("http://127.0.0.1:{port}/#{token}");
    eprintln!("Map UI: {url}");
    eprintln!("(the token in the URL is your access key for this run - don't share it)");
    if open_browser {
        open_url(&url);
    }

    let shutdown_app = app.clone();
    axum::serve(listener, router(app))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            eprintln!("\nClearing simulated locations...");
            shutdown_app.shutdown().await;
        })
        .await?;
    Ok(())
}

fn random_token() -> Result<String> {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(target_os = "linux")]
    let cmd = "xdg-open";
    // explorer.exe hands URLs to the default browser without going through a shell.
    #[cfg(windows)]
    let cmd = "explorer.exe";
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        let _ = std::process::Command::new(cmd).arg(url).spawn();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let _ = url;
}

/// Serves the embedded UI files.
async fn static_asset(uri: Uri) -> Response {
    let path = match uri.path() {
        "/index.html" => "/",
        p => p,
    };
    let Some((_, ctype, body)) = ASSETS.iter().find(|(p, _, _)| *p == path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let mut r = body.into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[derive(Deserialize)]
struct TileAuth {
    t: Option<String>,
}

/// Map tiles, fetched by the backend so the provider key never reaches the page.
/// `<img>` requests can't send headers, so under [`Access::Token`] the token
/// comes as `?t=`.
async fn tile(
    State(app): State<Shared>,
    Path((z, x, y)): Path<(u8, u32, String)>,
    Query(auth): Query<TileAuth>,
) -> Response {
    if let Access::Token { token, .. } = &app.access {
        let presented = auth.t.as_deref().unwrap_or_default().as_bytes();
        if !bool::from(presented.ct_eq(token.as_bytes())) {
            return (StatusCode::FORBIDDEN, "forbidden").into_response();
        }
    }
    let Ok(y) = y.trim_end_matches(".png").parse::<u32>() else {
        return (StatusCode::BAD_REQUEST, "bad tile").into_response();
    };
    if crate::tiles::validate(z, x, y, app.tiles.info().max_zoom).is_err() {
        return (StatusCode::BAD_REQUEST, "bad tile").into_response();
    }
    match app.tiles.get(z, x, y).await {
        Ok(t) => {
            let mut r = t.bytes.into_response();
            let h = r.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&t.content_type) {
                h.insert(header::CONTENT_TYPE, v);
            }
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
            h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            r
        }
        Err(e) => {
            tracing::debug!("tile {z}/{x}/{y}: {e:#}");
            (StatusCode::BAD_GATEWAY, "tile unavailable").into_response()
        }
    }
}

// ---------- middleware ----------

fn host_ok(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

fn origin_ok(headers: &HeaderMap, port: u16) -> bool {
    match headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) {
        None => true, // same-origin GETs / non-browser clients
        Some(o) => o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}"),
    }
}

async fn guard_host(State(app): State<Shared>, req: Request, next: Next) -> Response {
    if let Access::Token { port, .. } = &app.access
        && !host_ok(req.headers(), *port)
    {
        return (StatusCode::MISDIRECTED_REQUEST, "bad host").into_response();
    }
    next.run(req).await
}

async fn require_token(State(app): State<Shared>, req: Request, next: Next) -> Response {
    if let Access::Token { token, port } = &app.access {
        let presented = req.headers().get("x-imhp-token").map(|v| v.as_bytes()).unwrap_or_default();
        let valid: bool = presented.ct_eq(token.as_bytes()).into();
        if !valid || !origin_ok(req.headers(), *port) {
            return (StatusCode::FORBIDDEN, "forbidden").into_response();
        }
    }
    next.run(req).await
}

// ---------- helpers ----------

struct ApiError(anyhow::Error);
impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": format!("{:#}", self.0) }))).into_response()
    }
}
type ApiResult<T> = Result<Json<T>, ApiError>;

#[derive(Deserialize, Default)]
struct DeviceQuery {
    udid: Option<String>,
}

impl App {
    /// Returns a live session for the requested (or only) device, opening one if needed.
    async fn session(&self, udid: Option<String>) -> Result<Session> {
        let mut sel = self.selector.clone();
        if udid.is_some() {
            sel.udid = udid;
        }
        let target = device::resolve(&sel).await?;
        let mut sessions = self.sessions.lock().await;
        if let Some(s) = sessions.get(&target.udid).filter(|s| s.is_alive()) {
            return Ok(s.clone());
        }
        let s = Session::open(target, &self.opts).await?;
        sessions.insert(s.target.udid.clone(), s.clone());
        Ok(s)
    }

    async fn stop_playback(&self, udid: &str) {
        if let Some(p) = self.playback.lock().await.remove(udid) {
            p.abort.abort();
        }
    }

    /// Replaces any playback on this device with a new one that calls `step`
    /// once per second, sends the result to the device and records progress.
    /// `step` returns `None` when the run is over (the last position is held).
    async fn start_playback(
        self: &Arc<Self>,
        s: Session,
        spec: PlaySpec,
        mut step: impl FnMut(&mut PlayState) -> Option<Coord> + Send + 'static,
    ) -> u64 {
        let PlaySpec { kind, speed_mps, repeat, path, lap_m, start, interval } = spec;
        let udid = s.target.udid.clone();
        self.stop_playback(&udid).await;

        let id = self.next_playback_id.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(StdMutex::new(PlayState {
            position: start,
            heading_deg: 0.0,
            turn_rate_deg_s: 0.0,
            travelled_m: 0.0,
            laps_done: 0,
            updated: Instant::now(),
            paused: false,
            paused_since: None,
            paused_total: Duration::ZERO,
            steps_pending: 0,
        }));

        let wake = Arc::new(Notify::new());
        let (app, task_state, task_udid, task_wake) = (self.clone(), state.clone(), udid.clone(), wake.clone());
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    () = task_wake.notified() => {}
                }
                let next = {
                    let mut st = lock(&task_state);
                    if !st.should_advance() {
                        // Paused: hold still. The session's keepalive keeps the
                        // device at this position.
                        st.updated = Instant::now();
                        continue;
                    }
                    let c = step(&mut st);
                    if let Some(c) = c {
                        st.position = c;
                        st.updated = Instant::now();
                    }
                    c
                };
                let Some(c) = next else { return };
                if let Err(e) = s.set(c).await {
                    tracing::warn!("playback stopped: {e:#}");
                    return;
                }
                app.last.lock().await.insert(task_udid.clone(), c);
            }
        });

        let pb = Playback {
            id,
            kind,
            speed_mps,
            repeat,
            path,
            lap_m,
            interval,
            started: Instant::now(),
            state,
            abort: task.abort_handle(),
            wake,
        };
        self.playback.lock().await.insert(udid, pb);
        id
    }
}

// ---------- handlers ----------

#[derive(Serialize)]
struct DeviceRow {
    udid: String,
    transport: device::Transport,
    connected: bool,
    name: Option<String>,
    ios_version: Option<String>,
    location: Option<Coord>,
    playback: Option<PlayStatus>,
}

async fn api_devices(State(app): State<Shared>) -> ApiResult<Vec<DeviceRow>> {
    let targets =
        if app.selector.host.is_some() { vec![device::resolve(&app.selector).await?] } else { device::list().await? };
    let sessions = app.sessions.lock().await;
    let last = app.last.lock().await;
    let playback = app.playback.lock().await;
    let mut seen = std::collections::HashSet::new();
    let rows = targets
        .into_iter()
        .filter(|t| seen.insert(t.udid.clone()))
        .map(|t| {
            let s = sessions.get(&t.udid).filter(|s| s.is_alive());
            DeviceRow {
                connected: s.is_some(),
                name: s.and_then(|s| s.info.name.clone()),
                ios_version: s.and_then(|s| s.info.ios_version.clone()),
                location: last.get(&t.udid).copied(),
                playback: playback.get(&t.udid).map(Playback::status),
                udid: t.udid,
                transport: t.transport,
            }
        })
        .collect();
    Ok(Json(rows))
}

impl App {
    /// A provider for the requested (or only) device, without opening a spoofing session.
    async fn provider(&self, udid: Option<String>) -> Result<Box<dyn idevice::provider::IdeviceProvider>> {
        let mut sel = self.selector.clone();
        if udid.is_some() {
            sel.udid = udid;
        }
        device::resolve(&sel).await?.provider()
    }
}

/// Whether Developer Mode is on (read-only; needed before any spoofing works).
async fn api_devmode_status(State(app): State<Shared>, Query(q): Query<DeviceQuery>) -> ApiResult<serde_json::Value> {
    let provider = app.provider(q.udid).await?;
    let enabled = device::devmode(&*provider, device::DevmodeAction::Status).await?;
    Ok(Json(serde_json::json!({ "enabled": enabled })))
}

/// Makes the Developer Mode switch appear in the phone's Settings. Harmless:
/// it doesn't turn anything on; the user does that on the phone.
async fn api_devmode_reveal(State(app): State<Shared>, Json(q): Json<DeviceQuery>) -> ApiResult<serde_json::Value> {
    let provider = app.provider(q.udid).await?;
    device::devmode(&*provider, device::DevmodeAction::Reveal).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SetReq {
    udid: Option<String>,
    #[serde(flatten)]
    coord: Coord,
}

async fn api_set(State(app): State<Shared>, Json(req): Json<SetReq>) -> ApiResult<serde_json::Value> {
    let s = app.session(req.udid).await?;
    app.stop_playback(&s.target.udid).await;
    s.set(req.coord).await?;
    app.last.lock().await.insert(s.target.udid.clone(), req.coord);
    Ok(Json(serde_json::json!({ "ok": true, "udid": s.target.udid })))
}

async fn api_clear(State(app): State<Shared>, Json(q): Json<DeviceQuery>) -> ApiResult<serde_json::Value> {
    let s = app.session(q.udid).await?;
    app.stop_playback(&s.target.udid).await;
    s.clear().await?;
    app.last.lock().await.remove(&s.target.udid);
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn api_library(State(app): State<Shared>) -> ApiResult<Library> {
    Ok(Json(Library::load(&app.library_path)?))
}

/// Load -> mutate -> save the library under a lock, returning the new state.
async fn edit_library(app: &App, f: impl FnOnce(&mut Library) -> Result<()>) -> ApiResult<Library> {
    let _guard = app.library_lock.lock().await;
    let mut lib = Library::load(&app.library_path)?;
    f(&mut lib)?;
    lib.save(&app.library_path)?;
    Ok(Json(lib))
}

async fn api_preset_put(
    State(app): State<Shared>,
    Path(name): Path<String>,
    Json(c): Json<Coord>,
) -> ApiResult<Library> {
    edit_library(&app, |lib| lib.add_preset(&name, c)).await
}

async fn api_preset_remove(State(app): State<Shared>, Path(name): Path<String>) -> ApiResult<Library> {
    edit_library(&app, |lib| {
        lib.remove_preset(&name);
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
struct RouteBody {
    points: Vec<Coord>,
    #[serde(default)]
    closed: bool,
}

impl TryFrom<RouteBody> for SavedRoute {
    type Error = anyhow::Error;
    fn try_from(b: RouteBody) -> Result<Self> {
        SavedRoute::new(b.points, b.closed)
    }
}

async fn api_route_put(
    State(app): State<Shared>,
    Path(name): Path<String>,
    Json(body): Json<RouteBody>,
) -> ApiResult<Library> {
    let route = SavedRoute::try_from(body)?;
    edit_library(&app, |lib| lib.add_route(&name, route)).await
}

async fn api_route_remove(State(app): State<Shared>, Path(name): Path<String>) -> ApiResult<Library> {
    edit_library(&app, |lib| {
        lib.remove_route(&name);
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
struct PlayReq {
    udid: Option<String>,
    #[serde(flatten)]
    route: RouteBody,
    /// Metres per second.
    speed_mps: f64,
    #[serde(default)]
    r#loop: bool,
    /// Seconds between position updates.
    #[serde(default = "default_interval")]
    interval_s: f64,
}

fn default_interval() -> f64 {
    crate::route::DEFAULT_INTERVAL_S
}

async fn api_route_play(State(app): State<Shared>, Json(req): Json<PlayReq>) -> ApiResult<serde_json::Value> {
    let route = SavedRoute::try_from(req.route)?;
    let path = Arc::new(route.path());
    let interval = crate::route::update_interval(req.interval_s)?;
    let mut player = RoutePlayer::new(path.to_vec(), req.speed_mps, interval)?;
    let lap_m = player.total_distance_m();
    let s = app.session(req.udid).await?;
    let repeat = req.r#loop;
    let spec = PlaySpec {
        kind: PlayKind::Route,
        speed_mps: req.speed_mps,
        repeat,
        path: Some(path.clone()),
        lap_m,
        start: path[0],
        interval,
    };
    let id = app
        .start_playback(s, spec, move |st| {
            loop {
                if let Some(c) = player.next() {
                    st.travelled_m = player.travelled_m();
                    st.heading_deg = player.heading_deg();
                    return Some(c);
                }
                if !repeat {
                    return None;
                }
                player.reset();
                st.laps_done += 1;
            }
        })
        .await;
    Ok(Json(serde_json::json!({ "ok": true, "id": id, "distance_m": lap_m })))
}

fn default_turn_every() -> f64 {
    potter::DEFAULT_TURN_EVERY_S
}
fn default_max_turn() -> f64 {
    potter::DEFAULT_MAX_TURN_DEG
}

#[derive(Deserialize)]
struct PotterReq {
    udid: Option<String>,
    #[serde(flatten)]
    start: Coord,
    speed_mps: f64,
    #[serde(default = "default_turn_every")]
    turn_every_s: f64,
    #[serde(default = "default_max_turn")]
    max_turn_deg: f64,
    #[serde(default = "default_interval")]
    interval_s: f64,
}

async fn api_potter_start(State(app): State<Shared>, Json(req): Json<PotterReq>) -> ApiResult<serde_json::Value> {
    let interval = crate::route::update_interval(req.interval_s)?;
    let dt = interval.as_secs_f64();
    let mut walker = Potter::new_random(req.start, req.speed_mps, req.turn_every_s, req.max_turn_deg)?;
    let s = app.session(req.udid).await?;
    let potter_spec = PlaySpec {
        kind: PlayKind::Potter,
        speed_mps: req.speed_mps,
        repeat: true,
        path: None,
        lap_m: 0.0,
        start: req.start,
        interval,
    };
    let mut first = true;
    let id = app
        .start_playback(s, potter_spec, move |st| {
            // Start exactly where asked, then wander.
            let c = if std::mem::take(&mut first) {
                walker.position()
            } else {
                st.travelled_m += walker.speed_mps() * dt;
                walker.step(dt)
            };
            st.heading_deg = walker.heading_deg();
            st.turn_rate_deg_s = walker.turn_rate_deg_s();
            Some(c)
        })
        .await;
    Ok(Json(serde_json::json!({ "ok": true, "id": id })))
}

/// Stops a route/potter run, holding the device at its current position.
async fn api_playback_stop(State(app): State<Shared>, Json(q): Json<DeviceQuery>) -> ApiResult<serde_json::Value> {
    let udid = match q.udid {
        Some(u) => u,
        None => device::resolve(&app.selector).await?.udid,
    };
    app.stop_playback(&udid).await;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct PauseReq {
    udid: Option<String>,
    paused: bool,
}

impl App {
    /// Runs `f` on the live state of the device's current (unfinished) playback.
    async fn with_playback<T>(&self, udid: Option<String>, f: impl FnOnce(&mut PlayState) -> T) -> Result<T> {
        let udid = match udid {
            Some(u) => u,
            None => device::resolve(&self.selector).await?.udid,
        };
        let playback = self.playback.lock().await;
        let pb = playback.get(&udid).filter(|p| !p.abort.is_finished()).context("nothing is playing on this device")?;
        let out = f(&mut lock(&pb.state));
        // Let the run loop react now rather than on its next scheduled tick.
        pb.wake.notify_one();
        Ok(out)
    }
}

/// Pauses or resumes a route/potter run. While paused the device holds its position.
async fn api_playback_pause(State(app): State<Shared>, Json(req): Json<PauseReq>) -> ApiResult<serde_json::Value> {
    let pos = app
        .with_playback(req.udid, |st| {
            st.set_paused(req.paused);
            st.position
        })
        .await?;
    Ok(Json(serde_json::json!({ "ok": true, "paused": req.paused, "position": pos })))
}

/// While paused, advances exactly one tick (one second of travel), then holds again.
async fn api_playback_step(State(app): State<Shared>, Json(q): Json<DeviceQuery>) -> ApiResult<serde_json::Value> {
    app.with_playback(q.udid, |st| {
        if !st.paused {
            anyhow::bail!("pause first, then step");
        }
        st.steps_pending = (st.steps_pending + 1).min(60);
        Ok(())
    })
    .await??;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Serialize)]
struct PathResp {
    id: u64,
    path: Vec<Coord>,
}

/// The lap path of the device's current route run (fetched once per run by the UI,
/// so the progress marker can follow the exact line being played).
async fn api_playback_path(State(app): State<Shared>, Query(q): Query<DeviceQuery>) -> ApiResult<PathResp> {
    let udid = match q.udid {
        Some(u) => u,
        None => device::resolve(&app.selector).await?.udid,
    };
    let playback = app.playback.lock().await;
    let pb = playback.get(&udid).context("nothing is playing on this device")?;
    let path = pb.path.as_deref().context("this run has no fixed path")?.clone();
    Ok(Json(PathResp { id: pb.id, path }))
}

#[derive(Serialize)]
struct ImportResp {
    points: Vec<Coord>,
    closed: bool,
}

/// Parses an uploaded GPX file into planner points. A track that ends where
/// it started (within 5 m) comes back as a closed route.
async fn api_gpx_import(body: Bytes) -> ApiResult<ImportResp> {
    let mut points = parse_gpx(&body[..])?;
    if points.len() > crate::library::MAX_ROUTE_POINTS {
        return Err(anyhow::anyhow!(
            "GPX has {} points; the limit is {}",
            points.len(),
            crate::library::MAX_ROUTE_POINTS
        )
        .into());
    }
    let closed =
        points.len() > 2 && matches!((points.first(), points.last()), (Some(a), Some(b)) if a.distance_m(b) < 5.0);
    if closed {
        points.pop();
    }
    Ok(Json(ImportResp { points, closed }))
}

#[derive(Deserialize)]
struct ExportReq {
    name: String,
    #[serde(flatten)]
    route: RouteBody,
}

async fn api_gpx_export(Json(req): Json<ExportReq>) -> Result<Response, ApiError> {
    crate::library::validate_name(&req.name)?;
    let route = SavedRoute::try_from(req.route)?;
    let gpx = to_gpx(&req.name, &route.path())?;
    let mut r = gpx.into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/gpx+xml"));
    // `name` is validated to [A-Za-z0-9_-], so it's safe in a header.
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{}.gpx\"", req.name))?,
    );
    Ok(r)
}

/// Desktop: writes the GPX via a native Save dialog (webview downloads don't work there).
async fn api_gpx_save(State(app): State<Shared>, Json(req): Json<ExportReq>) -> ApiResult<serde_json::Value> {
    let saver = app.saver.clone().context("saving files isn't available here; use Export instead")?;
    crate::library::validate_name(&req.name)?;
    let route = SavedRoute::try_from(req.route)?;
    let gpx = to_gpx(&req.name, &route.path())?;
    let saved = saver(format!("{}.gpx", req.name), gpx).await?;
    Ok(Json(serde_json::json!({ "saved": saved.map(|p| p.display().to_string()) })))
}

#[derive(Serialize)]
struct EnvResp {
    desktop: bool,
    can_save: bool,
    tiles: crate::tiles::TileInfo,
}

/// What the page needs to know about where it's running.
async fn api_env(State(app): State<Shared>) -> Json<EnvResp> {
    Json(EnvResp {
        desktop: matches!(app.access, Access::Desktop),
        can_save: app.saver.is_some(),
        tiles: app.tiles.info(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn host_check_blocks_rebinding() {
        assert!(host_ok(&headers(&[("host", "127.0.0.1:8080")]), 8080));
        assert!(host_ok(&headers(&[("host", "localhost:8080")]), 8080));
        assert!(!host_ok(&headers(&[("host", "evil.example:8080")]), 8080));
        assert!(!host_ok(&headers(&[("host", "127.0.0.1:9999")]), 8080));
        assert!(!host_ok(&HeaderMap::new(), 8080));
    }

    #[test]
    fn origin_check() {
        assert!(origin_ok(&HeaderMap::new(), 1));
        assert!(origin_ok(&headers(&[("origin", "http://127.0.0.1:1")]), 1));
        assert!(!origin_ok(&headers(&[("origin", "https://evil.example")]), 1));
    }

    fn state() -> PlayState {
        PlayState {
            position: Coord::new(0.0, 0.0).unwrap(),
            heading_deg: 0.0,
            turn_rate_deg_s: 0.0,
            travelled_m: 0.0,
            laps_done: 0,
            updated: Instant::now(),
            paused: false,
            paused_since: None,
            paused_total: Duration::ZERO,
            steps_pending: 0,
        }
    }

    #[test]
    fn pause_holds_and_step_advances_once() {
        let mut st = state();
        assert!(st.should_advance());
        st.set_paused(true);
        assert!(!st.should_advance());
        st.steps_pending = 2;
        assert!(st.should_advance());
        assert!(st.should_advance());
        assert!(!st.should_advance());
        st.set_paused(false);
        assert!(st.should_advance());
    }

    #[test]
    fn paused_time_is_accumulated_and_resume_drops_pending_steps() {
        let mut st = state();
        st.set_paused(true);
        std::thread::sleep(Duration::from_millis(20));
        st.steps_pending = 3;
        st.set_paused(false);
        assert!(st.paused_for() >= Duration::from_millis(20));
        assert_eq!(st.steps_pending, 0);
        let frozen = st.paused_for();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(st.paused_for(), frozen, "running time must not count as paused");
    }

    #[test]
    fn tokens_are_random_and_long() {
        let (a, b) = (random_token().unwrap(), random_token().unwrap());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
