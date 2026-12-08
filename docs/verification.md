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
  preparation, JSON Pointer tree flattening and encrypted export/import.
- storage: schema migration from v1, executions, pruning, settings and backup.
- desktop: clipboard privacy filter, screenshot editor operations, WAV header
  validation, palette navigation, relative-time formatting, shortcut
  preprocessing/output mapping, runtime clipboard/secret injection, output
  execution, workspace persistence and secret-vault encryption.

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
capability in the milestone. PARTIAL entries always include the platform or
runtime limitation that prevented full validation.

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
README. It builds with `--release --locked`, installs `thandy-desktop` and
`thandy-ctl` side by side, writes an absolute desktop entry and keeps user data
outside the prefix.

## Remaining runtime limitations

The following items compile and have unit coverage but were not visually or
physically validated:

- The XDG screenshot portal picker and annotation overlay on a live compositor;
  only the pure editor operations and PNG output are covered by tests.
- Microphone capture with `pw-record`, `parecord` or `arecord`; no live
  microphone input was exercised.
- Primary-selection and file-manager clipboard helpers (`wl-paste`, `xclip`,
  `xsel`) were not installed, so those capture paths were not exercised live.
- System tray/AppIndicator integration is not implemented.
- Internationalisation and a light theme are not implemented.
- Windows and macOS builds are not supported or advertised.
