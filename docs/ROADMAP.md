# Thandy roadmap

This document records the next milestone after the Linux-first desktop release.
The MCP server milestone below is now implemented in `crates/mcp` and shipped by
the installer and Linux package; the performance work remains planned.

## Complete MCP server (delivered)

Thandy exposes the project as a Model Context Protocol server through the
`thandy-mcp` crate. The MCP layer reuses the existing domain crates and the
action engine so an MCP client sees the same collections, variables, requests
and execution history as the desktop UI.

Implementation notes: tool schemas are maintained in `crates/mcp/src/tools.rs`
with a JSON-Schema subset validator and a snapshot at
`crates/mcp/tests/snapshots/tools_list.json` (offline builds do not include
`schemars`). Official-client conformance is verified by
`scripts/mcp-conformance.mjs` against the TypeScript MCP SDK, in addition to the
Rust protocol/security/transport suites.

### Process and transports

- New dependency-light crate `thandy-mcp` that links
  `thandy-action-core`, `thandy-storage`, `thandy-api-workbench` and
  `thandy-action-engine`, but never Iced.
- `thandy-mcp --stdio` for desktop clients that spawn a child process.
- Streamable HTTP on `127.0.0.1` with a per-session bearer token for clients
  that need a long-lived endpoint; never bind to a public interface by default.
- Optional Unix-socket transport for local tools that cannot use stdio.
- Graceful single-instance coordination with the desktop binary through the
  existing `thandy.sock`, with MCP sessions independent from GUI windows.

### Tools

Read-only tools:

- `workspace.list`, `workspace.get`, `collection.list`, `folder.list`,
  `request.list`, `request.get`.
- `variable.list` and `variable.resolve` with workspace, collection, folder,
  request and environment scopes.
- `history.list`, `history.get`, `execution.list`, `execution.get`.
- `shortcut.list`, `webhook.list`, `settings.get`.
- `response.inspect` for status, headers, content type, body size and a JSON
  pointer projection without dumping large bodies by default.

Mutating tools, each auditable and permission-gated:

- `workspace.create`, `workspace.rename`, `workspace.duplicate`.
- `collection.*`, `folder.*` and `request.*` CRUD, move, reorder and recursive
  delete.
- `variable.set`, `variable.delete`, `environment.select`.
- `history.clear`, `history.replay`.
- `shortcut.create`, `shortcut.update`, `shortcut.run`.
- `webhook.create`, `webhook.update`, `webhook.start`, `webhook.stop`.
- `export.workspace`, `export.collection`, `import.package`, including the
  existing password-encrypted `.thandy` envelope.
- `request.prepare` and `request.send` using the normal preprocessing,
  redirect, auth, timeout and cancellation pipeline. Secrets are referenced by
  name and never returned in the result.

Destructive and network-facing tools require an explicit capability in the MCP
session token. A read-only token cannot call `request.send`, delete entities or
read secrets.

### Resources

- `thandy://workspace/{id}` and nested collection/folder/request documents.
- `thandy://request/{id}/schema` with an example body and response shape.
- `thandy://history/{id}` and `thandy://execution/{id}` with redacted secret
  values.
- `thandy://docs/{topic}` for the request DSL, variable precedence and import
  format.
- MIME types: `application/json`, `text/markdown` and
  `application/vnd.thandy.package+json`.

### Prompts

- `debug-failed-request`: inspect an execution, compare request snapshots and
  propose a fix.
- `document-endpoint`: generate Markdown documentation from a request and its
  latest response.
- `generate-tests`: derive happy-path and error-path cases from a request.
- `migrate-collection`: transform an imported collection into Thandy variables
  and environments.
- `review-secrets`: find secret names that are referenced but not defined,
  without revealing values.

### Security and auditing

- Capability-scoped tokens: `read`, `write`, `execute`, `secrets:write`,
  `export`, `webhooks`.
- Secret values are write-only through MCP; resources and execution results
  always redact them.
- Every mutating call and every executed request is written to an append-only
  audit table with session id, tool, target and timestamp. Audit rows never
  include bodies or secret values.
- Loopback-only HTTP by default, short-lived tokens, origin checks, request size
  limits and rate limiting.
- No arbitrary shell execution and no unrestricted filesystem access. File
  inputs must use the existing picker or an explicitly allowed directory.
- The desktop UI gets an MCP panel showing active sessions, scopes, last calls
  and a one-click revoke action.

### Protocol and testing

- JSON-RPC request validation with structured errors and cancellation.
- Tool input/output JSON schemas maintained explicitly in
  `crates/mcp/src/tools.rs` with a JSON-Schema subset validator and snapshot
  tested (64 tools).
- Conformance tests with an official MCP client, including initialize,
  capability negotiation, pagination, progress notifications and errors.
- Permission-matrix tests proving that read-only tokens cannot mutate, execute
  or read secrets.
- Concurrency tests for parallel sessions sharing one SQLite database.
- End-to-end tests: create a request, run it against a loopback server, inspect
  history, export and re-import.
- Fuzz the JSON-RPC framing and tool-schema validation.
- Performance budget: tool overhead under 5 ms excluding the HTTP request;
  history listing under 50 ms for 500 records.

