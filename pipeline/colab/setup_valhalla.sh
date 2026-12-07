#!/usr/bin/env bash
set -euo pipefail

# Reproducible single-script setup for Gate 0 Day 1 on Google Colab (Ubuntu x86_64).
# Re-running after a Colab runtime disconnect reproduces the same pinned Valhalla version.
#
# Reference: docs/specs/02-architecture-and-stack.md §3.4

VALHALLA_COMMIT="${VALHALLA_COMMIT:-e2f017b16080f49203de245a211b09efab09cf72}"
VALHALLA_VERSION="${VALHALLA_VERSION:-3.6.3}"
VALHALLA_INSTALL_MODE="${VALHALLA_INSTALL_MODE:-auto}" # auto | wheel | source
WORK_ROOT="${WORK_ROOT:-/content/slmorllm-gate0}"
INSTALL_PREFIX="${INSTALL_PREFIX:-/usr/local}"
DRIVE_BIN_CACHE_DIR="${DRIVE_BIN_CACHE_DIR:-}"
META_OUT="${META_OUT:-${WORK_ROOT}/valhalla_setup_meta.json}"
BUILD_JOBS="${BUILD_JOBS:-}"
SKIP_APT="${SKIP_APT:-0}"

usage() {
    cat <<'EOF'
Usage: bash pipeline/colab/setup_valhalla.sh [options]

Options (or set matching environment variables):
  --mode <auto|wheel|source>   Install mode (default: auto)
  --commit <sha>               Pinned Valhalla git commit (default: e2f017b16080f49203de245a211b09efab09cf72)
  --version <ver>              Pinned Valhalla release tag / pyvalhalla version (default: 3.6.3)
  --work-root <dir>            Local SSD work directory (default: /content/slmorllm-gate0)
  --install-prefix <dir>       Install prefix for source builds (default: /usr/local)
  --drive-cache-dir <dir>      Optional Google Drive cache dir for prebuilt binary tarballs
  --meta-out <path>            Output JSON path for setup provenance metadata
  --jobs <n>                   Parallel compile jobs for source build
  -h, --help                   Show this help
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --mode) VALHALLA_INSTALL_MODE="$2"; shift 2 ;;
        --commit) VALHALLA_COMMIT="$2"; shift 2 ;;
        --version) VALHALLA_VERSION="$2"; shift 2 ;;
        --work-root) WORK_ROOT="$2"; shift 2 ;;
        --install-prefix) INSTALL_PREFIX="$2"; shift 2 ;;
        --drive-cache-dir) DRIVE_BIN_CACHE_DIR="$2"; shift 2 ;;
        --meta-out) META_OUT="$2"; shift 2 ;;
        --jobs) BUILD_JOBS="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "[ERROR] Unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

case "$VALHALLA_INSTALL_MODE" in
    auto|wheel|source) ;;
    *)
        echo "[ERROR] Invalid --mode '$VALHALLA_INSTALL_MODE' (expected auto|wheel|source)" >&2
        exit 2
        ;;
esac

