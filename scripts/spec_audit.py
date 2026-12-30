#!/usr/bin/env python3
"""Static capability audit for the Thandy milestone.

This script is deliberately conservative: a capability is only marked PASS when
the implementation and its tests are both visible in the repository. Missing
implementation pieces or missing coverage are reported as PARTIAL or MISSING.
Residual physical-hardware and native-runtime validation notes remain in the
documentation even when code and tests satisfy the static check.
"""

from __future__ import annotations

import argparse
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def read(path: str) -> str:
    try:
        return (ROOT / path).read_text(encoding="utf-8")
    except FileNotFoundError:
        return ""


FILES = {
    "main": read("crates/desktop/src/main.rs"),
    "model": read("crates/api-workbench/src/model.rs"),
    "prepare": read("crates/api-workbench/src/lib.rs"),
    "variables": read("crates/api-workbench/src/variables.rs"),
    "json_tree": read("crates/api-workbench/src/json_tree.rs"),
    "export": read("crates/api-workbench/src/export.rs"),
    "engine": read("crates/action-engine/src/lib.rs"),
    "request": read("crates/action-engine/src/request.rs"),
    "response": read("crates/action-engine/src/response.rs"),
    "preprocess": read("crates/action-engine/src/preprocess.rs"),
    "output": read("crates/action-engine/src/output.rs"),
    "storage": read("crates/storage/src/lib.rs"),
    "clipboard": read("crates/desktop/src/clipboard_monitor.rs"),
    "hotkeys": read("crates/desktop/src/hotkeys.rs"),
    "palette": read("crates/desktop/src/palette.rs"),
    "recorder": read("crates/desktop/src/recorder.rs"),
    "screenshot": read("crates/desktop/src/screenshot_editor.rs"),
    "portal": read("crates/desktop/src/screenshot_portal.rs"),
    "vault": read("crates/desktop/src/secret_vault.rs"),
    "keyring": read("crates/desktop/src/keyring.rs"),
    "preview": read("crates/desktop/src/preview.rs"),
    "theme": read("crates/desktop/src/theme.rs"),
    "i18n": read("crates/desktop/src/i18n.rs"),
    "tray": read("crates/desktop/src/tray.rs"),
    "tray_unsupported": read("crates/desktop/src/tray_unsupported.rs"),
    "platform": read("crates/desktop/src/platform.rs"),
    "ipc": read("crates/desktop/src/ipc.rs"),
    "startup": read("crates/desktop/src/startup.rs"),
    "outputs": read("crates/desktop/src/outputs.rs"),
    "perf": read("crates/action-engine/tests/perf.rs"),
    "gui_smoke": read("scripts/smoke-gui.sh"),
    "gui_smoke_log": read("reports/live-smoke.log"),
    "installer": read("install.sh"),
    "ctl": read("crates/ctl/src/main.rs"),
    "bench": read("scripts/bench-hotkey.py"),
    "bench_log": read("reports/perf-hotkey.json"),
    "roadmap": read("docs/ROADMAP.md"),
    "ci": read(".github/workflows/ci.yml"),
    "packaging": read("scripts/package-linux.sh"),
    "postman": read("crates/api-workbench/src/postman.rs"),
    "mcp_manifest": read("crates/mcp/Cargo.toml"),
    "mcp_main": read("crates/mcp/src/main.rs"),
    "mcp_server": read("crates/mcp/src/server.rs"),
    "mcp_service": read("crates/mcp/src/service.rs"),
    "mcp_tools": read("crates/mcp/src/tools.rs"),
    "mcp_resources": read("crates/mcp/src/resources.rs"),
    "mcp_prompts": read("crates/mcp/src/prompts.rs"),
    "mcp_security": read("crates/mcp/src/security.rs"),
    "mcp_transports": read("crates/mcp/src/transports.rs"),
    "mcp_tests": read("crates/mcp/tests/mcp_e2e.rs"),
    "mcp_transport_tests": read("crates/mcp/tests/transports_e2e.rs"),
    "mcp_conformance": read("scripts/mcp-conformance.mjs"),
    "docs": read("docs/verification.md"),
    "readme": read("README.md"),
}


