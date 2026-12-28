use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use crate::hasher::oid_to_hex_string;
use crate::pack::{PackBuildStats, PackConfig, generate_packs};
use crate::progress::{GenPhase, LiveTelemetry, fmt_bytes, free_disk_bytes};

pub fn generate_bare_repo(repo_dir: &Path, cfg: &PackConfig) -> io::Result<PackBuildStats> {
    if repo_dir.exists() {
        fs::remove_dir_all(repo_dir)?;
    }

    let bpc = if cfg.commits_per_pack.is_some_and(|c| c <= 32_000_000) {
        cfg.mode.est_bytes_per_commit().min(94)
    } else {
        cfg.mode.est_bytes_per_commit()
    };
    let est_bytes = cfg
        .commits
        .saturating_mul(bpc)
        .saturating_mul(112)
        / 100
        + 512 * 1024 * 1024;
    if let Ok(avail) = free_disk_bytes(repo_dir) {
        if avail < est_bytes {
            return Err(io::Error::other(format!(
                "insufficient disk space at {}: {} free, estimated {} needed (including safety margin)",
                repo_dir.display(),
                fmt_bytes(avail),
                fmt_bytes(est_bytes),
            )));
        }
    }

    let objects_dir = repo_dir.join("objects");
    let pack_dir = objects_dir.join("pack");
    let info_dir = objects_dir.join("info");
    let heads_dir = repo_dir.join("refs").join("heads");
    let tags_dir = repo_dir.join("refs").join("tags");

    fs::create_dir_all(&pack_dir)?;
    fs::create_dir_all(&info_dir)?;
    fs::create_dir_all(&heads_dir)?;
    fs::create_dir_all(&tags_dir)?;

    fs::write(repo_dir.join("HEAD"), b"ref: refs/heads/main\n")?;
    fs::write(
        repo_dir.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n",
    )?;

    let telemetry = LiveTelemetry::new(cfg.commits, repo_dir.to_path_buf());
    let hud_handle = telemetry.spawn_hud(cfg.quiet);

    let result = generate_packs(&pack_dir, cfg, &telemetry);

    telemetry.set_phase(GenPhase::Done);
    telemetry.stop();
    let _ = hud_handle.join();

    let (tip_oid, stats) = result?;
    let tip_line = format!("{}\n", oid_to_hex_string(&tip_oid));
    fs::write(heads_dir.join("main"), tip_line.as_bytes())?;

    Ok(stats)
}

pub fn verify_repo_with_git(repo_dir: &Path, expected_commits: u64, full_fsck: bool) -> io::Result<()> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(repo_dir)
        .args(["rev-list", "--count", "HEAD"])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let count_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let got: u64 = count_str.parse().map_err(|e| {
        io::Error::other(format!("failed to parse git rev-list output '{count_str}': {e}"))
    })?;
    if got != expected_commits {
        return Err(io::Error::other(format!(
            "commit count mismatch: expected {expected_commits}, git reported {got}"
        )));
    }

    if full_fsck {
        let fsck = Command::new("git")
            .arg("--git-dir")
            .arg(repo_dir)
            .args(["fsck", "--full", "--strict"])
            .output()?;
        if !fsck.status.success() {
            return Err(io::Error::other(format!(
                "git fsck --full --strict failed: {}\n{}",
                String::from_utf8_lossy(&fsck.stdout),
                String::from_utf8_lossy(&fsck.stderr)
            )));
        }
    }

    Ok(())
}

pub fn dir_size_bytes(path: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            total += dir_size_bytes(&entry.path())?;
        } else {
            total += meta.len();
        }
    }
    Ok(total)
}
