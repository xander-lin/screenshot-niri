use std::io;
use std::mem::MaybeUninit;
use std::time::Duration;

use screenshot_rs_rebuild::stitch::{CanvasMemoryReport, PushResult, StitchProfileBreakdown};
use serde::Serialize;

pub(super) fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

#[derive(Default, Serialize)]
pub(super) struct FrameTimes {
    pub(super) total_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) completion_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) dedup_ms: Option<f64>,
    #[serde(skip)]
    pub(super) raw_skipped: bool,
    pub(super) push_ms: f64,
    pub(super) preview_ms: Option<f64>,
    pub(super) draw_ms: Option<f64>,
}

#[derive(Serialize)]
pub(super) struct FrameSample {
    index: usize,
    outcome: &'static str,
    delta_x: Option<i32>,
    delta_y: Option<i32>,
    #[serde(flatten)]
    times: FrameTimes,
    #[serde(skip)]
    profile: StitchProfileBreakdown,
}

impl FrameSample {
    pub(super) fn new(
        index: usize,
        result: PushResult,
        times: FrameTimes,
        profile: StitchProfileBreakdown,
    ) -> Self {
        let (outcome, delta_x, delta_y) = match result {
            PushResult::Initialized => ("first", None, None),
            PushResult::Accepted { match_info } => (
                "accepted",
                Some(match_info.delta_x),
                Some(match_info.delta_y),
            ),
            PushResult::Duplicate if times.raw_skipped => ("raw-skip", None, None),
            PushResult::Duplicate => ("duplicate", None, None),
            PushResult::Pending => ("pending", None, None),
            PushResult::NoMatch => ("no-match", None, None),
        };
        Self {
            index,
            outcome,
            delta_x,
            delta_y,
            profile: if times.raw_skipped {
                Default::default()
            } else {
                profile
            },
            times,
        }
    }
}

#[derive(Serialize)]
struct Stats {
    count: usize,
    mean: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

impl Stats {
    fn from_samples(samples: impl Iterator<Item = f64>) -> Option<Self> {
        let mut sorted: Vec<_> = samples.collect();
        sorted.sort_unstable_by(f64::total_cmp);
        let max = *sorted.last()?;
        let count = sorted.len();
        let percentile = |fraction: f64| sorted[(count as f64 * fraction).ceil() as usize - 1];
        Some(Self {
            count,
            mean: sorted.iter().sum::<f64>() / count as f64,
            p50: percentile(0.50),
            p95: percentile(0.95),
            p99: percentile(0.99),
            max,
        })
    }

    fn print(&self, label: &str) {
        println!(
            "  {label:7} mean {:6.2}  p50 {:6.2}  p95 {:6.2}  p99 {:6.2}  max {:6.2} ms ({} samples)",
            self.mean, self.p50, self.p95, self.p99, self.max, self.count,
        );
    }
}

pub(super) struct ResourceSnapshot {
    process: libc::rusage,
    main_thread: libc::rusage,
}

impl ResourceSnapshot {
    pub(super) fn read() -> io::Result<Self> {
        fn get(who: libc::c_int) -> io::Result<libc::rusage> {
            let mut usage = MaybeUninit::uninit();
            // SAFETY: the kernel writes a rusage into the supplied storage on success.
            if unsafe { libc::getrusage(who, usage.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { usage.assume_init() })
        }

        Ok(Self {
            process: get(libc::RUSAGE_SELF)?,
            main_thread: get(libc::RUSAGE_THREAD)?,
        })
    }

    pub(super) fn since(&self, start: &Self) -> ResourceReport {
        ResourceReport {
            peak_rss_kib: self.process.ru_maxrss,
            package_joules: None,
            energy_source: None,
            energy_unavailable: None,
            cpu_ms: cpu_ms(&self.process) - cpu_ms(&start.process),
            main_cpu_ms: cpu_ms(&self.main_thread) - cpu_ms(&start.main_thread),
            process: ResourceCounters::between(&start.process, &self.process),
            main_thread: ResourceCounters::between(&start.main_thread, &self.main_thread),
        }
    }
}

fn cpu_ms(usage: &libc::rusage) -> f64 {
    let time_ms = |time: libc::timeval| time.tv_sec as f64 * 1e3 + time.tv_usec as f64 * 1e-3;
    time_ms(usage.ru_utime) + time_ms(usage.ru_stime)
}

#[derive(Serialize)]
pub(super) struct ResourceReport {
    peak_rss_kib: libc::c_long,
    pub(super) package_joules: Option<f64>,
    pub(super) energy_source: Option<&'static str>,
    pub(super) energy_unavailable: Option<String>,
    cpu_ms: f64,
    main_cpu_ms: f64,
    process: ResourceCounters,
    main_thread: ResourceCounters,
}

#[derive(Default, Serialize)]
struct ResourceCounters {
    voluntary_context_switches: libc::c_long,
    involuntary_context_switches: libc::c_long,
    minor_faults: libc::c_long,
    major_faults: libc::c_long,
}

impl ResourceCounters {
    fn between(start: &libc::rusage, end: &libc::rusage) -> Self {
        Self {
            voluntary_context_switches: end.ru_nvcsw - start.ru_nvcsw,
            involuntary_context_switches: end.ru_nivcsw - start.ru_nivcsw,
            minor_faults: end.ru_minflt - start.ru_minflt,
            major_faults: end.ru_majflt - start.ru_majflt,
        }
    }

