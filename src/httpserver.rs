//! Optional HTTP API server (config `http:` section): lets other programs
//! consume the capture without touching BLE or the simulator protocol.
//!
//! Endpoints (all JSON, permissive CORS so browser dashboards work):
//!
//! - `GET /status` — readiness/connected snapshot: radar + sim bridge
//!   connection state, shot count, current club, SSE subscriber count.
//! - `GET /shots` — Server-Sent Events stream: an initial `status` event,
//!   then one `shot` event per completed shot (single-line JSON; units
//!   mph / yards / degrees / rpm, same vocabulary as the CSV export).
//! - `PUT /club` — select the radar club; body is JSON `{"club": "7i"}`
//!   or a bare club name. The command goes through the capture loop
//!   (the single BLE writer) as a DeviceSetting (0x6F) write; the reply
//!   carries the device-write result.
//!
//! Hand-rolled HTTP/1.1 (request line + headers + Content-Length body),
//! matching the project's no-framework style: one request per connection,
//! connection closed afterwards (curl / EventSource / browsers open a
//! fresh connection per request; SSE streams stay open).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::protocol;

/// How long `PUT /club` waits for the capture loop to confirm the BLE write.
const CLUB_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// SSE keep-alive comment cadence (keeps proxies from timing out the
/// stream and detects dead connections — a failed write ends it).
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);

/// Request limits (localhost API; generous but bounded).
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;

/// A club-selection command from the HTTP API into the capture loop (the
/// single BLE writer). The capture loop performs the DeviceSetting write
/// and answers through `reply`.
pub struct ClubCmd {
    pub id: u8,
    pub reply: oneshot::Sender<Result<(), String>>,
}

/// Shared state behind the HTTP endpoints. Cheap to access (atomics and
/// short-lock mutexes); the capture loop updates the connection/club
/// fields, HTTP handlers read them and submit [`ClubCmd`]s.
pub struct ServerState {
    pub started: Instant,
    pub device: String,
    pub radar_connected: AtomicBool,
    pub sim_enabled: bool,
    pub sim_addr: String,
    /// Shared with the simulator bridge task (kept in sync with its TCP
    /// connection state); read by `GET /status`.
    pub sim_connected: Arc<AtomicBool>,
    /// Completed shots this session (radar + demo).
    pub shots: AtomicU64,
    /// Club the radar believes is selected (`None` = never set).
    pub club: Mutex<Option<u8>>,
    pub sse_subs: AtomicUsize,
    /// Shot events for SSE subscribers (single-line JSON strings).
    pub shots_tx: broadcast::Sender<String>,
    /// Club commands into the capture loop.
    pub club_tx: mpsc::UnboundedSender<ClubCmd>,
    /// Launch angle assumed for misread shots (config
    /// `fallback_launch_angle_deg`).
    pub fallback_deg: f64,
}

