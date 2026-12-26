//! Notices if something else uses the CPU while a query is measured.

use std::time::Instant;

/// How often a query is measured again at most, if something else is running.
pub const MOST_REPEATED: usize = 4;

pub struct Watch {
    start: Instant,
    before: f64,
}

impl Watch {
    pub fn start() -> Self {
        Watch { start: Instant::now(), before: used_by_others() }
    }

    /// Whether everything else has used less than about a tenth of a core since the start.
    pub fn is_quiet(&self) -> bool {
        used_by_others() - self.before < 0.03 + 0.1 * self.start.elapsed().as_secs_f64()
    }
}

/// How many seconds of CPU time everything apart from this process has used since the machine started, in steps of 10 ms. That includes other virtual machines
/// that share its cores. Only Linux says that.
fn used_by_others() -> f64 {
    if !cfg!(target_os = "linux") {
        return 0.0;
    }
    // `cpu  user nice system idle iowait irq softirq steal ...`
    let all = std::fs::read_to_string("/proc/stat").unwrap();
    let ticks: Vec<f64> = all.lines().next().unwrap().split_whitespace().skip(1).map(|ticks| ticks.parse().unwrap()).collect();
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    [0, 1, 2, 5, 6, 7].map(|kind| ticks[kind]).iter().sum::<f64>() / 100.0 - seconds(usage.ru_utime) - seconds(usage.ru_stime)
}
