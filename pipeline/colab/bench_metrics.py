#!/usr/bin/env python3
"""Metrics, provenance, Drive archiving, and report helpers for Colab Gate 0 benchmarks.

Standard-library-only module so unit tests run identically on macOS, Ubuntu CI, and Google Colab.
"""

from __future__ import annotations

import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import threading
import time
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Mapping, Sequence

SCHEMA_VERSION = 1

PINNED_VALHALLA_COMMIT = "e2f017b16080f49203de245a211b09efab09cf72"
PINNED_VALHALLA_VERSION = "3.6.3"
PINNED_VALHALLA_MOBILE_REF = "Rallista/valhalla-mobile 0.6.2"

# Geofabrik keeps Jan 1 yearly snapshots permanently (unlike daily snapshots which rotate out).
GEOFABRIK_SHIKOKU_SNAPSHOT_URL = (
    "https://download.geofabrik.de/asia/japan/shikoku/shikoku-260101.osm.pbf"
)
GEOFABRIK_SHIKOKU_MD5_URL = (
    "https://download.geofabrik.de/asia/japan/shikoku/shikoku-260101.osm.pbf.md5"
)

PREFECTURE_PRESETS: dict[str, dict[str, Any]] = {
    "kagawa": {
        "prefecture_name": "香川県 (Kagawa)",
        "source_name": "OpenStreetMap / Geofabrik Japan Shikoku permanent snapshot (2026-01-01)",
        "license": "ODbL 1.0 (© OpenStreetMap contributors)",
        "source_url": GEOFABRIK_SHIKOKU_SNAPSHOT_URL,
        "source_md5_url": GEOFABRIK_SHIKOKU_MD5_URL,
        "source_filename": "shikoku-260101.osm.pbf",
        "output_filename": "kagawa-260101.osm.pbf",
        # Fixed bounding box covering Kagawa Prefecture mainland + Shodoshima (min_lon,min_lat,max_lon,max_lat).
        "clip_bbox": "133.44,34.00,134.45,34.57",
        "default_od": {
            "origin": {"name": "高松駅 (Takamatsu Station)", "lat": 34.350781, "lon": 134.046472},
            "destination": {"name": "丸亀城 (Marugame Castle)", "lat": 34.286280, "lon": 133.800020},
        },
    },
    "shikoku": {
        "prefecture_name": "四国地方 4県 (Shikoku region, unclipped)",
        "source_name": "OpenStreetMap / Geofabrik Japan Shikoku permanent snapshot (2026-01-01)",
        "license": "ODbL 1.0 (© OpenStreetMap contributors)",
        "source_url": GEOFABRIK_SHIKOKU_SNAPSHOT_URL,
        "source_md5_url": GEOFABRIK_SHIKOKU_MD5_URL,
        "source_filename": "shikoku-260101.osm.pbf",
        "output_filename": "shikoku-260101.osm.pbf",
        "clip_bbox": "",
        "default_od": {
            "origin": {"name": "高松駅 (Takamatsu Station)", "lat": 34.350781, "lon": 134.046472},
            "destination": {"name": "丸亀城 (Marugame Castle)", "lat": 34.286280, "lon": 133.800020},
        },
    },
}

_GNU_MAX_RSS_RE = re.compile(r"Maximum resident set size \(kbytes\):\s*(\d+)")
_GNU_ELAPSED_RE = re.compile(r"Elapsed \(wall clock\) time \(h:mm:ss or m:ss\):\s*([0-9:.]+)")
_GNU_USER_RE = re.compile(r"User time \(seconds\):\s*([0-9.]+)")
_GNU_SYS_RE = re.compile(r"System time \(seconds\):\s*([0-9.]+)")
_GNU_EXIT_RE = re.compile(r"Exit status:\s*(-?\d+)")

_BSD_MAX_RSS_RE = re.compile(r"^\s*(\d+)\s+maximum resident set size\b", re.MULTILINE)
_BSD_TIMES_RE = re.compile(r"^\s*([0-9.]+)\s+real\s+([0-9.]+)\s+user\s+([0-9.]+)\s+sys\b", re.MULTILINE)

