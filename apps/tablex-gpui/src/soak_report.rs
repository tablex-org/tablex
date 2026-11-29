//! Memory soak support (feature `soak`, never in a shipped build): what the process costs (memory, threads, open
//! handles), the CSV of the samples and the verdict of a run. No GPUI here: `app::soak` drives the app and calls in.
//!
//! The verdict is taken on the samples at the end of each loop iteration (the app is in the state it started in), after
//! the warm-up: a sample taken in the middle of a loop shows the loop, not a leak. The 10 s ticks stay in the CSV for the
//! maximum and for a look at the shape.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Samples before this many seconds are warm-up (caches, the driver's pools, fonts and glyph atlases fill once).
pub const WARMUP_SECS: f64 = 300.0;

/// Private memory (macOS `phys_footprint`, Linux `RssAnon`, Windows `PrivateUsage`) may grow by less than this per hour.
/// A real leak in a loop that opens and closes everything repeats every iteration (about a minute): it adds up to far
/// more than 2 MB in an hour. The allocator's own wandering (tens of MB between iterations) is why a slope only fails when it is
/// significant (see `evaluate`): a run of half an hour cannot see a leak of 2 MB/h under that noise, only one of tens of MB/h.
pub const PRIVATE_MB_PER_HOUR: f64 = 2.0;
/// The resident set also counts file-backed pages (the driver libraries, fonts, shaders) that are touched late, and the
/// allocator returns memory in its own time: a looser bound, same reason.
pub const RSS_MB_PER_HOUR: f64 = 5.0;
/// What Rust code holds (the counting allocator): live objects have no allocator noise, so a lower limit than the process's.
pub const LIVE_MB_PER_HOUR: f64 = 1.0;
/// Threads: the pools (the executor's and the blocking pool) come and go with the work; at the end of a loop they are back.
pub const THREADS_PER_HOUR: f64 = 1.0;
pub const THREADS_RANGE: f64 = 6.0;
/// Open file handles (fds on Unix, handles on Windows).
pub const HANDLES_PER_HOUR: f64 = 2.0;
pub const HANDLES_RANGE: f64 = 8.0;
/// Fewer samples than this after the warm-up cannot say anything about a trend.
pub const MIN_SAMPLES: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Metrics {
    /// macOS `phys_footprint` (what Activity Monitor calls Memory), Linux `RssAnon`, Windows `PrivateUsage`; in MB.
    pub private_mb: f64,
    /// macOS `resident_size`, Linux `VmRSS`, Windows `WorkingSetSize`; in MB.
    pub rss_mb: f64,
    pub threads: u64,
    pub handles: u64,
    /// CPU seconds (user + system) the process has used, and its context switches (voluntary + involuntary); 0 where not read.
    pub cpu_secs: f64,
    pub ctx_switches: u64,
    /// Bytes Rust code holds right now (the counting allocator below): live objects, not what the heap keeps mapped.
    pub live_mb: f64,
    /// Windows process heap: bytes handed out and bytes committed (what the heap keeps for itself); 0 elsewhere.
    pub heap_used_mb: f64,
    pub heap_committed_mb: f64,
}

/// Counts what Rust allocates (`--features soak`): the live bytes tell a leak (they grow) from a heap that keeps memory it freed
/// (they stay flat while the process grows). C and C++ code in the drivers is not counted.
pub struct Counting;

static LIVE_BYTES: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

pub fn live_mb() -> f64 {
    LIVE_BYTES.load(std::sync::atomic::Ordering::Relaxed) as f64 / (1024.0 * 1024.0)
}

// SAFETY: every call goes to the system allocator unchanged; the counter is only a side count.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let pointer = std::alloc::System.alloc(layout);
        if !pointer.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, std::sync::atomic::Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        let pointer = std::alloc::System.alloc_zeroed(layout);
        if !pointer.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, std::sync::atomic::Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: std::alloc::Layout) {
        std::alloc::System.dealloc(pointer, layout);
        LIVE_BYTES.fetch_sub(layout.size() as isize, std::sync::atomic::Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let moved = std::alloc::System.realloc(pointer, layout, new_size);
        if !moved.is_null() {
            LIVE_BYTES.fetch_add(new_size as isize - layout.size() as isize, std::sync::atomic::Ordering::Relaxed);
        }
        moved
    }
}

