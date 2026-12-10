#!/usr/bin/env bash
# Thandy source installer.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/mlamboia/thandy/main/install.sh | bash
#   curl -fsSL .../install.sh | bash -s -- --ref v0.1.0
#
# The installer downloads (or uses) the source, builds the optimized release
# binaries and installs them under ~/.local by default. It never requires root
# unless a system prefix such as /usr/local is selected. User data in the XDG
# data directory is never touched. An already-running instance from the
# selected prefix is restarted in the background after a successful build.
set -euo pipefail

REPO="${THANDY_REPO:-mlamboia/thandy}"
REF="${THANDY_REF:-main}"
SOURCE_DIR="${THANDY_SOURCE:-}"
PREFIX="${PREFIX:-}"
BUILD_DIR="${THANDY_BUILD_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/thandy/install-build}"
TARGET_DIR="${CARGO_TARGET_DIR:-$BUILD_DIR/target}"
INSTALL_DEPS=0
ALLOW_RUSTUP=1
KEEP_BUILD=0
UNINSTALL=0
SKIP_DESKTOP=0
SCRIPT_PATH="${BASH_SOURCE[0]:-}"

say() { printf '\033[1;35m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
Thandy installer

  --ref REF            Git branch, tag or commit to build (default: main)
  --repo OWNER/NAME    GitHub repository (default: mlamboia/thandy)
  --source DIR         Build from a local checkout instead of downloading
  --prefix DIR         Installation prefix (default: ~/.local, or /usr/local as root)
  --install-deps       Install missing Linux build dependencies with the system package manager
  --no-rustup          Fail instead of installing Rust with rustup when cargo is missing
  --skip-desktop       Install only binaries, without the desktop entry and icon
  --keep-build         Keep the temporary downloaded source tree
  --uninstall          Remove the files installed by this script and exit
  -h, --help           Show this help

Examples:
  curl -fsSL https://raw.githubusercontent.com/mlamboia/thandy/main/install.sh | bash
  curl -fsSL .../install.sh | bash -s -- --ref v0.1.0 --prefix /usr/local
  ./install.sh --source . --prefix /tmp/thandy-test
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --ref) REF="${2:?--ref needs a value}"; shift 2 ;;
        --repo) REPO="${2:?--repo needs a value}"; shift 2 ;;
        --source) SOURCE_DIR="${2:?--source needs a value}"; shift 2 ;;
        --prefix) PREFIX="${2:?--prefix needs a value}"; shift 2 ;;
        --install-deps) INSTALL_DEPS=1; shift ;;
        --no-rustup) ALLOW_RUSTUP=0; shift ;;
        --skip-desktop) SKIP_DESKTOP=1; shift ;;
        --keep-build) KEEP_BUILD=1; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown argument: $1 (use --help)" ;;
    esac
done

if [[ -z "$PREFIX" ]]; then
    if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
        PREFIX=/usr/local
    else
        PREFIX="$HOME/.local"
    fi
fi
PREFIX="${PREFIX/#\~/$HOME}"
BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share"
APPS_DIR="$SHARE_DIR/applications"
ICON_DIR="$SHARE_DIR/icons/hicolor/256x256/apps"
DOC_DIR="$SHARE_DIR/doc/thandy"

desktop_quote() {
    local value="$1"
    value="${value//\\/\\\\}"
    value="${value//\"/\\\"}"
    value="${value//%/%%}"
    printf '"%s"' "$value"
}

uninstall() {
    say "Removing Thandy from $PREFIX"
    rm -f "$BIN_DIR/thandy-desktop" "$BIN_DIR/thandy-ctl"
    rm -f "$APPS_DIR/thandy.desktop" "$APPS_DIR/thandy-toggle.desktop" \
        "$APPS_DIR/thandy-history.desktop" "$APPS_DIR/thandy-favorite.desktop"
    find "$APPS_DIR" -maxdepth 1 -name 'thandy-action-*.desktop' -delete 2>/dev/null || true
    rm -f "$ICON_DIR/thandy.png"
    rm -rf "$DOC_DIR"
    rmdir "$ICON_DIR" "$APPS_DIR" 2>/dev/null || true
    say "Binaries and desktop integration removed. Workspace data was left untouched."
    exit 0
}

desktop_executable() {
    local process="$1"
    [[ -O "$process" ]] && readlink -- "$process/exe" 2>/dev/null
}

