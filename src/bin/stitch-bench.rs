//! Measures the stitcher and live preview on a decoded corpus or a deterministic
//! synthetic scroll. `replay-frames` is the separate placement oracle.
//!
//! The first frame sets up the canvas and preview before measurement. Total
//! time is measured directly from frame processing start to finish, without
//! any pacing wait. Allocation accounting uses a separate untimed replay.

#[path = "stitch_bench/allocations.rs"]
mod allocations;
#[path = "stitch_bench/energy.rs"]
mod energy;
#[path = "stitch_bench/options.rs"]
mod options;
#[path = "stitch_bench/perf_energy.rs"]
mod perf_energy;
#[path = "stitch_bench/report.rs"]
mod report;

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use screenshot_rs_rebuild::app::{BenchmarkPreview, RawFrameDedup};
use screenshot_rs_rebuild::image::Image;
use screenshot_rs_rebuild::stitch::{
    with_thread_limit, FrameScreenOffset, ImageRgbView, PushResult, RawStitcher,
};
use screenshot_rs_rebuild::wayland::screencopy::{CaptureOutputRegion, Region};
use screenshot_rs_rebuild::wayland::selection::LongDirection;
use serde::Serialize;
use wayland_client::protocol::wl_shm::Format;

use allocations::{AllocationReport, Sample};
use options::{EnergyMode, Options};
use report::{ms, FrameSample, FrameTimes, ResourceSnapshot, RunReport};

type BenchResult<T> = Result<T, Box<dyn Error>>;
type FrameGeometry = (FrameScreenOffset, u32, u32);

enum Input {
    Directory(PathBuf),
    Synthetic {
        width: u32,
        height: u32,
        count: u32,
        step: u32,
        horizontal: bool,
    },
}

impl Input {
    fn load(&self) -> BenchResult<(String, Vec<BenchFrame>)> {
        match *self {
            Self::Directory(ref dir) => Ok((dir.display().to_string(), corpus(dir)?)),
            Self::Synthetic {
                width,
                height,
                count,
                step,
                horizontal,
            } => {
                let direction = if horizontal {
                    LongDirection::Right
                } else {
                    LongDirection::Down
                };
                let label = format!(
                    "{width}x{height} synthetic {direction:?}, {count} frames, {step} px step"
                );
                let frames = synthetic_page(width, height, count, step, horizontal)?
                    .into_iter()
                    .map(|image| BenchFrame {
                        image,
                        offset: FrameScreenOffset::default(),
                        direction: Some(direction),
                    })
                    .collect();
                Ok((label, frames))
            }
        }
    }
}

struct BenchFrame {
    image: Image,
    offset: FrameScreenOffset,
    direction: Option<LongDirection>,
}

fn corpus(dir: &Path) -> BenchResult<Vec<BenchFrame>> {
    // The manifest supplies the capture geometry and direction hints, and PNG
    // decoding happens before any run so it is never attributed to stitching.
    let entries = screenshot_rs_rebuild::corpus::load_frames(dir)?;
    if entries.len() < 2 {
        return Err(format!(
            "need at least two frames in {}, found {}",
            dir.display(),
            entries.len()
        )
        .into());
    }
    entries
        .iter()
        .map(|entry| {
            Ok(BenchFrame {
                image: screenshot_rs_rebuild::corpus::load_png(&entry.path)?,
                offset: entry.offset,
                direction: entry.direction,
            })
        })
        .collect()
}

fn bgra_len(width: u32, height: u32) -> BenchResult<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&bytes| bytes <= isize::MAX as usize)
        .ok_or_else(|| "synthetic dimensions exceed the addressable buffer size".into())
}

