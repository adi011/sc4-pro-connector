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
//! Settings live in a YAML config file (`sc4-capture.yaml`, created with
//! defaults if missing); command-line flags override file values.
//!
//!   sc4-capture                    # scan for "SC4PRO", auto-ACK (confirmed 20-byte format)
//!   sc4-capture --club 5i          # also announce club selection (DeviceSetting 0x6F)
//!   sc4-capture --sim muni         # forward shots to Muni Golf (Open Connect TCP/JSON)
//!   sc4-capture --sim gspro        # forward shots to GSPro (127.0.0.1:921)
//!   sc4-capture --config my.yaml   # use a different config file
//!   sc4-capture --ack-mode 7byte   # A/B test: ACK without the reserved byte
//!   sc4-capture --ack-mode off     # passive listener (reproduces the seq=1 stall)
//!   sc4-capture --console-only     # no log file

mod openconnect;
mod protocol;

use anyhow::{bail, Context, Result};
use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Adapter, Manager, Peripheral};
use chrono::Local;
use clap::{Parser, ValueEnum};
use futures::StreamExt;
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

const WRITE_UUID: &str = "50340002-2065-6964-6461-63676e697773"; // host -> device (write)
const NOTIFY_UUID: &str = "50340003-2065-6964-6461-63676e697773"; // device -> host (notify)
const DEFAULT_LOG: &str = "live_test.log";

// --------------------------------------------------------------------------- CLI

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum AckMode {
    /// Confirmed 20-byte ACK (HCI-sniffed from E6 Connect 2026-12-19):
    /// 53 73 idx_lo idx_hi seq 00*13 45 cksum
    #[value(name = "auto")]
    Auto,
    /// Legacy truncated 7-byte variant (pre-sniff hypothesis; device ignored
    /// it in live test #1 — kept only for A/B experiments)
    #[value(name = "7byte")]
    SevenByte,
    /// No ACK at all (passive listener — device stalls after seq=1)
    #[value(name = "off")]
    Off,
    /// Send --reply-hex bytes verbatim for every shot sub-packet
    #[value(name = "custom")]
    Custom,
}

#[derive(Parser)]
#[command(name = "sc4-capture", version, about)]
struct Cli {
    /// Config file (default: sc4-capture.yaml in the current directory;
    /// created with defaults if missing). CLI flags override file values.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Device name substring or MAC address (colons/spaces optional)
    #[arg(long)]
    device: Option<String>,

    /// ACK engine mode (auto|7byte|off|custom)
    #[arg(long, value_enum)]
    ack_mode: Option<AckMode>,

    /// Raw hex bytes (whitespace allowed) sent verbatim per shot sub-packet;
    /// only used with ack_mode custom
    #[arg(long)]
    reply_hex: Option<String>,

    /// Log file path (default: live_test.log in the current directory)
    #[arg(long)]
    log: Option<PathBuf>,

    /// Print to console only; do not write a log file
    #[arg(long)]
    console_only: bool,

    /// Seconds to scan for the device before giving up
    #[arg(long)]
    scan_secs: Option<u64>,

    /// Use write-without-response instead of write-with-response.
    /// (E6 Connect uses write-WITH-response — that is the default here.)
    #[arg(long)]
    write_without_response: bool,

    /// ShotReady (0x77) keep-alive interval in seconds; 0 disables it.
    /// The device re-arms for the next shot only after a ShotReady frame —
    /// E6 polls this every ~5 s. Live test #2: without it, shots after the
    /// first produced nothing. Default 2 s; polls are skipped while a shot
    /// handshake is in flight.
    #[arg(long)]
    poll_secs: Option<f64>,

    /// Club to announce to the device on connect (DeviceSetting 0x6F,
    /// HCI-verified against E6 2026-12-19). Accepts the full SC4 Pro bag:
    /// driver, 3w-7w, 3h-7h (hybrid), 3i-9i, pw, gw, sw, lw, putter
    /// (dashes/case optional). Sent once after subscribe; the device keeps
    /// it until changed. E6 re-sends only on club change.
    #[arg(long)]
    club: Option<String>,

    /// Forward decoded shots to a golf simulator over GSPro Open Connect
    /// (TCP + newline-delimited JSON). Presets: muni (127.0.0.1:9210),
    /// gspro (127.0.0.1:921), or a literal host:port. Overrides the config
    /// file's sim settings — and re-enables the bridge if sim.enabled is
    /// false there.
    #[arg(long)]
    sim: Option<String>,