impl ServerState {
    pub fn new(
        device: String,
        sim_enabled: bool,
        sim_addr: String,
        club_tx: mpsc::UnboundedSender<ClubCmd>,
        fallback_deg: f64,
    ) -> Arc<Self> {
        let (shots_tx, _) = broadcast::channel::<String>(64);
        Arc::new(Self {
            started: Instant::now(),
            device,
            radar_connected: AtomicBool::new(false),
            sim_enabled,
            sim_addr,
            sim_connected: Arc::new(AtomicBool::new(false)),
            shots: AtomicU64::new(0),
            club: Mutex::new(None),
            sse_subs: AtomicUsize::new(0),
            shots_tx,
            club_tx,
            fallback_deg,
        })
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// One SSE `shot` event: single-line JSON. Same units as the CSV export
/// and the simulator bridge (mph / yards / degrees / rpm). The launch
/// angle is the sim-facing value (the radar's unmeasured 115° sentinel
/// becomes the configured fallback — `fallback_deg`, same guard as the
/// bridge).
pub fn shot_event_json(
    shot_no: u64,
    d: &protocol::ShotData,
    club: Option<u8>,
    fallback_deg: f64,
) -> String {
    let mph = crate::openconnect::MPS_TO_MPH;
    let yd = crate::openconnect::M_TO_YARDS;
    let (vla, _) =
        crate::openconnect::sanitize_launch_angle(d.launch_angle_deg as f64, fallback_deg);
    let smash: Option<f64> = if d.club_speed_mps > 0.0 {
        Some(round2(d.ball_speed_mps as f64 / d.club_speed_mps as f64))
    } else {
        None
    };
    let v = json!({
        "shot": shot_no,
        "time": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "club": club.map(protocol::club_name),
        "ball_speed_mph": round1(d.ball_speed_mps as f64 * mph),
        "club_speed_mph": round1(d.club_speed_mps as f64 * mph),
        "smash_factor": smash,
        "launch_angle_deg": round1(vla),
        "launch_direction_deg": round1(d.launch_direction_deg as f64),
        "carry_yd": round1(d.carry_m as f64 * yd),
        "apex_yd": round1(d.apex_m as f64 * yd),
        "back_spin_rpm": d.back_spin_rpm,
        "side_spin_rpm": d.side_spin_rpm,
        "spin_axis_deg": round2(d.spin_axis_deg as f64),
        "attack_angle_deg": round2(d.attack_angle_deg as f64),
        "club_path_deg": round2(d.club_path_deg as f64),
    });
    serde_json::to_string(&v).unwrap_or_default()
}

/// `GET /status` payload — flat and jq-friendly.
pub fn status_json(st: &ServerState) -> Value {
    let club = match st.club.lock() {
        Ok(g) => g.map(protocol::club_name),
        Err(_) => None, // poisoned lock: report "no club" rather than panic
    };
    json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": st.started.elapsed().as_secs(),
        "radar_connected": st.radar_connected.load(Ordering::Relaxed),
        "device": st.device,
        "shots": st.shots.load(Ordering::Relaxed),
        "club": club,
        "sim_enabled": st.sim_enabled,
        "sim_connected": st.sim_enabled && st.sim_connected.load(Ordering::Relaxed),
        "sim_addr": if st.sim_enabled { Some(st.sim_addr.as_str()) } else { None },
        "sse_subscribers": st.sse_subs.load(Ordering::Relaxed),
        "fallback_launch_angle_deg": st.fallback_deg,
    })
}

// ------------------------------------------------------------------ request parsing

struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// Minimal HTTP/1.1 request reader: request line + headers up to the
/// blank line, then a Content-Length body. Query/fragment stripped from
/// the path.
async fn read_request<R: AsyncReadExt + Unpin>(rd: &mut BufReader<R>) -> Result<HttpRequest> {
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0usize;
    loop {
        let mut line = Vec::new();
        let n = rd.read_until(b'\n', &mut line).await?;
        if n == 0 {
            bail!("connection closed before the request headers finished");
        }
        total += line.len();
        if total > MAX_HEADER_BYTES || lines.len() >= 64 {
            bail!("request header block too large");
        }
        let s = String::from_utf8_lossy(&line)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        if s.is_empty() {
            break; // blank line: end of headers
        }
        lines.push(s);
    }
    let Some(request_line) = lines.first() else {
        bail!("empty request");
    };
    let mut it = request_line.split_whitespace();
    let method = it.next().unwrap_or("").to_ascii_uppercase();
    let target = it.next().unwrap_or("");
    if method.is_empty() || target.is_empty() {
        bail!("malformed request line: {request_line:?}");
    }
    let mut content_length = 0usize;
    for l in &lines[1..] {
        if let Some((k, v)) = l.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v
                    .trim()
                    .parse()
                    .with_context(|| format!("invalid Content-Length header: {v:?}"))?;
                if content_length > MAX_BODY_BYTES {
                    bail!("request body larger than {MAX_BODY_BYTES} bytes");
                }
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        rd.read_exact(&mut body).await?;
    }
    let path = target
        .split(['?', '#'])
        .next()
        .filter(|p| !p.is_empty())
        .unwrap_or("/")
        .to_string();
    Ok(HttpRequest { method, path, body })
}

// ------------------------------------------------------------------ responses

