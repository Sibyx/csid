//! HTTP + WebSocket surface.
//!
//! One WebSocket carries the live analysis; a small REST surface carries the
//! few things that are not per-frame — what this node is, what it is running,
//! and what its journal says.
//!
//! ## Nothing here writes
//!
//! There is no route that mutates anything: no configuration editor, no unit
//! control, no export trigger, no session browser. That is a property of the
//! router rather than of a flag, which is the point — the console used to serve
//! all of those unauthenticated, with `--read-only` as the only thing between
//! the port and the radio, and the safe configuration was the one you had to
//! remember to ask for.
//!
//! An arm is authorised by merging a plan (IP-136), a session is read out of
//! the spool by the tools that own the archive, and configuration is Ansible's.
//! None of them wanted a text box on a lab network.
//!
//! It still has no authentication, and it is still a lab instrument: bind it to
//! loopback or a management VLAN. `--bind` defaults to loopback so the exposed
//! choice stays the explicit one. What has changed is what an exposed port can
//! do, which is now: look.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::analyze::ClientView;
use crate::console;
use crate::frame::ViewSettings;
use crate::pipeline::Pipeline;
use crate::state::Hub;

/// Everything a handler needs.
pub struct App {
    pub hub: Arc<Hub>,
    /// The running analyses, one per distinct view. See [`Pipeline`].
    pub pipeline: Pipeline,
    pub config_path: PathBuf,
    pub experiment_dir: PathBuf,
    /// The `csid` binary used for `doctor` — the CLI is the façade, so the
    /// console reports exactly what the operator would see on the shell.
    pub csid_bin: String,
    /// Default interface for `csid doctor`.
    pub interface: String,
}

pub type Shared = Arc<App>;

/// Build the router.
pub fn router(app: Shared) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(asset_js))
        .route("/plot.js", get(asset_plot))
        .route("/style.css", get(asset_css))
        .route("/ws", get(ws_upgrade))
        // nginx exposes only these assets and this privacy-filtered socket.
        .route("/public/", get(public_index))
        .route("/public/app.js", get(asset_js))
        .route("/public/plot.js", get(asset_plot))
        .route("/public/style.css", get(asset_css))
        .route("/public/ws", get(public_ws_upgrade))
        .route("/api/overview", get(overview))
        .route("/api/journal", get(journal))
        .route("/api/doctor", get(doctor))
        .route("/api/caps", get(caps))
        .with_state(app)
}

/// How long to keep retrying a bind that fails *only* because the address is
/// not on this host yet.
///
/// On the fleet the console binds the node's tailnet address, which tailscaled
/// configures asynchronously during boot. Losing that race is expected and
/// self-correcting; every other bind failure is a misconfiguration that waiting
/// cannot fix, so only this one is retried.
const BIND_WAIT: std::time::Duration = std::time::Duration::from_secs(180);

/// Bind, tolerating an address that has not appeared yet.
///
/// `EADDRNOTAVAIL` is the one bind error that means "not yet" rather than
/// "no". Anything else — the port is taken, the port is privileged — fails
/// immediately, because retrying it would turn a clear error into a three
/// minute silence.
async fn bind_when_available(bind: SocketAddr) -> Result<tokio::net::TcpListener> {
    let deadline = std::time::Instant::now() + BIND_WAIT;
    let mut last_warned: Option<std::time::Instant> = None;

    loop {
        match tokio::net::TcpListener::bind(bind).await {
            Ok(listener) => return Ok(listener),
            Err(e)
                if e.kind() == std::io::ErrorKind::AddrNotAvailable
                    && std::time::Instant::now() < deadline =>
            {
                // Say so periodically rather than once: a genuinely wrong
                // --bind looks exactly like a slow tailnet for as long as this
                // loop runs, and the operator should be able to tell from the
                // journal which one they are watching.
                let now = std::time::Instant::now();
                if last_warned.is_none_or(|t| now.duration_since(t).as_secs() >= 15) {
                    tracing::warn!(
                        %bind,
                        "address is not on this host yet — waiting for it to appear"
                    );
                    last_warned = Some(now);
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("binding {bind}")),
        }
    }
}

/// Serve the console.
pub async fn serve(app: Shared, bind: SocketAddr) -> Result<()> {
    let listener = bind_when_available(bind).await?;
    tracing::info!(%bind, "console listening (read-only, no authentication)");
    axum::serve(listener, router(app))
        .with_graceful_shutdown(shutdown())
        .await
        .context("serving HTTP")
}

async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
}

