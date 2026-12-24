//! sc4-capture — Voice Caddie SC4 Pro BLE shot-data capture tool (v1).
//!
//! Two-way BLE client: subscribes to the radar's notify characteristic, logs all
//! traffic (raw hex + decoded frames + decoded shots) to the console AND to a log
//! file (default `live_test.log`), and runs a configurable ACK engine so the
//! device proceeds past seq=1 (it waits for a host ACK per sub-packet — see
//! ../analysis/PROTOCOL.md).
//!
//! The log file is the analysis artifact: every RX/TX byte, frame decode, and
//! completed shot is timestamped with wall-clock time + monotonic elapsed time,
//! so a post-run review can reconstruct exactly what the device did.
//!
//! Before running: close E6 Connect (BLE is single-connection), make sure the
//! radar is on/advertising and paired in the OS.
//!
//! Every setting lives in a YAML config file; the CLI takes exactly one
//! optional argument — the config path (default `sc4-capture.yaml` in the
//! current directory, created with commented defaults if missing):
//!
//!   sc4-capture                    # sc4-capture.yaml (created if missing)
//!   sc4-capture my-config.yaml     # any other config file
//!
//! The config covers everything: radar device, ACK engine, logging, club,
//! the simulator bridge (`sim:` section — enabled, host, port, device_id,
//! retry_secs, club_sync), the CSV shot export (`csv:` section), the HTTP
//! API server (`http:` section — GET /status, GET /shots SSE, PUT /club)
//! and the test modes (`demo_shot`, `demo_count`, `sim_only`). See
//! DEFAULT_CONFIG_TEMPLATE for the full schema.

mod httpserver;
mod openconnect;
mod protocol;

use anyhow::{bail, Context, Result};
use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Adapter, Manager, Peripheral};
use chrono::Local;
use clap::Parser;
use futures::StreamExt;
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

const WRITE_UUID: &str = "50340002-2065-6964-6461-63676e697773"; // host -> device (write)
const NOTIFY_UUID: &str = "50340003-2065-6964-6461-63676e697773"; // device -> host (notify)
const DEFAULT_LOG: &str = "live_test.log";

// --------------------------------------------------------------------------- CLI

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AckMode {
    /// Confirmed 20-byte ACK (HCI-sniffed from E6 Connect 2026-12-19):
    /// 53 73 idx_lo idx_hi seq 00*13 45 cksum
    Auto,
    /// Legacy truncated 7-byte variant (pre-sniff hypothesis; device ignored
    /// it in live test #1 — kept only for A/B experiments)
    SevenByte,
    /// No ACK at all (passive listener — device stalls after seq=1)
    Off,
    /// Send the config's reply_hex bytes verbatim for every shot sub-packet
    Custom,
}

#[derive(Parser)]
#[command(name = "sc4-capture", version, about)]
struct Cli {
    /// Path to the YAML config file — every setting is read from it (values
    /// it omits fall back to defaults). Default: sc4-capture.yaml in the
    /// current directory, created with commented defaults if missing.
    config: Option<PathBuf>,
}

// ---------------------------------------------------------------------- config

const DEFAULT_CONFIG_FILE: &str = "sc4-capture.yaml";

/// Default CSV export file (config `csv.file`), relative to the current dir.
const DEFAULT_CSV_FILE: &str = "shots.csv";

/// Simulator bridge defaults: Muni Golf listens on 127.0.0.1:9210 (GSPro on
/// :921 — set `sim.port: 921` for it).
const DEFAULT_SIM_HOST: &str = "127.0.0.1";
const DEFAULT_SIM_PORT: u16 = 9210;

/// HTTP API server defaults (config `http:` section).
const DEFAULT_HTTP_HOST: &str = "127.0.0.1";
const DEFAULT_HTTP_PORT: u16 = 8080;

/// Written verbatim when the config file does not exist yet. Keep it valid
/// YAML and ASCII (it is shown to the user as the reference documentation).
const DEFAULT_CONFIG_TEMPLATE: &str = r#"# sc4-capture configuration
#
# Every value is optional; what you see here are the defaults.
# Run with:  sc4-capture [path/to/this-file.yaml]
# (no argument = sc4-capture.yaml in the current directory)
# Delete this file to get a fresh copy of the defaults.

# --- radar ---

# Radar device: name substring ("SC4PRO") or MAC address (colons/spaces optional)
device: SC4PRO

# ACK engine mode: auto | 7byte | off | custom
# auto = confirmed 20-byte ACK (recommended). custom needs reply_hex.
ack_mode: auto
#reply_hex: "53 73 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 45 F4"

# Log file (live_test.log by default). console_only: true disables file logging.
log: live_test.log
console_only: false

# Seconds to scan for the radar before giving up
scan_secs: 20

# true = write-without-response; false (default) = write-with-response (matches E6)
write_without_response: false

# ShotReady (0x77) re-arm poll interval in seconds; 0 disables it
poll_secs: 2.0

# Club announced to the radar on connect: driver, 3w-7w, 3h-7h (hybrid),
# 3i-9i, pw, gw, sw, lw, putter. null = don't announce. The simulator's
# club messages can still change it mid-session (see sim.club_sync).
club: null

# Ignore shots the radar misread: when the launch sensor fails the radar
# reports an implausible launch angle (115° sentinel). true = such shots are
# logged but NOT exported (CSV), streamed (SSE) or forwarded to the sim;
# false (default) = forward them with the fallback angle below.
ignore_missing_launch_angle: false

# Launch angle assumed when the radar did not measure one (implausible
# value, e.g. the 115° sentinel): degrees, must be within the plausible
# range -5..60. Default 10 (low, because observed misreads skew low).
fallback_launch_angle_deg: 10.0

# --- simulator bridge (GSPro Open Connect: TCP + newline-delimited JSON) ---

sim:
  # false = disable the bridge entirely (pure BLE capture)
  enabled: true
  # Simulator server IP (or hostname). Muni Golf and GSPro both listen on
  # this machine.
  host: 127.0.0.1
  # Simulator server port: Muni Golf = 9210 (default), GSPro = 921.
  port: 9210
  # DeviceID string reported to the simulator
  device_id: SC4Pro Bridge 1.0
  # Reconnect interval (seconds) while the simulator is unreachable
  retry_secs: 5.0
  # Apply the simulator's club (201 player info) to the radar via
  # DeviceSetting writes; the full SC4 Pro enumeration is mapped
  # (DR, W3-W7, H3-H7, I3-I9, PW, GW, SW, LW, PT) — only W2/H2/I1/I2
  # have no device equivalent
  club_sync: true

# --- CSV shot export (optional; disabled by default) ---

csv:
  # true = write every completed radar shot as one row to the CSV file
  enabled: false
  # output file — rows are APPENDED (the header is written once, when the
  # file is new/empty). Put {timestamp} in the name for a separate file per
  # session: shots-{timestamp}.csv → shots-2026-12-24_130956.csv
  file: shots.csv
  # fields to export: all, or a list of names. Available: shot, time,
  # club, ball_speed, club_speed (swing), smash, launch_angle,
  # launch_direction, carry, apex, back_spin, side_spin, spin_axis,
  # attack_angle, club_path
  # speeds export in mph, distances in yards; angles in degrees, spin in
  # rpm. launch_angle is the value forwarded to the simulator (the
  # radar's unmeasured-launch 115° sentinel becomes the low fallback).
  fields: all

# --- HTTP API server (optional; disabled by default) ---
#
# Lets other programs consume the capture without touching BLE:
#   GET  /status  readiness/connected snapshot (radar, sim bridge,
#                 shots, club, SSE subscriber count) — JSON
#   GET  /shots   Server-Sent Events stream: one JSON `shot` event per
#                 completed shot (units mph / yd / deg / rpm)
#   PUT  /club    select the radar club — body {"club": "7i"} or a bare
#                 club name; writes DeviceSetting (0x6F) to the radar

http:
  enabled: false
  host: 127.0.0.1    # 0.0.0.0 to expose on the LAN
  port: 8080

# --- test modes (no radar needed; both require sim.enabled) ---

# true = send synthetic shots through the simulator bridge and exit
# (smoke test; demo_count shots, 15 s apart so Muni's per-shot "not ready"
# cooldown doesn't drop any)
demo_shot: false
demo_count: 1