/// `getrusage` of this process: CPU seconds and context switches.
#[cfg(unix)]
fn usage() -> (f64, u64) {
    // SAFETY: a plain struct filled by the call.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return (0.0, 0);
    }
    let secs = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    (secs(usage.ru_utime) + secs(usage.ru_stime), (usage.ru_nvcsw + usage.ru_nivcsw) as u64)
}

#[cfg(not(unix))]
fn usage() -> (f64, u64) {
    (0.0, 0)
}

#[cfg(any(target_os = "macos", windows))]
const MB: f64 = 1024.0 * 1024.0;

#[cfg(target_os = "linux")]
pub fn process_metrics() -> Option<Metrics> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb = |key: &str| -> Option<f64> {
        let line = status.lines().find(|line| line.starts_with(key))?;
        line.split_whitespace().nth(1)?.parse::<f64>().ok()
    };
    let handles = std::fs::read_dir("/proc/self/fd").ok()?.count() as u64;
    let (cpu_secs, ctx_switches) = usage();
    Some(Metrics {
        private_mb: kb("RssAnon:")? / 1024.0,
        rss_mb: kb("VmRSS:")? / 1024.0,
        threads: kb("Threads:")? as u64,
        handles,
        cpu_secs,
        ctx_switches,
        live_mb: live_mb(),
        ..Default::default()
    })
}

#[cfg(target_os = "macos")]
pub fn process_metrics() -> Option<Metrics> {
    // `task_vm_info` (flavor 22) up to `phys_footprint` and a little beyond: the kernel fills what the count allows.
    #[repr(C)]
    #[derive(Default)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: u64,
        rest: [u64; 24],
    }
    const TASK_VM_INFO: libc::task_flavor_t = 22;
    let mut info = TaskVmInfo::default();
    let mut count = (std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
    // SAFETY: `info` is a plain-old-data buffer of `count` 32-bit words, which is what the kernel is told.
    #[allow(deprecated)]
    let status = unsafe { libc::task_info(libc::mach_task_self(), TASK_VM_INFO as _, (&mut info as *mut TaskVmInfo).cast(), &mut count) };
    if status != 0 {
        return None;
    }
    let pid = std::process::id() as libc::c_int;
    let mut task: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `task` is a `proc_taskinfo` of `size` bytes.
    let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&mut task as *mut libc::proc_taskinfo).cast(), size) };
    if read != size {
        return None;
    }
    // The size asked with a null buffer is the fd table's, not the open count: read the list and count what it holds.
    // SAFETY: a null buffer asks for the size of the list.
    let fd_bytes = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if fd_bytes < 0 {
        return None;
    }
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; fd_bytes as usize / std::mem::size_of::<libc::proc_fdinfo>() + 16];
    // SAFETY: `fds` holds the number of bytes passed.
    let listed = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), (fds.len() * std::mem::size_of::<libc::proc_fdinfo>()) as libc::c_int) };
    if listed < 0 {
        return None;
    }
    Some(Metrics {
        private_mb: info.phys_footprint as f64 / MB,
        rss_mb: info.resident_size as f64 / MB,
        threads: task.pti_threadnum as u64,
        handles: listed as u64 / std::mem::size_of::<libc::proc_fdinfo>() as u64,
        cpu_secs: usage().0,
        ctx_switches: usage().1,
        live_mb: live_mb(),
        ..Default::default()
    })
}

