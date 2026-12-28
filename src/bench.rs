use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::pack::{PackMode, Topology};
use crate::progress::{fmt_bytes, fmt_count, free_disk_bytes, proc_rss_bytes, read_meminfo};
use crate::repo::dir_size_bytes;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CmdMetric {
    pub op: String,
    pub status: String, // "ok" | "timeout" | "oom_guard" | "oom_killed" | "error" | "skipped"
    pub wall_secs: f64,
    pub user_secs: f64,
    pub sys_secs: f64,
    pub peak_rss_bytes: u64,
    pub major_faults: u64,
    pub minor_faults: u64,
    pub peak_swap_used_bytes: u64,
    pub note: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierResult {
    pub commits: u64,
    pub mode: String,
    pub topology: String,
    pub pack_files: usize,
    pub gen_total_secs: f64,
    pub gen_hash_secs: f64,
    pub gen_pack_secs: f64,
    pub gen_idx_secs: f64,
    pub gen_commits_per_sec: f64,
    pub gen_peak_rss_bytes: u64,
    pub gen_idx_spill: bool,
    pub pack_bytes: u64,
    pub idx_bytes: u64,
    pub commit_graph_bytes: u64,
    pub total_repo_bytes_before_cg: u64,
    pub total_repo_bytes_after_cg: u64,
    pub bytes_per_commit_pack: f64,
    pub bytes_per_commit_total: f64,
    pub ops: Vec<CmdMetric>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BaselineGenResult {
    pub method: String,
    pub commits: u64,
    pub wall_secs: f64,
    pub commits_per_sec: f64,
    pub peak_rss_bytes: u64,
    pub repo_bytes: u64,
    pub bytes_per_commit: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SystemInfo {
    pub git_version: String,
    pub kernel: String,
    pub cpu_model: String,
    pub cpu_threads: usize,
    pub mem_total_bytes: u64,
    pub swap_total_bytes: u64,
    pub rustc_version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FullBenchmarkSuite {
    pub system: SystemInfo,
    pub scaling_sweep: Vec<TierResult>,
    pub pack_modes: Vec<TierResult>,
    pub gen_baselines: Vec<BaselineGenResult>,
}

pub fn collect_system_info() -> SystemInfo {
    let run_str = |cmd: &str, args: &[&str]| -> String {
        Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "unknown".to_string())
    };
    let cpu_model = fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split(':').nth(1))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    let mem = read_meminfo();
    SystemInfo {
        git_version: run_str("git", &["--version"]),
        kernel: run_str("uname", &["-srm"]),
        cpu_model,
        cpu_threads: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        mem_total_bytes: mem.mem_total_bytes,
        swap_total_bytes: mem.swap_total_bytes,
        rustc_version: run_str("rustc", &["--version"]),
    }
}

/// Run a child command and reap it with wait4(2) for ru_maxrss / cpu / page faults,
/// killing it on timeout or low memory headroom.
pub fn run_measured_cmd(
    op: &str,
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
    min_headroom_bytes: u64,
    quiet: bool,
) -> (CmdMetric, String) {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }

    let t0 = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return (
                CmdMetric {
                    op: op.to_string(),
                    status: "error".to_string(),
                    wall_secs: 0.0,
                    user_secs: 0.0,
                    sys_secs: 0.0,
                    peak_rss_bytes: 0,
                    major_faults: 0,
                    minor_faults: 0,
                    peak_swap_used_bytes: 0,
                    note: format!("spawn failed: {e}"),
                },
                String::new(),
            );
        }
    };

    let pid = child.id() as libc::pid_t;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    // drain pipes on side threads so a chatty child can't block on a full pipe
    let stdout_thr = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe.take() {
            let _ = io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });
    let stderr_thr = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe.take() {
            let _ = io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });

    let mut rusage: libc::rusage = unsafe { std::mem::zeroed() };
    let mut wstatus: libc::c_int = 0;
    let mut polled_peak_rss: u64 = 0;
    let mut peak_swap_used: u64 = 0;
    let mut abort_reason: Option<&'static str> = None;
    let mut last_log = Instant::now();
    let mut last_mem_poll = Instant::now() - Duration::from_secs(1);

    loop {
        let rc = unsafe { libc::wait4(pid, &mut wstatus, libc::WNOHANG, &mut rusage) };
        if rc == pid {
            break;
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        let elapsed = t0.elapsed();
        if last_mem_poll.elapsed() >= Duration::from_millis(150) {
            last_mem_poll = Instant::now();
            if let Some(rss) = proc_rss_bytes(pid as u32) {
                if rss > polled_peak_rss {
                    polled_peak_rss = rss;
                }
            }
            let mem = read_meminfo();
            let swap_used = mem.swap_used_bytes();
            if swap_used > peak_swap_used {
                peak_swap_used = swap_used;
            }

            if !quiet && last_log.elapsed() >= Duration::from_secs(3) {
                eprintln!(
                    "    [live] {:<22} {:>6.1}s | child RSS {:>8} | avail RAM {:>8} | zram used {:>8}",
                    op,
                    elapsed.as_secs_f64(),
                    fmt_bytes(polled_peak_rss),
                    fmt_bytes(mem.mem_available_bytes),
                    fmt_bytes(swap_used),
                );
                last_log = Instant::now();
            }

            if mem.total_headroom_bytes() < min_headroom_bytes
                && polled_peak_rss > 512 * 1024 * 1024
            {
                abort_reason = Some("oom_guard");
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                unsafe {
                    libc::wait4(pid, &mut wstatus, 0, &mut rusage);
                }
                break;
            }
        }

        if elapsed >= timeout {
            abort_reason = Some("timeout");
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            unsafe {
                libc::wait4(pid, &mut wstatus, 0, &mut rusage);
            }
            break;
        }

        let sleep_dur = if elapsed < Duration::from_millis(100) {
            Duration::from_millis(1)
        } else if elapsed < Duration::from_secs(2) {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(100)
        };
        std::thread::sleep(sleep_dur);
    }

    let wall_secs = t0.elapsed().as_secs_f64();
    let stdout_bytes = stdout_thr.join().unwrap_or_default();
    let stderr_bytes = stderr_thr.join().unwrap_or_default();
    let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    // already reaped by wait4
    std::mem::forget(child);

    let kernel_rss = (rusage.ru_maxrss.max(0) as u64) * 1024;
    let peak_rss = kernel_rss.max(polled_peak_rss);
    let user_secs = rusage.ru_utime.tv_sec as f64 + rusage.ru_utime.tv_usec as f64 / 1e6;
    let sys_secs = rusage.ru_stime.tv_sec as f64 + rusage.ru_stime.tv_usec as f64 / 1e6;

    let (status, note) = if let Some(reason) = abort_reason {
        (
            reason.to_string(),
            format!("aborted ({reason}) at {wall_secs:.1}s, RSS {}", fmt_bytes(peak_rss)),
        )
    } else if libc::WIFEXITED(wstatus) {
        let code = libc::WEXITSTATUS(wstatus);
        if code == 0 {
            ("ok".to_string(), String::new())
        } else {
            (
                "error".to_string(),
                format!(
                    "exit {code}: {}",
                    stderr_str.lines().take(2).collect::<Vec<_>>().join(" | ")
                ),
            )
        }
    } else if libc::WIFSIGNALED(wstatus) {
        let sig = libc::WTERMSIG(wstatus);
        if sig == libc::SIGKILL {
            (
                "oom_killed".to_string(),
                format!("killed by SIGKILL (OOM) at RSS {}", fmt_bytes(peak_rss)),
            )
        } else {
            ("error".to_string(), format!("killed by signal {sig}"))
        }
    } else {
        ("error".to_string(), "unknown wait status".to_string())
    };

    (
        CmdMetric {
            op: op.to_string(),
            status,
            wall_secs,
            user_secs,
            sys_secs,
            peak_rss_bytes: peak_rss,
            major_faults: rusage.ru_majflt.max(0) as u64,
            minor_faults: rusage.ru_minflt.max(0) as u64,
            peak_swap_used_bytes: peak_swap_used,
            note,
        },
        stdout_str,
    )
}

