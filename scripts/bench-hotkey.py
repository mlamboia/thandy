#!/usr/bin/env python3
"""Measures Thandy hotkey and startup latency on a live Linux display.

The benchmark forces the X11 backend so window visibility can be checked with
xdotool. It never talks to the network, uses an isolated HOME/XDG directory and
removes it afterwards. On a machine without X11 window tooling it records the
IPC and memory metrics and skips window metrics.

Usage:
    cargo build --release -p thandy-desktop -p thandy-ctl
    python3 scripts/bench-hotkey.py --check
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def percentile(values: list[float], fraction: float) -> float:
    ordered = sorted(values)
    if not ordered:
        return 0.0
    index = min(len(ordered) - 1, max(0, round((len(ordered) - 1) * fraction)))
    return ordered[index]


def summary(values: list[float]) -> dict[str, float]:
    return {
        "count": len(values),
        "min_ms": round(min(values), 2),
        "p50_ms": round(statistics.median(values), 2),
        "p95_ms": round(percentile(values, 0.95), 2),
        "max_ms": round(max(values), 2),
    }


def isolated_env(root: Path) -> dict[str, str]:
    env = os.environ.copy()
    env.update(
        {
            "HOME": str(root / "home"),
            "XDG_DATA_HOME": str(root / "home/.local/share"),
            "XDG_CONFIG_HOME": str(root / "home/.config"),
            "XDG_CACHE_HOME": str(root / "home/.cache"),
            "WINIT_UNIX_BACKEND": "x11",
        }
    )
    env.pop("WAYLAND_DISPLAY", None)
    for key in ("XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"):
        Path(env[key]).mkdir(parents=True, exist_ok=True)
    return env


def socket_path(env: dict[str, str]) -> Path:
    return Path(env["XDG_DATA_HOME"]) / "thandy/thandy.sock"


def start_app(binary: Path, env: dict[str, str]) -> subprocess.Popen[bytes]:
    log = Path(env["HOME"]) / "app.log"
    log.parent.mkdir(parents=True, exist_ok=True)
    with log.open("wb") as stream:
        return subprocess.Popen(
            [str(binary), "--background"],
            env=env,
            stdout=stream,
            stderr=subprocess.STDOUT,
        )


def wait_for(path: Path, process: subprocess.Popen[bytes], timeout: float = 10.0) -> bool:
    deadline = time.perf_counter() + timeout
    while time.perf_counter() < deadline:
        if path.exists():
            return True
        if process.poll() is not None:
            return False
        time.sleep(0.005)
    return False


def stop(process: subprocess.Popen[bytes]) -> None:
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def run_ctl(ctl: Path, command: str, env: dict[str, str]) -> float:
    started = time.perf_counter()
    result = subprocess.run(
        [str(ctl), command],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=10,
    )
    elapsed = (time.perf_counter() - started) * 1000
    if result.returncode != 0:
        raise RuntimeError(f"thandy-ctl {command} exited with {result.returncode}")
    return elapsed


def window_present() -> bool:
    result = subprocess.run(
        ["xdotool", "search", "--class", "thandy-history"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return result.returncode == 0


def wait_for_window(timeout: float = 10.0) -> bool:
    deadline = time.perf_counter() + timeout
    while time.perf_counter() < deadline:
        if window_present():
            return True
        time.sleep(0.002)
    return False


def rss_kb(pid: int) -> int | None:
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except OSError:
        pass
    return None


def measure_warm_ipc(binary: Path, ctl: Path, runs: int) -> dict[str, float]:
    root = Path(tempfile.mkdtemp(prefix="thandy-bench-ipc-"))
    try:
        env = isolated_env(root)
        process = start_app(binary, env)
        try:
            if not wait_for(socket_path(env), process):
                raise RuntimeError("application did not create its socket")
            time.sleep(0.4)
            samples = [run_ctl(ctl, "show-main-window", env) for _ in range(runs)]
        finally:
            stop(process)
        return summary(samples)
    finally:
        shutil.rmtree(root, ignore_errors=True)


def measure_warm_window(binary: Path, ctl: Path, runs: int) -> dict[str, float] | None:
    if not shutil.which("xdotool") or not os.environ.get("DISPLAY"):
        return None
    root = Path(tempfile.mkdtemp(prefix="thandy-bench-window-"))
    try:
        env = isolated_env(root)
        process = start_app(binary, env)
        try:
            if not wait_for(socket_path(env), process):
                raise RuntimeError("application did not create its socket")
            time.sleep(0.4)
            samples: list[float] = []
            for _ in range(runs):
                if window_present():
                    run_ctl(ctl, "toggle-clipboard-history", env)
                    deadline = time.perf_counter() + 5
                    while window_present() and time.perf_counter() < deadline:
                        time.sleep(0.002)
                    time.sleep(0.05)
                started = time.perf_counter()
                run_ctl(ctl, "toggle-clipboard-history", env)
                if not wait_for_window():
                    raise RuntimeError("clipboard window did not appear")
                samples.append((time.perf_counter() - started) * 1000)
                time.sleep(0.05)
        finally:
            stop(process)
        return summary(samples)
    finally:
        shutil.rmtree(root, ignore_errors=True)


def pids_with_environment(key: str, value: str) -> list[int]:
    """Finds processes that received a specific environment entry.

    The hotkey client spawns the GUI as a detached child, so the benchmark
    cannot keep its Popen handle. Reading /proc/<pid>/environ is race-safe and
    avoids killing unrelated Thandy instances.
    """
    marker = f"{key}={value}".encode()
    pids: list[int] = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            environment = (entry / "environ").read_bytes().split(b"\0")
        except OSError:
            continue
        if marker in environment:
            pids.append(int(entry.name))
    return pids


def stop_all(pids: list[int]) -> None:
    import signal

    for pid in pids:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    deadline = time.perf_counter() + 5
    while time.perf_counter() < deadline and any(Path(f"/proc/{pid}").exists() for pid in pids):
        time.sleep(0.01)


def measure_cold_window(binary: Path, ctl: Path, runs: int) -> dict[str, float] | None:
    if not shutil.which("xdotool") or not os.environ.get("DISPLAY"):
        return None
    samples: list[float] = []
    for _ in range(runs):
        root = Path(tempfile.mkdtemp(prefix="thandy-bench-cold-"))
        try:
            env = isolated_env(root)
            started = time.perf_counter()
            run_ctl(ctl, "toggle-clipboard-history", env)
            if not wait_for_window():
                raise RuntimeError("cold clipboard window did not appear")
            samples.append((time.perf_counter() - started) * 1000)
            # The client detaches the GUI process, so locate it by the isolated
            # XDG_DATA_HOME it inherited and stop only that instance.
            stop_all(pids_with_environment("XDG_DATA_HOME", env["XDG_DATA_HOME"]))
        finally:
            shutil.rmtree(root, ignore_errors=True)
    return summary(samples)


def measure_memory(binary: Path, ctl: Path) -> dict[str, int | None]:
    root = Path(tempfile.mkdtemp(prefix="thandy-bench-rss-"))
    try:
        env = isolated_env(root)
        process = start_app(binary, env)
        try:
            if not wait_for(socket_path(env), process):
                raise RuntimeError("application did not create its socket")
            time.sleep(0.5)
            background = rss_kb(process.pid)
            run_ctl(ctl, "toggle-clipboard-history", env)
            if shutil.which("xdotool") and os.environ.get("DISPLAY"):
                wait_for_window()
            time.sleep(0.3)
            clipboard = rss_kb(process.pid)
        finally:
            stop(process)
        return {"background_kb": background, "clipboard_kb": clipboard}
    finally:
        shutil.rmtree(root, ignore_errors=True)


def file_size(path: Path) -> int:
    return path.stat().st_size if path.exists() else 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
        / "release/thandy-desktop",
    )
    parser.add_argument("--ctl", type=Path, default=None)
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument("--json", type=Path, default=ROOT / "reports/perf-hotkey.json")
    parser.add_argument("--check", action="store_true", help="fail when budgets are exceeded")
    args = parser.parse_args()

    binary = args.binary.resolve()
    ctl = (args.ctl or binary.with_name("thandy-ctl")).resolve()
    if not binary.is_file() or not ctl.is_file():
        print(f"SKIP: build both release binaries first ({binary}, {ctl})")
        return 0

    results: dict[str, object] = {
        "binary_bytes": file_size(binary),
        "ctl_bytes": file_size(ctl),
        "warm_ipc": measure_warm_ipc(binary, ctl, args.runs),
        "warm_window": measure_warm_window(binary, ctl, args.runs),
        "cold_window": measure_cold_window(binary, ctl, min(args.runs, 5)),
        "memory": measure_memory(binary, ctl),
    }

    args.json.parent.mkdir(parents=True, exist_ok=True)
    args.json.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")

    print(json.dumps(results, indent=2))

    if args.check:
        failures: list[str] = []
        warm_ipc = results["warm_ipc"]
        assert isinstance(warm_ipc, dict)
        if warm_ipc["p95_ms"] > 100:
            failures.append(f"warm IPC p95 {warm_ipc['p95_ms']} ms > 100 ms")
        warm_window = results["warm_window"]
        if isinstance(warm_window, dict) and warm_window["p95_ms"] > 500:
            failures.append(f"warm window p95 {warm_window['p95_ms']} ms > 500 ms")
        cold_window = results["cold_window"]
        if isinstance(cold_window, dict) and cold_window["p95_ms"] > 2000:
            failures.append(f"cold window p95 {cold_window['p95_ms']} ms > 2000 ms")
        memory = results["memory"]
        assert isinstance(memory, dict)
        if (memory["background_kb"] or 0) > 150 * 1024:
            failures.append(f"background RSS {memory['background_kb']} kB > 150 MB")
        if failures:
            for failure in failures:
                print(f"FAIL: {failure}", file=sys.stderr)
            return 1
        print("PASS: performance budgets met")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
