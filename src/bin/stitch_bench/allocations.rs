use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde::Serialize;

static ENABLED: AtomicBool = AtomicBool::new(false);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);

struct Counting;

fn count(bytes: usize) {
    if ENABLED.load(Ordering::Relaxed) {
        BYTES.fetch_add(bytes, Ordering::Relaxed);
        CALLS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: all operations forward to System. Only allocation requests are counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

pub(super) struct Sample;

impl Sample {
    pub(super) fn start() -> Self {
        BYTES.store(0, Ordering::Relaxed);
        CALLS.store(0, Ordering::Relaxed);
        ENABLED.store(true, Ordering::Relaxed);
        Self
    }

    pub(super) fn finish(self) -> Counts {
        // Replay stages join their workers before returning to the caller.
        drop(self);
        Counts {
            bytes: BYTES.load(Ordering::Relaxed),
            calls: CALLS.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Sample {
    fn drop(&mut self) {
        ENABLED.store(false, Ordering::Relaxed);
    }
}

#[derive(Default, Serialize)]
pub(super) struct Counts {
    bytes: usize,
    calls: usize,
}

#[derive(Serialize)]
struct Peaks {
    bytes: usize,
    bytes_frame: usize,
    calls: usize,
    calls_frame: usize,
}

impl Peaks {
    fn record(peaks: &mut Option<Self>, index: usize, frame: &Counts) {
        let peaks = peaks.get_or_insert(Self {
            bytes: frame.bytes,
            bytes_frame: index,
            calls: frame.calls,
            calls_frame: index,
        });
        if frame.bytes > peaks.bytes {
            peaks.bytes = frame.bytes;
            peaks.bytes_frame = index;
        }
        if frame.calls > peaks.calls {
            peaks.calls = frame.calls;
            peaks.calls_frame = index;
        }
    }

    fn print(&self, label: &str) {
        print!(
            "{label}: peak {} bytes (frame {}), peak {} calls (frame {})",
            self.bytes, self.bytes_frame, self.calls, self.calls_frame
        );
    }
}

const WARMUP_ACCEPTED_FRAMES: usize = 3;

#[derive(Default, Serialize)]
pub(super) struct AllocationReport {
    worst: Option<Peaks>,
    steady: Option<Peaks>,
    #[serde(skip)]
    warmup_accepted: usize,
}

impl AllocationReport {
    pub(super) fn record(&mut self, index: usize, frame: Counts, accepted: bool) {
        Peaks::record(&mut self.worst, index, &frame);
        // Only accepted frames advance the warmup of the recycled buffers.
        if self.warmup_accepted < WARMUP_ACCEPTED_FRAMES {
            self.warmup_accepted += usize::from(accepted);
        } else {
            Peaks::record(&mut self.steady, index, &frame);
        }
    }

    pub(super) fn print(&self) {
        print!("  allocations (separate replay): ");
        if let Some(worst) = &self.worst {
            worst.print("all frames");
        } else {
            print!("no frames");
        }
        if let Some(steady) = &self.steady {
            print!("; ");
            steady.print("steady state");
        }
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_peaks_start_after_three_accepts_and_track_each_metric() {
        let mut report = AllocationReport::default();
        for (index, bytes, calls, accepted) in [
            (1, 10, 12, false),
            (2, 20, 2, true),
            (3, 30, 3, true),
            (4, 40, 4, false),
            (5, 50, 5, true),
        ] {
            report.record(index, Counts { bytes, calls }, accepted);
            assert!(report.steady.is_none());
        }
        for (index, bytes, calls, accepted) in [(6, 15, 6, false), (7, 5, 8, true)] {
            report.record(index, Counts { bytes, calls }, accepted);
        }

        let worst = report.worst.unwrap();
        assert_eq!((worst.bytes, worst.bytes_frame), (50, 5));
        assert_eq!((worst.calls, worst.calls_frame), (12, 1));
        let steady = report.steady.unwrap();
        assert_eq!((steady.bytes, steady.bytes_frame), (15, 6));
        assert_eq!((steady.calls, steady.calls_frame), (8, 7));
    }
}
