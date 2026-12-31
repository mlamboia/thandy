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
BUILD_STATE="$BUILD_DIR/state"
BUILD_STAMP="$BUILD_STATE/build.env"
ARTIFACT_DIR="$BUILD_DIR/artifacts"
STABLE_SOURCE="$BUILD_DIR/source"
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

hash_stdin() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 | awk '{print $1}'
    else
        cksum | awk '{print $1 "-" $2}'
    fi
}

hash_file() {
    hash_stdin <"$1"
}

stamp_get() {
    local file="$1" key="$2"
    [[ -f "$file" ]] || return 0
    sed -n "s/^${key}=//p" "$file" | head -n1
}

install_state_file() {
    printf '%s/installed-%s.state\n' "$BUILD_STATE" \
        "$(printf '%s' "$PREFIX" | hash_stdin)"
}

source_tree_digest() {
    local root="$1" file
    (
        cd "$root" || exit 1
        while IFS= read -r -d '' file; do
            printf '%s\0' "$file"
            hash_file "$file"
            printf '\0'
        done < <(
            find . -type f \
                ! -path './.git/*' \
                ! -path './target/*' \
                ! -path './dist/*' \
                ! -path './scripts/__pycache__/*' \
                ! -name '*.pyc' \
                -print0 | LC_ALL=C sort -z
        )
    ) | hash_stdin
}

sync_source_tree() {
    local from="$1" to="$2" rel
    mkdir -p "$to"
    while IFS= read -r -d '' rel; do
        rel="${rel#./}"
        if [[ ! -f "$to/$rel" ]] || ! cmp -s "$from/$rel" "$to/$rel"; then
            mkdir -p "$to/$(dirname "$rel")"
            cp -p "$from/$rel" "$to/$rel"
        fi
    done < <(cd "$from" && find . -type f ! -path './.git/*' ! -path './target/*' -print0)
    while IFS= read -r -d '' rel; do
        rel="${rel#./}"
        if [[ ! -f "$from/$rel" ]]; then
            rm -f "$to/$rel"
        fi
    done < <(cd "$to" && find . -type f -print0)
    find "$to" -mindepth 1 -depth -type d -empty -delete 2>/dev/null || true
}

installed_is_current() {
    local expected_commit="${1:-}" expected_digest="${2:-}"
    local state entry name key path expected actual
    state="$(install_state_file)"
    [[ -f "$state" ]] || return 1
    if [[ -z "$expected_commit$expected_digest" ]]; then
        return 1
    fi
    if [[ -n "$expected_commit" ]]; then
        [[ "$(stamp_get "$state" commit)" == "$expected_commit" ]] || return 1
    fi
    if [[ -n "$expected_digest" ]]; then
        [[ "$(stamp_get "$state" source_digest)" == "$expected_digest" ]] || return 1
    fi
    for entry in "thandy-desktop:desktop_sha256" "thandy-ctl:ctl_sha256" "thandy-mcp:mcp_sha256"; do
        name="${entry%%:*}"
        key="${entry##*:}"
        path="$BIN_DIR/$name"
        [[ -x "$path" ]] || return 1
        expected="$(stamp_get "$state" "$key")"
        [[ -n "$expected" ]] || return 1
        actual="$(hash_file "$path")"
        [[ "$actual" == "$expected" ]] || return 1
    done
    if [[ "$SKIP_DESKTOP" -eq 0 ]]; then
        [[ -f "$APPS_DIR/thandy.desktop" ]] || return 1
    fi
    return 0
}

built_artifacts_are_valid() {
    local entry name key path expected actual
    [[ "$(stamp_get "$BUILD_STAMP" format)" == "1" ]] || return 1
    for entry in "thandy-desktop:desktop_sha256" "thandy-ctl:ctl_sha256" "thandy-mcp:mcp_sha256"; do
        name="${entry%%:*}"
        key="${entry##*:}"
        path="$ARTIFACT_DIR/$name"
        [[ -f "$path" && -x "$path" ]] || return 1
        expected="$(stamp_get "$BUILD_STAMP" "$key")"
        [[ -n "$expected" ]] || return 1
        actual="$(hash_file "$path")"
        [[ "$actual" == "$expected" ]] || return 1
    done
    return 0
}

