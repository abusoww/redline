use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn redline_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_redline"))
}

fn run_git(repo: &PathBuf, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn gen_and_verify(name: &str, commits: u64, extra_args: &[&str]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("redline_integ_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);

    let status = Command::new(redline_bin())
        .arg("gen")
        .arg("--commits")
        .arg(commits.to_string())
        .arg("--out")
        .arg(&dir)
        .arg("--quiet")
        .args(extra_args)
        .status()
        .expect("spawn redline");
    assert!(status.success(), "redline gen failed for {name}");

    let count = run_git(&dir, &["rev-list", "--count", "HEAD"]);
    assert_eq!(count, commits.to_string(), "rev-list mismatch for {name}");

    run_git(&dir, &["fsck", "--full", "--strict"]);
    run_git(&dir, &["commit-graph", "write", "--reachable"]);
    run_git(&dir, &["commit-graph", "verify"]);

    // Verify commit-graph didn't break rev-list
    let count_cg = run_git(&dir, &["rev-list", "--count", "HEAD"]);
    assert_eq!(count_cg, commits.to_string());

    dir
}

#[test]
fn test_all_pack_modes_strict_git_compat() {
    for mode in ["delta-star", "delta-stored", "delta-chain", "plain"] {
        let dir = gen_and_verify(&format!("mode_{mode}"), 2500, &["--mode", mode]);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn test_edge_case_commit_counts() {
    for n in [1u64, 2, 50, 255, 256, 257, 513] {
        let dir = gen_and_verify(&format!("edge_{n}"), n, &["--mode", "delta-star"]);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn test_multipack_and_midx_compat() {
    let dir = gen_and_verify(
        "multipack",
        2500,
        &["--mode", "delta-star", "--commits-per-pack", "700"],
    );
    run_git(&dir, &["multi-pack-index", "write"]);
    run_git(&dir, &["multi-pack-index", "verify"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_spill_idx_compat() {
    let dir = gen_and_verify(
        "spill_idx",
        2500,
        &["--mode", "delta-star", "--spill-idx", "true"],
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_dag_topology_compat() {
    let dir = gen_and_verify(
        "dag",
        2500,
        &[
            "--mode",
            "delta-star",
            "--topology",
            "dag",
            "--dag-branches",
            "4",
            "--dag-merge-every",
            "32",
        ],
    );
    let merges: u64 = run_git(&dir, &["rev-list", "--merges", "--count", "HEAD"])
        .parse()
        .unwrap();
    assert!(merges > 10, "expected merge commits in DAG, got {merges}");
    let _ = fs::remove_dir_all(&dir);
}