# true = run the simulator bridge WITHOUT the radar: log club changes from
# the simulator (including the DeviceSetting frame that would be written)
# instead of capturing shots — club-sync testing when the SC4 Pro is
# unavailable
sim_only: false
"#;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SimConfig {
    enabled: Option<bool>,
    host: Option<String>,
    port: Option<u16>,
    device_id: Option<String>,
    retry_secs: Option<f64>,
    club_sync: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CsvConfig {
    enabled: Option<bool>,
    file: Option<String>,
    fields: Option<serde_yaml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HttpConfig {
    enabled: Option<bool>,
    host: Option<String>,
    port: Option<u16>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    device: Option<String>,
    ack_mode: Option<String>,
    reply_hex: Option<String>,
    log: Option<String>,
    console_only: Option<bool>,
    scan_secs: Option<u64>,
    write_without_response: Option<bool>,
    poll_secs: Option<f64>,
    club: Option<String>,
    ignore_missing_launch_angle: Option<bool>,
    fallback_launch_angle_deg: Option<f64>,
    sim: Option<SimConfig>,
    csv: Option<CsvConfig>,
    http: Option<HttpConfig>,
    demo_shot: Option<bool>,
    demo_count: Option<u32>,
    sim_only: Option<bool>,
}

/// Load the config file. Missing file -> write the defaults template and
/// return defaults. Empty file -> defaults. Invalid YAML -> error with path.
fn load_config(path: &Path) -> Result<(Config, bool)> {
    if !path.exists() {
        std::fs::write(path, DEFAULT_CONFIG_TEMPLATE)
            .with_context(|| format!("cannot create config file {}", path.display()))?;
        return Ok((Config::default(), true));
    }
    let mut text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    if text.contains('\0') {
        bail!(
            "config file {} looks like UTF-16 — save it as UTF-8",
            path.display()
        );
    }
    // Windows editors love to prepend a UTF-8 BOM; serde_yaml mishandles a
    // leading U+FEFF (it can misreport the error entirely). Strip it.
    if let Some(stripped) = text.strip_prefix('\u{FEFF}') {
        text = stripped.to_string();
    }
    if text.trim().is_empty() {
        return Ok((Config::default(), false));
    }
    let cfg: Config = serde_yaml::from_str(&text)
        .with_context(|| format!("invalid YAML in config file {}", path.display()))?;
    Ok((cfg, false))
}

fn parse_ack_mode(s: &str) -> Result<AckMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(AckMode::Auto),
        "7byte" => Ok(AckMode::SevenByte),
        "off" => Ok(AckMode::Off),
        "custom" => Ok(AckMode::Custom),
        other => bail!("invalid ack_mode '{other}' (auto|7byte|off|custom)"),
    }
}

/// Build the simulator `host:port` address from the config. Defaults:
/// 127.0.0.1:9210 (Muni Golf); GSPro listens on port 921.
fn resolve_sim_addr(sim: &SimConfig) -> Result<String> {
    let host = sim.host.as_deref().unwrap_or(DEFAULT_SIM_HOST).trim();
    if host.is_empty() {
        bail!("sim.host must not be empty");
    }
    let port = sim.port.unwrap_or(DEFAULT_SIM_PORT);
    Ok(format!("{host}:{port}"))
}

/// Build the HTTP API `host:port` address from the config. Defaults:
/// 127.0.0.1:8080 (localhost only; set host 0.0.0.0 to expose on the LAN).
fn resolve_http_addr(h: &HttpConfig) -> Result<String> {
    let host = h.host.as_deref().unwrap_or(DEFAULT_HTTP_HOST).trim();
    if host.is_empty() {
        bail!("http.host must not be empty");
    }
    let port = h.port.unwrap_or(DEFAULT_HTTP_PORT);
    Ok(format!("{host}:{port}"))
}

// ----------------------------------------------------------------------- logging

struct Logger {
    file: Mutex<Option<std::fs::File>>,
    started: Instant,
}

impl Logger {
    fn new(path: Option<PathBuf>) -> Result<Self> {
        let file = match &path {
            Some(p) => Some(
                std::fs::File::create(p)
                    .with_context(|| format!("cannot create log file {}", p.display()))?,
            ),
            None => None,
        };
        let l = Logger {
            file: Mutex::new(file),
            started: Instant::now(),
        };
        l.emit("INFO", &format!("--- sc4-capture v{} start ---", env!("CARGO_PKG_VERSION")));
        if let Some(p) = &path {
            l.emit("INFO", &format!("logging to {}", p.display()));
        }
        Ok(l)
    }

    fn emit(&self, level: &str, msg: &str) {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let elapsed = self.started.elapsed().as_secs_f64();
        let line = format!("[{ts} +{elapsed:7.3}s] {level:<4} {msg}");
        println!("{line}");
        let _ = std::io::stdout().flush();
        if let Ok(mut g) = self.file.lock() {
            if let Some(f) = g.as_mut() {
                let _ = writeln!(f, "{line}");
                let _ = f.flush();
            }
        }
    }

    fn info(&self, msg: &str) {
        self.emit("INFO", msg);
    }
    fn warn(&self, msg: &str) {
        self.emit("WARN", msg);
    }
    fn rx(&self, msg: &str) {
        self.emit("RX", msg);
    }
    fn tx(&self, msg: &str) {
        self.emit("TX", msg);
    }
    fn shot(&self, msg: &str) {
        self.emit("SHOT", msg);
    }
}

#[cfg(test)]
impl Logger {
    /// Test-only logger that writes nowhere (output is dropped).
    fn for_test() -> Self {
        Logger {
            file: Mutex::new(None),
            started: Instant::now(),
        }
    }
}

// ------------------------------------------------------------------ CSV export

/// One exportable CSV column. Config names (`csv.fields`) are the short
/// keys; CSV headers carry the unit. Speeds export in mph and distances in
/// yards (the golf-standard units the simulator bridge also uses); angles
/// in degrees, spin in rpm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CsvField {
    /// Session shot number (1-based, completion order)
    Shot,
    /// Shot completion time, local, "YYYY-MM-DD HH:MM:SS"
    Time,
    /// Club selected at shot time (config `club` + sim club sync); empty if none
    Club,
    BallSpeed,
    /// Club (swing) speed
    ClubSpeed,
    /// Derived: ball speed / club speed
    Smash,
    LaunchAngle,
    /// Launch direction (+ right / − left)
    LaunchDirection,
    Carry,
    Apex,
    BackSpin,
    SideSpin,
    SpinAxis,
    AttackAngle,
    ClubPath,
}

impl CsvField {
    const ALL: &'static [CsvField] = &[
        CsvField::Shot,
        CsvField::Time,
        CsvField::Club,
        CsvField::BallSpeed,
        CsvField::ClubSpeed,
        CsvField::Smash,
        CsvField::LaunchAngle,
        CsvField::LaunchDirection,
        CsvField::Carry,
        CsvField::Apex,
        CsvField::BackSpin,
        CsvField::SideSpin,
        CsvField::SpinAxis,
        CsvField::AttackAngle,
        CsvField::ClubPath,
    ];

    /// Config key (case/whitespace-insensitive).
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "shot" => Some(Self::Shot),
            "time" => Some(Self::Time),
            "club" => Some(Self::Club),
            "ball_speed" => Some(Self::BallSpeed),
            "club_speed" => Some(Self::ClubSpeed),
            "smash" => Some(Self::Smash),
            "launch_angle" => Some(Self::LaunchAngle),
            "launch_direction" => Some(Self::LaunchDirection),
            "carry" => Some(Self::Carry),
            "apex" => Some(Self::Apex),
            "back_spin" => Some(Self::BackSpin),
            "side_spin" => Some(Self::SideSpin),
            "spin_axis" => Some(Self::SpinAxis),
            "attack_angle" => Some(Self::AttackAngle),
            "club_path" => Some(Self::ClubPath),
            _ => None,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Shot => "shot",
            Self::Time => "time",
            Self::Club => "club",
            Self::BallSpeed => "ball_speed",
            Self::ClubSpeed => "club_speed",
            Self::Smash => "smash",
            Self::LaunchAngle => "launch_angle",
            Self::LaunchDirection => "launch_direction",
            Self::Carry => "carry",
            Self::Apex => "apex",
            Self::BackSpin => "back_spin",
            Self::SideSpin => "side_spin",
            Self::SpinAxis => "spin_axis",
            Self::AttackAngle => "attack_angle",
            Self::ClubPath => "club_path",
        }
    }

    fn header(&self) -> &'static str {
        match self {
            Self::Shot => "shot",
            Self::Time => "time",
            Self::Club => "club",
            Self::BallSpeed => "ball_speed_mph",
            Self::ClubSpeed => "club_speed_mph",
            Self::Smash => "smash_factor",
            Self::LaunchAngle => "launch_angle_deg",
            Self::LaunchDirection => "launch_direction_deg",
            Self::Carry => "carry_yd",
            Self::Apex => "apex_yd",
            Self::BackSpin => "back_spin_rpm",
            Self::SideSpin => "side_spin_rpm",
            Self::SpinAxis => "spin_axis_deg",
            Self::AttackAngle => "attack_angle_deg",
            Self::ClubPath => "club_path_deg",
        }
    }

    /// Format one cell for a completed shot. `fallback_deg` is the
    /// configured launch angle assumed for misread shots.
    fn cell(self, shot_no: u64, d: &protocol::ShotData, club: Option<u8>, fallback_deg: f64) -> String {
        match self {
            Self::Shot => shot_no.to_string(),
            Self::Time => Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            Self::Club => club.map(protocol::club_name).unwrap_or("").to_string(),
            Self::BallSpeed => {
                format!("{:.1}", d.ball_speed_mps * openconnect::MPS_TO_MPH as f32)
            }
            Self::ClubSpeed => {
                format!("{:.1}", d.club_speed_mps * openconnect::MPS_TO_MPH as f32)
            }
            Self::Smash => {
                if d.club_speed_mps > 0.0 {
                    format!("{:.2}", d.ball_speed_mps / d.club_speed_mps)
                } else {
                    String::new()
                }
            }
            // Same value the simulator receives: the radar's unmeasured
            // launch sentinel (115°) is replaced by the configured fallback.
            Self::LaunchAngle => {
                let (v, _) = openconnect::sanitize_launch_angle(d.launch_angle_deg as f64, fallback_deg);
                format!("{:.1}", v)
            }
            Self::LaunchDirection => format!("{:+.1}", d.launch_direction_deg),
            Self::Carry => format!("{:.1}", d.carry_m * openconnect::M_TO_YARDS as f32),
            Self::Apex => format!("{:.1}", d.apex_m * openconnect::M_TO_YARDS as f32),
            Self::BackSpin => d.back_spin_rpm.to_string(),
            Self::SideSpin => format!("{:+}", d.side_spin_rpm),
            Self::SpinAxis => format!("{:+.2}", d.spin_axis_deg),
            Self::AttackAngle => format!("{:+.2}", d.attack_angle_deg),
            Self::ClubPath => format!("{:+.2}", d.club_path_deg),
        }
    }
}

