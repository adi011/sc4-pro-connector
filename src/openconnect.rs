//! GSPro Open Connect v1 simulator bridge.
//!
//! Forwards decoded SC4 Pro shots to a golf simulator over TCP using
//! newline-delimited JSON. The bridge is the TCP **client**; the simulator
//! listens (GSPro: `127.0.0.1:921`, Muni Golf: `127.0.0.1:9210` — both
//! verified live on 2026-12-19).
//!
//! Spec: https://gsprogolf.com/GSProConnectV1.html
//!
//! The bridge implements the official v1 spec (shot JSON, ready/heartbeat,
//! `201` player info with the standard club vocabulary), so it is not
//! sim-specific: the config file's `sim.host`/`sim.port` select the server
//! (Muni: 9210, GSPro: 921 — defaults in `sc4-capture.yaml`), and any Open
//! Connect server works (e.g. OpenGolfSim's Developer API on :3111).
//!
//! Wire behavior (probe-verified against Muni Golf, 2026-12-19):
//! - one JSON object per line (`\n` terminated);
//! - the simulator answers every message with `{"Code":200|201|5xx,"Message":…}`
//!   (200 = received, 201 = player information, 5xx = failure);
//! - a status message with `ContainsBallData:false` is accepted (no phantom
//!   shot is created).
//!
//! ⚠ Muni Golf caveat: its server can be very slow to answer (responses
//! observed ~6 s late) and the game process exited once after a burst
//! (ready+shot in the same ms) during testing on 2026-12-19. As a
//! precaution the bridge spaces ready→first-shot by 300 ms. Live-validated
//! the same day: Muni showed the bridge connected and rendered the demo
//! shot. If Muni misbehaves, try `sim.retry_secs: 10` (it is a single-connection
//! server).
//!
//! Units expected by Open Connect: **speeds mph, distances yards, spin rpm,
//! angles degrees** (confirmed against the DeepSwing implementation and the
//! official example). Sign convention: **+ is right** of the target line —
//! identical to the SC4 Pro's launchDirection/sideSpin signs, so those pass
//! through unchanged.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::protocol::ShotData;

pub const MPS_TO_MPH: f64 = 2.23694;
pub const M_TO_YARDS: f64 = 1.09361;

/// SC4 Pro "launch angle not measured" sentinel: when the launch sensor
/// fails the radar sends exactly 115.0f (`00 00 E6 42`) — observed live
/// 2026-12-24 (shots #2/#3); Muni simulated a backward-flying ball at that
/// angle. Anything outside a plausible golf range counts as not-measured and
/// is replaced with the configured fallback ([`DEFAULT_LAUNCH_ANGLE_DEG`]
/// unless `fallback_launch_angle_deg` overrides it) before forwarding (NaN
/// included). Shot data (carry, speeds, spin) stays intact — the shot is
/// still real, just missing one parameter.
///
/// The default fallback is deliberately **low** (10°): observed misreads
/// skew low, so a low launch angle is the safe assumption (user guidance,
/// 2026-12-24). Config `fallback_launch_angle_deg` changes it.
pub const VLA_MIN_DEG: f64 = -5.0;
pub const VLA_MAX_DEG: f64 = 60.0;
pub const DEFAULT_LAUNCH_ANGLE_DEG: f64 = 10.0;

/// True when the launch angle is implausible — i.e. the radar did not
/// measure it (the 115.0° sentinel, out of range, NaN). The "misread"
/// definition shared by the fallback substitution and the
/// `ignore_missing_launch_angle` filter.
pub fn launch_angle_implausible(vla_deg: f64) -> bool {
    !(vla_deg >= VLA_MIN_DEG && vla_deg <= VLA_MAX_DEG)
}

/// Returns `(angle, replaced)`: the launch angle to send, and whether it was
/// substituted (input implausible → `fallback_deg`).
pub fn sanitize_launch_angle(vla_deg: f64, fallback_deg: f64) -> (f64, bool) {
    if launch_angle_implausible(vla_deg) {
        (fallback_deg, true)
    } else {
        (vla_deg, false)
    }
}

