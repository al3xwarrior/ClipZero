//! Process resource diagnostics (CPU and memory), sampled on demand.

use std::time::Instant;

use windows::Win32::{
    Foundation::FILETIME,
    System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{GetCurrentProcess, GetProcessTimes},
    },
};

pub struct ProcessMonitor {
    last_cpu: u64,
    last_wall: Instant,
    cores: f64,
}

pub struct Sample {
    /// Percent of the whole machine (same scale as Task Manager).
    pub cpu_percent: f64,
    pub working_set_mb: f64,
    pub private_mb: f64,
}

fn cpu_time_100ns() -> u64 {
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    match unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) } {
        Ok(()) => ft(k) + ft(u),
        Err(_) => 0,
    }
}

impl Default for ProcessMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessMonitor {
    pub fn new() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
        Self { last_cpu: cpu_time_100ns(), last_wall: Instant::now(), cores }
    }

    /// CPU usage since the previous call, plus current memory use.
    pub fn sample(&mut self) -> Sample {
        let cpu = cpu_time_100ns();
        let wall = self.last_wall.elapsed().as_secs_f64().max(1e-6);
        let cpu_percent = (cpu - self.last_cpu) as f64 / 1e7 / wall / self.cores * 100.0;
        self.last_cpu = cpu;
        self.last_wall = Instant::now();

        let mut m = PROCESS_MEMORY_COUNTERS::default();
        let _ = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut m, size_of::<PROCESS_MEMORY_COUNTERS>() as u32) };
        let mb = |b: usize| b as f64 / (1024.0 * 1024.0);
        Sample { cpu_percent, working_set_mb: mb(m.WorkingSetSize), private_mb: mb(m.PagefileUsage) }
    }
}