fn run_git_op(
    op: &str,
    repo: &Path,
    git_args: &[&str],
    timeout: Duration,
    quiet: bool,
) -> (CmdMetric, String) {
    let mut args = vec!["--git-dir".to_string(), repo.display().to_string()];
    args.extend(git_args.iter().map(|s| s.to_string()));
    // keep 1.2 GiB of RAM+swap free so the host stays responsive
    run_measured_cmd(op, "git", &args, None, timeout, 1280 * 1024 * 1024, quiet)
}

#[derive(Clone, Debug)]
pub struct TierBenchOptions {
    pub commits: u64,
    pub mode: PackMode,
    pub topology: Topology,
    pub level: i32,
    pub commits_per_pack: Option<u64>,
    pub spill_idx: Option<bool>,
    pub run_midx: bool,
    pub run_fsck: bool,
    pub run_index_pack: bool,
    pub run_repack: bool,
    pub timeout_secs: u64,
    pub quiet: bool,
}

pub fn benchmark_single_tier(
    scratch_dir: &Path,
    opts: &TierBenchOptions,
) -> io::Result<TierResult> {
    let repo_dir = scratch_dir.join(format!("repo_{}_{}", opts.mode.as_str(), opts.commits));
    if repo_dir.exists() {
        fs::remove_dir_all(&repo_dir)?;
    }
    fs::create_dir_all(scratch_dir)?;

    let timeout = Duration::from_secs(opts.timeout_secs);
    let label = match opts.topology {
        Topology::Linear => opts.mode.as_str().to_string(),
        Topology::Dag { .. } => format!("{}+dag", opts.mode.as_str()),
    };

    eprintln!(
        "\n=== [TIER {} commits | {} | {} pack-split={:?}] ===",
        fmt_count(opts.commits),
        label,
        if opts.run_midx { "midx" } else { "std" },
        opts.commits_per_pack,
    );

    // run gen as a child of ourselves so ru_maxrss covers only the generator
    let self_exe = std::env::current_exe()?;
    let mut gen_args = vec![
        "gen".to_string(),
        "--commits".to_string(),
        opts.commits.to_string(),
        "--out".to_string(),
        repo_dir.display().to_string(),
        "--mode".to_string(),
        opts.mode.as_str().to_string(),
        "--level".to_string(),
        opts.level.to_string(),
        "--json".to_string(),
    ];
    if let Topology::Dag {
        branches,
        merge_every,
    } = opts.topology
    {
        gen_args.extend([
            "--topology".to_string(),
            "dag".to_string(),
            "--dag-branches".to_string(),
            branches.to_string(),
            "--dag-merge-every".to_string(),
            merge_every.to_string(),
        ]);
    }
    if let Some(cpp) = opts.commits_per_pack {
        gen_args.extend(["--commits-per-pack".to_string(), cpp.to_string()]);
    }
    if let Some(sp) = opts.spill_idx {
        gen_args.extend(["--spill-idx".to_string(), sp.to_string()]);
    }
    if opts.quiet {
        gen_args.push("--quiet".to_string());
    }

    let (gen_cmd, gen_stdout) = run_measured_cmd(
        "redline_gen",
        &self_exe.display().to_string(),
        &gen_args,
        None,
        timeout,
        1024 * 1024 * 1024,
        opts.quiet,
    );
    if gen_cmd.status != "ok" {
        let _ = fs::remove_dir_all(&repo_dir);
        return Err(io::Error::other(format!(
            "redline gen failed for {} commits: {} ({})",
            opts.commits, gen_cmd.status, gen_cmd.note
        )));
    }

    let gen_stats: crate::pack::PackBuildStats = serde_json::from_str(&gen_stdout)
        .map_err(|e| io::Error::other(format!("failed to parse gen stats JSON: {e}")))?;
    let total_before_cg = dir_size_bytes(&repo_dir)?;

    eprintln!(
        "  [ok] redline_gen          {:>7.3}s | {:>8}/s | RSS {:>8} | pack {} + idx {} ({:.1} B/c)",
        gen_stats.total_secs,
        fmt_count(gen_stats.commits_per_sec as u64),
        fmt_bytes(gen_cmd.peak_rss_bytes),
        fmt_bytes(gen_stats.pack_bytes),
        fmt_bytes(gen_stats.idx_bytes),
        gen_stats.bytes_per_commit_total,
    );

    let mut ops: Vec<CmdMetric> = Vec::new();
    let mut record = |m: CmdMetric| {
        eprintln!(
            "  [{:<4}] {:<20} {:>7.3}s | RSS {:>8} | majflt {:>5} | {}",
            if m.status == "ok" { "ok" } else { &m.status[..m.status.len().min(4)] },
            m.op,
            m.wall_secs,
            fmt_bytes(m.peak_rss_bytes),
            m.major_faults,
            if m.note.is_empty() { "" } else { &m.note },
        );
        ops.push(m);
    };

    if opts.run_midx {
        let (m, _) = run_git_op("midx_write", &repo_dir, &["multi-pack-index", "write"], timeout, opts.quiet);
        record(m);
    }

    let (mut m, out) = run_git_op(
        "rev_list_cold",
        &repo_dir,
        &["-c", "core.commitGraph=false", "rev-list", "--count", "HEAD"],
        timeout,
        opts.quiet,
    );
    if m.status == "ok" && out != opts.commits.to_string() {
        m.status = "error".to_string();
        m.note = format!("expected {}, got {out}", opts.commits);
    }
    record(m);

    let (m, _) = run_git_op(
        "log_100_cold",
        &repo_dir,
        &["-c", "core.commitGraph=false", "log", "-n", "100", "--format=%H", "HEAD"],
        timeout,
        opts.quiet,
    );
    record(m);

    let half = (opts.commits / 2).max(1);
    let deep_rev = format!("HEAD~{half}");
    if matches!(opts.topology, Topology::Linear) && opts.commits >= 2 {
        let (m, _) = run_git_op(
            "rev_parse_mid_cold",
            &repo_dir,
            &["-c", "core.commitGraph=false", "rev-parse", &deep_rev],
            timeout,
            opts.quiet,
        );
        record(m);
    }

    let est_cg = opts.commits.saturating_mul(65) + 512 * 1024 * 1024;
    let avail_for_cg = free_disk_bytes(&repo_dir).unwrap_or(0);
    let mut commit_graph_bytes = 0u64;
    let mut cg_ok = false;
    if avail_for_cg >= est_cg {
        let (m, _) = run_git_op(
            "commit_graph_write",
            &repo_dir,
            &["commit-graph", "write", "--reachable"],
            timeout,
            opts.quiet,
        );
        cg_ok = m.status == "ok";
        record(m);
        if cg_ok {
            let cg_path = repo_dir.join("objects").join("info").join("commit-graph");
            if let Ok(meta) = fs::metadata(&cg_path) {
                commit_graph_bytes = meta.len();
            }
        }
    } else {
        record(CmdMetric {
            op: "commit_graph_write".to_string(),
            status: "skipped".to_string(),
            wall_secs: 0.0,
            user_secs: 0.0,
            sys_secs: 0.0,
            peak_rss_bytes: 0,
            major_faults: 0,
            minor_faults: 0,
            peak_swap_used_bytes: 0,
            note: format!("low disk ({} free, need ~{})", fmt_bytes(avail_for_cg), fmt_bytes(est_cg)),
        });
    }

    let total_after_cg = dir_size_bytes(&repo_dir).unwrap_or(total_before_cg);

    if cg_ok {
        let (mut m, out) = run_git_op(
            "rev_list_warm",
            &repo_dir,
            &["-c", "core.commitGraph=true", "rev-list", "--count", "HEAD"],
            timeout,
            opts.quiet,
        );
        if m.status == "ok" && out != opts.commits.to_string() {
            m.status = "error".to_string();
            m.note = format!("expected {}, got {out}", opts.commits);
        }
        record(m);

        let (m, _) = run_git_op(
            "log_100_warm",
            &repo_dir,
            &["-c", "core.commitGraph=true", "log", "-n", "100", "--format=%H", "HEAD"],
            timeout,
            opts.quiet,
        );
        record(m);

        if matches!(opts.topology, Topology::Linear) && opts.commits >= 2 {
            let (m, _) = run_git_op(
                "rev_parse_mid_warm",
                &repo_dir,
                &["-c", "core.commitGraph=true", "rev-parse", &deep_rev],
                timeout,
                opts.quiet,
            );
            record(m);
        }
    }

    if opts.run_index_pack && gen_stats.pack_files == 1 {
        let pack_dir = repo_dir.join("objects").join("pack");
        if let Some(pack_file) = fs::read_dir(&pack_dir)
            .ok()
            .and_then(|mut it| {
                it.find_map(|e| {
                    let p = e.ok()?.path();
                    (p.extension().and_then(|x| x.to_str()) == Some("pack")).then_some(p)
                })
            })
        {
            let tmp_idx = scratch_dir.join("git_index_pack_tmp.idx");
            let _ = fs::remove_file(&tmp_idx);
            let est_idx = gen_stats.idx_bytes + 512 * 1024 * 1024;
            if free_disk_bytes(scratch_dir).unwrap_or(0) >= est_idx {
                let args = vec![
                    "index-pack".to_string(),
                    "-o".to_string(),
                    tmp_idx.display().to_string(),
                    pack_file.display().to_string(),
                ];
                let (m, _) = run_measured_cmd(
                    "git_index_pack",
                    "git",
                    &args,
                    None,
                    timeout,
                    1280 * 1024 * 1024,
                    opts.quiet,
                );
                record(m);
                let _ = fs::remove_file(&tmp_idx);
            }
        }
    }

    if opts.run_fsck {
        let (m, _) = run_git_op(
            "fsck_full",
            &repo_dir,
            &["fsck", "--full"],
            timeout,
            opts.quiet,
        );
        record(m);
    }

    if opts.run_repack {
        let need = total_before_cg.saturating_mul(5) / 2 + 1024 * 1024 * 1024;
        if free_disk_bytes(&repo_dir).unwrap_or(0) >= need {
            let (m, _) = run_git_op(
                "repack_ad",
                &repo_dir,
                &["repack", "-ad", "-q"],
                timeout,
                opts.quiet,
            );
            record(m);
        }
    }

    // free the disk before the next tier
    let _ = fs::remove_dir_all(&repo_dir);

    Ok(TierResult {
        commits: opts.commits,
        mode: if opts.run_midx {
            format!("{}+midx", gen_stats.mode)
        } else {
            gen_stats.mode
        },
        topology: gen_stats.topology,
        pack_files: gen_stats.pack_files,
        gen_total_secs: gen_stats.total_secs,
        gen_hash_secs: gen_stats.hash_secs,
        gen_pack_secs: gen_stats.pack_secs,
        gen_idx_secs: gen_stats.idx_secs,
        gen_commits_per_sec: gen_stats.commits_per_sec,
        gen_peak_rss_bytes: gen_cmd.peak_rss_bytes,
        gen_idx_spill: gen_stats.idx_spill,
        pack_bytes: gen_stats.pack_bytes,
        idx_bytes: gen_stats.idx_bytes,
        commit_graph_bytes,
        total_repo_bytes_before_cg: total_before_cg,
        total_repo_bytes_after_cg: total_after_cg,
        bytes_per_commit_pack: gen_stats.bytes_per_commit_pack,
        bytes_per_commit_total: gen_stats.bytes_per_commit_total,
        ops,
    })
}