/// A deterministic page cropped into frames, with no wraparound. The step
/// determines how much fresh canvas each frame adds (40 px at 30 fps gives
/// 1,200 px/s), so it materially changes allocation and push costs.
fn synthetic_page(
    width: u32,
    height: u32,
    count: u32,
    step: u32,
    horizontal: bool,
) -> BenchResult<Vec<Image>> {
    let (across, along) = if horizontal {
        (height, width)
    } else {
        (width, height)
    };
    let page_height = count
        .checked_add(2)
        .and_then(|count| step.checked_mul(count))
        .and_then(|travel| along.checked_add(travel))
        .filter(|&height| height <= i32::MAX as u32)
        .ok_or("synthetic frame count and step make the scroll too long")?;
    let frame_len = bgra_len(width, height)?;
    let page_len = bgra_len(across, page_height)?;
    let mut page = Vec::new();
    page.try_reserve_exact(page_len)?;
    page.resize(page_len, 0u8);
    for y in 0..page_height {
        for x in 0..across {
            let pixel = (y as usize * across as usize + x as usize) * 4;
            // Horizontal banding and per-line marks preserve text-like matching evidence.
            let texture = ((x / 5 + y / 3) % 23) as u8;
            let line = ((y % 251 * 7) % 251) as u8;
            page[pixel] = 200u8.wrapping_sub(texture).wrapping_sub(line);
            page[pixel + 1] = 205u8.wrapping_sub(texture / 2).wrapping_sub(line / 3);
            page[pixel + 2] = 210u8.wrapping_sub(texture / 3).wrapping_sub(line / 7);
            page[pixel + 3] = 255;
        }
    }

    let mut frames = Vec::new();
    frames.try_reserve_exact(count as usize)?;
    for index in 0..count {
        let start = (index * step) as usize * across as usize * 4;
        let crop = &page[start..start + frame_len];
        let mut data = Vec::new();
        data.try_reserve_exact(frame_len)?;
        if horizontal {
            // Transpose before timing: the same page and evidence on either axis.
            data.resize(frame_len, 0);
            for (i, pixel) in crop.as_chunks::<4>().0.iter().enumerate() {
                let x = i / height as usize;
                let y = i % height as usize;
                let dst = (y * width as usize + x) * 4;
                data[dst..dst + 4].copy_from_slice(pixel);
            }
        } else {
            data.extend_from_slice(crop);
        }
        frames.push(Image {
            width,
            height,
            stride: width * 4,
            format: Format::Argb8888,
            data,
        });
    }
    Ok(frames)
}

struct Replay {
    stitcher: RawStitcher,
    dedup: Option<RawFrameDedup>,
    preview: Option<BenchmarkPreview>,
    draw: bool,
    warning: bool,
}

impl Replay {
    fn new(options: &Options, geometry: &[FrameGeometry], first: &BenchFrame) -> BenchResult<Self> {
        let mut replay = Self {
            stitcher: RawStitcher::new(),
            dedup: options.raw_dedup.then(RawFrameDedup::default),
            preview: (!options.no_preview)
                .then(|| BenchmarkPreview::new(options.overlay, geometry))
                .transpose()?,
            draw: options.overlay.is_some(),
            warning: false,
        };
        replay.frame::<false>(first)?;
        Ok(replay)
    }

    fn frame<const TIMED: bool>(
        &mut self,
        frame: &BenchFrame,
    ) -> BenchResult<(PushResult, FrameTimes)> {
        let started = TIMED.then(Instant::now);
        let mut times = FrameTimes::default();
        if let Some(filter) = &mut self.dedup {
            // Only equality matters to this gate. In a recording the frame's
            // offset and dimensions identify a change in the capture region.
            let region = CaptureOutputRegion {
                output_name: 0,
                region: Region {
                    x: frame.offset.x,
                    y: frame.offset.y,
                    width: frame.image.width as i32,
                    height: frame.image.height as i32,
                },
                dst_x: 0,
                dst_y: 0,
            };
            let skip = filter.should_skip(region, &frame.image);
            times.dedup_ms = started.map(|time| ms(time.elapsed()));
            if skip {
                times.raw_skipped = true;
                times.total_ms = times.dedup_ms.unwrap_or_default();
                return Ok((PushResult::Duplicate, times));
            }
        }
        let view = ImageRgbView::new(&frame.image)?;
        let push_started = TIMED.then(Instant::now);
        let outcome =
            self.stitcher
                .push_frame_with_offset(&view, &view, frame.direction, frame.offset)?;
        times.push_ms = push_started.map_or(0.0, |time| ms(time.elapsed()));
        let accepted = matches!(
            outcome,
            PushResult::Initialized | PushResult::Accepted { .. }
        );
        let warning = match outcome {
            PushResult::NoMatch => true,
            _ if accepted => false,
            _ => self.warning,
        };
        // The UI changes the warning border on the existing snapshot before
        // installing the recovered frame. Both draws contribute to this frame.
        if self.draw && warning != self.warning {
            let started = TIMED.then(Instant::now);
            self.preview.as_mut().unwrap().draw(warning);
            times.draw_ms = started.map(|time| ms(time.elapsed()));
            self.warning = warning;
        }
        if accepted {
            if let (Some(preview), Some(stitched)) = (&mut self.preview, self.stitcher.stitched()) {
                let preview_started = TIMED.then(Instant::now);
                preview.update(
                    stitched,
                    frame.offset,
                    frame.image.width,
                    frame.image.height,
                )?;
                times.preview_ms = preview_started.map(|time| ms(time.elapsed()));
                if self.draw {
                    let draw_started = TIMED.then(Instant::now);
                    preview.draw(false);
                    times.draw_ms = draw_started
                        .map(|time| ms(time.elapsed()) + times.draw_ms.unwrap_or_default());
                }
            }
        }
        times.total_ms = started.map_or(0.0, |time| ms(time.elapsed()));
        Ok((outcome, times))
    }
}