    /// DeviceID reported to the simulator (Open Connect DeviceID field)
    #[arg(long)]
    device_id: Option<String>,

    /// Simulator reconnect interval in seconds while the connection is down
    #[arg(long)]
    sim_retry: Option<f64>,

    /// Smoke test: send synthetic shots through the simulator bridge and
    /// exit — no BLE/radar needed. Requires the sim bridge to be enabled.
    #[arg(long)]
    demo_shot: bool,

    /// Number of synthetic shots for --demo-shot (default 1; they cycle
    /// through 7-iron / driver / PW presets so they are distinguishable)
    #[arg(long, default_value_t = 1)]
    demo_count: u32,

    /// Run the simulator bridge WITHOUT the radar: log club changes from
    /// the simulator (including the DeviceSetting frame that would be
    /// written) instead of capturing shots. For testing club sync when the
    /// SC4 Pro is unavailable. Requires the sim bridge to be enabled.
    #[arg(long)]
    sim_only: bool,
}

// ---------------------------------------------------------------------- config

const DEFAULT_CONFIG_FILE: &str = "sc4-capture.yaml";

/// Written verbatim when the config file does not exist yet. Keep it valid
/// YAML and ASCII (it is shown to the user as the reference documentation).
const DEFAULT_CONFIG_TEMPLATE: &str = r#"# sc4-capture configuration
#
# Every value is optional; what you see here are the defaults.
# Command-line flags override this file (e.g. --sim gspro).
# Delete this file to get a fresh copy of the defaults.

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

# GSPro Open Connect simulator bridge
sim:
  # false = disable the bridge entirely (pure BLE capture)
  enabled: true
  # muni (127.0.0.1:9210) | gspro (127.0.0.1:921) | host:port
  target: muni
  # optional port override, e.g. 9211 (overrides the target's port)
  port: null
  # DeviceID string reported to the simulator
  device_id: SC4Pro Bridge 1.0
  # reconnect interval (seconds) while the simulator is unreachable
  retry_secs: 5.0
  # apply the simulator's club (201 player info) to the radar via
  # DeviceSetting writes; the full SC4 Pro enumeration is mapped
  # (DR, W3-W7, H3-H7, I3-I9, PW, GW, SW, LW, PT) — only W2/H2/I1/I2
  # have no device equivalent
  club_sync: true
"#;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SimConfig {
    enabled: Option<bool>,
    target: Option<String>,
    port: Option<u16>,
    device_id: Option<String>,
    retry_secs: Option<f64>,
    club_sync: Option<bool>,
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
    sim: Option<SimConfig>,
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

