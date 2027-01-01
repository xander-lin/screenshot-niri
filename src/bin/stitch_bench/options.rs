use std::path::PathBuf;

use super::{BenchResult, Input};

/// Only an explicit request may launch a collector. The default tries the
/// current user's powercap access and keeps timing when it is unavailable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum EnergyMode {
    #[default]
    Powercap,
    Perf,
    SudoPerf,
}

pub(super) struct Options {
    pub(super) input: Input,
    pub(super) no_preview: bool,
    pub(super) threads: usize,
    pub(super) warmup: usize,
    pub(super) runs: usize,
    pub(super) fps: u32,
    pub(super) paced: bool,
    pub(super) raw_dedup: bool,
    pub(super) json: bool,
    pub(super) overlay: Option<(u32, u32)>,
    pub(super) allocations: bool,
    pub(super) check_pixels: bool,
    pub(super) energy: EnergyMode,
}

pub(super) const HELP: &str = "\
stitch-bench --dir DIR [OPTIONS]
stitch-bench --synthetic WxHxN [--step PIXELS] [--horizontal] [OPTIONS]

  --no-preview    Only measure stitching
  --overlay WxH   Also draw the preview into a WxH output buffer
  --threads N    Maximum threads per stage, including the caller (1..=4; default 4)
  --warmup N     Whole replay runs before timing (default 0)
  --runs N       Measured replay runs, each with fresh state (default 1)
  --fps N        Per-frame time budget (1..=240, default 30)
  --paced        Start frames on an FPS schedule; catch up if late
  --raw-dedup    Apply the app's sampled duplicate filter before stitching
  --allocations  Count allocations in a separate untimed replay
  --check-pixels Include a checksum of the final canvas after timing
  --perf-energy  Require package energy from /usr/bin/perf stat
  --sudo-perf-energy  Run only the fixed perf collector via sudo -n
                 (default: try reading powercap directly, no external commands)
  --json         Write one JSON object to stdout";

impl Options {
    pub(super) fn parse(mut arguments: impl Iterator<Item = String>) -> BenchResult<Option<Self>> {
        let mut directory = None;
        let mut synthetic = None;
        let mut no_preview = false;
        let mut horizontal = false;
        let mut step = None;
        let mut threads = 4;
        let mut warmup = 0;
        let mut runs = 1;
        let mut fps = 30;
        let mut paced = false;
        let mut raw_dedup = false;
        let mut json = false;
        let mut overlay = None;
        let mut allocations = false;
        let mut check_pixels = false;
        let mut energy = EnergyMode::default();
        while let Some(argument) = arguments.next() {
            let mut value = || {
                arguments
                    .next()
                    .filter(|value| !value.starts_with('-'))
                    .ok_or_else(|| format!("{argument} needs a value"))
            };
            match argument.as_str() {
                "--dir" | "-d" => {
                    directory = Some(PathBuf::from(value()?));
                }
                "--synthetic" | "-s" => {
                    let spec = value()?;
                    let (dimensions, count) =
                        spec.rsplit_once('x').ok_or("--synthetic expects WxHxN")?;
                    let (width, height) = size("--synthetic", dimensions)?;
                    let count = number("--synthetic frame count", count)?;
                    if count < 2 {
                        return Err("--synthetic needs at least two frames".into());
                    }
                    synthetic = Some((width, height, count));
                }
                "--no-preview" => no_preview = true,
                "--horizontal" => horizontal = true,
                "--step" => step = Some(positive("--step", &value()?)?),
                "--threads" => {
                    threads = number("--threads", &value()?)?;
                    if !(1..=4).contains(&threads) {
                        return Err("--threads must be in 1..=4".into());
                    }
                }
                "--warmup" => warmup = number("--warmup", &value()?)?,
                "--runs" => {
                    runs = number("--runs", &value()?)?;
                    if runs == 0 {
                        return Err("--runs must be at least 1".into());
                    }
                }
                "--fps" => fps = positive("--fps", &value()?)?,
                "--paced" => paced = true,
                "--raw-dedup" => raw_dedup = true,
                "--json" => json = true,
                "--overlay" => overlay = Some(size("--overlay", &value()?)?),
                "--allocations" => allocations = true,
                "--check-pixels" => check_pixels = true,
                "--perf-energy" | "--sudo-perf-energy" => {
                    if energy != EnergyMode::Powercap {
                        return Err("choose only one energy collector".into());
                    }
                    energy = if argument == "--perf-energy" {
                        EnergyMode::Perf
                    } else {
                        EnergyMode::SudoPerf
                    };
                }
                "--help" | "-h" => return Ok(None),
                other => return Err(format!("unknown argument: {other}").into()),
            }
        }

        let input = match (directory, synthetic) {
            (None, Some((width, height, count))) => Input::Synthetic {
                width,
                height,
                count,
                step: step.unwrap_or(40),
                horizontal,
            },
            (Some(dir), None) if !horizontal && step.is_none() => Input::Directory(dir),
            (Some(_), None) => return Err("--horizontal and --step require --synthetic".into()),
            _ => return Err("specify exactly one input: --dir or --synthetic".into()),
        };
        if no_preview && overlay.is_some() {
            return Err("--no-preview conflicts with --overlay".into());
        }
        if fps > screenshot_rs_rebuild::config::MAX_FRAME_RATE_LIMIT {
            return Err("--fps must be in 1..=240".into());
        }
        Ok(Some(Self {
            input,
            no_preview,
            threads,
            warmup,
            runs,
            fps,
            paced,
            raw_dedup,
            json,
            overlay,
            allocations,
            check_pixels,
            energy,
        }))
    }
}