_TEXT_DISTANCE_KM_RE = re.compile(r"(?:Distance|Total distance|length)\s*[:=]\s*([0-9.]+)\s*(km|mi|m)\b", re.IGNORECASE)
_TEXT_DURATION_S_RE = re.compile(r"(?:Trip time|Duration|Total time)\s*[:=]\s*([0-9.]+)\s*(s|sec|seconds|min|m)\b", re.IGNORECASE)


@dataclass
class StageMeasurement:
    """Measured resource usage and archive output for one benchmark stage."""

    stage: str
    status: str  # "ok" | "failed" | "skipped"
    exit_code: int | None
    elapsed_s: float
    peak_rss_bytes: int | None
    local_temp_peak_bytes: int | None
    drive_archived_bytes: int = 0
    archive_path: str | None = None
    archive_sha256: str | None = None
    notes: str = ""
    details: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass
class DriveLayout:
    """Directory layout inside Google Drive (1 TB archive storage, never build scratch)."""

    root: Path

    @property
    def inputs_dir(self) -> Path:
        return self.root / "inputs"

    @property
    def cache_dir(self) -> Path:
        return self.root / "cache"

    def artifacts_dir(self, run_id: str) -> Path:
        return self.root / "artifacts" / run_id

    def logs_dir(self, run_id: str) -> Path:
        return self.root / "logs" / run_id

    def is_available(self) -> bool:
        """Return True only when the Drive mount root already exists and is writable."""
        posix = self.root.as_posix()
        # On Colab, Google Drive is mounted at /content/drive/MyDrive or /content/drive/Shareddrives.
        for colab_mount in ("/content/drive/MyDrive", "/content/drive/Shareddrives"):
            if posix == colab_mount or posix.startswith(colab_mount + "/"):
                mount_path = Path(colab_mount)
                return mount_path.is_dir() and os.access(mount_path, os.W_OK)
        if posix == "/content/drive" or posix.startswith("/content/drive/"):
            return False

        if self.root.exists():
            return self.root.is_dir() and os.access(self.root, os.W_OK)
        # For non-Colab paths, require the immediate parent directory to exist and be writable
        # so an unmounted multi-level path does not silently fall back to "/" or "/tmp".
        parent = self.root.parent
        if parent in {Path("/"), Path("/content")}:
            return False
        return parent.is_dir() and os.access(parent, os.W_OK)


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def default_run_id() -> str:
    return datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def bytes_to_mib(value: int | None) -> float | None:
    if value is None:
        return None
    return round(value / (1024 * 1024), 2)


def sha256_file(path: Path, chunk_size: int = 1024 * 1024) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(chunk_size)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def parse_elapsed_clock(clock_str: str) -> float:
    """Parse GNU time elapsed string ('h:mm:ss', 'm:ss.ss', or 'ss.ss') into seconds."""
    parts = clock_str.strip().split(":")
    if len(parts) == 1:
        return float(parts[0])
    if len(parts) == 2:
        return int(parts[0]) * 60 + float(parts[1])
    if len(parts) == 3:
        return int(parts[0]) * 3600 + int(parts[1]) * 60 + float(parts[2])
    raise ValueError(f"Unsupported elapsed clock format: {clock_str!r}")


def parse_gnu_time_v(text: str) -> dict[str, Any]:
    """Parse GNU `/usr/bin/time -v` stderr text into structured metrics."""
    metrics: dict[str, Any] = {"format": "gnu_time_v"}
    if match := _GNU_MAX_RSS_RE.search(text):
        metrics["peak_rss_kbytes"] = int(match.group(1))
        metrics["peak_rss_bytes"] = int(match.group(1)) * 1024
    if match := _GNU_ELAPSED_RE.search(text):
        metrics["elapsed_s"] = parse_elapsed_clock(match.group(1))
    if match := _GNU_USER_RE.search(text):
        metrics["user_s"] = float(match.group(1))
    if match := _GNU_SYS_RE.search(text):
        metrics["sys_s"] = float(match.group(1))
    if match := _GNU_EXIT_RE.search(text):
        metrics["exit_status"] = int(match.group(1))
    return metrics