pub fn benchmark_gen_baselines(scratch_dir: &Path, quiet: bool) -> io::Result<Vec<BaselineGenResult>> {
    let mut results = Vec::new();
    fs::create_dir_all(scratch_dir)?;

    {
        let n = 500u64;
        let repo = scratch_dir.join("baseline_git_commit");
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo)?;
        Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(&repo)
            .status()?;
        Command::new("git")
            .args(["config", "user.name", "red"])
            .current_dir(&repo)
            .status()?;
        Command::new("git")
            .args(["config", "user.email", "r@l"])
            .current_dir(&repo)
            .status()?;

        let t0 = Instant::now();
        for _ in 0..n {
            let st = Command::new("git")
                .args(["commit", "--allow-empty", "-m", "r", "-q", "--no-gpg-sign"])
                .current_dir(&repo)
                .status()?;
            if !st.success() {
                break;
            }
        }
        let secs = t0.elapsed().as_secs_f64();
        let bytes = dir_size_bytes(&repo.join(".git")).unwrap_or(0);
        let _ = fs::remove_dir_all(&repo);
        eprintln!(
            "  [baseline] git commit loop ({n}): {:.3}s ({:.0}/s, {:.1} B/c loose)",
            secs,
            n as f64 / secs,
            bytes as f64 / n as f64
        );
        results.push(BaselineGenResult {
            method: "git commit --allow-empty loop".to_string(),
            commits: n,
            wall_secs: secs,
            commits_per_sec: n as f64 / secs,
            peak_rss_bytes: 0,
            repo_bytes: bytes,
            bytes_per_commit: bytes as f64 / n as f64,
        });
    }

    {
        let n = 500_000u64;
        let repo = scratch_dir.join("baseline_fast_import");
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo)?;
        Command::new("git")
            .args(["init", "--bare", "-q", "-b", "main"])
            .current_dir(&repo)
            .status()?;

        let t0 = Instant::now();
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(&repo)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        let pid = child.id();
        let mut peak_rss = 0u64;
        {
            let stdin = child.stdin.take().unwrap();
            let mut w = io::BufWriter::with_capacity(2 * 1024 * 1024, stdin);
            for i in 0..n {
                let ts = 1_000_000_000 + (i / 256);
                writeln!(w, "commit refs/heads/main")?;
                writeln!(w, "committer red <r@l> {ts} +0000")?;
                writeln!(w, "data 2")?;
                writeln!(w, "r")?;
                if i & 0x3FFF == 0 {
                    if let Some(rss) = proc_rss_bytes(pid) {
                        peak_rss = peak_rss.max(rss);
                    }
                }
            }
            writeln!(w, "done")?;
            w.flush()?;
        }
        let st = child.wait()?;
        let secs = t0.elapsed().as_secs_f64();
        let bytes = dir_size_bytes(&repo).unwrap_or(0);
        let _ = fs::remove_dir_all(&repo);
        if st.success() {
            eprintln!(
                "  [baseline] git fast-import ({}): {:.3}s ({}/s, RSS {}, {:.1} B/c)",
                fmt_count(n),
                secs,
                fmt_count((n as f64 / secs) as u64),
                fmt_bytes(peak_rss),
                bytes as f64 / n as f64
            );
            results.push(BaselineGenResult {
                method: "git fast-import (stream)".to_string(),
                commits: n,
                wall_secs: secs,
                commits_per_sec: n as f64 / secs,
                peak_rss_bytes: peak_rss,
                repo_bytes: bytes,
                bytes_per_commit: bytes as f64 / n as f64,
            });
        }
    }

    // redline runs as a child too: a fat parent would leak its RSS into the
    // child's ru_maxrss through fork()
    let self_exe = std::env::current_exe()?;
    let n_rl = 5_000_000u64;
    for (label, mode, lvl) in [
        ("redline (plain, libdeflate L1)", PackMode::Plain, 1),
        ("redline (delta-star, libdeflate L6)", PackMode::DeltaStar, 6),
        ("redline (delta-stored, SHA-NI)", PackMode::DeltaStored, 1),
    ] {
        let repo = scratch_dir.join(format!("baseline_rl_{}_{lvl}", mode.as_str()));
        let _ = fs::remove_dir_all(&repo);
        let args = vec![
            "gen".to_string(),
            "--commits".to_string(),
            n_rl.to_string(),
            "--out".to_string(),
            repo.display().to_string(),
            "--mode".to_string(),
            mode.as_str().to_string(),
            "--level".to_string(),
            lvl.to_string(),
            "--spill-idx".to_string(),
            "false".to_string(),
            "--quiet".to_string(),
            "--json".to_string(),
        ];
        let (cmd_m, stdout) = run_measured_cmd(
            label,
            &self_exe.display().to_string(),
            &args,
            None,
            Duration::from_secs(300),
            1024 * 1024 * 1024,
            quiet,
        );
        let bytes = dir_size_bytes(&repo).unwrap_or(0);
        let _ = fs::remove_dir_all(&repo);
        if cmd_m.status == "ok" {
            let stats: crate::pack::PackBuildStats = serde_json::from_str(&stdout)
                .map_err(|e| io::Error::other(format!("baseline parse error: {e}")))?;
            eprintln!(
                "  [baseline] {:<35} ({}): {:.3}s ({}/s, RSS {}, {:.1} B/c)",
                label,
                fmt_count(n_rl),
                stats.total_secs,
                fmt_count(stats.commits_per_sec as u64),
                fmt_bytes(cmd_m.peak_rss_bytes),
                stats.bytes_per_commit_total
            );
            results.push(BaselineGenResult {
                method: label.to_string(),
                commits: n_rl,
                wall_secs: stats.total_secs,
                commits_per_sec: stats.commits_per_sec,
                peak_rss_bytes: cmd_m.peak_rss_bytes,
                repo_bytes: bytes,
                bytes_per_commit: stats.bytes_per_commit_total,
            });
        }
    }

    Ok(results)
}

