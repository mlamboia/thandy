# Thandy

Thandy is a small native API workbench built around editing and sending HTTP requests. It is designed for collections, nested folders, request configuration, scoped variables, local persistence, and encrypted exports.

## API workbench

- Create and switch between workspaces, then create collections, folders, nested folders, and requests inside each one.
- Configure HTTP method, URL, query parameters, headers, auth (Bearer, Basic, API key), and JSON, text, URL encoded form, multipart, or binary request bodies.
- Define variables at workspace, collection, folder, environment, and request scope. More specific scopes override broader ones; `{{variable}}` references are resolved before sending. Dynamic values include `{{timestamp}}`, `{{date}}`, `{{uuid}}`, `{{os}}`, `{{arch}}`, `{{random.int}}`, `{{env.NAME}}` and `{{execution.id}}`.
- Inspect response status, headers, and JSON, text, binary, or image bodies. A JSON tree exposes escaped JSON Pointers that can be saved as a response filter. Requests can be cancelled; timeouts and response size caps are editable per request.
- Export the selected workspace, collection, folder, request, or saved shortcut, or export all saved shortcuts. `.thandy` files are encrypted with a passphrase and imported through Thandy.
- Persist the workspace in SQLite on this device. Edits are saved as they are made.
- Create named one-click shortcuts linked to saved requests in the **Shortcuts** area. Right-click requests to duplicate, rename, export, delete, or create a shortcut; drag requests onto another collection or folder to move them.
- Shortcut inputs include text/files, clipboard text, primary selection, file-manager selection, screenshots, and microphone audio. Input text can be trimmed, uppercased, HTML-stripped, or Base64-encoded before sending; results can be shown, copied, saved to a file, announced by notification, or used to chain another action.
- Save JSON Pointers as persisted response filters, then copy or export the filtered value from the response viewer.
- Import and export Postman Collection v2.1 collections, environments and globals (including data dumps) with `_thandy` metadata for round trips. Postman scripts, events and tests are preserved as metadata and never executed.
- Track every request in **History** with status, duration, response size, and errors. History is stored in SQLite and can be cleared from the UI.
- Open the command palette with **Ctrl+K** for sections, new requests/shortcuts, clipboard controls, export, and cancellation.
- Run Thandy as a Model Context Protocol server with `thandy-mcp --stdio` (or loopback Streamable HTTP / Unix socket transports). Sessions are scoped by capability, audited, revocable from the **MCP** panel, and cover workspace/request tools, resources and prompts.
- Create multiple public webhooks in the **Webhooks** area. Each has its own stable `/hooks/<id>` path, configurable response status/body, an activation window (4 hours by default), and an inspectable request history.

Public webhooks use Cloudflare Quick Tunnels. Thandy can install the official `cloudflared` binary after verifying its SHA-256 release checksum. Quick Tunnel hostnames are temporary and change when a tunnel is restarted; the webhook path and its saved response stay the same. The endpoint is public to anyone who has its URL. Thandy stores the latest 20 requests by default; this limit can be changed in Settings.

Global shortcuts use native registration on X11, Windows and macOS, the XDG GlobalShortcuts portal on Wayland (with GNOME custom bindings and KDE `kglobalshortcutsrc` fallbacks), and can be reapplied in Settings. `Ctrl+Alt+H` toggles clipboard history, `Ctrl+Alt+F` favorites the latest item and `Ctrl+Alt+K` toggles the main window. Clipboard history captures text, PNG images, file lists and rich HTML, deduplicates entries, has a configurable retention limit, a pause switch, and an optional token-like value filter. Screenshots are copied to the system clipboard and mirrored into clipboard history; edits update the same image entry. Secrets can be stored in an age-encrypted local vault and referenced as `{{secret.NAME}}`; the local vault key is kept in the operating system Secret Service keyring when available, with a `0600` file fallback and automatic migration.

A system tray icon (StatusNotifierItem + dbusmenu over D-Bus) restores the window, toggles clipboard history and quits the background instance on Linux. Appearance settings switch between Dark and Light themes and between English, Português (Brasil) and Español; both choices persist locally. Audio shortcuts support hold-to-record (record while the shortcut is held, send on release) with a press-to-toggle fallback. Linux audio recording uses `pw-record`, `parecord`, or `arecord`, macOS uses `ffmpeg` with AVFoundation, and both produce a 16 kHz mono WAV. Selected-text capture uses the primary selection through `wl-paste`, `xclip`, or `xsel`. Live capture paths require a desktop session and are not validated in headless CI.

