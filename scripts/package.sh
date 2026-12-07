#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"

# Read version from workspace Cargo.toml (single source of truth)
VERSION="${1:-$(grep '^version' "$ROOT_DIR/Cargo.toml" | head -1 | sed 's/.*"\(.*\)"/\1/')}"
"$ROOT_DIR/scripts/validate-release-version.sh" "$VERSION" >/dev/null
. "${ROOT_DIR}/scripts/release-arch.sh"
resolve_release_arch

PKG_BASE="limux-${VERSION}-linux-${ARCH}"
STAGE="/tmp/limux-staging"
GHOSTTY_INSTALL_ROOT="/tmp/limux-ghostty-install"
GHOSTTY_LIBRARY_NAME="libghostty-internal.so"
GHOSTTY_SO="${ROOT_DIR}/ghostty/zig-out/lib/${GHOSTTY_LIBRARY_NAME}"
MAX_GLIBC_VERSION="${LIMUX_MAX_GLIBC:-2.39}"
GHOSTTY_SHARE_DIR=""
GHOSTTY_TERMINFO_DIR=""
WEBKITGTK_RUNTIME_DIR=""
WEBKITGTK_PROCESS_DIR=""
ICONS_DIR="${ROOT_DIR}/rust/limux-host-linux/icons"
APP_ICONS_DIR="${ROOT_DIR}/rust/limux-host-linux/icons/app"
DESKTOP_FILE="${ROOT_DIR}/rust/limux-host-linux/dev.limux.linux.desktop"
METADATA_FILE="${ROOT_DIR}/rust/limux-host-linux/dev.limux.linux.metainfo.xml"
OUT_DIR="${ROOT_DIR}/dist"
CLI_ENTRYPOINT_NAME="limux"
HOST_ENTRYPOINT_NAME="limux-host"

remove_tree() {
    local path="$1"

    if [ ! -e "$path" ]; then
        return 0
    fi

    find "$path" -depth -mindepth 1 ! -type d -exec rm -f {} +
    find "$path" -depth -mindepth 1 -type d -exec rmdir {} + 2>/dev/null || true
    rmdir "$path" 2>/dev/null || true
}

version_gt() {
    local left="$1"
    local right="$2"
    [ "$left" != "$right" ] && [ "$(printf '%s\n%s\n' "$left" "$right" | sort -V | tail -n1)" = "$left" ]
}

glibc_requirement_for() {
    local path="$1"

    if ! command -v objdump >/dev/null 2>&1; then
        return 0
    fi

    objdump -T "$path" 2>/dev/null \
        | grep -oE 'GLIBC_[0-9]+\.[0-9]+' \
        | sed 's/^GLIBC_//' \
        | sort -Vu \
        | tail -n1
}

assert_glibc_compatibility() {
    local path="$1"
    local label="$2"
    local required_glibc

    required_glibc="$(glibc_requirement_for "$path" || true)"
    if [ -z "$required_glibc" ]; then
        echo "WARNING: unable to determine GLIBC requirement for ${label}"
        return 0
    fi

    if version_gt "$required_glibc" "$MAX_GLIBC_VERSION"; then
        echo "ERROR: ${label} requires GLIBC_${required_glibc}, which exceeds the supported release baseline GLIBC_${MAX_GLIBC_VERSION}."
        echo "Build release artifacts inside an environment pinned to GLIBC_${MAX_GLIBC_VERSION}."
        echo "Override the baseline intentionally with LIMUX_MAX_GLIBC=<version> if you are targeting a newer distro on purpose."
        exit 1
    fi

    echo "Verified ${label} GLIBC requirement: GLIBC_${required_glibc} (target max GLIBC_${MAX_GLIBC_VERSION})"
}

# The newest glibc that any shipped binary needs.
release_glibc_requirement() {
    local binary
    local required

    required="$(
        for binary in "$GHOSTTY_SO" "$CLI_BINARY" "$HOST_BINARY"; do
            glibc_requirement_for "$binary" || true
        done | sort -Vu | tail -n1
    )"
    printf '%s\n' "${required:-$MAX_GLIBC_VERSION}"
}

# The GTK version that the host binary is built for.
gtk_requirement() {
    local required

    required="$(sed -n 's/^gtk4 = .*"v\([0-9]*\)_\([0-9]*\)".*/\1.\2/p' \
        "$ROOT_DIR/rust/limux-host-linux/Cargo.toml")"
    if [ -z "$required" ]; then
        echo "ERROR: no GTK version feature found in rust/limux-host-linux/Cargo.toml" >&2
        return 1
    fi
    printf '%s\n' "$required"
}

assert_cli_entrypoint() {
    local path="$1"
    local label="$2"
    local help

    if ! help="$("$path" --help 2>&1)" || ! grep -q "limux CLI" <<< "$help"; then
        echo "ERROR: ${label} is not the limux CLI entrypoint: ${path}"
        exit 1
    fi
}

assert_no_legacy_host_entrypoint() {
    local path="$1"
    local label="$2"

    if [ -e "$path" ]; then
        echo "ERROR: ${label} contains legacy host entrypoint at ${path}"
        echo "Only the CLI may be named 'limux'; the GTK host must be 'limux-host'."
        exit 1
    fi
}

assert_pixbuf_svg_loader_bundle() {
    local appdir="$1"
    local loader_dir_rel="$2"
    local cache_dir_rel="$3"

    if ! ls "${appdir}/${loader_dir_rel}/"libpixbufloader[-_]svg.so >/dev/null 2>&1; then
        echo "ERROR: AppImage is missing libpixbufloader-svg.so under ${loader_dir_rel}/"
        exit 1
    fi
    if [ ! -f "${appdir}/usr/lib/librsvg-2.so.2" ]; then
        echo "ERROR: AppImage is missing librsvg-2.so.2 (loader closure copy failed?)"
        exit 1
    fi
    if [ ! -s "${appdir}/${cache_dir_rel}/loaders.cache.template" ]; then
        echo "ERROR: AppImage is missing loaders.cache.template under ${cache_dir_rel}/"
        exit 1
    fi
    if ! grep -q "@LOADER_DIR@" "${appdir}/${cache_dir_rel}/loaders.cache.template"; then
        echo "ERROR: loaders.cache.template missing @LOADER_DIR@ placeholder, so the launcher cannot activate it"
        exit 1
    fi
    echo "Verified bundled SVG pixbuf loader, librsvg-2.so.2, and loaders.cache.template"
}

install_desktop_file() {
    local src="$1"
    local dest="$2"
    local exec_path="$3"

    sed \
        -e "s|^Exec=.*|Exec=${exec_path}|" \
        -e "s|^TryExec=.*|TryExec=${exec_path}|" \
        "$src" > "$dest"
    chmod 644 "$dest"
}

