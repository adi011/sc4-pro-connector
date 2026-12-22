//! SC4 Pro wire protocol: framing, checksum, shot-ACK building, shot reassembly
//! and decoding.
//!
//! Ground truth: reverse-engineered from the Voice Caddie S app v1.2.09 (IL2CPP)
//! and validated against 199 E6-logged shots. See `../analysis/PROTOCOL.md`.
//!
//! Frame (both directions):  `[0x53] [cmd] [payload...] [0x45] [checksum]`
//! Checksum: sum of ALL bytes including checksum ≡ 0 (mod 256).

use std::collections::HashMap;

pub const FIRST_BYTE: u8 = 0x53; // 'S'
pub const END_BYTE: u8 = 0x45; // 'E'

pub const CMD_SHOT: u8 = 0x73;
#[allow(dead_code)]
pub const CMD_SYNC: u8 = 0x74;
pub const CMD_SHOT_READY: u8 = 0x77;
pub const CMD_DEVICE_INFO: u8 = 0x64;
pub const CMD_DEVICE_SETTING: u8 = 0x6F;

// ------------------------------------------------------------- club selection
//
// HCI-sniffed from E6 Connect on 2026-12-19 (`analysis/e6_club_select_clean.pcapng`):
// when the user changes the club in E6, the app writes one DeviceSetting (0x6F)
// frame per selection; the device answers each with `53 6f 01 00*13 45 f8`
// (result=1, accepted). The club byte sits at payload[13] and was mapped
// against a full 13-club bag shuffle (one selection at a time, user-confirmed).

// Full club enumeration, recovered from the SC4 Pro app's IL2CPP dump
// (`UserPreferences.ClubType`) and cross-validated against ALL 13 HCI-verified
// bytes from the E6 bag shuffle — exact match, no gaps left:
//   W1=0x00 (driver; "1-wood"), W3=0x01, W4=0x02, W5=0x03, W6=0x04, W7=0x05,
//   U3=0x06, U4=0x07, U5=0x08, U6=0x09, U7=0x0A (U = "Utility" = hybrid in
//   the app's naming), I3=0x0B, I4=0x0C..I9=0x11, PW=0x12, GW=0x13, SW=0x14,
//   LW=0x15, PT=0x16 (putter), ST=0x17 (meaning unknown; no sim equivalent).
// There is NO 2-wood (W2), no 1-/2-iron, and no 2-hybrid in the enumeration.

pub const CLUB_DRIVER: u8 = 0x00; // W1
pub const CLUB_3_WOOD: u8 = 0x01; // W3
pub const CLUB_4_WOOD: u8 = 0x02; // W4
pub const CLUB_5_WOOD: u8 = 0x03; // W5
pub const CLUB_6_WOOD: u8 = 0x04; // W6
pub const CLUB_7_WOOD: u8 = 0x05; // W7
pub const CLUB_3_HYBRID: u8 = 0x06; // U3
pub const CLUB_4_HYBRID: u8 = 0x07; // U4
pub const CLUB_5_HYBRID: u8 = 0x08; // U5
pub const CLUB_6_HYBRID: u8 = 0x09; // U6
pub const CLUB_7_HYBRID: u8 = 0x0A; // U7
pub const CLUB_3_IRON: u8 = 0x0B; // I3
pub const CLUB_4_IRON: u8 = 0x0C; // I4
pub const CLUB_5_IRON: u8 = 0x0D; // I5
pub const CLUB_6_IRON: u8 = 0x0E; // I6
pub const CLUB_7_IRON: u8 = 0x0F; // I7
pub const CLUB_8_IRON: u8 = 0x10; // I8
pub const CLUB_9_IRON: u8 = 0x11; // I9
pub const CLUB_PW: u8 = 0x12;
pub const CLUB_GW: u8 = 0x13;
pub const CLUB_SW: u8 = 0x14;
pub const CLUB_LW: u8 = 0x15;
pub const CLUB_PT: u8 = 0x16;
pub const CLUB_ST: u8 = 0x17;

/// Club id -> display name. Hybrids are "Utility N" in the SC4 Pro app's
/// naming; the golf-standard "N-hybrid" is used here (matches sim codes H3-H7).
pub fn club_name(id: u8) -> &'static str {
    match id {
        CLUB_DRIVER => "driver",
        CLUB_3_WOOD => "3-wood",
        CLUB_4_WOOD => "4-wood",
        CLUB_5_WOOD => "5-wood",
        CLUB_6_WOOD => "6-wood",
        CLUB_7_WOOD => "7-wood",
        CLUB_3_HYBRID => "3-hybrid",
        CLUB_4_HYBRID => "4-hybrid",
        CLUB_5_HYBRID => "5-hybrid",
        CLUB_6_HYBRID => "6-hybrid",
        CLUB_7_HYBRID => "7-hybrid",
        CLUB_3_IRON => "3-iron",
        CLUB_4_IRON => "4-iron",
        CLUB_5_IRON => "5-iron",
        CLUB_6_IRON => "6-iron",
        CLUB_7_IRON => "7-iron",
        CLUB_8_IRON => "8-iron",
        CLUB_9_IRON => "9-iron",
        CLUB_PW => "PW",
        CLUB_GW => "GW",
        CLUB_SW => "SW",
        CLUB_LW => "LW",
        CLUB_PT => "putter",
        CLUB_ST => "ST",
        _ => "unknown",
    }
}