pub const DEFAULT_DEVICE_ID: &str = "SC4Pro Bridge 1.0";

/// Heartbeat cadence for the simulator connection (Open Connect allows
/// heartbeats; keeps idle connections alive and proves the link is up).
const HEARTBEAT_SECS: u64 = 30;

fn round(v: f64, places: u32) -> f64 {
    let f = 10f64.powi(places as i32);
    (v * f).round() / f
}

/// Screen-verified synthetic shot (live test #4, 2026-12-19): ball 78.0 mph,
/// swing 57.3 mph, carry 73.7 m, launch 12.1°, dir +8.5°, spin 4500 rpm.
/// Used by unit tests and `--demo-shot` (simulator smoke test, no radar).
pub fn demo_shot_data() -> ShotData {
    ShotData {
        ball_speed_mps: 34.87, // 78.0 mph
        launch_angle_deg: 12.09,
        launch_direction_deg: 8.53,
        back_spin_rpm: 4500,
        side_spin_rpm: 41,
        spin_axis_deg: -0.52,
        attack_angle_deg: -3.14,
        club_path_deg: 1.27,
        club_speed_mps: 25.61, // 57.3 mph
        carry_m: 73.70,
        apex_m: 5.02,
    }
}

/// Synthetic shot presets for `--demo-shot` — deterministic, realistic
/// spread so multiple demo shots are visually distinguishable in the
/// simulator. Index cycles: 0 = 7-iron (screen-verified values above),
/// 1 = driver-ish, 2 = PW-ish.
pub fn demo_shot_data_variant(i: u32) -> ShotData {
    match i % 3 {
        1 => ShotData {
            ball_speed_mps: 38.0,
            launch_angle_deg: 13.5,
            launch_direction_deg: -2.0,
            back_spin_rpm: 2800,
            side_spin_rpm: -90,
            spin_axis_deg: 1.8,
            attack_angle_deg: -1.5,
            club_path_deg: 1.0,
            club_speed_mps: 30.0,
            carry_m: 120.0,
            apex_m: 18.0,
        },
        2 => ShotData {
            ball_speed_mps: 27.0,
            launch_angle_deg: 22.0,
            launch_direction_deg: 3.5,
            back_spin_rpm: 6500,
            side_spin_rpm: 350,
            spin_axis_deg: -3.0,
            attack_angle_deg: -8.0,
            club_path_deg: -1.5,
            club_speed_mps: 19.0,
            carry_m: 45.0,
            apex_m: 8.0,
        },
        _ => demo_shot_data(),
    }
}

/// Build the Open Connect shot JSON for one completed SC4 Pro shot.
/// `shot_no` is the LM-side auto-increment counter (starts at 1).
pub fn build_shot_json(shot_no: u32, d: &ShotData, device_id: &str) -> Value {
    let total_spin =
        ((d.back_spin_rpm as f64).powi(2) + (d.side_spin_rpm as f64).powi(2)).sqrt();
    json!({
        "DeviceID": device_id,
        "Units": "Yards",
        "ShotNumber": shot_no,
        "APIversion": "1",
        "BallData": {
            "Speed": round(d.ball_speed_mps as f64 * MPS_TO_MPH, 1),
            "SpinAxis": round(d.spin_axis_deg as f64, 2),
            "TotalSpin": round(total_spin, 1),
            "BackSpin": d.back_spin_rpm,
            "SideSpin": d.side_spin_rpm,
            "HLA": round(d.launch_direction_deg as f64, 2),
            "VLA": round(d.launch_angle_deg as f64, 2),
            "CarryDistance": round(d.carry_m as f64 * M_TO_YARDS, 1),
        },
        "ClubData": {
            "Speed": round(d.club_speed_mps as f64 * MPS_TO_MPH, 1),
            "AngleOfAttack": round(d.attack_angle_deg as f64, 2),
            "Path": round(d.club_path_deg as f64, 2),
        },
        "ShotDataOptions": {
            "ContainsBallData": true,
            "ContainsClubData": true,
            "LaunchMonitorIsReady": true,
            "LaunchMonitorBallDetected": true,
            "IsHeartBeat": false,
        }
    })
}