build_cache_matches_commit() {
    local commit="$1"
    [[ -n "$commit" ]] || return 1
    [[ "$(stamp_get "$BUILD_STAMP" repo)" == "$REPO" ]] || return 1
    [[ "$(stamp_get "$BUILD_STAMP" commit)" == "$commit" ]] || return 1
    built_artifacts_are_valid
}

build_cache_matches_digest() {
    local digest="$1"
    [[ -n "$digest" ]] || return 1
    [[ "$(stamp_get "$BUILD_STAMP" source_digest)" == "$digest" ]] || return 1
    built_artifacts_are_valid
}

save_build_artifacts() {
    local desktop_bin="$1" ctl_bin="$2" mcp_bin="$3"
    local source_digest="$4" commit="$5" version="$6"
    local stage tmp_stamp desktop_sha ctl_sha mcp_sha
    mkdir -p "$BUILD_DIR" "$BUILD_STATE"
    stage="$(mktemp -d "$BUILD_DIR/.artifacts.XXXXXX")"
    ARTIFACT_STAGE="$stage"
    install -m755 "$desktop_bin" "$stage/thandy-desktop"
    install -m755 "$ctl_bin" "$stage/thandy-ctl"
    install -m755 "$mcp_bin" "$stage/thandy-mcp"
    if [[ -f "$SOURCE_DIR/assets/icons/thandy-icon-256.png" ]]; then
        install -m644 "$SOURCE_DIR/assets/icons/thandy-icon-256.png" "$stage/thandy-icon-256.png"
    fi
    if [[ -f "$SOURCE_DIR/LICENSE" ]]; then
        install -m644 "$SOURCE_DIR/LICENSE" "$stage/LICENSE"
    fi
    if [[ -f "$SOURCE_DIR/README.md" ]]; then
        install -m644 "$SOURCE_DIR/README.md" "$stage/README.md"
    fi
    desktop_sha="$(hash_file "$stage/thandy-desktop")"
    ctl_sha="$(hash_file "$stage/thandy-ctl")"
    mcp_sha="$(hash_file "$stage/thandy-mcp")"
    tmp_stamp="$BUILD_STAMP.tmp.$$"
    {
        printf 'format=1\n'
        printf 'repo=%s\n' "$REPO"
        printf 'commit=%s\n' "$commit"
        printf 'source_digest=%s\n' "$source_digest"
        printf 'version=%s\n' "$version"
        printf 'desktop_sha256=%s\n' "$desktop_sha"
        printf 'ctl_sha256=%s\n' "$ctl_sha"
        printf 'mcp_sha256=%s\n' "$mcp_sha"
    } >"$tmp_stamp"
    rm -rf "$ARTIFACT_DIR"
    mv "$stage" "$ARTIFACT_DIR"
    ARTIFACT_STAGE=""
    mv -f "$tmp_stamp" "$BUILD_STAMP"
}

write_install_state() {
    local version="$1" commit="$2" source_digest="$3"
    local state tmp desktop_sha ctl_sha mcp_sha
    state="$(install_state_file)"
    mkdir -p "$BUILD_STATE"
    desktop_sha="$(hash_file "$BIN_DIR/thandy-desktop")"
    ctl_sha="$(hash_file "$BIN_DIR/thandy-ctl")"
    mcp_sha="$(hash_file "$BIN_DIR/thandy-mcp")"
    tmp="$state.tmp.$$"
    {
        printf 'format=1\n'
        printf 'version=%s\n' "$version"
        printf 'commit=%s\n' "$commit"
        printf 'source_digest=%s\n' "$source_digest"
        printf 'desktop_sha256=%s\n' "$desktop_sha"
        printf 'ctl_sha256=%s\n' "$ctl_sha"
        printf 'mcp_sha256=%s\n' "$mcp_sha"
    } >"$tmp"
    mv -f "$tmp" "$state"
}