fn response_bytes(status: u16, reason: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 320);
    out.extend_from_slice(format!("HTTP/1.1 {status} {reason}\r\n").as_bytes());
    out.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
    out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    // Permissive CORS so browser dashboards can call the API directly.
    out.extend_from_slice(b"Access-Control-Allow-Origin: *\r\n");
    out.extend_from_slice(b"Access-Control-Allow-Methods: GET, PUT, OPTIONS\r\n");
    out.extend_from_slice(b"Access-Control-Allow-Headers: Content-Type\r\n");
    out.extend_from_slice(b"Access-Control-Max-Age: 86400\r\n");
    out.extend_from_slice(b"Connection: close\r\n");
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

fn json_bytes(status: u16, reason: &str, value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    response_bytes(status, reason, "application/json", &body)
}

/// `PUT /club`: body is JSON `{"club": "..."}` or a bare club name.
/// Validates the name, hands the id to the capture loop and waits for
/// the device-write result (503 if no capture loop is running).
async fn handle_club_set(body: &[u8], state: &ServerState) -> Vec<u8> {
    let trimmed = String::from_utf8_lossy(body).trim().to_string();
    let name: String = if trimmed.starts_with('{') {
        match serde_json::from_str::<Value>(&trimmed) {
            Ok(v) => v
                .get("club")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            Err(_) => String::new(),
        }
    } else {
        trimmed
    };
    if name.is_empty() {
        return json_bytes(
            400,
            "Bad Request",
            &json!({"ok": false, "error": "missing club — send {\"club\": \"7i\"} or a bare club name"}),
        );
    }
    let Some(id) = protocol::club_from_name(&name) else {
        return json_bytes(
            400,
            "Bad Request",
            &json!({"ok": false, "error": format!(
                "unknown club '{name}' — try: driver, 3w-7w, 3h-7h, 3i-9i, pw, gw, sw, lw, putter"
            )}),
        );
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if state
        .club_tx
        .send(ClubCmd { id, reply: reply_tx })
        .is_err()
    {
        return json_bytes(
            503,
            "Service Unavailable",
            &json!({"ok": false, "error": "radar not connected — club set needs the capture loop"}),
        );
    }
    match tokio::time::timeout(CLUB_REPLY_TIMEOUT, reply_rx).await {
        Ok(Ok(Ok(()))) => json_bytes(
            200,
            "OK",
            &json!({"ok": true, "club": protocol::club_name(id), "id": id}),
        ),
        Ok(Ok(Err(msg))) => json_bytes(
            500,
            "Internal Server Error",
            &json!({"ok": false, "error": msg}),
        ),
        Ok(Err(e)) => json_bytes(
            500,
            "Internal Server Error",
            &json!({"ok": false, "error": format!("capture loop dropped the club command: {e}")}),
        ),
        Err(_) => json_bytes(
            504,
            "Gateway Timeout",
            &json!({"ok": false, "error": format!(
                "radar did not confirm the club write within {}s",
                CLUB_REPLY_TIMEOUT.as_secs()
            )}),
        ),
    }
}

// ------------------------------------------------------------------ SSE

async fn write_sse_event<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    event: &str,
    data: &str,
) -> std::io::Result<()> {
    wr.write_all(format!("event: {event}\ndata: {data}\n\n").as_bytes())
        .await?;
    wr.flush().await
}

/// `GET /shots`: stream shot events until the client disconnects (write
/// error) or the broadcast channel closes.
async fn serve_sse<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    state: &ServerState,
    log: &Arc<crate::Logger>,
) {
    state.sse_subs.fetch_add(1, Ordering::Relaxed);
    let mut rx = state.shots_tx.subscribe();
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
    if wr.write_all(head).await.is_err() || wr.flush().await.is_err() {
        state.sse_subs.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    // Initial status event: subscribers learn the connection state at once.
    let _ = write_sse_event(wr, "status", &status_json(state).to_string()).await;
    let mut keepalive = tokio::time::interval(SSE_KEEPALIVE);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await; // first tick fires immediately; skip it
    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(data) => {
                        if write_sse_event(wr, "shot", &data).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        log.warn(&format!(
                            "HTTP SSE: subscriber lagged — {n} shot event(s) dropped"
                        ));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = keepalive.tick() => {
                // Comment line: keeps intermediaries from timing out and
                // detects dead connections (write error ends the stream).
                if wr.write_all(b": keepalive\n\n").await.is_err() || wr.flush().await.is_err() {
                    break;
                }
            }
        }
    }
    state.sse_subs.fetch_sub(1, Ordering::Relaxed);
    log.info("HTTP SSE: subscriber disconnected");
}

