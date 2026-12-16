//! Deterministic CPU benchmark engine (TS Bench) with dual-pass error checking.

use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};

const CHUNK_ITERS: u64 = 16_384;

/// Benchmark duration preset controlling total compute iterations across all threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BenchPreset {
    /// Quick stability check (`2_500_000_000` total steps, ~5s on 16 threads).
    Quick,
    /// Standard stability check (`10_000_000_000` total steps, ~20s on 16 threads).
    Standard,
    /// Extended stability check (`30_000_000_000` total steps, ~60s on 16 threads).
    Extended,
    /// Custom total step count (primarily for fast unit tests).
    Custom(u64),
}

impl BenchPreset {
    /// Returns the fixed total number of deterministic compute steps split across worker threads.
    pub fn iterations(self) -> u64 {
        match self {
            Self::Quick => 2_500_000_000,
            Self::Standard => 10_000_000_000,
            Self::Extended => 30_000_000_000,
            Self::Custom(iters) => iters,
        }
    }
}

/// Configuration for [`run_benchmark`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchConfig {
    pub threads: usize,
    pub preset: BenchPreset,
}

/// Result returned by [`run_benchmark`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    pub threads: usize,
    pub elapsed_secs: f64,
    pub checksum: u64,
    pub errors: u64,
    pub cancelled: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct WorkerState {
    hash: u64,
    acc: f64,
}

impl WorkerState {
    fn from_chunk_idx(chunk_idx: u64) -> Self {
        let seed = chunk_idx
            .wrapping_add(1)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        Self {
            hash: seed ^ 0xCBF2_9CE4_8422_2325,
            acc: ((chunk_idx % 17) as f64) * 0.25 + 1.0,
        }
    }

    fn finalize_checksum(self, chunk_idx: u64) -> u64 {
        self.hash
            ^ self.acc.to_bits()
            ^ chunk_idx
                .wrapping_add(1)
                .wrapping_mul(0x517C_C1B7_2722_0A95)
    }
}

#[derive(Debug)]
struct WorkerOutcome {
    checksum: u64,
    errors: u64,
    cancelled: bool,
}

#[inline(never)]
fn run_chunk(
    chunk_idx: u64,
    start_step: u64,
    end_step: u64,
    mut state: WorkerState,
) -> WorkerState {
    const FNV_PRIME: u64 = 0x0100_0000_01B3;
    let chunk_salt = chunk_idx.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;

    for step in start_step..end_step {
        let mixed = step.wrapping_add(chunk_salt);
        state.hash ^= mixed;
        state.hash = state.hash.wrapping_mul(FNV_PRIME);
        state.hash = state.hash.rotate_left(13) ^ (state.hash >> 17);

        let lane = ((state.hash & 0xFFFF) as f64) * 0.000_976_562_5 + 0.5;
        state.acc = (state.acc * 0.999_999_046_325_683_6) + lane * 0.000_122_070_312_5;
        if state.acc > 1024.0 {
            state.acc -= 1024.0;
        }
        state.hash ^= state.acc.to_bits();
    }

    state
}

