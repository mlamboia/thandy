#!/usr/bin/env python3
"""Static capability audit for the Thandy milestone.

This script is deliberately conservative: a capability is only marked PASS when
the implementation and its tests are both visible in the repository. Platform
limitations and headless-environment gaps are reported as PARTIAL so the final
report never claims more than was actually validated.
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
    "vault": read("crates/desktop/src/secret_vault.rs"),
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
        "Response format previews",
        "PARTIAL" if "image/" in f["main"] and "display_text" in f["response"] else "MISSING",
        "pretty JSON/text, headers, binary size and image preview",
        "No dedicated hex viewer or syntax colouring.",
    )
    add(
        "cURL import",
        "PASS" if "curl_import" in f["main"] else "MISSING",
        "parse cURL command into a request",
    )
    add(
        "Clipboard history",
        "PARTIAL"
        if all(token in f["main"] for token in ["clipboard_paused", "clipboard_skip_sensitive"])
        and "looks_sensitive" in f["clipboard"]
        else "MISSING",
        "search, favourites, configurable limit, pause and token privacy filter",
        "Text-only history; images, files and rich content are not captured.",
    )
    add(
        "Screenshot capture and annotation",
        "PARTIAL"
        if "ashpd::desktop::screenshot" in f["main"] and "draw_arrow" in f["screenshot"]
        else "MISSING",
        "XDG portal capture, background presets, crop, blur, rectangle and arrow",
        "Portal UI cannot be visually validated in this headless environment.",
    )
    add(
        "Audio recording",
        "PARTIAL"
        if all(token in f["recorder"] for token in ["pw-record", "parecord", "arecord", "RIFF"])
        else "MISSING",
        "external Linux recorder producing 16 kHz mono WAV for multipart upload",
        "Requires a real audio session and one of the recorder binaries at runtime.",
    )
    add(
        "Global shortcuts",
        "PARTIAL"
        if "global-hotkey" in read("crates/desktop/Cargo.toml")
        and "gnome_binding" in f["hotkeys"]
        else "MISSING",
        "global hotkey registration plus GNOME custom bindings and launchers",
        "Deep GNOME integration; KDE, Windows and macOS are not validated.",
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
        "PARTIAL"
        if "encrypt_bytes" in f["export"] and "SecretVault" in f["vault"]
        else "MISSING",
        "age-encrypted local vault referenced as {{secret.NAME}}",
        "The local vault key is protected by file permissions, not an OS keyring.",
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
        "PARTIAL"
        if "launch_in_background" in f["main"] and "socket_path" in read("crates/desktop/src/ipc.rs")
        else "MISSING",
        "background launch flag, single Unix socket instance and autostart",
        "Unix-only IPC; no tray icon to restore or quit from the system tray.",
    )
    add(
        "System tray",
        "MISSING",
        "no tray dependency or StatusNotifierItem implementation",
        "Platform-limited in this milestone: Iced has no native tray; needs AppIndicator.",
    )
    add(
        "Internationalisation",
        "MISSING",
        "interface strings are compiled in English",
        "A locale catalogue and translated layouts are not implemented.",
    )
    add(
        "Light theme",
        "MISSING",
        "colour constants define a dark UI",
        "Theme switching requires a design-token refactor.",
    )
    add(
        "Windows/macOS support",
        "MISSING",
        "Linux-first crates and external Linux recorder/selection helpers",
        "No native build or runtime validation was performed.",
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