restart_replaced_desktop() {
    local binary="$1" process pid attempt log_dir log_file
    local replaced="$binary (deleted)"
    local previous=()

    # /proc retains the old executable's path with a "(deleted)" suffix after
    # the atomic rename. A hotkey may already have launched the new binary.
    for process in /proc/[0-9]*; do
        if [[ "$(desktop_executable "$process")" == "$replaced" ]]; then
            previous+=("${process##*/}")
        fi
    done
    [[ ${#previous[@]} -gt 0 ]] || return 0

    log_dir="${XDG_STATE_HOME:-$HOME/.local/state}/thandy"
    log_file="$log_dir/install-restart.log"
    mkdir -p "$log_dir"
    : >>"$log_file"

    say "Stopping the previous Thandy version"
    for pid in "${previous[@]}"; do
        if [[ "$(desktop_executable "/proc/$pid")" == "$replaced" ]]; then
            kill -TERM "$pid" 2>/dev/null || true
        fi
    done
    for pid in "${previous[@]}"; do
        for ((attempt = 0; attempt < 50; attempt++)); do
            [[ "$(desktop_executable "/proc/$pid")" == "$replaced" ]] || break
            sleep 0.1
        done
        [[ "$(desktop_executable "/proc/$pid")" != "$replaced" ]] ||
            die "updated the binaries, but Thandy (PID $pid) did not stop"
    done

    say "Starting the updated Thandy in the background"
    nohup "$binary" --background </dev/null >>"$log_file" 2>&1 9<&- &
    sleep 1
    # If a hotkey won the single-instance race, the updated binary may be
    # running under a different PID from the one launched above.
    for process in /proc/[0-9]*; do
        if [[ "$(desktop_executable "$process")" == "$binary" ]]; then
            return 0
        fi
    done
    die "updated the binaries, but Thandy did not stay running; see $log_file"
}

if [[ "$UNINSTALL" -eq 1 ]]; then
    uninstall
fi

if [[ ! -w "$PREFIX" && ! -w "$(dirname "$PREFIX")" ]]; then
    die "prefix $PREFIX is not writable; use a user prefix such as ~/.local or run with appropriate permissions"
fi

if ! printf '%s\n' "$PREFIX" | grep -q '^/'; then
    die "prefix must be an absolute path: $PREFIX"
fi

if [[ -n "$SOURCE_DIR" && ! -f "$SOURCE_DIR/Cargo.toml" ]]; then
    die "no Cargo.toml in $SOURCE_DIR"
fi

download() {
    local url="$1" output="$2"
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fsSL "$url" -o "$output"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$output" "$url"
    else
        die "curl or wget is required to download the source"
    fi
}

install_rust() {
    [[ "$ALLOW_RUSTUP" -eq 1 ]] || die "cargo is missing; install Rust 1.92+ or rerun without --no-rustup"
    command -v curl >/dev/null 2>&1 || die "curl is required to install Rust"
    say "Rust was not found; installing a minimal stable toolchain with rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
        sh -s -- -y --profile minimal --default-toolchain stable
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
}

install_system_deps() {
    [[ "$INSTALL_DEPS" -eq 1 ]] || return 0
    [[ "${EUID:-$(id -u)}" -eq 0 ]] || command -v sudo >/dev/null 2>&1 ||
        die "sudo is required for --install-deps"
    local sudo=()
    [[ "${EUID:-$(id -u)}" -eq 0 ]] || sudo=(sudo)
    if command -v apt-get >/dev/null 2>&1; then
        "${sudo[@]}" apt-get update
        "${sudo[@]}" apt-get install -y build-essential pkg-config \
            libxkbcommon-dev libwayland-dev libx11-dev libxi-dev \
            libxcursor-dev libxrandr-dev libxinerama-dev
    elif command -v dnf >/dev/null 2>&1; then
        "${sudo[@]}" dnf install -y gcc gcc-c++ make pkgconf-pkg-config \
            libxkbcommon-devel wayland-devel libX11-devel libXi-devel \
            libXcursor-devel libXrandr-devel libXinerama-devel
    elif command -v pacman >/dev/null 2>&1; then
        "${sudo[@]}" pacman -S --needed --noconfirm base-devel pkgconf \
            libxkbcommon wayland libx11 libxi libxcursor libxrandr libxinerama
    else
        die "unsupported package manager; install the X11/Wayland development packages manually"
    fi
}

check_build_dependencies() {
    local missing=()
    command -v cc >/dev/null 2>&1 || missing+=("cc")
    if command -v pkg-config >/dev/null 2>&1; then
        for package in xkbcommon wayland-client x11 xcursor xrandr xinerama xi; do
            pkg-config --exists "$package" 2>/dev/null || missing+=("$package")
        done
    elif [[ "$INSTALL_DEPS" -eq 1 ]]; then
        install_system_deps
    fi
    if [[ ${#missing[@]} -gt 0 ]]; then
        install_system_deps
        missing=()
        command -v cc >/dev/null 2>&1 || missing+=("cc")
        if command -v pkg-config >/dev/null 2>&1; then
            for package in xkbcommon wayland-client x11 xcursor xrandr xinerama xi; do
                pkg-config --exists "$package" 2>/dev/null || missing+=("$package")
            done
        fi
    fi
    if [[ ${#missing[@]} -gt 0 ]]; then
        cat >&2 <<EOF
Missing build dependencies: ${missing[*]}

Install them with your package manager, or rerun with --install-deps.
  Debian/Ubuntu: sudo apt install build-essential pkg-config libxkbcommon-dev \\
      libwayland-dev libx11-dev libxi-dev libxcursor-dev libxrandr-dev libxinerama-dev
  Fedora:        sudo dnf install gcc gcc-c++ make pkgconf-pkg-config libxkbcommon-devel \\
      wayland-devel libX11-devel libXi-devel libXcursor-devel libXrandr-devel libXinerama-devel
  Arch:          sudo pacman -S --needed base-devel pkgconf libxkbcommon wayland \\
      libx11 libxi libxcursor libxrandr libxinerama
EOF
        exit 1
    fi
    if ! command -v pkg-config >/dev/null 2>&1; then
        warn "pkg-config was not found; continuing because some wayland/X11 crates link dynamically"
    fi
}

if ! command -v cargo >/dev/null 2>&1; then
    if [[ -f "$HOME/.cargo/env" ]]; then
        # shellcheck disable=SC1091
        source "$HOME/.cargo/env"
    fi
fi
command -v cargo >/dev/null 2>&1 || install_rust

check_build_dependencies

TEMP_SOURCE=""
STAGED_BIN=""
cleanup() {
    if [[ -n "$STAGED_BIN" ]]; then
        rm -rf -- "$STAGED_BIN"
    fi
    if [[ -n "$TEMP_SOURCE" && "$KEEP_BUILD" -eq 0 ]]; then
        rm -rf "$TEMP_SOURCE"
    fi
}
trap cleanup EXIT

if [[ -z "$SOURCE_DIR" ]]; then
    if [[ -n "$SCRIPT_PATH" && -f "$SCRIPT_PATH" ]]; then
        candidate="$(cd "$(dirname "$SCRIPT_PATH")" && pwd)"
        if [[ -f "$candidate/Cargo.toml" ]] &&
            grep -q '^name = "thandy-desktop"' "$candidate/crates/desktop/Cargo.toml" 2>/dev/null; then
            SOURCE_DIR="$candidate"
        fi
    fi
fi

if [[ -n "$SOURCE_DIR" ]]; then
    SOURCE_DIR="$(cd "$SOURCE_DIR" && pwd)"
    [[ -f "$SOURCE_DIR/Cargo.toml" ]] || die "no Cargo.toml in $SOURCE_DIR"
    say "Building from local source: $SOURCE_DIR"
else
    TEMP_SOURCE="$(mktemp -d "${TMPDIR:-/tmp}/thandy-install.XXXXXX")"
    archive="$TEMP_SOURCE/source.tar.gz"
    say "Downloading $REPO at $REF"
    downloaded=0
    for url in \
        "https://codeload.github.com/$REPO/tar.gz/refs/heads/$REF" \
        "https://codeload.github.com/$REPO/tar.gz/refs/tags/$REF" \
        "https://codeload.github.com/$REPO/tar.gz/$REF"; do
        if download "$url" "$archive" 2>/dev/null && tar -tzf "$archive" >/dev/null 2>&1; then
            downloaded=1
            break
        fi
    done
    [[ "$downloaded" -eq 1 ]] || die "could not download $REPO at ref $REF"
    tar -xzf "$archive" -C "$TEMP_SOURCE"
    SOURCE_DIR="$(find "$TEMP_SOURCE" -mindepth 1 -maxdepth 1 -type d | head -n1)"
    [[ -n "$SOURCE_DIR" ]] || die "downloaded archive did not contain a source directory"
    say "Source ready at $SOURCE_DIR"
fi

REQUIRED_RUST="$(sed -n 's/^rust-version = "\(.*\)"/\1/p' "$SOURCE_DIR/Cargo.toml" | head -n1)"
CARGO_TOOLCHAIN=()
if [[ -n "$REQUIRED_RUST" ]]; then
    CURRENT_RUST="$(rustc --version | awk '{print $2}')"
    if [[ "$(printf '%s\n%s\n' "$REQUIRED_RUST" "$CURRENT_RUST" | sort -V | head -n1)" != "$REQUIRED_RUST" ]]; then
        if command -v rustup >/dev/null 2>&1; then
            say "Installing Rust $REQUIRED_RUST (current: $CURRENT_RUST)"
            rustup toolchain install "$REQUIRED_RUST" --profile minimal
            CARGO_TOOLCHAIN=("+$REQUIRED_RUST")
        else
            die "Rust $REQUIRED_RUST or newer is required (found $CURRENT_RUST)"
        fi
    fi
fi

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$SOURCE_DIR/Cargo.toml" | head -n1)"
say "Building Thandy $VERSION in release mode"
mkdir -p "$TARGET_DIR"
(
    cd "$SOURCE_DIR"
    CARGO_TARGET_DIR="$TARGET_DIR" CARGO_TERM_COLOR=always \
        cargo "${CARGO_TOOLCHAIN[@]}" build --release --locked -p thandy-desktop -p thandy-ctl
)

DESKTOP_BIN="$TARGET_DIR/release/thandy-desktop"
CTL_BIN="$TARGET_DIR/release/thandy-ctl"
[[ -x "$DESKTOP_BIN" ]] || die "release build did not produce $DESKTOP_BIN"
[[ -x "$CTL_BIN" ]] || die "release build did not produce $CTL_BIN"

say "Installing to $PREFIX"
install -d "$BIN_DIR"
# Serialize installs to this prefix without holding up an already-running app
# while Cargo is building. Stage on the same filesystem for atomic replacement.
exec 9<"$BIN_DIR"
flock -x 9
STAGED_BIN="$(mktemp -d "$BIN_DIR/.thandy-install.XXXXXX")"
install -m755 "$DESKTOP_BIN" "$STAGED_BIN/thandy-desktop"
install -m755 "$CTL_BIN" "$STAGED_BIN/thandy-ctl"

if [[ "$SKIP_DESKTOP" -eq 0 ]]; then
    install -d "$APPS_DIR" "$ICON_DIR" "$DOC_DIR"
    if [[ -f "$SOURCE_DIR/assets/icons/thandy-icon-256.png" ]]; then
        install -m644 "$SOURCE_DIR/assets/icons/thandy-icon-256.png" "$ICON_DIR/thandy.png"
    else
        warn "icon asset not found; the desktop entry will use the application icon name"
    fi
    if [[ -f "$SOURCE_DIR/LICENSE" ]]; then
        install -m644 "$SOURCE_DIR/LICENSE" "$DOC_DIR/LICENSE"
    fi
    if [[ -f "$SOURCE_DIR/README.md" ]]; then
        install -m644 "$SOURCE_DIR/README.md" "$DOC_DIR/README.md"
    fi

    exec_quoted="$(desktop_quote "$BIN_DIR/thandy-ctl")"
    icon_value="$ICON_DIR/thandy.png"
    cat >"$APPS_DIR/thandy.desktop" <<EOF
[Desktop Entry]
Version=1.0
Type=Application
Name=Thandy
Comment=Local API workbench, shortcuts and clipboard history
Exec=$exec_quoted show-main-window
TryExec=$BIN_DIR/thandy-ctl
Icon=$icon_value
Terminal=false
StartupNotify=true
StartupWMClass=thandy
Categories=Development;Utility;
Keywords=api;http;rest;clipboard;webhook;
EOF
    chmod 644 "$APPS_DIR/thandy.desktop"

    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$APPS_DIR" >/dev/null 2>&1 || true
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -f -t "$SHARE_DIR/icons/hicolor" >/dev/null 2>&1 || true
    fi
fi

mv -fT -- "$STAGED_BIN/thandy-ctl" "$BIN_DIR/thandy-ctl"
mv -fT -- "$STAGED_BIN/thandy-desktop" "$BIN_DIR/thandy-desktop"
restart_replaced_desktop "$(cd "$BIN_DIR" && pwd -P)/thandy-desktop"

printf '\n'
say "Thandy $VERSION installed successfully"
printf '  GUI:      %s\n' "$BIN_DIR/thandy-desktop"
printf '  Hotkeys:  %s\n' "$BIN_DIR/thandy-ctl"
printf '  Prefix:   %s\n' "$PREFIX"
case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *)
        printf '\n  %s is not in PATH. Add it with:\n' "$BIN_DIR"
        printf '    export PATH="%s:$PATH"\n' "$BIN_DIR"
        ;;
esac
printf '\n  Start in background:  %s --background\n' "$BIN_DIR/thandy-desktop"
printf '  Show the window:      %s show-main-window\n' "$BIN_DIR/thandy-ctl"
if [[ -n "${SCRIPT_PATH:-}" && -f "${SCRIPT_PATH:-}" ]]; then
    printf '  Uninstall:            %s --uninstall --prefix %s\n' "$SCRIPT_PATH" "$PREFIX"
else
    printf '  Uninstall:            curl -fsSL https://raw.githubusercontent.com/%s/main/install.sh | bash -s -- --uninstall --prefix %s\n' "$REPO" "$PREFIX"
fi