pub fn write_suite_outputs(suite: &FullBenchmarkSuite, out_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(out_dir)?;

    let json_path = out_dir.join("benchmark_suite.json");
    fs::write(&json_path, serde_json::to_string_pretty(suite).unwrap())?;

    write_tiers_csv(&suite.scaling_sweep, &out_dir.join("scaling_sweep.csv"))?;

    write_tiers_csv(&suite.pack_modes, &out_dir.join("pack_modes.csv"))?;

    {
        let mut f = File::create(out_dir.join("synthesis_baselines.csv"))?;
        writeln!(
            f,
            "method,commits,wall_secs,commits_per_sec,peak_rss_bytes,repo_bytes,bytes_per_commit"
        )?;
        for b in &suite.gen_baselines {
            writeln!(
                f,
                "\"{}\",{},{:.4},{:.1},{},{},{:.2}",
                b.method,
                b.commits,
                b.wall_secs,
                b.commits_per_sec,
                b.peak_rss_bytes,
                b.repo_bytes,
                b.bytes_per_commit
            )?;
        }
    }

    Ok(())
}

fn find_op<'a>(tier: &'a TierResult, name: &str) -> Option<&'a CmdMetric> {
    tier.ops.iter().find(|o| o.op == name)
}

fn write_tiers_csv(tiers: &[TierResult], path: &Path) -> io::Result<()> {
    let mut f = File::create(path)?;
    writeln!(
        f,
        "commits,mode,topology,pack_files,gen_secs,gen_commits_per_sec,gen_rss_mib,pack_bytes,idx_bytes,cg_bytes,bytes_per_commit,rev_list_cold_secs,rev_list_cold_rss_mib,rev_list_cold_status,rev_parse_mid_cold_secs,cg_write_secs,cg_write_rss_mib,cg_write_status,rev_list_warm_secs,rev_list_warm_rss_mib,rev_parse_mid_warm_secs,fsck_secs,fsck_rss_mib,fsck_status,git_index_pack_secs,git_index_pack_rss_mib,repack_secs"
    )?;
    let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
    let secs_opt = |o: Option<&CmdMetric>| -> String {
        match o {
            Some(m) if m.status == "ok" => format!("{:.4}", m.wall_secs),
            Some(m) if m.status != "skipped" => format!("{:.4}", m.wall_secs),
            _ => String::new(),
        }
    };
    let rss_opt = |o: Option<&CmdMetric>| -> String {
        match o {
            Some(m) if m.peak_rss_bytes > 0 => format!("{:.1}", mib(m.peak_rss_bytes)),
            _ => String::new(),
        }
    };
    let st_opt = |o: Option<&CmdMetric>| -> String {
        o.map(|m| m.status.clone()).unwrap_or_default()
    };

    for t in tiers {
        let rl_c = find_op(t, "rev_list_cold");
        let rp_c = find_op(t, "rev_parse_mid_cold");
        let cg = find_op(t, "commit_graph_write");
        let rl_w = find_op(t, "rev_list_warm");
        let rp_w = find_op(t, "rev_parse_mid_warm");
        let fsck = find_op(t, "fsck_full");
        let idxp = find_op(t, "git_index_pack");
        let repk = find_op(t, "repack_ad");

        writeln!(
            f,
            "{},\"{}\",\"{}\",{},{:.4},{:.1},{:.1},{},{},{},{:.2},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            t.commits,
            t.mode,
            t.topology,
            t.pack_files,
            t.gen_total_secs,
            t.gen_commits_per_sec,
            mib(t.gen_peak_rss_bytes),
            t.pack_bytes,
            t.idx_bytes,
            t.commit_graph_bytes,
            t.bytes_per_commit_total,
            secs_opt(rl_c),
            rss_opt(rl_c),
            st_opt(rl_c),
            secs_opt(rp_c),
            secs_opt(cg),
            rss_opt(cg),
            st_opt(cg),
            secs_opt(rl_w),
            rss_opt(rl_w),
            secs_opt(rp_w),
            secs_opt(fsck),
            rss_opt(fsck),
            st_opt(fsck),
            secs_opt(idxp),
            rss_opt(idxp),
            secs_opt(repk),
        )?;
    }
    Ok(())
}