/// Replace the port of a resolved `host:port` target (config `sim.port`).
fn apply_port_override(addr: &str, port: u16) -> Result<String> {
    let (host, _) = addr
        .rsplit_once(':')
        .context("sim target must be host:port for a port override")?;
    if host.is_empty() {
        bail!("invalid host in sim target '{addr}'");
    }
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
        assert_eq!(sim.target.as_deref(), Some("muni"));
        assert_eq!(sim.device_id.as_deref(), Some("SC4Pro Bridge 1.0"));
        assert_eq!(sim.retry_secs, Some(5.0));
        assert_eq!(sim.club_sync, Some(true));
        std::fs::remove_file(&p).ok();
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
    fn port_override_replaces_target_port() {
        assert_eq!(apply_port_override("127.0.0.1:9210", 9310).unwrap(), "127.0.0.1:9310");
        assert_eq!(apply_port_override("gspro.local:921", 1234).unwrap(), "gspro.local:1234");
        assert!(apply_port_override("nocolon", 1).is_err());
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

/// Club-change handler for `--sim-only` mode: same dedup/mapping as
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

    // ---- effective settings: CLI flag > config file > built-in default ----
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE));
    let (cfg, config_created) = load_config(&config_path)?;

    let device = cli
        .device
        .clone()
        .or_else(|| cfg.device.clone())
        .unwrap_or_else(|| "SC4PRO".to_string());

    let ack_mode = match cli.ack_mode {
        Some(m) => m,
        None => match cfg.ack_mode.as_deref() {
            Some(s) => parse_ack_mode(s)?,
            None => AckMode::Auto,
        },
    };

    let custom_reply = match ack_mode {
        AckMode::Custom => {
            match cli
                .reply_hex
                .clone()
                .or_else(|| cfg.reply_hex.clone())
                .and_then(|s| parse_hex(&s))
            {
                Some(b) => {
                    println!("custom reply ({} bytes): {}", b.len(), hexdump(&b));
                    Some(b)
                }
                None => bail!(
                    "ack-mode custom requires a valid reply_hex (--reply-hex or config file)"
                ),
            }
        }
        _ => None,
    };

    let console_only = cli.console_only || cfg.console_only.unwrap_or(false);
    let log_path = if console_only {
        None
    } else {
        Some(
            cli.log
                .clone()
                .or_else(|| cfg.log.clone().map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from(DEFAULT_LOG)),
        )
    };
    let scan_secs = cli.scan_secs.or(cfg.scan_secs).unwrap_or(20);
    let write_without_response =
        cli.write_without_response || cfg.write_without_response.unwrap_or(false);
    let poll_secs = cli.poll_secs.or(cfg.poll_secs).unwrap_or(2.0);

    // Resolve the club early so a typo fails before the scan, not after connect.
    let club_id = match cli.club.clone().or_else(|| cfg.club.clone()).as_deref() {
        Some(name) => match protocol::club_from_name(name) {
            Some(id) => Some(id),
            None => bail!(
                "unknown club '{}' — try: driver, 3w-7w, 3h-7h, 3i-9i, pw, gw, sw, lw, putter",
                name
            ),
        },
        None => None,
    };

    // ---- simulator bridge settings ----
    let sim_cfg = cfg.sim.unwrap_or_default();
    let (sim_enabled, sim_addr) = if cli.sim.is_some() || sim_cfg.enabled.unwrap_or(true) {
        let spec = cli
            .sim
            .clone()
            .or_else(|| sim_cfg.target.clone())
            .unwrap_or_else(|| "muni".to_string());
        let base = openconnect::resolve_target(&spec)?;
        let addr = match sim_cfg.port {
            Some(p) => apply_port_override(&base, p)?,
            None => base,
        };
        (true, addr)
    } else {
        (false, String::new())
    };
    let device_id = cli
        .device_id
        .clone()
        .or_else(|| sim_cfg.device_id.clone())
        .unwrap_or_else(|| openconnect::DEFAULT_DEVICE_ID.to_string());
    let sim_retry_secs = cli.sim_retry.or(sim_cfg.retry_secs).unwrap_or(5.0);
    let club_sync = sim_cfg.club_sync.unwrap_or(true);
    if cli.demo_shot && !sim_enabled {
        bail!("--demo-shot requires the simulator bridge (sim.enabled or --sim)");
    }
    if cli.sim_only && !sim_enabled {
        bail!("--sim-only requires the simulator bridge (sim.enabled or --sim)");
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
        "platform={}/{} device='{}' ack={:?} write={} scan={}s poll={}s club={} sim={}",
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
        if sim_enabled {
            format!(
                "{sim_addr} as '{device_id}' (retry {:.0}s, club_sync={})",
                sim_retry_secs, club_sync
            )
        } else {
            "off".to_string()
        },
    ));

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
            )
            .spawn(log.clone(), Some(sim_tx)),
        )
    } else {
        None
    };

    if cli.demo_shot {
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
        log.info(&format!(
            "demo mode: sending {} synthetic shot(s) through the simulator bridge ({:.0}s apart) ...",
            cli.demo_count,
            DEMO_SPACING.as_secs_f64()
        ));
        for i in 0..cli.demo_count {
            if tx
                .send(openconnect::BridgeMsg::Shot(
                    openconnect::demo_shot_data_variant(i),
                ))
                .await
                .is_err()
            {
                bail!("bridge channel closed");
            }
            if i + 1 < cli.demo_count {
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

    if cli.sim_only {
        // Sim-only mode: no BLE/radar. Run the bridge and watch for club
        // changes from the simulator, logging the DeviceSetting frame that
        // WOULD be written — for testing club sync without the SC4 Pro.
        log.info(
            "sim-only mode: listening for club changes from the simulator — change club in your sim; Ctrl+C to quit",
        );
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
                            ack_mode, &custom_reply, &reasm, &stats, &bridge_tx, &log,
                        ).await;
                    }
                    None => {
                        log.warn("notification stream ended — disconnecting");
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
                    }
                    // 200 acks are already logged by the reader; nothing to do.
                    Some(openconnect::SimEvent::ShotAck) => {}
                    None => {}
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
                             device is waiting for an ACK it likes (check --ack-mode)",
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