fn report_progress(
    progress_guard: &Mutex<f32>,
    last_reported_mille: &AtomicU64,
    mille: u64,
    progress: f32,
    on_progress: &(dyn Fn(f32) + Send + Sync),
) {
    let mut max_progress = progress_guard.lock().expect("progress mutex poisoned");
    if progress > *max_progress {
        *max_progress = progress;
        last_reported_mille.fetch_max(mille, Ordering::Relaxed);
        on_progress(progress);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    total_iters: u64,
    total_chunks: u64,
    next_chunk: &AtomicU64,
    cancel: &AtomicBool,
    completed_total: &AtomicU64,
    last_reported_mille: &AtomicU64,
    progress_guard: &Mutex<f32>,
    on_progress: &(dyn Fn(f32) + Send + Sync),
) -> WorkerOutcome {
    let mut worker_checksum = 0u64;
    let mut errors = 0u64;
    let mut cancelled = false;
    let total_work = total_iters as f64;

    loop {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }

        let chunk_idx = next_chunk.fetch_add(1, Ordering::Relaxed);
        if chunk_idx >= total_chunks {
            break;
        }

        let start_step = chunk_idx * CHUNK_ITERS;
        let end_step = (start_step + CHUNK_ITERS).min(total_iters);
        let initial = WorkerState::from_chunk_idx(chunk_idx);
        let state_a = run_chunk(chunk_idx, start_step, end_step, initial);
        let state_b = run_chunk(chunk_idx, start_step, end_step, black_box(initial));

        if state_a != state_b {
            errors = errors.saturating_add(1);
        }

        worker_checksum ^= state_a.finalize_checksum(chunk_idx);

        let chunk_len = end_step - start_step;
        let done = completed_total.fetch_add(chunk_len, Ordering::Relaxed) + chunk_len;
        let mille = ((u128::from(done) * 1000) / u128::from(total_iters)) as u64;
        if total_chunks <= 1000
            || done >= total_iters
            || mille > last_reported_mille.load(Ordering::Relaxed)
        {
            let progress = ((done as f64) / total_work).clamp(0.0, 1.0) as f32;
            report_progress(
                progress_guard,
                last_reported_mille,
                mille,
                progress,
                on_progress,
            );
        }
    }

    WorkerOutcome {
        checksum: worker_checksum,
        errors,
        cancelled,
    }
}

