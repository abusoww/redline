mod bench;
mod hasher;
mod idx;
mod pack;
mod progress;
mod repo;
mod report;

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::bench::{
    FullBenchmarkSuite, TierBenchOptions, benchmark_gen_baselines, benchmark_single_tier,
    collect_system_info, write_suite_outputs,
};
use crate::pack::{PackConfig, PackMode, Topology};
use crate::progress::{fmt_bytes, fmt_count};

#[derive(Parser)]
#[command(
    name = "redline",
    version,
    about = "Write Git packfiles directly and benchmark git at scale"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Synthesize a valid bare Git repository directly into .pack + .idx
    Gen {
        /// Number of commits to synthesize
        #[arg(short, long)]
        commits: u64,

        /// Output directory for the bare Git repository
        #[arg(short, long)]
        out: PathBuf,

        /// Pack object layout mode
        #[arg(short, long, value_enum, default_value_t = PackMode::DeltaStored)]
        mode: PackMode,

        /// Commit graph topology: "linear" or "dag"
        #[arg(short, long, default_value = "linear")]
        topology: String,

        /// Number of parallel branches for --topology dag
        #[arg(long, default_value_t = 4)]
        dag_branches: usize,

        /// Commits between merges for --topology dag
        #[arg(long, default_value_t = 64)]
        dag_merge_every: usize,

        /// libdeflate compression level (1..=12; ignored for delta-stored)
        #[arg(short = 'l', long, default_value_t = 1)]
        level: i32,

        /// Split output across multiple packfiles of at most N commits each
        #[arg(long)]
        commits_per_pack: Option<u64>,

        /// Force disk-spilled .idx builder (true/false); default auto-detects from available RAM
        #[arg(long)]
        spill_idx: Option<bool>,

        /// Verify generated repo with `git rev-list --count HEAD` + `git fsck --full --strict`
        #[arg(long)]
        verify: bool,

        /// Suppress live progress HUD
        #[arg(short, long)]
        quiet: bool,

        /// Emit stats as JSON to stdout
        #[arg(long)]
        json: bool,
    },

    /// Run full scaling sweep, pack-mode comparison, and synthesis baselines
    Bench {
        /// Scratch directory for temporary generated repos (auto-cleaned after every tier)
        #[arg(long)]
        scratch: PathBuf,

        /// Output directory for benchmark JSON + CSV files
        #[arg(long)]
        data_out: PathBuf,

        /// Optional output directory for live SVG charts
        #[arg(long)]
        charts_out: Option<PathBuf>,

        /// Comma-separated commit counts for the linear scaling sweep
        #[arg(
            long,
            default_value = "10000,100000,500000,1000000,2500000,5000000,10000000,25000000,50000000"
        )]
        tiers: String,

        /// Commit count for the 6-way pack layout & topology comparison (0 to skip)
        #[arg(long, default_value_t = 5_000_000)]
        pack_mode_commits: u64,

        /// Run `git commit` + `git fast-import` + `redline` synthesis throughput baselines
        #[arg(long)]
        baselines: bool,

        /// Append into an existing benchmark_suite.json instead of overwriting
        #[arg(long)]
        append: bool,

        /// Per-command timeout in seconds
        #[arg(long, default_value_t = 480)]
        timeout_secs: u64,

        /// Maximum commit count for running `git repack -ad`
        #[arg(long, default_value_t = 1_000_000)]
        max_repack_commits: u64,

        /// Maximum commit count for running `git index-pack`
        #[arg(long, default_value_t = 25_000_000)]
        max_index_pack_commits: u64,

        /// Maximum commit count for running `git fsck --full`
        #[arg(long, default_value_t = 50_000_000)]
        max_fsck_commits: u64,

        /// Suppress periodic HUD lines
        #[arg(short, long)]
        quiet: bool,
    },

    /// Regenerate SVG charts and Markdown tables from an existing benchmark_suite.json
    Report {
        /// Path to benchmark_suite.json
        #[arg(long)]
        input: PathBuf,

        /// Output directory for SVG charts
        #[arg(long)]
        charts_out: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Gen {
            commits,
            out,
            mode,
            topology,
            dag_branches,
            dag_merge_every,
            level,
            commits_per_pack,
            spill_idx,
            verify,
            quiet,
            json,
        } => {
            let topo = match topology.as_str() {
                "linear" => Topology::Linear,
                "dag" => Topology::Dag {
                    branches: dag_branches,
                    merge_every: dag_merge_every,
                },
                other => {
                    return Err(
                        format!("unknown topology '{other}' (expected linear|dag)").into()
                    );
                }
            };

            let cfg = PackConfig {
                commits,
                mode,
                topology: topo,
                compression_level: level,
                commits_per_pack,
                spill_idx,
                quiet,
            };

            let stats = repo::generate_bare_repo(&out, &cfg)?;

            if verify {
                eprintln!("[redline] verifying with git rev-list + git fsck --full --strict ...");
                repo::verify_repo_with_git(&out, commits, true)?;
                eprintln!("[redline] verification PASSED ({commits} commits, strict fsck clean)");
            }

            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!(
                    "generated {} commits ({}, {}, {} pack{}) in {:.3}s ({}/s)",
                    fmt_count(stats.commits),
                    stats.mode,
                    stats.topology,
                    stats.pack_files,
                    if stats.pack_files == 1 { "" } else { "s" },
                    stats.total_secs,
                    fmt_count(stats.commits_per_sec as u64),
                );
                println!(
                    "  hash:  {} (pure chain {:.3}s = {}/s)",
                    stats.hash_backend,
                    stats.hash_secs,
                    fmt_count(stats.hash_commits_per_sec as u64),
                );
                println!(
                    "  pack:  {} ({:.2} B/commit) in {:.3}s",
                    fmt_bytes(stats.pack_bytes),
                    stats.bytes_per_commit_pack,
                    stats.pack_secs,
                );
                println!(
                    "  idx:   {} ({:.2} B/commit total, spill={}) in {:.3}s (sort {:.3}s + write {:.3}s)",
                    fmt_bytes(stats.idx_bytes),
                    stats.bytes_per_commit_total,
                    stats.idx_spill,
                    stats.idx_secs,
                    stats.idx_sort_secs,
                    stats.idx_write_secs,
                );
                println!("  HEAD:  {}", stats.tip_oid);
            }
            Ok(())
        }

        Commands::Bench {
            scratch,
            data_out,
            charts_out,
            tiers,
            pack_mode_commits,
            baselines,
            append,
            timeout_secs,
            max_repack_commits,
            max_index_pack_commits,
            max_fsck_commits,
            quiet,
        } => {
            fs::create_dir_all(&scratch)?;
            fs::create_dir_all(&data_out)?;

            let json_path = data_out.join("benchmark_suite.json");
            let mut suite = if append && json_path.exists() {
                let raw = fs::read_to_string(&json_path)?;
                serde_json::from_str::<FullBenchmarkSuite>(&raw)?
            } else {
                FullBenchmarkSuite {
                    system: collect_system_info(),
                    scaling_sweep: Vec::new(),
                    pack_modes: Vec::new(),
                    gen_baselines: Vec::new(),
                }
            };

            let flush_outputs = |suite: &FullBenchmarkSuite| -> Result<(), Box<dyn std::error::Error>> {
                write_suite_outputs(suite, &data_out)?;
                if let Some(ref cdir) = charts_out {
                    report::generate_all_charts(suite, cdir)?;
                }
                Ok(())
            };

            if baselines {
                eprintln!("\n=== [PHASE A: SYNTHESIS THROUGHPUT BASELINES] ===");
                suite.gen_baselines = benchmark_gen_baselines(&scratch, quiet)?;
                flush_outputs(&suite)?;
            }

            let tier_counts: Vec<u64> = tiers
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().parse::<u64>())
                .collect::<Result<Vec<_>, _>>()?;

            if !tier_counts.is_empty() {
                eprintln!("\n=== [PHASE B: LINEAR SCALING SWEEP ({} tiers)] ===", tier_counts.len());
                for n in tier_counts {
                    let opts = TierBenchOptions {
                        commits: n,
                        mode: PackMode::DeltaStored,
                        topology: Topology::Linear,
                        level: 1,
                        commits_per_pack: None,
                        spill_idx: None,
                        run_midx: false,
                        run_fsck: n <= max_fsck_commits,
                        run_index_pack: n <= max_index_pack_commits,
                        run_repack: n <= max_repack_commits,
                        timeout_secs,
                        quiet,
                    };
                    match benchmark_single_tier(&scratch, &opts) {
                        Ok(res) => {
                            if let Some(pos) = suite.scaling_sweep.iter().position(|t| t.commits == n) {
                                suite.scaling_sweep[pos] = res;
                            } else {
                                suite.scaling_sweep.push(res);
                                suite.scaling_sweep.sort_by_key(|t| t.commits);
                            }
                            flush_outputs(&suite)?;
                        }
                        Err(e) => {
                            eprintln!("  [stop] tier {} aborted: {e}", fmt_count(n));
                        }
                    }
                }
            }

            if pack_mode_commits > 0 {
                eprintln!(
                    "\n=== [PHASE C: PACK LAYOUT & TOPOLOGY MATRIX ({} commits)] ===",
                    fmt_count(pack_mode_commits)
                );
                let configs = vec![
                    (PackMode::DeltaStored, Topology::Linear, 1, None, false),
                    (PackMode::DeltaStar, Topology::Linear, 6, None, false),
                    (PackMode::DeltaChain, Topology::Linear, 1, None, false),
                    (PackMode::Plain, Topology::Linear, 1, None, false),
                    (
                        PackMode::DeltaStored,
                        Topology::Linear,
                        1,
                        Some((pack_mode_commits / 5).max(1)),
                        true,
                    ),
                    (
                        PackMode::Plain,
                        Topology::Dag {
                            branches: 4,
                            merge_every: 64,
                        },
                        1,
                        None,
                        false,
                    ),
                ];

                suite.pack_modes.clear();
                for (mode, topology, level, cpp, run_midx) in configs {
                    let opts = TierBenchOptions {
                        commits: pack_mode_commits,
                        mode,
                        topology,
                        level,
                        commits_per_pack: cpp,
                        spill_idx: Some(false),
                        run_midx,
                        run_fsck: true,
                        run_index_pack: false,
                        run_repack: false,
                        timeout_secs,
                        quiet,
                    };
                    let res = benchmark_single_tier(&scratch, &opts)?;
                    suite.pack_modes.push(res);
                    flush_outputs(&suite)?;
                }
            }

            println!("\n{}", report::format_scaling_markdown_table(&suite.scaling_sweep));
            Ok(())
        }

        Commands::Report { input, charts_out } => {
            let raw = fs::read_to_string(&input)?;
            let suite: FullBenchmarkSuite = serde_json::from_str(&raw)?;
            report::generate_all_charts(&suite, &charts_out)?;
            println!("{}", report::format_scaling_markdown_table(&suite.scaling_sweep));
            Ok(())
        }
    }
}