Headers, query values, form fields, variables, and environments are edited as rows with labels and enable/disable controls; authorization uses direct Bearer, Basic, or API-key fields, and multipart bodies use file parts with a path picker.

## Install from GitHub

The installer downloads the source, builds the optimized release binaries and
installs them under `~/.local` without requiring root:

```sh
curl -fsSL https://raw.githubusercontent.com/mlamboia/thandy/main/install.sh | bash
```

Pin a tag for a reproducible install, or choose another user-writable prefix:

```sh
curl -fsSL https://raw.githubusercontent.com/mlamboia/thandy/main/install.sh \
  | bash -s -- --ref v0.1.0
curl -fsSL https://raw.githubusercontent.com/mlamboia/thandy/main/install.sh \
  | bash -s -- --prefix "$HOME/opt/thandy"
```

The script checks for a Rust 1.92+ toolchain and installs a minimal rustup
toolchain when one is missing. It installs `thandy-desktop`, `thandy-ctl` and
`thandy-mcp` side by side. On Debian/Ubuntu, Fedora or Arch it can install
the X11/Wayland development packages with `--install-deps`; without that flag it
prints the exact package names and exits. `--uninstall` removes the installed
binaries, desktop entry and icon while leaving workspace data untouched.

The installed desktop entry launches the small `thandy-ctl` client. Global
shortcuts therefore do not open the GUI process or the GIO desktop launcher
when Thandy is already running in the background. To make hotkeys immediate,
enable **Start Thandy in the background** in Settings and use the shortcut
repair action once.

## Build and run

Install Rust 1.92 or newer, then run:

```sh
cargo run -p thandy-desktop
```

Build optimized local binaries with:

```sh
cargo build --release -p thandy-desktop -p thandy-ctl -p thandy-mcp
```

Run the MCP server on stdio for a desktop client, or create a scoped session
for HTTP/Unix transports:

```sh
thandy-mcp --stdio
thandy-mcp sessions create --label "Automation" --scopes read,execute
```

The SQLite database is created in the operating system's application data directory. On Linux this follows the XDG data directory conventions. Saved workspace values are stored in that local database; encrypted exports protect files when they are shared or moved. The database schema is versioned and Settings can write a consistent local backup.

Run the full verification suite with `./scripts/verify.sh`, the repeated reviewer loop with `./scripts/review_cycles.sh 20`, the official MCP SDK conformance check with `node scripts/mcp-conformance.mjs`, and build a relocatable Linux archive with `./scripts/package-linux.sh`. Each reviewer cycle runs formatting, the whole test suite, a capability audit and a static reviewer; the results are recorded under `reports/`. See [docs/verification.md](docs/verification.md) for coverage and headless limitations.

The current desktop crate enables Iced's X11 and Wayland backends with the software `tiny-skia` renderer. Linux is the live-validated target in this milestone. Windows and macOS need native build and runtime validation before being advertised as fully validated, although platform helpers, a loopback TCP single-instance fallback, autostart and CI compile checks are in place. `scripts/smoke-gui.sh` validates real GUI startup and single-instance IPC when a display is available.

## Workspace crates

- `crates/api-workbench`: API workspace model, request preparation, scoped variables, and encrypted import/export.
- `crates/action-engine`: shared Reqwest client, request execution, response interpretation, cancellation, and size limits.
- `crates/action-core`: serializable action definitions used by saved shortcuts and the shared request engine.
- `crates/storage`: SQLite persistence.
- `crates/ctl`: dependency-light hotkey client that forwards a command to the running instance or starts it in the background.
- `crates/mcp`: dependency-light MCP server (stdio, loopback Streamable HTTP, Unix socket) with scoped sessions, audited tools, resources, prompts and redaction.
- `crates/desktop`: Iced desktop workbench, clipboard text/image/file/rich history, shortcuts, command palette, history, audio recorder integration, screenshot editor, OS keyring-backed secret vault, system tray, light/dark themes, translations, webhooks, MCP panel and settings.

An example HTTP action preset is in [presets/http-json-echo.json](presets/http-json-echo.json). Its `.invalid` endpoint is a placeholder.

See [docs/architecture.md](docs/architecture.md) for implementation boundaries and format details, [docs/ROADMAP.md](docs/ROADMAP.md) for the delivered MCP milestone and performance targets, and [docs/EXPECTATIONS.md](docs/EXPECTATIONS.md) for the point-by-point project expectations and status checklist.
