#!/usr/bin/env python3
"""Compare stitch-bench runs with the same input and frame outcomes."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import sys


METRICS = ("mean", "p95", "p99", "process CPU/frame", "main CPU/frame")
ENERGY_METRIC = "package J/frame"
ENERGY_FLAGS = ("--perf-energy", "--sudo-perf-energy")
FRAME_FIELDS = ("index", "outcome", "delta_x", "delta_y")


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="With --check-pixels after --, every run must report the same non-empty canvas digest. "
        "With --perf-energy or --sudo-perf-energy after --, every run must report positive package energy. "
        "Example: %(prog)s old/stitch-bench new/stitch-bench --threads 1 4 "
        "--save-json compare.json -- --synthetic 1280x720x30 --check-pixels",
    )
    parser.add_argument("binary", nargs="+", metavar="BIN", help="one or two binaries; first is the version baseline")
    parser.add_argument("--threads", type=int, choices=range(1, 5), nargs="+", default=[1, 2, 3, 4],
                        help="thread caps, listed after BIN (default: 1 2 3 4); first is the thread baseline")
    parser.add_argument("--runs", type=int, default=7, help="measured rounds (default: 7)")
    parser.add_argument("--warmup", type=int, default=1, help="warmup rounds (default: 1)")
    parser.add_argument("--save-json", type=Path, help="save all child JSON reports and run metadata")
    split = argv.index("--") if "--" in argv else len(argv)
    args = parser.parse_args(argv[:split])
    args.input_args = argv[split + 1:]
    if len(args.binary) > 2:
        parser.error("expected one or two binaries")
    if len(set(args.threads)) != len(args.threads):
        parser.error("thread caps must be distinct")
    if args.runs < 1 or args.warmup < 0:
        parser.error("--runs must be positive and --warmup non-negative")
    for arg in args.input_args:
        if arg.split("=", 1)[0] in ("--threads", "--json", "--runs", "--warmup"):
            parser.error(f"{arg} is controlled by bench-compare.py")
    return args


def read_run(command):
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip()
        raise ValueError(f"stitch-bench exited with status {result.returncode}: {detail}")
    payload = json.loads(result.stdout)
    runs = payload["runs"]
    if not isinstance(runs, list) or len(runs) != 1:
        raise ValueError("expected exactly one run in stitch-bench JSON")
    run = runs[0]
    if not isinstance(run["frames"], list) or not run["frames"]:
        raise ValueError("expected a non-empty frame list")
    return payload, run


def frame_identity(frames):
    identities = []
    for position, frame in enumerate(frames, 1):
        index, outcome, dx, dy = (frame[key] for key in FRAME_FIELDS)
        if (type(index) is not int or not isinstance(outcome, str)
                or any(delta is not None and type(delta) is not int for delta in (dx, dy))):
            raise ValueError(f"invalid frame identity at position {position}")
        identities.append((index, outcome, dx, dy))
    return identities


def check_frames(expected, actual):
    if len(expected) != len(actual):
        raise ValueError(f"frame count mismatch: expected {len(expected)}, got {len(actual)}")
    for position, (left, right) in enumerate(zip(expected, actual), 1):
        for field, old, new in zip(FRAME_FIELDS, left, right):
            if old != new:
                raise ValueError(f"frame mismatch at position {position} (expected index {left[0]}): "
                                 f"{field}: expected {old!r}, got {new!r}")


def milliseconds(record, key):
    value = record[key]
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
        raise ValueError(f"{key} must be a finite, non-negative number")
    return value


def round_metrics(run):
    times = sorted(milliseconds(frame, "total_ms") for frame in run["frames"])
    count = len(times)
    return (statistics.mean(times), times[math.ceil(0.95 * count) - 1],
            times[math.ceil(0.99 * count) - 1], milliseconds(run, "cpu_ms") / count,
            milliseconds(run, "main_cpu_ms") / count)


def package_energy_per_frame(run, energy_flag):
    joules = run.get("package_joules")
    if type(joules) in (int, float) and 0 < joules <= sys.float_info.max:
        return joules / len(run["frames"])
    if energy_flag:
        raise ValueError(f"expected a finite, positive package_joules reading with {energy_flag}")
    return None


def measure(args, commands):
    labels = list(commands)
    check_pixels = "--check-pixels" in args.input_args
    energy_flag = next((flag for flag in ENERGY_FLAGS if flag in args.input_args), None)
    measured = {label: [] for label in labels}
    energy_per_frame = {label: [] for label in labels}
    raw_samples = []
    reference = None
    energy_reference = None
    for step in range(args.warmup + args.runs):
        warmup = step < args.warmup
        phase = "warmup" if warmup else "measured"
        round_number = step + 1 if warmup else step + 1 - args.warmup
        start = step % len(labels)
        for label in labels[start:] + labels[:start]:
            context = f"{label}, {phase} round {round_number}"
            try:
                payload, run = read_run(commands[label])
                identity = frame_identity(run["frames"])
                if check_pixels:
                    digest = run.get("canvas_digest")
                    if not isinstance(digest, str) or not digest.strip():
                        raise ValueError("expected a non-empty canvas_digest with --check-pixels")
                if reference is None:
                    reference = identity
                    reference_context = context
                    if check_pixels:
                        reference_digest = digest
                else:
                    try:
                        check_frames(reference, identity)
                    except ValueError as exc:
                        raise ValueError(f"{exc}; reference: {reference_context}") from exc
                    if check_pixels and digest != reference_digest:
                        raise ValueError(f"canvas_digest mismatch: expected {reference_digest!r}, "
                                         f"got {digest!r}; reference: {reference_context}")
                metrics = round_metrics(run)
                energy = package_energy_per_frame(run, energy_flag)
                if energy is not None:
                    source = run.get("energy_source")
                    if source is None:
                        source = "powercap"  # Older stitch-bench versions only measured powercap.
                    if source not in ("powercap", "perf", "sudo-perf"):
                        raise ValueError(f"invalid energy_source: {source!r}")
                    if energy_reference is None:
                        energy_reference = (source, context)
                    elif source != energy_reference[0]:
                        expected_source, source_context = energy_reference
                        raise ValueError(f"energy_source mismatch: expected {expected_source!r}, "
                                         f"got {source!r}; reference: {source_context}")
            except (OSError, ValueError, TypeError, KeyError, OverflowError) as exc:
                raise ValueError(f"{context}: {exc}") from exc
            if not warmup:
                measured[label].append(metrics)
                energy_per_frame[label].append(energy)
            if args.save_json:
                raw_samples.append({"phase": phase, "round": round_number,
                                    "configuration": label, "report": payload})
    return measured, raw_samples, energy_per_frame


def median_mad(values):
    median = statistics.median(values)
    return median, statistics.median(abs(value - median) for value in values)


def binary_hashes(binaries):
    hashes = {}
    for binary in dict.fromkeys(binaries):
        executable = shutil.which(binary)
        if executable is None:
            continue
        digest = hashlib.sha256()
        with open(executable, "rb") as source:
            for chunk in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(chunk)
        hashes[binary] = digest.hexdigest()
    return hashes


def report(args, commands, measured, energy_per_frame=None):
    columns = {label: dict(zip(METRICS, zip(*rows))) for label, rows in measured.items()}
    if energy_per_frame and any(value is not None for values in energy_per_frame.values() for value in values):
        for label, values in energy_per_frame.items():
            columns[label][ENERGY_METRIC] = values
    print("Per-frame ms; p95/p99 use nearest rank. Summary: median ± median absolute deviation (MAD).")
    print("Paired improvement: (baseline − candidate) / baseline within each round; positive is better.")
    for label, metrics in columns.items():
        print(f"\n{label}: {commands[label][0]}")
        print("  {:>8}".format("round") + "".join(f"  {metric:>17}" for metric in metrics))
        for number, row in enumerate(zip(*metrics.values()), 1):
            values = ["n/a" if value is None else f"{value:.4f}" for value in row]
            print(f"  {number:>8}" + "".join(f"  {value:>17}" for value in values))
        summary = []
        for values in metrics.values():
            available = [value for value in values if value is not None]
            if available:
                median, mad = median_mad(available)
                summary.append(f"{median:.4f}±{mad:.4f}")
            else:
                summary.append("n/a")
        print("    median" + "".join(f"  {value:>17}" for value in summary))

    baseline_threads = args.threads[0]
    for version in range(1, len(args.binary) + 1):
        for threads in args.threads:
            candidate = f"bin{version}/t{threads}"
            baselines = []
            if threads != baseline_threads:
                baselines.append(f"bin{version}/t{baseline_threads}")
            if version == 2:
                baselines.append(f"bin1/t{threads}")
            for baseline in baselines:
                print(f"\n{candidate} vs {baseline} (paired median improvement ± MAD in percentage points):")
                for metric, old in columns[baseline].items():
                    new = columns[candidate][metric]
                    changes = [(1 - after / before) * 100 for before, after in zip(old, new)
                               if before and after is not None]
                    value = "n/a"
                    if changes:
                        median, mad = median_mad(changes)
                        value = f"{median:+.2f}% ± {mad:.2f} pp"
                    print(f"  {metric:>17}: {value} ({len(changes)}/{len(old)} pairs)")


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    commands = {
        f"bin{version}/t{threads}": [binary, "--threads", str(threads), "--json", "--runs", "1",
                                      "--warmup", "0", *args.input_args]
        for version, binary in enumerate(args.binary, 1)
        for threads in args.threads
    }
    started_at = datetime.now(timezone.utc).isoformat()
    try:
        hashes = binary_hashes(args.binary) if args.save_json else {}
        measured, samples, energy_per_frame = measure(args, commands)
        if args.save_json:
            system = " ".join((platform.system(), platform.release(), platform.machine()))
            metadata = {"started_at": started_at, "platform": system,
                        "python": platform.python_version(), "logical_cpus": os.cpu_count(),
                        "cwd": os.getcwd(), "input_args": args.input_args, "commands": commands,
                        "binary_sha256": hashes,
                        "warmup_rounds": args.warmup, "measured_rounds": args.runs,
                        "schedule": "rotation by one position per round, including warmup"}
            with args.save_json.open("w", encoding="utf-8") as output:
                json.dump({"schema_version": 1, "metadata": metadata, "samples": samples}, output,
                          indent=2, allow_nan=False)
                output.write("\n")
    except (ValueError, OSError) as exc:
        print(f"bench-compare: {exc}", file=sys.stderr)
        return 1
    report(args, commands, measured, energy_per_frame)
    return 0


if __name__ == "__main__":
    sys.exit(main())