/// Runs a deterministic multi-threaded CPU benchmark splitting a fixed total workload across workers.
pub fn run_benchmark(
    cfg: BenchConfig,
    cancel: Arc<AtomicBool>,
    on_progress: impl Fn(f32) + Send + Sync + 'static,
) -> BenchResult {
    let threads = cfg.threads.max(1);
    let total_iters = cfg.preset.iterations();
    let start_time = Instant::now();

    if total_iters == 0 {
        let cancelled = cancel.load(Ordering::Relaxed);
        if !cancelled {
            on_progress(1.0);
        }
        return BenchResult {
            threads,
            elapsed_secs: start_time.elapsed().as_secs_f64(),
            checksum: 0,
            errors: 0,
            cancelled,
        };
    }

    let total_chunks = total_iters.div_ceil(CHUNK_ITERS);
    let next_chunk = AtomicU64::new(0);
    let completed_total = AtomicU64::new(0);
    let last_reported_mille = AtomicU64::new(0);
    let progress_guard = Mutex::new(0.0f32);

    let outcomes = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let next_chunk_ref = &next_chunk;
            let cancel_ref = cancel.as_ref();
            let completed_ref = &completed_total;
            let last_mille_ref = &last_reported_mille;
            let progress_guard_ref = &progress_guard;
            let on_progress_ref = &on_progress;
            handles.push(scope.spawn(move || {
                run_worker(
                    total_iters,
                    total_chunks,
                    next_chunk_ref,
                    cancel_ref,
                    completed_ref,
                    last_mille_ref,
                    progress_guard_ref,
                    on_progress_ref,
                )
            }));
        }

        handles
            .into_iter()
            .map(|h| h.join().expect("benchmark worker thread panicked"))
            .collect::<Vec<_>>()
    });

    let mut combined_checksum: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut total_errors = 0u64;
    let mut any_cancelled = false;

    for outcome in outcomes {
        combined_checksum ^= outcome.checksum;
        total_errors = total_errors.saturating_add(outcome.errors);
        any_cancelled |= outcome.cancelled;
    }

    if !any_cancelled {
        report_progress(
            &progress_guard,
            &last_reported_mille,
            1000,
            1.0,
            &on_progress,
        );
    }

    BenchResult {
        threads,
        elapsed_secs: start_time.elapsed().as_secs_f64(),
        checksum: combined_checksum,
        errors: total_errors,
        cancelled: any_cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_is_deterministic_with_zero_errors_and_supports_cancel() {
        let cancel = Arc::new(AtomicBool::new(false));
        let r1 = run_benchmark(
            BenchConfig {
                threads: 2,
                preset: BenchPreset::Custom(50_000),
            },
            cancel.clone(),
            |_| {},
        );
        let r2 = run_benchmark(
            BenchConfig {
                threads: 2,
                preset: BenchPreset::Custom(50_000),
            },
            cancel,
            |_| {},
        );
        assert_eq!(r1.errors, 0);
        assert_eq!(r1.checksum, r2.checksum);
        assert!(!r1.cancelled);
        assert!(r1.elapsed_secs > 0.0);

        let pre_cancelled = Arc::new(AtomicBool::new(true));
        let r3 = run_benchmark(
            BenchConfig {
                threads: 2,
                preset: BenchPreset::Custom(50_000),
            },
            pre_cancelled,
            |_| {},
        );
        assert!(r3.cancelled);
    }

    #[test]
    fn benchmark_clamps_zero_threads_and_reports_monotonic_progress() {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress_values = Arc::new(Mutex::new(Vec::<f32>::new()));
        let recorded = progress_values.clone();

        let res = run_benchmark(
            BenchConfig {
                threads: 0,
                preset: BenchPreset::Custom(20_000),
            },
            cancel,
            move |p| {
                recorded.lock().expect("progress mutex").push(p);
            },
        );

        assert_eq!(res.threads, 1);
        assert_eq!(res.errors, 0);
        assert!(!res.cancelled);

        let values = progress_values.lock().expect("progress mutex");
        assert!(!values.is_empty());
        assert!(values.iter().all(|&p| (0.0..=1.0).contains(&p)));
        assert!(values.windows(2).all(|w| w[0] <= w[1]));
        assert!((values.last().copied().unwrap_or(0.0) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn preset_iteration_counts_match_spec() {
        assert_eq!(BenchPreset::Quick.iterations(), 2_500_000_000);
        assert_eq!(BenchPreset::Standard.iterations(), 10_000_000_000);
        assert_eq!(BenchPreset::Extended.iterations(), 30_000_000_000);
        assert_eq!(BenchPreset::Custom(123).iterations(), 123);
    }

    #[test]
    fn fixed_total_workload_produces_identical_checksum_across_thread_counts() {
        let cancel = Arc::new(AtomicBool::new(false));
        let r1 = run_benchmark(
            BenchConfig {
                threads: 1,
                preset: BenchPreset::Custom(100_000),
            },
            cancel.clone(),
            |_| {},
        );
        let r4 = run_benchmark(
            BenchConfig {
                threads: 4,
                preset: BenchPreset::Custom(100_000),
            },
            cancel,
            |_| {},
        );
        assert_eq!(r1.errors, 0);
        assert_eq!(r4.errors, 0);
        assert_eq!(r1.checksum, r4.checksum);
    }

    #[test]
    fn benchmark_supports_mid_run_cancel_and_zero_iterations() {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let mid_res = run_benchmark(
            BenchConfig {
                threads: 2,
                preset: BenchPreset::Custom(500_000),
            },
            cancel,
            move |p| {
                if p > 0.0 {
                    cancel_cb.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(mid_res.cancelled);
        assert_eq!(mid_res.errors, 0);

        let zero_res = run_benchmark(
            BenchConfig {
                threads: 2,
                preset: BenchPreset::Custom(0),
            },
            Arc::new(AtomicBool::new(false)),
            |_| {},
        );
        assert!(!zero_res.cancelled);
        assert_eq!(zero_res.errors, 0);
        assert_eq!(zero_res.checksum, 0);
    }

    #[test]
    fn multithreaded_progress_is_strictly_monotonic() {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress_values = Arc::new(Mutex::new(Vec::<f32>::new()));
        let recorded = progress_values.clone();

        let res = run_benchmark(
            BenchConfig {
                threads: 4,
                preset: BenchPreset::Custom(40_000),
            },
            cancel,
            move |p| {
                recorded.lock().expect("progress mutex").push(p);
            },
        );

        assert_eq!(res.threads, 4);
        assert_eq!(res.errors, 0);
        assert!(!res.cancelled);

        let values = progress_values.lock().expect("progress mutex");
        assert!(values.len() >= 2);
        assert!(values.iter().all(|&p| (0.0..=1.0).contains(&p)));
        assert!(values.windows(2).all(|w| w[0] < w[1]));
        assert!((values.last().copied().unwrap_or(0.0) - 1.0).abs() < f32::EPSILON);
    }
}