// ------------------------------------------------------------------ connection handling

async fn handle_connection(
    stream: tokio::net::TcpStream,
    state: Arc<ServerState>,
    log: Arc<crate::Logger>,
) {
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);
    let req = match read_request(&mut rd).await {
        Ok(r) => r,
        Err(e) => {
            let _ = wr
                .write_all(&json_bytes(
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": format!("{e:#}")}),
                ))
                .await;
            let _ = wr.shutdown().await;
            return;
        }
    };
    log.info(&format!("HTTP {} {}", req.method, req.path));

    match (req.method.as_str(), req.path.as_str()) {
        ("OPTIONS", _) => {
            // CORS preflight.
            let _ = wr
                .write_all(&response_bytes(204, "No Content", "text/plain", b""))
                .await;
        }
        ("GET", "/status") => {
            let _ = wr
                .write_all(&json_bytes(200, "OK", &status_json(&state)))
                .await;
        }
        ("GET", "/shots") => {
            serve_sse(&mut wr, &state, &log).await;
            return; // stream owns the connection until the client leaves
        }
        ("PUT", "/club") => {
            let resp = handle_club_set(&req.body, &state).await;
            let _ = wr.write_all(&resp).await;
        }
        (m, p @ ("/status" | "/shots" | "/club")) => {
            let want = if p == "/club" { "PUT" } else { "GET" };
            let _ = wr.write_all(&json_bytes(
                405,
                "Method Not Allowed",
                &json!({"ok": false, "error": format!("{m} {p} not allowed — use {want} {p}")}),
            ))
            .await;
        }
        (_, p) => {
            let _ = wr.write_all(&json_bytes(
                404,
                "Not Found",
                &json!({"ok": false, "error": format!(
                    "unknown endpoint '{p}' — try GET /status, GET /shots (SSE), PUT /club"
                )}),
            ))
            .await;
        }
    }
    let _ = wr.shutdown().await;
}

