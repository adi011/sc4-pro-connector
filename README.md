# sc4-capture — Voice Caddie SC4 Pro

Send shots from your **Voice Caddie SC4 Pro** golf radar to a golf simulator,
a CSV file, or your own app. Bluetooth is used only for the connection to the
radar — shots are then forwarded over your network or written to disk.

**SC4 Pro only:** the standard SC4 runs different firmware and is **not**
supported.

Hit shots with the radar and the tool captures them live, then forwards them
to wherever you configure: your simulator (Muni Golf, GSPro, or anything
speaking the Open Connect protocol), a CSV spreadsheet, or a small HTTP API
for dashboards and custom apps. One YAML config file decides where shots go —
any combination works at once. The ready-made configs in
[`configs/`](configs/) cover the common setups.

> **Unofficial project — not endorsed by the device manufacturer.** This tool
> is independent and is **not endorsed by, affiliated with, or supported by
> Voice Caddie** or any other radar manufacturer. All product names and
> trademarks belong to their respective owners. Use at your own risk.

## Features

- Captures every shot from the SC4 Pro radar over Bluetooth LE: ball speed,
  club (swing) speed, launch angle, launch direction, carry, apex, spin,
  attack angle, club path
- **Simulator mode** — forwards shots to Muni Golf, GSPro or any Open Connect
  simulator; keeps the radar's club in sync with the club you select in the
  simulator
- **CSV mode** — appends every shot as a row to a spreadsheet file
- **Server mode** — serves status and a live shot stream over HTTP (JSON +
  Server-Sent Events), plus a club-selection endpoint