/// Status message (no ball data): shared shape for ready pings and heartbeats.
fn build_status_json(device_id: &str, shot_no: u32, heartbeat: bool) -> Value {
    json!({
        "DeviceID": device_id,
        "Units": "Yards",
        "ShotNumber": shot_no,
        "APIversion": "1",
        "ShotDataOptions": {
            "ContainsBallData": false,
            "ContainsClubData": false,
            "LaunchMonitorIsReady": true,
            "LaunchMonitorBallDetected": false,
            "IsHeartBeat": heartbeat,
        }
    })
}

/// "Ready" ping sent on (re)connect: no ball data, so the simulator will not
/// count it as a shot (probe-verified against Muni).
pub fn build_ready_json(device_id: &str, shot_no: u32) -> Value {
    build_status_json(device_id, shot_no, false)
}

/// Heartbeat sent every [`HEARTBEAT_SECS`] while connected.
pub fn build_heartbeat_json(device_id: &str, shot_no: u32) -> Value {
    build_status_json(device_id, shot_no, true)
}

/// Commands from the capture loop into the bridge task.
pub enum BridgeMsg {
    Shot(ShotData),
}

/// Events from the simulator into the capture loop (parsed from response
/// messages on the Open Connect socket).
#[derive(Debug, PartialEq)]
pub enum SimEvent {
    /// `Code:201` player information — the simulator's current club
    /// (Open Connect codes: DR, W2-W7, H2-H7, I1-I9, PW, GW, SW, LW, PT;
    /// see [`crate::protocol::club_from_sim_code`]). The radar is told about
    /// club changes via a DeviceSetting (0x6F) write.
    PlayerClub(String),
    /// `Code:200` acknowledgement ("Shot received successfully"). The
    /// capture loop ignores it (the reader already logs it); demo mode uses
    /// it to know the simulator answered.
    ShotAck,
}

/// Owns the TCP connection to the simulator and the shot counter. Runs as a
/// spawned task; the capture loop feeds it through `tx`. Reconnects
/// automatically (every `retry` while idle / on write failure).
pub struct Bridge {
    addr: String,
    device_id: String,
    retry: Duration,
    /// Launch angle assumed for misread shots (config
    /// `fallback_launch_angle_deg`; default [`DEFAULT_LAUNCH_ANGLE_DEG`]).
    fallback_deg: f64,
}

impl Bridge {
    pub fn new(
        addr: impl Into<String>,
        device_id: impl Into<String>,
        retry: Duration,
        fallback_deg: f64,
    ) -> Self {
        Self {
            addr: addr.into(),
            device_id: device_id.into(),
            retry,
            fallback_deg,
        }
    }

    /// Spawn the bridge task. Returns the sender used to forward shots.
    /// `sim_tx` (when present) carries simulator-originated events (201
    /// player info) back to the capture loop. `sim_connected` (when
    /// present) is an atomic flag kept in sync with the TCP connection
    /// state, read by the HTTP API's `GET /status`.
    pub fn spawn(
        self,
        log: Arc<crate::Logger>,
        sim_tx: Option<mpsc::Sender<SimEvent>>,
        sim_connected: Option<Arc<AtomicBool>>,
    ) -> mpsc::Sender<BridgeMsg> {
        let (tx, rx) = mpsc::channel::<BridgeMsg>(64);
        tokio::spawn(self.run(rx, log, sim_tx, sim_connected));
        tx
    }

