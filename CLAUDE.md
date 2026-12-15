# CLAUDE.md — oxymesh

**MeshCore-compatible** firmware written in Rust. First target: the Elecrow **ThinkNode M5** (ESP32-S3-WROOM-1-N4, SX1262, SSD1681 200×200 e-paper, two buttons, brightness potentiometer, GPS, buzzer). Role: **companion** (Bluetooth and USB), like MeshCore's `companion_radio_ble`.

Passages marked **(ADR-xxxx)** refer to `docs/decisions/`.

---

## 1. Non-negotiable constraints

- **Strict, byte-for-byte compatibility with MeshCore v1.18** (ADR-0001):
  - over the air, with the original companions, repeaters and room servers;
  - with the companion protocol (official app, meshcore.js, meshcore-cli, loranet's web app).
  - Only the **deliberate deviations** listed in `docs/spec/companion.md` are allowed, and they must be invisible to the app.
- **Reference**: MeshCore `companion-v1.18.0` (commit 81dbae5). Every behavioral rule in the spec cites the original file and line. **When in doubt, the C++ code is authoritative, not the MeshCore docs.**
- **The original SPIFFS is never written** (ADR-0006): migration on first boot, and lossless return to the C++ firmware.
- **Licenses** (ADR-0007): MeshCore is MIT (attribution in `NOTICE`). Meshtastic and GxEPD2 are GPL: we copy **no code** from them, only hardware facts.
- **EU regulations**: values live in `config/eu868.toml`, never hard-coded. The duty cycle is enforced by the firmware.

## 2. Architecture

### IO-free core (ADR-0003)

The whole protocol is a **pure state machine**: no IO, no system clock, no async, no allocation, fixed capacities (350 contacts, 40 channels). Randomness and time are injected. The firmware, the simulator and the virtual device are just *runners*:

```rust
// Sketch — the exact contract lives in mc-core
fn handle(&mut self, input: Input<'_>, now: Instant, rng: &mut impl RngCore); // Rx | TxDone | CadDone | Timer | AppFrame | Button…
fn poll_command(&mut self) -> Option<RadioCommand>;   // Listen | Transmit | Cad | Sleep
fn poll_output(&mut self) -> Option<Output<'_>>;      // frame to the app | StoreOp | UI event
fn next_wakeup(&self) -> Option<Instant>;
```

### Repository

```
crates/
  mc-core/    no_std  Reader/Writer, time (integer ns), airtime, DutyBudget, state machine contract
  mc-air/     no_std  over-the-air packets (docs/spec/air.md): codec, payloads, crypto, hashes, scope, adverts
  mc-proto/   no_std  companion protocol (docs/spec/companion.md), both directions; Strict (app) and Device decoding
  mc-node/    no_std  the state machine: dispatcher, mesh, chat, companion, settings; persistence as StoreOp
  mc-spiffs/  no_std  read-only SPIFFS reader and importers for the C++ firmware
  mc-nmea/    no_std  GPS: NMEA RMC/GGA parsing in integers, the receivers' setup (L76K, AG3352)
  mc-server/  no_std  server roles on a node in server mode (docs/spec/server.md, ADR-0010): repeater and room server; access list, logins, requests, console, neighbours, discovery, posts, adverts
  mc-ui/      no_std  200×200 screens (docs/spec/ui.md) on Ratatui + mousefood, with alloc (ADR-0008); gestures, e-paper refresh policy; 128×64 status pages
  mc-sim/     std     simple simulated radio linking several mc-node instances
  mc-cli/     std     `mc` binary: the device's interface in a terminal (ui), queries and settings over USB or Bluetooth, radio tests against a C++ node (duo, airtest, burst, soak), sniff/inject, spiffs (§7)
firmware/esp32s3/     SEPARATE workspace (Xtensa `esp` toolchain): drivers, the shared runner (`src/run/`, ADR-0009; crash handling and watchdog in `run/crash.rs`, ADR-0013), one binary per board and role (mc-m5, mc-heltec-v4 companions; rpt-m5, rpt-heltec-v4 repeaters; room-m5, room-heltec-v4 room servers, sharing src/bin/server/); ui-spike and gps-probe only with `--features spikes`
fuzz/                 cargo-fuzz targets (separate workspace, nightly)
config/               regions (radio preset + scope) and regulations (TOML, with sources)
docs/spec/            specifications — source of truth
docs/decisions/       short ADRs (one decision = one file)
testdata/             test vectors (independent Python oracle, meshcore.js, captures from our own devices)
```

Part of the firmware base (esp-hal setup, SX1262 driver) comes from loranet, an earlier LoRa project by the same author: it is **copied** then adapted, with its origin stated in the commit message. There is no dependency between the two repositories.

## 3. Code rules

- Core crates: `#![no_std]`, `#![forbid(unsafe_code)]` (workspace lints), **no allocation, no floats** (`clippy::float_arithmetic` denied, `scripts/ci.sh` searches for `f32`/`f64`).
- `mc-ui` is the one `no_std` crate that allocates (Ratatui's cell buffers, ADR-0008). On the device: one long-lived `Terminal`, plain `Rect` arithmetic instead of `Layout`, mousefood config built field by field (its `default()` leaks a font atlas). It holds the same no-panic lints as the parsers below: a panic in a screen restarts the device.
- A lint is silenced with `#[expect(lint, reason = "…")]`, never a bare `#[allow]` (clippy `allow_attributes`): it fails once the lint stops firing. Exception: entry points (`#[esp_rtos::main]`) refuse `#[expect]`.
- Firmware `unsafe`: one unsafe operation per block, each with a `// SAFETY:` comment (clippy `undocumented_unsafe_blocks`, `multiple_unsafe_ops_per_block`).
- **Hardened parsers** (they read bytes from strangers over the air or from an app):
  - zero-copy on `&[u8]`, never panic on external input: clippy `deny(unwrap_used, expect_used, indexing_slicing, panic)` outside tests;
  - over the air: `decode → encode` must give back exactly the same bytes, otherwise reject;
  - app commands, device side: we accept **exactly** what the C++ accepts (optional trailing fields, extra bytes ignored) (ADR-0002).
- Hand-written formats, no serde over the air or in the companion protocol. Serde is allowed for config and tools.
- **Spec first**: every rule starts in `docs/spec/`, then vectors, then code. An ambiguity → an ADR.
- Everything is in **English**: docs, specs, ADRs, comments, identifiers, commit messages and **text shown to the user (screen, device CLI)**.

## 4. Tests

- Unit tests and `proptest` (round trip, canonicity).
- Vectors in `testdata/`, checked by the tests:
  - over the air: **independent Python oracle** (`testdata/air/gen.py`, pure Python with no dependencies: AES, X25519, Ed25519 RFC 8032);
  - companion protocol: meshcore.js (`testdata/proto/gen.mjs`);
  - captures from **our own devices** only. Captures from the real network stay local (`/local/`, ignored by git).
- One `cargo-fuzz` target per decoder, created **together with** it.
- Against the C++ firmware (Heltec V4, reference): `mc airtest` (mc-air against a C++ node), `mc duo` (two companions talk), `mc soak` (long runs). A command-by-command `mc conform` was planned in MC3 and never built.
- Firmware: `scripts/firmware-ci.sh` (format, clippy with and without `debug-log`, build, `scripts/size.sh`: the M5 image under 90 % of its partition).
- Hardware: M5 = device under test, Heltec V4 running MeshCore C++ v1.18 USB = reference (`LOG_RX_DATA` and `SEND_RAW_PACKET` make it an over-the-air oracle).

## 5. Roadmap

Each milestone is committed once finished and tested. Done: MC0–MC7, plus U0–U12 (interface), H1, H2, B1, B2, G2 (hardware, Heltec, GPS), S1, S2 (servers), P1, P2 (power), R1–R4 (radio, reliability). Open: MC8; battery-life numbers for P1/P2; the Heltec builds have not run on hardware since P1.

0. **MC0** — repository, ADRs 0001-0007, `air`, `companion`, `m5`, `ui` specs.
1. **MC1** — `mc-core` + `mc-air`; Python oracle; `mc info|sniff|inject`.
2. **MC2** — complete `mc-proto` (66 commands, 29 responses, 17 notifications), Strict and Device modes.
3. **MC3** — `mc-node` + `mc-sim` (`mc emu` became `mc ui`; `mc conform` was not built, see §4).
4. **MC4** — the M5 over USB: radio (transmit, CAD), storage, board, battery, clock, GPS, potentiometer.
5. **MC5** — Bluetooth (NUS, LESC, PIN, MTU), official app and loranet's web app.
6. **MC6** — migration from the C++ firmware's SPIFFS.
7. **MC7** — new e-paper interface.
8. **MC8** — 24 h endurance run on the network, and measurements (`docs/measurements.md`).

Server roles (`mc-server`): the repeater (S1) and the room server (S2), on the M5 and the Heltec V4. Main loops sleep until something happens (P1, ADR-0012); repeaters light-sleep with `powersaving on` (P2). A panic or a stuck loop restarts the device, the radio chip is reset when it stops listening (ADR-0013). Later: nRF52 (ThinkNode M1, T-Echo).

## 6. Do not

- No change to the over-the-air format or the companion protocol: we are compatible or we are nothing.
- No writes to the C++ firmware's SPIFFS.
- No code copied from Meshtastic or GxEPD2.
- No hard-coded regulatory values.
- No captures from the real network (names, other people's messages) in the repository.
- No public PR to other projects (MeshCore, trouble-host…) without the maintainer's approval.

## 7. Commands

```sh
# M5=/dev/cu.wchusbserial…  REF=/dev/cu.usbmodem…   (the Heltec running C++; check `ls /dev/cu.*`)
scripts/ci.sh                         # everything CI does (CI_SKIP_FUZZ=1, CI_SKIP_FIRMWARE=1 to skip)
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
scripts/fuzz.sh N [target…]           # fuzz, N seconds per target
python3 -I testdata/air/gen.py > testdata/air/vectors.toml   # over-the-air vectors (pure Python oracle)
(cd testdata/proto && npm ci && node gen.mjs vectors.toml)   # companion vectors, cross-checked with meshcore.js
cargo run --release -p mc-cli -- info $M5          # query a USB companion
cargo run --release -p mc-cli -- sniff $REF --channel '#test'   # packets heard, decoded
cargo run --release -p mc-cli -- airtest --ref $REF --dut $M5   # mc-air against a C++ node, zero-hop
cargo run --release -p mc-cli -- ui                  # the device interface in a terminal, on a simulated device (--compact; --board heltec-v4)
scripts/flash.sh m5|heltec-v4|m5-repeater|heltec-v4-repeater|m5-room|heltec-v4-room <port>   # build and flash a board and role
OXYMESH_REGION=us scripts/flash.sh m5-repeater <port>   # a fresh install starts on that region of config/regions.toml (air.md §6)
cargo run --release -p mc-cli -- term <port> "get role" neighbors    # a server's text console (rpt-*, room-*, or a C++ server)
cargo run --release -p mc-cli -- remote <port> <key prefix> <password> status "get radio"   # log in to a server over the air from a companion
cargo run --release -p mc-cli -- ui --png local/ui-png   # every screen of the tour as panel-exact PNG
INSTA_UPDATE=always cargo test -p mc-ui              # accept changed screen snapshots (review the diff!)
cargo run --release -p mc-cli -- advert <port> [--flood]   # make a companion advertise (also sets its clock)
cargo run --release -p mc-cli -- time <port>                # set a companion's clock to the computer's, nothing on air
cargo run --release -p mc-cli -- send <port> <key prefix hex> "text"   # direct message, waits for the delivery
cargo run --release -p mc-cli -- inbox <port>               # fetch and print the messages waiting on a companion
cargo run --release -p mc-cli -- burst --a <receiver> --b <sender> --count 20 --gap 1500   # B sends A a burst of DMs; confirmations and what A queued
cargo run --release -p mc-cli -- ble-scan [--all]           # companions advertising over Bluetooth (ports `ble:<name>` everywhere)
cargo run --release -p mc-cli -- latency <port> --count 150   # USB command round trips (a stalled main loop shows here)
cargo run --release -p mc-cli -- var <port> [gps:1]                 # custom variables (gps, gps_interval): read, or set one
cargo run --release -p mc-cli -- cli <port> "get radio" ver        # device console commands (RUN_CLI_COMMAND), one reply per line
cargo run --release -p mc-cli -- stats <port> [--every 60 --count 5]   # noise floor, airtime, battery, uptime, packet counters (GET_STATS)
cargo run --release -p mc-cli -- log <port> --secs 30        # what a debug-log build prints, without resetting the device (espflash monitor resets it)
cargo run --release -p mc-cli -- spiffs <image>             # what the C++ firmware left in a SPIFFS image (espflash read-flash 0x290000 0x160000; keep it out of git)
python3 -I testdata/spiffs/gen.py                           # the made-up C++ SPIFFS test images (cpp.bin, cpp-repeater.bin)
cargo run --release -p mc-cli -- duo --a $M5 --b $REF   # two companions talk (adverts, DMs, channel, pings), zero-hop; --flood for more
cargo run --release -p mc-cli -- soak --a $M5 --b $REF --runs 100   # long soak that never reads a message queue (adverts, B→A DMs acknowledged, pings, A's restarts); Ctrl-C restores the settings
cargo run --release -p mc-cli -- telemetry <port> [0x00]     # telemetry permissions byte, or set it
cargo run --release -p mc-cli -- tx-power <port> [dBm]       # transmit power, or set it
cargo run --release -p mc-cli -- heard <port>                # when the device last heard its contacts, per hour (no names)
scripts/firmware-ci.sh                                        # the firmware checks alone; scripts/size.sh after a release build
scripts/release.sh [dir]                                      # every image (stripped ELFs), partition tables, SHA256SUMS, NOTES.md: what .github/workflows/release.yml publishes (main → `nightly` prerelease, a v* tag → release)
FEATURES=debug-log OXYMESH_CRASH_TEST=panic scripts/flash.sh m5 <port>   # a build that panics once, 20 s after power-on (or =hang): proves the restart (ADR-0013)
```

Hardware setup: a Heltec V4 running MeshCore C++ v1.18 over USB as the reference (`/dev/cu.usbmodem*` on macOS), the ThinkNode M5 on `/dev/cu.wchusbserial*` (CH340 bridge; on macOS the WCH driver). The numbers change whenever USB re-enumerates: check `ls /dev/cu.*` first.