/// Parse `csv.fields` from the config: omitted or `all` → every field (in
/// [`CsvField::ALL`] order); a string or list of names → just those (order
/// preserved; a bare string counts as one field). Unknown names,
/// duplicates, and empty lists are rejected with the available names.
fn parse_csv_fields(v: Option<&serde_yaml::Value>) -> Result<Vec<CsvField>> {
    let all = || CsvField::ALL.to_vec();
    let names: Vec<String> = match v {
        None => return Ok(all()),
        Some(serde_yaml::Value::String(s)) => {
            if s.trim().eq_ignore_ascii_case("all") {
                return Ok(all());
            }
            vec![s.clone()]
        }
        Some(serde_yaml::Value::Sequence(seq)) => seq
            .iter()
            .map(|x| match x {
                serde_yaml::Value::String(s) => Ok(s.clone()),
                other => bail!("csv.fields entries must be strings, got {other:?}"),
            })
            .collect::<Result<Vec<_>>>()?,
        Some(other) => bail!("csv.fields must be 'all' or a list of field names, got {other:?}"),
    };
    let mut out: Vec<CsvField> = Vec::with_capacity(names.len());
    for n in &names {
        let Some(f) = CsvField::parse(n) else {
            bail!(
                "unknown csv field '{n}' — available: {}",
                CsvField::ALL
                    .iter()
                    .map(|f| f.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        };
        if out.contains(&f) {
            bail!("duplicate csv field '{}'", f.name());
        }
        out.push(f);
    }
    if out.is_empty() {
        bail!("csv.fields must not be empty (use 'all' or a list of field names)");
    }
    Ok(out)
}

/// CSV shot exporter: appends one row per completed shot. The file is
/// created if missing; the header row is written only when the file is new
/// or empty (an existing file keeps its header and gains rows — sessions
/// accumulate in one file unless `csv.file` contains `{timestamp}`).
struct CsvExport {
    file: std::fs::File,
    fields: Vec<CsvField>,
    /// Launch angle assumed for misread shots (config
    /// `fallback_launch_angle_deg`).
    fallback_deg: f64,
}

impl CsvExport {
    fn new(path: &Path, fields: Vec<CsvField>, fallback_deg: f64) -> Result<Self> {
        // Header needed only for a fresh/empty file; appending to an
        // existing file must not duplicate the header.
        let needs_header = match std::fs::metadata(path) {
            Ok(m) => m.len() == 0,
            Err(_) => true,
        };
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .with_context(|| format!("cannot open CSV file {}", path.display()))?;
        if needs_header {
            let header = fields
                .iter()
                .map(|f| f.header())
                .collect::<Vec<_>>()
                .join(",");
            writeln!(file, "{header}").context("cannot write CSV header")?;
            file.flush().context("cannot flush CSV header")?;
        }
        Ok(Self {
            file,
            fields,
            fallback_deg,
        })
    }

    fn write_row(&mut self, shot_no: u64, d: &protocol::ShotData, club: Option<u8>) -> Result<()> {
        let cells = self
            .fields
            .iter()
            .map(|f| f.cell(shot_no, d, club, self.fallback_deg))
            .collect::<Vec<_>>();
        writeln!(self.file, "{}", cells.join(","))
            .with_context(|| "cannot write CSV row".to_string())?;
        self.file.flush().context("cannot flush CSV row")
    }
}

/// Resolve `csv.file`: substitutes the `{timestamp}` placeholder with the
/// session start time (`YYYY-MM-DD_HHMMSS`, filesystem-safe and sortable),
/// so each session can get its own file (`shots-{timestamp}.csv`). Without
/// the placeholder the name is used as-is (rows then append across sessions).
fn resolve_csv_file(template: &str) -> PathBuf {
    let ts = Local::now().format("%Y-%m-%d_%H%M%S");
    PathBuf::from(template.replace("{timestamp}", &ts.to_string()))
}

/// Resolve `fallback_launch_angle_deg`: omitted → the default low fallback
/// ([`openconnect::DEFAULT_LAUNCH_ANGLE_DEG`]); an explicit value must itself
/// be a plausible launch angle (within −5..60°, NaN excluded) — an
/// implausible "fallback" would just re-inject the misread sentinel.
fn resolve_fallback_launch_angle(value: Option<f64>) -> Result<f64> {
    let v = value.unwrap_or(openconnect::DEFAULT_LAUNCH_ANGLE_DEG);
    if openconnect::launch_angle_implausible(v) {
        bail!(
            "fallback_launch_angle_deg must be a plausible launch angle \
             ({}..{}°, got {v}) — it replaces the radar's misread sentinel, \
             so it must not be implausible itself",
            openconnect::VLA_MIN_DEG,
            openconnect::VLA_MAX_DEG
        );
    }
    Ok(v)
}

#[cfg(test)]
mod cfg_tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("sc4-capture-cfgtest-{}-{name}.yaml", std::process::id()));
        p
    }

    #[test]
    fn missing_file_gets_defaults_template() {
        let p = tmp("missing");
        let _ = std::fs::remove_file(&p);
        let (cfg, created) = load_config(&p).unwrap();
        assert!(created);
        assert_eq!(cfg.device, None); // defaults are None -> merged later
        // The template file must itself be valid, parseable YAML.
        let text = std::fs::read_to_string(&p).unwrap();
        let back: Config = serde_yaml::from_str(&text).expect("template must be valid YAML");
        assert_eq!(back.device.as_deref(), Some("SC4PRO"));
        assert_eq!(back.scan_secs, Some(20));
        let sim = back.sim.unwrap();
        assert_eq!(sim.enabled, Some(true));
        assert_eq!(sim.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(sim.port, Some(9210));
        assert_eq!(sim.device_id.as_deref(), Some("SC4Pro Bridge 1.0"));
        assert_eq!(sim.retry_secs, Some(5.0));
        assert_eq!(sim.club_sync, Some(true));
        assert_eq!(back.demo_shot, Some(false));
        assert_eq!(back.demo_count, Some(1));
        assert_eq!(back.sim_only, Some(false));
        assert_eq!(back.ignore_missing_launch_angle, Some(false));
        assert_eq!(back.fallback_launch_angle_deg, Some(10.0));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn ignore_missing_launch_angle_parses() {
        let p = tmp("misread");
        std::fs::write(&p, "ignore_missing_launch_angle: true\n").unwrap();
        let (cfg, _) = load_config(&p).unwrap();
        assert_eq!(cfg.ignore_missing_launch_angle, Some(true));
        // Omitted -> None (resolved to false = off by default).
        std::fs::write(&p, "club: 7i\n").unwrap();
        let (cfg2, _) = load_config(&p).unwrap();
        assert_eq!(cfg2.ignore_missing_launch_angle, None);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn bundled_scenario_configs_parse() {
        // The ready-made configs shipped in configs/ (README: "Ready-made
        // configs") must stay valid for the config schema — deny_unknown_fields
        // rejects typos, so a stale key here would break the examples.
        for name in ["muni", "csv", "server"] {
            let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("configs")
                .join(format!("{name}.yaml"));
            let text = std::fs::read_to_string(&p)
                .unwrap_or_else(|e| panic!("missing scenario config {}: {e}", p.display()));
            serde_yaml::from_str::<Config>(&text)
                .unwrap_or_else(|e| panic!("{} does not parse: {e}", p.display()));
        }
    }

    #[test]
    fn fallback_launch_angle_parses_and_validates() {
        let p = tmp("fallback-vla");
        std::fs::write(&p, "fallback_launch_angle_deg: 15.5\n").unwrap();
        let (cfg, _) = load_config(&p).unwrap();
        assert_eq!(cfg.fallback_launch_angle_deg, Some(15.5));
        std::fs::remove_file(&p).ok();

        // Omitted -> None -> resolved to the default (10°).
        assert_eq!(
            resolve_fallback_launch_angle(None).unwrap(),
            openconnect::DEFAULT_LAUNCH_ANGLE_DEG
        );
        // Explicit plausible values pass, range bounds inclusive.
        assert_eq!(resolve_fallback_launch_angle(Some(15.5)).unwrap(), 15.5);
        assert_eq!(resolve_fallback_launch_angle(Some(0.0)).unwrap(), 0.0);
        assert_eq!(resolve_fallback_launch_angle(Some(-5.0)).unwrap(), -5.0);
        assert_eq!(resolve_fallback_launch_angle(Some(60.0)).unwrap(), 60.0);
        // Implausible values are rejected (they would re-inject the
        // misread sentinel); NaN too.
        let err = format!("{:#}", resolve_fallback_launch_angle(Some(115.0)).unwrap_err());
        assert!(err.contains("fallback_launch_angle_deg"), "got: {err}");
        assert!(resolve_fallback_launch_angle(Some(60.5)).is_err());
        assert!(resolve_fallback_launch_angle(Some(-5.5)).is_err());
        assert!(resolve_fallback_launch_angle(Some(f64::NAN)).is_err());
    }

    #[test]
    fn bom_is_stripped() {
        let p = tmp("bom");
        std::fs::write(&p, "\u{FEFF}device: 7i-probe\nscan_secs: 3\n").unwrap();
        let (cfg, created) = load_config(&p).unwrap();
        assert!(!created);
        assert_eq!(cfg.device.as_deref(), Some("7i-probe"));
        assert_eq!(cfg.scan_secs, Some(3));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn empty_file_is_defaults() {
        let p = tmp("empty");
        std::fs::write(&p, "   \n\n").unwrap();
        let (cfg, created) = load_config(&p).unwrap();
        assert!(!created);
        assert_eq!(cfg.device, None);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn unknown_field_gives_clear_error() {
        let p = tmp("unknown");
        std::fs::write(&p, "device: SC4PRO\ntarge: muni\n").unwrap();
        let err = load_config(&p).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("invalid YAML"), "got: {msg}");
        assert!(msg.contains("targe"), "got: {msg}");
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn sim_addr_defaults_and_overrides() {
        // Defaults: Muni Golf on 127.0.0.1:9210.
        assert_eq!(resolve_sim_addr(&SimConfig::default()).unwrap(), "127.0.0.1:9210");
        // GSPro = same host, port 921; custom hosts work too.
        let gspro = SimConfig { port: Some(921), ..Default::default() };
        assert_eq!(resolve_sim_addr(&gspro).unwrap(), "127.0.0.1:921");
        let custom = SimConfig {
            host: Some("10.0.0.5".into()),
            port: Some(3111),
            ..Default::default()
        };
        assert_eq!(resolve_sim_addr(&custom).unwrap(), "10.0.0.5:3111");
        // Empty/whitespace host is rejected.
        let bad = SimConfig { host: Some("   ".into()), ..Default::default() };
        assert!(resolve_sim_addr(&bad).is_err());
    }

    #[test]
    fn old_target_key_is_rejected_with_clear_error() {
        // v0.5.x configs used sim.target; the v0.6 schema is host+port.
        // deny_unknown_fields must point at the offending key.
        let p = tmp("old-target");
        std::fs::write(&p, "sim:\n  target: muni\n").unwrap();
        let err = load_config(&p).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("invalid YAML"), "got: {msg}");
        assert!(msg.contains("target"), "got: {msg}");
        std::fs::remove_file(&p).ok();
    }

    fn yaml_value(s: &str) -> serde_yaml::Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    fn csv_fields_parse() {
        // omitted or "all" (any case) → every field, in order
        assert_eq!(parse_csv_fields(None).unwrap(), CsvField::ALL);
        assert_eq!(parse_csv_fields(Some(&yaml_value("all"))).unwrap(), CsvField::ALL);
        assert_eq!(parse_csv_fields(Some(&yaml_value(" ALL "))).unwrap(), CsvField::ALL);
        // list → subset, order preserved
        assert_eq!(
            parse_csv_fields(Some(&yaml_value("[ball_speed, carry]"))).unwrap(),
            vec![CsvField::BallSpeed, CsvField::Carry]
        );
        // bare string counts as one field
        assert_eq!(
            parse_csv_fields(Some(&yaml_value("carry"))).unwrap(),
            vec![CsvField::Carry]
        );
        // unknown name → error listing the available fields
        let msg = format!(
            "{}",
            parse_csv_fields(Some(&yaml_value("[nope]"))).unwrap_err()
        );
        assert!(msg.contains("nope"), "got: {msg}");
        assert!(msg.contains("ball_speed"), "got: {msg}");
        // duplicates rejected
        assert!(parse_csv_fields(Some(&yaml_value("[carry, carry]"))).is_err());
        // empty list rejected
        assert!(parse_csv_fields(Some(&yaml_value("[]"))).is_err());
        // wrong type rejected
        assert!(parse_csv_fields(Some(&yaml_value("42"))).is_err());
        assert!(parse_csv_fields(Some(&yaml_value("[1, 2]"))).is_err());
    }

    #[test]
    fn csv_rows_export_selected_fields() {
        let p = tmp("csv-rows");
        let _ = std::fs::remove_file(&p);
        let fields = parse_csv_fields(Some(&yaml_value(
            "[shot, club, ball_speed, smash, launch_angle, carry]",
        )))
        .unwrap();
        let mut csv = CsvExport::new(&p, fields, openconnect::DEFAULT_LAUNCH_ANGLE_DEG).unwrap();
        let mut d = openconnect::demo_shot_data();
        csv.write_row(1, &d, Some(protocol::CLUB_7_IRON)).unwrap();
        // Radar sentinel → fallback angle, same value the simulator receives.
        d.launch_angle_deg = 115.0;
        csv.write_row(2, &d, None).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "shot,club,ball_speed_mph,smash_factor,launch_angle_deg,carry_yd"
        );
        // demo shot: 34.87 m/s = 78.0 mph; smash 34.87/25.61 = 1.36;
        // carry 73.70 m = 80.6 yd; launch 12.09° → 12.1
        assert_eq!(
            lines[1],
            format!("1,{},78.0,1.36,12.1,80.6", protocol::club_name(protocol::CLUB_7_IRON))
        );
        // no club → empty cell; sentinel launch → 10.0 fallback
        assert_eq!(lines[2], "2,,78.0,1.36,10.0,80.6", "got: {}", lines[2]);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn csv_uses_configured_fallback_angle() {
        // fallback_launch_angle_deg changes the assumed angle for misreads.
        let p = tmp("csv-fallback-vla");
        let _ = std::fs::remove_file(&p);
        let fields = parse_csv_fields(Some(&yaml_value("[shot, launch_angle]"))).unwrap();
        let mut csv = CsvExport::new(&p, fields, 15.5).unwrap();
        let mut d = openconnect::demo_shot_data();
        d.launch_angle_deg = 115.0; // sentinel
        csv.write_row(1, &d, None).unwrap();
        // plausible angles are untouched, whatever the fallback is
        let mut ok = openconnect::demo_shot_data();
        ok.launch_angle_deg = 12.09;
        csv.write_row(2, &ok, None).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "1,15.5", "got: {}", lines[1]);
        assert_eq!(lines[2], "2,12.1", "got: {}", lines[2]);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn csv_appends_across_sessions_without_duplicate_header() {
        let p = tmp("csv-append");
        let _ = std::fs::remove_file(&p);
        let fields = parse_csv_fields(Some(&yaml_value("[shot, carry]"))).unwrap();
        let d = openconnect::demo_shot_data();
        // Session 1: fresh file → header + one row.
        {
            let mut csv = CsvExport::new(&p, fields.clone(), openconnect::DEFAULT_LAUNCH_ANGLE_DEG).unwrap();
            csv.write_row(1, &d, None).unwrap();
        }
        // Session 2: same path → rows append, header written only once.
        {
            let mut csv = CsvExport::new(&p, fields.clone(), openconnect::DEFAULT_LAUNCH_ANGLE_DEG).unwrap();
            csv.write_row(1, &d, None).unwrap();
            csv.write_row(2, &d, None).unwrap();
        }
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "got: {lines:?}");
        assert_eq!(lines[0], "shot,carry_yd");
        assert_eq!(lines.iter().filter(|l| **l == lines[0]).count(), 1, "header duplicated");
        assert_eq!(lines[3], "2,80.6", "got: {}", lines[3]);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn csv_filename_timestamp_placeholder() {
        // no placeholder → name used as-is
        assert_eq!(resolve_csv_file("shots.csv"), PathBuf::from("shots.csv"));
        // placeholder → replaced with YYYY-MM-DD_HHMMSS (sortable, fs-safe)
        let p = resolve_csv_file("shots-{timestamp}.csv");
        let name = p.file_name().unwrap().to_str().unwrap();
        let stem = name.strip_prefix("shots-").unwrap().strip_suffix(".csv").unwrap();
        assert_eq!(stem.len(), 17, "got: {name}"); // 2026-12-24_130956
        let bytes = stem.as_bytes();
        assert!(bytes[..4].iter().all(u8::is_ascii_digit));
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[10], b'_');
        assert!(bytes[11..].iter().all(u8::is_ascii_digit));
        // multiple occurrences all replaced
        let p2 = resolve_csv_file("{timestamp}-a-{timestamp}.csv");
        assert!(!p2.to_str().unwrap().contains('{'), "got: {}", p2.display());
    }

    #[test]
    fn csv_template_has_defaults() {
        let p = tmp("csv-template");
        let _ = std::fs::remove_file(&p);
        load_config(&p).unwrap(); // creates the template
        let text = std::fs::read_to_string(&p).unwrap();
        let back: Config = serde_yaml::from_str(&text).unwrap();
        let csv = back.csv.unwrap();
        assert_eq!(csv.enabled, Some(false)); // disabled by default
        assert_eq!(csv.file.as_deref(), Some("shots.csv"));
        // fields: all → every field
        assert_eq!(parse_csv_fields(csv.fields.as_ref()).unwrap(), CsvField::ALL);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn ack_mode_strings_parse() {
        assert!(matches!(parse_ack_mode("auto").unwrap(), AckMode::Auto));
        assert!(matches!(parse_ack_mode("7BYTE").unwrap(), AckMode::SevenByte));
        assert!(matches!(parse_ack_mode(" off ").unwrap(), AckMode::Off));
        assert!(parse_ack_mode("nope").is_err());
    }

    #[test]
    fn sim_only_club_change_dedups_and_maps() {
        let log = Logger::for_test();
        let mut current: Option<u8> = None;
        let mut last: Option<String> = None;
        // First occurrence of a code: state updates.
        sim_only_club_change("DR", &mut current, &mut last, &log);
        assert_eq!(current, Some(protocol::CLUB_DRIVER));
        // Same code repeated: dedup, state unchanged.
        sim_only_club_change("DR", &mut current, &mut last, &log);
        assert_eq!(current, Some(protocol::CLUB_DRIVER));
        // Case/whitespace-insensitive match on a mappable code.
        sim_only_club_change(" i7 ", &mut current, &mut last, &log);
        assert_eq!(current, Some(protocol::CLUB_7_IRON));
        // Unmappable code (no device equivalent): ignored, current stays.
        sim_only_club_change("H2", &mut current, &mut last, &log);
        assert_eq!(current, Some(protocol::CLUB_7_IRON));
        // Back to a known code: updates again.
        sim_only_club_change("PW", &mut current, &mut last, &log);
        assert_eq!(current, Some(protocol::CLUB_PW));
    }
}

fn hexdump(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

// ------------------------------------------------------------------- device find

fn normalize_addr(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect::<String>()
        .to_uppercase()
}

async fn find_device(
    central: &Adapter,
    pattern: &str,
    timeout: Duration,
    log: &Logger,
) -> Result<Peripheral> {
    let pat = pattern.to_uppercase();
    let pat_addr = normalize_addr(pattern);
    let is_addr_like = pat_addr.len() >= 8 && pat_addr.chars().all(|c| c.is_ascii_hexdigit());
    let deadline = Instant::now() + timeout;
    let mut seen: Vec<String> = Vec::new();

    loop {
        if Instant::now() > deadline {
            bail!(
                "no device matching '{pattern}' found within {}s.\n\
                 Make sure the radar is ON and advertising, Bluetooth is on,\n\
                 and E6 Connect is CLOSED (BLE is single-connection).",
                timeout.as_secs()
            );
        }
        for p in central.peripherals().await? {
            let addr = p.address();
            let props = p.properties().await.ok().flatten();
            let names: Vec<String> = props
                .as_ref()
                .map(|pr| {
                    let mut v = Vec::new();
                    if let Some(n) = &pr.local_name {
                        v.push(n.clone());
                    }
                    if let Some(n) = &pr.advertisement_name {
                        if !v.contains(n) {
                            v.push(n.clone());
                        }
                    }
                    v
                })
                .unwrap_or_default();

            let matched = names.iter().any(|n| n.to_uppercase().contains(&pat))
                || (is_addr_like && normalize_addr(&format!("{addr}")) == pat_addr);
            if matched {
                log.info(&format!(
                    "found '{}' [{}] names={:?} props={:?}",
                    names.first().cloned().unwrap_or_else(|| "?".into()),
                    addr,
                    names,
                    props,
                ));
                return Ok(p);
            }
            if let Some(n0) = names.first() {
                if !seen.contains(n0) {
                    seen.push(n0.clone());
                    log.info(&format!("saw '{n0}' [{addr}]"));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// -------------------------------------------------------------------- ACK engine

#[derive(Default)]
struct AckStats {
    sent: u64,
    write_errors: u64,
}

fn parse_hex(s: &str) -> Option<Vec<u8>> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.is_empty() || clean.len() % 2 != 0 || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..clean.len() / 2)
        .map(|i| u8::from_str_radix(&clean[2 * i..2 * i + 2], 16).ok())
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn send_shot_ack(
    peripheral: &Peripheral,
    write_char: &btleplug::api::Characteristic,
    write_type: WriteType,
    ack_mode: AckMode,
    custom: &Option<Vec<u8>>,
    idx: u16,
    seq: u8,
    stats: &Mutex<AckStats>,
    log: &Logger,
) {
    let frame: Vec<u8> = match ack_mode {
        AckMode::Off => return,
        AckMode::Auto => protocol::build_shot_ack(idx, seq),
        AckMode::SevenByte => protocol::build_shot_ack_legacy(idx, seq, false),
        AckMode::Custom => match custom {
            Some(b) => b.clone(),
            None => {
                log.warn("custom ack mode but no valid reply_hex; not sending");
                return;
            }
        },
    };

    match peripheral.write(write_char, &frame, write_type).await {
        Ok(()) => {
            stats.lock().unwrap().sent += 1;
            let note = if ack_mode == AckMode::Custom { " (verbatim)" } else { "" };
            let mode = ack_mode;
            log.tx(&format!(
                "{hex}  <- ACK idx={idx} seq={seq}/6 mode={mode:?}{note}",
                hex = hexdump(&frame),
            ));
        }
        Err(e) => {
            stats.lock().unwrap().write_errors += 1;
            log.warn(&format!("write failed: {e}"));
        }
    }
}

// --------------------------------------------------------------- frame handling

/// True when the shot's launch angle was **not measured**: the radar reports
/// an implausible value when the launch sensor fails (observed live: exactly
/// 115.0°; NaN and anything outside the plausible golf range count too).
/// Same check the fallback substitution uses, so "missing" and the
/// `fallback_launch_angle_deg` assumption stay in sync. Used by
/// `ignore_missing_launch_angle`.
fn launch_angle_missing(d: &protocol::ShotData) -> bool {
    openconnect::launch_angle_implausible(d.launch_angle_deg as f64)
}

#[cfg(test)]
mod misread_tests {
    use super::*;

    fn shot(vla: f32) -> protocol::ShotData {
        protocol::ShotData {
            launch_angle_deg: vla,
            ..Default::default()
        }
    }

    #[test]
    fn plausible_angles_are_not_misreads() {
        assert!(!launch_angle_missing(&shot(12.1))); // screen-verified 7-iron
        assert!(!launch_angle_missing(&shot(0.0)));
        assert!(!launch_angle_missing(&shot(-5.0))); // plausible-range edge
        assert!(!launch_angle_missing(&shot(60.0)));
    }

    #[test]
    fn unmeasured_angles_are_misreads() {
        assert!(launch_angle_missing(&shot(115.0))); // live sentinel (00 00 E6 42)
        assert!(launch_angle_missing(&shot(60.5)));
        assert!(launch_angle_missing(&shot(-5.5)));
        assert!(launch_angle_missing(&shot(f32::NAN)));
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_frame(
    bytes: &[u8],
    peripheral: &Peripheral,
    write_char: &btleplug::api::Characteristic,
    write_type: WriteType,
    ack_mode: AckMode,
    custom_reply: &Option<Vec<u8>>,
    reasm: &Mutex<protocol::ShotReassembler>,
    stats: &Mutex<AckStats>,
    bridge_tx: &Option<mpsc::Sender<openconnect::BridgeMsg>>,
    csv: Option<&mut CsvExport>,
    club_now: Option<u8>,
    http: Option<&Arc<httpserver::ServerState>>,
    ignore_missing_launch: bool,
    log: &Logger,
) {
    let Some(frame) = protocol::parse_frame(bytes) else {
        log.warn(&format!(
            "frame check failed ({}): {}",
            hexdump(bytes),
            protocol::frame_check(bytes).unwrap_err()
        ));
        return;
    };

    if frame.cmd == protocol::CMD_SHOT {
        let Some((idx, seq)) = protocol::parse_shot_header(&frame.payload) else {
            log.warn(&format!(
                "shot frame with short payload: {}",
                hexdump(&frame.payload)
            ));
            return;
        };
        log.rx(&format!(
            "Shot sub-packet idx={idx} seq={seq}/6 payload={}",
            hexdump(&frame.payload[3..])
        ));

        let completed = reasm.lock().unwrap().feed(idx, seq, bytes);
        if let Some((shot_no, idx2, data)) = completed {
            log.shot(&data.summary(shot_no, idx2));
            // Misread filter: shots whose launch angle was not measured are
            // logged (above) but, with ignore_missing_launch_angle, not
            // exported/forwarded. The sub-packet ACK below still runs, so the
            // device handshake is unaffected.
            let misread = launch_angle_missing(&data);
            if ignore_missing_launch && misread {
                log.warn(&format!(
                    "shot #{shot_no} ignored — launch angle not measured (misread); \
                     not exported/forwarded (ignore_missing_launch_angle)"
                ));
            } else {
                // CSV export (if enabled) — before the bridge send moves `data`.
                if let Some(csv) = csv {
                    if let Err(e) = csv.write_row(shot_no, &data, club_now) {
                        log.warn(&format!("CSV export: row not written ({e:#})"));
                    }
                }
                // HTTP API (if enabled): count the shot and broadcast it to SSE
                // subscribers — also before the bridge send moves `data`.
                if let Some(h) = http {
                    h.shots.fetch_add(1, Ordering::Relaxed);
                    let _ =
                        h.shots_tx
                            .send(httpserver::shot_event_json(shot_no, &data, club_now, h.fallback_deg));
                }
                // Forward the decoded shot to the simulator bridge (if enabled).
                if let Some(tx) = bridge_tx {
                    match tx.try_send(openconnect::BridgeMsg::Shot(data)) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            log.warn("Open Connect: bridge queue full — shot not forwarded");
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            log.warn("Open Connect: bridge closed — shot not forwarded");
                        }
                    }
                }
            }
        }

        // ACK this sub-packet so the device sends the next one.
        send_shot_ack(
            peripheral,
            write_char,
            write_type,
            ack_mode,
            custom_reply,
            idx,
            seq,
            stats,
            log,
        )
        .await;
    } else {
        log.rx(&format!(
            "cmd=0x{:02X} ({}) payload={}",
            frame.cmd,
            protocol::cmd_name(frame.cmd),
            hexdump(&frame.payload)
        ));
    }
}

/// Apply a club change pushed by the simulator (Open Connect `201` player
/// info): map the sim's club code to an SC4 Pro id and write DeviceSetting
/// (0x6F) to the radar. Writes only on change; unmappable codes (LW, PT,
/// W2/W4-W7, H2/H3/H5-H7, I1-I3, ...) are logged once per distinct code.
#[allow(clippy::too_many_arguments)]
async fn apply_sim_club(
    code: &str,
    current: &mut Option<u8>,
    last_code: &mut Option<String>,
    peripheral: &Peripheral,
    write_char: &btleplug::api::Characteristic,
    write_type: WriteType,
    log: &Logger,
) {
    if last_code.as_deref() == Some(code) {
        return; // sim repeats the same club (e.g. with every shot) — nothing to do
    }
    *last_code = Some(code.to_string());
    let Some(id) = protocol::club_from_sim_code(code) else {
        log.info(&format!(
            "simulator club '{code}' has no SC4 Pro equivalent — ignoring"
        ));
        return;
    };
    if *current == Some(id) {
        return;
    }
    let frame = protocol::build_device_setting_club(id);
    match peripheral.write(write_char, &frame, write_type).await {
        Ok(()) => {
            log.tx(&format!(
                "DeviceSetting club={} (0x{:02x}) from simulator '{code}': {}",
                protocol::club_name(id),
                id,
                hexdump(&frame)
            ));
            *current = Some(id);
        }
        Err(e) => log.warn(&format!("club-set write failed: {e}")),
    }
}

/// Club-change handler for `sim_only` mode: same dedup/mapping as
/// [`apply_sim_club`], but logs the DeviceSetting frame instead of writing
/// it (no radar connected).
fn sim_only_club_change(
    code: &str,
    current: &mut Option<u8>,
    last_code: &mut Option<String>,
    log: &Logger,
) {
    if last_code.as_deref() == Some(code) {
        return; // sim repeats the same club (e.g. with every shot) — nothing to do
    }
    *last_code = Some(code.to_string());
    let Some(id) = protocol::club_from_sim_code(code) else {
        log.info(&format!(
            "simulator club '{code}' has no SC4 Pro equivalent — would ignore"
        ));
        return;
    };
    if *current == Some(id) {
        return;
    }
    let frame = protocol::build_device_setting_club(id);
    log.tx(&format!(
        "DeviceSetting club={} (0x{:02x}) from simulator '{code}' [SIM-ONLY — would write, no radar]: {}",
        protocol::club_name(id),
        id,
        hexdump(&frame)
    ));
    *current = Some(id);
}

// ------------------------------------------------------------------------ main

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // ---- effective settings: config file > built-in default ----
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE));
    let (cfg, config_created) = load_config(&config_path)?;

    let device = cfg.device.clone().unwrap_or_else(|| "SC4PRO".to_string());

    let ack_mode = match cfg.ack_mode.as_deref() {
        Some(s) => parse_ack_mode(s)?,
        None => AckMode::Auto,
    };

    let custom_reply = match ack_mode {
        AckMode::Custom => match cfg.reply_hex.as_deref().and_then(parse_hex) {
            Some(b) => {
                println!("custom reply ({} bytes): {}", b.len(), hexdump(&b));
                Some(b)
            }
            None => bail!("ack_mode custom requires a valid reply_hex in the config file"),
        },
        _ => None,
    };

    let console_only = cfg.console_only.unwrap_or(false);
    let log_path = if console_only {
        None
    } else {
        Some(
            cfg.log
                .clone()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_LOG)),
        )
    };
    let scan_secs = cfg.scan_secs.unwrap_or(20);
    let write_without_response = cfg.write_without_response.unwrap_or(false);
    let poll_secs = cfg.poll_secs.unwrap_or(2.0);

    // Resolve the club early so a typo fails before the scan, not after connect.
    let club_id = match cfg.club.as_deref() {
        Some(name) => match protocol::club_from_name(name) {
            Some(id) => Some(id),
            None => bail!(
                "unknown club '{}' — try: driver, 3w-7w, 3h-7h, 3i-9i, pw, gw, sw, lw, putter",
                name
            ),
        },
        None => None,
    };

    // Misread filter: drop shots whose launch angle was not measured
    // (115° sentinel / implausible) instead of forwarding them with the
    // fallback angle. Off by default.
    let ignore_missing_launch = cfg.ignore_missing_launch_angle.unwrap_or(false);
    // Launch angle assumed for misread shots that are forwarded (CSV / SSE /
    // simulator bridge). Validated early so a bad value fails at startup.
    let fallback_vla = resolve_fallback_launch_angle(cfg.fallback_launch_angle_deg)?;

    // ---- CSV shot export settings (validated even when disabled, so typos
    // surface at startup) ----
    let csv_cfg = cfg.csv.unwrap_or_default();
    let csv_enabled = csv_cfg.enabled.unwrap_or(false);
    let csv_fields = parse_csv_fields(csv_cfg.fields.as_ref())?;
    let csv_path = resolve_csv_file(
        &csv_cfg
            .file
            .clone()
            .unwrap_or_else(|| DEFAULT_CSV_FILE.to_string()),
    );

    // ---- HTTP API server settings ----
    let http_cfg = cfg.http.unwrap_or_default();
    let http_enabled = http_cfg.enabled.unwrap_or(false);
    let http_addr = resolve_http_addr(&http_cfg)?;

    // ---- simulator bridge settings ----
    let sim_cfg = cfg.sim.unwrap_or_default();
    let sim_enabled = sim_cfg.enabled.unwrap_or(true);
    let sim_addr = resolve_sim_addr(&sim_cfg)?;
    let device_id = sim_cfg
        .device_id
        .clone()
        .unwrap_or_else(|| openconnect::DEFAULT_DEVICE_ID.to_string());
    let sim_retry_secs = sim_cfg.retry_secs.unwrap_or(5.0);
    let club_sync = sim_cfg.club_sync.unwrap_or(true);

    // ---- test modes ----
    let demo_shot = cfg.demo_shot.unwrap_or(false);
    let demo_count = cfg.demo_count.unwrap_or(1);
    let sim_only = cfg.sim_only.unwrap_or(false);
    if demo_shot && !sim_enabled {
        bail!("demo_shot requires the simulator bridge (sim.enabled: true)");
    }
    if sim_only && !sim_enabled {
        bail!("sim_only requires the simulator bridge (sim.enabled: true)");
    }

    let log = Arc::new(Logger::new(log_path)?);
    log.info(&format!(
        "config={}{}",
        config_path.display(),
        if config_created {
            " (created with defaults)"
        } else {
            ""
        }
    ));
    log.info(&format!(
        "platform={}/{} device='{}' ack={:?} write={} scan={}s poll={}s club={} misreads={} sim={} csv={} http={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        device,
        ack_mode,
        if write_without_response {
            "without-response"
        } else {
            "with-response"
        },
        scan_secs,
        if poll_secs > 0.0 {
            format!("{:.1}", poll_secs)
        } else {
            "off".to_string()
        },
        match club_id {
            Some(id) => protocol::club_name(id).to_string(),
            None => "off".to_string(),
        },
        if ignore_missing_launch {
            "drop".to_string()
        } else {
            format!("fallback({fallback_vla}°)")
        },
        if sim_enabled {
            format!(
                "{sim_addr} as '{device_id}' (retry {:.0}s, club_sync={})",
                sim_retry_secs, club_sync
            )
        } else {
            "off".to_string()
        },
        if csv_enabled {
            format!("{} ({} fields)", csv_path.display(), csv_fields.len())
        } else {
            "off".to_string()
        },
        if http_enabled {
            http_addr.clone()
        } else {
            "off".to_string()
        },
    ));

    // HTTP API server (if enabled): state shared with the HTTP handlers;
    // club commands travel to the capture loop (the single BLE writer)
    // over `http_club_rx`. Bind before spawning so a port clash fails
    // loudly at startup.
    let (http_club_tx, mut http_club_rx) = mpsc::unbounded_channel::<httpserver::ClubCmd>();
    let http_state = if http_enabled {
        Some(httpserver::ServerState::new(
            device.clone(),
            sim_enabled,
            sim_addr.clone(),
            http_club_tx,
            fallback_vla,
        ))
    } else {
        None
    };
    if let Some(st) = &http_state {
        let listener = tokio::net::TcpListener::bind(&http_addr)
            .await
            .with_context(|| format!("cannot bind HTTP API on {http_addr}"))?;
        log.info(&format!(
            "HTTP API on {http_addr} — GET /status, GET /shots (SSE), PUT /club"
        ));
        let st2 = st.clone();
        let lg = log.clone();
        tokio::spawn(async move { httpserver::serve(listener, st2, lg).await });
    }

    // Simulator bridge (Open Connect TCP/JSON), if enabled. sim_rx carries
    // simulator-originated events (201 player info, 200 acks) back to the
    // capture loop / demo mode. The reader always forwards them; club_sync
    // only gates whether the capture loop applies PlayerClub events.
    let (sim_tx, mut sim_rx) = mpsc::channel::<openconnect::SimEvent>(16);
    let bridge_tx = if sim_enabled {
        Some(
            openconnect::Bridge::new(
                sim_addr.clone(),
                device_id.clone(),
                Duration::from_secs_f64(sim_retry_secs),
                fallback_vla,
            )
            .spawn(
                log.clone(),
                Some(sim_tx),
                http_state
                    .as_ref()
                    .map(|s| s.sim_connected.clone()),
            ),
        )
    } else {
        None
    };

    if demo_shot {
        // Smoke test: synthetic shots through the bridge — validates the
        // simulator path without radar or BLE.
        //
        // Spacing matters: Muni Golf shows "not ready" and drops shots sent
        // too soon after the previous one (observed 2026-12-19: a driver
        // 1.5 s after a 7-iron was ACKed 200 but never rendered; even 10 s
        // spacing lost one shot in a range session). 15 s is what the user
        // waits in real usage. Real radar sessions are naturally paced by
        // the golf swing, so this only affects demos.
        const DEMO_SPACING: Duration = Duration::from_secs(15);
        const DEMO_ACK_TIMEOUT: Duration = Duration::from_secs(50);
        let tx = bridge_tx.as_ref().unwrap();
        // No capture loop in demo mode: PUT /club answers 503.
        drop(http_club_rx);
        log.info(&format!(
            "demo mode: sending {} synthetic shot(s) through the simulator bridge ({:.0}s apart) ...",
            demo_count,
            DEMO_SPACING.as_secs_f64()
        ));
        for i in 0..demo_count {
            let variant = openconnect::demo_shot_data_variant(i);
            // HTTP API (if enabled): synthetic shots also stream to SSE
            // subscribers, so the endpoint can be tested without a radar.
            if let Some(h) = &http_state {
                h.shots.fetch_add(1, Ordering::Relaxed);
                let _ = h.shots_tx.send(httpserver::shot_event_json(
                    i as u64 + 1,
                    &variant,
                    None,
                    h.fallback_deg,
                ));
            }
            if tx
                .send(openconnect::BridgeMsg::Shot(variant))
                .await
                .is_err()
            {
                bail!("bridge channel closed");
            }
            if i + 1 < demo_count {
                tokio::time::sleep(DEMO_SPACING).await;
            }
        }
        // Wait for the simulator to answer the LAST shot. Acks that arrived
        // during the send loop (ready ping, earlier shots) are stale for
        // confirmation purposes — drain them first. Muni can be very slow
        // right after startup (observed ~40 s batching its responses) but
        // does answer; the first fresh event is enough proof. Warn on
        // timeout (shots were sent, just unconfirmed).
        while sim_rx.try_recv().is_ok() {}
        match tokio::time::timeout(DEMO_ACK_TIMEOUT, sim_rx.recv()).await {
            Ok(Some(ev)) => {
                log.info(&format!(
                    "demo mode: simulator responded ({ev:?}) — shots delivered; check your simulator for the ball flights"
                ));
            }
            Ok(None) => {
                log.warn("demo mode: event channel closed before the simulator answered");
            }
            Err(_) => {
                log.warn(&format!(
                    "demo mode: no simulator response within {}s — shots were sent but unconfirmed; check your simulator (it may still be processing)",
                    DEMO_ACK_TIMEOUT.as_secs()
                ));
            }
        }
        return Ok(());
    }

    if sim_only {
        // Sim-only mode: no BLE/radar. Run the bridge and watch for club
        // changes from the simulator, logging the DeviceSetting frame that
        // WOULD be written — for testing club sync without the SC4 Pro.
        log.info(
            "sim-only mode: listening for club changes from the simulator — change club in your sim; Ctrl+C to quit",
        );
        // No capture loop in sim-only mode: PUT /club answers 503.
        drop(http_club_rx);
        let mut current_club: Option<u8> = None;
        let mut last_sim_club_code: Option<String> = None;
        loop {
            tokio::select! {
                ev = sim_rx.recv() => {
                    match ev {
                        Some(openconnect::SimEvent::PlayerClub(code)) => {
                            sim_only_club_change(
                                &code, &mut current_club, &mut last_sim_club_code, &log,
                            );
                        }
                        // Shot acks are already logged by the reader.
                        Some(openconnect::SimEvent::ShotAck) => {}
                        None => {
                            log.warn("simulator event channel closed — exiting");
                            break;
                        }
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    log.info("sim-only mode: interrupted — exiting");
                    break;
                }
            }
        }
        return Ok(());
    }

    // CSV exporter (if enabled): file created/overwritten here with the
    // header row; one row appended per completed radar shot.
    let mut csv_out = if csv_enabled {
        Some(CsvExport::new(&csv_path, csv_fields, fallback_vla)?)
    } else {
        None
    };

    let manager = Manager::new()
        .await
        .context("BLE manager init failed — is Bluetooth turned on?")?;
    let adapters = manager
        .adapters()
        .await
        .context("no Bluetooth adapter found")?;
    log.info(&format!("bluetooth adapters found: {}", adapters.len()));
    let central: Adapter = adapters
        .into_iter()
        .next()
        .context("no Bluetooth adapter found")?;

    log.info(&format!(
        "scanning up to {}s for '{}' ...",
        scan_secs, device
    ));
    central.start_scan(ScanFilter::default()).await?;

    let target = find_device(&central, &device, Duration::from_secs(scan_secs), &log).await?;
    central.stop_scan().await.ok();

    log.info(&format!("connecting to {} ...", target.address()));
    target
        .connect_with_timeout(Duration::from_secs(15))
        .await
        .context("connect failed — is the device paired, in range, and E6 closed?")?;
    log.info("connected; discovering services ...");
    target.discover_services().await?;

    // GATT dump — confirms we are talking to the right device and gives the
    // full characteristic list for post-run analysis.
    let chars = target.characteristics();
    log.info(&format!("GATT: {} characteristics:", chars.len()));
    for c in chars.iter() {
        log.info(&format!("  char {} props={:?}", c.uuid, c.properties));
    }

    let write_uuid = Uuid::parse_str(WRITE_UUID)?;
    let notify_uuid = Uuid::parse_str(NOTIFY_UUID)?;
    let write_char = chars
        .iter()
        .find(|c| c.uuid == write_uuid)
        .context("write characteristic 50340002 not found — wrong device?")?
        .clone();
    let notify_char = chars
        .iter()
        .find(|c| c.uuid == notify_uuid)
        .context("notify characteristic 50340003 not found — wrong device?")?
        .clone();
    log.info(&format!(
        "write char {} props={:?}; notify char {} props={:?}",
        write_char.uuid, write_char.properties, notify_char.uuid, notify_char.properties
    ));

    target.subscribe(&notify_char).await?;
    let mut notifications = target.notifications().await?;
    if let Some(h) = &http_state {
        h.radar_connected.store(true, Ordering::Relaxed);
    }
    log.info(&format!(
        "subscribed to 50340003 — hit some shots! (ShotReady re-arm poll every {}s; Ctrl+C to quit)",
        if poll_secs > 0.0 { format!("{:.1}", poll_secs) } else { "off".to_string() }
    ));

    let write_type = if write_without_response {
        WriteType::WithoutResponse
    } else {
        WriteType::WithResponse
    };

    // Club selection (DeviceSetting 0x6F): send once after subscribe, like E6
    // does on club change. The device answers with `53 6f 01 ...` (result=1),
    // which shows up in the RX log.
    if let Some(id) = club_id {
        let frame = protocol::build_device_setting_club(id);
        match target.write(&write_char, &frame, write_type).await {
            Ok(()) => log.tx(&format!(
                "DeviceSetting club={} (0x{:02x}): {}",
                protocol::club_name(id),
                id,
                hexdump(&frame)
            )),
            Err(e) => log.warn(&format!("club-set write failed: {e}")),
        }
    }

    let reasm = Mutex::new(protocol::ShotReassembler::default());
    let stats = Mutex::new(AckStats::default());

    // Club state: what the radar believes is selected. Seeded from config/
    // CLI; the simulator's 201 player messages can change it mid-session.
    let mut current_club = club_id;
    let mut last_sim_club_code: Option<String> = None;
    if let Some(h) = &http_state {
        *h.club.lock().unwrap() = current_club;
    }
    let sim_events_enabled = sim_enabled && club_sync;

    let sig = tokio::signal::ctrl_c();
    tokio::pin!(sig);
    let mut ticker = tokio::time::interval(Duration::from_secs(5));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_stale_key: Option<(u16, u8)> = None;

    // ShotReady keep-alive: re-arms the device for the next shot (E6 polls
    // ~5 s; live test #2 showed shots after the first produce nothing without
    // it). When disabled, park the ticker at an hour so it never fires.
    let poll_enabled = poll_secs > 0.0;
    let poll_period = if poll_enabled {
        Duration::from_secs_f64(poll_secs)
    } else {
        Duration::from_secs(3600)
    };
    let mut poll_ticker = tokio::time::interval(poll_period);
    poll_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            n = notifications.next() => {
                match n {
                    Some(vn) => {
                        if vn.uuid != notify_uuid {
                            log.rx(&format!("(char {}): {}", vn.uuid, hexdump(&vn.value)));
                            continue;
                        }
                        // SC4 Pro sends whole 20-byte frames per notification.
                        log.rx(&format!("{}B: {}", vn.value.len(), hexdump(&vn.value)));
                        process_frame(
                            &vn.value, &target, &write_char, write_type,
                            ack_mode, &custom_reply, &reasm, &stats, &bridge_tx,
                            csv_out.as_mut(), current_club, http_state.as_ref(),
                            ignore_missing_launch, &log,
                        ).await;
                    }
                    None => {
                        log.warn("notification stream ended — disconnecting");
                        if let Some(h) = &http_state {
                            h.radar_connected.store(false, Ordering::Relaxed);
                        }
                        break;
                    }
                }
            }
            // Simulator-originated events: club changes (201 player info)
            // and shot acks (200). Pending-forever when club sync is off so
            // the branch never fires (acked events just accumulate in the
            // channel; the reader's try_send then drops them — harmless).
            ev = async {
                if sim_events_enabled {
                    sim_rx.recv().await
                } else {
                    std::future::pending::<Option<openconnect::SimEvent>>().await
                }
            } => {
                match ev {
                    Some(openconnect::SimEvent::PlayerClub(code)) => {
                        apply_sim_club(
                            &code, &mut current_club, &mut last_sim_club_code,
                            &target, &write_char, write_type, &log,
                        ).await;
                        if let Some(h) = &http_state {
                            *h.club.lock().unwrap() = current_club;
                        }
                    }
                    // 200 acks are already logged by the reader; nothing to do.
                    Some(openconnect::SimEvent::ShotAck) => {}
                    None => {}
                }
            }
            // Club selection via the HTTP API (PUT /club): this loop is the
            // single BLE writer, so the command is executed here and the
            // result reported back to the HTTP handler.
            cmd = http_club_rx.recv() => {
                if let Some(httpserver::ClubCmd { id, reply }) = cmd {
                    let frame = protocol::build_device_setting_club(id);
                    match target.write(&write_char, &frame, write_type).await {
                        Ok(()) => {
                            log.tx(&format!(
                                "DeviceSetting club={} (0x{:02x}) via HTTP: {}",
                                protocol::club_name(id),
                                id,
                                hexdump(&frame)
                            ));
                            current_club = Some(id);
                            if let Some(h) = &http_state {
                                *h.club.lock().unwrap() = Some(id);
                            }
                            let _ = reply.send(Ok(()));
                        }
                        Err(e) => {
                            log.warn(&format!("HTTP club-set write failed: {e}"));
                            let _ = reply.send(Err(format!("BLE write failed: {e}")));
                        }
                    }
                }
            }
            _ = ticker.tick() => {
                let mut r = reasm.lock().unwrap();
                r.tick();
                if let Some((idx, got, age)) = r.oldest_stale(Duration::from_secs(3)) {
                    let key = (idx, got);
                    if Some(key) != last_stale_key {
                        last_stale_key = Some(key);
                        log.warn(&format!(
                            "shot idx={idx} stalled: {got}/6 sub-packets, oldest {:.1}s old — \
                             device is waiting for an ACK it likes (check ack_mode in the config)",
                            age.as_secs_f64()
                        ));
                    }
                } else {
                    last_stale_key = None;
                }
            }
            _ = poll_ticker.tick() => {
                if poll_enabled {
                    let in_flight = reasm.lock().unwrap().has_pending();
                    if !in_flight {
                        let frame = protocol::build_shot_ready();
                        match target.write(&write_char, &frame, write_type).await {
                            Ok(()) => log.tx("ShotReady keep-alive poll (re-arm)"),
                            Err(e) => log.warn(&format!("ShotReady poll write failed: {e}")),
                        }
                    }
                }
            }
            _ = sig.as_mut() => {
                log.info("Ctrl+C received — shutting down");
                break;
            }
        }
    }

    {
        let s = stats.lock().unwrap();
        let r = reasm.lock().unwrap();
        log.info(&format!(
            "summary: shots_completed={} acks_sent={} write_errors={} incomplete_timeouts={}",
            r.completed, s.sent, s.write_errors, r.incomplete_timeouts
        ));
    }

    target.disconnect().await.ok();
    log.info("--- sc4-capture stop ---");
    Ok(())
}