/// Flexible club-name parsing for the CLI: case-insensitive, dashes/spaces
/// optional. Returns `None` for unknown names.
pub fn club_from_name(name: &str) -> Option<u8> {
    let n: String = name
        .chars()
        .filter(|c| !matches!(c, '-' | ' ' | '_' | '/'))
        .collect::<String>()
        .to_ascii_lowercase();
    match n.as_str() {
        "driver" | "drv" | "d" => Some(CLUB_DRIVER),
        "3wood" | "3w" => Some(CLUB_3_WOOD),
        "4wood" | "4w" => Some(CLUB_4_WOOD),
        "5wood" | "5w" => Some(CLUB_5_WOOD),
        "6wood" | "6w" => Some(CLUB_6_WOOD),
        "7wood" | "7w" => Some(CLUB_7_WOOD),
        "3hybrid" | "3h" | "3hy" | "utility3" | "u3" => Some(CLUB_3_HYBRID),
        "4hybrid" | "4h" | "4hy" | "utility4" | "u4" => Some(CLUB_4_HYBRID),
        "5hybrid" | "5h" | "5hy" | "utility5" | "u5" => Some(CLUB_5_HYBRID),
        "6hybrid" | "6h" | "6hy" | "utility6" | "u6" => Some(CLUB_6_HYBRID),
        "7hybrid" | "7h" | "7hy" | "utility7" | "u7" => Some(CLUB_7_HYBRID),
        "3iron" | "3i" => Some(CLUB_3_IRON),
        "4iron" | "4i" => Some(CLUB_4_IRON),
        "5iron" | "5i" => Some(CLUB_5_IRON),
        "6iron" | "6i" => Some(CLUB_6_IRON),
        "7iron" | "7i" => Some(CLUB_7_IRON),
        "8iron" | "8i" => Some(CLUB_8_IRON),
        "9iron" | "9i" => Some(CLUB_9_IRON),
        "pw" | "pitching" | "pitchingwedge" => Some(CLUB_PW),
        "gw" => Some(CLUB_GW),
        "sw" | "sand" | "sandwedge" => Some(CLUB_SW),
        "lw" | "lob" | "lobwedge" => Some(CLUB_LW),
        "pt" | "putter" => Some(CLUB_PT),
        _ => None,
    }
}

/// Map an Open Connect simulator club code (the `Player.Club` field of a
/// `Code:201` player-information message from GSPro/Muni) to an SC4 Pro club
/// id.
///
/// Simulator vocabulary (GSPro Open Connect docs + client implementations):
/// `DR`, `W2`-`W7`, `H2`-`H7`, `I1`-`I9`, `PW`, `GW`, `SW`, `LW`, `PT`.
/// The SC4 Pro's full club enumeration (see constants above) covers almost
/// all of it; unmappable codes are the ones the device enumeration simply
/// doesn't have: `W2` (no 2-wood), `H2` (utilities start at U3), `I1`/`I2`
/// (irons start at I3).
pub fn club_from_sim_code(code: &str) -> Option<u8> {
    let c = code.trim().to_ascii_uppercase();
    match c.as_str() {
        "DR" => Some(CLUB_DRIVER),
        "W3" => Some(CLUB_3_WOOD),
        "W4" => Some(CLUB_4_WOOD),
        "W5" => Some(CLUB_5_WOOD),
        "W6" => Some(CLUB_6_WOOD),
        "W7" => Some(CLUB_7_WOOD),
        "H3" => Some(CLUB_3_HYBRID),
        "H4" => Some(CLUB_4_HYBRID),
        "H5" => Some(CLUB_5_HYBRID),
        "H6" => Some(CLUB_6_HYBRID),
        "H7" => Some(CLUB_7_HYBRID),
        "I3" => Some(CLUB_3_IRON),
        "PW" => Some(CLUB_PW),
        "GW" => Some(CLUB_GW),
        "SW" => Some(CLUB_SW),
        "LW" => Some(CLUB_LW),
        "PT" => Some(CLUB_PT),
        _ => {
            // I4..I9 -> 4i..9i
            let mut chars = c.chars();
            match (chars.next(), chars.next()) {
                (Some('I'), Some(d)) if ('4'..='9').contains(&d) => club_from_name(&format!("{d}i")),
                _ => None,
            }
        }
    }
}

/// DeviceSetting club-selection frame (cmd 0x6F), byte-identical to what E6
/// writes (HCI-verified 2026-12-19):
///
/// ```text
/// 53 6f 20 01 01 00*8 01 01 [club] 00 0a 45 cksum   (20 bytes)
/// ```
///
/// Send once when the club changes; the device keeps the setting until the
/// next one (E6 re-sends only on change). The device replies with the ACK
/// `53 6f 01 00*13 45 f8`.
pub fn build_device_setting_club(club: u8) -> Vec<u8> {
    let mut v = vec![
        FIRST_BYTE,
        CMD_DEVICE_SETTING,
        0x20, 0x01, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x01,
        club,
        0x00, 0x0A,
        END_BYTE,
    ];
    let ck = checksum(&v);
    v.push(ck);
    v
}

/// Human-readable name for a command byte (from the app's command table).
pub fn cmd_name(cmd: u8) -> &'static str {
    match cmd {
        0x4E => "AppSetting2",
        0x64 => "DeviceInfo",
        0x6E => "DeviceSetting2",
        0x6F => "DeviceSetting",
        0x72 => "ShotHistory",
        0x73 => "Shot",
        0x74 => "Sync",
        0x75 => "DFU",
        0x76 => "EqSetting",
        0x77 => "ShotReady",
        0x78 => "RemoteControl",
        0x79 => "DeviceStatus",
        _ => "Unknown",
    }
}

/// Checksum byte: `(−sum(bytes)) mod 256`, i.e. the frame sums to 0 mod 256
/// once the checksum byte is appended.
pub fn checksum(bytes: &[u8]) -> u8 {
    let sum: u32 = bytes.iter().map(|&b| b as u32).sum();
    ((256 - (sum % 256)) % 256) as u8
}

/// True if `bytes` is a well-formed frame: `53 … 45 cksum` with a correct checksum.
#[allow(dead_code)]
pub fn frame_valid(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes[0] != FIRST_BYTE || bytes[bytes.len() - 2] != END_BYTE {
        return false;
    }
    let n = bytes.len() - 1;
    checksum(&bytes[..n]) == bytes[n]
}