# Refuse to use Google Drive FUSE mount as build scratch directory.
case "$WORK_ROOT" in
    /content/drive|/content/drive/*)
        echo "[ERROR] WORK_ROOT must be on local SSD (e.g. /content/...), not Google Drive: $WORK_ROOT" >&2
        exit 2
        ;;
esac

mkdir -p "$WORK_ROOT" "$(dirname "$META_OUT")"

APT_CMD=()
if [ "$SKIP_APT" != "1" ] && command -v apt-get >/dev/null 2>&1; then
    if [ "$(id -u)" -eq 0 ]; then
        APT_CMD=(apt-get)
    elif command -v sudo >/dev/null 2>&1; then
        APT_CMD=(sudo apt-get)
    fi
fi

install_apt_packages() {
    if [ "${#APT_CMD[@]}" -eq 0 ]; then
        echo "[INFO] Skipping apt-get (unavailable or SKIP_APT=1)."
        return 0
    fi
    DEBIAN_FRONTEND=noninteractive "${APT_CMD[@]}" update -qq
    DEBIAN_FRONTEND=noninteractive "${APT_CMD[@]}" install -y -qq --no-install-recommends "$@"
}

detect_ubuntu_codename() {
    if [ -r /etc/os-release ]; then
        # shellcheck disable=SC1091
        . /etc/os-release
        echo "${VERSION_CODENAME:-linux}"
    else
        uname -s | tr '[:upper:]' '[:lower:]'
    fi
}

detect_safe_build_jobs() {
    if [ -n "$BUILD_JOBS" ]; then
        echo "$BUILD_JOBS"
        return 0
    fi
    local mem_kb=0
    if [ -r /proc/meminfo ]; then
        mem_kb="$(awk '/^MemTotal:/ {print $2; exit}' /proc/meminfo || echo 0)"
    fi
    local cpus=2
    if command -v nproc >/dev/null 2>&1; then
        cpus="$(nproc)"
    fi
    # Free Colab (~12.7 GiB RAM) can OOM during parallel C++ template compilation; cap at 1 job <= 14 GiB.
    if [ "$mem_kb" -gt 0 ] && [ "$mem_kb" -le 14680064 ]; then
        echo "1"
    elif [ "$cpus" -gt 4 ]; then
        echo "4"
    else
        echo "$cpus"
    fi
}

write_metadata() {
    local method="$1"
    local cache_hit="$2"
    local archive_path="$3"
    local notes="$4"
    python3 - "$META_OUT" "$method" "$VALHALLA_COMMIT" "$VALHALLA_VERSION" "$INSTALL_PREFIX" "$cache_hit" "$archive_path" "$notes" <<'PY'
import json
import shutil
import sys
from pathlib import Path

meta_out, method, commit, version, prefix, cache_hit, archive_path, notes = sys.argv[1:9]
pyvalhalla_ver = None
try:
    import importlib.metadata as importlib_metadata
    pyvalhalla_ver = importlib_metadata.version("pyvalhalla")
except Exception:
    pyvalhalla_ver = None

payload = {
    "install_method": method,
    "pinned_commit": commit,
    "pinned_version": version,
    "pinned_mobile_ref": "Rallista/valhalla-mobile 0.6.2",
    "install_prefix": prefix,
    "cache_hit": cache_hit == "true",
    "binary_archive_tar": archive_path or None,
    "pyvalhalla_installed_version": pyvalhalla_ver,
    "binaries": {
        "valhalla_build_config": shutil.which("valhalla_build_config"),
        "valhalla_build_tiles": shutil.which("valhalla_build_tiles"),
        "valhalla_run_route": shutil.which("valhalla_run_route"),
        "valhalla_build_extract": shutil.which("valhalla_build_extract"),
    },
    "notes": notes,
}
Path(meta_out).write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
PY
}

# 1. Runtime CLI utilities needed for measurement & prefecture PBF clipping.
install_apt_packages ca-certificates curl jq osmium-tool time

try_install_wheel() {
    echo "[INFO] Installing pinned pyvalhalla==${VALHALLA_VERSION} (Valhalla tag ${VALHALLA_VERSION} = commit ${VALHALLA_COMMIT})..."
    if python3 -m pip install --quiet --only-binary=pyvalhalla "pyvalhalla==${VALHALLA_VERSION}"; then
        if python3 -c "import valhalla; print(valhalla.__file__)" >/dev/null 2>&1; then
            write_metadata \
                "pyvalhalla_wheel" \
                "false" \
                "" \
                "Installed official pyvalhalla==${VALHALLA_VERSION} binary wheel matching Valhalla release tag ${VALHALLA_VERSION} (${VALHALLA_COMMIT})."
            echo "[OK] pyvalhalla==${VALHALLA_VERSION} wheel installed."
            return 0
        fi
    fi
    return 1
}

install_from_source() {
    local codename arch cache_tar
    codename="$(detect_ubuntu_codename)"
    arch="$(uname -m)"
    cache_tar=""
    if [ -n "$DRIVE_BIN_CACHE_DIR" ] && [ -d "$(dirname "$DRIVE_BIN_CACHE_DIR")" ]; then
        cache_tar="${DRIVE_BIN_CACHE_DIR}/valhalla-${VALHALLA_COMMIT:0:12}-${codename}-${arch}.tar.gz"
    fi

    # Install runtime shared libraries required even when restoring cached binaries.
    install_apt_packages \
        build-essential cmake git ninja-build pkg-config libtool \
        libboost-all-dev libprotobuf-dev protobuf-compiler \
        libsqlite3-dev libspatialite-dev libcurl4-openssl-dev \
        zlib1g-dev libgeos-dev libgeos++-dev rapidjson-dev liblz4-dev

    if [ -n "$cache_tar" ] && [ -f "$cache_tar" ]; then
        echo "[INFO] Restoring cached Valhalla binary tarball from Drive: $cache_tar"
        tar -xzf "$cache_tar" -C "$INSTALL_PREFIX"
        if command -v ldconfig >/dev/null 2>&1 && [ "$(id -u)" -eq 0 ]; then
            ldconfig
        fi
        export PATH="${INSTALL_PREFIX}/bin:${PATH}"
        write_metadata \
            "source_build_cached" \
            "true" \
            "$cache_tar" \
            "Restored prebuilt Valhalla commit ${VALHALLA_COMMIT} binaries from Google Drive cache."
        echo "[OK] Restored Valhalla from cache."
        return 0
    fi

    local src_dir="${WORK_ROOT}/valhalla-src"
    local build_dir="${WORK_ROOT}/valhalla-build"
    local stage_dir="${WORK_ROOT}/valhalla-stage"
    local jobs
    jobs="$(detect_safe_build_jobs)"

    echo "[INFO] Building Valhalla from source at commit ${VALHALLA_COMMIT} (jobs=${jobs})..."
    rm -rf "$src_dir" "$build_dir" "$stage_dir"
    git clone --filter=blob:none --no-checkout https://github.com/valhalla/valhalla.git "$src_dir"
    git -C "$src_dir" fetch --depth 1 origin "$VALHALLA_COMMIT"
    git -C "$src_dir" checkout --detach "$VALHALLA_COMMIT"
    git -C "$src_dir" submodule update --init --recursive --depth 1

    cmake -S "$src_dir" -B "$build_dir" -G Ninja \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX="$INSTALL_PREFIX" \
        -DENABLE_SERVICES=OFF \
        -DENABLE_HTTP=OFF \
        -DENABLE_PYTHON_BINDINGS=OFF \
        -DENABLE_TESTS=OFF \
        -DENABLE_BENCHMARKS=OFF \
        -DENABLE_GDAL=OFF \
        -DENABLE_CCACHE=OFF \
        -DENABLE_TOOLS=ON \
        -DENABLE_DATA_TOOLS=ON

    cmake --build "$build_dir" --parallel "$jobs" --target \
        valhalla_build_config \
        valhalla_build_tiles \
        valhalla_run_route \
        valhalla_build_extract

    # Install into a staging directory first so we can tar binaries cleanly for Drive reuse.
    DESTDIR="$stage_dir" cmake --install "$build_dir"
    cp -a "${stage_dir}${INSTALL_PREFIX}/." "${INSTALL_PREFIX}/"
    if command -v ldconfig >/dev/null 2>&1 && [ "$(id -u)" -eq 0 ]; then
        ldconfig
    fi
    export PATH="${INSTALL_PREFIX}/bin:${PATH}"

    local archived_tar=""
    if [ -n "$cache_tar" ]; then
        mkdir -p "$DRIVE_BIN_CACHE_DIR"
        local local_tar="${WORK_ROOT}/$(basename "$cache_tar")"
        tar -czf "$local_tar" -C "${stage_dir}${INSTALL_PREFIX}" .
        cp "$local_tar" "$cache_tar"
        rm -f "$local_tar"
        archived_tar="$cache_tar"
        echo "[INFO] Cached compiled Valhalla binaries to Drive: $cache_tar"
    fi

    write_metadata \
        "source_build" \
        "false" \
        "$archived_tar" \
        "Compiled Valhalla commit ${VALHALLA_COMMIT} from source with Ninja (jobs=${jobs}, ENABLE_SERVICES=OFF, ENABLE_TESTS=OFF)."
    echo "[OK] Built and installed Valhalla from source (${VALHALLA_COMMIT})."
}

if [ "$VALHALLA_INSTALL_MODE" = "wheel" ]; then
    try_install_wheel || {
        echo "[ERROR] Failed to install pyvalhalla==${VALHALLA_VERSION} binary wheel." >&2
        exit 1
    }
elif [ "$VALHALLA_INSTALL_MODE" = "source" ]; then
    install_from_source
else
    # auto mode: prefer existing tools -> pinned pyvalhalla wheel -> pinned git commit source build
    if command -v valhalla_build_tiles >/dev/null 2>&1 && command -v valhalla_run_route >/dev/null 2>&1; then
        echo "[INFO] Existing Valhalla CLI binaries detected on PATH."
        write_metadata \
            "existing_path" \
            "true" \
            "" \
            "Reused Valhalla binaries already present on PATH; verify reported version against pinned commit ${VALHALLA_COMMIT}."
    elif try_install_wheel; then
        :
    else
        echo "[WARN] pyvalhalla==${VALHALLA_VERSION} wheel unavailable on this Python/OS; falling back to source build."
        install_from_source
    fi
fi

echo "[DONE] Setup metadata written to: $META_OUT"
