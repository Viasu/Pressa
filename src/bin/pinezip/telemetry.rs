//! Lightweight opt-in process telemetry sampler for active tasks.
use std::{collections::VecDeque, time::Instant};

const MAX_SAMPLES: usize = 60;

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TelemetrySample {
    pub timestamp_secs: f32,
    pub throughput_bps: f64,
    pub process_cpu_pct: Option<f32>,
    pub io_read_bps: Option<f64>,
    pub io_write_bps: Option<f64>,
    pub active_threads: usize,
    pub configured_threads: usize,
}

pub struct TelemetrySampler {
    pub enabled: bool,
    pub interval_ms: u64,
    pub samples: VecDeque<TelemetrySample>,
    start: Instant,
    last_poll: Option<Instant>,
    #[cfg(windows)]
    prev_cpu_100ns: Option<u64>,
    #[cfg(windows)]
    prev_io: Option<(u64, u64)>,
}

impl Default for TelemetrySampler {
    fn default() -> Self {
        Self::new(false, 500)
    }
}

impl TelemetrySampler {
    pub fn new(enabled: bool, interval_ms: u64) -> Self {
        Self {
            enabled,
            interval_ms: match interval_ms {
                0..=300 => 250,
                301..=750 => 500,
                _ => 1000,
            },
            samples: VecDeque::with_capacity(MAX_SAMPLES),
            start: Instant::now(),
            last_poll: None,
            #[cfg(windows)]
            prev_cpu_100ns: None,
            #[cfg(windows)]
            prev_io: None,
        }
    }

    pub fn reset(&mut self) {
        self.samples.clear();
        self.start = Instant::now();
        self.last_poll = None;
        #[cfg(windows)]
        {
            self.prev_cpu_100ns = None;
            self.prev_io = None;
        }
    }

    pub fn set_interval_ms(&mut self, interval_ms: u64) {
        self.interval_ms = match interval_ms {
            0..=300 => 250,
            301..=750 => 500,
            _ => 1000,
        };
    }

    /// Samples throughput, process CPU, and I/O rates when enabled.
    /// Returns immediately with zero OS calls when `enabled == false`.
    pub fn poll(
        &mut self,
        throughput_bps: f64,
        active_threads: usize,
        configured_threads: usize,
    ) -> Option<&TelemetrySample> {
        if !self.enabled {
            return None;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_poll
            && now.duration_since(prev).as_millis() < u128::from(self.interval_ms)
        {
            return None;
        }
        let dt = self
            .last_poll
            .map(|p| now.duration_since(p).as_secs_f64())
            .unwrap_or(0.0);
        self.last_poll = Some(now);

        let (process_cpu_pct, io_read_bps, io_write_bps) = self.sample_os(dt);
        let sample = TelemetrySample {
            timestamp_secs: now.duration_since(self.start).as_secs_f32(),
            throughput_bps,
            process_cpu_pct,
            io_read_bps,
            io_write_bps,
            active_threads,
            configured_threads,
        };
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        self.samples.back()
    }

    #[cfg(windows)]
    fn sample_os(&mut self, dt_secs: f64) -> (Option<f32>, Option<f64>, Option<f64>) {
        let cur_cpu = win::process_cpu_100ns();
        let cur_io = win::process_io_bytes();

        let cpu_pct = match (self.prev_cpu_100ns, cur_cpu) {
            (Some(prev), Some(cur)) if dt_secs > 0.001 && cur >= prev => {
                let cpus = std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64);
                let used_secs = (cur - prev) as f64 / 10_000_000.0;
                Some(((used_secs / dt_secs / cpus) * 100.0).clamp(0.0, 100.0) as f32)
            }
            _ => None,
        };
        self.prev_cpu_100ns = cur_cpu;

        let (read_bps, write_bps) = match (self.prev_io, cur_io) {
            (Some((pr, pw)), Some((cr, cw))) if dt_secs > 0.001 && cr >= pr && cw >= pw => (
                Some((cr - pr) as f64 / dt_secs),
                Some((cw - pw) as f64 / dt_secs),
            ),
            _ => (None, None),
        };
        self.prev_io = cur_io;

        (cpu_pct, read_bps, write_bps)
    }

    #[cfg(not(windows))]
    fn sample_os(&mut self, _dt_secs: f64) -> (Option<f32>, Option<f64>, Option<f64>) {
        (None, None, None)
    }
}

#[cfg(windows)]
mod win {
    #[repr(C)]
    #[derive(Default, Copy, Clone)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        fn to_u64(self) -> u64 {
            (u64::from(self.high) << 32) | u64::from(self.low)
        }
    }

    #[repr(C)]
    #[derive(Default, Copy, Clone)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            process: isize,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn GetProcessIoCounters(process: isize, counters: *mut IoCounters) -> i32;
    }

    pub fn process_cpu_100ns() -> Option<u64> {
        let (mut c, mut e, mut k, mut u) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        (ok != 0).then(|| k.to_u64().saturating_add(u.to_u64()))
    }

    pub fn process_io_bytes() -> Option<(u64, u64)> {
        let mut counters = IoCounters::default();
        let ok = unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut counters) };
        (ok != 0).then_some((counters.read_transfer_count, counters.write_transfer_count))
    }
}