resolve_remote_commit() {
    command -v git >/dev/null 2>&1 || return 0
    local output sha ref head_sha="" tag_sha="" peeled_sha=""
    output="$(GIT_TERMINAL_PROMPT=0 git ls-remote \
        "https://github.com/$REPO.git" \
        "refs/heads/$REF" "refs/tags/$REF" "refs/tags/$REF^{}" 2>/dev/null)" || return 0
    while IFS=$'\t' read -r sha ref; do
        [[ -n "$sha" ]] || continue
        case "$ref" in
            "refs/heads/$REF") head_sha="$sha" ;;
            "refs/tags/$REF^{}") peeled_sha="$sha" ;;
            "refs/tags/$REF") tag_sha="$sha" ;;
        esac
    done <<<"$output"
    if [[ -n "$head_sha" ]]; then
        printf '%s\n' "$head_sha"
    elif [[ -n "$peeled_sha" ]]; then
        printf '%s\n' "$peeled_sha"
    elif [[ -n "$tag_sha" ]]; then
        printf '%s\n' "$tag_sha"
    fi
}

desktop_quote() {
    local value="$1"
    value="${value//\\/\\\\}"
    value="${value//\"/\\\"}"
    value="${value//%/%%}"
    printf '"%s"' "$value"
}

uninstall() {
    say "Removing Thandy from $PREFIX"
    rm -f "$BIN_DIR/thandy-desktop" "$BIN_DIR/thandy-ctl" "$BIN_DIR/thandy-mcp"
    rm -f "$APPS_DIR/thandy.desktop" "$APPS_DIR/thandy-toggle.desktop" \
        "$APPS_DIR/thandy-history.desktop" "$APPS_DIR/thandy-favorite.desktop"
    find "$APPS_DIR" -maxdepth 1 -name 'thandy-action-*.desktop' -delete 2>/dev/null || true
    rm -f "$ICON_DIR/thandy.png"
    rm -rf "$DOC_DIR"
    rm -f "$(install_state_file)"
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

build_environment_fingerprint() {
    local cc_command="${CC:-${HOST_CC:-cc}}"
    local cc_version=""
    local rust_version=""
    local cargo_version=""
    local -a cc_words=()
    read -r -a cc_words <<<"$cc_command"
    if [[ ${#cc_words[@]} -gt 0 ]]; then
        cc_version="$("${cc_words[@]}" --version 2>/dev/null | head -n1 || true)"
    fi
    rust_version="$(rustc "${CARGO_TOOLCHAIN[@]}" -vV 2>/dev/null || true)"
    cargo_version="$(cargo "${CARGO_TOOLCHAIN[@]}" --version 2>/dev/null || true)"
    {
        printf 'rustc=%s\n' "$rust_version"
        printf 'cargo=%s\n' "$cargo_version"
        printf 'cc_command=%s\n' "$cc_command"
        printf 'cc_version=%s\n' "$cc_version"
        env | LC_ALL=C grep -E '^(CC|CXX|CPP|AR|RANLIB|CFLAGS|CXXFLAGS|CPPFLAGS|HOST_CC|HOST_CXX|HOST_CFLAGS|HOST_CXXFLAGS|TARGET_CC|TARGET_CFLAGS|RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_TARGET|AWS_LC_SYS_[A-Z0-9_]+)=' |
            LC_ALL=C sort || true
    } | hash_stdin
}

prepare_release_target() {
    local fingerprint current resolved_target
    resolved_target="$(
        cd "$SOURCE_DIR" || exit 1
        mkdir -p "$TARGET_DIR" || exit 1
        cd "$TARGET_DIR" || exit 1
        pwd
    )" || die "could not prepare Cargo target directory: $TARGET_DIR"
    TARGET_DIR="$resolved_target"
    TARGET_ENV_STAMP="$TARGET_DIR/.thandy-build-env"
    fingerprint="$(build_environment_fingerprint)"
    current=""
    if [[ -f "$TARGET_ENV_STAMP" ]]; then
        current="$(cat "$TARGET_ENV_STAMP" 2>/dev/null || true)"
    fi
    [[ "$current" == "$fingerprint" ]] && return 0
    if [[ -e "$TARGET_ENV_STAMP" ]]; then
        say "Build toolchain changed; cleaning cached release artifacts"
    elif [[ -d "$TARGET_DIR/release" ]]; then
        say "Cached release artifacts predate toolchain tracking; cleaning them"
    fi
    if [[ -d "$TARGET_DIR/release" ]]; then
        (
            cd "$SOURCE_DIR"
            CARGO_TARGET_DIR="$TARGET_DIR" \
                cargo "${CARGO_TOOLCHAIN[@]}" clean --release
        ) >/dev/null 2>&1 || rm -rf "$TARGET_DIR/release"
    fi
    printf '%s\n' "$fingerprint" >"$TARGET_ENV_STAMP"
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

TEMP_SOURCE=""
STAGED_BIN=""
ARTIFACT_STAGE=""
cleanup() {
    if [[ -n "$STAGED_BIN" ]]; then
        rm -rf -- "$STAGED_BIN"
    fi
    if [[ -n "$ARTIFACT_STAGE" ]]; then
        rm -rf -- "$ARTIFACT_STAGE"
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

SOURCE_DIGEST=""
SOURCE_COMMIT=""
DOWNLOADED_SOURCE=""
SYNC_FROM=""
CACHED_BUILD=0

if [[ -n "$SOURCE_DIR" ]]; then
    SOURCE_DIR="$(cd "$SOURCE_DIR" && pwd)"
    [[ -f "$SOURCE_DIR/Cargo.toml" ]] || die "no Cargo.toml in $SOURCE_DIR"
    SOURCE_DIGEST="$(source_tree_digest "$SOURCE_DIR")"
    if installed_is_current "" "$SOURCE_DIGEST"; then
        installed_version="$(stamp_get "$(install_state_file)" version)"
        say "Thandy ${installed_version:+$installed_version }is already installed and up to date at $PREFIX"
        exit 0
    fi
    if build_cache_matches_digest "$SOURCE_DIGEST"; then
        CACHED_BUILD=1
        say "Reusing cached release build for unchanged source"
    else
        say "Building from local source: $SOURCE_DIR"
    fi
else
    SOURCE_COMMIT="$(resolve_remote_commit || true)"
    if [[ -n "$SOURCE_COMMIT" ]] && installed_is_current "$SOURCE_COMMIT" ""; then
        installed_version="$(stamp_get "$(install_state_file)" version)"
        say "Thandy ${installed_version:+$installed_version }is already installed and up to date at $PREFIX"
        exit 0
    fi
    if [[ -n "$SOURCE_COMMIT" ]] && build_cache_matches_commit "$SOURCE_COMMIT"; then
        CACHED_BUILD=1
        say "Reusing cached release build for $REF ($SOURCE_COMMIT)"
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
        extract_dir="$TEMP_SOURCE/extracted"
        mkdir -p "$extract_dir"
        tar -xzf "$archive" -C "$extract_dir"
        DOWNLOADED_SOURCE="$(find "$extract_dir" -mindepth 1 -maxdepth 1 -type d | head -n1)"
        [[ -n "$DOWNLOADED_SOURCE" ]] || die "downloaded archive did not contain a source directory"
        SOURCE_DIGEST="$(source_tree_digest "$DOWNLOADED_SOURCE")"
        if build_cache_matches_digest "$SOURCE_DIGEST"; then
            CACHED_BUILD=1
            say "Reusing cached release build for unchanged source"
        else
            SYNC_FROM="$DOWNLOADED_SOURCE"
            say "Source ready at $STABLE_SOURCE"
        fi
    fi
fi

if [[ "$CACHED_BUILD" -eq 1 ]]; then
    [[ -n "$SOURCE_DIGEST" ]] || SOURCE_DIGEST="$(stamp_get "$BUILD_STAMP" source_digest)"
    if [[ -z "$SOURCE_DIR" && -z "$SOURCE_COMMIT" ]]; then
        SOURCE_COMMIT="$(stamp_get "$BUILD_STAMP" commit)"
    fi
else
    if ! command -v cargo >/dev/null 2>&1; then
        if [[ -f "$HOME/.cargo/env" ]]; then
            # shellcheck disable=SC1091
            source "$HOME/.cargo/env"
        fi
    fi
    command -v cargo >/dev/null 2>&1 || install_rust
    check_build_dependencies

    if [[ -n "$SYNC_FROM" ]]; then
        sync_source_tree "$SYNC_FROM" "$STABLE_SOURCE"
        SOURCE_DIR="$STABLE_SOURCE"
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
    prepare_release_target
    say "Building Thandy $VERSION in release mode"
    (
        cd "$SOURCE_DIR"
        CARGO_TARGET_DIR="$TARGET_DIR" CARGO_TERM_COLOR=always \
            cargo "${CARGO_TOOLCHAIN[@]}" build --release --locked -p thandy-desktop -p thandy-ctl -p thandy-mcp
    )

    DESKTOP_BIN="$TARGET_DIR/release/thandy-desktop"
    CTL_BIN="$TARGET_DIR/release/thandy-ctl"
    MCP_BIN="$TARGET_DIR/release/thandy-mcp"
    [[ -x "$DESKTOP_BIN" ]] || die "release build did not produce $DESKTOP_BIN"
    [[ -x "$CTL_BIN" ]] || die "release build did not produce $CTL_BIN"
    [[ -x "$MCP_BIN" ]] || die "release build did not produce $MCP_BIN"

    save_build_artifacts "$DESKTOP_BIN" "$CTL_BIN" "$MCP_BIN" \
        "$SOURCE_DIGEST" "$SOURCE_COMMIT" "$VERSION"
fi

VERSION="$(stamp_get "$BUILD_STAMP" version)"
DESKTOP_BIN="$ARTIFACT_DIR/thandy-desktop"
CTL_BIN="$ARTIFACT_DIR/thandy-ctl"
MCP_BIN="$ARTIFACT_DIR/thandy-mcp"
[[ -x "$DESKTOP_BIN" ]] || die "cached build did not produce $DESKTOP_BIN"
[[ -x "$CTL_BIN" ]] || die "cached build did not produce $CTL_BIN"
[[ -x "$MCP_BIN" ]] || die "cached build did not produce $MCP_BIN"

say "Installing to $PREFIX"
install -d "$BIN_DIR"
# Serialize installs to this prefix without holding up an already-running app
# while Cargo is building. Stage on the same filesystem for atomic replacement.
exec 9<"$BIN_DIR"
flock -x 9
STAGED_BIN="$(mktemp -d "$BIN_DIR/.thandy-install.XXXXXX")"
install -m755 "$DESKTOP_BIN" "$STAGED_BIN/thandy-desktop"
install -m755 "$CTL_BIN" "$STAGED_BIN/thandy-ctl"
install -m755 "$MCP_BIN" "$STAGED_BIN/thandy-mcp"

if [[ "$SKIP_DESKTOP" -eq 0 ]]; then
    install -d "$APPS_DIR" "$ICON_DIR" "$DOC_DIR"
    if [[ -f "$ARTIFACT_DIR/thandy-icon-256.png" ]]; then
        install -m644 "$ARTIFACT_DIR/thandy-icon-256.png" "$ICON_DIR/thandy.png"
    else
        warn "icon asset not found; the desktop entry will use the application icon name"
    fi
    if [[ -f "$ARTIFACT_DIR/LICENSE" ]]; then
        install -m644 "$ARTIFACT_DIR/LICENSE" "$DOC_DIR/LICENSE"
    fi
    if [[ -f "$ARTIFACT_DIR/README.md" ]]; then
        install -m644 "$ARTIFACT_DIR/README.md" "$DOC_DIR/README.md"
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
mv -fT -- "$STAGED_BIN/thandy-mcp" "$BIN_DIR/thandy-mcp"
restart_replaced_desktop "$(cd "$BIN_DIR" && pwd -P)/thandy-desktop"
write_install_state "$VERSION" "$SOURCE_COMMIT" "$SOURCE_DIGEST"

printf '\n'
say "Thandy $VERSION installed successfully"
printf '  GUI:      %s\n' "$BIN_DIR/thandy-desktop"
printf '  Hotkeys:  %s\n' "$BIN_DIR/thandy-ctl"
printf '  MCP:      %s\n' "$BIN_DIR/thandy-mcp"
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