/// Accept loop: one task per connection. Runs until the listener errors.
pub async fn serve(listener: TcpListener, state: Arc<ServerState>, log: Arc<crate::Logger>) {
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let st = state.clone();
                let lg = log.clone();
                tokio::spawn(async move { handle_connection(stream, st, lg).await });
            }
            Err(e) => {
                log.warn(&format!("HTTP API: accept failed ({e:#}) — stopping"));
                break;
            }
        }
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    /// State with the club receiver already dropped (no capture loop):
    /// `PUT /club` must answer 503.
    fn state(device: &str) -> Arc<ServerState> {
        let (club_tx, club_rx) = mpsc::unbounded_channel();
        drop(club_rx);
        ServerState::new(
            device.to_string(),
            false,
            String::new(),
            club_tx,
            crate::openconnect::DEFAULT_LAUNCH_ANGLE_DEG,
        )
    }

    async fn read_headers<R: AsyncBufReadExt + Unpin>(rd: &mut R) -> String {
        let mut head = String::new();
        loop {
            let mut line = Vec::new();
            rd.read_until(b'\n', &mut line).await.unwrap();
            head.push_str(&String::from_utf8_lossy(&line));
            if line.is_empty() || line.iter().all(|c| *c == b'\r' || *c == b'\n') {
                break;
            }
        }
        head
    }

    /// Read until a blank line (SSE event terminator) or EOF.
    async fn read_event<R: AsyncBufReadExt + Unpin>(rd: &mut R) -> String {
        let mut chunk = String::new();
        loop {
            let mut tmp = [0u8; 512];
            let n = tokio::time::timeout(Duration::from_secs(5), rd.read(&mut tmp))
                .await
                .expect("SSE read timed out")
                .unwrap();
            if n == 0 {
                break;
            }
            chunk.push_str(&String::from_utf8_lossy(&tmp[..n]));
            if chunk.ends_with("\n\n") {
                break;
            }
        }
        chunk
    }

    #[test]
    fn shot_event_json_fields_and_units() {
        let d = crate::openconnect::demo_shot_data();
        let s = shot_event_json(1, &d, Some(protocol::CLUB_7_IRON), 10.0);
        assert!(!s.contains('\n'), "event data must be single-line");
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["shot"], 1);
        assert_eq!(v["club"], protocol::club_name(protocol::CLUB_7_IRON));
        // demo shot: 34.87 m/s = 78.0 mph; carry 73.70 m = 80.6 yd; launch 12.09°
        assert!((v["ball_speed_mph"].as_f64().unwrap() - 78.0).abs() < 0.05);
        assert!((v["carry_yd"].as_f64().unwrap() - 80.6).abs() < 0.05);
        assert!((v["launch_angle_deg"].as_f64().unwrap() - 12.1).abs() < 0.05);
        assert!((v["smash_factor"].as_f64().unwrap() - 1.36).abs() < 0.005);
        // sentinel launch → fallback; no club → null
        let mut d2 = crate::openconnect::demo_shot_data();
        d2.launch_angle_deg = 115.0;
        let v2: Value = serde_json::from_str(&shot_event_json(2, &d2, None, 10.0)).unwrap();
        assert_eq!(v2["launch_angle_deg"], 10.0);
        assert!(v2["club"].is_null());
        // the fallback itself is configurable
        let v2b: Value = serde_json::from_str(&shot_event_json(2, &d2, None, 15.5)).unwrap();
        assert_eq!(v2b["launch_angle_deg"], 15.5);
        // zero club speed → smash null (no division by zero)
        let mut d3 = crate::openconnect::demo_shot_data();
        d3.club_speed_mps = 0.0;
        let v3: Value = serde_json::from_str(&shot_event_json(3, &d3, None, 10.0)).unwrap();
        assert!(v3["smash_factor"].is_null());
    }

    #[test]
    fn status_json_shape() {
        let st = state("SC4PRO");
        st.radar_connected.store(true, Ordering::Relaxed);
        st.shots.store(3, Ordering::Relaxed);
        *st.club.lock().unwrap() = Some(protocol::CLUB_PW);
        let v = status_json(&st);
        assert_eq!(v["ok"], true);
        assert_eq!(v["radar_connected"], true);
        assert_eq!(v["shots"], 3);
        assert_eq!(v["club"], "PW");
        assert_eq!(v["device"], "SC4PRO");
        assert_eq!(v["sim_enabled"], false);
        assert_eq!(v["sim_connected"], false);
        assert!(v["sim_addr"].is_null());
        assert_eq!(v["fallback_launch_angle_deg"], 10.0);
        assert!(v["version"]
            .as_str()
            .unwrap()
            .starts_with(env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test]
    async fn read_request_parses_get_put_and_errors() {
        // PUT with a JSON body
        let raw = b"PUT /club HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{\"club\":\"7i\"}";
        let mut rd = BufReader::new(&raw[..]);
        let req = read_request(&mut rd).await.unwrap();
        assert_eq!(req.method, "PUT");
        assert_eq!(req.path, "/club");
        assert_eq!(req.body, b"{\"club\":\"7i\"}");

        // GET with query string → path stripped; no body
        let raw2 = b"GET /status?poll=1 HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut rd2 = BufReader::new(&raw2[..]);
        let req2 = read_request(&mut rd2).await.unwrap();
        assert_eq!(req2.method, "GET");
        assert_eq!(req2.path, "/status");
        assert!(req2.body.is_empty());

        // truncated headers → error
        let raw3 = b"GET /status";
        let mut rd3 = BufReader::new(&raw3[..]);
        assert!(read_request(&mut rd3).await.is_err());

        // oversized body → error
        let raw4 = format!(
            "PUT /club HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let mut rd4 = BufReader::new(raw4.as_bytes());
        assert!(read_request(&mut rd4).await.is_err());
    }

    #[tokio::test]
    async fn http_endpoints_end_to_end() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = state("SC4PRO");
        let log = Arc::new(crate::Logger::for_test());
        let st2 = st.clone();
        let lg = log.clone();
        tokio::spawn(async move { serve(listener, st2, lg).await });

        // GET /status → 200 JSON
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let (rd, _) = s.into_split();
        let mut rd = BufReader::new(rd);
        let head = read_headers(&mut rd).await;
        assert!(head.starts_with("HTTP/1.1 200 OK"), "got: {head}");
        assert!(head.contains("application/json"));
        assert!(head.contains("Access-Control-Allow-Origin: *"));
        let mut body = Vec::new();
        rd.read_to_end(&mut body).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["radar_connected"], false);

        // GET /shots → SSE: status event, then a shot event published later
        let mut s2 = TcpStream::connect(addr).await.unwrap();
        s2.write_all(b"GET /shots HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let (rd2, _) = s2.into_split();
        let mut rd2 = BufReader::new(rd2);
        let head2 = read_headers(&mut rd2).await;
        assert!(head2.starts_with("HTTP/1.1 200 OK"), "got: {head2}");
        assert!(head2.contains("text/event-stream"));
        let ev1 = read_event(&mut rd2).await;
        assert!(ev1.contains("event: status"), "got: {ev1}");
        let d = crate::openconnect::demo_shot_data();
        st.shots_tx
            .send(shot_event_json(1, &d, None, st.fallback_deg))
            .unwrap();
        let ev2 = read_event(&mut rd2).await;
        assert!(ev2.contains("event: shot"), "got: {ev2}");
        assert!(ev2.contains("ball_speed_mph"));
        // subscriber counted while connected
        let mut s3 = TcpStream::connect(addr).await.unwrap();
        s3.write_all(b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut body3 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), s3.read_to_end(&mut body3))
            .await
            .unwrap()
            .unwrap();
        let text3 = String::from_utf8_lossy(&body3);
        let json3 = text3
            .split_once("\r\n\r\n")
            .map(|(_, b)| b)
            .unwrap_or_default();
        let v3: Value = serde_json::from_slice(json3.as_bytes()).unwrap();
        assert_eq!(v3["sse_subscribers"], 1);

        // PUT /club without a capture loop → 503
        let mut s4 = TcpStream::connect(addr).await.unwrap();
        s4.write_all(b"PUT /club HTTP/1.1\r\nHost: x\r\nContent-Length: 13\r\n\r\n{\"club\":\"7i\"}")
            .await
            .unwrap();
        let mut body4 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), s4.read_to_end(&mut body4))
            .await
            .unwrap()
            .unwrap();
        let text4 = String::from_utf8_lossy(&body4);
        assert!(text4.starts_with("HTTP/1.1 503"), "got: {text4}");
        assert!(text4.contains("radar not connected"));

        // PUT /club with an unknown name → 400
        let mut s5 = TcpStream::connect(addr).await.unwrap();
        s5.write_all(b"PUT /club HTTP/1.1\r\nHost: x\r\nContent-Length: 14\r\n\r\n{\"club\":\"zzz\"}")
            .await
            .unwrap();
        let mut body5 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), s5.read_to_end(&mut body5))
            .await
            .unwrap()
            .unwrap();
        let text5 = String::from_utf8_lossy(&body5);
        assert!(text5.starts_with("HTTP/1.1 400"), "got: {text5}");
        assert!(text5.contains("unknown club"));

        // wrong method → 405; unknown path → 404
        let mut s6 = TcpStream::connect(addr).await.unwrap();
        s6.write_all(b"DELETE /club HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut body6 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), s6.read_to_end(&mut body6))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&body6).starts_with("HTTP/1.1 405"));

        let mut s7 = TcpStream::connect(addr).await.unwrap();
        s7.write_all(b"GET /nope HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut body7 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), s7.read_to_end(&mut body7))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&body7).starts_with("HTTP/1.1 404"));
    }
}