# Verification and review cycles

Thandy uses three layers of verification because the desktop UI cannot be
visually driven in every environment.

## 1. Compile and lint gate

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets
```

The only known lint noise comes from the vendored `iced_winit` patch using a
deprecated futures receiver method. Project crates are expected to be clean.

## 2. Automated tests

```sh
cargo test --workspace
./scripts/verify.sh
```

Coverage includes:

- action-engine: HTTP execution against a local server, preprocessing,
  output planning, dynamic variables, redirects and response limits.
- api-workbench: scoped variables, environment precedence, request
  preparation, persisted JSON response filters, Postman v2.1 and encrypted
  export/import, and JSON Pointer tree flattening.
- storage: schema migration from v1 through v3, executions, pruning, settings,
  MCP sessions/audit and backup.
- desktop: clipboard privacy filter, text/image/file/rich-HTML dedupe and
  restore, screenshot portal URI/PNG validation and clipboard mirroring, WAV
  header validation and recorder backends, hold-to-record audio, palette
  navigation, relative-time formatting, shortcut preprocessing/output mapping,
  runtime clipboard/secret injection, output execution, Postman UI round trips,
  MCP session panel, workspace persistence, secret-vault encryption with OS
  keyring and fallback/migration, theme contrast/persistence, translation
  catalogue, tray D-Bus item/menu, session-aware shortcuts, platform helpers
  and loopback TCP IPC.
- mcp: JSON-RPC protocol validation, structured errors and cancellation,
  permission matrix, redaction and write-only secrets, append-only audit,
  concurrency, fuzz framing/schema validation, loopback HTTP and Unix
  transports, E2E project flows, performance budgets and tool-schema snapshot.

The current offline run has 195 Rust tests passing (3 action-core, 15
action-engine including 1 perf, 28 api-workbench, 3 ctl, 108 desktop, 32 mcp,
6 storage).

## 2.1 Official MCP SDK conformance

```sh
cargo build --offline -p thandy-mcp
node scripts/mcp-conformance.mjs --bin target/debug/thandy-mcp
```

The script uses the official `@modelcontextprotocol/sdk` when available in the
local npm/npx cache (or `MCP_SDK_PATH`) and exits with status 2 when it is not,
so offline environments can skip it. `scripts/verify.sh` runs this check and
treats exit status 2 as a clean skip. It checks initialize/capability
negotiation, ping, paginated tool listing, resources/templates/prompts,
progress notifications, structured errors, read-only capability denial,
history and workspace package resources.

## 3. Performance smoke tests

`crates/action-engine/tests/perf.rs` sends 50 sequential requests to a local
loopback server. `json_tree::tests::flattens_large_documents_within_budget`
flattens a 15,002-row JSON document. Both tests use generous ceilings: they are
regression guards, not micro-benchmarks.

For end-to-end hotkey latency and memory, build the release binaries and run:

```sh
cargo build --release -p thandy-desktop -p thandy-ctl
python3 scripts/bench-hotkey.py --check
```

The benchmark forces X11 for window detection, uses isolated XDG directories
and records warm IPC, warm clipboard window, cold start, background/clipboard
RSS and binary sizes in `reports/perf-hotkey.json`. Window metrics are skipped
when no X11 display or `xdotool` is available. The latest milestone run
measured a warm IPC p95 under 5 ms, a warm clipboard window p95 under 40 ms and
a cold start to the clipboard window under 60 ms on the available session.

## 4. Capability audit

```sh
python3 scripts/spec_audit.py
```

The audit reads source files and reports PASS, PARTIAL or MISSING for every
capability in the milestone (currently 43 checks: 43 PASS, 0 PARTIAL, 0
MISSING). Capabilities with physical-hardware or live-compositor caveats carry
explicit notes instead of being downgraded, while Windows/macOS compile checks
and Linux live validation remain clearly separated in the docs.

## 5. Repeated reviewer cycles

```sh
./scripts/review_cycles.sh 20
```

Each cycle runs formatting, the complete workspace test suite, the capability
audit and `scripts/review.py`, an independent static reviewer that rejects
unfinished markers, debug macros, unexpected MISSING capabilities, unsupported
platform claims and missing headless-limitation documentation. Clippy runs
every fifth cycle and on the final cycle. The console log is written to
`reports/review-cycles.log` and the per-cycle reviewer table to
`reports/review-cycles.md`.

## 6. Live GUI and IPC smoke test

```sh
cargo build -p thandy-desktop -p thandy-ctl
./scripts/smoke-gui.sh
```

The script starts the real binary with an isolated HOME/XDG data directory,
waits for the single-instance Unix socket, verifies that SQLite was created,
forwards a clipboard-window command through the installed `thandy-ctl` client
and stops the app. It skips cleanly when no `DISPLAY` or `WAYLAND_DISPLAY` is
available. The milestone run validated GUI startup, database initialization and
IPC forwarding on the available Linux session.

## 7. Installer test

```sh
./install.sh --source . --prefix /tmp/thandy-install
/tmp/thandy-install/bin/thandy-desktop --background
/tmp/thandy-install/bin/thandy-ctl toggle-clipboard-history
./install.sh --uninstall --prefix /tmp/thandy-install
```

The installer supports both a local checkout and the curl path used in the
README. It builds with `--release --locked`, installs `thandy-desktop`,
`thandy-ctl` and `thandy-mcp` side by side, writes an absolute desktop entry
and keeps user data outside the prefix.

## Remaining runtime limitations

The following items compile and have unit coverage but were not visually or
physically validated:

- The XDG screenshot portal picker and annotation overlay on a live compositor;
  only the pure editor operations and PNG output are covered by tests.
- Microphone capture with `pw-record`, `parecord` or `arecord`; no live
  microphone input was exercised.
- Primary-selection and file-manager clipboard helpers (`wl-paste`, `xclip`,
  `xsel`) were not installed, so those capture paths were not exercised live.
- Live system clipboard ownership (polling, image/image-file handoff and
  copying composed screenshots to external apps) was tested via pure state
  transitions and persisted history, not against a real compositor clipboard.
- MCP HTTP/Unix transports were tested against loopback sockets; connecting a
  public tunnel or a remote MCP client is out of scope for the local-only
  server.
- The system tray is served over StatusNotifierItem/dbusmenu by a private
  D-Bus test bus; integration with a full desktop panel session was not
  exercised live.
- Windows and macOS compile in the cross-platform CI job, but native runtime
  behavior (notifications, screenshots, autostart, recorder, tray fallback) was
  not exercised on real Windows/macOS machines.
- KDE shortcut configuration and GNOME/wlroots portal paths are covered by pure
  classification/config tests; live KDE Plasma session wiring was not tested.
- The OS keyring uses Secret Service over D-Bus and was tested with an injected
  store plus fallback paths; a live desktop keyring prompt was not exercised.