    async fn run(
        self,
        mut rx: mpsc::Receiver<BridgeMsg>,
        log: Arc<crate::Logger>,
        sim_tx: Option<mpsc::Sender<SimEvent>>,
        sim_connected: Option<Arc<AtomicBool>>,
    ) {
        let set_conn_flag = |up: bool| {
            if let Some(f) = &sim_connected {
                f.store(up, Ordering::Relaxed);
            }
        };
        let mut conn: Option<Conn> = None;
        let mut shot_no: u32 = 0;
        let mut retry_ticker = tokio::time::interval(self.retry);
        retry_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // First heartbeat fires one full period out (connection is fresh anyway).
        let mut hb_ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(HEARTBEAT_SECS),
            Duration::from_secs(HEARTBEAT_SECS),
        );
        hb_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut down_warned = false;

        loop {
            tokio::select! {
                // Idle (re)connect attempt.
                _ = retry_ticker.tick() => {
                    if conn.is_none() {
                        match self.connect(&mut conn, &log, &sim_tx).await {
                            Ok(()) => {
                                down_warned = false;
                                set_conn_flag(true);
                            }
                            Err(e) if !down_warned => {
                                log.warn(&format!(
                                    "Open Connect: cannot reach {} — {e:#} \
                                     (retrying every {:.0}s)",
                                    self.addr,
                                    self.retry.as_secs_f64()
                                ));
                                down_warned = true;
                            }
                            Err(_) => {} // already warned; stay quiet until state changes
                        }
                    }
                }
                // Heartbeat while connected.
                _ = hb_ticker.tick() => {
                    if let Some(c) = conn.as_mut() {
                        let v = build_heartbeat_json(&self.device_id, shot_no);
                        if let Err(e) = c.send(&v).await {
                            log.warn(&format!(
                                "Open Connect: heartbeat failed ({e:#}) — dropping connection"
                            ));
                            conn = None;
                            down_warned = false;
                            set_conn_flag(false);
                        }
                    }
                }
                msg = rx.recv() => {
                    let Some(msg) = msg else { break }; // capture loop ended
                    match msg {
                        BridgeMsg::Shot(mut d) => {
                            shot_no += 1;
                            // Radar sentinel guard: an unmeasured launch angle
                            // (115.0f on the SC4 Pro) makes sims fly the ball
                            // backward — substitute the configured fallback.
                            let (vla, replaced) =
                                sanitize_launch_angle(d.launch_angle_deg as f64, self.fallback_deg);
                            if replaced {
                                log.warn(&format!(
                                    "launch angle {:.1}° implausible (radar did not measure \
                                     it; SC4 Pro sentinel is 115.0°) — forwarding {:.1}° instead",
                                    d.launch_angle_deg, self.fallback_deg
                                ));
                                d.launch_angle_deg = vla as f32;
                            }
                            // Ensure connection (first shot may arrive before
                            // the idle-connect fired).
                            let fresh_connect = conn.is_none();
                            if fresh_connect
                                && self.connect(&mut conn, &log, &sim_tx).await.is_err()
                            {
                                log.warn(&format!(
                                    "Open Connect: shot #{shot_no} NOT forwarded — \
                                     cannot reach {}",
                                    self.addr
                                ));
                                continue;
                            }
                            if fresh_connect {
                                set_conn_flag(true);
                            }
                            // Precaution: Muni Golf's server was observed to
                            // stall once when a ready ping and a shot arrived
                            // back-to-back in one burst (2026-12-19). Only
                            // shot #1 can hit this path (later shots are
                            // seconds apart), but space it anyway.
                            if fresh_connect {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                            }
                            let v = build_shot_json(shot_no, &d, &self.device_id);
                            match conn.as_mut().unwrap().send(&v).await {
                                Ok(()) => log.tx(&format!(
                                    "Open Connect TX shot #{shot_no}: {}",
                                    serde_json::to_string(&v).unwrap_or_default()
                                )),
                                Err(e) => {
                                    log.warn(&format!(
                                        "Open Connect: send failed ({e:#}) — \
                                         dropping connection, will retry"
                                    ));
                                    conn = None;
                                    down_warned = false;
                                    set_conn_flag(false);
                                }
                            }
                        }
                    }
                }
            }
        }
        log.info("Open Connect: bridge task exiting");
    }

    /// Connect to the simulator, announce readiness, store the connection.
    async fn connect(
        &self,
        conn: &mut Option<Conn>,
        log: &Arc<crate::Logger>,
        sim_tx: &Option<mpsc::Sender<SimEvent>>,
    ) -> Result<()> {
        let mut c = Conn::connect(&self.addr, log.clone(), sim_tx.clone()).await?;
        let ready = build_ready_json(&self.device_id, 0);
        c.send(&ready).await?;
        log.info(&format!(
            "Open Connect: connected to {} as '{}' — ready sent",
            self.addr, self.device_id
        ));
        *conn = Some(c);
        Ok(())
    }
}