// -- static assets ------------------------------------------------------------

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const PLOT_JS: &str = include_str!("../ui/plot.js");
const STYLE_CSS: &str = include_str!("../ui/style.css");

fn asset(content_type: &'static str, body: impl IntoResponse) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            // The assets are baked into the binary, so a stale cache after an
            // upgrade would be confusing with no way for the operator to know.
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

async fn index() -> Response {
    asset("text/html; charset=utf-8", INDEX_HTML)
}
async fn public_index() -> Response {
    asset(
        "text/html; charset=utf-8",
        INDEX_HTML.replace(
            "<body>",
            "<body class=\"public-view\" data-public=\"true\">",
        ),
    )
}
async fn asset_js() -> Response {
    asset("text/javascript; charset=utf-8", APP_JS)
}
async fn asset_plot() -> Response {
    asset("text/javascript; charset=utf-8", PLOT_JS)
}
async fn asset_css() -> Response {
    asset("text/css; charset=utf-8", STYLE_CSS)
}

// -- the live socket ----------------------------------------------------------

async fn ws_upgrade(ws: WebSocketUpgrade, State(app): State<Shared>) -> Response {
    ws.max_message_size(1 << 20)
        .on_upgrade(move |socket| live(socket, app, false))
}

// A public audience must not create unbounded work on a capturing Pi.
static PUBLIC_CLIENTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

async fn public_ws_upgrade(ws: WebSocketUpgrade, State(app): State<Shared>) -> Response {
    let Ok(permit) = PUBLIC_CLIENTS.try_acquire() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Viewer capacity reached; retry shortly",
        )
            .into_response();
    };
    ws.max_message_size(4096)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            live(socket, app, true).await;
        })
}

/// One bounded, shared analysis for public viewers. Pause affects delivery
/// only; no browser can select an expensive new analysis or touch the radio.
///
/// 10 frames a second since 2026-12-07 (5 before). The analysis is shared, so
/// the rate costs one analysis per tick whatever the audience, and the
/// scattered-power series no longer travels on every frame.
fn public_settings(paused: bool) -> ViewSettings {
    ViewSettings {
        fps: 10.0,
        paused,
        ..ViewSettings::default()
    }
}

/// Project the wire header before any byte reaches a public socket. Keep the
/// numerical payload unchanged and re-pad JSON for the Float32Array alignment.
fn public_frame(bytes: &[u8]) -> Vec<u8> {
    use std::hash::BuildHasher;
    use std::sync::OnceLock;
    static ALIASES: OnceLock<std::collections::hash_map::RandomState> = OnceLock::new();
    let aliases = ALIASES.get_or_init(std::collections::hash_map::RandomState::new);
    let n = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    let mut h: serde_json::Value = serde_json::from_slice(&bytes[4..4 + n]).unwrap();
    // These fields originate outside the typed numerical analysis. Never
    // publish a config label, path, run identifier or arbitrary status string.
    for key in [
        "session_id",
        "run_id",
        "experiment",
        "state",
        "band",
        "yield_note",
    ] {
        h["capture"][key] = json!("");
    }
    h["stream"]["source"] = json!("live CSI");
    fn alias(v: &mut serde_json::Value, salt: &impl BuildHasher) {
        if let Some(s) = v.as_str() {
            *v = json!(format!("tx-{:016x}", salt.hash_one(s)));
        }
    }
    alias(&mut h["record"]["src_mac"], aliases);
    alias(&mut h["transmitter"]["selected"], aliases);
    for key in ["talkers", "transmitter", "scattered", "surround"] {
        let rows = match key {
            "transmitter" => &mut h[key]["available"],
            "scattered" | "surround" => &mut h[key]["links"],
            _ => &mut h[key],
        };
        if let Some(rows) = rows.as_array_mut() {
            for row in rows {
                alias(&mut row["mac"], aliases);
            }
        }
    }
    // A sensing setup's ids are the initiator's numbers. They identify a
    // measurement session of a peer, which is not the public's to correlate.
    for key in ["last_setup_id", "last_instance_id"] {
        h["labels"]["sensing"][key] = serde_json::Value::Null;
    }
    let mut header = serde_json::to_vec(&h).unwrap();
    while (header.len() + 4) % 4 != 0 {
        header.push(b' ');
    }
    let mut out = Vec::with_capacity(4 + header.len() + bytes.len() - 4 - n);
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&bytes[4 + n..]);
    out
}

