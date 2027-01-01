"""Run with uv run --no-project python -B -m unittest discover -s tools -p test_bench_compare.py."""

from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("bench_compare", Path(__file__).with_name("bench-compare.py"))
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


def simulated_run(times):
    frames = [
        {"index": index, "outcome": "accepted" if index else "first", "delta_x": 0, "delta_y": index,
         "total_ms": duration, "push_ms": duration, "preview_ms": 0, "draw_ms": 0}
        for index, duration in enumerate(times)
    ]
    return {"frames": frames, "cpu_ms": sum(times) * 2, "main_cpu_ms": sum(times) * 0.5}


def simulated_process(command, *, run=None, status=0, error=""):
    payload = {"runs": [run if run is not None else simulated_run([2, 4])], "extra": "kept"}
    return subprocess.CompletedProcess(command, status, json.dumps(payload), error)


class BenchCompareTest(unittest.TestCase):
    def test_defaults_and_same_input_for_all_processes(self):
        args = bench.parse_args(["stitch-bench", "--", "--dir", "folder with spaces"])
        self.assertEqual((args.warmup, args.runs, args.threads), (1, 7, [1, 2, 3, 4]))
        self.assertEqual(args.input_args, ["--dir", "folder with spaces"])

    def test_rotates_and_saves_all_child_reports(self):
        calls = []

        def run(command, **kwargs):
            self.assertEqual(kwargs, {"capture_output": True, "text": True})
            calls.append(command)
            return simulated_process(command, run=simulated_run([2, 4] if command[0] == "old" else [1, 2]))

        output = io.StringIO()
        with (tempfile.TemporaryDirectory() as directory,
              patch.object(bench.shutil, "which", return_value=None),
              patch.object(bench.subprocess, "run", side_effect=run)):
            raw = Path(directory) / "raw.json"
            with redirect_stdout(output):
                status = bench.main(["old", "new", "--threads", "1", "4", "--runs", "3",
                                     "--save-json", str(raw), "--", "--dir", "folder with spaces"])
            saved = json.loads(raw.read_text(encoding="utf-8"))

        self.assertEqual(status, 0)
        self.assertEqual(saved["metadata"]["input_args"], ["--dir", "folder with spaces"])
        self.assertEqual(saved["metadata"]["binary_sha256"], {})
        commands = saved["metadata"]["commands"]
        self.assertEqual(commands["bin2/t4"], ["new", "--threads", "4", "--json", "--runs", "1",
                                               "--warmup", "0", "--dir", "folder with spaces"])
        expected = ["bin1/t1", "bin1/t4", "bin2/t1", "bin2/t4"]
        expected = [label for start in range(4) for label in expected[start:] + expected[:start]]
        self.assertEqual(calls, [commands[label] for label in expected])
        self.assertEqual([sample["configuration"] for sample in saved["samples"]], expected)
        self.assertEqual([sample["phase"] for sample in saved["samples"]], ["warmup"] * 4 + ["measured"] * 12)
        self.assertEqual([sample["round"] for sample in saved["samples"]], [1] * 8 + [2] * 4 + [3] * 4)
        self.assertEqual(saved["samples"][0]["report"], {"runs": [simulated_run([2, 4])], "extra": "kept"})
        self.assertIn("bin2/t4 vs bin1/t4", output.getvalue())
        self.assertIn("+50.00% ± 0.00 pp (3/3 pairs)", output.getvalue())
        self.assertNotIn("package J/frame", output.getvalue())

    def test_save_json_records_available_binary_sha256(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "bench"
            binary.write_bytes(b"abc")
            binary.chmod(0o700)
            raw = Path(directory) / "raw.json"
            with (patch.object(bench.subprocess, "run", return_value=simulated_process([])),
                  redirect_stdout(io.StringIO())):
                self.assertEqual(bench.main([str(binary), "--threads", "1", "--runs", "1",
                                             "--warmup", "0", "--save-json", str(raw)]), 0)
            saved = json.loads(raw.read_text(encoding="utf-8"))
        self.assertEqual(saved["metadata"]["binary_sha256"], {
            str(binary): "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        })

    def test_frame_mismatch_is_fatal_for_every_identity_field(self):
        for field, changed in [("index", 40), ("outcome", "duplicate"), ("delta_x", 2), ("delta_y", -2),
                               ("count", None)]:
            with self.subTest(field=field):
                matching = simulated_run([2, 4])
                mismatching = simulated_run([2, 4])
                if field == "count":
                    mismatching["frames"].pop()
                else:
                    mismatching["frames"][1][field] = changed
                result = [simulated_process([], run=matching), simulated_process([], run=mismatching)]
                error = io.StringIO()
                output = io.StringIO()
                with (patch.object(bench.subprocess, "run", side_effect=result), redirect_stderr(error),
                      redirect_stdout(output)):
                    status = bench.main(["old", "new", "--threads", "1"])
                self.assertEqual(status, 1)
                self.assertEqual(output.getvalue(), "")
                self.assertIn("bin2/t1, warmup round 1", error.getvalue())
                self.assertIn("mismatch", error.getvalue())
                self.assertIn(field, error.getvalue())

    def test_compares_later_measured_rounds_to_first_run(self):
        matching = simulated_process([])
        changed = simulated_run([2, 4])
        changed["frames"].reverse()
        error = io.StringIO()
        result = [matching, matching, simulated_process([], run=changed)]
        with patch.object(bench.subprocess, "run", side_effect=result), redirect_stderr(error):
            self.assertEqual(bench.main(["bench", "--threads", "1", "--runs", "2"]), 1)
        self.assertIn("measured round 2: frame mismatch", error.getvalue())

    def test_child_failure_reports_context(self):
        error = io.StringIO()
        failed = simulated_process([], status=2, error="unsupported flag")
        with patch.object(bench.subprocess, "run", return_value=failed), redirect_stderr(error):
            self.assertEqual(bench.main(["bench", "--threads", "1", "--warmup", "0"]), 1)
        self.assertIn("bin1/t1, measured round 1: stitch-bench exited with status 2: unsupported flag",
                      error.getvalue())

    def test_check_pixels_forwards_flag_and_accepts_matching_digests(self):
        run = simulated_run([2, 4])
        run["canvas_digest"] = "abc123"
        with (patch.object(bench.subprocess, "run", return_value=simulated_process([], run=run)) as child,
              redirect_stdout(io.StringIO())):
            self.assertEqual(bench.main(["bench", "--threads", "1", "--runs", "1", "--", "--check-pixels"]), 0)
        self.assertEqual(child.call_count, 2)
        for call in child.call_args_list:
            self.assertEqual(call.args[0][-1], "--check-pixels")

    def test_check_pixels_rejects_invalid_digest_even_in_first_warmup(self):
        for fields in ({}, {"canvas_digest": ""}, {"canvas_digest": "  "}, {"canvas_digest": 123}):
            with self.subTest(fields=fields):
                run = simulated_run([2, 4]) | fields
                error = io.StringIO()
                with (patch.object(bench.subprocess, "run", return_value=simulated_process([], run=run)),
                      redirect_stderr(error)):
                    self.assertEqual(bench.main(["bench", "--threads", "1", "--", "--check-pixels"]), 1)
                self.assertIn("warmup round 1: expected a non-empty canvas_digest", error.getvalue())

    def test_check_pixels_rejects_a_different_digest_in_either_phase(self):
        first = simulated_process([], run=simulated_run([2, 4]) | {"canvas_digest": "abc123"})
        changed = simulated_process([], run=simulated_run([2, 4]) | {"canvas_digest": "def456"})
        for warmup, phase in [(2, "warmup round 2"), (1, "measured round 1")]:
            with self.subTest(phase=phase):
                error = io.StringIO()
                with patch.object(bench.subprocess, "run", side_effect=[first, changed]), redirect_stderr(error):
                    self.assertEqual(bench.main(["bench", "--threads", "1", "--warmup", str(warmup),
                                                 "--", "--check-pixels"]), 1)
                self.assertIn(f"{phase}: canvas_digest mismatch", error.getvalue())
                self.assertIn("reference: bin1/t1, warmup round 1", error.getvalue())

    def test_package_energy_uses_measured_frame_counts_and_paired_rounds(self):
        reports = {
            "old": iter([{"package_joules": 600}, {"package_joules": 4},
                         {"package_joules": 20, "energy_source": None}, {"package_joules": 200}]),
            "new": iter({"package_joules": joules, "energy_source": "powercap"}
                        for joules in (800, 2, 40, 150)),
        }

        def run(command, **kwargs):
            return simulated_process(command, run=simulated_run([2, 4]) | next(reports[command[0]]))

        output = io.StringIO()
        with (tempfile.TemporaryDirectory() as directory,
              patch.object(bench.shutil, "which", return_value=None),
              patch.object(bench.subprocess, "run", side_effect=run), redirect_stdout(output)):
            raw = Path(directory) / "raw.json"
            self.assertEqual(bench.main(["old", "new", "--threads", "1", "--runs", "3",
                                         "--save-json", str(raw)]), 0)
            saved = json.loads(raw.read_text(encoding="utf-8"))

        self.assertEqual(saved["schema_version"], 1)
        self.assertEqual(saved["samples"][1]["report"]["runs"][0],
                         simulated_run([2, 4]) | {"package_joules": 800, "energy_source": "powercap"})
        self.assertIn("10.0000±8.0000", output.getvalue())
        self.assertIn("20.0000±19.0000", output.getvalue())
        self.assertIn("package J/frame: +25.00% ± 25.00 pp (3/3 pairs)", output.getvalue())

    def test_optional_energy_uses_only_available_readings_and_keeps_round_alignment(self):
        reports = [
            {"package_joules": 2}, {},
            {"package_joules": 12}, {"package_joules": 0},
            {"package_joules": 40}, {"package_joules": 20},
        ]
        children = [simulated_process([], run=simulated_run([2, 4]) | fields) for fields in reports]
        output = io.StringIO()
        with patch.object(bench.subprocess, "run", side_effect=children), redirect_stdout(output):
            self.assertEqual(bench.main(["old", "new", "--threads", "1", "--runs", "3", "--warmup", "0"]), 0)
        self.assertIn("10.5000±9.5000", output.getvalue())
        self.assertIn("8.0000±2.0000", output.getvalue())
        self.assertIn("package J/frame: +50.00% ± 0.00 pp (1/3 pairs)", output.getvalue())

    def test_explicit_energy_flags_are_forwarded_to_each_child(self):
        for flag, source in (("--perf-energy", "perf"), ("--sudo-perf-energy", "sudo-perf")):
            with self.subTest(flag=flag):
                run = simulated_run([2, 4]) | {"package_joules": 6, "energy_source": source}
                output = io.StringIO()
                with (patch.object(bench.subprocess, "run", return_value=simulated_process([], run=run)) as child,
                      redirect_stdout(output)):
                    self.assertEqual(bench.main(["bench", "--threads", "1", "--runs", "1", "--",
                                                 "--synthetic", "20x20x3", flag]), 0)
                self.assertEqual(child.call_count, 2)
                for call in child.call_args_list:
                    self.assertEqual(call.args[0][-3:], ["--synthetic", "20x20x3", flag])
                self.assertIn("3.0000±0.0000", output.getvalue())

    def test_explicit_energy_requires_a_valid_reading_in_both_phases(self):
        for flag, source in (("--perf-energy", "perf"), ("--sudo-perf-energy", "sudo-perf")):
            valid = simulated_process([], run=simulated_run([2, 4]) | {"package_joules": 8, "energy_source": source})
            invalid_readings = [{}] + [{"package_joules": value} for value in
                                       (None, 0, -1, True, "2", float("nan"), float("inf"))]
            for fields in invalid_readings:
                invalid = simulated_process([], run=simulated_run([2, 4]) | fields)
                for children, phase in (([invalid], "warmup round 1"), ([valid, invalid], "measured round 1")):
                    with self.subTest(flag=flag, fields=fields, phase=phase):
                        error = io.StringIO()
                        with patch.object(bench.subprocess, "run", side_effect=children), redirect_stderr(error):
                            self.assertEqual(bench.main(["bench", "--threads", "1", "--runs", "1", "--", flag]), 1)
                        self.assertIn(f"{phase}: expected a finite, positive package_joules reading with {flag}",
                                      error.getvalue())

    def test_different_energy_sources_are_rejected(self):
        for sources in (("powercap", "perf"), ("perf", "sudo-perf"), (None, "perf")):
            with self.subTest(sources=sources):
                children = [simulated_process([], run=simulated_run([2, 4]) |
                                              {"package_joules": 8, "energy_source": source})
                            for source in sources]
                error = io.StringIO()
                with patch.object(bench.subprocess, "run", side_effect=children), redirect_stderr(error):
                    self.assertEqual(bench.main(["old", "new", "--threads", "1", "--warmup", "0"]), 1)
                self.assertIn("bin2/t1, measured round 1: energy_source mismatch", error.getvalue())
                self.assertIn(f"expected {sources[0] or 'powercap'!r}, got {sources[1]!r}", error.getvalue())

    def test_metrics_and_variability(self):
        run = simulated_run(list(range(1, 101)))
        self.assertEqual(bench.round_metrics(run), (50.5, 95, 99, 101, 25.25))
        self.assertEqual(bench.median_mad([1, 3, 4, 7, 20]), (4, 3))

    def test_improvement_uses_paired_ratios_before_taking_median(self):
        args = bench.parse_args(["old", "new", "--threads", "1"])
        output = io.StringIO()
        # Ratios give +50%, -100%, +50%; comparing the two medians would give -100%.
        rows = {"bin1/t1": [(n,) * 5 for n in (2, 10, 100)], "bin2/t1": [(n,) * 5 for n in (1, 20, 50)]}
        with redirect_stdout(output):
            bench.report(args, {"bin1/t1": ["old"], "bin2/t1": ["new"]}, rows)
        self.assertIn("+50.00% ± 0.00 pp (3/3 pairs)", output.getvalue())


if __name__ == "__main__":
    unittest.main()