/// One live TCP connection: write half + a spawned response-reader task.
struct Conn {
    writer: WriteHalf<TcpStream>,
    reader: JoinHandle<()>,
}

impl Conn {
    async fn connect(
        addr: &str,
        log: Arc<crate::Logger>,
        sim_tx: Option<mpsc::Sender<SimEvent>>,
    ) -> Result<Conn> {
        let stream = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr))
            .await
            .context("connect timeout (3s)")?
            .with_context(|| format!("connect to {addr} failed"))?;
        stream.set_nodelay(true).ok();
        let (rd, wr) = tokio::io::split(stream);
        let reader = tokio::spawn(read_responses(BufReader::new(rd), log, sim_tx));
        Ok(Conn {
            writer: wr,
            reader,
        })
    }

    async fn send(&mut self, v: &Value) -> Result<()> {
        let mut s = serde_json::to_string(v)?;
        s.push('\n');
        self.writer.write_all(s.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Kill the response reader when the connection is replaced/closed.
        self.reader.abort();
    }
}

/// Read simulator responses and log them. Exits on EOF/error; the bridge
/// reconnects on the next failure.
///
/// Response framing is NOT reliable: GSPro is documented to pack several
/// objects into one TCP segment, and Muni Golf (observed 2026-12-19, range
/// session) sent its entire response batch as one concatenated blob with no
/// newlines at all, ~40 s late. So instead of reading lines, accumulate raw
/// bytes and extract every complete top-level JSON object as it arrives.
async fn read_responses(
    mut reader: BufReader<ReadHalf<TcpStream>>,
    log: Arc<crate::Logger>,
    sim_tx: Option<mpsc::Sender<SimEvent>>,
) {
    let mut buf = String::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                // EOF: flush anything left over (a sim may close without a
                // trailing delimiter).
                let t = buf.trim();
                if !t.is_empty() {
                    log.rx(&format!("Open Connect RX (final fragment): {t}"));
                }
                log.warn("Open Connect: simulator closed the connection");
                break;
            }
            Ok(n) => {
                buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                extract_objects(&mut buf, &log, &sim_tx);
                if buf.len() > 64 * 1024 {
                    // Runaway guard: no complete object in 64 KB — dump and
                    // reset rather than grow forever.
                    log.warn(&format!(
                        "Open Connect RX buffer overflow ({} B) — dumping",
                        buf.len()
                    ));
                    log.rx(&format!("Open Connect RX raw: {}", buf.trim()));
                    buf.clear();
                }
            }
            Err(e) => {
                log.warn(&format!("Open Connect: response reader stopped: {e}"));
                break;
            }
        }
    }
}

