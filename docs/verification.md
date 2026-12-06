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
  validation, palette ranking, output execution and secret-vault encryption.

## 3. Performance smoke tests

`crates/action-engine/tests/perf.rs` sends 50 sequential requests to a local
loopback server. `json_tree::tests::flattens_large_documents_within_budget`
flattens a 15,002-row JSON document. Both tests use generous ceilings: they are
regression guards, not micro-benchmarks.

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

Each cycle runs formatting, the complete workspace test suite and the
capability audit. Clippy runs every fifth cycle and on the final cycle. The log
is written to `reports/review-cycles.log`.

## Headless limitations

This repository was developed in a headless Linux environment. The following
items compile and have unit coverage but were not visually or physically
validated:

- XDG screenshot portal picker and annotation rendering on a live compositor.
- Microphone capture with `pw-record`, `parecord` or `arecord`.
- Primary-selection and file-manager clipboard helpers (`wl-paste`, `xclip`,
  `xsel`).
- System tray/AppIndicator integration, which is not implemented.
- Windows and macOS builds, which are not supported or advertised.