def parse_bsd_time_l(text: str) -> dict[str, Any]:
    """Parse BSD/macOS `/usr/bin/time -l` stderr text into structured metrics."""
    metrics: dict[str, Any] = {"format": "bsd_time_l"}
    if match := _BSD_MAX_RSS_RE.search(text):
        # On macOS (Darwin), `ru_maxrss` is reported directly in bytes.
        metrics["peak_rss_bytes"] = int(match.group(1))
    if match := _BSD_TIMES_RE.search(text):
        metrics["elapsed_s"] = float(match.group(1))
        metrics["user_s"] = float(match.group(2))
        metrics["sys_s"] = float(match.group(3))
    return metrics


def parse_time_output(text: str) -> dict[str, Any]:
    """Parse either GNU `/usr/bin/time -v` or BSD `/usr/bin/time -l` output."""
    if "Maximum resident set size (kbytes):" in text or "Elapsed (wall clock) time" in text:
        return parse_gnu_time_v(text)
    if "maximum resident set size" in text:
        return parse_bsd_time_l(text)
    return {"format": "unknown"}


def directory_size_bytes(path: Path) -> int:
    """Return total logical byte size of regular files under `path` (non-following symlinks)."""
    if not path.exists():
        return 0
    if path.is_file() and not path.is_symlink():
        try:
            return path.stat().st_size
        except OSError:
            return 0
    total = 0
    stack: list[Path] = [path]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    try:
                        if entry.is_symlink():
                            continue
                        if entry.is_dir(follow_symlinks=False):
                            stack.append(Path(entry.path))
                        elif entry.is_file(follow_symlinks=False):
                            total += entry.stat(follow_symlinks=False).st_size
                    except OSError:
                        # Temp files may disappear mid-scan while a tool is running.
                        continue
        except OSError:
            continue
    return total


class DiskPeakMonitor:
    """Polls a local work directory in the background to capture peak temporary disk usage."""

    def __init__(self, watch_dir: Path, interval_s: float = 0.5) -> None:
        self.watch_dir = watch_dir
        self.interval_s = max(0.05, interval_s)
        self.peak_bytes = 0
        self.samples = 0
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    def sample_once(self) -> int:
        size = directory_size_bytes(self.watch_dir)
        self.samples += 1
        if size > self.peak_bytes:
            self.peak_bytes = size
        return size

    def _run(self) -> None:
        while not self._stop.is_set():
            self.sample_once()
            self._stop.wait(self.interval_s)

    def start(self) -> None:
        self.sample_once()
        self._thread = threading.Thread(target=self._run, name="disk-peak-monitor", daemon=True)
        self._thread.start()

    def stop(self) -> int:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=max(2.0, self.interval_s * 4))
        self.sample_once()
        return self.peak_bytes


def assert_local_workdir(work_dir: Path, drive_root: Path | None = None) -> None:
    """Refuse build scratch directories placed on Google Drive FUSE mounts."""
    resolved_work = work_dir.resolve()
    posix_work = resolved_work.as_posix()
    if posix_work == "/content/drive" or posix_work.startswith("/content/drive/"):
        raise ValueError(
            f"work_dir must be on local SSD (e.g. /content/...), not Google Drive mount: {work_dir}"
        )
    if drive_root is not None:
        resolved_drive = drive_root.resolve()
        if resolved_work == resolved_drive or resolved_drive in resolved_work.parents:
            raise ValueError(
                f"work_dir ({work_dir}) must not be inside drive_root ({drive_root})"
            )