- All three can run at the same time (e.g. simulator **and** CSV)
- Handles the radar's occasional misreads gracefully
  ([see below](#misread-shots))
- Cross-platform: native binaries for Windows, Linux and macOS
- Everything is also written to a log file you can inspect

## Requirements

- A **Voice Caddie SC4 Pro** radar — the standard SC4 is not supported
  (different firmware)
- A computer with Bluetooth LE:
  - **Windows 10/11** — prebuilt binary on this repository's Releases page
  - **Linux (x86_64)** — prebuilt binary on the Releases page (requires
    glibc 2.35+ — Ubuntu 22.04+, Debian 12+, Fedora 35+ or newer)
  - **macOS 10.15+** — build from source (no prebuilt binary; see
    [Building from source](#building-from-source))
- No installation needed — the downloads run as-is. The Windows binary is
  fully standalone (only components built into Windows; no Visual C++
  redistributable); the Linux binary uses standard system libraries
  (glibc, libdbus) present on every desktop Linux.
- For simulator mode: a simulator that speaks **Open Connect**
  (Muni Golf, GSPro, …)

## Quick start

1. **Pair the radar** in your OS Bluetooth settings.
2. **Close any other app that uses the radar** — E6 Connect, the Voice Caddie
   app, etc. Bluetooth allows only one connection at a time.
3. **Get the tool** — download `sc4-capture.exe` from the Releases page
   (Windows), or build from source (see below).
4. **Run it:**

   ```
   sc4-capture.exe
   ```

   The first run creates a commented `sc4-capture.yaml` with every option and
   its default — edit it, run again. By default the tool looks for the radar
   and forwards shots to Muni Golf; for other setups use one of the
   [ready-made configs](#ready-made-configs).
5. Hit shots. Each completed shot is printed in the console (and written to
   `live_test.log`) and sent wherever your config says.

Stop with **Ctrl+C**.

## Ready-made configs

The [`configs/`](configs/) folder contains ready-to-run setups:

| Config | Scenario | What it does |
|---|---|---|
| [`configs/muni.yaml`](configs/muni.yaml) | Play in Muni Golf | Forwards every shot to Muni Golf (`127.0.0.1:9210`) |
| [`configs/csv.yaml`](configs/csv.yaml) | Log shots | Appends every shot to `shots.csv` |
| [`configs/server.yaml`](configs/server.yaml) | HTTP API | Serves shots and status on `127.0.0.1:8080` |

Run one from the folder containing `configs/`:

```
sc4-capture.exe configs/muni.yaml
```

…or copy the file next to `sc4-capture.exe` and run `sc4-capture.exe muni.yaml`.
The scenarios are starting points — all options can be combined in a single
file (e.g. simulator **and** CSV).

**Using GSPro?** Take `muni.yaml` and change `sim.port` to `921`.

## Configuration

Every setting lives in one YAML file. Omitted values fall back to defaults;
unknown keys are rejected with a clear error at startup. Delete
`sc4-capture.yaml` to get a fresh copy of the defaults.

```yaml
# --- radar ---
device: SC4PRO                    # radar name substring, or its MAC address
scan_secs: 20                     # how long to look for the radar
club: null                        # club announced on connect (see below);
                                  # null = keep whatever the radar has
log: live_test.log                # log file; console_only: true → console only

# --- simulator (Open Connect) ---
sim:
  enabled: true                   # false = don't send shots to a simulator
  host: 127.0.0.1                 # simulator address
  port: 9210                      # Muni Golf = 9210, GSPro = 921
  device_id: SC4Pro Bridge 1.0    # name reported to the simulator
  retry_secs: 5.0                 # reconnect interval while unreachable
  club_sync: true                 # tell the radar which club the simulator
                                  # selected

# --- CSV logging ---
csv:
  enabled: false                  # true = write every shot as a row
  file: shots.csv                 # rows append across sessions;
                                  # shots-{timestamp}.csv → one file per session
  fields: all                     # or a list: [shot, time, club, ball_speed, ...]

# --- HTTP API ---
http:
  enabled: false                  # true = run the HTTP server
  host: 127.0.0.1                 # 0.0.0.0 to expose on the LAN
  port: 8080

# --- shot handling ---
fallback_launch_angle_deg: 10.0   # launch angle assumed when the radar didn't
                                  # measure one (see Misread shots)
ignore_missing_launch_angle: false # true = drop such shots instead of guessing

# --- test modes (require sim.enabled) ---
demo_shot: false                  # send synthetic shots — checks the
demo_count: 1                     # simulator connection without a radar
sim_only: false                   # run the simulator bridge without the radar
```

The auto-created file also contains a few advanced/experimental keys
(`ack_mode`, `reply_hex`, `write_without_response`, `poll_secs`) — leave
those at their defaults.

**Club names** (for `club` and `PUT /club`): `driver`, `3w`–`7w`,
`3h`–`7h` (hybrids), `3i`–`9i`, `pw`, `gw`, `sw`, `lw`, `putter`.

## Usage examples

### Play in Muni Golf

1. Start Muni Golf.
2. Run `sc4-capture.exe configs/muni.yaml` (with E6 Connect closed — see
   [Quick start](#quick-start)).
3. Hit shots — they appear in Muni with the ball flight for your club.

With `sim.club_sync: true`, selecting a club in the simulator updates the
radar, so shots are measured for the club you actually used.

### Log shots to CSV

```
sc4-capture.exe configs/csv.yaml
```

Every shot appends a row to `shots.csv` — speeds in **mph**, distances in
**yards**, angles in degrees, spin in rpm:

| Field (`csv.fields`) | Column | Notes |
|---|---|---|
| `shot` | shot | session shot number |
| `time` | time | completion time (local) |
| `club` | club | club selected at shot time |
| `ball_speed` | ball_speed_mph | |
| `club_speed` | club_speed_mph | swing speed |
| `smash` | smash_factor | derived: ball / club speed |
| `launch_angle` | launch_angle_deg | |
| `launch_direction` | launch_direction_deg | + right / − left |
| `carry` | carry_yd | |
| `apex` | apex_yd | |
| `back_spin` | back_spin_rpm | |
| `side_spin` | side_spin_rpm | + right / − left |
| `spin_axis` | spin_axis_deg | |
| `attack_angle` | attack_angle_deg | |
| `club_path` | club_path_deg | |

Pick columns with an explicit list, e.g.
`fields: [shot, time, club, ball_speed, club_speed, smash, carry]`.

### Watch shots from your own app (HTTP API)

```
sc4-capture.exe configs/server.yaml
```

| Endpoint | Method | Purpose |
|---|---|---|
| `/status` | GET | connection + session snapshot (JSON) |
| `/shots` | GET | live shot stream (Server-Sent Events, JSON) |
| `/club` | PUT | select the radar club — body `{"club": "7i"}` |

Dashboard snippet:

```js
const es = new EventSource("http://127.0.0.1:8080/shots");
es.addEventListener("shot", e => console.log(JSON.parse(e.data)));

await fetch("http://127.0.0.1:8080/club", {
  method: "PUT",
  body: JSON.stringify({ club: "driver" }),
});
```

To reach the API from other devices on your network (phone, tablet), set
`http.host: 0.0.0.0`.

### Test the simulator connection without the radar

```yaml
sim:
  enabled: true
demo_shot: true
demo_count: 1
```

The tool sends one synthetic shot (or `demo_count` shots, 15 s apart) through
the simulator bridge — a quick way to check that the simulator receives shots
before a real session.

## Misread shots

Occasionally the radar's launch sensor fails and reports an implausible
launch angle instead of a measurement. By default the tool still forwards the
shot, with the launch angle replaced by a safe fallback
(`fallback_launch_angle_deg`, default `10°`).

Prefer to discard such shots entirely? Set:

```yaml
ignore_missing_launch_angle: true
```

Misread shots are then logged (with a warning) but not sent to the
simulator, the CSV file or the HTTP API. The rest of your session is
unaffected.

## Troubleshooting

| Problem | Fix |
|---|---|
| “No radar found” | Pair the radar in your OS Bluetooth settings first. Close E6 Connect / the Voice Caddie app — Bluetooth allows only one connection. Power-cycle the radar. Increase `scan_secs` if needed. |
| Simulator shows nothing | The simulator must be running. Check the port: Muni Golf = `9210`, GSPro = `921`. Look at `live_test.log` for details. |
| Ball flies backward in the simulator | The radar misread the launch angle — see [Misread shots](#misread-shots). |
| Need the API from another device | Set `http.host: 0.0.0.0`. |
| Want the defaults back | Delete `sc4-capture.yaml`; it is recreated on the next run. |

Everything the tool does is also written to the log file (`live_test.log` by
default).

## Building from source

Prebuilt binaries are on the Releases page (Windows, Linux x86_64). Build
yourself for other setups (macOS, ARM Linux, …):

1. Install Rust from <https://rustup.rs> — the latest stable release works.
2. Platform prerequisites:
   - **Windows:** the default toolchain needs the *Visual Studio Build
     Tools* with the “Desktop development in C++” workload installed.
   - **Linux (Debian/Ubuntu):** `sudo apt install libdbus-1-dev
     pkg-config` — the Bluetooth stack itself (BlueZ + D-Bus) is standard
     on desktop distributions.
   - **Linux (Fedora):** `sudo dnf install dbus-devel pkgconfig`.
   - **macOS (10.15+):** nothing extra to build, but before the first run
     grant Bluetooth permission to your terminal (System Settings →
     Privacy & Security → Bluetooth) — without it the scan finds nothing.
3. In the repository folder:

   ```
   cargo build --release
   ```

The binary ends up in `target/release/` (`sc4-capture.exe` on Windows).
Run it as described in the [Quick start](#quick-start).

Only Windows has been validated against the real radar; Linux/macOS
support comes from the underlying Bluetooth library and is untested with
the SC4 Pro.

## License

MIT — see [LICENSE](LICENSE).
