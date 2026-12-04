# Thandy

Thandy is a small native API workbench built around editing and sending HTTP requests. It is designed for collections, nested folders, request configuration, scoped variables, local persistence, and encrypted exports.

## API workbench

- Create and switch between workspaces, then create collections, folders, nested folders, and requests inside each one.
- Configure HTTP method, URL, query parameters, headers, auth (Bearer, Basic, API key), and JSON, text, URL encoded form, multipart, or binary request bodies.
- Define variables at workspace, collection, folder, and request scope. More specific scopes override broader ones; `{{variable}}` references are resolved before sending.
- Inspect response status, headers, and JSON, text, or binary body. Requests can be cancelled, and response sizes are capped.
- Export the selected workspace, collection, folder, request, or saved shortcut, or export all saved shortcuts. `.thandy` files are encrypted with a passphrase and imported through Thandy.
- Persist the workspace in SQLite on this device. Edits are saved as they are made.
- Create named one-click shortcuts linked to saved requests in the **Shortcuts** area. Right-click requests to duplicate, rename, export, delete, or create a shortcut; drag requests onto another collection or folder to move them.
- Create multiple public webhooks in the **Webhooks** area. Each has its own stable `/hooks/<id>` path, configurable response status/body, an activation window (4 hours by default), and an inspectable request history.

Public webhooks use Cloudflare Quick Tunnels. Thandy can install the official `cloudflared` binary after verifying its SHA-256 release checksum. Quick Tunnel hostnames are temporary and change when a tunnel is restarted; the webhook path and its saved response stay the same. The endpoint is public to anyone who has its URL. Thandy stores the latest 20 requests by default; this limit can be changed in Settings.

On GNOME, `Ctrl+Alt+H` toggles clipboard history and `Ctrl+Alt+K` toggles the main window. Both can be reapplied in Settings.

For headers, query values, form fields, and variables, the compact editor uses one `name=value` per line. Prefix a line with `#` to disable it. In multipart bodies use `name=@/path/to/file` for a file part.

## Build and run

Install Rust 1.92 or newer, then run:

```sh
cargo run -p thandy-desktop
```

Build an optimized local binary with:

```sh
cargo build --release -p thandy-desktop
```

The SQLite database is created in the operating system's application data directory. On Linux this follows the XDG data directory conventions. Saved workspace values are stored in that local database; encrypted exports protect files when they are shared or moved.

The current desktop crate enables Iced's X11 and Wayland backends with the software `tiny-skia` renderer. Linux is the validated target in this milestone. Windows and macOS need native build and runtime validation before being advertised as supported.

## Workspace crates

- `crates/api-workbench`: API workspace model, request preparation, scoped variables, and encrypted import/export.
- `crates/action-engine`: shared Reqwest client, request execution, response interpretation, cancellation, and size limits.
- `crates/action-core`: serializable action definitions used by saved shortcuts and the shared request engine.
- `crates/storage`: SQLite persistence.
- `crates/desktop`: Iced desktop workbench.

An example HTTP action preset is in [presets/http-json-echo.json](presets/http-json-echo.json). Its `.invalid` endpoint is a placeholder.

See [docs/architecture.md](docs/architecture.md) for implementation boundaries and format details.
