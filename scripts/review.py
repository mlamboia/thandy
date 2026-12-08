#!/usr/bin/env python3
"""Static reviewer used by the repeated review-cycle runner.

The reviewer is intentionally independent from the capability audit: it looks
for code-smells and claims that would make a green test run misleading. It
never edits files and never talks to the network.
"""

from __future__ import annotations

import argparse
import re
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "crates"

# These are the only gaps accepted for the Linux-first milestone. Anything else
# appearing as MISSING in the audit must fail the reviewer.
EXPECTED_MISSING = {
    "System tray",
    "Internationalisation",
    "Light theme",
    "Windows/macOS support",
}


@dataclass
class Finding:
    severity: str
    area: str
    message: str


def source_files() -> list[Path]:
    return sorted(
        path
        for path in CRATES.rglob("*.rs")
        if "target" not in path.parts and "vendor" not in path.parts
    )


def read_all(paths: list[Path]) -> str:
    return "\n".join(path.read_text(encoding="utf-8", errors="replace") for path in paths)


def audit_statuses() -> dict[str, str]:
    import importlib.util
    import sys

    spec = importlib.util.spec_from_file_location(
        "thandy_spec_audit", ROOT / "scripts" / "spec_audit.py"
    )
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return {item.name: item.status for item in module.audit()}


def review() -> list[Finding]:
    findings: list[Finding] = []
    files = source_files()
    text = read_all(files)

    markers = re.findall(r"\b(TODO|FIXME|XXX|HACK)\b", text)
    if markers:
        findings.append(
            Finding("high", "source", f"unfinished markers found: {sorted(set(markers))}")
        )

    for pattern, label in [
        (r"\bunimplemented!\s*\(", "unimplemented!()"),
        (r"\btodo!\s*\(", "todo!()"),
        (r"\bdbg!\s*\(", "dbg!()"),
    ]:
        count = len(re.findall(pattern, text))
        if count:
            findings.append(Finding("high", "source", f"{label} found {count} time(s)"))

    test_count = len(re.findall(r"#\[(?:tokio::)?test\]", text))
    if test_count < 45:
        findings.append(
            Finding("high", "tests", f"only {test_count} Rust tests found (expected at least 45)")
        )

    unsafe_count = len(re.findall(r"\bunsafe\b", text))
    if unsafe_count > 2:
        findings.append(
            Finding(
                "medium",
                "safety",
                f"{unsafe_count} unsafe occurrences; review that they are test-only",
            )
        )

    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    if "Windows and macOS need native build and runtime validation" not in readme:
        findings.append(
            Finding("high", "claims", "README lost the explicit Windows/macOS limitation")
        )

    verification = (ROOT / "docs" / "verification.md").read_text(encoding="utf-8")
    if not any(
        heading in verification
        for heading in ("Headless limitations", "Remaining runtime limitations")
    ):
        findings.append(
            Finding("high", "claims", "verification docs lost the runtime-limitations section")
        )

    statuses = audit_statuses()
    missing = {name for name, status in statuses.items() if status == "MISSING"}
    unexpected = missing - EXPECTED_MISSING
    if unexpected:
        findings.append(
            Finding(
                "high",
                "audit",
                "unexpected MISSING capabilities: " + ", ".join(sorted(unexpected)),
            )
        )
    if not missing:
        findings.append(
            Finding("high", "audit", "audit reports no missing capabilities; verify the audit")
        )

    audit_partial = sorted(name for name, status in statuses.items() if status == "PARTIAL")
    if len(audit_partial) < 6:
        findings.append(
            Finding(
                "medium",
                "audit",
                "expected at least six platform/runtime PARTIAL capabilities",
            )
        )

    if not (ROOT / "reports").is_dir():
        findings.append(Finding("medium", "reports", "reports directory is missing"))

    return findings


def write_cycle_report(cycle: int, cycles: int, findings: list[Finding]) -> None:
    reports = ROOT / "reports"
    reports.mkdir(exist_ok=True)
    path = reports / "review-cycles.md"
    if cycle == 1 or not path.exists():
        path.write_text(
            "# Reviewer cycles\n\n"
            "| Cycle | High | Medium | Result | Notes |\n"
            "| ---: | ---: | ---: | :---: | --- |\n",
            encoding="utf-8",
        )
    high = sum(1 for finding in findings if finding.severity == "high")
    medium = sum(1 for finding in findings if finding.severity == "medium")
    notes = "; ".join(f"{finding.area}: {finding.message}" for finding in findings[:4])
    if len(findings) > 4:
        notes += f"; +{len(findings) - 4} more"
    notes = notes.replace("|", "\\|") or "all reviewer checks passed"
    result = "PASS" if high == 0 else "FAIL"
    with path.open("a", encoding="utf-8") as stream:
        stream.write(f"| {cycle}/{cycles} | {high} | {medium} | {result} | {notes} |\n")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--cycle", type=int, default=1)
    parser.add_argument("--cycles", type=int, default=1)
    parser.add_argument("--no-write", action="store_true")
    args = parser.parse_args()

    findings = review()
    if not args.no_write:
        write_cycle_report(args.cycle, args.cycles, findings)

    print(f"REVIEWER CYCLE {args.cycle}/{args.cycles}")
    if not findings:
        print("PASS · no findings")
        return 0

    high = 0
    for finding in findings:
        print(f"{finding.severity.upper():<6} {finding.area:<10} {finding.message}")
        if finding.severity == "high":
            high += 1
    return 1 if high else 0


if __name__ == "__main__":
    raise SystemExit(main())
