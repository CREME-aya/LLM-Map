"""Unit tests for Colab Gate 0 Day 1 benchmark scripts, metrics, archiving, and Notebook."""

from __future__ import annotations

import hashlib
import json
import os
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

COLAB_DIR = Path(__file__).resolve().parent
if str(COLAB_DIR) not in sys.path:
    sys.path.insert(0, str(COLAB_DIR))

import bench_metrics  # noqa: E402
import run_prefecture_bench  # noqa: E402


def _make_executable(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class TestTimeParsers(unittest.TestCase):
    def test_parse_gnu_time_v_minutes_and_hours(self) -> None:
        sample = """\tCommand being timed: "valhalla_build_tiles -c valhalla.json kagawa.osm.pbf"
\tUser time (seconds): 142.35
\tSystem time (seconds): 11.40
\tPercent of CPU this job got: 185%
\tElapsed (wall clock) time (h:mm:ss or m:ss): 1:23.45
\tMaximum resident set size (kbytes): 1048576
\tExit status: 0
"""
        parsed = bench_metrics.parse_time_output(sample)
        self.assertEqual(parsed["format"], "gnu_time_v")
        self.assertEqual(parsed["peak_rss_kbytes"], 1048576)
        self.assertEqual(parsed["peak_rss_bytes"], 1048576 * 1024)
        self.assertAlmostEqual(parsed["elapsed_s"], 83.45, places=2)
        self.assertAlmostEqual(parsed["user_s"], 142.35, places=2)
        self.assertAlmostEqual(parsed["sys_s"], 11.40, places=2)
        self.assertEqual(parsed["exit_status"], 0)

        self.assertAlmostEqual(bench_metrics.parse_elapsed_clock("2:03:04"), 7384.0)
        self.assertAlmostEqual(bench_metrics.parse_elapsed_clock("12.34"), 12.34)

    def test_parse_bsd_time_l(self) -> None:
        sample = """        3.42 real         1.20 user         0.45 sys
            67108864  maximum resident set size
                   0  average shared memory size
"""
        parsed = bench_metrics.parse_time_output(sample)
        self.assertEqual(parsed["format"], "bsd_time_l")
        self.assertEqual(parsed["peak_rss_bytes"], 67108864)
        self.assertAlmostEqual(parsed["elapsed_s"], 3.42, places=2)
        self.assertAlmostEqual(parsed["user_s"], 1.20, places=2)
        self.assertAlmostEqual(parsed["sys_s"], 0.45, places=2)

    def test_parse_unknown_time_output(self) -> None:
        parsed = bench_metrics.parse_time_output("unrelated stderr text\n")
        self.assertEqual(parsed, {"format": "unknown"})


class TestPathsAndArchives(unittest.TestCase):
    def test_assert_local_workdir_rejects_drive_paths(self) -> None:
        with self.assertRaises(ValueError):
            bench_metrics.assert_local_workdir(Path("/content/drive/MyDrive/SLMorLLM/work"))
        with self.assertRaises(ValueError):
            bench_metrics.assert_local_workdir(Path("/content/drive"))

        with tempfile.TemporaryDirectory() as tmp:
            drive_root = Path(tmp) / "fake drive"
            nested_work = drive_root / "scratch"
            with self.assertRaises(ValueError):
                bench_metrics.assert_local_workdir(nested_work, drive_root)

            ok_work = Path(tmp) / "local work dir"
            bench_metrics.assert_local_workdir(ok_work, drive_root)

    def test_drive_layout_and_availability(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            mount_root = Path(tmp) / "MyDrive"
            mount_root.mkdir()
            layout = bench_metrics.DriveLayout(mount_root / "gate0-colab")
            self.assertTrue(layout.is_available())
            self.assertEqual(layout.inputs_dir, layout.root / "inputs")
            self.assertEqual(layout.artifacts_dir("r1"), layout.root / "artifacts" / "r1")
            self.assertEqual(layout.logs_dir("r1"), layout.root / "logs" / "r1")

            unmounted_nested = bench_metrics.DriveLayout(mount_root / "missing_parent" / "gate0-colab")
            self.assertFalse(unmounted_nested.is_available())

        unmounted = bench_metrics.DriveLayout(Path("/content/drive/MyDrive/SLMorLLM/gate0-colab"))
        if not Path("/content/drive/MyDrive").exists():
            self.assertFalse(unmounted.is_available())

    def test_sha256_and_tar_archiving(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "dir with spaces"
            data_dir = root / "tiles"
            data_dir.mkdir(parents=True)
            payload = b"hello valhalla tile bytes\n" * 64
            (data_dir / "000.gph").write_bytes(payload)
            expected_sha = hashlib.sha256(payload).hexdigest()
            self.assertEqual(bench_metrics.sha256_file(data_dir / "000.gph"), expected_sha)

            tar_plain = root / "tiles.tar"
            size_plain, sha_plain = bench_metrics.archive_paths_to_tar(
                [data_dir], tar_plain, compression="none", base_dir=root
            )
            self.assertGreater(size_plain, len(payload))
            self.assertEqual(len(sha_plain), 64)
            with tarfile.open(tar_plain, "r") as tf:
                self.assertIn("tiles/000.gph", tf.getnames())

            tar_gz = root / "tiles.tar.gz"
            size_gz, sha_gz = bench_metrics.archive_paths_to_tar(
                [data_dir], tar_gz, compression="gzip", base_dir=root
            )
            self.assertGreater(size_gz, 0)
            self.assertNotEqual(sha_plain, sha_gz)

    def test_disk_peak_monitor_captures_transient_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            watch = Path(tmp) / "scratch"
            watch.mkdir()
            monitor = bench_metrics.DiskPeakMonitor(watch, interval_s=0.05)
            monitor.sample_once()
            self.assertEqual(monitor.peak_bytes, 0)
            blob = watch / "temp.bin"
            blob.write_bytes(b"x" * 16384)
            monitor.sample_once()
            blob.unlink()
            final = monitor.sample_once()
            self.assertEqual(final, 0)
            self.assertEqual(monitor.peak_bytes, 16384)


class TestRouteParserAndReport(unittest.TestCase):
    def test_parse_route_summary_json_and_prefixed_logs(self) -> None:
        raw = (
            "2026/12/07 11:00:00.000 [INFO] Loaded tiles\n"
            + json.dumps(
                {
                    "trip": {
                        "status": 0,
                        "status_message": "Found route between points",
                        "units": "kilometers",
                        "summary": {"length": 31.42, "time": 2415.0},
                        "legs": [{"maneuvers": [{"type": 1}, {"type": 4}]}],
                    }
                }
            )
        )
        parsed = bench_metrics.parse_route_summary(raw)
        self.assertTrue(parsed["parsed"])
        self.assertEqual(parsed["format"], "json")
        self.assertAlmostEqual(parsed["length"], 31.42)
        self.assertAlmostEqual(parsed["time_s"], 2415.0)
        self.assertEqual(parsed["maneuver_count"], 2)

    def test_parse_route_summary_text_fallback(self) -> None:
        raw = "Distance: 29.8 km\nTrip time: 42.5 min\n"
        parsed = bench_metrics.parse_route_summary(raw)
        self.assertTrue(parsed["parsed"])
        self.assertEqual(parsed["format"], "text")
        self.assertAlmostEqual(parsed["length"], 29.8)
        self.assertAlmostEqual(parsed["time_s"], 2550.0)

    def test_report_separates_local_temp_peak_and_drive_archive(self) -> None:
        stages = [
            bench_metrics.StageMeasurement(
                stage="build_tiles",
                status="ok",
                exit_code=0,
                elapsed_s=12.5,
                peak_rss_bytes=512 * 1024 * 1024,
                local_temp_peak_bytes=300 * 1024 * 1024,
                drive_archived_bytes=80 * 1024 * 1024,
                archive_path="/content/drive/MyDrive/SLMorLLM/gate0-colab/artifacts/r1/valhalla_tiles.tar",
                archive_sha256="a" * 64,
                notes="tile_files=12",
            )
        ]
        report = bench_metrics.build_report(
            run_id="r1",
            dry_run=False,
            environment={
                "os": {"pretty_name": "Ubuntu 22.04", "machine": "x86_64"},
                "cpu_count": 2,
                "ram_total_gib": 12.67,
                "work_dir": "/content/slmorllm-gate0",
                "work_disk_free_gib": 80.0,
                "docker": {"available": False, "reason": "docker binary not found"},
            },
            input_pbf={
                "prefecture_name": "香川県 (Kagawa)",
                "source_name": "Geofabrik",
                "source_url": bench_metrics.GEOFABRIK_SHIKOKU_SNAPSHOT_URL,
                "license": "ODbL 1.0",
                "source_sha256": "b" * 64,
                "working_sha256": "c" * 64,
                "working_bytes": 20 * 1024 * 1024,
                "clip_bbox": "133.44,34.00,134.45,34.57",
            },
            valhalla_info={
                "install_method": "pyvalhalla_wheel",
                "commit": bench_metrics.PINNED_VALHALLA_COMMIT,
                "version": bench_metrics.PINNED_VALHALLA_VERSION,
                "pinned_mobile_ref": bench_metrics.PINNED_VALHALLA_MOBILE_REF,
            },
            route_info={
                "origin": {"name": "高松駅", "lat": 34.350781, "lon": 134.046472},
                "destination": {"name": "丸亀城", "lat": 34.286280, "lon": 133.800020},
                "status": "ok",
                "summary": {"length": 31.4, "units": "kilometers", "time_s": 2400, "maneuver_count": 14},
            },
            drive_info={
                "enabled": True,
                "available": True,
                "root": "/content/drive/MyDrive/SLMorLLM/gate0-colab",
                "logs_archived_bytes": 1024 * 1024,
            },
            stages=stages,
            artifacts=[{"kind": "valhalla_tiles_tar", "path": "/drive/tiles.tar", "bytes": 80 * 1024 * 1024, "sha256": "a" * 64}],
        )
        self.assertEqual(report["summary"]["max_local_temp_peak_bytes"], 300 * 1024 * 1024)
        self.assertEqual(report["summary"]["total_drive_archived_bytes"], 80 * 1024 * 1024)
        md = bench_metrics.render_markdown_report(report)
        self.assertIn("ローカル一時領域ピーク (MiB)", md)
        self.assertIn("Drive 退避量 (MiB)", md)
        self.assertIn("300.00", md)
        self.assertIn("80.00", md)
        self.assertIn(bench_metrics.PINNED_VALHALLA_COMMIT, md)


class TestEndToEndSimulatedPipeline(unittest.TestCase):
    def _create_fake_bin_dir(self, bin_dir: Path) -> None:
        bin_dir.mkdir(parents=True, exist_ok=True)
        _make_executable(
            bin_dir / "osmium",
            """#!/usr/bin/env python3
import sys
from pathlib import Path
args = sys.argv[1:]
if args and args[0] == "--version":
    print("osmium version 1.16.0")
    sys.exit(0)
out_idx = args.index("-o") + 1
out_path = Path(args[out_idx])
src_path = Path(args[-1])
out_path.write_bytes(b"CLIPPED:" + src_path.read_bytes())
""",
        )
        _make_executable(
            bin_dir / "valhalla_build_config",
            """#!/usr/bin/env python3
import json
print(json.dumps({"mjolnir": {"tile_dir": "", "tile_extract": ""}}))
""",
        )
        _make_executable(
            bin_dir / "valhalla_build_tiles",
            """#!/usr/bin/env python3
import json
import sys
from pathlib import Path
args = sys.argv[1:]
if args and args[0] == "--version":
    print("valhalla_build_tiles 3.6.3")
    sys.exit(0)
cfg_path = Path(args[args.index("-c") + 1])
cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
tile_dir = Path(cfg["mjolnir"]["tile_dir"])
(tile_dir / "2" / "000").mkdir(parents=True, exist_ok=True)
(tile_dir / "2" / "000" / "001.gph").write_bytes(b"TILE" * 1024)
""",
        )
        _make_executable(
            bin_dir / "valhalla_run_route",
            """#!/usr/bin/env python3
import json
import sys
args = sys.argv[1:]
if args and args[0] == "--version":
    print("valhalla_run_route 3.6.3")
    sys.exit(0)
print(json.dumps({
    "trip": {
        "status": 0,
        "status_message": "Found route between points",
        "units": "kilometers",
        "summary": {"length": 30.5, "time": 2310.0},
        "legs": [{"maneuvers": [{"type": 1}, {"type": 2}, {"type": 4}]}],
    }
}))
""",
        )

    def test_simulated_end_to_end_with_spaces_drive_archive_cleanup_and_cache_reuse(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / "space path root"
            fake_bin = base / "fake bin"
            work_dir = base / "local work"
            drive_mount = base / "drive mount"
            drive_mount.mkdir(parents=True)
            drive_root = drive_mount / "gate0-colab"
            src_pbf = base / "shikoku-260101.osm.pbf"
            src_pbf.write_bytes(b"FAKE-OSM-PBF-CONTENT" * 512)

            self._create_fake_bin_dir(fake_bin)
            patched_path = f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"

            with patch.dict(os.environ, {"PATH": patched_path}):
                args = run_prefecture_bench.parse_args(
                    [
                        "--preset",
                        "kagawa",
                        "--pbf-path",
                        str(src_pbf),
                        "--work-dir",
                        str(work_dir),
                        "--drive-root",
                        str(drive_root),
                        "--run-id",
                        "test-run-1",
                        "--valhalla-install-mode",
                        "skip",
                        "--cleanup-local",
                        "--poll-interval-s",
                        "0.05",
                    ]
                )
                rc, report, report_json, report_md = run_prefecture_bench.run_benchmark(args)

            self.assertEqual(rc, 0, msg=json.dumps(report["stages"], indent=2))
            self.assertTrue(report_json.is_file())
            self.assertTrue(report_md.is_file())
            self.assertTrue(report["drive_storage"]["available"])
            self.assertGreater(report["drive_storage"]["logs_archived_bytes"], 0)
            self.assertGreater(report["summary"]["total_drive_archived_bytes"], 0)

            # Drive layout: (1) inputs, (2) artifacts/*.tar, (3) logs/
            self.assertTrue((drive_root / "inputs" / "kagawa-260101.osm.pbf").is_file())
            self.assertTrue((drive_root / "artifacts" / "test-run-1" / "valhalla_tiles.tar").is_file())
            self.assertTrue((drive_root / "artifacts" / "test-run-1" / "route_smoke.tar").is_file())
            self.assertTrue((drive_root / "logs" / "test-run-1" / "benchmark_report.json").is_file())
            self.assertTrue((drive_root / "logs" / "test-run-1" / "benchmark_report.md").is_file())
            self.assertTrue((drive_root / "logs" / "test-run-1" / "logs.tar").is_file())

            # Local intermediate run directory was cleaned up while reports stayed readable.
            self.assertFalse((work_dir / "runs" / "test-run-1").exists())
            self.assertEqual(report["route_smoke"]["status"], "ok")
            self.assertAlmostEqual(report["route_smoke"]["summary"]["length"], 30.5)

            # Second run without --pbf-path should reuse Drive inputs/ cache without network calls.
            with patch.dict(os.environ, {"PATH": patched_path}):
                args2 = run_prefecture_bench.parse_args(
                    [
                        "--preset",
                        "kagawa",
                        "--work-dir",
                        str(work_dir),
                        "--drive-root",
                        str(drive_root),
                        "--run-id",
                        "test-run-2",
                        "--valhalla-install-mode",
                        "skip",
                        "--poll-interval-s",
                        "0.05",
                    ]
                )
                rc2, report2, _, _ = run_prefecture_bench.run_benchmark(args2)

            self.assertEqual(rc2, 0)
            self.assertTrue(report2["input_pbf"]["reused_from_drive"])
            self.assertEqual(
                report2["input_pbf"]["working_sha256"],
                report["input_pbf"]["working_sha256"],
            )

    def test_graceful_skip_when_drive_not_mounted_and_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "local_only"
            missing_drive = Path(tmp) / "not_mounted" / "nested" / "SLMorLLM"
            args = run_prefecture_bench.parse_args(
                [
                    "--preset",
                    "kagawa",
                    "--work-dir",
                    str(work_dir),
                    "--drive-root",
                    str(missing_drive),
                    "--run-id",
                    "dry-1",
                    "--dry-run",
                ]
            )
            rc, report, report_json, report_md = run_prefecture_bench.run_benchmark(args)
            self.assertEqual(rc, 0)
            self.assertTrue(report["dry_run"])
            self.assertFalse(report["drive_storage"]["available"])
            self.assertEqual(report["summary"]["total_drive_archived_bytes"], 0)
            self.assertTrue(report_json.is_file())
            self.assertTrue(report_md.is_file())


class TestNotebookAndShellAssets(unittest.TestCase):
    def test_notebook_is_valid_json_and_python_cells_compile(self) -> None:
        nb_path = COLAB_DIR / "gate0_one_prefecture.ipynb"
        self.assertTrue(nb_path.is_file())
        nb = json.loads(nb_path.read_text(encoding="utf-8"))
        self.assertEqual(nb.get("nbformat"), 4)
        cells = nb.get("cells", [])
        self.assertGreaterEqual(len(cells), 6)

        all_source = []
        code_cell_count = 0
        for idx, cell in enumerate(cells):
            source = "".join(cell.get("source", []))
            all_source.append(source)
            if cell.get("cell_type") == "code":
                code_cell_count += 1
                self.assertEqual(cell.get("outputs"), [], msg=f"cell {idx} has non-empty outputs")
                self.assertIsNone(cell.get("execution_count"))
                compile(source, f"{nb_path.name}:cell-{idx}", "exec")

        joined = "\n".join(all_source)
        self.assertGreaterEqual(code_cell_count, 5)
        self.assertIn(bench_metrics.PINNED_VALHALLA_COMMIT, joined)
        self.assertIn("DRIVE_ROOT", joined)
        self.assertIn("drive.mount", joined)
        self.assertIn("run_prefecture_bench.py", joined)

    def test_setup_valhalla_shell_syntax_and_drive_guard(self) -> None:
        sh_path = COLAB_DIR / "setup_valhalla.sh"
        syntax = subprocess.run(["bash", "-n", str(sh_path)], capture_output=True, text=True, check=False)
        self.assertEqual(syntax.returncode, 0, msg=syntax.stderr)

        guard = subprocess.run(
            ["bash", str(sh_path), "--work-root", "/content/drive/MyDrive/bad"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(guard.returncode, 0)
        self.assertIn("local SSD", guard.stderr)


if __name__ == "__main__":
    unittest.main()