/// One client's live session.
///
/// Settings are per-connection, so two browsers can watch different chains at
/// different frame rates off the same capture. Clients whose settings *agree*
/// now share one analysis: the windowed views are identical for both, and only
/// the waterfall — which follows each client's own cursor through the ring —
/// is drawn per connection. Changing a knob moves this client onto a different
/// shared analysis, starting one if it is the first to ask for that view.
async fn live(mut socket: WebSocket, app: Shared, public: bool) {
    let mut settings = if public {
        public_settings(false)
    } else {
        ViewSettings::default()
    };
    settings.sanitise();
    let mut client = ClientView::at_live_edge(&app.hub);
    let mut subscription = app.pipeline.subscribe(&settings);
    let mut ticker = tokio::time::interval(settings.interval());
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(20));

    // Tell the client what it is looking at before the first frame arrives.
    let hello = json!({
        "t": "hello",
        "source": if public { "live CSI" } else { &app.hub.source },
        "public": public,
        "csid_version": csid::VERSION,
        "csiscope_version": env!("CARGO_PKG_VERSION"),
        "settings": settings,
    });
    if socket
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                // Proxies otherwise close an idle or paused WebSocket after
                // their read timeout, discarding its analysis state.
                if !tokio::time::timeout(std::time::Duration::from_secs(5),
                    socket.send(Message::Ping(Vec::new().into()))).await
                    .is_ok_and(|r| r.is_ok()) { return; }
            }
            // A settings update: apply, acknowledge, retime.
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ViewSettings>(&text) {
                            Ok(mut next) => {
                                if public { next = public_settings(next.paused); }
                                next.sanitise();
                                let refps = (next.fps - settings.fps).abs() > f32::EPSILON;
                                // Anything that changes the numbers moves this
                                // client to a different shared analysis; a
                                // change of frame rate only retimes it.
                                let review = next.view_key() != settings.view_key();
                                settings = next;
                                if review {
                                    subscription = app.pipeline.subscribe(&settings);
                                }
                                if refps {
                                    subscription.set_fps(settings.fps);
                                    ticker = tokio::time::interval(settings.interval());
                                    ticker.set_missed_tick_behavior(
                                        tokio::time::MissedTickBehavior::Delay,
                                    );
                                }
                                let ack = json!({"t": "settings", "settings": settings});
                                if socket.send(Message::Text(ack.to_string().into())).await.is_err() {
                                    return;
                                }
                            }
                            Err(e) => {
                                let err = json!({"t": "error", "error": if public { "Invalid view settings".into() } else { e.to_string() }});
                                let _ = socket.send(Message::Text(err.to_string().into())).await;
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                    // Closed or errored.
                    _ => return,
                }
            }

            _ = ticker.tick() => {
                if settings.paused {
                    continue;
                }
                // The heavy work already happened on the shared task; all this
                // client owes is its own waterfall rows and the splice.
                let Some(shared) = subscription.latest() else {
                    continue;
                };
                let bytes = client.render(&app.hub, &shared);
                let bytes = if public { public_frame(bytes) } else { Vec::from(bytes) };
                if !tokio::time::timeout(std::time::Duration::from_secs(5),
                    socket.send(Message::Binary(bytes.into()))).await.is_ok_and(|r| r.is_ok()) {
                    return;
                }
            }
        }
    }
}

// -- REST ---------------------------------------------------------------------

/// A handler error rendered as JSON, so the UI can show the daemon's own words.
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

type ApiResult = std::result::Result<Json<serde_json::Value>, ApiError>;

