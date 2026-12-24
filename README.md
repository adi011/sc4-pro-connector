# SC4 Pro → Simulator Bridge

Bluetooth LE bridge for the **Voice Caddie SC4 Pro** golf radar: capture shot
data over BLE (two-way, overcoming the device's per-sub-packet ACK handshake)
and feed it into golf simulators.

Target simulator integration: the **GSPro Open Connect v1** protocol (TCP +
JSON) — the de-facto open standard for launch-monitor → sim integrations.
Works with GSPro, Muni Golf (live-validated), OpenGolfSim, or any
Open Connect-compatible simulator via `sim.host`/`sim.port` in the config
file.

## Status

| Phase | State |
|---|---|
| Protocol reverse-engineering (framing, checksum, ACK, re-arm, club select) | ✅ done — wire format summarized below |
| `sc4-capture` BLE capture tool (Rust, cross-platform) | ✅ v0.9.0 — live-validated on hardware |
| Simulator connector (Open Connect TCP/JSON) | ✅ v0.9.0 — live-validated: Muni Golf shows connected + renders shots; club sync from sim implemented |
| HTTP API server (status / SSE shots / club select) | ✅ v0.9.0 — optional, off by default |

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
src/httpserver.rs  optional HTTP API server (status, SSE shots, club select)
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

The CLI takes exactly **one optional argument — the config file path**. Every
setting is read from that YAML (values it omits fall back to defaults):

```sh
# close E6/simulator first — BLE is single-connection
sc4-capture                    # sc4-capture.yaml in the current directory
                               # (created with commented defaults if missing)
sc4-capture my-config.yaml     # any other config file
```

Example `my-config.yaml` — announce the 7-iron and forward shots to Muni:

```yaml
club: 7i
sim:
  enabled: true
  host: 127.0.0.1     # simulator server IP (default)
  port: 9210          # Muni Golf default (GSPro listens on 921)
```

Test modes (no radar/BLE needed, both require `sim.enabled: true`):

```yaml
demo_shot: true       # synthetic shots through the bridge, then exit
demo_count: 3         # 15 s apart so Muni's "not ready" cooldown drops none
sim_only: false       # run the bridge without radar; log sim club changes
```

## Configuration file

All settings live in the YAML config (default `sc4-capture.yaml`, created with
commented defaults on the first run; pass any other path as the argument).
The full schema, with every default, is in that template. Key groups:

```yaml
device: SC4PRO        # radar name substring or MAC
ack_mode: auto        # auto | 7byte | off | custom (custom needs reply_hex)
log: live_test.log    # console_only: true disables file logging
scan_secs: 20
write_without_response: false
poll_secs: 2.0        # ShotReady re-arm cadence; 0 disables
club: null            # driver, 3w-7w, 3h-7h, 3i-9i, pw, gw, sw, lw, putter
ignore_missing_launch_angle: false  # drop misread shots (see below)
fallback_launch_angle_deg: 10.0     # angle assumed for misread shots (-5..60)

sim:
  enabled: true        # false = disable Open Connect entirely
  host: 127.0.0.1      # simulator server IP (or hostname)
  port: 9210           # Muni = 9210 (default), GSPro = 921
  device_id: SC4Pro Bridge 1.0
  retry_secs: 5.0      # reconnect interval while unreachable
  club_sync: true      # apply the sim's club to the radar (see below)

csv:
  enabled: false       # true = export every shot as a CSV row
  file: shots.csv      # appended; use {timestamp} for a per-session file
  fields: all          # or an explicit list (see below)

http:
  enabled: false       # true = HTTP API server (see below)
  host: 127.0.0.1      # 0.0.0.0 to expose on the LAN
  port: 8080

demo_shot: false       # test modes (need sim.enabled)
demo_count: 1
sim_only: false
```

## CSV shot export

Optional (off by default). With `csv.enabled: true`, every completed radar
shot is appended as one row to `csv.file` (default `shots.csv`). Rows are
**appended**, not overwritten: the header is written once (when the file is
new/empty) and each session adds rows to the same file. Put `{timestamp}`
in the name for a separate file per session, e.g.
`shots-{timestamp}.csv` → `shots-2026-12-24_130956.csv`. `csv.fields`
selects the columns — `all` (default) or an explicit list; speeds export in
**mph**, distances in **yards**, angles in degrees, spin in rpm:

| field | column | notes |
|---|---|---|
| `shot` | shot | session shot number |
| `time` | time | completion time (local) |
| `club` | club | club selected at shot time (empty if none) |
| `ball_speed` | ball_speed_mph | |
| `club_speed` | club_speed_mph | swing speed |
| `smash` | smash_factor | derived: ball / club speed |
| `launch_angle` | launch_angle_deg | as forwarded to the sim (misread sentinel → configured fallback) |
| `launch_direction` | launch_direction_deg | + right / − left |
| `carry` | carry_yd | |
| `apex` | apex_yd | |
| `back_spin` | back_spin_rpm | |
| `side_spin` | side_spin_rpm | + right / − left |
| `spin_axis` | spin_axis_deg | |
| `attack_angle` | attack_angle_deg | |
| `club_path` | club_path_deg | |

Example — carry + speeds only:

```yaml
csv:
  enabled: true
  fields: [shot, time, club, ball_speed, club_speed, smash, carry]
```

Unknown field names, duplicates, and empty lists are rejected at startup
with the list of available names.

## Misread shots: fallback angle and drop option

When the radar's launch sensor fails it reports an implausible launch angle
instead of a measurement — observed live as exactly **115.0°** (any value
outside the plausible golf range, NaN included, counts as not measured;
same check the simulator bridge uses for its fallback). By default such
shots are still forwarded everywhere, with the angle replaced by a
fallback.

**`fallback_launch_angle_deg`** (default `10.0`) chooses that assumed
angle — used for the CSV export, the SSE stream and the simulator bridge
alike. The low default reflects observed misreads skewing low; raise it if
your misreads should assume a different launch. The value must itself be a
plausible angle (−5..60°, validated at startup) — an implausible
"fallback" would just re-inject the misread sentinel.

```yaml
fallback_launch_angle_deg: 15.0    # default: 10.0
```

**`ignore_missing_launch_angle`** (default `false`) goes one step further:
misread shots are **dropped** instead of forwarded with the fallback angle.
They are still logged (with a warning naming the shot number), but not
written to the CSV, not streamed over SSE, and not forwarded to the
simulator. Everything else about the shot handshake is unaffected —
sub-packet ACKs still complete, so the radar keeps measuring normally.
Note the shot counter still counts dropped shots, so delivered shot
numbers can skip (shot 3 dropped → next delivered shot is #4); the log
shows exactly what was dropped and why.

```yaml
ignore_missing_launch_angle: true  # default: false
```

The startup line shows which mode is active: `misreads=fallback(10°)` or
`misreads=drop`. `GET /status` reports the configured
`fallback_launch_angle_deg`.

## HTTP API server

Optional (off by default). With `http.enabled: true`, the tool runs a small
HTTP server (default `127.0.0.1:8080`; set `http.host: 0.0.0.0` to expose on
the LAN) so other programs can consume the capture without touching BLE or
the simulator protocol. All responses are JSON with permissive CORS
(`Access-Control-Allow-Origin: *`), so browser dashboards can call it
directly.

| Endpoint | Method | Purpose |
|---|---|---|
| `/status` | GET | readiness/connected snapshot |
| `/shots` | GET | Server-Sent Events stream of shots |
| `/club` | PUT | select the radar club (DeviceSetting 0x6F write) |

**`GET /status`** — connection/readiness state:

```json
{
  "ok": true, "version": "0.9.0", "uptime_secs": 42,
  "radar_connected": true, "device": "SC4PRO",
  "shots": 3, "club": "7i",
  "sim_enabled": true, "sim_connected": true, "sim_addr": "127.0.0.1:9210",
  "sse_subscribers": 1, "fallback_launch_angle_deg": 10.0
}
```

**`GET /shots`** — SSE stream (`text/event-stream`). Sends an initial
`status` event (same payload as `GET /status`), then one `event: shot` per
completed shot — single-line JSON, same units as the CSV export (mph / yd /
deg / rpm) and the same launch-angle sentinel guard as the simulator bridge.
A `: keepalive` comment every 15 s keeps proxies from timing out the stream;
a failed write (client gone) ends it. Demo shots are broadcast too, so the
endpoint can be tested without a radar.

**`PUT /club`** — body is JSON `{"club": "7i"}` or a bare club name
(`driver`, `3w`–`7w`, `3h`–`7h`, `3i`–`9i`, `pw`, `gw`, `sw`, `lw`, `putter`).
The command travels to the capture loop — the single BLE writer — which
performs the DeviceSetting (0x6F) write and reports the result:

- `200 {"ok": true, "club": "7i", "id": 12}` — written and confirmed
- `400` — unknown/missing club name
- `503` — no capture loop running (radar not connected, demo/sim-only mode)
- `504` — radar did not confirm within 5 s

Errors elsewhere are `404` (unknown path) / `405` (wrong method), both JSON.

Example — watch shots and change club from a dashboard:

```js
const es = new EventSource("http://127.0.0.1:8080/shots");
es.addEventListener("shot", e => console.log(JSON.parse(e.data)));
await fetch("http://127.0.0.1:8080/club", {
  method: "PUT", body: JSON.stringify({ club: "driver" })
});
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
`sim: { host: 127.0.0.1, port: 3111 }`.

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