fn number<T: std::str::FromStr>(flag: &str, value: &str) -> BenchResult<T> {
    value
        .parse()
        .map_err(|_| format!("{flag} expects an integer").into())
}

fn positive(flag: &str, value: &str) -> BenchResult<u32> {
    let value = number(flag, value)?;
    if value == 0 {
        return Err(format!("{flag} expects a positive integer").into());
    }
    Ok(value)
}

fn size(flag: &str, value: &str) -> BenchResult<(u32, u32)> {
    let (width, height) = value
        .split_once('x')
        .ok_or_else(|| format!("{flag} expects WxH"))?;
    let width = positive(flag, width)?;
    let height = positive(flag, height)?;
    // A BGRA stride must fit in u32 and preview coordinates in i32.
    if width.checked_mul(4).is_none() || height > i32::MAX as u32 {
        return Err(format!("{flag} dimensions are too large").into());
    }
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> BenchResult<Option<Options>> {
        Options::parse(args.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn defaults_and_new_options() {
        let defaults = parse("-d corpus").unwrap().unwrap();
        assert_eq!(
            (
                defaults.threads,
                defaults.warmup,
                defaults.runs,
                defaults.fps
            ),
            (4, 0, 1, 30)
        );
        assert!(!defaults.no_preview && !defaults.paced && !defaults.json && !defaults.allocations);
        assert_eq!(defaults.overlay, None);
        assert_eq!(defaults.energy, EnergyMode::Powercap);
        for (flag, mode) in [
            ("--perf-energy", EnergyMode::Perf),
            ("--sudo-perf-energy", EnergyMode::SudoPerf),
        ] {
            assert_eq!(
                parse(&format!("-d frames {flag}")).unwrap().unwrap().energy,
                mode
            );
        }

        let options = parse("-s 20x30x5 --threads 1 --warmup 2 --runs 3 --fps 60 --paced --json --overlay 30x40 --allocations --horizontal --step 7")
            .unwrap()
            .unwrap();
        assert_eq!(
            (options.threads, options.warmup, options.runs, options.fps),
            (1, 2, 3, 60)
        );
        assert!(options.paced && options.json && options.allocations);
        assert_eq!(options.overlay, Some((30, 40)));
        assert!(matches!(
            options.input,
            Input::Synthetic {
                width: 20,
                height: 30,
                count: 5,
                step: 7,
                horizontal: true
            }
        ));
    }

    #[test]
    fn rejects_invalid_values_and_conflicts() {
        for flags in [
            "--threads 0",
            "--threads 5",
            "--threads",
            "--runs 0",
            "--warmup -1",
            "--fps 0",
            "--fps 241",
            "--fps NaN",
            "--perf-energy --sudo-perf-energy",
            "--overlay 0x40",
            "--overlay 1x2x3",
            "--overlay 4294967295x1",
            "--overlay 30x40 --no-preview",
            "--step 0",
            "--dir corpus",
        ] {
            assert!(parse(&format!("-s 20x30x5 {flags}")).is_err(), "{flags}");
        }
        for args in [
            "",
            "-s 20x30x1",
            "-s 0x30x5",
            "--dir corpus --horizontal",
            "--dir corpus --step 4",
        ] {
            assert!(parse(args).is_err(), "{args}");
        }
    }
}