async fn overview(State(app): State<Shared>) -> ApiResult {
    let global = csid::config::GlobalConfig::load(&app.config_path).unwrap_or_default();
    let exps = console::list_experiments(&app.experiment_dir);
    let units: Vec<_> = exps
        .iter()
        .map(|e| console::unit_status(&format!("csid@{}.service", e.name)))
        .collect();

    Ok(Json(json!({
        "csid_version": csid::VERSION,
        "csiscope_version": env!("CARGO_PKG_VERSION"),
        "source": app.hub.source,
        "config_path": app.config_path.display().to_string(),
        "experiment_dir": app.experiment_dir.display().to_string(),
        "interface": app.interface,
        "hostname": csid::util::run_opt("hostname", &[]),
        "kernel": csid::util::run_opt("uname", &["-r"]),
        "global": global,
        "experiments": exps,
        "units": units,
        "helpers": {
            "csid": std::path::Path::new(&app.csid_bin).exists()
                || which(&app.csid_bin).is_some(),
            "systemctl": which("systemctl").is_some(),
            "journalctl": which("journalctl").is_some(),
        },
    })))
}

/// Is a bare command name on PATH? Used to tell "unit is stopped" apart from
/// "this box has no systemd", which the console shows differently.
fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|p| p.join(bin))
        .find(|p| p.is_file())
}

#[derive(Deserialize)]
struct JournalQuery {
    unit: String,
    #[serde(default = "default_lines")]
    lines: usize,
}

fn default_lines() -> usize {
    200
}

async fn journal(Query(q): Query<JournalQuery>) -> ApiResult {
    Ok(Json(json!({"text": console::journal(&q.unit, q.lines)?})))
}

#[derive(Deserialize)]
struct DoctorQuery {
    interface: Option<String>,
}

async fn doctor(State(app): State<Shared>, Query(q): Query<DoctorQuery>) -> ApiResult {
    let iface = q.interface.unwrap_or_else(|| app.interface.clone());
    console::safe_name(&iface)?;
    let run = console::run(&app.csid_bin, &["doctor", "--interface", &iface]);
    Ok(Json(json!(run)))
}

async fn caps() -> ApiResult {
    // Computed in-process: the envelope is a compiled-in constant, and shelling
    // out for it would only add a way to fail.
    Ok(Json(json!(csid::caps::Envelope::default())))
}

#[cfg(test)]
mod tests {
    use super::{APP_JS, INDEX_HTML};

    #[test]
    fn public_projection_removes_identifiers_and_preserves_aligned_samples() {
        use serde_json::json;
        let mut h = serde_json::to_vec(&json!({
            "capture": {"session_id": "private-session", "run_id": "private-run",
                "experiment": "private-profile", "state": "private-state", "band": "5",
                "yield_note": "private-note", "records": 42},
            "stream": {"source": "/private/socket", "total": 42},
            "record": {"src_mac": "de:ad:be:ef:00:01"},
            "transmitter": {"selected": "de:ad:be:ef:00:01",
                "available": [{"mac": "de:ad:be:ef:00:01"}]},
            "talkers": [{"mac": "de:ad:be:ef:00:02"}], "n_f32": 2,
            "scattered": {"links": [{"mac": "de:ad:be:ef:00:01", "points": 3}]},
            "surround": {"links": [{"mac": "de:ad:be:ef:00:02", "points": 5}]},
            "labels": {"sensing": {"labelled": 4, "last_setup_id": 4242,
                "last_instance_id": 1717171717}}
        }))
        .unwrap();
        while (h.len() + 4) % 4 != 0 {
            h.push(b' ');
        }
        let mut bytes = (h.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(&h);
        let samples = [1.25f32.to_le_bytes(), (-2.5f32).to_le_bytes()].concat();
        bytes.extend_from_slice(&samples);
        let projected = super::public_frame(&bytes);
        assert_eq!(projected, super::public_frame(&bytes));
        let n = u32::from_le_bytes(projected[..4].try_into().unwrap()) as usize;
        assert_eq!((n + 4) % 4, 0);
        assert_eq!(&projected[n + 4..], samples);
        let text = std::str::from_utf8(&projected[4..n + 4]).unwrap();
        assert!(!text.contains("de:ad:be:ef"));
        assert!(!text.contains("private"));
        let v: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["record"]["src_mac"], v["transmitter"]["selected"]);
        assert_ne!(v["record"]["src_mac"], v["talkers"][0]["mac"]);
        assert_eq!(v["capture"]["records"], 42);
        // One transmitter keeps one alias across the panels that name it.
        assert_eq!(v["scattered"]["links"][0]["mac"], v["record"]["src_mac"]);
        assert_eq!(v["scattered"]["links"][0]["points"], 3);
        assert_eq!(v["surround"]["links"][0]["mac"], v["talkers"][0]["mac"]);
        assert_eq!(v["surround"]["links"][0]["points"], 5);
        assert!(!text.contains("4242") && !text.contains("1717171717"));
        assert_eq!(v["labels"]["sensing"]["labelled"], 4);
    }