/// Extract and handle every complete top-level JSON object in `buf`, leaving
/// any incomplete tail buffered for the next read. Text outside objects is
/// logged as non-JSON and dropped.
fn extract_objects(
    buf: &mut String,
    log: &crate::Logger,
    sim_tx: &Option<mpsc::Sender<SimEvent>>,
) {
    loop {
        let Some(start) = buf.find('{') else {
            // No object start anywhere: whatever is here can never become one.
            let t = buf.trim();
            if !t.is_empty() {
                log.rx(&format!("Open Connect RX non-JSON: {t}"));
            }
            buf.clear();
            return;
        };
        if start > 0 {
            let pre = buf[..start].trim();
            if !pre.is_empty() {
                log.rx(&format!("Open Connect RX non-JSON: {pre}"));
            }
            buf.drain(..start);
            continue;
        }
        // buf starts with '{': find the matching close brace.
        match object_end(buf) {
            Some(end) => {
                let obj = buf[..=end].to_string();
                buf.drain(..=end);
                match serde_json::from_str::<Value>(&obj) {
                    Ok(v) => handle_sim_response(&v, log, sim_tx),
                    Err(e) => log.rx(&format!(
                        "Open Connect RX parse error: {e} — raw: {obj}"
                    )),
                }
            }
            None => return, // incomplete object — wait for more bytes
        }
    }
}