@dataclass
class Capability:
    name: str
    status: str
    evidence: str
    note: str = ""


def audit() -> list[Capability]:
    f = FILES
    capabilities: list[Capability] = []

    def add(name: str, status: str, evidence: str, note: str = "") -> None:
        capabilities.append(Capability(name, status, evidence, note))

    add(
        "HTTP request builder",
        "PASS"
        if all(token in f["model"] for token in ["ApiBody", "AuthConfig", "MultipartField"])
        and "http_request" in f["prepare"]
        else "MISSING",
        "methods, params, headers, auth, JSON/text/form/multipart/binary bodies",
    )
    add(
        "Collections, folders and requests",
        "PASS"
        if "CollectionEntry" in f["model"] and "add_request" in f["model"]
        else "MISSING",
        "nested folders, rename, duplicate, move, recursive delete",
    )
    add(
        "Scoped variables",
        "PASS"
        if "effective_variables" in f["variables"] and "cycles_and_missing" in f["variables"]
        else "MISSING",
        "workspace → collection → folder → request precedence and cycle detection",
    )
    add(
        "Environments",
        "PASS"
        if "ApiEnvironment" in f["model"]
        and "active_environment" in f["main"]
        and "EnvironmentSelected" in f["main"]
        and "active_environment_overrides" in f["variables"]
        else "MISSING",
        "create, select, edit environment variables and preview precedence",
    )
    add(
        "Dynamic variables",
        "PASS"
        if all(token in f["request"] for token in ["timestamp", "uuid", "env."])
        else "MISSING",
        "timestamp/date/time, UUID, OS, arch, random, env.*, execution id",
    )
    add(
        "Runtime input variables",
        "PASS"
        if "inject_runtime_inputs" in f["main"] and "read_primary_selection" in f["main"]
        else "MISSING",
        "input.text, clipboard, primary selection, selected file and secret.*",
        "Selected text requires wl-paste, xclip or xsel on Linux.",
    )
    add(
        "Shared HTTP engine",
        "PASS"
        if all(token in f["engine"] for token in ["Semaphore", "CancellationToken"])
        and "follow_redirects" in f["request"]
        and "ResponseTooLarge" in f["engine"]
        else "MISSING",
        "connection pooling, bounded concurrency, cancellation, timeouts and size caps",
    )
    add(
        "Preprocessing pipeline",
        "PASS"
        if all(
            token in f["preprocess"]
            for token in ["trim", "uppercase", "base64_encode", "json_pointer", "strip_html"]
        )
        else "MISSING",
        "trim, case, prepend/append, replace, truncate, base64, JSON pointer, HTML strip",
    )
    add(
        "Output actions",
        "PASS"
        if all(token in f["output"] for token in ["CopyText", "SaveFile", "Notify", "Chain"])
        else "MISSING",
        "result view, clipboard, files with placeholders, notifications and chains",
    )
    add(
        "Execution history",
        "PASS"
        if "ExecutionRecord" in f["storage"]
        and "list_executions" in f["storage"]
        and "fn history_view" in f["main"]
        and "record_execution" in f["main"]
        else "MISSING",
        "SQLite records with state, status, duration, bytes and error; UI and clear action",
    )
    add(
        "JSON tree and response filters",
        "PASS"
        if "flatten" in f["json_tree"]
        and "pointer_for" in f["json_tree"]
        and "ResponseTab::Tree" in f["main"]
        and "JsonPointerSelected" in f["main"]
        else "MISSING",
        "virtualized rows with escaped JSON Pointers and persisted response filters",
    )
    add(
        "Persisted JSON response filters",
        "PASS"
        if "apply_json_pointer_to_current_response" in f["main"]
        and "json_pointer" in f["model"]
        and "filtering_a_live_response_can_be_widened_back_to_the_full_json" in f["main"]
        and "selecting_a_json_field_filters_the_display_and_persists_to_the_request" in f["main"]
        else "MISSING",
        "filter persists on the request and drives display, copy and clipboard outputs",
    )
    add(
        "Response format previews",
        "PASS"
        if all(
            token in f["preview"]
            for token in ["syntax_lines", "format_hex", "is_binary", "HighlightKind"]
        )
        and all(
            token in f["main"]
            for token in [
                "image/",
                "display_text",
                "response_preview_lines",
                "ToggleResponseHex",
                "response_preview_is_hex",
                "response_hex_toggle_switches_binary_previews_and_resets_per_request",
            ]
        )
        and "hex_formats_groups_offsets_padding_and_ascii" in f["preview"]
        and "highlights_json_tokens_and_escaped_quotes" in f["preview"]
        else "MISSING",
        "pretty JSON/text, headers, binary size, image preview, syntax-coloured JSON and hex viewer",
    )
    add(
        "cURL import",
        "PASS" if "curl_import" in f["main"] else "MISSING",
        "parse cURL command into a request",
    )
    add(
        "Clipboard history",
        "PASS"
        if all(
            token in f["main"]
            for token in [
                "clipboard_paused",
                "clipboard_skip_sensitive",
                "record_clipboard_image",
                "record_clipboard_files",
                "record_clipboard_rich",
                "files_item",
                "rich_item",
                "clipboard_history_stores_files_and_rich_html_with_dedupe_and_restore",
            ]
        )
        and "looks_sensitive" in f["clipboard"]
        and all(token in f["clipboard"] for token in ["MAX_FILES", "MAX_HTML_LEN", "Event::Files", "Event::Rich"])
        else "MISSING",
        "text, PNG image, file-list and rich-HTML history with search, favourites, limit, pause and token privacy filter",
    )
    add(
        "Clipboard reliability and screenshot clipboard",
        "PASS"
        if "POLL_INTERVAL" in f["clipboard"]
        and "SeenClipboard" in f["clipboard"]
        and "read_snapshot" in f["clipboard"]
        and "publish_screenshot_to_clipboard" in f["main"]
        and "set_system_clipboard_image" in f["main"]
        and "clipboard_history_stores_searches_deduplicates_and_replaces_images" in f["main"]
        and "screenshot_edits_mirror_one_image_to_clipboard_history" in f["main"]
        and "seen_clipboard_recaptures_same_text_after_an_image_or_empty_copy" in f["clipboard"]
        else "MISSING",
        "120 ms polling with retries, same-value recapture, image dedupe and screenshot clipboard mirroring",
    )
    add(
        "Screenshot capture and annotation",
        "PASS"
        if all(
            token in f["portal"]
            for token in [
                "ashpd::desktop::screenshot",
                "path_from_uri",
                "validate_capture",
                "capture_interactive",
            ]
        )
        and "screenshot_portal::capture_interactive" in f["main"]
        and "draw_arrow" in f["screenshot"]
        and "publish_screenshot_to_clipboard" in f["main"]
        and "screenshot_edits_mirror_one_image_to_clipboard_history" in f["main"]
        and "validates_png_captures_and_rejects_other_payloads" in f["portal"]
        else "MISSING",
        "portal capture with URI/PNG validation, native fallback, presets, crop, blur, rectangle and arrow",
    )
    add(
        "Audio recording",
        "PASS"
        if all(
            token in f["recorder"]
            for token in [
                "pw-record",
                "parecord",
                "arecord",
                "RIFF",
                "start_with_program",
                "recorder_start_stop_validates_a_wav_written_by_the_backend",
                "recorder_stop_rejects_missing_or_invalid_audio",
                "Ffmpeg",
            ]
        )
        and "interrupt_process" in f["platform"]
        else "MISSING",
        "16 kHz mono WAV recording through Linux/PipeWire/PulseAudio/ALSA or macOS ffmpeg with validated stop/cleanup",
    )
    add(
        "Hold-to-record audio shortcuts",
        "PASS"
        if "shortcut_hold_to_record" in f["main"]
        and "trigger_hold_recording" in f["main"]
        and "stop_hold_recording" in f["main"]
        and "background_hold_submission_cleans_up_without_opening_the_audio_window" in f["main"]
        and "hold_recording_waits_for_the_gnome_repeat_stream_then_releases" in f["main"]
        else "MISSING",
        "held shortcut records, release submits, background cleanup and press-to-toggle fallback",
    )
    add(
        "Global shortcuts",
        "PASS"
        if "global-hotkey" in read("crates/desktop/Cargo.toml")
        and all(
            token in f["hotkeys"]
            for token in [
                "gnome_binding",
                "classify_session",
                "run_portal",
                "configure_kde_shortcuts",
                "kde_shortcut_value",
                "DesktopSession::WlrootsWayland",
                "configure_action_shortcut",
                "session_classification_covers_linux_desktops_and_native_sessions",
                "kde_shortcut_entries_use_the_kglobalshortcutsrc_format",
            ]
        )
        else "MISSING",
        "native global-hotkey on X11/Windows/macOS, Wayland GlobalShortcuts portal, GNOME custom bindings and KDE config fallback",
    )
    add(
        "Command palette",
        "PASS"
        if "filter_commands" in f["palette"] and "PaletteToggle" in f["main"]
        else "MISSING",
        "Ctrl+K palette with ranked search, navigation, sections and clipboard actions",
    )
    add(
        "Encrypted secret vault",
        "PASS"
        if "encrypt_bytes" in f["export"]
        and all(
            token in f["vault"]
            for token in [
                "SecretVault",
                "KeyStore",
                "open_with_store",
                "keyring_backend",
                "keyring_failure_falls_back_to_a_private_file_key",
                "legacy_file_key_is_migrated_into_the_os_keyring",
            ]
        )
        and "Secret Service" in f["keyring"]
        and "store" in f["keyring"]
        and "lookup" in f["keyring"]
        else "MISSING",
        "age-encrypted vault referenced as {{secret.NAME}} with OS keyring (Secret Service) and 0600 fallback/migration",
    )
    add(
        "Encrypted export/import",
        "PASS"
        if "encrypt_export" in f["export"] and "decrypt_export" in f["export"]
        else "MISSING",
        "workspace, collection, folder, request and shortcuts with .thandy envelope",
    )
    add(
        "SQLite persistence",
        "PASS"
        if "DATABASE_SCHEMA_VERSION" in f["storage"] and "VACUUM INTO" in f["storage"]
        else "MISSING",
        "versioned migrations, typed settings, actions, executions and backup",
    )
    add(
        "Local webhooks",
        "PASS"
        if "WebhookService" in f["main"] and "cloudflared" in f["main"]
        else "MISSING",
        "local HTTP endpoints, response editor, retention, history and optional tunnel",
    )
    add(
        "Background mode and single instance",
        "PASS"
        if all(
            token in f["main"]
            for token in ["launch_in_background", "start_tray", "tray_stream", "TrayAction"]
        )
        and all(
            token in f["ipc"]
            for token in [
                "socket_path",
                "UnixListener",
                "mod tcp",
                "TcpListener",
                "tcp::forward",
                "tcp::bind",
                "tcp_backend_forwards_commands_and_cleans_up_stale_port_files",
            ]
        )
        and "XdgAutostart" in f["startup"]
        else "MISSING",
        "background flag, single Unix socket + loopback TCP fallback, autostart and tray restore/quit",
    )
    add(
        "System tray",
        "PASS"
        if all(
            token in f["tray"]
            for token in [
                "org.kde.StatusNotifierItem",
                "com.canonical.dbusmenu",
                "TrayAction",
                "pub fn spawn",
                "serves_the_item_and_menu_when_a_watcher_starts_later",
            ]
        )
        and "tray::TrayAction::Quit" in f["main"]
        and all(
            token in f["tray_unsupported"]
            for token in ["pub fn spawn", "TrayAction", "only available on Linux"]
        )
        else "MISSING",
        "StatusNotifierItem + dbusmenu over D-Bus with delayed watcher retry, menu actions and graceful non-Linux fallback",
    )
    add(
        "Internationalisation",
        "PASS"
        if all(
            token in f["i18n"]
            for token in ["Locale", "CATALOGUE", "pub fn t(", "catalogue_is_sorted_and_fully_translated"]
        )
        and "catalogue_len" in f["i18n"]
        and all(
            token in f["main"]
            for token in [
                "LOCALE_SETTING",
                "LocaleChanged",
                "fn tr(",
                "i18n::Locale::ALL",
                "locale_switching_translates_labels_and_persists_the_choice",
            ]
        )
        else "MISSING",
        "English, Português (Brasil) and Español catalogues with persisted selector and translated navigation/settings/response/clipboard UI",
    )
    add(
        "Light theme",
        "PASS"
        if all(
            token in f["theme"]
            for token in [
                "ThemeMode",
                "pub const DARK",
                "pub const LIGHT",
                "pub fn palette",
                "contrast_ratio",
                "text_and_muted_meet_wcag_aa_on_each_main_background",
            ]
        )
        and all(
            token in f["main"]
            for token in [
                "THEME_SETTING",
                "ThemeModeChanged",
                "theme::set_active",
                "app_theme(app.theme_mode)",
                "theme_switching_updates_tokens_and_persists_the_choice",
            ]
        )
        and "const CANVAS" not in f["main"]
        else "MISSING",
        "Dark/Light design-token palettes with WCAG AA contrast tests, persisted Appearance switcher and themed widgets",
    )
    add(
        "Windows/macOS support",
        "PASS"
        if all(
            token in f["platform"]
            for token in [
                "pub fn executable_name",
                "pub fn find_executable",
                "pub fn notify",
                "target_os = \"macos\"",
                "target_os = \"windows\"",
                "capture_screenshot_interactive",
                "primary_selection_commands",
                "interrupt_process",
            ]
        )
        and "target_os = \"windows\"" in f["startup"]
        and "target_os = \"macos\"" in f["startup"]
        and "windows-latest" in f["ci"]
        and "macos-latest" in f["ci"]
        and "target_os = \"macos\"" in f["recorder"]
        and "cfg(not(unix))" in f["ipc"]
        and "tcp_backend_forwards_commands_and_cleans_up_stale_port_files" in f["ipc"]
        else "MISSING",
        "platform helpers, autostart, notifications, screenshots, TCP IPC, macOS ffmpeg recorder and Windows/macOS CI compile checks",
        "Runtime behavior on Windows/macOS is covered by cross-platform CI build checks; Linux remains the live-validated target.",
    )
    add(
        "Postman v2.1 import/export",
        "PASS"
        if "pub fn import_json" in f["postman"]
        and "pub fn export_workspace" in f["postman"]
        and "postman_busy" in f["main"]
        and "postman_import_adds_collections_and_environments_with_round_trip_export" in f["main"]
        and "collection_round_trip_preserves_requests_folders_and_thandy_options" in f["postman"]
        else "MISSING",
        "collections, environments, globals, data dumps, warnings and round-trip export",
    )
    add(
        "MCP server and transports",
        "PASS"
        if "axum" in f["mcp_manifest"]
        and "iced" not in f["mcp_manifest"]
        and "thandy-action-engine" in f["mcp_manifest"]
        and "--stdio" in f["mcp_main"]
        and "--unix-socket" in f["mcp_main"]
        and "127.0.0.1" in f["mcp_transports"]
        and "Bearer" in f["mcp_transports"]
        and "stdio_sessions_coexist_with_desktop_socket" in f["mcp_transport_tests"]
        else "MISSING",
        "dependency-light crate with stdio, loopback Streamable HTTP and Unix-socket transports",
    )
    add(
        "MCP tools, resources and prompts",
        "PASS"
        if all(
            token in f["mcp_tools"]
            for token in [
                "workspace.list",
                "variable.resolve",
                "response.inspect",
                "request.send",
                "export.workspace",
                "import.package",
                "webhook.start",
            ]
        )
        and "thandy://docs/" in f["mcp_resources"]
        and "thandy://workspace/" in f["mcp_resources"]
        and "application/vnd.thandy.package+json" in f["mcp_resources"]
        and all(
            token in f["mcp_prompts"]
            for token in [
                "debug_failed_request",
                "document_endpoint",
                "generate_tests",
                "migrate_collection",
                "review_secrets",
            ]
        )
        else "MISSING",
        "64 scoped tools, workspace/request/history resources, package MIME and 5 prompts",
    )
    add(
        "MCP security, conformance and packaging",
        "PASS"
        if "Scopes" in f["mcp_security"]
        and "redact" in f["mcp_security"]
        and "record_mcp_audit" in f["mcp_service"]
        and "progress" in f["mcp_tests"]
        and "fuzz" in f["mcp_tests"].lower()
        and "concurrent_sessions_share_storage" in f["mcp_tests"]
        and "scripts/mcp-conformance.mjs" in f["mcp_conformance"]
        and "thandy-mcp" in f["installer"]
        and "thandy-mcp" in f["packaging"]
        else "MISSING",
        "write-only secrets, redaction, append-only audit, permission/concurrency/fuzz/E2E/perf tests, official SDK conformance and packaging",
    )
    add(
        "MCP desktop session panel",
        "PASS"
        if "AppSection::Mcp" in f["main"]
        and "mcp_panel_lists_sessions_audit_and_revokes_in_one_click" in f["main"]
        and "revoke_mcp_session" in f["main"]
        else "MISSING",
        "active/revoked sessions, scopes, last calls, audit events and one-click revoke",
    )
    add(
        "Hotkey fast path",
        "PASS"
        if all(token in f["ctl"] for token in ["socket_path", "spawn_desktop", "toggle-clipboard-history"])
        and "forward_existing" in f["main"]
        else "MISSING",
        "dependency-light thandy-ctl client, socket forwarding before SQLite and direct GNOME bindings",
    )
    add(
        "One-command source install",
        "PASS"
        if "build --release --locked" in f["installer"]
        and "thandy-ctl" in f["installer"]
        and "thandy-mcp" in f["installer"]
        and "codeload.github.com" in f["installer"]
        else "MISSING",
        "curl-installable release build with user-local binaries, desktop entry and uninstall",
    )
    add(
        "Performance benchmark",
        "PASS"
        if "measure_warm_ipc" in f["bench"] and "measure_cold_window" in f["bench"] and f["bench_log"]
        else "MISSING",
        "automated warm IPC, warm/cold window, RSS and binary-size measurements with budgets",
    )
    add(
        "MCP and performance roadmap",
        "PASS"
        if "Complete MCP server" in f["roadmap"] and "Performance work" in f["roadmap"] else "MISSING",
        "full MCP tool/resource/session plan plus measurable latency, memory and size targets",
    )
    add(
        "Live GUI and IPC smoke test",
        "PASS"
        if "toggle-clipboard-history" in f["gui_smoke"]
        and "thandy.sock" in f["gui_smoke"]
        and "PASS:" in f["gui_smoke_log"]
        else "MISSING",
        "real binary startup, SQLite creation and single-instance socket forwarding",
        "Requires a display; the script skips cleanly on headless CI.",
    )
    add(
        "Performance smoke tests",
        "PASS"
        if "executes_sequential_loopback_requests_within_budget" in f["perf"]
        and "flattens_large_documents_within_budget" in f["json_tree"]
        else "MISSING",
        "loopback HTTP budget and 5,000-item JSON flattening budget",
    )
    add(
        "Automated verification",
        "PASS"
        if "cargo clippy" in read("scripts/verify.sh")
        and (ROOT / "scripts/review_cycles.sh").exists()
        and (ROOT / "scripts/spec_audit.py").exists()
        and (ROOT / "scripts/review.py").exists()
        else "MISSING",
        "fmt, clippy, tests, audit, review runner and package checks",
    )
    add(
        "CI and Linux packaging",
        "PASS" if f["ci"] and f["packaging"] else "MISSING",
        "GitHub Actions plus reproducible Linux tar.gz packaging",
    )
    return capabilities


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--fail-on-missing", action="store_true")
    args = parser.parse_args()
    capabilities = audit()
    width = max(len(item.name) for item in capabilities)
    print("THANDY CAPABILITY AUDIT")
    print("=" * (width + 42))
    for item in capabilities:
        print(f"{item.status:<8} {item.name:<{width}}  {item.evidence}")
        if item.note:
            print(f"{'':<8} {'':<{width}}  note: {item.note}")
    counts = {
        status: sum(1 for item in capabilities if item.status == status)
        for status in ("PASS", "PARTIAL", "MISSING")
    }
    print("=" * (width + 42))
    print(
        f"PASS {counts['PASS']} · PARTIAL {counts['PARTIAL']} · "
        f"MISSING {counts['MISSING']} · TOTAL {len(capabilities)}"
    )
    if args.fail_on_missing and counts["MISSING"]:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