fn pace(start: Option<Instant>, index: usize, fps: u32) {
    if let Some(start) = start {
        // Use the original epoch to avoid accumulating sleep overshoot or rounding drift.
        let offset = Duration::from_secs_f64(index as f64 / f64::from(fps));
        let delay = offset.saturating_sub(start.elapsed());
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
}

fn measure(
    run: usize,
    options: &Options,
    frames: &[BenchFrame],
    geometry: &[FrameGeometry],
    budget_ms: f64,
) -> BenchResult<RunReport> {
    let mut replay = Replay::new(options, geometry, &frames[0])?;
    // Fault in the report's storage before counting the replay's page faults.
    let mut samples: Vec<_> = (1..frames.len())
        .map(|index| {
            FrameSample::new(
                index,
                PushResult::Initialized,
                FrameTimes::default(),
                Default::default(),
            )
        })
        .collect();
    std::hint::black_box(&mut samples);
    // Start after decoding, initialization and allocation of the report. An
    // explicitly requested collector must succeed, even during comparisons.
    let powercap = (options.energy == EnergyMode::Powercap).then(energy::Energy::start);
    let perf = match options.energy {
        EnergyMode::Powercap => None,
        mode => Some(perf_energy::PerfEnergy::start(
            mode == EnergyMode::SudoPerf,
        )?),
    };
    let usage_start = ResourceSnapshot::read()?;
    let started = Instant::now();
    for (index, (frame, sample)) in frames[1..].iter().zip(&mut samples).enumerate() {
        pace(options.paced.then_some(started), index, options.fps);
        let (outcome, mut times) = replay.frame::<true>(frame)?;
        if options.paced {
            times.completion_ms = Some(ms(started.elapsed()) - index as f64 * budget_ms);
        }
        *sample = FrameSample::new(
            index + 1,
            outcome,
            times,
            replay.stitcher.last_profile_breakdown(),
        );
    }
    let wall_ms = ms(started.elapsed());
    let mut resources = ResourceSnapshot::read()?.since(&usage_start);
    if let Some(perf) = perf {
        resources.package_joules = Some(perf.finish()?);
        resources.energy_source = Some(if options.energy == EnergyMode::SudoPerf {
            "sudo-perf"
        } else {
            "perf"
        });
    } else if let Some(counter) = powercap {
        match counter.and_then(energy::Energy::finish) {
            Ok(joules) => {
                resources.package_joules = Some(joules);
                resources.energy_source = Some("powercap");
            }
            Err(err) => resources.energy_unavailable = Some(err.to_string()),
        }
    }
    let canvas = replay
        .stitcher
        .stitched()
        .map(|stitched| stitched.memory_report());
    let mut report = RunReport::new(run, samples, budget_ms, wall_ms, resources, canvas);
    if options.check_pixels {
        // Include transparent gaps. Reading all tiles changes the resident
        // working set, so do this only after sampling the memory report.
        let canvas = replay.stitcher.stitched().ok_or("missing canvas")?;
        let image = screenshot_rs_rebuild::stitch::image_from_stitched_frame(canvas)?;
        let digest = image
            .data
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
            });
        report.canvas_digest = Some(format!("{}x{}:{digest:016x}", image.width, image.height));
    }
    Ok(report)
}

#[derive(Serialize)]
struct BenchmarkReport<'a> {
    input: &'a str,
    threads: usize,
    warmup: usize,
    fps: u32,
    budget_ms: f64,
    paced: bool,
    raw_dedup: bool,
    preview: bool,
    overlay: Option<(u32, u32)>,
    allocations: Option<AllocationReport>,
    runs: Vec<RunReport>,
}

