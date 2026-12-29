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
- Track every request in **History** with status, duration, response size, and errors. History is stored in SQLite and can be cleared from the UI.
- Open the command palette with **Ctrl+K** for sections, new requests/shortcuts, clipboard controls, export, and cancellation.
- Create multiple public webhooks in the **Webhooks** area. Each has its own stable `/hooks/<id>` path, configurable response status/body, an activation window (4 hours by default), and an inspectable request history.

Public webhooks use Cloudflare Quick Tunnels. Thandy can install the official `cloudflared` binary after verifying its SHA-256 release checksum. Quick Tunnel hostnames are temporary and change when a tunnel is restarted; the webhook path and its saved response stay the same. The endpoint is public to anyone who has its URL. Thandy stores the latest 20 requests by default; this limit can be changed in Settings.

On GNOME, `Ctrl+Alt+H` toggles clipboard history and `Ctrl+Alt+K` toggles the main window. Both can be reapplied in Settings. Clipboard history has a configurable retention limit, a pause switch, and an optional token-like value filter. Secrets can be stored in an age-encrypted local vault and referenced as `{{secret.NAME}}`; the local vault key is protected by file permissions, not an OS keyring.

Linux audio recording uses `pw-record`, `parecord`, or `arecord` and produces a 16 kHz mono WAV. Selected-text capture uses the primary selection through `wl-paste`, `xclip`, or `xsel`. Both require a live desktop session and are not validated in headless CI.

For headers, query values, form fields, and variables, the compact editor uses one `name=value` per line. Prefix a line with `#` to disable it. In multipart bodies use `name=@/path/to/file` for a file part.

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
toolchain when one is missing. On Debian/Ubuntu, Fedora or Arch it can install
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

Build an optimized local binary with:

```sh
cargo build --release -p thandy-desktop -p thandy-ctl
```

The SQLite database is created in the operating system's application data directory. On Linux this follows the XDG data directory conventions. Saved workspace values are stored in that local database; encrypted exports protect files when they are shared or moved. The database schema is versioned and Settings can write a consistent local backup.

Run the full verification suite with `./scripts/verify.sh`, the repeated reviewer loop with `./scripts/review_cycles.sh 20`, and build a relocatable Linux archive with `./scripts/package-linux.sh`. Each reviewer cycle runs formatting, the whole test suite, a capability audit and a static reviewer; the results are recorded under `reports/`. See [docs/verification.md](docs/verification.md) for coverage and headless limitations.

The current desktop crate enables Iced's X11 and Wayland backends with the software `tiny-skia` renderer. Linux is the validated target in this milestone. Windows and macOS need native build and runtime validation before being advertised as supported. There is no system tray icon, no localisation catalogue, and the UI is dark-only. `scripts/smoke-gui.sh` validates real GUI startup and single-instance IPC when a display is available.

## Workspace crates

- `crates/api-workbench`: API workspace model, request preparation, scoped variables, and encrypted import/export.
- `crates/action-engine`: shared Reqwest client, request execution, response interpretation, cancellation, and size limits.
- `crates/action-core`: serializable action definitions used by saved shortcuts and the shared request engine.
- `crates/storage`: SQLite persistence.
- `crates/ctl`: dependency-light hotkey client that forwards a command to the running instance or starts it in the background.
- `crates/desktop`: Iced desktop workbench, clipboard history, shortcuts, command palette, history, audio recorder integration, screenshot editor, secret vault, webhooks and settings.

An example HTTP action preset is in [presets/http-json-echo.json](presets/http-json-echo.json). Its `.invalid` endpoint is a placeholder.

See [docs/architecture.md](docs/architecture.md) for implementation boundaries and format details, [docs/ROADMAP.md](docs/ROADMAP.md) for the complete MCP server design and performance targets, and [docs/EXPECTATIONS.md](docs/EXPECTATIONS.md) for the point-by-point project expectations and status checklist.