/// Why a frame is invalid (for diagnostics); `Ok(())` when valid.
pub fn frame_check(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.len() < 4 {
        return Err("too short");
    }
    if bytes[0] != FIRST_BYTE {
        return Err("missing 0x53 start byte");
    }
    if bytes[bytes.len() - 2] != END_BYTE {
        return Err("missing 0x45 end byte at len-2");
    }
    let n = bytes.len() - 1;
    let want = checksum(&bytes[..n]);
    if want != bytes[n] {
        return Err("checksum mismatch");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub cmd: u8,
    /// Bytes between the cmd byte and the 0x45 end byte.
    pub payload: Vec<u8>,
}

/// Parse one complete frame. Returns `None` if the bytes are not a valid frame.
pub fn parse_frame(bytes: &[u8]) -> Option<Frame> {
    if frame_check(bytes).is_err() {
        return None;
    }
    Some(Frame {
        cmd: bytes[1],
        payload: bytes[2..bytes.len() - 2].to_vec(),
    })
}

/// Build a Shot ACK frame (cmd 0x73) echoing `(idx, seq)`.
///
/// GROUND TRUTH — HCI-sniffed from E6 Connect on 2026-12-19: every frame on
/// this wire is a FIXED 20 bytes = `S cmd payload[16] E cksum`. The ACK
/// echoes the sub-packet's `(idx u16 LE, seq u8)` in the first three payload
/// bytes; the remaining 13 payload bytes are zero:
///
/// ```text
/// 53 73 idx_lo idx_hi seq 00*13 45 cksum
/// ```
///
/// E6 sends this as an ATT **Write Request** (write-with-response). The
/// device answers each sub-packet with the next one ~90 ms after the ACK.
pub fn build_shot_ack(idx: u16, seq: u8) -> Vec<u8> {
    let mut v = Vec::with_capacity(21);
    v.push(FIRST_BYTE);
    v.push(CMD_SHOT);
    v.push((idx & 0xFF) as u8);
    v.push((idx >> 8) as u8);
    v.push(seq);
    v.extend(std::iter::repeat(0x00).take(13)); // pad payload to 16 bytes
    v.push(END_BYTE);
    let ck = checksum(&v);
    v.push(ck);
    v
}

/// Legacy truncated ACK variants (pre-sniff static-analysis hypothesis).
/// Live test #1 proved the device IGNORES these — kept only for A/B tests.
/// `include_reserved = true` -> 8 bytes `53 73 idx seq 00 45 ck`;
/// `false` -> 7 bytes without the reserved byte.
pub fn build_shot_ack_legacy(idx: u16, seq: u8, include_reserved: bool) -> Vec<u8> {
    let mut v = Vec::with_capacity(9);
    v.push(FIRST_BYTE);
    v.push(CMD_SHOT);
    v.push((idx & 0xFF) as u8);
    v.push((idx >> 8) as u8);
    v.push(seq);
    if include_reserved {
        v.push(0x00);
    }
    v.push(END_BYTE);
    let ck = checksum(&v);
    v.push(ck);
    v
}

/// E6 Connect's exact ShotReady frame (cmd 0x77), HCI-sniffed 2026-12-19 and
/// replayed by E6 byte-identical every ~5 s while idle:
///
/// ```text
/// 53 77 00 00 73 42 49 d4 00 00 0b a8 1c ca f7 7f 00 00 45 10
/// ```
///
/// The device answers with `53 77 01 00*13 45 F0`. Payload semantics are not
/// decoded (bytes look like static state/config, NOT a live timestamp — E6
/// replayed the identical frame 15+ times over 75 s and the device kept
/// answering), but replay is proven safe by the sniff.
///
/// Purpose in `sc4-capture`: keep-alive / re-arm. Live test #2 showed the
/// device measures the first shot automatically after connect, but after a
/// completed shot it stays idle until the host sends ShotReady (E6 polls it;
/// our tool didn't → shots 2–3 produced nothing).
pub fn build_shot_ready() -> Vec<u8> {
    vec![
        0x53, CMD_SHOT_READY, 0x00, 0x00, 0x73, 0x42, 0x49, 0xD4, 0x00, 0x00, 0x0B, 0xA8,
        0x1C, 0xCA, 0xF7, 0x7F, 0x00, 0x00, END_BYTE, 0x10,
    ]
}

/// DeviceInfo query (cmd 0x64) exactly as E6 sends it while idle:
/// `53 64 00*16 45 04`. The device replies with battery/firmware info.
/// (E6 sends this ~every 10 s; not proven necessary for shot re-arm —
/// ShotReady is the shot-related command. Kept for the next iteration in
/// case DeviceInfo polling turns out to matter too.)
#[allow(dead_code)]
pub fn build_device_info() -> Vec<u8> {
    let mut v = vec![0x53, CMD_DEVICE_INFO];
    v.extend(std::iter::repeat(0x00).take(16));
    v.push(END_BYTE);
    let ck = checksum(&v);
    v.push(ck);
    v
}

/// Shot sub-packet header: `idx u16 LE`, `seq u8`.
pub fn parse_shot_header(payload: &[u8]) -> Option<(u16, u8)> {
    if payload.len() < 3 {
        return None;
    }
    Some((
        u16::from_le_bytes([payload[0], payload[1]]),
        payload[2],
    ))
}

/// Decoded shot metrics (offsets validated against 199 E6-logged shots and,
/// for the three ballistic extras, against the device's own screen readout).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ShotData {
    pub ball_speed_mps: f32,
    pub launch_angle_deg: f32,
    pub launch_direction_deg: f32,
    pub back_spin_rpm: u16,
    pub side_spin_rpm: i16,
    pub spin_axis_deg: f32,
    pub attack_angle_deg: f32,
    pub club_path_deg: f32,
    /// Club (swing) speed, m/s — stream f32 @30. Screen-verified 2026-12-19
    /// (57.3 mph shown on device = 25.61 m/s decoded).
    pub club_speed_mps: f32,
    /// Carry distance, meters — stream f32 @38. Screen-verified (73.7 m).
    pub carry_m: f32,
    /// Apex height, meters — stream f32 @49. Screen-verified (5.0 m).
    pub apex_m: f32,
}

