#!/usr/bin/env python3
"""Gate 0 Day 1: 1-prefecture Valhalla tile build & benchmark runner for Google Colab.

Runs all build scratch work on local SSD (e.g. `/content/...`), measures per-stage elapsed time,
peak RSS (`/usr/bin/time -v`), local temporary disk peak, and Google Drive archived bytes
separately, and emits JSON + Markdown reports conforming to `docs/specs/02-architecture-and-stack.md` §3.4.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
import time
import urllib.request
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from bench_metrics import (  # noqa: E402
    PINNED_VALHALLA_COMMIT,
    PINNED_VALHALLA_MOBILE_REF,
    PINNED_VALHALLA_VERSION,
    PREFECTURE_PRESETS,
    DiskPeakMonitor,
    DriveLayout,
    StageMeasurement,
    archive_paths_to_tar,
    assert_local_workdir,
    build_report,
    collect_environment_info,
    copy_file_to_drive,
    default_run_id,
    directory_size_bytes,
    parse_route_summary,
    render_markdown_report,
    run_timed_command,
    sha256_file,
)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run Gate 0 Day 1 one-prefecture Valhalla build & resource benchmark."
    )
    parser.add_argument(
        "--preset",
        choices=sorted(PREFECTURE_PRESETS.keys()),
        default="kagawa",
        help="Built-in prefecture/region preset (default: kagawa).",
    )
    parser.add_argument("--pbf-url", default="", help="Override input PBF download URL.")
    parser.add_argument("--pbf-path", default="", help="Use an existing local PBF path instead of downloading.")
    parser.add_argument("--pbf-name", default="", help="Override working PBF filename.")
    parser.add_argument(
        "--clip-bbox",
        default=None,
        help="Optional osmium bounding box 'min_lon,min_lat,max_lon,max_lat'. Pass '' to disable clipping.",
    )
    parser.add_argument(
        "--work-dir",
        type=Path,
        default=Path("/content/slmorllm-gate0"),
        help="Local SSD scratch directory (must NOT be on Google Drive).",
    )
    parser.add_argument(
        "--drive-root",
        default="",
        help="Google Drive archive root (e.g. /content/drive/MyDrive/SLMorLLM/gate0-colab). Skipped if unavailable.",
    )
    parser.add_argument("--run-id", default="", help="Run identifier (default: UTC timestamp).")
    parser.add_argument(
        "--valhalla-install-mode",
        choices=["auto", "wheel", "source", "skip"],
        default="auto",
        help="How to prepare Valhalla (default: auto).",
    )
    parser.add_argument("--valhalla-commit", default=PINNED_VALHALLA_COMMIT)
    parser.add_argument("--valhalla-version", default=PINNED_VALHALLA_VERSION)
    parser.add_argument("--origin-lat", type=float, default=None)
    parser.add_argument("--origin-lon", type=float, default=None)
    parser.add_argument("--origin-name", default=None)
    parser.add_argument("--dest-lat", type=float, default=None)
    parser.add_argument("--dest-lon", type=float, default=None)
    parser.add_argument("--dest-name", default=None)
    parser.add_argument("--concurrency", type=int, default=max(1, min(os.cpu_count() or 2, 4)))
    parser.add_argument(
        "--tar-compression",
        choices=["none", "gzip"],
        default="none",
        help="Tar archive compression for Drive checkpoints (default: none for fast CPU bundling).",
    )
    parser.add_argument(
        "--cleanup-local",
        action="store_true",
        help="Remove local intermediate build/tile directories after Drive archiving succeeds.",
    )
    parser.add_argument(
        "--force-cleanup-local",
        action="store_true",
        help="Remove local intermediate directories even when Drive archiving is unavailable.",
    )
    parser.add_argument(
        "--planetiler-jar",
        default="",
        help="Optional path to planetiler.jar to also benchmark PMTiles generation.",
    )
    parser.add_argument(
        "--poll-interval-s",
        type=float,
        default=0.5,
        help="Disk peak monitor polling interval in seconds (default: 0.5).",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate configuration and emit a dry-run report without downloading or running Valhalla.",
    )
    return parser.parse_args(argv)


def _download_file(url: str, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp_dst = dst.with_name(f".{dst.name}.part")
    req = urllib.request.Request(
        url,
        headers={"User-Agent": "SLMorLLM-Gate0-ColabBench/1.0 (+https://github.com/CREME-aya/LLM-Map)"},
    )
    with urllib.request.urlopen(req, timeout=180) as resp, tmp_dst.open("wb") as out:
        shutil.copyfileobj(resp, out, length=1024 * 1024)
    os.replace(tmp_dst, dst)


def _tar_suffix(compression: str) -> str:
    return ".tar.gz" if compression == "gzip" else ".tar"


def _archive_to_drive_if_available(
    local_tar: Path,
    drive_layout: DriveLayout | None,
    drive_available: bool,
    run_id: str,
) -> tuple[int, str, str]:
    """Copy a local tar bundle to Drive artifacts dir if mounted, returning (archived_bytes, path, sha256)."""
    sha = sha256_file(local_tar)
    if drive_available and drive_layout is not None:
        dst = drive_layout.artifacts_dir(run_id) / local_tar.name
        archived_bytes, _ = copy_file_to_drive(local_tar, dst)
        return archived_bytes, str(dst), sha
    return 0, str(local_tar), sha


def _generate_valhalla_config(
    tile_dir: Path,
    config_path: Path,
    concurrency: int,
    logs_dir: Path,
    poll_interval_s: float,
) -> dict[str, Any]:
    """Generate a Valhalla JSON config pointing strictly to local SSD `tile_dir`."""
    config_bin = shutil.which("valhalla_build_config")
    if config_bin:
        cmd = [config_bin]
    else:
        cmd = [
            sys.executable,
            "-c",
            "import json, valhalla; print(json.dumps(valhalla.get_config()))",
        ]

    res = run_timed_command(
        cmd,
        stdout_path=logs_dir / "valhalla_build_config.stdout.log",
        stderr_path=logs_dir / "valhalla_build_config.stderr.log",
        time_log_path=logs_dir / "valhalla_build_config.time.log",
        poll_interval_s=poll_interval_s,
    )
    if res["exit_code"] != 0:
        raise RuntimeError(
            f"Failed to generate Valhalla config (exit={res['exit_code']}): {res['stderr'].strip()}"
        )

    cfg = json.loads(res["stdout"])
    mjolnir = cfg.setdefault("mjolnir", {})
    mjolnir["tile_dir"] = str(tile_dir)
    mjolnir["tile_extract"] = ""
    mjolnir["traffic_extract"] = ""
    mjolnir["concurrency"] = int(concurrency)
    mjolnir.setdefault("logging", {})["type"] = "std_out"

    config_path.parent.mkdir(parents=True, exist_ok=True)
    config_path.write_text(json.dumps(cfg, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return res


def _build_tiles_command(config_path: Path, pbf_path: Path) -> list[str]:
    tiles_bin = shutil.which("valhalla_build_tiles")
    if tiles_bin:
        return [tiles_bin, "-c", str(config_path), str(pbf_path)]
    return [sys.executable, "-m", "valhalla", "valhalla_build_tiles", "-c", str(config_path), str(pbf_path)]


def _build_route_command(config_path: Path, req_path: Path, req_json_str: str) -> tuple[list[str], str]:
    route_bin = shutil.which("valhalla_run_route")
    if route_bin:
        return ([route_bin, "-c", str(config_path), "-j", req_json_str], "valhalla_run_route")
    # Fallback to pyvalhalla Actor in a child Python process so `/usr/bin/time -v` still captures RSS.
    py_snippet = (
        "import json, sys, valhalla; "
        "actor = valhalla.Actor(sys.argv[1]); "
        "req = json.loads(open(sys.argv[2], encoding='utf-8').read()); "
        "print(json.dumps(actor.route(req), ensure_ascii=False))"
    )
    return ([sys.executable, "-c", py_snippet, str(config_path), str(req_path)], "pyvalhalla_actor")


def stage_fetch_pbf(
    *,
    preset: dict[str, Any],
    args: argparse.Namespace,
    pbf_stage_dir: Path,
    logs_dir: Path,
    drive_layout: DriveLayout | None,
    drive_available: bool,
) -> tuple[StageMeasurement, dict[str, Any], Path | None, list[dict[str, Any]]]:
    pbf_stage_dir.mkdir(parents=True, exist_ok=True)
    source_url = args.pbf_url or preset["source_url"]
    source_filename = Path(source_url).name if args.pbf_url else preset["source_filename"]
    clip_bbox = preset["clip_bbox"] if args.clip_bbox is None else args.clip_bbox.strip()
    working_filename = args.pbf_name or (
        preset["output_filename"]
        if clip_bbox
        else (Path(args.pbf_path).name if args.pbf_path else source_filename)
    )

    pbf_info: dict[str, Any] = {
        "preset": args.preset,
        "prefecture_name": preset["prefecture_name"],
        "source_name": preset["source_name"],
        "license": preset["license"],
        "source_url": str(args.pbf_path) if args.pbf_path else source_url,
        "clip_bbox": clip_bbox or None,
        "source_sha256": None,
        "working_sha256": None,
        "working_bytes": None,
        "reused_from_drive": False,
        "local_path": str(pbf_stage_dir / working_filename),
        "drive_input_path": None,
    }
    artifacts: list[dict[str, Any]] = []

    if args.dry_run:
        return (
            StageMeasurement(
                stage="fetch_pbf",
                status="skipped",
                exit_code=0,
                elapsed_s=0.0,
                peak_rss_bytes=None,
                local_temp_peak_bytes=0,
                drive_archived_bytes=0,
                notes="dry-run",
            ),
            pbf_info,
            None,
            artifacts,
        )

    monitor = DiskPeakMonitor(pbf_stage_dir, interval_s=args.poll_interval_s)
    monitor.start()
    t0 = time.monotonic()
    peak_rss: int | None = None
    drive_archived_bytes = 0
    archive_path: str | None = None
    notes_parts: list[str] = []

    try:
        local_working_pbf = pbf_stage_dir / working_filename
        drive_working_pbf = drive_layout.inputs_dir / working_filename if drive_layout else None
        drive_source_pbf = drive_layout.inputs_dir / source_filename if drive_layout else None

        if args.pbf_path:
            src_local = Path(args.pbf_path).resolve()
            if not src_local.is_file():
                raise FileNotFoundError(f"Specified --pbf-path not found: {src_local}")
            pbf_info["source_sha256"] = sha256_file(src_local)
            if clip_bbox:
                raw_copy = pbf_stage_dir / f"source-{src_local.name}"
                shutil.copy2(src_local, raw_copy)
                osmium_bin = shutil.which("osmium")
                if not osmium_bin:
                    raise RuntimeError("osmium not found on PATH; install osmium-tool or pass --clip-bbox ''")
                clip_res = run_timed_command(
                    [osmium_bin, "extract", "--bbox", clip_bbox, "--overwrite", "-o", str(local_working_pbf), str(raw_copy)],
                    watch_dir=pbf_stage_dir,
                    stdout_path=logs_dir / "fetch_pbf_clip.stdout.log",
                    stderr_path=logs_dir / "fetch_pbf_clip.stderr.log",
                    time_log_path=logs_dir / "fetch_pbf_clip.time.log",
                    poll_interval_s=args.poll_interval_s,
                )
                peak_rss = clip_res["peak_rss_bytes"]
                if clip_res["exit_code"] != 0:
                    raise RuntimeError(f"osmium extract failed (exit={clip_res['exit_code']})")
                notes_parts.append(f"local PBF clipped with bbox={clip_bbox}")
            else:
                shutil.copy2(src_local, local_working_pbf)
                notes_parts.append("copied from --pbf-path")
        elif drive_available and drive_working_pbf is not None and drive_working_pbf.is_file():
            shutil.copy2(drive_working_pbf, local_working_pbf)
            pbf_info["reused_from_drive"] = True
            pbf_info["drive_input_path"] = str(drive_working_pbf)
            archive_path = str(drive_working_pbf)
            notes_parts.append("reused cached working PBF from Drive inputs/")
        else:
            local_source_pbf = pbf_stage_dir / source_filename
            if drive_available and drive_source_pbf is not None and drive_source_pbf.is_file():
                shutil.copy2(drive_source_pbf, local_source_pbf)
                pbf_info["reused_from_drive"] = True
                notes_parts.append("reused cached source PBF from Drive inputs/")
            else:
                _download_file(source_url, local_source_pbf)
                notes_parts.append(f"downloaded {source_filename}")
                if drive_available and drive_source_pbf is not None:
                    copied_bytes, src_sha = copy_file_to_drive(local_source_pbf, drive_source_pbf)
                    drive_archived_bytes += copied_bytes
                    pbf_info["source_sha256"] = src_sha
                    artifacts.append(
                        {
                            "kind": "input_source_pbf",
                            "path": str(drive_source_pbf),
                            "bytes": copied_bytes,
                            "sha256": src_sha,
                        }
                    )

            if pbf_info["source_sha256"] is None:
                pbf_info["source_sha256"] = sha256_file(local_source_pbf)

            if clip_bbox:
                osmium_bin = shutil.which("osmium")
                if not osmium_bin:
                    raise RuntimeError(
                        "osmium not found on PATH; run setup_valhalla.sh first or pass --clip-bbox ''"
                    )
                clip_res = run_timed_command(
                    [
                        osmium_bin,
                        "extract",
                        "--bbox",
                        clip_bbox,
                        "--overwrite",
                        "-o",
                        str(local_working_pbf),
                        str(local_source_pbf),
                    ],
                    watch_dir=pbf_stage_dir,
                    stdout_path=logs_dir / "fetch_pbf_clip.stdout.log",
                    stderr_path=logs_dir / "fetch_pbf_clip.stderr.log",
                    time_log_path=logs_dir / "fetch_pbf_clip.time.log",
                    poll_interval_s=args.poll_interval_s,
                )
                peak_rss = clip_res["peak_rss_bytes"]
                if clip_res["exit_code"] != 0:
                    raise RuntimeError(f"osmium extract failed (exit={clip_res['exit_code']})")
                notes_parts.append(f"clipped to bbox={clip_bbox}")
            elif local_source_pbf != local_working_pbf:
                shutil.copy2(local_source_pbf, local_working_pbf)

        working_sha = sha256_file(local_working_pbf)
        working_bytes = local_working_pbf.stat().st_size
        pbf_info["working_sha256"] = working_sha
        pbf_info["working_bytes"] = working_bytes
        if pbf_info["source_sha256"] is None:
            pbf_info["source_sha256"] = working_sha

        # Archive working PBF to Drive inputs/ if not already there.
        if drive_available and drive_working_pbf is not None and not drive_working_pbf.is_file():
            copied_bytes, _ = copy_file_to_drive(local_working_pbf, drive_working_pbf)
            drive_archived_bytes += copied_bytes
            pbf_info["drive_input_path"] = str(drive_working_pbf)
            archive_path = str(drive_working_pbf)
            notes_parts.append("cached working PBF to Drive inputs/")

        artifacts.append(
            {
                "kind": "input_working_pbf",
                "path": pbf_info["drive_input_path"] or str(local_working_pbf),
                "bytes": working_bytes,
                "sha256": working_sha,
            }
        )

        local_peak = monitor.stop()
        elapsed_s = round(time.monotonic() - t0, 3)
        return (
            StageMeasurement(
                stage="fetch_pbf",
                status="ok",
                exit_code=0,
                elapsed_s=elapsed_s,
                peak_rss_bytes=peak_rss,
                local_temp_peak_bytes=local_peak,
                drive_archived_bytes=drive_archived_bytes,
                archive_path=archive_path,
                archive_sha256=working_sha,
                notes="; ".join(notes_parts),
                details={"reused_from_drive": pbf_info["reused_from_drive"]},
            ),
            pbf_info,
            local_working_pbf,
            artifacts,
        )
    except Exception as exc:
        local_peak = monitor.stop()
        elapsed_s = round(time.monotonic() - t0, 3)
        return (
            StageMeasurement(
                stage="fetch_pbf",
                status="failed",
                exit_code=1,
                elapsed_s=elapsed_s,
                peak_rss_bytes=peak_rss,
                local_temp_peak_bytes=local_peak,
                drive_archived_bytes=drive_archived_bytes,
                notes=str(exc),
            ),
            pbf_info,
            None,
            artifacts,
        )


def stage_setup_valhalla(
    *,
    args: argparse.Namespace,
    work_dir: Path,
    logs_dir: Path,
    drive_layout: DriveLayout | None,
    drive_available: bool,
) -> tuple[StageMeasurement, dict[str, Any]]:
    meta_out = work_dir / "valhalla_setup_meta.json"
    valhalla_info: dict[str, Any] = {
        "install_method": args.valhalla_install_mode,
        "commit": args.valhalla_commit,
        "version": args.valhalla_version,
        "pinned_mobile_ref": PINNED_VALHALLA_MOBILE_REF,
        "cache_hit": False,
        "setup_script": str(SCRIPT_DIR / "setup_valhalla.sh"),
    }

    if args.dry_run or args.valhalla_install_mode == "skip":
        reason = "dry-run" if args.dry_run else "skipped (--valhalla-install-mode skip)"
        valhalla_info["install_method"] = "existing_skipped" if not args.dry_run else args.valhalla_install_mode
        return (
            StageMeasurement(
                stage="setup_valhalla",
                status="skipped",
                exit_code=0,
                elapsed_s=0.0,
                peak_rss_bytes=None,
                local_temp_peak_bytes=0,
                drive_archived_bytes=0,
                notes=reason,
            ),
            valhalla_info,
        )

    cmd = [
        "bash",
        str(SCRIPT_DIR / "setup_valhalla.sh"),
        "--mode",
        args.valhalla_install_mode,
        "--commit",
        args.valhalla_commit,
        "--version",
        args.valhalla_version,
        "--work-root",
        str(work_dir),
        "--meta-out",
        str(meta_out),
    ]
    if drive_available and drive_layout is not None:
        cmd.extend(["--drive-cache-dir", str(drive_layout.cache_dir)])

    res = run_timed_command(
        cmd,
        watch_dir=work_dir,
        stdout_path=logs_dir / "setup_valhalla.stdout.log",
        stderr_path=logs_dir / "setup_valhalla.stderr.log",
        time_log_path=logs_dir / "setup_valhalla.time.log",
        poll_interval_s=args.poll_interval_s,
    )

    drive_archived_bytes = 0
    archive_path: str | None = None
    archive_sha: str | None = None
    notes = f"mode={args.valhalla_install_mode}"

    if meta_out.is_file():
        meta = json.loads(meta_out.read_text(encoding="utf-8"))
        valhalla_info.update(
            {
                "install_method": meta.get("install_method", args.valhalla_install_mode),
                "commit": meta.get("pinned_commit", args.valhalla_commit),
                "version": meta.get("pyvalhalla_installed_version") or meta.get("pinned_version", args.valhalla_version),
                "cache_hit": bool(meta.get("cache_hit", False)),
                "binaries": meta.get("binaries", {}),
            }
        )
        notes = str(meta.get("notes") or notes)
        bin_tar = meta.get("binary_archive_tar")
        if bin_tar and Path(bin_tar).is_file() and not meta.get("cache_hit", False):
            archive_path = str(bin_tar)
            drive_archived_bytes = Path(bin_tar).stat().st_size
            archive_sha = sha256_file(Path(bin_tar))

    status = "ok" if res["exit_code"] == 0 else "failed"
    if status == "failed":
        notes = f"setup_valhalla.sh failed (exit={res['exit_code']})"

    return (
        StageMeasurement(
            stage="setup_valhalla",
            status=status,
            exit_code=res["exit_code"],
            elapsed_s=res["elapsed_s"],
            peak_rss_bytes=res["peak_rss_bytes"],
            local_temp_peak_bytes=res["local_temp_peak_bytes"],
            drive_archived_bytes=drive_archived_bytes,
            archive_path=archive_path,
            archive_sha256=archive_sha,
            notes=notes,
        ),
        valhalla_info,
    )


def stage_build_tiles(
    *,
    args: argparse.Namespace,
    pbf_path: Path | None,
    tiles_dir: Path,
    config_path: Path,
    staging_archives_dir: Path,
    logs_dir: Path,
    drive_layout: DriveLayout | None,
    drive_available: bool,
) -> tuple[StageMeasurement, list[dict[str, Any]]]:
    artifacts: list[dict[str, Any]] = []
    if args.dry_run or pbf_path is None:
        return (
            StageMeasurement(
                stage="build_tiles",
                status="skipped",
                exit_code=0,
                elapsed_s=0.0,
                peak_rss_bytes=None,
                local_temp_peak_bytes=0,
                drive_archived_bytes=0,
                notes="dry-run" if args.dry_run else "skipped due to earlier stage failure",
            ),
            artifacts,
        )

    tiles_dir.mkdir(parents=True, exist_ok=True)
    try:
        _generate_valhalla_config(
            tile_dir=tiles_dir,
            config_path=config_path,
            concurrency=args.concurrency,
            logs_dir=logs_dir,
            poll_interval_s=args.poll_interval_s,
        )
        cmd = _build_tiles_command(config_path, pbf_path)
        res = run_timed_command(
            cmd,
            cwd=tiles_dir,
            watch_dir=tiles_dir,
            stdout_path=logs_dir / "build_tiles.stdout.log",
            stderr_path=logs_dir / "build_tiles.stderr.log",
            time_log_path=logs_dir / "build_tiles.time.log",
            poll_interval_s=args.poll_interval_s,
        )
    except Exception as exc:
        return (
            StageMeasurement(
                stage="build_tiles",
                status="failed",
                exit_code=1,
                elapsed_s=0.0,
                peak_rss_bytes=None,
                local_temp_peak_bytes=directory_size_bytes(tiles_dir),
                drive_archived_bytes=0,
                notes=str(exc),
            ),
            artifacts,
        )

    if res["exit_code"] != 0:
        return (
            StageMeasurement(
                stage="build_tiles",
                status="failed",
                exit_code=res["exit_code"],
                elapsed_s=res["elapsed_s"],
                peak_rss_bytes=res["peak_rss_bytes"],
                local_temp_peak_bytes=res["local_temp_peak_bytes"],
                drive_archived_bytes=0,
                notes=f"valhalla_build_tiles failed (exit={res['exit_code']})",
            ),
            artifacts,
        )

    tile_files = [p for p in tiles_dir.rglob("*") if p.is_file()]
    local_tar = staging_archives_dir / f"valhalla_tiles{_tar_suffix(args.tar_compression)}"
    tar_bytes, _ = archive_paths_to_tar(
        [config_path, tiles_dir],
        local_tar,
        compression=args.tar_compression,
        base_dir=tiles_dir.parent,
    )
    archived_bytes, archive_path, tar_sha = _archive_to_drive_if_available(
        local_tar, drive_layout, drive_available, args.run_id
    )
    artifacts.append(
        {
            "kind": "valhalla_tiles_tar",
            "path": archive_path,
            "bytes": tar_bytes,
            "sha256": tar_sha,
        }
    )

    return (
        StageMeasurement(
            stage="build_tiles",
            status="ok",
            exit_code=0,
            elapsed_s=res["elapsed_s"],
            peak_rss_bytes=res["peak_rss_bytes"],
            local_temp_peak_bytes=res["local_temp_peak_bytes"],
            drive_archived_bytes=archived_bytes,
            archive_path=archive_path,
            archive_sha256=tar_sha,
            notes=f"tile_files={len(tile_files)}, tar={local_tar.name}",
            details={"tile_file_count": len(tile_files), "tar_bytes": tar_bytes},
        ),
        artifacts,
    )


def stage_route_smoke(
    *,
    args: argparse.Namespace,
    origin: dict[str, Any],
    destination: dict[str, Any],
    config_path: Path,
    route_dir: Path,
    staging_archives_dir: Path,
    logs_dir: Path,
    drive_layout: DriveLayout | None,
    drive_available: bool,
    tiles_ok: bool,
) -> tuple[StageMeasurement, dict[str, Any], list[dict[str, Any]]]:
    route_info: dict[str, Any] = {
        "origin": origin,
        "destination": destination,
        "costing": "auto",
        "units": "kilometers",
        "runner": None,
        "status": "skipped",
        "summary": {},
        "response_sha256": None,
    }
    artifacts: list[dict[str, Any]] = []

    if args.dry_run or not tiles_ok:
        return (
            StageMeasurement(
                stage="route_smoke",
                status="skipped",
                exit_code=0,
                elapsed_s=0.0,
                peak_rss_bytes=None,
                local_temp_peak_bytes=0,
                drive_archived_bytes=0,
                notes="dry-run" if args.dry_run else "skipped because build_tiles did not succeed",
            ),
            route_info,
            artifacts,
        )

    route_dir.mkdir(parents=True, exist_ok=True)
    req_payload = {
        "locations": [
            {"lat": origin["lat"], "lon": origin["lon"], "type": "break"},
            {"lat": destination["lat"], "lon": destination["lon"], "type": "break"},
        ],
        "costing": "auto",
        "directions_options": {"units": "kilometers"},
    }
    req_json_str = json.dumps(req_payload, separators=(",", ":"))
    req_path = route_dir / "route_request.json"
    req_path.write_text(json.dumps(req_payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    cmd, runner_name = _build_route_command(config_path, req_path, req_json_str)
    route_info["runner"] = runner_name
    stdout_path = route_dir / "route_response.txt"
    res = run_timed_command(
        cmd,
        watch_dir=route_dir,
        stdout_path=stdout_path,
        stderr_path=logs_dir / "route_smoke.stderr.log",
        time_log_path=logs_dir / "route_smoke.time.log",
        poll_interval_s=args.poll_interval_s,
    )

    if res["exit_code"] != 0:
        route_info["status"] = "failed"
        return (
            StageMeasurement(
                stage="route_smoke",
                status="failed",
                exit_code=res["exit_code"],
                elapsed_s=res["elapsed_s"],
                peak_rss_bytes=res["peak_rss_bytes"],
                local_temp_peak_bytes=res["local_temp_peak_bytes"],
                drive_archived_bytes=0,
                notes=f"{runner_name} failed (exit={res['exit_code']})",
            ),
            route_info,
            artifacts,
        )

    summary = parse_route_summary(res["stdout"])
    summary_path = route_dir / "route_summary.json"
    summary_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    resp_sha = sha256_file(stdout_path)
    route_info["status"] = "ok"
    route_info["summary"] = summary
    route_info["response_sha256"] = resp_sha

    local_tar = staging_archives_dir / f"route_smoke{_tar_suffix(args.tar_compression)}"
    tar_bytes, _ = archive_paths_to_tar(
        [route_dir],
        local_tar,
        compression=args.tar_compression,
        base_dir=route_dir.parent,
    )
    archived_bytes, archive_path, tar_sha = _archive_to_drive_if_available(
        local_tar, drive_layout, drive_available, args.run_id
    )
    artifacts.append(
        {
            "kind": "route_smoke_tar",
            "path": archive_path,
            "bytes": tar_bytes,
            "sha256": tar_sha,
        }
    )

    return (
        StageMeasurement(
            stage="route_smoke",
            status="ok",
            exit_code=0,
            elapsed_s=res["elapsed_s"],
            peak_rss_bytes=res["peak_rss_bytes"],
            local_temp_peak_bytes=res["local_temp_peak_bytes"],
            drive_archived_bytes=archived_bytes,
            archive_path=archive_path,
            archive_sha256=tar_sha,
            notes=f"runner={runner_name}, length={summary.get('length')}, time_s={summary.get('time_s')}",
            details={"runner": runner_name, "summary": summary},
        ),
        route_info,
        artifacts,
    )


def stage_post_hooks(
    *,
    args: argparse.Namespace,
    pbf_path: Path | None,
    hooks_dir: Path,
    staging_archives_dir: Path,
    logs_dir: Path,
    drive_layout: DriveLayout | None,
    drive_available: bool,
) -> tuple[StageMeasurement, list[dict[str, Any]]]:
    """Optional Planetiler (PMTiles) / sidecar extension hook per docs/specs/02 §3.4."""
    artifacts: list[dict[str, Any]] = []
    if args.dry_run or not args.planetiler_jar:
        return (
            StageMeasurement(
                stage="post_hooks",
                status="skipped",
                exit_code=0,
                elapsed_s=0.0,
                peak_rss_bytes=None,
                local_temp_peak_bytes=0,
                drive_archived_bytes=0,
                notes=(
                    "dry-run"
                    if args.dry_run
                    else "optional Planetiler/sidecar hook not requested (pass --planetiler-jar to run PMTiles; sidecar spec: pipeline/packs/sidecar-format.md)"
                ),
            ),
            artifacts,
        )

    jar_path = Path(args.planetiler_jar)
    if pbf_path is None or not jar_path.is_file():
        return (
            StageMeasurement(
                stage="post_hooks",
                status="failed",
                exit_code=1,
                elapsed_s=0.0,
                peak_rss_bytes=None,
                local_temp_peak_bytes=0,
                drive_archived_bytes=0,
                notes=f"Planetiler jar or input PBF missing: jar={jar_path}, pbf={pbf_path}",
            ),
            artifacts,
        )

    hooks_dir.mkdir(parents=True, exist_ok=True)
    pmtiles_out = hooks_dir / f"{args.preset}.pmtiles"
    res = run_timed_command(
        [
            "java",
            "-Xmx4g",
            "-jar",
            str(jar_path),
            f"--osm-path={pbf_path}",
            f"--output={pmtiles_out}",
            "--force",
        ],
        watch_dir=hooks_dir,
        stdout_path=logs_dir / "planetiler.stdout.log",
        stderr_path=logs_dir / "planetiler.stderr.log",
        time_log_path=logs_dir / "planetiler.time.log",
        poll_interval_s=args.poll_interval_s,
    )
    if res["exit_code"] != 0 or not pmtiles_out.is_file():
        return (
            StageMeasurement(
                stage="post_hooks",
                status="failed",
                exit_code=res["exit_code"],
                elapsed_s=res["elapsed_s"],
                peak_rss_bytes=res["peak_rss_bytes"],
                local_temp_peak_bytes=res["local_temp_peak_bytes"],
                drive_archived_bytes=0,
                notes=f"Planetiler failed (exit={res['exit_code']})",
            ),
            artifacts,
        )

    local_tar = staging_archives_dir / f"pmtiles{_tar_suffix(args.tar_compression)}"
    tar_bytes, _ = archive_paths_to_tar(
        [pmtiles_out],
        local_tar,
        compression=args.tar_compression,
        base_dir=hooks_dir,
    )
    archived_bytes, archive_path, tar_sha = _archive_to_drive_if_available(
        local_tar, drive_layout, drive_available, args.run_id
    )
    artifacts.append(
        {
            "kind": "pmtiles_tar",
            "path": archive_path,
            "bytes": tar_bytes,
            "sha256": tar_sha,
        }
    )
    return (
        StageMeasurement(
            stage="post_hooks",
            status="ok",
            exit_code=0,
            elapsed_s=res["elapsed_s"],
            peak_rss_bytes=res["peak_rss_bytes"],
            local_temp_peak_bytes=res["local_temp_peak_bytes"],
            drive_archived_bytes=archived_bytes,
            archive_path=archive_path,
            archive_sha256=tar_sha,
            notes=f"Planetiler PMTiles generated ({pmtiles_out.name})",
        ),
        artifacts,
    )


def _cleanup_local_intermediates(paths: list[Path]) -> list[str]:
    removed: list[str] = []
    for path in paths:
        if path.exists():
            if path.is_dir():
                shutil.rmtree(path)
            else:
                path.unlink()
            removed.append(str(path))
    return removed


def run_benchmark(args: argparse.Namespace) -> tuple[int, dict[str, Any], Path, Path]:
    preset = PREFECTURE_PRESETS[args.preset]
    run_id = args.run_id or default_run_id()
    args.run_id = run_id

    work_dir = args.work_dir.resolve()
    drive_root = Path(args.drive_root) if args.drive_root else None
    assert_local_workdir(work_dir, drive_root)

    drive_layout = DriveLayout(drive_root) if drive_root is not None else None
    drive_available = bool(drive_layout and drive_layout.is_available())

    run_dir = work_dir / "runs" / run_id
    pbf_stage_dir = run_dir / "pbf_stage"
    tiles_dir = run_dir / "tiles"
    config_path = run_dir / "valhalla.json"
    route_dir = run_dir / "route"
    hooks_dir = run_dir / "hooks"
    staging_archives_dir = run_dir / "archives"
    logs_dir = work_dir / "logs" / run_id
    logs_dir.mkdir(parents=True, exist_ok=True)
    staging_archives_dir.mkdir(parents=True, exist_ok=True)

    origin = {
        "name": args.origin_name or preset["default_od"]["origin"]["name"],
        "lat": preset["default_od"]["origin"]["lat"] if args.origin_lat is None else args.origin_lat,
        "lon": preset["default_od"]["origin"]["lon"] if args.origin_lon is None else args.origin_lon,
    }
    destination = {
        "name": args.dest_name or preset["default_od"]["destination"]["name"],
        "lat": preset["default_od"]["destination"]["lat"] if args.dest_lat is None else args.dest_lat,
        "lon": preset["default_od"]["destination"]["lon"] if args.dest_lon is None else args.dest_lon,
    }

    stages: list[StageMeasurement] = []
    artifacts: list[dict[str, Any]] = []

    # Order: setup tools first (so osmium-tool and valhalla exist) -> fetch/clip PBF -> build tiles -> route smoke -> optional hooks.
    setup_stage, valhalla_info = stage_setup_valhalla(
        args=args,
        work_dir=work_dir,
        logs_dir=logs_dir,
        drive_layout=drive_layout,
        drive_available=drive_available,
    )
    stages.append(setup_stage)

    fetch_stage, pbf_info, working_pbf_path, fetch_artifacts = stage_fetch_pbf(
        preset=preset,
        args=args,
        pbf_stage_dir=pbf_stage_dir,
        logs_dir=logs_dir,
        drive_layout=drive_layout,
        drive_available=drive_available,
    )
    stages.append(fetch_stage)
    artifacts.extend(fetch_artifacts)

    tiles_stage, tiles_artifacts = stage_build_tiles(
        args=args,
        pbf_path=working_pbf_path if setup_stage.status != "failed" else None,
        tiles_dir=tiles_dir,
        config_path=config_path,
        staging_archives_dir=staging_archives_dir,
        logs_dir=logs_dir,
        drive_layout=drive_layout,
        drive_available=drive_available,
    )
    stages.append(tiles_stage)
    artifacts.extend(tiles_artifacts)

    route_stage, route_info, route_artifacts = stage_route_smoke(
        args=args,
        origin=origin,
        destination=destination,
        config_path=config_path,
        route_dir=route_dir,
        staging_archives_dir=staging_archives_dir,
        logs_dir=logs_dir,
        drive_layout=drive_layout,
        drive_available=drive_available,
        tiles_ok=(tiles_stage.status == "ok"),
    )
    stages.append(route_stage)
    artifacts.extend(route_artifacts)

    hooks_stage, hooks_artifacts = stage_post_hooks(
        args=args,
        pbf_path=working_pbf_path,
        hooks_dir=hooks_dir,
        staging_archives_dir=staging_archives_dir,
        logs_dir=logs_dir,
        drive_layout=drive_layout,
        drive_available=drive_available,
    )
    stages.append(hooks_stage)
    artifacts.extend(hooks_artifacts)

    planetiler_path = Path(args.planetiler_jar) if args.planetiler_jar else None
    environment = collect_environment_info(
        work_dir,
        valhalla_meta=valhalla_info,
        planetiler_jar=planetiler_path,
    )

    drive_info: dict[str, Any] = {
        "enabled": drive_root is not None,
        "available": drive_available,
        "root": str(drive_root) if drive_root is not None else None,
        "inputs_dir": str(drive_layout.inputs_dir) if drive_layout is not None else None,
        "artifacts_dir": str(drive_layout.artifacts_dir(run_id)) if drive_layout is not None else None,
        "logs_dir": str(drive_layout.logs_dir(run_id)) if drive_layout is not None else None,
        "logs_archived_bytes": 0,
        "local_cleanup_removed": [],
    }

    report = build_report(
        run_id=run_id,
        dry_run=bool(args.dry_run),
        environment=environment,
        input_pbf=pbf_info,
        valhalla_info=valhalla_info,
        route_info=route_info,
        drive_info=drive_info,
        stages=stages,
        artifacts=artifacts,
    )

    report_json_path = logs_dir / "benchmark_report.json"
    report_md_path = logs_dir / "benchmark_report.md"
    report_json_path.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    report_md_path.write_text(render_markdown_report(report), encoding="utf-8")

    # Archive logs + reports to Drive logs/<run_id>/ (skip cleanly if Drive not mounted).
    if drive_available and drive_layout is not None:
        drive_logs_dir = drive_layout.logs_dir(run_id)
        local_logs_tar = staging_archives_dir / f"logs{_tar_suffix(args.tar_compression)}"
        archive_paths_to_tar([logs_dir], local_logs_tar, compression=args.tar_compression, base_dir=logs_dir.parent)
        tar_copied, logs_tar_sha = copy_file_to_drive(local_logs_tar, drive_logs_dir / local_logs_tar.name)
        json_copied, _ = copy_file_to_drive(report_json_path, drive_logs_dir / report_json_path.name)
        md_copied, _ = copy_file_to_drive(report_md_path, drive_logs_dir / report_md_path.name)
        drive_info["logs_archived_bytes"] = tar_copied + json_copied + md_copied
        artifacts.append(
            {
                "kind": "logs_tar",
                "path": str(drive_logs_dir / local_logs_tar.name),
                "bytes": tar_copied,
                "sha256": logs_tar_sha,
            }
        )

    should_cleanup = (args.cleanup_local and drive_available) or args.force_cleanup_local
    if should_cleanup and not args.dry_run:
        removed = _cleanup_local_intermediates(
            [
                run_dir,
                work_dir / "valhalla-src",
                work_dir / "valhalla-build",
                work_dir / "valhalla-stage",
            ]
        )
        drive_info["local_cleanup_removed"] = removed

    # Re-write reports after finalizing logs archive / cleanup metadata.
    report = build_report(
        run_id=run_id,
        dry_run=bool(args.dry_run),
        environment=environment,
        input_pbf=pbf_info,
        valhalla_info=valhalla_info,
        route_info=route_info,
        drive_info=drive_info,
        stages=stages,
        artifacts=artifacts,
    )
    report_json_path.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    md_text = render_markdown_report(report)
    report_md_path.write_text(md_text, encoding="utf-8")
    if drive_available and drive_layout is not None:
        drive_logs_dir = drive_layout.logs_dir(run_id)
        copy_file_to_drive(report_json_path, drive_logs_dir / report_json_path.name)
        copy_file_to_drive(report_md_path, drive_logs_dir / report_md_path.name)

    exit_code = 0 if report["summary"]["all_executed_stages_ok"] else 1
    return exit_code, report, report_json_path, report_md_path


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    exit_code, _, report_json_path, report_md_path = run_benchmark(args)
    print(report_md_path.read_text(encoding="utf-8"))
    print(f"[REPORT JSON] {report_json_path}")
    print(f"[REPORT MD]   {report_md_path}")
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