    fn print(&self, label: &str) {
        println!(
            "  {label:11} context switches {} voluntary / {} involuntary; faults {} minor / {} major",
            self.voluntary_context_switches, self.involuntary_context_switches,
            self.minor_faults, self.major_faults,
        );
    }
}

#[derive(Serialize)]
struct CanvasReport {
    logical_bytes: usize,
    resident_bytes: usize,
    packed_bytes: usize,
    empty_tiles: usize,
    resident_tiles: usize,
    packed_tiles: usize,
    codec: &'static str,
}

impl From<CanvasMemoryReport> for CanvasReport {
    fn from(canvas: CanvasMemoryReport) -> Self {
        Self {
            logical_bytes: canvas.logical_bytes,
            resident_bytes: canvas.resident_bytes,
            packed_bytes: canvas.packed_bytes,
            empty_tiles: canvas.empty_tiles,
            resident_tiles: canvas.resident_tiles,
            packed_tiles: canvas.packed_tiles,
            codec: canvas.codec,
        }
    }
}

#[derive(Serialize)]
pub(super) struct RunReport {
    pub(super) canvas_digest: Option<String>,
    run: usize,
    frames: Vec<FrameSample>,
    accepted: usize,
    total: Option<Stats>,
    dedup: Option<Stats>,
    raw_skipped: usize,
    completion: Option<Stats>,
    missed_deadlines: Option<usize>,
    push: Option<Stats>,
    preview: Option<Stats>,
    draw: Option<Stats>,
    over_budget: usize,
    wall_ms: f64,
    #[serde(flatten)]
    resources: ResourceReport,
    slowest_pushes: Vec<usize>,
    canvas: Option<CanvasReport>,
}

impl RunReport {
    pub(super) fn new(
        run: usize,
        frames: Vec<FrameSample>,
        budget_ms: f64,
        wall_ms: f64,
        resources: ResourceReport,
        canvas: Option<CanvasMemoryReport>,
    ) -> Self {
        let accepted = frames
            .iter()
            .filter(|frame| frame.outcome == "accepted")
            .count();
        let total = Stats::from_samples(frames.iter().map(|frame| frame.times.total_ms));
        let dedup = Stats::from_samples(frames.iter().filter_map(|frame| frame.times.dedup_ms));
        let raw_skipped = frames
            .iter()
            .filter(|frame| frame.times.raw_skipped)
            .count();
        let completion =
            Stats::from_samples(frames.iter().filter_map(|frame| frame.times.completion_ms));
        let missed_deadlines = completion.as_ref().map(|_| {
            frames
                .iter()
                .filter(|frame| {
                    frame
                        .times
                        .completion_ms
                        .is_some_and(|elapsed| elapsed > budget_ms)
                })
                .count()
        });
        let pushed = frames.iter().filter(|frame| !frame.times.raw_skipped);
        let push = Stats::from_samples(pushed.clone().map(|frame| frame.times.push_ms));
        let preview = Stats::from_samples(frames.iter().filter_map(|frame| frame.times.preview_ms));
        let draw = Stats::from_samples(frames.iter().filter_map(|frame| frame.times.draw_ms));
        let over_budget = frames
            .iter()
            .filter(|frame| frame.times.total_ms > budget_ms)
            .count();
        let mut by_push_time: Vec<_> = pushed.collect();
        by_push_time.sort_by(|a, b| b.times.push_ms.total_cmp(&a.times.push_ms));
        let slowest_pushes = by_push_time
            .into_iter()
            .take(5)
            .map(|frame| frame.index)
            .collect();
        Self {
            run,
            canvas_digest: None,
            frames,
            accepted,
            total,
            dedup,
            raw_skipped,
            completion,
            missed_deadlines,
            push,
            preview,
            draw,
            over_budget,
            wall_ms,
            resources,
            slowest_pushes,
            canvas: canvas.map(CanvasReport::from),
        }
    }