fn main() -> BenchResult<()> {
    let Some(options) = Options::parse(std::env::args().skip(1))? else {
        println!("{}", options::HELP);
        return Ok(());
    };
    let (label, frames) = options.input.load()?;
    let geometry: Vec<_> = frames
        .iter()
        .map(|frame| (frame.offset, frame.image.width, frame.image.height))
        .collect();
    let budget_ms = 1e3 / f64::from(options.fps);

    for _ in 0..options.warmup {
        with_thread_limit(options.threads, || -> BenchResult<()> {
            let mut replay = Replay::new(&options, &geometry, &frames[0])?;
            let start = options.paced.then(Instant::now);
            for (index, frame) in frames[1..].iter().enumerate() {
                pace(start, index, options.fps);
                replay.frame::<false>(frame)?;
            }
            Ok(())
        })?;
    }
    let runs = (1..=options.runs)
        .map(|run| {
            with_thread_limit(options.threads, || {
                measure(run, &options, &frames, &geometry, budget_ms)
            })
        })
        .collect::<BenchResult<Vec<_>>>()?;
    let allocations = options
        .allocations
        .then(|| {
            with_thread_limit(options.threads, || -> BenchResult<AllocationReport> {
                let mut replay = Replay::new(&options, &geometry, &frames[0])?;
                let mut report = AllocationReport::default();
                for (index, frame) in frames[1..].iter().enumerate() {
                    let sample = Sample::start();
                    let (outcome, _) = replay.frame::<false>(frame)?;
                    report.record(
                        index + 1,
                        sample.finish(),
                        matches!(outcome, PushResult::Accepted { .. }),
                    );
                }
                Ok(report)
            })
        })
        .transpose()?;

    if options.json {
        let mut stdout = io::BufWriter::new(io::stdout().lock());
        serde_json::to_writer(
            &mut stdout,
            &BenchmarkReport {
                input: &label,
                threads: options.threads,
                warmup: options.warmup,
                fps: options.fps,
                budget_ms,
                paced: options.paced,
                raw_dedup: options.raw_dedup,
                preview: !options.no_preview,
                overlay: options.overlay,
                allocations,
                runs,
            },
        )?;
        writeln!(stdout)?;
        stdout.flush()?;
    } else {
        let pacing = if options.paced { ", paced" } else { "" };
        let overlay = options.overlay.map_or_else(String::new, |(width, height)| {
            format!(", overlay {width}x{height}")
        });
        println!(
            "{label} (up to {} threads, {} fps{pacing}{overlay})",
            options.threads, options.fps
        );
        for run in runs {
            run.print(budget_ms);
        }
        if let Some(allocations) = allocations {
            allocations.print();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_skips_are_measured_but_never_charged_as_pushes() {
        let options = Options::parse(
            "-s 32x40x2 --raw-dedup --paced --check-pixels"
                .split_whitespace()
                .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        let (_, mut frames) = options.input.load().unwrap();
        frames[1].image = frames[0].image.clone();
        let geometry = [(FrameScreenOffset::default(), 32, 40); 2];
        let result = measure(1, &options, &frames, &geometry, 1e3 / 30.0).unwrap();
        let json = serde_json::to_value(result).unwrap();
        assert_eq!(json["frames"][0]["outcome"], "raw-skip");
        assert!(json["canvas_digest"]
            .as_str()
            .unwrap()
            .starts_with("32x40:"));
        assert_eq!(json["dedup"]["count"], 1);
        assert_eq!(json["completion"]["count"], 1);
        assert_eq!(json["slowest_pushes"], serde_json::json!([]));
        assert!(json["push"].is_null() && json["preview"].is_null());
    }

    #[test]
    fn each_run_initializes_first_frame_and_draws_after_acceptance() {
        let options = Options::parse(
            [
                "--synthetic",
                "32x40x2",
                "--overlay",
                "64x64",
                "--threads",
                "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        let (_, mut frames) = options.input.load().unwrap();
        // A known geometry step is accepted independently of matcher heuristics.
        frames[1].offset.y = 3;
        let geometry: Vec<_> = frames
            .iter()
            .map(|frame| (frame.offset, frame.image.width, frame.image.height))
            .collect();
        for run in 1..=2 {
            let report =
                with_thread_limit(1, || measure(run, &options, &frames, &geometry, 1e3 / 30.0))
                    .unwrap();
            let json = serde_json::to_value(report).unwrap();
            let samples = json["frames"].as_array().unwrap();
            assert_eq!(samples.len(), 1);
            assert_eq!(samples[0]["index"], 1);
            assert_eq!(samples[0]["outcome"], "accepted");
            assert_eq!(samples[0]["delta_y"], 3);
            assert!(samples[0]["preview_ms"].is_number());
            assert!(samples[0]["draw_ms"].is_number());
        }
    }
}