def detect_time_wrapper() -> tuple[list[str], str] | None:
    """Return command prefix for GNU `/usr/bin/time -v` or BSD `/usr/bin/time -l`."""
    time_bin = Path("/usr/bin/time")
    if not time_bin.exists():
        found = shutil.which("time")
        if not found:
            return None
        time_bin = Path(found)

    system = platform.system()
    if system == "Linux":
        probe = subprocess.run(
            [str(time_bin), "-v", "true"],
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode == 0 and "Maximum resident set size" in probe.stderr:
            return ([str(time_bin), "-v"], "gnu_time_v")
    if system == "Darwin":
        probe = subprocess.run(
            [str(time_bin), "-l", "true"],
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode == 0 and "maximum resident set size" in probe.stderr:
            return ([str(time_bin), "-l"], "bsd_time_l")
    return None


def run_timed_command(
    cmd: Sequence[str],
    *,
    cwd: Path | None = None,
    env: Mapping[str, str] | None = None,
    watch_dir: Path | None = None,
    stdout_path: Path | None = None,
    stderr_path: Path | None = None,
    time_log_path: Path | None = None,
    poll_interval_s: float = 0.5,
) -> dict[str, Any]:
    """Execute a command while measuring wall time, peak RSS, and local temp disk peak."""
    wrapper = detect_time_wrapper()
    use_gnu_output_file = False
    full_cmd = list(cmd)
    effective_time_log = time_log_path

    if wrapper is not None:
        prefix, fmt = wrapper
        if fmt == "gnu_time_v" and effective_time_log is not None:
            effective_time_log.parent.mkdir(parents=True, exist_ok=True)
            full_cmd = [prefix[0], "-v", "-o", str(effective_time_log), *cmd]
            use_gnu_output_file = True
        else:
            full_cmd = [*prefix, *cmd]

    if stdout_path is not None:
        stdout_path.parent.mkdir(parents=True, exist_ok=True)
    if stderr_path is not None:
        stderr_path.parent.mkdir(parents=True, exist_ok=True)

    monitor = DiskPeakMonitor(watch_dir, interval_s=poll_interval_s) if watch_dir is not None else None
    t0 = time.monotonic()
    if monitor is not None:
        monitor.start()
    try:
        proc = subprocess.run(
            full_cmd,
            cwd=str(cwd) if cwd is not None else None,
            env=dict(env) if env is not None else None,
            capture_output=True,
            text=True,
            check=False,
        )
    finally:
        local_peak = monitor.stop() if monitor is not None else None
    elapsed_wall = round(time.monotonic() - t0, 3)

    if stdout_path is not None:
        stdout_path.write_text(proc.stdout, encoding="utf-8")
    if stderr_path is not None:
        stderr_path.write_text(proc.stderr, encoding="utf-8")

    time_text = ""
    if use_gnu_output_file and effective_time_log is not None and effective_time_log.exists():
        time_text = effective_time_log.read_text(encoding="utf-8", errors="replace")
    else:
        time_text = proc.stderr
        if effective_time_log is not None:
            effective_time_log.parent.mkdir(parents=True, exist_ok=True)
            effective_time_log.write_text(time_text, encoding="utf-8")

    parsed_time = parse_time_output(time_text)
    return {
        "command": list(cmd),
        "exit_code": proc.returncode,
        "elapsed_s": elapsed_wall,
        "peak_rss_bytes": parsed_time.get("peak_rss_bytes"),
        "local_temp_peak_bytes": local_peak,
        "time_metrics": parsed_time,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def archive_paths_to_tar(
    sources: Sequence[Path],
    tar_path: Path,
    *,
    compression: str = "none",
    base_dir: Path | None = None,
) -> tuple[int, str]:
    """Bundle files/directories into a `.tar` (or `.tar.gz`) archive and return (bytes, sha256)."""
    if compression not in {"none", "gzip"}:
        raise ValueError(f"Unsupported tar compression: {compression!r}")
    mode = "w" if compression == "none" else "w:gz"
    tar_path.parent.mkdir(parents=True, exist_ok=True)

    with tarfile.open(tar_path, mode) as tf:
        for src in sources:
            if not src.exists():
                raise FileNotFoundError(f"Archive source does not exist: {src}")
            if base_dir is not None:
                try:
                    arcname = src.resolve().relative_to(base_dir.resolve()).as_posix()
                except ValueError:
                    arcname = src.name
            else:
                arcname = src.name
            tf.add(src, arcname=arcname, recursive=True)

    size_bytes = tar_path.stat().st_size
    return size_bytes, sha256_file(tar_path)


def copy_file_to_drive(src: Path, dst: Path) -> tuple[int, str]:
    """Copy a local file to Google Drive archive path and return (bytes, sha256)."""
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp_dst = dst.with_name(f".{dst.name}.tmp")
    shutil.copy2(src, tmp_dst)
    try:
        os.replace(tmp_dst, dst)
    except OSError:
        # Fallback if FUSE rename behaves inconsistently.
        shutil.copy2(tmp_dst, dst)
        tmp_dst.unlink(missing_ok=True)
    return dst.stat().st_size, sha256_file(src)


def _run_version_probe(cmd: Sequence[str], timeout_s: float = 5.0) -> str | None:
    if not shutil.which(cmd[0]):
        return None
    try:
        proc = subprocess.run(
            list(cmd),
            capture_output=True,
            text=True,
            timeout=timeout_s,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    output = (proc.stdout or proc.stderr or "").strip()
    if not output:
        return None
    return output.splitlines()[0].strip()


def _detect_total_ram_bytes() -> int | None:
    meminfo = Path("/proc/meminfo")
    if meminfo.exists():
        try:
            for line in meminfo.read_text(encoding="utf-8").splitlines():
                if line.startswith("MemTotal:"):
                    parts = line.split()
                    if len(parts) >= 2:
                        return int(parts[1]) * 1024
        except (OSError, ValueError):
            pass
    if platform.system() == "Darwin":
        out = _run_version_probe(["sysctl", "-n", "hw.memsize"])
        if out and out.isdigit():
            return int(out)
    return None


def _detect_os_release() -> dict[str, str]:
    info: dict[str, str] = {
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
        "platform": platform.platform(),
    }
    os_release = Path("/etc/os-release")
    if os_release.exists():
        try:
            for line in os_release.read_text(encoding="utf-8").splitlines():
                if "=" not in line or line.startswith("#"):
                    continue
                k, v = line.split("=", 1)
                if k in {"PRETTY_NAME", "VERSION_ID", "VERSION_CODENAME", "ID"}:
                    info[k.lower()] = v.strip().strip('"')
        except OSError:
            pass
    return info


def _detect_docker_status() -> dict[str, Any]:
    docker_bin = shutil.which("docker")
    if not docker_bin:
        return {"available": False, "reason": "docker binary not found"}
    try:
        proc = subprocess.run(
            [docker_bin, "info", "--format", "{{.ServerVersion}}"],
            capture_output=True,
            text=True,
            timeout=5.0,
            check=False,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return {"available": True, "server_version": proc.stdout.strip()}
        reason = (proc.stderr or proc.stdout or f"exit {proc.returncode}").strip().splitlines()[0]
        return {"available": False, "reason": reason}
    except (OSError, subprocess.SubprocessError) as exc:
        return {"available": False, "reason": str(exc)}


def _detect_dpkg_versions(packages: Sequence[str]) -> dict[str, str]:
    if not shutil.which("dpkg-query"):
        return {}
    versions: dict[str, str] = {}
    for pkg in packages:
        try:
            proc = subprocess.run(
                ["dpkg-query", "-W", "-f=${Version}", pkg],
                capture_output=True,
                text=True,
                timeout=3.0,
                check=False,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                versions[pkg] = proc.stdout.strip()
        except (OSError, subprocess.SubprocessError):
            continue
    return versions


def collect_environment_info(
    work_dir: Path,
    *,
    valhalla_meta: Mapping[str, Any] | None = None,
    planetiler_jar: Path | None = None,
) -> dict[str, Any]:
    """Capture OS, CPU, RAM, local disk free space, Docker status, and tool versions."""
    probe_dir = work_dir if work_dir.exists() else work_dir.parent
    while not probe_dir.exists() and probe_dir != probe_dir.parent:
        probe_dir = probe_dir.parent
    disk = shutil.disk_usage(probe_dir)
    total_ram = _detect_total_ram_bytes()

    pyvalhalla_version: str | None = None
    try:
        import importlib.metadata as importlib_metadata

        pyvalhalla_version = importlib_metadata.version("pyvalhalla")
    except Exception:
        pyvalhalla_version = None

    tools: dict[str, Any] = {
        "python": sys.version.split()[0],
        "valhalla_build_tiles": _run_version_probe(["valhalla_build_tiles", "--version"]),
        "valhalla_run_route": _run_version_probe(["valhalla_run_route", "--version"]),
        "pyvalhalla": pyvalhalla_version,
        "osmium": _run_version_probe(["osmium", "--version"]),
        "cmake": _run_version_probe(["cmake", "--version"]),
        "ninja": _run_version_probe(["ninja", "--version"]),
        "g++": _run_version_probe(["g++", "--version"]),
        "java": _run_version_probe(["java", "-version"]),
        "planetiler_jar": str(planetiler_jar) if planetiler_jar is not None else None,
        "planetiler_sha256": (
            sha256_file(planetiler_jar)
            if planetiler_jar is not None and planetiler_jar.is_file()
            else None
        ),
    }
    if valhalla_meta:
        tools["valhalla_setup"] = dict(valhalla_meta)

    key_dpkg = _detect_dpkg_versions(
        [
            "osmium-tool",
            "time",
            "cmake",
            "ninja-build",
            "libboost-dev",
            "libprotobuf-dev",
            "libgeos-dev",
            "libspatialite-dev",
            "liblz4-dev",
        ]
    )

    return {
        "captured_at_utc": utc_now_iso(),
        "os": _detect_os_release(),
        "cpu_count": os.cpu_count(),
        "ram_total_bytes": total_ram,
        "ram_total_gib": round(total_ram / (1024**3), 2) if total_ram is not None else None,
        "work_dir": str(work_dir),
        "work_disk_total_bytes": disk.total,
        "work_disk_free_bytes": disk.free,
        "work_disk_free_gib": round(disk.free / (1024**3), 2),
        "docker": _detect_docker_status(),
        "tools": tools,
        "dpkg_packages": key_dpkg,
    }


def parse_route_summary(raw_text: str) -> dict[str, Any]:
    """Extract summary fields from Valhalla JSON (`Actor`/`valhalla_run_route`) or text output."""
    text = raw_text.strip()
    if not text:
        return {"parsed": False}

    # Try full JSON or the last JSON object emitted after Valhalla log lines.
    json_candidates = [text]
    first_brace = text.find("{")
    last_brace = text.rfind("}")
    if first_brace != -1 and last_brace > first_brace:
        json_candidates.append(text[first_brace : last_brace + 1])

    for candidate in json_candidates:
        try:
            payload = json.loads(candidate)
        except json.JSONDecodeError:
            continue
        if isinstance(payload, dict):
            trip = payload.get("trip") if isinstance(payload.get("trip"), dict) else payload
            summary = trip.get("summary") if isinstance(trip.get("summary"), dict) else None
            legs = trip.get("legs") if isinstance(trip.get("legs"), list) else []
            if summary is not None:
                maneuvers = sum(
                    len(leg.get("maneuvers", []))
                    for leg in legs
                    if isinstance(leg, dict) and isinstance(leg.get("maneuvers"), list)
                )
                return {
                    "parsed": True,
                    "format": "json",
                    "status": trip.get("status"),
                    "status_message": trip.get("status_message"),
                    "units": trip.get("units", "kilometers"),
                    "length": summary.get("length"),
                    "time_s": summary.get("time"),
                    "leg_count": len(legs),
                    "maneuver_count": maneuvers,
                }

    # Fallback: parse text output from `valhalla_run_route`.
    result: dict[str, Any] = {"parsed": False, "format": "text"}
    if dist := _TEXT_DISTANCE_KM_RE.search(text):
        result["parsed"] = True
        result["length"] = float(dist.group(1))
        result["units"] = dist.group(2)
    if dur := _TEXT_DURATION_S_RE.search(text):
        result["parsed"] = True
        value = float(dur.group(1))
        unit = dur.group(2).lower()
        result["time_s"] = value * 60.0 if unit in {"min", "m"} else value
    return result


def build_report(
    *,
    run_id: str,
    dry_run: bool,
    environment: Mapping[str, Any],
    input_pbf: Mapping[str, Any],
    valhalla_info: Mapping[str, Any],
    route_info: Mapping[str, Any],
    drive_info: Mapping[str, Any],
    stages: Sequence[StageMeasurement],
    artifacts: Sequence[Mapping[str, Any]],
) -> dict[str, Any]:
    """Assemble the canonical JSON report matching docs/specs/02-architecture-and-stack.md §3.4."""
    stage_dicts = [s.to_dict() for s in stages]
    total_elapsed_s = round(sum(s.elapsed_s for s in stages), 3)
    max_rss = max((s.peak_rss_bytes for s in stages if s.peak_rss_bytes is not None), default=None)
    max_local_temp = max(
        (s.local_temp_peak_bytes for s in stages if s.local_temp_peak_bytes is not None),
        default=None,
    )
    total_drive_archived = sum(s.drive_archived_bytes for s in stages)

    return {
        "schema_version": SCHEMA_VERSION,
        "report_type": "gate0_colab_one_prefecture_benchmark",
        "run_id": run_id,
        "generated_at_utc": utc_now_iso(),
        "dry_run": dry_run,
        "spec_reference": "docs/specs/02-architecture-and-stack.md#3.4",
        "environment": dict(environment),
        "input_pbf": dict(input_pbf),
        "valhalla": dict(valhalla_info),
        "route_smoke": dict(route_info),
        "drive_storage": dict(drive_info),
        "stages": stage_dicts,
        "summary": {
            "total_elapsed_s": total_elapsed_s,
            "max_peak_rss_bytes": max_rss,
            "max_peak_rss_mib": bytes_to_mib(max_rss),
            "max_local_temp_peak_bytes": max_local_temp,
            "max_local_temp_peak_mib": bytes_to_mib(max_local_temp),
            "total_drive_archived_bytes": total_drive_archived,
            "total_drive_archived_mib": bytes_to_mib(total_drive_archived),
            "all_executed_stages_ok": all(s.status in {"ok", "skipped"} for s in stages),
        },
        "artifacts": [dict(a) for a in artifacts],
    }


def _fmt_mib(value: int | None) -> str:
    if value is None:
        return "-"
    return f"{value / (1024 * 1024):.2f}"


def render_markdown_report(report: Mapping[str, Any]) -> str:
    """Render a human-readable Markdown summary with separated local temp peak and Drive archive columns."""
    env = report.get("environment", {})
    os_info = env.get("os", {})
    docker = env.get("docker", {})
    pbf = report.get("input_pbf", {})
    valhalla = report.get("valhalla", {})
    route = report.get("route_smoke", {})
    drive = report.get("drive_storage", {})
    summary = report.get("summary", {})

    lines: list[str] = [
        f"# Gate 0 Day 1: 1県ビルド＆実測レポート (`{report.get('run_id', '-')}`)",
        "",
        f"- **生成時刻 (UTC)**: `{report.get('generated_at_utc', '-')}`",
        f"- **モード**: `{'dry-run' if report.get('dry_run') else 'measured'}`",
        f"- **参照仕様**: `{report.get('spec_reference', 'docs/specs/02-architecture-and-stack.md#3.4')}`",
        "",
        "## 1. 実行環境・ツール版（Docker 代替の再現記録）",
        "",
        f"- **OS**: `{os_info.get('pretty_name') or os_info.get('platform') or '-'}` (`{os_info.get('machine', '-')}`)",
        f"- **CPU / RAM**: `{env.get('cpu_count', '-')}` cores / `{env.get('ram_total_gib', '-')}` GiB",
        f"- **ローカル作業領域**: `{env.get('work_dir', '-')}`（空き `{env.get('work_disk_free_gib', '-')}` GiB）",
        f"- **Docker 可否**: `{docker.get('available', False)}`（{docker.get('server_version') or docker.get('reason') or '-'}）",
        f"- **Valhalla**: method=`{valhalla.get('install_method', '-')}`, commit=`{valhalla.get('commit', '-')}`, version=`{valhalla.get('version', '-')}`（基準: `{valhalla.get('pinned_mobile_ref', PINNED_VALHALLA_MOBILE_REF)}`）",
        f"- **Google Drive 退避**: enabled=`{drive.get('enabled', False)}`, available=`{drive.get('available', False)}`, root=`{drive.get('root') or '-'}`",
        "",
        "## 2. 入力 PBF と固定経路",
        "",
        f"- **対象地域**: {pbf.get('prefecture_name', '-')}",
        f"- **出典**: {pbf.get('source_name', '-')} / `{pbf.get('source_url', '-')}`（ライセンス: {pbf.get('license', '-')}）",
        f"- **元 PBF SHA-256**: `{pbf.get('source_sha256') or '-'}`",
        f"- **切り出し BBOX**: `{pbf.get('clip_bbox') or 'なし（元PBFをそのまま使用）'}`",
        f"- **作業 PBF SHA-256**: `{pbf.get('working_sha256') or '-'}`（`{_fmt_mib(pbf.get('working_bytes'))}` MiB）",
        f"- **固定経路 OD**: {route.get('origin', {}).get('name', '-')} (`{route.get('origin', {}).get('lat', '-')}, {route.get('origin', {}).get('lon', '-')}`) → {route.get('destination', {}).get('name', '-')} (`{route.get('destination', {}).get('lat', '-')}, {route.get('destination', {}).get('lon', '-')}`)",
        f"- **経路結果**: status=`{route.get('status', '-')}`, length=`{route.get('summary', {}).get('length', '-')}` {route.get('summary', {}).get('units', '')}, time_s=`{route.get('summary', {}).get('time_s', '-')}`, maneuvers=`{route.get('summary', {}).get('maneuver_count', '-')}`",
        "",
        "## 3. 工程別の実測表（ローカル一時領域ピークと Drive 退避量を分離記録）",
        "",
        "| 工程 | 状態 | 所要時間 (s) | ピーク RSS (MiB) | ローカル一時領域ピーク (MiB) | Drive 退避量 (MiB) | 成果物 SHA-256 (先頭12桁) | 備考 |",
        "|---|---|---:|---:|---:|---:|---|---|",
    ]

    for stage in report.get("stages", []):
        sha_short = (stage.get("archive_sha256") or "-")[:12]
        notes = str(stage.get("notes") or "-").replace("|", "\\|")
        lines.append(
            f"| `{stage['stage']}` | `{stage['status']}` | {stage['elapsed_s']:.2f} "
            f"| {_fmt_mib(stage.get('peak_rss_bytes'))} "
            f"| {_fmt_mib(stage.get('local_temp_peak_bytes'))} "
            f"| {_fmt_mib(stage.get('drive_archived_bytes'))} "
            f"| `{sha_short}` | {notes} |"
        )

    lines.extend(
        [
            "",
            "### 集計サマリー",
            "",
            f"- **合計所要時間**: `{summary.get('total_elapsed_s', 0):.2f}` s",
            f"- **全工程最大ピーク RSS**: `{_fmt_mib(summary.get('max_peak_rss_bytes'))}` MiB",
            f"- **ローカル一時領域の最大ピーク**: `{_fmt_mib(summary.get('max_local_temp_peak_bytes'))}` MiB",
            f"- **Drive 退避合計量（工程成果物＋入力PBF）**: `{_fmt_mib(summary.get('total_drive_archived_bytes'))}` MiB",
            f"- **Drive ログ退避量 (`logs/`)**: `{_fmt_mib(drive.get('logs_archived_bytes'))}` MiB",
            "",
            "## 4. 出力成果物 SHA-256 一覧",
            "",
            "| 種別 | パス | サイズ (MiB) | SHA-256 |",
            "|---|---|---:|---|",
        ]
    )

    artifacts = report.get("artifacts", [])
    if artifacts:
        for art in artifacts:
            lines.append(
                f"| `{art.get('kind', '-')}` | `{art.get('path', '-')}` "
                f"| {_fmt_mib(art.get('bytes'))} | `{art.get('sha256', '-')}` |"
            )
    else:
        lines.append("| `-` | `-` | `-` | `-` |")

    lines.append("")
    return "\n".join(lines)