    pub(super) fn print(&self, budget_ms: f64) {
        println!(
            "  run {} ({} frames, {} accepted)",
            self.run,
            self.frames.len(),
            self.accepted
        );
        for (label, stats) in [
            ("total", &self.total),
            ("dedup", &self.dedup),
            ("push", &self.push),
            ("preview", &self.preview),
            ("draw", &self.draw),
            ("scheduled-to-finish", &self.completion),
        ] {
            if let Some(stats) = stats {
                stats.print(label);
            }
        }
        println!(
            "  over budget: {}/{} frames ({budget_ms:.2} ms/frame)",
            self.over_budget,
            self.frames.len()
        );
        if self.dedup.is_some() {
            println!("  raw duplicate gate skipped {} frames", self.raw_skipped);
        }
        if let Some(missed) = self.missed_deadlines {
            println!(
                "  missed deadlines including wake-up delay: {missed}/{}",
                self.frames.len()
            );
        }
        if let Some(total) = &self.total {
            println!(
                "  mean total uses {:.0}% of the frame budget",
                total.mean / budget_ms * 100.0
            );
        }
        println!(
            "  run wall {:.2} ms; CPU {:.2} ms process / {:.2} ms main thread",
            self.wall_ms, self.resources.cpu_ms, self.resources.main_cpu_ms,
        );
        self.resources.process.print("process");
        self.resources.main_thread.print("main thread");
        if let Some(digest) = &self.canvas_digest {
            println!("  canvas checksum: {digest}");
        }
        println!(
            "  process peak RSS (including inputs): {} KiB",
            self.resources.peak_rss_kib
        );
        if let Some(joules) = self.resources.package_joules {
            println!(
                "  package energy: {joules:.3} J ({:.4} J/frame, {})",
                joules / self.frames.len() as f64,
                self.resources.energy_source.unwrap_or("unknown")
            );
        } else if let Some(reason) = &self.resources.energy_unavailable {
            println!("  package energy unavailable: {reason}");
        }
        let slow = self
            .slowest_pushes
            .iter()
            .map(|&index| &self.frames[index - 1]);
        let headline: Vec<_> = slow
            .clone()
            .map(|frame| {
                format!(
                    "#{} {:.2} ms {}",
                    frame.index, frame.times.push_ms, frame.outcome
                )
            })
            .collect();
        if !headline.is_empty() {
            println!("  slowest pushes: {}", headline.join(", "));
        }
        // trace-logs + SCREENSHOT_TRACE_PROFILE adds the existing push details.
        for frame in slow.filter(|frame| frame.profile.path.is_some()) {
            let breakdown = frame.profile;
            println!(
                "    #{} {:.2} ms {}: dup {:.2} prep {:.2} bands {:.2} \
                 canvas {:.2} perceptual {:.2} fallback {:.2} apply {:.2} append {:.2}",
                frame.index,
                frame.times.push_ms,
                frame.outcome,
                ms(breakdown.duplicate_check),
                ms(breakdown.frame_prepare),
                ms(breakdown.fixed_bands),
                ms(breakdown.canvas_match),
                ms(breakdown.perceptual_match),
                ms(breakdown.fallback_match),
                ms(breakdown.apply_match),
                ms(breakdown.append_frame),
            );
        }
        if let Some(canvas) = &self.canvas {
            let mib = |bytes: usize| bytes as f64 / (1024.0 * 1024.0);
            println!(
                "  canvas  logical {:5.1} MiB  resident {:5.1} MiB  packed {:5.1} MiB  ({}; {} empty / {} resident / {} packed tiles)",
                mib(canvas.logical_bytes), mib(canvas.resident_bytes), mib(canvas.packed_bytes),
                canvas.codec, canvas.empty_tiles, canvas.resident_tiles, canvas.packed_tiles,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_include_the_tail_and_omit_empty_stages() {
        let stats = Stats::from_samples([8.0, 4.0, 2.0, 1.0, 5.0].into_iter()).unwrap();
        assert_eq!(stats.count, 5);
        assert_eq!(stats.mean, 4.0);
        assert_eq!(stats.p50, 4.0);
        assert_eq!(stats.p95, 8.0);
        assert_eq!(stats.p99, 8.0);
        assert_eq!(stats.max, 8.0);
        assert!(Stats::from_samples(std::iter::empty()).is_none());
    }

    #[test]
    fn json_distinguishes_an_unplaced_frame_from_a_zero_delta() {
        use screenshot_rs_rebuild::stitch::{AppendDirection, FrameMatch};

        let accepted = PushResult::Accepted {
            match_info: FrameMatch {
                direction: AppendDirection::Bottom,
                overlap: 15,
                delta_x: 0,
                delta_y: -2,
                score: 0.0,
            },
        };
        let value = serde_json::to_value(FrameSample::new(
            1,
            accepted,
            FrameTimes::default(),
            Default::default(),
        ))
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "index": 1, "outcome": "accepted", "delta_x": 0, "delta_y": -2,
                "total_ms": 0.0, "push_ms": 0.0, "preview_ms": null, "draw_ms": null,
            })
        );
        let value = serde_json::to_value(FrameSample::new(
            2,
            PushResult::Duplicate,
            FrameTimes::default(),
            Default::default(),
        ))
        .unwrap();
        assert_eq!(value["outcome"], "duplicate");
        assert!(value["delta_x"].is_null() && value["delta_y"].is_null());
    }