resolve_ghostty_share_dir() {
    local candidate

    for candidate in \
        "${GHOSTTY_INSTALL_ROOT}/usr/share/ghostty" \
        "${ROOT_DIR}/ghostty/zig-out/share/ghostty" \
        "/usr/local/share/ghostty" \
        "/usr/share/ghostty"
    do
        if [ -d "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done

    return 1
}

resolve_ghostty_terminfo_dir() {
    local candidate
    local parent

    parent="$(dirname "$GHOSTTY_SHARE_DIR")"

    for candidate in \
        "${GHOSTTY_INSTALL_ROOT}/usr/share/terminfo" \
        "${parent}/terminfo" \
        "/usr/local/share/terminfo" \
        "/usr/share/terminfo"
    do
        if [ -f "${candidate}/g/ghostty" ] || [ -f "${candidate}/x/xterm-ghostty" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done

    return 1
}

copy_ghostty_terminfo_entries() {
    local source_dir="$1"
    local dest_dir="$2"

    mkdir -p "${dest_dir}/g" "${dest_dir}/x"

    if [ -f "${source_dir}/g/ghostty" ]; then
        cp "${source_dir}/g/ghostty" "${dest_dir}/g/ghostty"
    fi

    if [ -f "${source_dir}/x/xterm-ghostty" ]; then
        cp "${source_dir}/x/xterm-ghostty" "${dest_dir}/x/xterm-ghostty"
    fi
}

. "${ROOT_DIR}/scripts/appimage-webkit.sh"

build_ghostty_resources() {
    echo "Staging Ghostty resources..."
    remove_tree "$GHOSTTY_INSTALL_ROOT"
    mkdir -p "$GHOSTTY_INSTALL_ROOT/usr/share"
    cp -a "${ROOT_DIR}/ghostty/zig-out/share/." "$GHOSTTY_INSTALL_ROOT/usr/share/"
}

echo "=== Limux Packager ==="
echo "Version: ${VERSION}"
echo "Arch:    ${ARCH}"
echo "GLIBC:   <= ${MAX_GLIBC_VERSION}"

if ! command -v python3 >/dev/null 2>&1; then
    echo "ERROR: python3 not found in PATH."
    echo "Install Python 3, then rerun ./scripts/package.sh"
    exit 1
fi

if [ ! -f "${ROOT_DIR}/ghostty/build.zig" ]; then
    echo "ERROR: Ghostty submodule is missing or uninitialized at ${ROOT_DIR}/ghostty"
    echo "Run: git submodule update --init --recursive"
    exit 1
fi

# Always build libghostty with ReleaseFast to guarantee optimized output.
# Pinning cpu=baseline keeps the shipped library portable across CPUs that
# lack the builder's ISA extensions, such as AVX-512 or SVE.
echo "Building libghostty (ReleaseFast, cpu=baseline)..."
"$ROOT_DIR/scripts/build-ghostty.sh"
build_ghostty_resources

if [ ! -f "$GHOSTTY_SO" ]; then
    echo "ERROR: ${GHOSTTY_LIBRARY_NAME} not found at ${GHOSTTY_SO} after build"
    exit 1
fi

if ! GHOSTTY_SHARE_DIR="$(resolve_ghostty_share_dir)"; then
    echo "ERROR: Ghostty resources directory not found."
    echo "Looked for:"
    echo "  ${ROOT_DIR}/ghostty/zig-out/share/ghostty"
    echo "  /usr/local/share/ghostty"
    echo "  /usr/share/ghostty"
    exit 1
fi

if ! GHOSTTY_TERMINFO_DIR="$(resolve_ghostty_terminfo_dir)"; then
    echo "ERROR: Ghostty terminfo directory not found."
    echo "Looked for:"
    echo "  $(dirname "$GHOSTTY_SHARE_DIR")/terminfo"
    echo "  /usr/local/share/terminfo"
    echo "  /usr/share/terminfo"
    exit 1
fi

if ! WEBKITGTK_RUNTIME_DIR="$(resolve_webkitgtk_runtime_dir)"; then
    echo "ERROR: WebKitGTK 6 runtime directory not found."
    echo "Install the runtime/development package before building release artifacts:"
    echo "  Ubuntu/Debian: sudo apt install libwebkitgtk-6.0-dev"
    echo "  Fedora:        sudo dnf install webkitgtk6.0-devel"
    exit 1
fi

if ! WEBKITGTK_PROCESS_DIR="$(resolve_webkitgtk_process_dir)"; then
    echo "ERROR: WebKitGTK 6 helper processes not found."
    echo "Expected WebKitWebProcess from the WebKitGTK runtime package."
    exit 1
fi

# Build release binary
echo "Building release binary..."
cargo build --release --locked --manifest-path "${ROOT_DIR}/Cargo.toml"

CLI_BINARY="${ROOT_DIR}/target/release/limux-cli"
HOST_BINARY="${ROOT_DIR}/target/release/limux"
if [ ! -f "$CLI_BINARY" ]; then
    echo "ERROR: CLI binary not found at ${CLI_BINARY}"
    exit 1
fi
if [ ! -f "$HOST_BINARY" ]; then
    echo "ERROR: Host binary not found at ${HOST_BINARY}"
    exit 1
fi

assert_glibc_compatibility "$GHOSTTY_SO" "$GHOSTTY_LIBRARY_NAME"
assert_glibc_compatibility "$CLI_BINARY" "limux CLI"
assert_glibc_compatibility "$HOST_BINARY" "limux host"
assert_cli_entrypoint "$CLI_BINARY" "target/release/limux-cli"

# Clean staging and output
remove_tree "$STAGE"
remove_tree "$OUT_DIR"
mkdir -p "$OUT_DIR"

# =========================================================================
# Helper: populate a prefix tree at a given root
# =========================================================================
populate_tree() {
    local dest="$1"
    local prefix="${2:-/usr/local}"
    local strip_files="${3:-true}"
    local bindir="$dest${prefix}/bin"
    local libexecdir="$dest${prefix}/libexec/limux"
    local libdir="$dest${prefix}/lib/limux"
    local ghostty_datadir="$dest${prefix}/share/limux"
    local ghostty_resdir="$ghostty_datadir/ghostty"
    local appdir="$dest${prefix}/share/applications"
    local metadatadir="$dest${prefix}/share/metainfo"
    local icondir="$dest${prefix}/share/icons/hicolor"

    mkdir -p "$bindir" "$libexecdir" "$libdir" "$ghostty_resdir" "$appdir" "$metadatadir" "$icondir/scalable/actions"

    # Public CLI and private GTK host binary.
    cp "$CLI_BINARY" "$bindir/$CLI_ENTRYPOINT_NAME"
    cp "$HOST_BINARY" "$libexecdir/$HOST_ENTRYPOINT_NAME"
    rm -f "$libexecdir/limux"
    if [ "$strip_files" = "true" ]; then
        strip "$bindir/$CLI_ENTRYPOINT_NAME"
        strip "$libexecdir/$HOST_ENTRYPOINT_NAME"
    fi
    chmod 755 "$bindir/$CLI_ENTRYPOINT_NAME" "$libexecdir/$HOST_ENTRYPOINT_NAME"
    assert_cli_entrypoint "$bindir/$CLI_ENTRYPOINT_NAME" "packaged $prefix/bin/$CLI_ENTRYPOINT_NAME"
    assert_no_legacy_host_entrypoint "$libexecdir/limux" "packaged $prefix libexec tree"

    # Shared library
    cp "$GHOSTTY_SO" "$libdir/$GHOSTTY_LIBRARY_NAME"
    if [ "$strip_files" = "true" ]; then
        strip --strip-debug "$libdir/$GHOSTTY_LIBRARY_NAME"
    fi

    # Ghostty resources required for named themes and shell integration
    cp -r "$GHOSTTY_SHARE_DIR"/. "$ghostty_resdir"
    copy_ghostty_terminfo_entries "$GHOSTTY_TERMINFO_DIR" "$ghostty_datadir/terminfo"
    install -m755 "$ROOT_DIR/scripts/install-apparmor-profile.sh" "$ghostty_datadir/install-apparmor-profile.sh"
    if [ "$prefix" = /usr ]; then
        install -Dm644 "$ROOT_DIR/scripts/apparmor/dev.limux.linux" "$dest/etc/apparmor.d/dev.limux.linux"
    fi

    # Desktop file. Use the absolute CLI path so desktop launchers do not
    # accidentally resolve an older GTK host binary named `limux` from PATH.
    install_desktop_file "$DESKTOP_FILE" "$appdir/dev.limux.linux.desktop" "$prefix/bin/$CLI_ENTRYPOINT_NAME"
    cp "$METADATA_FILE" "$metadatadir/dev.limux.linux.metainfo.xml"

    # Action icons
    if [ -d "$ICONS_DIR/hicolor" ]; then
        cp -r "$ICONS_DIR/hicolor/scalable" "$icondir/" 2>/dev/null || true
    fi
    for svg in "$ICONS_DIR"/*.svg; do
        [ -f "$svg" ] && cp "$svg" "$icondir/scalable/actions/"
    done

    # App launcher icons
    if [ -d "$APP_ICONS_DIR" ]; then
        for size in 16 32 128 256 512; do
            src="${APP_ICONS_DIR}/${size}.png"
            if [ -f "$src" ]; then
                mkdir -p "$icondir/${size}x${size}/apps"
                cp "$src" "$icondir/${size}x${size}/apps/limux.png"
            fi
        done
    fi
}

build_rpm_source_tree() {
    local dest="$1"

    remove_tree "$dest"
    mkdir -p "$dest"
    populate_tree "$dest" "/usr" "false"

    mkdir -p "$dest/etc/ld.so.conf.d"
    echo "/usr/lib/limux" > "$dest/etc/ld.so.conf.d/limux.conf"
}

build_rpm_package() {
    local rpm_src_dir="/tmp/limux-$VERSION"
    local rpm_tarball="/tmp/limux-$VERSION.tar.gz"
    local rpmbuild_dir="/tmp/rpmbuild-$VERSION"
    local rpm_output="$rpmbuild_dir/RPMS/${RPM_ARCH}/limux-${VERSION}-1.${RPM_ARCH}.rpm"

    if ! command -v rpmbuild >/dev/null 2>&1; then
        echo "  WARNING: rpmbuild not found, skipping RPM"
        return 0
    fi

    build_rpm_source_tree "$rpm_src_dir"
    tar -czf "$rpm_tarball" -C /tmp "limux-$VERSION"
    remove_tree "$rpm_src_dir"

    remove_tree "$rpmbuild_dir"
    mkdir -p "$rpmbuild_dir"/{BUILD,RPMS,SOURCES,SPECS}
    cp "$rpm_tarball" "$rpmbuild_dir/SOURCES/"
    cp "$ROOT_DIR/scripts/limux.spec" "$rpmbuild_dir/SPECS/"

    rpmbuild -bb \
        --define "_topdir $rpmbuild_dir" \
        --define "version $VERSION" \
        --target "$RPM_ARCH" \
        "$rpmbuild_dir/SPECS/limux.spec" 2>&1

    if [ -f "$rpm_output" ]; then
        cp "$rpm_output" "$OUT_DIR/"
        echo "  -> dist/limux-${VERSION}-1.${RPM_ARCH}.rpm"
    else
        echo "  WARNING: rpmbuild did not produce expected RPM file"
    fi

    remove_tree "$rpmbuild_dir"
}

# =========================================================================
# 1. Tarball
# =========================================================================
echo ""
echo "--- Building tarball ---"
TARBALL_STAGE="/tmp/${PKG_BASE}"
remove_tree "$TARBALL_STAGE"
mkdir -p "$TARBALL_STAGE"/{lib,libexec/limux,share/limux/ghostty,share/limux/terminfo,share/applications,share/icons/hicolor/scalable/actions}
mkdir -p "$TARBALL_STAGE/share/metainfo"

cp "$CLI_BINARY" "$TARBALL_STAGE/limux"
cp "$HOST_BINARY" "$TARBALL_STAGE/libexec/limux/limux-host"
strip "$TARBALL_STAGE/limux"
strip "$TARBALL_STAGE/libexec/limux/limux-host"
chmod 755 "$TARBALL_STAGE/limux" "$TARBALL_STAGE/libexec/limux/limux-host"
assert_cli_entrypoint "$TARBALL_STAGE/limux" "tarball limux"
cp "$GHOSTTY_SO" "$TARBALL_STAGE/lib/$GHOSTTY_LIBRARY_NAME"
strip --strip-debug "$TARBALL_STAGE/lib/$GHOSTTY_LIBRARY_NAME"
cp -r "$GHOSTTY_SHARE_DIR"/. "$TARBALL_STAGE/share/limux/ghostty"
copy_ghostty_terminfo_entries "$GHOSTTY_TERMINFO_DIR" "$TARBALL_STAGE/share/limux/terminfo"
install -m755 "$ROOT_DIR/scripts/install-apparmor-profile.sh" "$TARBALL_STAGE/share/limux/install-apparmor-profile.sh"
cp "$DESKTOP_FILE" "$TARBALL_STAGE/share/applications/dev.limux.linux.desktop"
cp "$METADATA_FILE" "$TARBALL_STAGE/share/metainfo/dev.limux.linux.metainfo.xml"
cp "$ROOT_DIR/LICENSE" "$TARBALL_STAGE/LICENSE"

if [ -d "$ICONS_DIR/hicolor" ]; then
    cp -r "$ICONS_DIR/hicolor/scalable" "$TARBALL_STAGE/share/icons/hicolor/" 2>/dev/null || true
fi
for svg in "$ICONS_DIR"/*.svg; do
    [ -f "$svg" ] && cp "$svg" "$TARBALL_STAGE/share/icons/hicolor/scalable/actions/"
done
if [ -d "$APP_ICONS_DIR" ]; then
    for size in 16 32 128 256 512; do
        src="${APP_ICONS_DIR}/${size}.png"
        if [ -f "$src" ]; then
            mkdir -p "$TARBALL_STAGE/share/icons/hicolor/${size}x${size}/apps"
            cp "$src" "$TARBALL_STAGE/share/icons/hicolor/${size}x${size}/apps/limux.png"
        fi
    done
fi

# Generate install.sh
cat > "$TARBALL_STAGE/install.sh" << 'INSTALL_EOF'
#!/usr/bin/env bash
set -euo pipefail

PREFIX="/usr/local"
GHOSTTY_LIBRARY_NAME="libghostty-internal.so"
LEGACY_GHOSTTY_LIBRARY_NAME="libghostty.so"
UNINSTALL=false

for arg in "$@"; do
    case "$arg" in
        --prefix=*) PREFIX="${arg#*=}" ;;
        --uninstall) UNINSTALL=true ;;
        -h|--help)
            echo "Usage: install.sh [--prefix=/usr/local] [--uninstall]"
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            echo "Usage: install.sh [--prefix=/usr/local] [--uninstall]" >&2
            exit 2
            ;;
    esac
done

case "$PREFIX" in
    /*) ;;
    *)
        echo "Install prefix must be an absolute path: $PREFIX" >&2
        exit 2
        ;;
esac

if [[ "$PREFIX" == *[[:cntrl:]]* ]]; then
    echo "Install prefix cannot contain control characters." >&2
    exit 2
fi

if [[ "$PREFIX" == *"="* ]]; then
    echo "Install prefix cannot contain '=' because desktop launchers cannot represent it." >&2
    exit 2
fi

if [[ "$PREFIX" == *"%"* ]]; then
    echo "Install prefix cannot contain '%' because this installer does not support it in desktop executable paths." >&2
    exit 2
fi

PREFIX="$(realpath -m -- "$PREFIX")"
if [ "$PREFIX" = "/" ]; then
    echo "Install prefix cannot be the filesystem root." >&2
    exit 2
fi

if [[ "$PREFIX" == *[[:cntrl:]]* ]]; then
    echo "Resolved install prefix cannot contain control characters." >&2
    exit 2
fi

if [[ "$PREFIX" == *"="* ]]; then
    echo "Resolved install prefix cannot contain '=' because desktop launchers cannot represent it." >&2
    exit 2
fi

if [[ "$PREFIX" == *"%"* ]]; then
    echo "Resolved install prefix cannot contain '%' because this installer does not support it in desktop executable paths." >&2
    exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

is_system_prefix() {
    case "$PREFIX" in
        /usr|/usr/local) return 0 ;;
        *) return 1 ;;
    esac
}

directory_writable_or_creatable() {
    local dir="$1"

    while [ ! -e "$dir" ] && [ ! -L "$dir" ]; do
        local parent="${dir%/*}"
        [ "$parent" = "$dir" ] && return 1
        [ -n "$parent" ] || parent="/"
        dir="$parent"
    done

    [ -d "$dir" ] && [ -w "$dir" ] && [ -x "$dir" ]
}

managed_paths_writable() {
    local path
    local directory
    local source
    local source_root="$SCRIPT_DIR/share/icons/hicolor"
    local unwritable

    for directory in \
        "$PREFIX/bin" \
        "$PREFIX/libexec" \
        "$PREFIX/libexec/limux" \
        "$PREFIX/lib" \
        "$PREFIX/lib/limux" \
        "$PREFIX/share" \
        "$PREFIX/share/limux" \
        "$PREFIX/share/applications" \
        "$PREFIX/share/metainfo" \
        "$PREFIX/share/icons/hicolor"; do
        directory_writable_or_creatable "$directory" || return 1
    done

    for directory in \
        "$PREFIX/libexec/limux" \
        "$PREFIX/lib/limux" \
        "$PREFIX/share/limux"; do
        if [ -d "$directory" ]; then
            unwritable="$(find "$directory" ! -writable -print -quit 2>/dev/null)" || return 1
            [ -z "$unwritable" ] || return 1
        fi
    done

    if [ -d "$source_root" ]; then
        while IFS= read -r -d '' source; do
            path="$PREFIX/share/icons/hicolor/${source#"$source_root"/}"
            directory_writable_or_creatable "${path%/*}" || return 1
            if [ -e "$path" ] || [ -L "$path" ]; then
                [ -w "$path" ] || return 1
            fi
        done < <(find "$source_root" -type f -print0)
    fi

    path="$PREFIX/share/applications/dev.limux.linux.desktop"
    if [ -e "$path" ] || [ -L "$path" ]; then
        [ -w "$path" ] || return 1
    fi
}

need_root() {
    if [ "$(id -u)" -eq 0 ]; then
        return 0
    fi

    if ! is_system_prefix && managed_paths_writable; then
        return 0
    fi

    echo "This operation requires write access to managed files under ${PREFIX}. Re-running with sudo..."
    exec sudo "$SCRIPT_DIR/$(basename "$0")" "$@"
}

limux_ldconfig_config_matches_prefix() {
    local config="/etc/ld.so.conf.d/limux.conf"

    [ -f "$config" ] || return 1
    printf '%s\n' "$PREFIX/lib/limux" | cmp -s - "$config"
}

remove_legacy_ldconfig_config() {
    local config="/etc/ld.so.conf.d/limux.conf"

    if limux_ldconfig_config_matches_prefix; then
        if [ "$(id -u)" -ne 0 ]; then
            echo "WARNING: leaving legacy Limux loader config without root: $config" >&2
            echo "         The installer no longer needs global loader configuration." >&2
            return 0
        fi
        rm -f "$config"
        ldconfig 2>/dev/null || true
    fi
}

desktop_exec_argument() {
    local value="$1"
    local escaped=""
    local char
    local i

    for ((i = 0; i < ${#value}; i++)); do
        char="${value:i:1}"
        case "$char" in
            $'\\') escaped+=$'\\\\\\\\' ;;
            '"') escaped+=$'\\\\'; escaped+='"' ;;
            '$'|$'\x60') escaped+=$'\\\\'; escaped+="$char" ;;
            *) escaped+="$char" ;;
        esac
    done

    printf '"%s"' "$escaped"
}

desktop_string_path() {
    local value="$1"
    local escaped=""
    local char
    local i

    for ((i = 0; i < ${#value}; i++)); do
        char="${value:i:1}"
        case "$char" in
            $'\\') escaped+=$'\\\\' ;;
            ' ') escaped+='\s' ;;
            *) escaped+="$char" ;;
        esac
    done

    printf '%s' "$escaped"
}

install_desktop_file() {
    local src="$1"
    local dest="$2"
    local exec_path="$3"
    local exec_argument
    local try_exec_path
    local line

    exec_argument="$(desktop_exec_argument "$exec_path")"
    try_exec_path="$(desktop_string_path "$exec_path")"

    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in
            Exec=*) printf 'Exec=%s\n' "$exec_argument" ;;
            TryExec=*) printf 'TryExec=%s\n' "$try_exec_path" ;;
            *) printf '%s\n' "$line" ;;
        esac
    done < "$src" > "$dest"
    chmod 644 "$dest"
}

clean_legacy_limux_entrypoints() {
    local path="$PREFIX/libexec/limux/limux"

    if [ -e "$path" ]; then
        rm -f "$path"
        echo "Removed legacy Limux host entrypoint: $path"
    fi
}

warn_if_limux_is_shadowed() {
    local expected="$PREFIX/bin/limux"
    local first
    local help

    first="$(command -v limux 2>/dev/null || true)"
    if [ "$first" != "$expected" ]; then
        echo "WARNING: the first limux on PATH is '$first', expected '$expected'."
        echo "         Agent/CLI commands require the Limux CLI entrypoint."
    fi

    if ! help="$("$expected" --help 2>&1)" || ! grep -q "limux CLI" <<< "$help"; then
        echo "ERROR: installed limux entrypoint is not the CLI: $expected" >&2
        exit 1
    fi
}

remove_tree() {
    local path="$1"

    if [ ! -e "$path" ]; then
        return 0
    fi

    find "$path" -depth -mindepth 1 ! -type d -exec rm -f {} +
    find "$path" -depth -mindepth 1 -type d -exec rmdir {} + 2>/dev/null || true
    rmdir "$path" 2>/dev/null || true
}

if $UNINSTALL; then
    need_root "$@"
    echo "Uninstalling Limux..."
    if is_system_prefix && [ -x "$PREFIX/share/limux/install-apparmor-profile.sh" ]; then
        "$PREFIX/share/limux/install-apparmor-profile.sh" --remove "$PREFIX/libexec/limux/limux-host"
    fi
    rm -f "$PREFIX/bin/limux"
    remove_tree "$PREFIX/libexec/limux"
    remove_tree "$PREFIX/lib/limux"
    remove_tree "$PREFIX/share/limux"
    remove_legacy_ldconfig_config
    rm -f "$PREFIX/share/applications/limux.desktop"
    rm -f "$PREFIX/share/applications/dev.limux.linux.desktop"
    rm -f "$PREFIX/share/metainfo/dev.limux.linux.metainfo.xml"
    for size in 16 32 128 256 512; do
        rm -f "$PREFIX/share/icons/hicolor/${size}x${size}/apps/limux.png"
    done
    rm -f "$PREFIX/share/icons/hicolor/scalable/actions/limux-globe-symbolic.svg"
    rm -f "$PREFIX/share/icons/hicolor/scalable/actions/limux-split-horizontal-symbolic.svg"
    rm -f "$PREFIX/share/icons/hicolor/scalable/actions/limux-split-vertical-symbolic.svg"
    gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" 2>/dev/null || true
    update-desktop-database "$PREFIX/share/applications" 2>/dev/null || true
    if is_system_prefix; then
        appstreamcli refresh-cache --force 2>/dev/null || true
    fi
    echo "Limux uninstalled."
    exit 0
fi

need_root "$@"
echo "Installing Limux to ${PREFIX}..."

install -Dm755 "$SCRIPT_DIR/limux" "$PREFIX/bin/limux"
clean_legacy_limux_entrypoints
install -Dm755 "$SCRIPT_DIR/libexec/limux/limux-host" "$PREFIX/libexec/limux/limux-host"
rm -f "$PREFIX/lib/limux/$LEGACY_GHOSTTY_LIBRARY_NAME"
install -Dm644 "$SCRIPT_DIR/lib/$GHOSTTY_LIBRARY_NAME" "$PREFIX/lib/limux/$GHOSTTY_LIBRARY_NAME"
mkdir -p "$PREFIX/share"
if [ -d "$SCRIPT_DIR/share/limux" ]; then
    cp -r "$SCRIPT_DIR/share/limux" "$PREFIX/share/"
fi
if is_system_prefix; then
    "$PREFIX/share/limux/install-apparmor-profile.sh" --install "$PREFIX/libexec/limux/limux-host"
elif "$PREFIX/share/limux/install-apparmor-profile.sh" --render "$PREFIX/libexec/limux/limux-host" >/dev/null 2>&1; then
    echo 'If distribution policy blocks the browser sandbox, an administrator can install its allowance:'
    printf '  sudo %q --install %q\n' "$PREFIX/share/limux/install-apparmor-profile.sh" "$PREFIX/libexec/limux/limux-host"
else
    echo 'If distribution policy blocks the browser sandbox, this path needs an administrator-written AppArmor profile.'
    echo 'Automatic profile setup supports only letters, digits, /, _, ., +, and - in the host path.'
    echo 'Use a supported install path to generate its allowance automatically.'
fi
remove_legacy_ldconfig_config
rm -f "$PREFIX/share/applications/limux.desktop"
mkdir -p "$PREFIX/share/applications"
install_desktop_file "$SCRIPT_DIR/share/applications/dev.limux.linux.desktop" "$PREFIX/share/applications/dev.limux.linux.desktop" "$PREFIX/bin/limux"
install -Dm644 "$SCRIPT_DIR/share/metainfo/dev.limux.linux.metainfo.xml" "$PREFIX/share/metainfo/dev.limux.linux.metainfo.xml"
if [ -d "$SCRIPT_DIR/share/icons" ]; then
    mkdir -p "$PREFIX/share/icons"
    cp -r "$SCRIPT_DIR/share/icons/hicolor" "$PREFIX/share/icons/"
fi
gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" 2>/dev/null || true
update-desktop-database "$PREFIX/share/applications" 2>/dev/null || true
if is_system_prefix; then
    appstreamcli refresh-cache --force 2>/dev/null || true
fi
warn_if_limux_is_shadowed

echo ""
echo "Limux installed successfully!"
echo "  CLI:     $PREFIX/bin/limux"
echo "  Host:    $PREFIX/libexec/limux/limux-host"
echo "  Library: $PREFIX/lib/limux/$GHOSTTY_LIBRARY_NAME"
echo "  App:     limux"
echo ""
echo "System dependencies (install if missing):"
echo "  sudo apt install libgtk-4-1 libadwaita-1-0 libwebkitgtk-6.0-4 bubblewrap xdg-dbus-proxy"
INSTALL_EOF

chmod 755 "$TARBALL_STAGE/install.sh"
tar -czf "$OUT_DIR/${PKG_BASE}.tar.gz" -C /tmp "${PKG_BASE}"
remove_tree "$TARBALL_STAGE"
echo "  -> dist/${PKG_BASE}.tar.gz"

# =========================================================================
# 2. Debian package
# =========================================================================
echo ""
echo "--- Building .deb ---"
DEB_ROOT="$STAGE/deb"
remove_tree "$DEB_ROOT"
populate_tree "$DEB_ROOT" "/usr"

# ldconfig trigger
mkdir -p "$DEB_ROOT/etc/ld.so.conf.d"
echo "/usr/lib/limux" > "$DEB_ROOT/etc/ld.so.conf.d/limux.conf"

# Control file. The binaries fail to start on an older glibc or GTK, so the
# package must not install there.
INSTALLED_SIZE=$(du -sk "$DEB_ROOT" | cut -f1)
DEB_GLIBC="$(release_glibc_requirement)"
DEB_GTK="$(gtk_requirement)"
mkdir -p "$DEB_ROOT/DEBIAN"
printf '%s\n' /etc/apparmor.d/dev.limux.linux > "$DEB_ROOT/DEBIAN/conffiles"
cat > "$DEB_ROOT/DEBIAN/control" << EOF
Package: limux
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_SIZE}
Depends: libc6 (>= ${DEB_GLIBC}), libgtk-4-1 (>= ${DEB_GTK}), libadwaita-1-0, libwebkitgtk-6.0-4, bubblewrap, xdg-dbus-proxy
Recommends: wl-clipboard
Maintainer: Will R <will@limux.dev>
Description: GPU-accelerated terminal workspace manager for Linux
 Limux is a terminal workspace manager powered by Ghostty's
 GPU-rendered terminal engine, with split panes, tabbed workspaces,
 and a built-in browser.
Homepage: https://github.com/am-will/limux
EOF

# Post-install: run ldconfig and update caches
cat > "$DEB_ROOT/DEBIAN/postinst" << 'EOF'
#!/bin/bash
set -e

is_legacy_limux_host() {
    path="$1"
    [ -x "$path" ] || return 1
    help="$("$path" --help 2>&1 || true)"
    echo "$help" | grep -q "limux CLI" && return 1
    echo "$help" | grep -q "GApplication" && return 0
    "$path" --json identify >/tmp/limux-postinst-probe.log 2>&1 && return 1
    grep -q "Unknown option --json" /tmp/limux-postinst-probe.log
}

ldconfig 2>/dev/null || true
legacy_apparmor_profile="/etc/apparmor.d/limux-8c15f0a5f176c1d3593ba948"
if [ -f "$legacy_apparmor_profile" ]; then
    if command -v apparmor_parser >/dev/null && command -v aa-enabled >/dev/null \
       && aa-enabled --quiet; then
        apparmor_parser --remove "$legacy_apparmor_profile" || true
    fi
    rm -f "$legacy_apparmor_profile"
fi
if command -v apparmor_parser >/dev/null && command -v aa-enabled >/dev/null \
   && aa-enabled --quiet && [ -e /proc/sys/kernel/apparmor_restrict_unprivileged_userns ]; then
    apparmor_parser --replace /etc/apparmor.d/dev.limux.linux
fi
rm -f /usr/libexec/limux/limux
rm -f /usr/local/libexec/limux/limux
if is_legacy_limux_host /usr/local/bin/limux; then
    rm -f /usr/local/bin/limux
fi
rm -f /usr/share/applications/limux.desktop
rm -f /usr/local/share/applications/limux.desktop
gtk-update-icon-cache -f -t /usr/share/icons/hicolor 2>/dev/null || true
update-desktop-database /usr/share/applications 2>/dev/null || true
appstreamcli refresh-cache --force 2>/dev/null || true
EOF
chmod 755 "$DEB_ROOT/DEBIAN/postinst"

cat > "$DEB_ROOT/DEBIAN/prerm" << 'EOF'
#!/bin/bash
set -e
if [ "$1" = remove ] && command -v apparmor_parser >/dev/null \
   && command -v aa-enabled >/dev/null && aa-enabled --quiet; then
    apparmor_parser --remove /etc/apparmor.d/dev.limux.linux || true
fi
EOF
chmod 755 "$DEB_ROOT/DEBIAN/prerm"

# Post-remove: clean up
cat > "$DEB_ROOT/DEBIAN/postrm" << 'EOF'
#!/bin/bash
ldconfig 2>/dev/null || true
gtk-update-icon-cache -f -t /usr/share/icons/hicolor 2>/dev/null || true
update-desktop-database /usr/share/applications 2>/dev/null || true
appstreamcli refresh-cache --force 2>/dev/null || true
EOF
chmod 755 "$DEB_ROOT/DEBIAN/postrm"

DEB_FILE="$OUT_DIR/limux_${VERSION}_${DEB_ARCH}.deb"
dpkg-deb --build --root-owner-group "$DEB_ROOT" "$DEB_FILE"
echo "  -> dist/limux_${VERSION}_${DEB_ARCH}.deb"

# =========================================================================
# 3. RPM package
# =========================================================================
echo ""
echo "--- Building .rpm ---"
build_rpm_package

# =========================================================================
# 4. AppImage
# =========================================================================
echo ""
echo "--- Building AppImage ---"
APPDIR="$STAGE/Limux.AppDir"
remove_tree "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/lib" "$APPDIR/usr/libexec/limux" \
         "$APPDIR/usr/share/applications" \
         "$APPDIR/usr/share/metainfo" \
         "$APPDIR/usr/share/icons/hicolor/scalable/actions" \
         "$APPDIR/usr/share/limux"

# Public CLI and private GTK host binary.
cp "$CLI_BINARY" "$APPDIR/usr/bin/limux"
cp "$HOST_BINARY" "$APPDIR/usr/libexec/limux/limux-host"
strip "$APPDIR/usr/bin/limux"
strip "$APPDIR/usr/libexec/limux/limux-host"
chmod 755 "$APPDIR/usr/bin/limux" "$APPDIR/usr/libexec/limux/limux-host"
install -m755 "$ROOT_DIR/scripts/appimage-webkit-runtime.sh" "$APPDIR/usr/libexec/limux/appimage-webkit-runtime.sh"
install -m755 "$ROOT_DIR/scripts/appimage-host-launcher.sh" "$APPDIR/usr/libexec/limux/appimage-host-launcher.sh"
install -m755 "$ROOT_DIR/scripts/install-apparmor-profile.sh" "$APPDIR/usr/share/limux/install-apparmor-profile.sh"
assert_cli_entrypoint "$APPDIR/usr/bin/limux" "AppImage usr/bin/limux"

# Shared library
cp "$GHOSTTY_SO" "$APPDIR/usr/lib/$GHOSTTY_LIBRARY_NAME"
strip --strip-debug "$APPDIR/usr/lib/$GHOSTTY_LIBRARY_NAME"

# WebKitGTK runtime, helper processes, and non-glibc library dependencies.
copy_appimage_webkit_runtime "$APPDIR"

# Ghostty resources required for named themes and shell integration
cp -r "$GHOSTTY_SHARE_DIR" "$APPDIR/usr/share/limux/ghostty"
copy_ghostty_terminfo_entries "$GHOSTTY_TERMINFO_DIR" "$APPDIR/usr/share/limux/terminfo"

# Desktop file (at AppDir root and in usr/share)
cp "$DESKTOP_FILE" "$APPDIR/dev.limux.linux.desktop"
cp "$DESKTOP_FILE" "$APPDIR/usr/share/applications/dev.limux.linux.desktop"
cp "$METADATA_FILE" "$APPDIR/usr/share/metainfo/dev.limux.linux.metainfo.xml"

# Icons
if [ -d "$ICONS_DIR/hicolor" ]; then
    cp -r "$ICONS_DIR/hicolor/scalable" "$APPDIR/usr/share/icons/hicolor/" 2>/dev/null || true
fi
for svg in "$ICONS_DIR"/*.svg; do
    [ -f "$svg" ] && cp "$svg" "$APPDIR/usr/share/icons/hicolor/scalable/actions/"
done
if [ -d "$APP_ICONS_DIR" ]; then
    for size in 16 32 128 256 512; do
        src="${APP_ICONS_DIR}/${size}.png"
        if [ -f "$src" ]; then
            mkdir -p "$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps"
            cp "$src" "$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps/limux.png"
        fi
    done
fi

# AppImage icon (must be at root as .DirIcon and limux.png)
if [ -f "$APP_ICONS_DIR/256.png" ]; then
    cp "$APP_ICONS_DIR/256.png" "$APPDIR/limux.png"
    cp "$APP_ICONS_DIR/256.png" "$APPDIR/.DirIcon"
fi

# Bundle gdk-pixbuf SVG loader + librsvg closure. Without these, symbolic SVG
# icons (the pane action toolbar) fail to render on hosts that don't ship
# rsvg-pixbuf-loader — e.g. Fedora 44+, which dropped the package — because
# the AppImage's bundled libgdk_pixbuf has no loader to delegate to.
# See https://github.com/am-will/limux/issues/80
PIXBUF_LOADER_DIR_REL="usr/lib/gdk-pixbuf-2.0/2.10.0/loaders"
PIXBUF_CACHE_DIR_REL="usr/lib/gdk-pixbuf-2.0/2.10.0"
PIXBUF_SVG_LOADER=""

# Map `uname -m` to the Debian multiarch tuple. dpkg-architecture is the
# authoritative source on Debian/Ubuntu; the case statement is a fallback for
# hosts without dpkg (Fedora, Arch, …) where the multiarch path is unused
# anyway. Also covers /usr/lib/gdk-pixbuf-2.0/... (no arch infix) used by Arch.
PIXBUF_MULTIARCH=""
if command -v dpkg-architecture >/dev/null 2>&1; then
    PIXBUF_MULTIARCH="$(dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null || true)"
fi
if [ -z "$PIXBUF_MULTIARCH" ]; then
    case "$(uname -m)" in
        x86_64) PIXBUF_MULTIARCH="x86_64-linux-gnu" ;;
        aarch64) PIXBUF_MULTIARCH="aarch64-linux-gnu" ;;
        i386|i486|i586|i686) PIXBUF_MULTIARCH="i386-linux-gnu" ;;
        armv7l|armv7) PIXBUF_MULTIARCH="arm-linux-gnueabihf" ;;
        armv6l) PIXBUF_MULTIARCH="arm-linux-gnueabi" ;;
        *) PIXBUF_MULTIARCH="$(uname -m)-linux-gnu" ;;
    esac
fi

for candidate in \
    /usr/lib/${PIXBUF_MULTIARCH}/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-svg.so \
    /usr/lib/${PIXBUF_MULTIARCH}/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader_svg.so \
    /usr/lib64/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-svg.so \
    /usr/lib64/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader_svg.so \
    /usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-svg.so \
    /usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader_svg.so
do
    if [ -f "$candidate" ]; then
        PIXBUF_SVG_LOADER="$candidate"
        break
    fi
done

if [ -n "$PIXBUF_SVG_LOADER" ]; then
    mkdir -p "$APPDIR/$PIXBUF_LOADER_DIR_REL"
    cp "$PIXBUF_SVG_LOADER" "$APPDIR/$PIXBUF_LOADER_DIR_REL/"

    # Drag in librsvg-2 and its closure — the loader dlopens it at runtime.
    copy_appimage_library_closure "$APPDIR/usr/lib" "$PIXBUF_SVG_LOADER"

    # Generate a relocatable loaders.cache template. The host launcher substitutes
    # @LOADER_DIR@ with the live mount path at runtime. Use a tab delimiter
    # for sed since neither the AppDir path nor "@LOADER_DIR@" can contain
    # a literal tab.
    # Debian/Ubuntu ship `gdk-pixbuf-query-loaders` under the multiarch lib
    # dir, not in $PATH — check there before falling back to PATH.
    QUERY_LOADERS=""
    for candidate in \
        /usr/lib/${PIXBUF_MULTIARCH}/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders \
        /usr/lib64/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders \
        /usr/lib/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders
    do
        if [ -x "$candidate" ]; then
            QUERY_LOADERS="$candidate"
            break
        fi
    done
    if [ -z "$QUERY_LOADERS" ]; then
        if command -v gdk-pixbuf-query-loaders >/dev/null 2>&1; then
            QUERY_LOADERS=gdk-pixbuf-query-loaders
        elif command -v gdk-pixbuf-query-loaders-64 >/dev/null 2>&1; then
            QUERY_LOADERS=gdk-pixbuf-query-loaders-64
        fi
    fi

    if [ -n "$QUERY_LOADERS" ]; then
        GDK_PIXBUF_MODULEDIR="$APPDIR/$PIXBUF_LOADER_DIR_REL" "$QUERY_LOADERS" \
            | sed -e $'s\t'"$APPDIR/$PIXBUF_LOADER_DIR_REL"$'\t@LOADER_DIR@\tg' \
            > "$APPDIR/$PIXBUF_CACHE_DIR_REL/loaders.cache.template"
    else
        echo "WARNING: gdk-pixbuf-query-loaders not found; AppImage SVG loader not registered."
        echo "         Install libgdk-pixbuf2.0-bin (Debian/Ubuntu) or gdk-pixbuf2-modules (Fedora)."
        echo "         AppImage will ship without SVG symbolic icons working on hosts without rsvg-pixbuf-loader."
        if [ "${LIMUX_REQUIRE_SVG_LOADER:-}" = "1" ]; then
            exit 1
        fi
    fi

    # Smoke check: assert the loader bundle is wired correctly (skipped if
    # the query step warned and continued without producing the template).
    if [ -s "$APPDIR/$PIXBUF_CACHE_DIR_REL/loaders.cache.template" ]; then
        assert_pixbuf_svg_loader_bundle "$APPDIR" "$PIXBUF_LOADER_DIR_REL" "$PIXBUF_CACHE_DIR_REL"
    fi
else
    echo "WARNING: libpixbufloader-svg.so not found on build host."
    echo "         Install rsvg-pixbuf-loader (Fedora), librsvg2-common (Debian/Ubuntu),"
    echo "         or librsvg (Arch) to bundle the loader. AppImage will ship without"
    echo "         SVG symbolic icons working on hosts that don't ship the loader (e.g. Fedora 44+)."
    echo "         Set LIMUX_REQUIRE_SVG_LOADER=1 to make this a hard error (used by official CI)."
    if [ "${LIMUX_REQUIRE_SVG_LOADER:-}" = "1" ]; then
        exit 1
    fi
fi

# AppRun entry point — sets up library path and launches the binary
cat > "$APPDIR/AppRun" << 'APPRUN_EOF'
#!/bin/bash
HERE="$(dirname "$(readlink -f "$0")")"

if [ "${LD_LIBRARY_PATH+x}" = x ]; then
    export LIMUX_ORIGINAL_LD_LIBRARY_PATH_SET=1
    export LIMUX_ORIGINAL_LD_LIBRARY_PATH="${LD_LIBRARY_PATH}"
else
    export LIMUX_ORIGINAL_LD_LIBRARY_PATH_SET=0
    export LIMUX_ORIGINAL_LD_LIBRARY_PATH=""
fi
if [ "${GDK_PIXBUF_MODULE_FILE+x}" = x ]; then
    export LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE_SET=1
    export LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE="${GDK_PIXBUF_MODULE_FILE}"
else
    export LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE_SET=0
    export LIMUX_ORIGINAL_GDK_PIXBUF_MODULE_FILE=""
fi
if [ "${WEBKIT_EXEC_PATH+x}" = x ]; then
    export LIMUX_ORIGINAL_WEBKIT_EXEC_PATH_SET=1
    export LIMUX_ORIGINAL_WEBKIT_EXEC_PATH="${WEBKIT_EXEC_PATH}"
else
    export LIMUX_ORIGINAL_WEBKIT_EXEC_PATH_SET=0
    export LIMUX_ORIGINAL_WEBKIT_EXEC_PATH=""
fi
if [ "${WEBKIT_INJECTED_BUNDLE_PATH+x}" = x ]; then
    export LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH_SET=1
    export LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH="${WEBKIT_INJECTED_BUNDLE_PATH}"
else
    export LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH_SET=0
    export LIMUX_ORIGINAL_WEBKIT_INJECTED_BUNDLE_PATH=""
fi
if [ "${GBM_BACKENDS_PATH+x}" = x ]; then
    export LIMUX_ORIGINAL_GBM_BACKENDS_PATH_SET=1
    export LIMUX_ORIGINAL_GBM_BACKENDS_PATH="${GBM_BACKENDS_PATH}"
else
    export LIMUX_ORIGINAL_GBM_BACKENDS_PATH_SET=0
    export LIMUX_ORIGINAL_GBM_BACKENDS_PATH=""
fi
if [ "${LIBGL_DRIVERS_PATH+x}" = x ]; then
    export LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH_SET=1
    export LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH="${LIBGL_DRIVERS_PATH}"
else
    export LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH_SET=0
    export LIMUX_ORIGINAL_LIBGL_DRIVERS_PATH=""
fi

export LD_LIBRARY_PATH="${HERE}/usr/lib${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}}"
export XDG_DATA_DIRS="${HERE}/usr/share:${XDG_DATA_DIRS:-/usr/share}"

# Host Mesa loaders use distro-specific GBM and DRI module paths. Discover
# common locations without overriding an explicit user choice. Terminals
# restore the original values via the markers above.
if [ -z "${GBM_BACKENDS_PATH:-}" ]; then
    for candidate in /usr/lib/gbm /usr/lib64/gbm /usr/lib/*-linux-gnu/gbm; do
        if [ -d "$candidate" ] && compgen -G "${candidate}/*_gbm.so" >/dev/null; then
            export GBM_BACKENDS_PATH="$candidate"
            break
        fi
    done
fi
if [ -z "${LIBGL_DRIVERS_PATH:-}" ]; then
    for candidate in /usr/lib/dri /usr/lib64/dri /usr/lib/*-linux-gnu/dri; do
        if [ -d "$candidate" ] && compgen -G "${candidate}/*_dri.so" >/dev/null; then
            export LIBGL_DRIVERS_PATH="$candidate"
            break
        fi
    done
fi

if [ ! -f "${LIMUX_HOST_BIN:-}" ]; then
    export LIMUX_HOST_BIN="$HERE/usr/libexec/limux/appimage-host-launcher.sh"
fi
exec "$HERE/usr/bin/limux" "$@"
APPRUN_EOF
chmod 755 "$APPDIR/AppRun"

# Build AppImage
APPIMAGE_FILE="$OUT_DIR/Limux-${VERSION}-${ARCH}.AppImage"
if command -v appimagetool &>/dev/null; then
    APPIMAGETOOL="appimagetool"
elif [ -x /tmp/appimagetool ]; then
    APPIMAGETOOL="/tmp/appimagetool"
else
    echo "WARNING: appimagetool not found, skipping AppImage"
    APPIMAGETOOL=""
fi

if [ -n "$APPIMAGETOOL" ]; then
    APPIMAGETOOL_ARGS=()
    if [ -n "${APPIMAGETOOL_RUNTIME_FILE:-}" ]; then
        if [ ! -f "$APPIMAGETOOL_RUNTIME_FILE" ]; then
            echo "ERROR: APPIMAGETOOL_RUNTIME_FILE does not exist: $APPIMAGETOOL_RUNTIME_FILE"
            exit 1
        fi
        APPIMAGETOOL_ARGS+=(--runtime-file "$APPIMAGETOOL_RUNTIME_FILE")
    fi

    ARCH="$ARCH" "$APPIMAGETOOL" "${APPIMAGETOOL_ARGS[@]}" "$APPDIR" "$APPIMAGE_FILE" 2>&1 | tail -3
    "$ROOT_DIR/scripts/verify-appimage-runtime.sh" "$APPIMAGE_FILE"
    echo "  -> dist/Limux-${VERSION}-${ARCH}.AppImage"
fi

# =========================================================================
# Summary
# =========================================================================
echo ""
echo "=== Packages created in dist/ ==="
ls -lh "$OUT_DIR"/ 2>/dev/null
echo ""
echo "Install options:"
echo "  Tarball:   tar xzf dist/${PKG_BASE}.tar.gz && cd ${PKG_BASE} && sudo ./install.sh"
echo "  Deb:       sudo dpkg -i ./dist/limux_${VERSION}_${DEB_ARCH}.deb"
echo "  RPM:       sudo rpm -i ./dist/limux-${VERSION}-1.${RPM_ARCH}.rpm"
echo "  AppImage:  chmod +x dist/Limux-${VERSION}-${ARCH}.AppImage && ./dist/Limux-${VERSION}-${ARCH}.AppImage"
