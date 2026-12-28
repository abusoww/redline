use std::ffi::CString;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum GenPhase {
    Init = 0,
    Pack = 1,
    Index = 2,
    Verify = 3,
    Done = 4,
}

impl GenPhase {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Init,
            1 => Self::Pack,
            2 => Self::Index,
            3 => Self::Verify,
            _ => Self::Done,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Init => "init ",
            Self::Pack => "pack ",
            Self::Index => "index",
            Self::Verify => "check",
            Self::Done => "done ",
        }
    }
}

pub struct LiveTelemetry {
    pub total_commits: u64,
    pub commits_hashed: AtomicU64,
    pub commits_packed: AtomicU64,
    pub pack_bytes: AtomicU64,
    phase: AtomicU8,
    stopped: AtomicBool,
    pub started: Instant,
    watch_path: PathBuf,
}

impl LiveTelemetry {
    pub fn new(total_commits: u64, watch_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            total_commits,
            commits_hashed: AtomicU64::new(0),
            commits_packed: AtomicU64::new(0),
            pack_bytes: AtomicU64::new(0),
            phase: AtomicU8::new(GenPhase::Init as u8),
            stopped: AtomicBool::new(false),
            started: Instant::now(),
            watch_path,
        })
    }

    pub fn set_phase(&self, phase: GenPhase) {
        self.phase.store(phase as u8, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    pub fn spawn_hud(self: &Arc<Self>, quiet: bool) -> JoinHandle<()> {
        let state = Arc::clone(self);
        thread::spawn(move || {
            if quiet {
                return;
            }
            let is_tty = io::stderr().is_terminal();
            let interval = if is_tty {
                Duration::from_millis(180)
            } else {
                Duration::from_millis(1200)
            };
            let mut last_line_len = 0usize;

            while !state.stopped.load(Ordering::Relaxed) {
                thread::sleep(interval);
                if state.stopped.load(Ordering::Relaxed) {
                    break;
                }
                let line = state.format_hud_line();
                let mut err = io::stderr().lock();
                if is_tty {
                    let pad = last_line_len.saturating_sub(line.len());
                    let _ = write!(err, "\r{line}{}", " ".repeat(pad));
                    let _ = err.flush();
                    last_line_len = line.len();
                } else {
                    let _ = writeln!(err, "{line}");
                }
            }

            if is_tty && last_line_len > 0 {
                let mut err = io::stderr().lock();
                let _ = write!(err, "\r{}\r", " ".repeat(last_line_len));
                let _ = err.flush();
            }
        })
    }

    pub fn format_hud_line(&self) -> String {
        let phase = GenPhase::from_u8(self.phase.load(Ordering::Relaxed));
        let packed = self.commits_packed.load(Ordering::Relaxed);
        let bytes = self.pack_bytes.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);

        let pct = if self.total_commits > 0 {
            (packed as f64 / self.total_commits as f64 * 100.0).min(100.0)
        } else {
            100.0
        };
        let cps = packed as f64 / elapsed;
        let mbps = bytes as f64 / (1024.0 * 1024.0) / elapsed;
        let bpc = if packed > 0 {
            bytes as f64 / packed as f64
        } else {
            0.0
        };
        let eta = if packed > 0 && packed < self.total_commits {
            format!("{:.1}s", (self.total_commits - packed) as f64 / cps.max(1.0))
        } else {
            "0.0s".to_string()
        };

        let rss_mib = self_rss_bytes().unwrap_or(0) as f64 / (1024.0 * 1024.0);
        let free_gib = free_disk_bytes(&self.watch_path).unwrap_or(0) as f64
            / (1024.0 * 1024.0 * 1024.0);

        format!(
            "[redline] {} {:>7}/{:<7} ({:5.1}%) | {:>7}/s | {:>6.1} MiB/s | {:>4.1} B/c | RSS {:>5.0} MiB | free {:>4.1} GiB | ETA {}",
            phase.label(),
            fmt_count(packed),
            fmt_count(self.total_commits),
            pct,
            fmt_count(cps as u64),
            mbps,
            bpc,
            rss_mib,
            free_gib,
            eta
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MemSnapshot {
    pub mem_total_bytes: u64,
    pub mem_available_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}

impl MemSnapshot {
    pub fn swap_used_bytes(&self) -> u64 {
        self.swap_total_bytes.saturating_sub(self.swap_free_bytes)
    }

    pub fn total_headroom_bytes(&self) -> u64 {
        self.mem_available_bytes.saturating_add(self.swap_free_bytes)
    }
}

pub fn read_meminfo() -> MemSnapshot {
    let mut snap = MemSnapshot::default();
    let Ok(content) = fs::read_to_string("/proc/meminfo") else {
        return snap;
    };
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val_str) = parts.next() else {
            continue;
        };
        let Ok(kib) = val_str.parse::<u64>() else {
            continue;
        };
        let bytes = kib * 1024;
        match key {
            "MemTotal:" => snap.mem_total_bytes = bytes,
            "MemAvailable:" => snap.mem_available_bytes = bytes,
            "SwapTotal:" => snap.swap_total_bytes = bytes,
            "SwapFree:" => snap.swap_free_bytes = bytes,
            _ => {}
        }
    }
    snap
}

pub fn self_rss_bytes() -> Option<u64> {
    proc_rss_bytes(std::process::id())
}

pub fn proc_rss_bytes(pid: u32) -> Option<u64> {
    let content = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib * 1024);
        }
    }
    None
}

pub fn free_disk_bytes(path: &Path) -> io::Result<u64> {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        if let Some(parent) = probe.parent() {
            probe = parent.to_path_buf();
        } else {
            probe = PathBuf::from("/");
            break;
        }
    }
    let c_path = CString::new(probe.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat.f_bavail * stat.f_frsize)
}

pub fn fmt_count(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        format!("{n}")
    }
}

pub fn fmt_bytes(b: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let f = b as f64;
    if f >= GIB {
        format!("{:.2} GiB", f / GIB)
    } else if f >= MIB {
        format!("{:.1} MiB", f / MIB)
    } else if f >= KIB {
        format!("{:.1} KiB", f / KIB)
    } else {
        format!("{b} B")
    }
}
