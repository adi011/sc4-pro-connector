# SC4 Pro → Simulator Bridge

Bluetooth LE bridge for the **Voice Caddie SC4 Pro** golf radar: capture shot
data over BLE (two-way, overcoming the device's per-sub-packet ACK handshake)
and feed it into golf simulators.

Target simulator integration: the **GSPro Open Connect v1** protocol (TCP +
JSON) — the de-facto open standard for launch-monitor → sim integrations.
Works with GSPro, Muni Golf (live-validated), OpenGolfSim, or any
Open Connect-compatible simulator via `--sim host:port`.

## Status

| Phase | State |
|---|---|
| Protocol reverse-engineering (framing, checksum, ACK, re-arm, club select) | ✅ done — wire format summarized below |
| `sc4-capture` BLE capture tool (Rust, cross-platform) | ✅ v0.5.0 — live-validated on hardware |
| Simulator connector (Open Connect TCP/JSON) | ✅ v0.5.0 — live-validated: Muni Golf shows connected + renders shots; club sync from sim implemented |

## What the radar speaks (short version)

- Proprietary "swingdevice" BLE service (`50340001-…`), NOT Nordic UART.
- Frames both directions: `53 <cmd> <payload…> 45 <checksum>` — fixed 20-byte
  frames; checksum = sum of all bytes including checksum ≡ 0 (mod 256).
- A shot = 6 sub-packets (cmd `0x73`, seq 1..6); the device **waits for a host
  ACK after each** (`53 73 idx seq 00×13 45 ck`, write-with-response).
- The device re-arms between shots only after a **ShotReady** (`0x77`) frame.
- Club selection = **DeviceSetting** (`0x6F`) write with a club byte at
  payload[13] (driver=0x00 … sw=0x14; full table in PROTOCOL.md).

All findings are HCI-sniff-validated against E6 Connect traffic. The full
wire-format documentation lives in the private reverse-engineering workspace
(`analysis/PROTOCOL.md`, not part of this repository).

## Repository layout

```
src/main.rs        BLE capture loop, ACK engine, shot reassembly/decode, club select, CLI
src/openconnect.rs GSPro Open Connect TCP/JSON simulator bridge
src/protocol.rs    framing, checksums, command frames, club mapping (+ unit tests)
build.ps1          Windows build script (GNU toolchain + dlltool bootstrap)
```

## Building `sc4-capture`

```sh
cargo build --release
```

Windows note: this machine builds with the GNU toolchain
(`rustup run stable-x86_64-pc-windows-gnu cargo build --release`); `btleplug`
needs GNU `dlltool` on PATH (see `capture/build.ps1`). Linux builds with stock
`cargo` (BlueZ backend).

## Usage

```sh
# close E6/simulator first — BLE is single-connection
sc4-capture                  # scan, connect, capture shots → live_test.log
sc4-capture --club 5i        # also announce club selection to the device
sc4-capture --poll-secs 5    # ShotReady re-arm cadence (default 2 s)

# forward shots to a simulator (GSPro Open Connect TCP/JSON):
sc4-capture --sim muni       # Muni Golf  (127.0.0.1:9210)
sc4-capture --sim gspro      # GSPro      (127.0.0.1:921)
sc4-capture --sim 10.0.0.5:9210 --device-id "My LM"   # custom target

# simulator smoke test without radar/BLE (synthetic shots with varying
# ball flight — 7i/driver/PW shapes, 15 s apart so Muni's per-shot
# "not ready" cooldown doesn't drop any; Muni renders them with the
# club YOU selected in its UI — shot messages carry no club field):
sc4-capture --sim muni --demo-shot --demo-count 3
```

## Configuration file

Settings live in `sc4-capture.yaml` (created with commented defaults on the
first run; `--config <path>` to use another file). Command-line flags
override file values. Everything the CLI offers is configurable there,
including the simulator bridge:

```yaml
sim:
  enabled: true        # false = disable Open Connect entirely
  target: muni         # muni | gspro | host:port
  port: null           # optional port override (e.g. 9211)
  device_id: SC4Pro Bridge 1.0
  retry_secs: 5.0
  club_sync: true      # apply the sim's club to the radar (see below)
```

## Simulator bridge (Open Connect)

With the bridge enabled, every completed shot is forwarded as one
newline-delimited JSON object per [GSPro Open Connect v1](https://gsprogolf.com/GSProConnectV1.html):
speeds converted m/s → mph, distances m → yards, spin passed through as rpm,
angles as degrees (+ right). The bridge connects as a TCP client, sends a
ready ping on connect, heartbeats every 30 s, auto-reconnects (default every
5 s), and logs every simulator response (`RX 200` / `201` / errors) to the
capture log. Wire behavior was probe-verified live against Muni Golf (which
showed the bridge connected and rendered the demo shots). The implementation
follows the official v1 spec end-to-end (shot format, ready/heartbeat, `201`
player info incl. the standard club vocabulary), so it is **not Muni-specific**
— Muni is just the sim that was live-validated. Other Open Connect servers
work the same way, e.g. OpenGolfSim's Developer API (TCP 3111):
`--sim 127.0.0.1:3111`.

**Club sync:** the simulator pushes `Code:201` player-information messages
whenever the club changes in its UI. With `sim.club_sync: true` (default),
codes are applied to the radar as DeviceSetting (0x6F) writes — the same
frame E6 sends on club change. The full SC4 Pro club enumeration is mapped
(DR, W3–W7, H3–H7, I3–I9, PW, GW, SW, LW, PT — hybrids are "Utility" in the
SC4 Pro app's naming); only W2/H2/I1/I2 exist in no device club list and are
logged + ignored. The reader also handles sims packing `200`+`201` into a
single TCP segment — even with no newlines at all (Muni did that in a range
session; objects are extracted by brace depth, not by lines).

⚠ **Muni Golf quirks** (observed 2026-12-19):
- It has a per-shot **"not ready" cooldown**: a shot arriving too soon after
  the previous one is ACKed `200 "Shot received successfully"` but **not
  rendered** (the UI shows "not ready"; even 10 s spacing lost one shot in a
  range session). Demo spacing is 15 s (user's real-usage wait); real radar
  shots are naturally paced by the swing. Shot messages carry **no club
  field** — Muni renders every shot with the club selected in its own UI.
- Its answers can lag badly right after startup (one batch arrived ~40 s
  late, concatenated, no newlines) but are instant once it settles. The game
  process also exited once during burst testing; the bridge spaces
  ready→first-shot by 300 ms as a precaution.

## License

TBD (decide before publishing).