    #[test]
    fn run_json_reports_budget_and_cumulative_cpu() {
        let samples = [(1, 10.0), (2, 11.0)]
            .into_iter()
            .map(|(index, total_ms)| {
                FrameSample::new(
                    index,
                    PushResult::Duplicate,
                    FrameTimes {
                        total_ms,
                        push_ms: total_ms,
                        ..FrameTimes::default()
                    },
                    Default::default(),
                )
            })
            .collect();
        let resources = ResourceReport {
            peak_rss_kib: 123,
            package_joules: None,
            energy_source: None,
            energy_unavailable: Some("access denied".into()),
            cpu_ms: 12.5,
            main_cpu_ms: 8.0,
            process: ResourceCounters::default(),
            main_thread: ResourceCounters::default(),
        };
        let value =
            serde_json::to_value(RunReport::new(1, samples, 10.0, 30.0, resources, None)).unwrap();
        assert_eq!(value["over_budget"], 1);
        assert_eq!(value["energy_unavailable"], "access denied");
        assert!(value["energy_source"].is_null() && value["package_joules"].is_null());
        assert_eq!(value["cpu_ms"], 12.5);
        assert_eq!(value["main_cpu_ms"], 8.0);
        assert_eq!(value["slowest_pushes"], serde_json::json!([2, 1]));
        assert!(value["preview"].is_null() && value["draw"].is_null());
    }
}