    #[test]
    fn public_pause_cannot_fork_the_shared_analysis() {
        assert_eq!(
            super::public_settings(false).view_key(),
            super::public_settings(true).view_key()
        );
        assert_eq!(super::public_settings(false).fps, 10.0);
        assert!(!INDEX_HTML.contains("tab-help"));
    }

    /// Every element the console reaches for must exist in the page it serves.
    ///
    /// This is the one class of break that neither the compiler nor the Rust
    /// tests can see: the analysis can be perfect, the frame can carry every
    /// array, and a panel added to `app.js` with no `<figure>` behind it simply
    /// renders nothing — silently, in a lab, during a session that will not
    /// happen twice.
    ///
    /// The scan is deliberately dumb. It reads every `$('id')` literal out of
    /// the script and checks the markup declares it. A dynamic id would slip
    /// through, and there are none; if one is ever added, this test failing is
    /// the right way to find out.
    #[test]
    fn every_element_the_script_addresses_exists_in_the_page() {
        let mut missing: Vec<&str> = Vec::new();
        for (i, _) in APP_JS.match_indices("$('") {
            let rest = &APP_JS[i + 3..];
            let Some(end) = rest.find('\'') else { continue };
            let id = &rest[..end];
            // Template literals and anything non-literal are not ids.
            if id.is_empty() || id.contains('$') || id.contains('{') {
                continue;
            }
            let declared = INDEX_HTML.contains(&format!("id=\"{id}\""));
            if !declared && !missing.contains(&id) {
                missing.push(id);
            }
        }
        assert!(
            missing.is_empty(),
            "app.js addresses missing ids: {missing:?}"
        );
    }

    /// The panels the render loop draws into must have a canvas to draw on.
    ///
    /// `setupPanels` binds `el('canvas', $('p-<id>'))`, which throws on a
    /// `<figure>` that has none — and the render loop swallows the first throw
    /// into a single toast, so a missing canvas costs the whole frame.
    #[test]
    fn every_registered_panel_has_a_canvas() {
        let start = APP_JS
            .find("function setupPanels()")
            .expect("setupPanels must exist");
        // Exactly the ids in the registration list, not every string literal in
        // the function — `el('canvas', ...)` sits in there too.
        let list_at = start
            + APP_JS[start..]
                .find("for (const id of [")
                .expect("setupPanels must register its panels from one list");
        let open = list_at + "for (const id of [".len();
        let close = open + APP_JS[open..].find(']').expect("the list must close");
        let list = &APP_JS[open..close];

        // Split on the quote: the odd-numbered pieces are the quoted ids, the
        // even ones are the commas and whitespace between them.
        let mut checked = 0usize;
        for id in list.split('\'').skip(1).step_by(2) {
            let fig = format!("id=\"p-{id}\"");
            let Some(at) = INDEX_HTML.find(&fig) else {
                panic!("panel {id} is registered in setupPanels but has no <figure id=\"p-{id}\">");
            };
            let block_end = INDEX_HTML[at..]
                .find("</figure>")
                .expect("a panel must close");
            assert!(
                INDEX_HTML[at..at + block_end].contains("<canvas"),
                "panel {id} has no canvas to draw on"
            );
            checked += 1;
        }
        assert!(checked >= 12, "the scan found only {checked} panels");
    }

    /// A panel that draws must also explain itself. Every `<figure>` carries a
    /// title and a subtitle stating units or assumptions — the console's
    /// standing rule that an unlabelled axis is decoration, not an instrument.
    #[test]
    fn every_panel_states_what_it_shows() {
        for (i, _) in INDEX_HTML.match_indices("<figure class=\"panel") {
            let rest = &INDEX_HTML[i..];
            let end = rest.find("</figcaption>").unwrap_or(0);
            let cap = &rest[..end];
            assert!(cap.contains("class=\"title\""), "a panel has no title");
            assert!(cap.contains("class=\"sub\""), "a panel has no subtitle");
        }
    }
}