impl ShotData {
    /// Single-line human-readable summary.
    pub fn summary(&self, shot_no: u64, idx: u16) -> String {
        format!(
            "SHOT #{} (idx={}): ball={:.1} m/s ({:.1} mph)  swing={:.1} m/s ({:.1} mph)  \
             carry={:.1} m  apex={:.1} m  launch={:.1}°  dir={:+.1}°  \
             backSpin={} rpm  sideSpin={:+} rpm  spinAxis={:+.2}°  attack={:+.2}°  clubPath={:+.2}°",
            shot_no,
            idx,
            self.ball_speed_mps,
            self.ball_speed_mps * 2.23694,
            self.club_speed_mps,
            self.club_speed_mps * 2.23694,
            self.carry_m,
            self.apex_m,
            self.launch_angle_deg,
            self.launch_direction_deg,
            self.back_spin_rpm,
            self.side_spin_rpm,
            self.spin_axis_deg,
            self.attack_angle_deg,
            self.club_path_deg,
        )
    }
}

/// Decode the 90-byte reassembled stream.
///
/// The stream is built by dropping the first 5 bytes (`53 73 idx_lo idx_hi seq`)
/// of each of the six 20-byte notifications and concatenating the remaining
/// 15 bytes (13 payload + `45` + checksum) in seq order.
pub fn decode_shot(stream: &[u8]) -> Option<ShotData> {
    if stream.len() < 90 {
        return None;
    }
    let f32_at = |o: usize| f32::from_le_bytes([stream[o], stream[o + 1], stream[o + 2], stream[o + 3]]);
    let i16_at = |o: usize| i16::from_le_bytes([stream[o], stream[o + 1]]);
    Some(ShotData {
        ball_speed_mps: f32_at(23),
        launch_angle_deg: f32_at(34),
        launch_direction_deg: f32_at(60),
        back_spin_rpm: u16::from_le_bytes([stream[75], stream[76]]),
        side_spin_rpm: i16_at(77),
        spin_axis_deg: i16_at(79) as f32 / 100.0,
        attack_angle_deg: i16_at(81) as f32 / 100.0,
        club_path_deg: i16_at(83) as f32 / 100.0,
        // Ballistic extras — screen-verified 2026-12-19 (swing 57.3 mph,
        // carry 73.7 m, apex 5.0 m all matched the device readout exactly).
        club_speed_mps: f32_at(30),
        carry_m: f32_at(38),
        apex_m: f32_at(49),
    })
}

/// One in-flight shot: the six 15-byte pieces indexed by seq (1..=6).
#[derive(Debug)]
struct PendingShot {
    pieces: [Option<Vec<u8>>; 6], // pieces[i] = notification bytes [5..20] of seq i+1
    got: u32,                     // bitmask of received seqs
    first_seen: std::time::Instant,
}

impl Default for PendingShot {
    fn default() -> Self {
        Self {
            pieces: [None, None, None, None, None, None],
            got: 0,
            first_seen: std::time::Instant::now(),
        }
    }
}

const SHOT_SUBPACKETS: u32 = 6;
const FULL_MASK: u32 = (1 << SHOT_SUBPACKETS) - 1;
/// Drop an in-flight shot if incomplete for this long (device gave up / ACK wrong).
pub const SHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Collects shot sub-packets per `idx` and emits a decoded shot once all six
/// sub-packets (seq 1..6) have arrived.
#[derive(Debug, Default)]
pub struct ShotReassembler {
    pending: HashMap<u16, PendingShot>,
    pub completed: u64,
    pub incomplete_timeouts: u64,
}

impl ShotReassembler {
    /// Expire in-flight shots that have been incomplete for `SHOT_TIMEOUT`.
    /// Call periodically (from the main loop) as well as from `feed`.
    pub fn tick(&mut self) {
        let before = self.pending.len();
        self.pending
            .retain(|_, p| p.got != FULL_MASK && p.first_seen.elapsed() < SHOT_TIMEOUT);
        self.incomplete_timeouts += (before - self.pending.len()) as u64;
    }

    /// Oldest in-flight shot that has been incomplete for at least `min_age`.
    /// Returns `(idx, subpackets_received, age)` — used for "device stalled"
    /// diagnostics when the ACK format is wrong.
    pub fn oldest_stale(&self, min_age: std::time::Duration) -> Option<(u16, u8, std::time::Duration)> {
        self.pending
            .iter()
            .filter(|(_, p)| p.got != FULL_MASK && p.first_seen.elapsed() >= min_age)
            .min_by_key(|(_, p)| p.first_seen)
            .map(|(idx, p)| (*idx, p.got.count_ones() as u8, p.first_seen.elapsed()))
    }

    /// True while at least one shot is in flight (sub-packets received but not
    /// all six yet). The ShotReady poller uses this to avoid writing in the
    /// middle of a shot handshake.
    pub fn has_pending(&self) -> bool {
        self.pending.values().any(|p| p.got != FULL_MASK)
    }