### Milestones

1. **M1 — read-only core**: stdio transport, workspace/request/history
   resources and read tools.
2. **M2 — audited mutations**: CRUD tools, capabilities, audit table and
   desktop session panel.
3. **M3 — execution**: prepare/send/cancel, streaming progress and redaction.
4. **M4 — HTTP transport**: loopback HTTP, bearer tokens, rate limits and
   concurrency hardening.
5. **M5 — ecosystem**: prompts, schema snapshots, official-client conformance
   and packaging of `thandy-mcp`.

## Performance work

The desktop application is expected to be extremely light and the global
shortcut must feel immediate. The design target is a warm shortcut window in
well under 100 ms and a cold start in well under one second on an SSD.

### Current architecture choices

- Global shortcuts go through `thandy-ctl`, a small client that links neither
  Iced nor SQLite. It writes one command to the local Unix socket and exits.
- The desktop binary parses arguments and forwards to an existing instance
  before opening SQLite, the workspace document, the secret vault or the GUI.
- Desktop integration (icon resizing, `.desktop` files and GNOME shortcut
  repair) runs after the socket is live, in a named background thread.
- GNOME keybindings execute the hotkey client directly instead of
  `gtk-launch`, which depends on the desktop database cache and adds a GIO
  launch in front of every keypress.
- Release builds use thin LTO, one codegen unit and symbol stripping.

### Measured baseline

Headless Linux, release build, isolated XDG directories, X11 backend:

| Scenario | Result |
| --- | --- |
| Warm IPC command through the local socket | 1.4 ms p50, 2.4 ms p95 |
| Warm clipboard window, existing process | 29 ms p50, 34 ms p95 |
| Cold start to first clipboard window | 46 ms p50, 47 ms p95 |
| Background RSS | ~26 MB |
| Clipboard window RSS | ~55 MB |
| `thandy-ctl` binary on disk | ~423 KB |
| Release GUI binary on disk | ~28 MB |
| Linux release archive | ~13 MB |

Measurements are produced by `scripts/bench-hotkey.py`; rerun it on the target
machine before claiming a regression or improvement.

### Planned improvements

- **Lazy workspace hydration**: open the first window with only the active
  workspace summary and load collections, webhook history, execution history
  and the secret vault after the first frame.
- **Lazy secret vault**: unlock the age identity on the first secret use rather
  than during every cold start.
- **Typed settings batch read**: replace many independent SQLite setting reads
  with one transaction and a versioned settings snapshot.
- **SQLite tuning**: keep WAL, set a bounded cache, checkpoint in the
  background and avoid synchronous writes on the UI thread.
- **Virtualized lists**: request, history and clipboard lists should render only
  visible rows; the JSON tree already caps rendered rows.
- **Incremental JSON tree**: flatten only expanded nodes and reuse rows across
  frames for large documents.
- **HTTP client reuse**: one pooled `reqwest` client per runtime, connection
  reuse and streaming bodies instead of buffering everything.
- **Zero-copy response bodies**: expose bytes to the viewer and export path
  without repeated UTF-8 copies.
- **Frame budget instrumentation**: record time spent in update, view, layout
  and render, with a debug overlay and a CI threshold.
- **Startup tracing**: emit phase timings (arg parse, socket, storage, first
  frame, first window) behind an opt-in flag and fail the benchmark when the
  p95 regresses.
- **Profile-guided optimization**: collect a release PGO profile from a scripted
  startup and hotkey session, then compare binary size and latency.
- **Memory ceilings**: track RSS in the benchmark and keep the idle process
  below 90 MB and the clipboard window below 120 MB.
- **Package size**: shrink the 13 MB archive by removing unused image codecs,
  checking symbol and section sizes, and evaluating `opt-level = "s"` for
  non-hot paths.
- **Regression gate**: make `scripts/bench-hotkey.py` part of release
  verification on machines with a display, with per-metric budgets and a JSON
  report committed under `reports/`.

### Targets

| Metric | Target |
| --- | --- |
| Warm hotkey IPC | p95 under 10 ms |
| Warm clipboard window | p95 under 100 ms |
| Cold start to clipboard window | p95 under 750 ms |
| Background RSS | under 90 MB |
| Clipboard window RSS | under 120 MB |
| `thandy-ctl` binary | under 1 MB |
| Linux archive | under 15 MB |
| MCP tool overhead | under 5 ms excluding network |
| JSON tree, 5,000 items | under 100 ms |

## Desktop follow-ups delivered

- System tray integration over StatusNotifierItem + dbusmenu with a graceful
  non-Linux fallback.
- Internationalisation with an English, Português (Brasil) and Español
  catalogue and persisted selector.
- Light theme through the `theme.rs` design-token refactor with WCAG AA contrast
  tests.
- Platform helpers, loopback TCP single-instance IPC, macOS ffmpeg recording,
  autostart/notifications/screenshot commands and Windows/macOS CI compile
  checks. Native runtime validation on real Windows/macOS machines remains
  pending before full support is advertised.

## Remaining validation follow-ups

- Live validation of the screenshot portal, microphone capture, system tray
  session, OS keyring prompts and selection helpers on GNOME, KDE and wlroots
  compositors.
