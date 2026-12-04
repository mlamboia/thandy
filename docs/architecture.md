# Architecture

## Desktop flow

The desktop shell is a three-pane HTTP workbench: a collection tree, a request editor, and a response viewer. Requests are edited as data and converted into the existing action-engine contract at send time, so the request engine stays independent from the GUI and workspace persistence.

1. `thandy-api-workbench` owns workspaces, collections, nested folders, requests, auth/body settings, variable scopes, request preparation, and encrypted export packages.
2. `thandy-action-engine` builds and executes HTTP requests with one reusable Reqwest client, bounded concurrency, cancellation, response interpretation, and response size limits.
3. `thandy-storage` persists action shortcuts, webhook settings/history, and generic JSON settings in SQLite.
4. `thandy-desktop` presents API Studio, request shortcuts, settings, and webhook controls. A small Axum listener accepts local webhook traffic; `cloudflared` can expose it through a temporary public Quick Tunnel.

Multiple workspaces are stored together as a serde document in the `settings` table, with the active workspace ID stored separately. A legacy single-workspace setting is read and migrated on the next save. Workspace, collection, folder, and request values survive application restarts. Editing is intentionally compact: query parameters, headers, variables, and URL encoded forms use `name=value` lines; a leading `#` disables a line. Multipart uses `name=@/path/to/file` for file parts.

## Variable resolution

Variables resolve in this order: workspace, collection, each enclosing folder from outermost to innermost, then request. A narrower scope overrides a broader value. Enabled variables support nested `{{name}}` references. Missing names, duplicate names inside one scope, malformed templates, and cycles are reported before the request is sent.

The resolved map is passed to the HTTP engine as request input. The engine substitutes references in the URL, query, header, auth, and body fields. JSON values are recursively expanded while preserving their JSON types except where a value itself contains a template string.

## Request and response support

The workbench supports arbitrary HTTP methods; query parameters and headers; no auth, Bearer, Basic, and API key auth; and no body, JSON, text, URL encoded form, multipart text/file parts, or streamed binary files. The engine uses a shared Reqwest client and lazy Tokio runtime, allows cancellation, and caps responses at 10 MiB by default for each request. Responses display status, headers, and formatted JSON, UTF-8 text, or a binary size summary.

Request shortcuts are named actions linked to saved request IDs. They use the same request editor data and can be created, edited, duplicated, run, and exported from the Shortcuts area. Encrypted shortcut exports include a request snapshot so a shortcut can be imported into another workspace without losing its linked request.

The desktop app registers the clipboard-history and main-window bindings in GNOME's custom keyboard shortcut list. Clipboard history and the main API window are separate windows and are toggled over the local IPC socket.

Each webhook has a UUID route under `/hooks/`, an editable status/content type/body, and an expiration timestamp. The listener binds to loopback only. Cloudflare Quick Tunnels provide a free, temporary hostname without an account; hostnames change across tunnel restarts while the local UUID route stays stable. Request records include headers and body and are retained in SQLite according to a configurable limit (20 by default).

## Encrypted export

An export package contains a format marker, schema version, and one workspace, collection, folder, request, shortcut, or list of shortcuts. Thandy prefixes the encrypted payload with a private `.thandy` file marker and encrypts the package using the age scrypt passphrase format. The passphrase is required to decrypt. Import rejects unknown markers, unsupported package versions, oversized files, malformed data, and incorrect passphrases.

Imports are additive: IDs are regenerated to avoid colliding with local resources, collection/folder names are disambiguated, and a workspace export's global variables are copied into each imported collection's scope. This keeps the imported collections self-contained and avoids changing globals already used by the current workspace. Existing collection variables take precedence over copied globals. Export passphrases are not stored in SQLite.

Workspace and variable values in the local SQLite database are currently stored as regular application data. The encrypted export protects the exported file; it does not encrypt the local database. Do not treat the database as an encrypted credential vault.

## GUI and platform scope

The shell uses Iced 0.14 with a software `tiny-skia` renderer and X11/Wayland features. Linux is the validated target. GNOME global shortcuts use GNOME custom-keybinding settings as a Wayland fallback. Platform-wide shortcut setup, public tunnel binaries, and file dialogs need native runtime validation before support on Windows or macOS is claimed.

## Validation

Backend contract tests cover nested scope precedence, variable errors, request preparation, encrypted export round trips, wrong passphrases, and envelope rejection. Workspace-wide compilation and linting should be run before release; a release build and manual smoke test are still needed for each supported desktop environment.