    /// Feed one *validated* Shot sub-packet (cmd 0x73).
    /// Returns `Some((shot_no, idx, ShotData))` when this completes a shot.
    pub fn feed(&mut self, idx: u16, seq: u8, notification: &[u8]) -> Option<(u64, u16, ShotData)> {
        if seq < 1 || seq > 6 || notification.len() < 20 {
            return None;
        }
        self.tick();

        let entry = self.pending.entry(idx).or_default();
        let bit = 1u32 << (seq - 1);
        if entry.got & bit != 0 {
            // Duplicate seq for this idx — replace the piece (device retransmit?).
            entry.pieces[(seq - 1) as usize] = None;
            entry.got &= !bit;
        }
        entry.pieces[(seq - 1) as usize] = Some(notification[5..20].to_vec());
        entry.got |= bit;

        if entry.got == FULL_MASK {
            let mut stream = Vec::with_capacity(90);
            for piece in entry.pieces.iter() {
                stream.extend_from_slice(piece.as_ref().unwrap());
            }
            self.pending.remove(&idx);
            self.completed += 1;
            return decode_shot(&stream).map(|d| (self.completed, idx, d));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_real_shot_frame() {
        // shot0 buf0 from analysis/vc_shot_dataset.json (E6-logged, valid frame).
        let frame = [
            0x53, 0x73, 0x00, 0x00, 0x01, 0x1A, 0x07, 0x04, 0x0B, 0x28, 0x33, 0x00, 0x00, 0x00,
            0x00, 0x40, 0x41, 0x05, 0x45, 0xE3,
        ];
        assert!(frame_valid(&frame));
        assert_eq!(checksum(&frame[..19]), 0xE3);
    }

    #[test]
    fn all_bytes_sum_to_zero_mod_256() {
        let frame = [
            0x53, 0x73, 0x00, 0x00, 0x01, 0x1A, 0x07, 0x04, 0x0B, 0x28, 0x33, 0x00, 0x00, 0x00,
            0x00, 0x40, 0x41, 0x05, 0x45, 0xE3,
        ];
        let sum: u32 = frame.iter().map(|&b| b as u32).sum();
        assert_eq!(sum % 256, 0);
    }

    #[test]
    fn ack_frame_matches_sniffed_e6_ground_truth() {
        // HCI-sniffed from E6 Connect (capture 2026-12-19): after shot
        // sub-packet (idx=0, seq=1) the device got an ATT Write Request with
        // EXACTLY these 20 bytes, and then sent seq=2 ~90 ms later:
        //   53 73 00 00 01 00*13 45 f4
        let ack = build_shot_ack(0, 1);
        assert_eq!(ack.len(), 20);
        let mut expected = vec![0x53, 0x73, 0x00, 0x00, 0x01]; // S, cmd, idx=0, seq=1
        expected.extend(std::iter::repeat(0x00).take(13)); // 16-byte payload, rest zero
        expected.extend([0x45, 0xF4]); // E + sniffed checksum
        assert_eq!(ack, expected);
        assert!(frame_valid(&ack));
        // Checksums of the other sniffed ACKs (idx=0 seq=2 -> f3, idx=1 seq=1 -> f3).
        assert_eq!(build_shot_ack(0, 2)[19], 0xF3);
        assert_eq!(build_shot_ack(1, 1)[19], 0xF3);
    }

    #[test]
    fn legacy_ack_variants_still_build() {
        // Pre-sniff hypotheses (device ignores these — kept for A/B only).
        let ack = build_shot_ack_legacy(0, 1, true);
        assert_eq!(ack, vec![0x53, 0x73, 0x00, 0x00, 0x01, 0x00, 0x45, 0xF4]);
        assert!(frame_valid(&ack));
        let ack7 = build_shot_ack_legacy(0, 1, false);
        assert_eq!(ack7, vec![0x53, 0x73, 0x00, 0x00, 0x01, 0x45, 0xF4]);
        assert!(frame_valid(&ack7));
    }

    #[test]
    fn keepalive_frames_match_sniffed_e6_bytes() {
        // Exact bytes from analysis/e6_bt_capture.pcapng (E6 idle polling):
        let sr = build_shot_ready();
        assert_eq!(sr.len(), 20);
        assert!(frame_valid(&sr), "ShotReady checksum wrong");
        assert_eq!(
            sr,
            vec![
                0x53, 0x77, 0x00, 0x00, 0x73, 0x42, 0x49, 0xD4, 0x00, 0x00, 0x0B, 0xA8, 0x1C,
                0xCA, 0xF7, 0x7F, 0x00, 0x00, 0x45, 0x10
            ]
        );
        let di = build_device_info();
        assert_eq!(di.len(), 20);
        assert!(frame_valid(&di), "DeviceInfo checksum wrong");
        let mut di_expected = vec![0x53, 0x64];
        di_expected.extend(std::iter::repeat(0x00).take(16));
        di_expected.extend([0x45, 0x04]);
        assert_eq!(di, di_expected);
    }

    #[test]
    fn ack_frame_arbitrary_values() {
        for &(idx, seq) in &[(1u16, 6u8), (0xABCD, 3), (7, 1)] {
            let ack = build_shot_ack(idx, seq);
            assert!(frame_valid(&ack), "invalid ACK for idx={} seq={}", idx, seq);
            let (gi, gs) = parse_shot_header(&ack[2..5]).unwrap();
            assert_eq!((gi, gs), (idx, seq));
        }
    }

    #[test]
    fn sniffed_shot_decodes_to_sane_values() {
        // All six sub-packets of shot idx=0 from the 2026-12-19 HCI capture
        // (user's iron-7 shot). Hand-decoded from the raw stream:
        //   ballSpeed  f32@23 = 0x422B2257 = 42.78 m/s
        //   launchAngle f32@34 = 0x4199FACA = 19.25 deg
        //   launchDir  f32@60 = 0xC0D91596 = -6.78 deg
        //   backSpin   u16@75 = 5955 rpm, sideSpin i16@77 = +190 rpm
        let frames: [&[u8]; 6] = [
            &[0x53, 0x73, 0x00, 0x00, 0x01, 0x1a, 0x0c, 0x13, 0x0c, 0x29, 0x2b, 0x00, 0x0f,
              0x00, 0x00, 0xf0, 0x41, 0x05, 0x45, 0x16],
            &[0x53, 0x73, 0x00, 0x00, 0x02, 0x33, 0x73, 0x75, 0x44, 0x67, 0x66, 0xae, 0x41,
              0x57, 0x22, 0x2b, 0x42, 0x00, 0x45, 0xf2],
            &[0x53, 0x73, 0x00, 0x00, 0x03, 0xd2, 0x13, 0x01, 0x42, 0xca, 0xfa, 0x99, 0x41,
              0xf9, 0x8f, 0xee, 0x42, 0x00, 0x45, 0x74],
            &[0x53, 0x73, 0x00, 0x00, 0x04, 0x22, 0x94, 0x02, 0x43, 0xd8, 0xc1, 0x95, 0x41,
              0x00, 0x30, 0xba, 0x45, 0x00, 0x45, 0x58],
            &[0x53, 0x73, 0x00, 0x00, 0x05, 0x96, 0x15, 0xd9, 0xc0, 0x89, 0xd9, 0x94, 0x41,
              0xea, 0x00, 0x48, 0x00, 0x00, 0x45, 0x43],
            &[0x53, 0x73, 0x00, 0x00, 0x06, 0x43, 0x17, 0xbe, 0x00, 0xb7, 0x00, 0x48, 0xfe,
              0x45, 0xff, 0x00, 0x00, 0x00, 0x45, 0x96],
        ];
        for (i, f) in frames.iter().enumerate() {
            assert!(frame_valid(f), "sniffed frame {} failed checksum", i + 1);
        }
        let mut r = ShotReassembler::default();
        let mut out = None;
        for f in &frames {
            let parsed = parse_frame(f).unwrap();
            let (idx, seq) = parse_shot_header(&parsed.payload).unwrap();
            out = r.feed(idx, seq, f);
        }
        let (_, idx, d) = out.expect("shot should complete on seq=6");
        assert_eq!(idx, 0);
        assert!((d.ball_speed_mps - 42.78).abs() < 0.05, "ball_speed={}", d.ball_speed_mps);
        assert!((d.launch_angle_deg - 19.25).abs() < 0.05, "launch_angle={}", d.launch_angle_deg);
        assert!((d.launch_direction_deg + 6.78).abs() < 0.05, "launch_dir={}", d.launch_direction_deg);
        assert_eq!(d.back_spin_rpm, 5955);
        assert_eq!(d.side_spin_rpm, 190);
        // Ballistic extras (plausibility: smash 42.78/32.27 = 1.33, carry 119 m
        // on an iron — both sane, confirming the new offsets on a second shot).
        assert!((d.club_speed_mps - 32.27).abs() < 0.05, "club_speed={}", d.club_speed_mps);
        assert!((d.carry_m - 119.28).abs() < 0.1, "carry={}", d.carry_m);
        assert!((d.apex_m - 18.72).abs() < 0.1, "apex={}", d.apex_m);
    }

    #[test]
    fn screen_verified_shot_decodes_exact() {
        // Live test #4 (2026-12-19 13:00): user hit ONE shot and read the
        // device's own screen: carry 73.7 m, dir 8.5° R, swing 57.3 mph,
        // ball 78.0 mph, smash 1.36, launch 12.1°, apex 5.0 m, spin 4500 rpm.
        // These six sub-packets must decode to exactly those values.
        let frames: [&[u8]; 6] = [
            &[0x53, 0x73, 0x00, 0x00, 0x01, 0x1A, 0x0C, 0x13, 0x0D, 0x01, 0x14, 0x00, 0x00,
              0x00, 0x00, 0x40, 0x41, 0x05, 0x45, 0x13],
            &[0x53, 0x73, 0x00, 0x00, 0x02, 0x0A, 0x67, 0x75, 0x44, 0x9A, 0x99, 0xA9, 0x41,
              0x99, 0x80, 0x0B, 0x42, 0x00, 0x45, 0x46],
            &[0x53, 0x73, 0x00, 0x00, 0x03, 0xA1, 0xE1, 0xCC, 0x41, 0x55, 0x67, 0x41, 0x41,
              0xA6, 0x67, 0x93, 0x42, 0x00, 0x45, 0x43],
            &[0x53, 0x73, 0x00, 0x00, 0x04, 0x4E, 0x2E, 0xCA, 0x42, 0x7D, 0xB2, 0xA0, 0x40,
              0x00, 0xA0, 0x8C, 0x45, 0x00, 0x45, 0xE9],
            &[0x53, 0x73, 0x00, 0x00, 0x05, 0xE4, 0x6A, 0x08, 0x41, 0x89, 0xD9, 0x94, 0x41,
              0xEA, 0x00, 0x48, 0x00, 0x00, 0x45, 0xF0],
            &[0x53, 0x73, 0x00, 0x00, 0x06, 0x94, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
              0x00, 0x00, 0x00, 0x00, 0x00, 0x45, 0x4A],
        ];
        for (i, f) in frames.iter().enumerate() {
            assert!(frame_valid(f), "frame {} failed checksum", i + 1);
        }
        let mut r = ShotReassembler::default();
        let mut out = None;
        for f in &frames {
            let parsed = parse_frame(f).unwrap();
            let (idx, seq) = parse_shot_header(&parsed.payload).unwrap();
            out = r.feed(idx, seq, f);
        }
        let (_, _, d) = out.expect("shot should complete");
        // Screen: ball 78.0 mph, swing 57.3 mph, carry 73.7 m, apex 5.0 m,
        // launch 12.1°, dir 8.5° right, spin 4500 rpm.
        assert!((d.ball_speed_mps * 2.23694 - 78.0).abs() < 0.2, "ball mph={}", d.ball_speed_mps * 2.23694);
        assert!((d.club_speed_mps * 2.23694 - 57.3).abs() < 0.2, "swing mph={}", d.club_speed_mps * 2.23694);
        assert!((d.carry_m - 73.7).abs() < 0.1, "carry={}", d.carry_m);
        assert!((d.apex_m - 5.0).abs() < 0.1, "apex={}", d.apex_m);
        assert!((d.launch_angle_deg - 12.1).abs() < 0.1, "launch={}", d.launch_angle_deg);
        assert!((d.launch_direction_deg - 8.5).abs() < 0.1, "dir={}", d.launch_direction_deg);
        assert_eq!(d.back_spin_rpm, 4500);
        // Smash factor is derived (78.0/57.3 = 1.36) — not a stream field.
    }

    #[test]
    fn device_setting_club_frames_match_sniffed_e6_bytes() {
        // Ground truth: e6_club_select_clean.pcapng (2026-12-19). The user
        // shuffled all 13 clubs one-by-one; every selection produced exactly
        // one 0x6F write and the device ACKed each (`53 6f 01 00*13 45 f8`).
        // These three frames are verbatim from the sniff (driver / 5-iron / SW).
        let cases: &[(u8, &[u8])] = &[
            (
                CLUB_DRIVER,
                &[0x53, 0x6F, 0x20, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                  0x01, 0x01, 0x00, 0x00, 0x0A, 0x45, 0xCB],
            ),
            (
                CLUB_5_IRON,
                &[0x53, 0x6F, 0x20, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                  0x01, 0x01, 0x0D, 0x00, 0x0A, 0x45, 0xBE],
            ),
            (
                CLUB_SW,
                &[0x53, 0x6F, 0x20, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                  0x01, 0x01, 0x14, 0x00, 0x0A, 0x45, 0xB7],
            ),
        ];
        for (id, expected) in cases {
            let built = build_device_setting_club(*id);
            assert_eq!(built.as_slice(), *expected, "frame mismatch for {}", club_name(*id));
            assert!(frame_valid(&built));
            assert_eq!(built.len(), 20);
        }
        // Name parsing for the full verified bag.
        let bag: &[(&str, u8)] = &[
            ("driver", CLUB_DRIVER), ("3-wood", CLUB_3_WOOD), ("5-wood", CLUB_5_WOOD),
            ("4-hybrid", CLUB_4_HYBRID), ("4-iron", CLUB_4_IRON), ("5-iron", CLUB_5_IRON),
            ("6-iron", CLUB_6_IRON), ("7-iron", CLUB_7_IRON), ("8-iron", CLUB_8_IRON),
            ("9-iron", CLUB_9_IRON), ("pw", CLUB_PW), ("gw", CLUB_GW), ("sw", CLUB_SW),
        ];
        for (name, id) in bag {
            assert_eq!(club_from_name(name), Some(*id), "parse failed: {}", name);
            assert_eq!(club_from_name(&name.to_uppercase()), Some(*id), "case failed: {}", name);
        }
        // Aliases + junk.
        assert_eq!(club_from_name("5i"), Some(CLUB_5_IRON));
        assert_eq!(club_from_name("Sand Wedge"), Some(CLUB_SW));
        assert_eq!(club_from_name("utility5"), Some(CLUB_5_HYBRID));
        assert_eq!(club_from_name("5H"), Some(CLUB_5_HYBRID));
        assert_eq!(club_from_name("4w"), Some(CLUB_4_WOOD));
        assert_eq!(club_from_name("3i"), Some(CLUB_3_IRON));
        assert_eq!(club_from_name("Lob Wedge"), Some(CLUB_LW));
        assert_eq!(club_from_name("putter"), Some(CLUB_PT));
        assert_eq!(club_from_name("2-wood"), None); // no W2 in the enumeration
        assert_eq!(club_from_name("junk"), None);
    }

    #[test]
    fn sim_club_codes_map_to_device_ids() {
        // Full Open Connect vocabulary the SC4 Pro enumeration can express.
        assert_eq!(club_from_sim_code("DR"), Some(CLUB_DRIVER));
        for (code, id) in [
            ("W3", CLUB_3_WOOD), ("W4", CLUB_4_WOOD), ("W5", CLUB_5_WOOD),
            ("W6", CLUB_6_WOOD), ("W7", CLUB_7_WOOD),
            ("H3", CLUB_3_HYBRID), ("H4", CLUB_4_HYBRID), ("H5", CLUB_5_HYBRID),
            ("H6", CLUB_6_HYBRID), ("H7", CLUB_7_HYBRID),
            ("I3", CLUB_3_IRON),
            ("PW", CLUB_PW), ("GW", CLUB_GW), ("SW", CLUB_SW),
            ("LW", CLUB_LW), ("PT", CLUB_PT),
        ] {
            assert_eq!(club_from_sim_code(code), Some(id), "failed: {code}");
        }
        for (code, id) in [
            ("I4", CLUB_4_IRON), ("I5", CLUB_5_IRON), ("I6", CLUB_6_IRON),
            ("I7", CLUB_7_IRON), ("I8", CLUB_8_IRON), ("I9", CLUB_9_IRON),
        ] {
            assert_eq!(club_from_sim_code(code), Some(id), "failed: {code}");
        }
        // Case/whitespace tolerance.
        assert_eq!(club_from_sim_code("dr"), Some(CLUB_DRIVER));
        assert_eq!(club_from_sim_code(" i7 "), Some(CLUB_7_IRON));
        assert_eq!(club_from_sim_code(" h5 "), Some(CLUB_5_HYBRID));
        // No device equivalent: the enumeration has no 2-wood, no 2-hybrid
        // (utilities start at U3), and no 1-/2-iron (irons start at I3).
        for code in ["W2", "H2", "I1", "I2", "", "xyz"] {
            assert_eq!(club_from_sim_code(code), None, "unexpected map: {code}");
        }
    }

    #[test]
    fn reassembler_completes_shot_in_order() {
        let mut r = ShotReassembler::default();
        // Build six valid 20-byte notifications, seq 1..6, idx 42.
        for seq in 1..=6u8 {
            let mut n = vec![0x53, 0x73, 42 & 0xFF, (42 >> 8) as u8, seq];
            for i in 0..13 {
                n.push(((seq as u16) * 17 + i as u16) as u8);
            }
            n.push(0x45);
            let ck = checksum(&n);
            n.push(ck);
            assert!(frame_valid(&n), "test frame seq={} invalid", seq);
            let f = parse_frame(&n).unwrap();
            let (idx, s) = parse_shot_header(&f.payload).unwrap();
            assert_eq!((idx, s), (42, seq));
            if seq == 6 {
                let out = r.feed(idx, s, &n);
                assert!(out.is_some(), "shot should complete on seq=6");
                assert_eq!(out.unwrap().1, 42);
            } else {
                assert!(r.feed(idx, s, &n).is_none());
            }
        }
        assert_eq!(r.completed, 1);
    }

    #[test]
    fn reassembler_out_of_order() {
        let mut r = ShotReassembler::default();
        let mut frames = Vec::new();
        for seq in 1..=6u8 {
            let mut n = vec![0x53, 0x73, 0x00, 0x00, seq];
            n.extend(std::iter::repeat(0xAA).take(13));
            n.push(0x45);
            let ck = checksum(&n);
            n.push(ck);
            frames.push(n);
        }
        // Feed in order 3,1,6,2,5,4 — the shot completes on the FINAL feed (seq=4).
        let mut last = None;
        for &i in &[2usize, 0, 5, 1, 4, 3] {
            let n = &frames[i];
            let f = parse_frame(n).unwrap();
            let (_, s) = parse_shot_header(&f.payload).unwrap();
            last = r.feed(0, s, n);
        }
        assert!(last.is_some(), "shot should complete on the final (seq=4) feed");
    }

    #[test]
    fn decode_shot_on_dataset_stream() {
        // shot0 from vc_shot_dataset.json. Expected values are the E6 ground-truth
        // fields for that shot (parsed/launch dicts), so this validates the decoder
        // against real device output:
        //   ballSpeed f32@23 = 47.9358 m/s   (E6 records ft/s: 47.9358*3.28084 = 157.27)
        //   launchAngle f32@34 = 14.2697 deg (E6 launch.launchAngle)
        //   launchDirection f32@60 = -5.3438 deg (E6 launch.launchDirection)
        //   backSpin u16@75 = 2417 rpm       (E6 parsed.uiBackSpin)
        //   sideSpin i16@77 = -430 rpm       (E6 parsed.iSideSpin)
        //   spinAxis i16@79 = -1253 -> -12.53 deg (E6 parsed.fSpinAxis)
        //   attackAngle i16@81 = 586 -> 5.86 deg  (E6 parsed.fAttackAngle)
        //   clubPath i16@83 = 14 -> 0.14 deg      (E6 parsed.fClubPath)
        let bufs: [&[u8]; 6] = [
            &[0x53, 0x73, 0x00, 0x00, 0x01, 0x1A, 0x07, 0x04, 0x0B, 0x28, 0x33, 0x00, 0x00, 0x00,
              0x00, 0x40, 0x41, 0x05, 0x45, 0xE3][..],
            &[0x53, 0x73, 0x00, 0x00, 0x02, 0x0A, 0x47, 0x78, 0x44, 0x00, 0x00, 0xEC, 0x41, 0x4E,
              0xBE, 0x3F, 0x42, 0x00, 0x45, 0x2C][..],
            &[0x53, 0x73, 0x00, 0x00, 0x03, 0x68, 0xB0, 0x09, 0x42, 0xB9, 0x50, 0x64, 0x41, 0xFE,
              0x16, 0x0E, 0x43, 0x00, 0x45, 0x7C][..],
            &[0x53, 0x73, 0x00, 0x00, 0x04, 0x52, 0x28, 0x2B, 0x43, 0xCB, 0x5A, 0x51, 0x41, 0x00,
              0xC0, 0x1A, 0x45, 0x00, 0x45, 0x33][..],
            &[0x53, 0x73, 0x00, 0x00, 0x05, 0x01, 0x00, 0xAB, 0xC0, 0xD5, 0x71, 0xA8, 0x41, 0xEA,
              0x00, 0x48, 0x00, 0x00, 0x45, 0x23][..],
            &[0x53, 0x73, 0x00, 0x00, 0x06, 0x71, 0x09, 0x52, 0xFE, 0x1B, 0xFB, 0x4A, 0x02, 0x0E,
              0x00, 0x00, 0x00, 0x00, 0x45, 0xB5][..],
        ];
        let mut stream = Vec::new();
        for b in bufs.iter() {
            assert!(frame_valid(b));
            stream.extend_from_slice(&b[5..20]);
        }
        assert_eq!(stream.len(), 90);
        let d = decode_shot(&stream).unwrap();
        assert!((d.ball_speed_mps - 47.9358).abs() < 0.01, "ballSpeed={}", d.ball_speed_mps);
        assert!((d.launch_angle_deg - 14.2697).abs() < 0.01, "launchAngle={}", d.launch_angle_deg);
        assert!((d.launch_direction_deg - (-5.3438)).abs() < 0.01, "launchDir={}", d.launch_direction_deg);
        assert_eq!(d.back_spin_rpm, 2417);
        assert_eq!(d.side_spin_rpm, -430);
        assert!((d.spin_axis_deg - (-12.53)).abs() < 0.01, "spinAxis={}", d.spin_axis_deg);
        assert!((d.attack_angle_deg - 5.86).abs() < 0.01, "attack={}", d.attack_angle_deg);
        assert!((d.club_path_deg - 0.14).abs() < 0.01, "clubPath={}", d.club_path_deg);
    }
}