/// Byte index of the `}` closing the top-level object that starts at `s[0]`,
/// or `None` if it is not closed yet. String literals and escapes are
/// respected (braces inside strings do not count).
fn object_end(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, c) in s.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else {
            match c {
                '"' => in_str = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Log one simulator message; forward 201 player-info clubs to the capture
/// loop (which applies them to the radar as DeviceSetting writes).
fn handle_sim_response(
    v: &Value,
    log: &crate::Logger,
    sim_tx: &Option<mpsc::Sender<SimEvent>>,
) {
    let code = v.get("Code").and_then(|c| c.as_i64()).unwrap_or(-1);
    let msg = v
        .get("Message")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    match code {
        200 => {
            log.rx(&format!("Open Connect RX 200: {msg}"));
            if let Some(tx) = sim_tx {
                let _ = tx.try_send(SimEvent::ShotAck);
            }
        }
        201 => {
            let player = v.pointer("/Player");
            let club = player
                .and_then(|p| p.get("Club"))
                .and_then(|c| c.as_str())
                .map(str::to_string);
            let handed = player
                .and_then(|p| p.get("Handed"))
                .and_then(|h| h.as_str())
                .map(str::to_string);
            let dist = player
                .and_then(|p| p.get("DistanceToTarget"))
                .and_then(|d| d.as_f64());
            log.rx(&format!(
                "Open Connect RX 201 (player info): club={:?} handed={:?} distance_to_target={:?}",
                club, handed, dist
            ));
            if let (Some(tx), Some(club)) = (sim_tx, club) {
                // Non-blocking: a full/closed queue must never stall the reader.
                let _ = tx.try_send(SimEvent::PlayerClub(club));
            }
        }
        _ => log.warn(&format!("Open Connect RX {code}: {msg} ({v})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shot_json_matches_open_connect_expectations() {
        let v = build_shot_json(7, &demo_shot_data(), DEFAULT_DEVICE_ID);
        assert_eq!(v["APIversion"], "1");
        assert_eq!(v["Units"], "Yards");
        assert_eq!(v["ShotNumber"], 7);
        assert_eq!(v["DeviceID"], DEFAULT_DEVICE_ID);
        let b = &v["BallData"];
        // 34.87 m/s -> 78.0 mph
        assert!(
            (b["Speed"].as_f64().unwrap() - 78.0).abs() < 0.15,
            "Speed={}",
            b["Speed"]
        );
        // 73.70 m -> 80.6 yards
        assert!(
            (b["CarryDistance"].as_f64().unwrap() - 80.6).abs() < 0.2,
            "Carry={}",
            b["CarryDistance"]
        );
        assert!((b["HLA"].as_f64().unwrap() - 8.53).abs() < 0.01);
        assert!((b["VLA"].as_f64().unwrap() - 12.09).abs() < 0.01);
        assert_eq!(b["BackSpin"], 4500);
        assert_eq!(b["SideSpin"], 41);
        // total = hypot(4500, 41) ≈ 4500.2
        assert!((b["TotalSpin"].as_f64().unwrap() - 4500.2).abs() < 0.5);
        let c = &v["ClubData"];
        // 25.61 m/s -> 57.3 mph
        assert!(
            (c["Speed"].as_f64().unwrap() - 57.3).abs() < 0.15,
            "ClubSpeed={}",
            c["Speed"]
        );
        assert!(v["ShotDataOptions"]["ContainsBallData"].as_bool().unwrap());
        assert!(v["ShotDataOptions"]["ContainsClubData"].as_bool().unwrap());
        assert!(!v["ShotDataOptions"]["IsHeartBeat"].as_bool().unwrap());
    }

    #[test]
    fn launch_angle_sentinel_is_replaced() {
        // Plausible angles pass through unchanged (bounds inclusive),
        // regardless of the configured fallback.
        assert_eq!(sanitize_launch_angle(19.14, 10.0), (19.14, false));
        assert_eq!(sanitize_launch_angle(0.0, 10.0), (0.0, false));
        assert_eq!(sanitize_launch_angle(VLA_MIN_DEG, 10.0), (VLA_MIN_DEG, false));
        assert_eq!(sanitize_launch_angle(VLA_MAX_DEG, 10.0), (VLA_MAX_DEG, false));
        // The SC4 Pro "not measured" sentinel (live-observed 2026-12-24).
        assert_eq!(sanitize_launch_angle(115.0, 10.0), (10.0, true));
        assert_eq!(
            sanitize_launch_angle(115.0, DEFAULT_LAUNCH_ANGLE_DEG),
            (DEFAULT_LAUNCH_ANGLE_DEG, true)
        );
        // Out-of-range and NaN are replaced too.
        assert_eq!(sanitize_launch_angle(60.5, 10.0), (10.0, true));
        assert_eq!(sanitize_launch_angle(-5.5, 10.0), (10.0, true));
        assert!(sanitize_launch_angle(f64::NAN, 10.0).1);
        // The fallback itself is configurable (`fallback_launch_angle_deg`).
        assert_eq!(sanitize_launch_angle(115.0, 15.5), (15.5, true));
        assert_eq!(sanitize_launch_angle(f64::NAN, 0.0), (0.0, true));
    }

    #[test]
    fn shot_json_is_single_line_and_roundtrips() {
        let v = build_shot_json(1, &demo_shot_data(), "Test LM");
        let s = serde_json::to_string(&v).unwrap();
        assert!(!s.contains('\n'), "JSON must be one line for TCP framing");
        let back: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn status_jsons_have_no_ball_data() {
        let ready = build_ready_json("Test LM", 0);
        assert!(!ready["ShotDataOptions"]["ContainsBallData"].as_bool().unwrap());
        assert!(ready["ShotDataOptions"]["LaunchMonitorIsReady"].as_bool().unwrap());
        assert!(!ready["ShotDataOptions"]["IsHeartBeat"].as_bool().unwrap());
        assert!(ready.get("BallData").is_none());

        let hb = build_heartbeat_json("Test LM", 3);
        assert!(!hb["ShotDataOptions"]["ContainsBallData"].as_bool().unwrap());
        assert!(hb["ShotDataOptions"]["IsHeartBeat"].as_bool().unwrap());
        assert_eq!(hb["ShotNumber"], 3);
    }

    #[test]
    fn demo_variants_cycle_and_differ() {
        let a = demo_shot_data_variant(0);
        let b = demo_shot_data_variant(1);
        let c = demo_shot_data_variant(2);
        let d = demo_shot_data_variant(3);
        assert_eq!(a, demo_shot_data()); // variant 0 == screen-verified base
        assert_eq!(a, d); // cycles mod 3
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        // All variants produce sane Open Connect JSON.
        for i in 0..6 {
            let v = build_shot_json(i + 1, &demo_shot_data_variant(i), "T");
            assert!(v["BallData"]["Speed"].as_f64().unwrap() > 0.0);
            assert!(v["BallData"]["CarryDistance"].as_f64().unwrap() > 0.0);
        }
    }

    #[test]
    fn response_extraction_handles_concatenated_and_split_objects() {
        let log = crate::Logger::for_test();
        let (tx, mut rx) = mpsc::channel::<SimEvent>(16);

        // 1. Muni's actual 2026-12-19 behaviour: whole response batch as one
        //    blob, no newlines, 200s and 201s interleaved.
        let blob = r#"{"Code":200,"Message":"Shot received successfully"}{"Code":201,"Message":"Muni Golf Player Information","Player":{"Handed":"RH","Club":"I7","Surface":"Tee","DistanceToTarget":150}}{"Code":200,"Message":"Shot received successfully"}{"Code":200,"Message":"Shot received successfully"}{"Code":200,"Message":"Shot received successfully"}{"Code":201,"Message":"Muni Golf Player Information","Player":{"Handed":"RH","Club":"I7","Surface":"Tee","DistanceToTarget":150}}"#;
        let mut buf = blob.to_string();
        extract_objects(&mut buf, &log, &Some(tx.clone()));
        assert!(buf.is_empty(), "blob must be fully consumed, got: {buf}");
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        assert_eq!(
            events,
            vec![
                SimEvent::ShotAck,
                SimEvent::PlayerClub("I7".into()),
                SimEvent::ShotAck,
                SimEvent::ShotAck,
                SimEvent::ShotAck,
                SimEvent::PlayerClub("I7".into()),
            ]
        );

        // 2. Newline-delimited (GSPro style) still works.
        let mut buf = "{\"Code\":200,\"Message\":\"ok\"}\n".to_string();
        extract_objects(&mut buf, &log, &Some(tx.clone()));
        assert!(buf.is_empty());
        assert!(matches!(rx.try_recv(), Ok(SimEvent::ShotAck)));

        // 3. One object split across two reads: incomplete tail stays buffered.
        let mut buf = String::new();
        extract_objects(&mut buf, &log, &Some(tx.clone()));
        assert!(buf.is_empty());
        buf.push_str(r#"{"Code":201,"Player":{"Cl"#);
        extract_objects(&mut buf, &log, &Some(tx.clone()));
        assert_eq!(buf, r#"{"Code":201,"Player":{"Cl"#, "must stay buffered");
        buf.push_str(r#"ub":"DR"}}"#);
        extract_objects(&mut buf, &log, &Some(tx.clone()));
        assert!(buf.is_empty());
        assert!(matches!(rx.try_recv(), Ok(SimEvent::PlayerClub(c)) if c == "DR"));

        // 4. Braces inside string literals do not confuse depth counting.
        let mut buf = r#"{"Code":200,"Message":"a { b } c","X":{"Y":1}}"#.to_string();
        extract_objects(&mut buf, &log, &Some(tx.clone()));
        assert!(buf.is_empty());
        assert!(matches!(rx.try_recv(), Ok(SimEvent::ShotAck)));

        // 5. Junk without '{' is dropped; empty input is a no-op.
        let mut buf = "not json at all\n".to_string();
        extract_objects(&mut buf, &log, &None);
        assert!(buf.is_empty());
        let mut buf2 = String::new();
        extract_objects(&mut buf2, &log, &None);
        assert!(buf2.is_empty());
    }

    #[test]
    fn conversions() {
        assert!((MPS_TO_MPH - 2.23694).abs() < 1e-9);
        assert!((M_TO_YARDS - 1.09361).abs() < 1e-9);
        // sanity: 30 m/s ≈ 67.1 mph; 100 m ≈ 109.4 yd
        assert!((30.0 * MPS_TO_MPH - 67.1).abs() < 0.2);
        assert!((100.0 * M_TO_YARDS - 109.4).abs() < 0.2);
    }
}