#[cfg(windows)]
pub fn process_metrics() -> Option<Metrics> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapSummary, HEAP_SUMMARY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    // SAFETY: plain Win32 calls on this process with buffers of the sizes they are told.
    unsafe {
        let process = GetCurrentProcess();
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(process, (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), counters.cb) == 0 {
            return None;
        }
        let mut handles = 0u32;
        if GetProcessHandleCount(process, &mut handles) == 0 {
            return None;
        }
        // The process heap (what Rust's allocator uses): bytes handed out and bytes committed.
        let mut heap = (0.0, 0.0);
        let mut summary: HEAP_SUMMARY = std::mem::zeroed();
        summary.cb = std::mem::size_of::<HEAP_SUMMARY>() as u32;
        if HeapSummary(GetProcessHeap(), 0, &mut summary) != 0 {
            heap = (summary.cbAllocated as f64 / MB, summary.cbCommitted as f64 / MB);
        }
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        let mut threads = 0u64;
        if !snapshot.is_null() && snapshot as isize != -1 {
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let pid = std::process::id();
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    threads += 1;
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            windows_sys::Win32::Foundation::CloseHandle(snapshot);
        }
        Some(Metrics {
            private_mb: counters.PrivateUsage as f64 / MB,
            rss_mb: counters.WorkingSetSize as f64 / MB,
            threads,
            handles: u64::from(handles),
            cpu_secs: 0.0,
            ctx_switches: 0,
            live_mb: live_mb(),
            heap_used_mb: heap.0,
            heap_committed_mb: heap.1,
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn process_metrics() -> Option<Metrics> {
    None
}

/// Where in the run a sample was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Every 10 s, wherever the loop is.
    Tick,
    /// After the setup, before the first iteration: what everything must return to.
    Baseline,
    /// The end of an iteration: the app is in the state it started in.
    LoopEnd,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Tick => "tick",
            Self::Baseline => "baseline",
            Self::LoopEnd => "loop-end",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub t_secs: f64,
    pub iteration: u32,
    pub phase: Phase,
    pub metrics: Metrics,
    /// The registries of the app (sessions, tabs, driver pages, windows...), by name.
    pub counts: Vec<(&'static str, u64)>,
}

/// The CSV and the rows kept for the summary.
pub struct Recorder {
    dir: PathBuf,
    csv: std::io::BufWriter<std::fs::File>,
    header_done: bool,
    pub rows: Vec<Row>,
    /// Steps that did not finish, with the iteration they were in.
    pub failures: Vec<String>,
    steps: std::io::BufWriter<std::fs::File>,
}

impl Recorder {
    pub fn create(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let csv = std::io::BufWriter::new(std::fs::File::create(dir.join("soak.csv"))?);
        let mut steps = std::io::BufWriter::new(std::fs::File::create(dir.join("steps.csv"))?);
        writeln!(steps, "iteration,step,ms,extra")?;
        Ok(Self { dir: dir.to_path_buf(), csv, header_done: false, rows: Vec::new(), failures: Vec::new(), steps })
    }

    /// How long a step took (`steps.csv`: what the timings of a run are read from), with a number of its own (rows, frames).
    pub fn step(&mut self, iteration: u32, name: &str, millis: f64, extra: f64) {
        let _ = writeln!(self.steps, "{iteration},{name},{millis:.1},{extra}");
        let _ = self.steps.flush();
    }

    pub fn csv_path(&self) -> PathBuf {
        self.dir.join("soak.csv")
    }

    pub fn summary_path(&self) -> PathBuf {
        self.dir.join("summary.txt")
    }

    pub fn record(&mut self, row: Row) {
        let _ = self.write_row(&row);
        self.rows.push(row);
    }

    fn write_row(&mut self, row: &Row) -> std::io::Result<()> {
        if !self.header_done {
            let names: Vec<&str> = row.counts.iter().map(|(name, _)| *name).collect();
            writeln!(self.csv, "t_s,iteration,phase,private_mb,rss_mb,threads,handles,cpu_s,ctx_switches,live_mb,heap_used_mb,heap_committed_mb,{}", names.join(","))?;
            self.header_done = true;
        }
        let counts: Vec<String> = row.counts.iter().map(|(_, value)| value.to_string()).collect();
        writeln!(
            self.csv,
            "{:.1},{},{},{:.2},{:.2},{},{},{:.2},{},{:.2},{:.2},{:.2},{}",
            row.t_secs,
            row.iteration,
            row.phase.name(),
            row.metrics.private_mb,
            row.metrics.rss_mb,
            row.metrics.threads,
            row.metrics.handles,
            row.metrics.cpu_secs,
            row.metrics.ctx_switches,
            row.metrics.live_mb,
            row.metrics.heap_used_mb,
            row.metrics.heap_committed_mb,
            counts.join(",")
        )?;
        // A run that is killed leaves every sample taken so far.
        self.csv.flush()
    }

    /// The summary of the run, written next to the CSV.
    pub fn finish(&mut self, context: &str) -> Report {
        let report = evaluate(&self.rows, &self.failures, WARMUP_SECS, context);
        let _ = std::fs::write(self.summary_path(), &report.text);
        report
    }
}

/// Least squares line through `(x, y)`: the slope per unit of x and its standard error.
pub fn regression(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = points.len() as f64;
    if points.len() < 3 {
        return None;
    }
    let mean_x = points.iter().map(|point| point.0).sum::<f64>() / n;
    let mean_y = points.iter().map(|point| point.1).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|point| (point.0 - mean_x).powi(2)).sum();
    if sxx == 0.0 {
        return None;
    }
    let sxy: f64 = points.iter().map(|point| (point.0 - mean_x) * (point.1 - mean_y)).sum();
    let slope = sxy / sxx;
    let intercept = mean_y - slope * mean_x;
    let residual: f64 = points.iter().map(|point| (point.1 - (intercept + slope * point.0)).powi(2)).sum();
    let stderr = (residual / (n - 2.0) / sxx).sqrt();
    Some((slope, stderr))
}

pub struct Report {
    pub text: String,
    pub pass: bool,
}

struct Series<'a> {
    name: &'a str,
    unit: &'a str,
    values: Vec<(f64, f64)>,
    /// Slope per hour that is still a pass, and how far the series may wander (`None`: no bound).
    slope_limit: f64,
    range_limit: Option<f64>,
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted.get(sorted.len() / 2).copied().unwrap_or(0.0)
}

/// The verdict: for the samples at the end of each iteration after `warmup_secs`, the slope per hour of each metric against
/// its limit, and every registry against the baseline.
pub fn evaluate(rows: &[Row], failures: &[String], warmup_secs: f64, context: &str) -> Report {
    use std::fmt::Write as _;
    let mut text = String::new();
    let mut pass = true;
    let _ = writeln!(text, "tablex memory soak summary");
    let _ = writeln!(text, "{context}");
    let last_t = rows.last().map_or(0.0, |row| row.t_secs);
    let iterations = rows.iter().filter(|row| row.phase == Phase::LoopEnd).count();
    let _ = writeln!(text, "run: {:.1} min, {iterations} iterations, {} samples (warm-up: first {:.0} s excluded)", last_t / 60.0, rows.len(), warmup_secs);
    let baseline = rows.iter().find(|row| row.phase == Phase::Baseline);
    let ends: Vec<&Row> = rows.iter().filter(|row| row.phase == Phase::LoopEnd && row.t_secs >= warmup_secs).collect();
    let _ = writeln!(text, "iteration-end samples after the warm-up: {}", ends.len());
    if !failures.is_empty() {
        pass = false;
        let _ = writeln!(text, "\nFAIL steps that did not finish ({}):", failures.len());
        for failure in failures {
            let _ = writeln!(text, "  {failure}");
        }
    }
    if ends.len() < MIN_SAMPLES {
        pass = false;
        let _ = writeln!(text, "\nFAIL too few iteration-end samples after the warm-up ({} < {MIN_SAMPLES}): a trend cannot be read", ends.len());
    }
    let hour = 3600.0;
    let series = [
        Series { name: "private_mb", unit: "MB", values: ends.iter().map(|row| (row.t_secs, row.metrics.private_mb)).collect(), slope_limit: PRIVATE_MB_PER_HOUR, range_limit: None },
        Series { name: "rss_mb", unit: "MB", values: ends.iter().map(|row| (row.t_secs, row.metrics.rss_mb)).collect(), slope_limit: RSS_MB_PER_HOUR, range_limit: None },
        Series { name: "live_mb", unit: "MB", values: ends.iter().map(|row| (row.t_secs, row.metrics.live_mb)).collect(), slope_limit: LIVE_MB_PER_HOUR, range_limit: None },
        Series { name: "threads", unit: "", values: ends.iter().map(|row| (row.t_secs, row.metrics.threads as f64)).collect(), slope_limit: THREADS_PER_HOUR, range_limit: Some(THREADS_RANGE) },
        Series { name: "handles", unit: "", values: ends.iter().map(|row| (row.t_secs, row.metrics.handles as f64)).collect(), slope_limit: HANDLES_PER_HOUR, range_limit: Some(HANDLES_RANGE) },
    ];
    let _ = writeln!(text, "\nmetric      first     median      last       max   slope/h (+-se)   limit/h   range  verdict (FAIL: the slope less two se is over the limit; PASS (noise): over it, but within the noise)");
    for series in &series {
        let values: Vec<f64> = series.values.iter().map(|point| point.1).collect();
        let (Some(first), Some(last)) = (values.first(), values.last()) else { continue };
        let all_max = rows.iter().map(|row| match series.name {
            "private_mb" => row.metrics.private_mb,
            "rss_mb" => row.metrics.rss_mb,
            "live_mb" => row.metrics.live_mb,
            "threads" => row.metrics.threads as f64,
            _ => row.metrics.handles as f64,
        });
        let max = all_max.fold(f64::MIN, f64::max);
        let (min_v, max_v) = values.iter().fold((f64::MAX, f64::MIN), |(lo, hi), value| (lo.min(*value), hi.max(*value)));
        let range = max_v - min_v;
        let fit = regression(&series.values);
        // A slope over the limit fails only when the growth is real: its lower bound (two standard errors under it) is over the
        // limit too. The iteration-end samples of a minutes-long run wander by tens of MB (the allocator's own business), so a
        // slope the noise could have made is told as noise, not as a leak.
        let verdict = match fit {
            None => "n/a",
            Some((slope, stderr)) if (slope - 2.0 * stderr) * hour >= series.slope_limit => "FAIL",
            Some(_) if series.range_limit.is_some_and(|limit| range > limit) => "FAIL",
            Some((slope, _)) if slope * hour >= series.slope_limit => "PASS (noise)",
            Some(_) => "PASS",
        };
        if !verdict.starts_with("PASS") {
            pass = false;
        }
        let (slope, stderr) = fit.map_or((f64::NAN, f64::NAN), |(slope, stderr)| (slope * hour, stderr * hour));
        // What this run can tell apart from noise: growth smaller than twice the standard error is not seen.
        let _ = writeln!(
            text,
            "{:<10} {:>8.1} {:>9.1} {:>9.1} {:>9.1}   {:>+8.2} ({:.2})   {:>7.1}   {:>5.1}  {verdict} {}",
            series.name,
            first,
            median(&values),
            last,
            max,
            slope,
            stderr,
            series.slope_limit,
            range,
            series.unit
        );
    }
    // The registries: every one is back at its baseline value at the end of every iteration.
    let _ = writeln!(text, "\nregistries at the end of every iteration (the warm-up included: nothing may stay behind), against the baseline");
    match baseline {
        None => {
            pass = false;
            let _ = writeln!(text, "FAIL no baseline sample");
        }
        Some(baseline) => {
            for (name, base) in &baseline.counts {
                let seen: Vec<u64> = rows.iter().filter(|row| row.phase == Phase::LoopEnd).filter_map(|row| row.counts.iter().find(|(other, _)| other == name).map(|(_, value)| *value)).collect();
                let off = seen.iter().filter(|value| *value != base).count();
                let (lo, hi) = (seen.iter().min().copied().unwrap_or(*base), seen.iter().max().copied().unwrap_or(*base));
                let verdict = if off == 0 { "PASS" } else { "FAIL" };
                if off > 0 {
                    pass = false;
                }
                let _ = writeln!(text, "{name:<24} baseline {base:>4}  min {lo:>4}  max {hi:>4}  off-baseline {off:>3}/{}  {verdict}", seen.len());
            }
        }
    }
    let _ = writeln!(text, "\nthresholds: private {PRIVATE_MB_PER_HOUR} MB/h, rss {RSS_MB_PER_HOUR} MB/h, threads {THREADS_PER_HOUR}/h and range {THREADS_RANGE}, handles {HANDLES_PER_HOUR}/h and range {HANDLES_RANGE}");
    let _ = writeln!(text, "\nVERDICT: {}", if pass { "PASS" } else { "FAIL" });
    Report { text, pass }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(t: f64, phase: Phase, private_mb: f64, threads: u64, sessions: u64) -> Row {
        Row { t_secs: t, iteration: 0, phase, metrics: Metrics { private_mb, rss_mb: private_mb + 50.0, threads, handles: 40, ..Default::default() }, counts: vec![("sessions", sessions)] }
    }

    fn run(private: impl Fn(f64) -> f64, sessions: impl Fn(f64) -> u64) -> Report {
        let mut rows = vec![row(0.0, Phase::Baseline, 100.0, 30, 4)];
        let mut t = 60.0;
        while t <= 1800.0 {
            rows.push(row(t, Phase::LoopEnd, private(t), 30, sessions(t)));
            t += 60.0;
        }
        evaluate(&rows, &[], WARMUP_SECS, "test")
    }

    /// The numbers of this very process: memory grows with an allocation that is touched, a thread and a handle show up.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn the_process_is_measured() {
        let before = process_metrics().expect("the OS answers");
        assert!(before.private_mb > 0.0 && before.rss_mb > 0.0 && before.threads >= 1 && before.handles >= 1, "{before:?}");
        let block = vec![1u8; 64 * 1024 * 1024];
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let (stop, wait) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let _ = wait.recv();
        });
        let after = process_metrics().expect("the OS answers");
        assert!(after.private_mb >= before.private_mb + 60.0, "{before:?} -> {after:?}");
        assert!(after.threads > before.threads, "{before:?} -> {after:?}");
        assert!(after.handles > before.handles, "{before:?} -> {after:?}");
        drop((block, file, stop));
        thread.join().unwrap();
    }

    #[test]
    fn the_slope_of_a_line_is_found() {
        let points: Vec<(f64, f64)> = (0..20).map(|i| (f64::from(i), 3.0 + 2.0 * f64::from(i))).collect();
        let (slope, stderr) = regression(&points).unwrap();
        assert!((slope - 2.0).abs() < 1e-9 && stderr < 1e-9);
        assert!(regression(&points[..2]).is_none());
    }

    #[test]
    fn a_flat_run_passes() {
        // A few MB of noise that does not trend.
        let report = run(|t| 200.0 + ((t / 60.0) % 3.0), |_| 4);
        assert!(report.pass, "{}", report.text);
    }

    #[test]
    fn noise_that_looks_like_a_trend_is_told_as_noise() {
        // 5 MB up and down around 200 MB, with a slope of a few MB per hour by chance: the lower bound is under the limit.
        let report = run(|t| 200.0 + if ((t / 60.0) as u64 / 2) % 2 == 0 { 5.0 } else { -5.0 } + 3.0 * t / 3600.0, |_| 4);
        assert!(report.pass, "{}", report.text);
        assert!(report.text.contains("PASS (noise)"), "{}", report.text);
    }

    #[test]
    fn growing_memory_fails() {
        // 10 MB per hour.
        let report = run(|t| 200.0 + 10.0 * t / 3600.0, |_| 4);
        assert!(!report.pass, "{}", report.text);
        assert!(report.text.contains("FAIL"), "{}", report.text);
    }

    #[test]
    fn a_registry_that_does_not_return_fails() {
        let report = run(|_| 200.0, |t| if t > 900.0 { 5 } else { 4 });
        assert!(!report.pass, "{}", report.text);
    }

    #[test]
    fn warm_up_growth_is_not_counted() {
        let report = run(|t| if t < WARMUP_SECS { 100.0 + t } else { 400.0 }, |_| 4);
        assert!(report.pass, "{}", report.text);
    }

    #[test]
    fn too_few_samples_is_not_a_pass() {
        let rows = vec![row(0.0, Phase::Baseline, 100.0, 30, 4), row(400.0, Phase::LoopEnd, 100.0, 30, 4)];
        assert!(!evaluate(&rows, &[], WARMUP_SECS, "test").pass);
    }
}
