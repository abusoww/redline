use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use crate::bench::{CmdMetric, FullBenchmarkSuite, TierResult};
use crate::progress::{fmt_bytes, fmt_count};

const BG: &str = "#ffffff";
const BORDER: &str = "#d0d7de";
const GRID: &str = "#e5e7eb";
const AXIS: &str = "#9ca3af";
const INK: &str = "#111827";
const MUTED: &str = "#6b7280";

const C_CRIMSON: &str = "#dc2626"; // redline / wall / fsck
const C_BLUE: &str = "#2563eb";    // cold rev-list
const C_TEAL: &str = "#0d9488";    // warm commit-graph rev-list
const C_AMBER: &str = "#d97706";   // commit-graph write
const C_SLATE: &str = "#334155";   // redline gen / neutral
const C_VIOLET: &str = "#7c3aed";  // git index-pack / extra

fn op_of<'a>(t: &'a TierResult, name: &str) -> Option<&'a CmdMetric> {
    t.ops.iter().find(|o| o.op == name)
}

fn svg_header(w: usize, h: usize, title: &str, subtitle: &str) -> String {
    let mut s = String::with_capacity(16_384);
    let _ = writeln!(
        s,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">"##
    );
    let _ = writeln!(
        s,
        r##"  <style>
    text {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif; fill: {INK}; }}
    .mono {{ font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; }}
    .title {{ font-size: 16px; font-weight: 700; }}
    .sub {{ font-size: 12px; fill: {MUTED}; }}
    .ax {{ font-size: 11px; fill: {MUTED}; }}
    .ax-title {{ font-size: 11.5px; font-weight: 600; fill: {INK}; }}
    .legend {{ font-size: 11px; fill: {INK}; }}
    .annot {{ font-size: 10.5px; font-weight: 600; paint-order: stroke; stroke: {BG}; stroke-width: 3.5px; stroke-linejoin: round; }}
  </style>"##
    );
    let _ = writeln!(
        s,
        r##"  <rect x="0.5" y="0.5" width="{}" height="{}" rx="8" fill="{BG}" stroke="{BORDER}"/>"##,
        w - 1,
        h - 1
    );
    let _ = writeln!(s, r##"  <text x="28" y="32" class="title">{}</text>"##, xml_esc(title));
    let _ = writeln!(s, r##"  <text x="28" y="50" class="sub">{}</text>"##, xml_esc(subtitle));
    s
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

struct Series {
    label: &'static str,
    color: &'static str,
    dashed: bool,
    /// `(x_commits, y_val, aborted_label)`
    points: Vec<(f64, f64, Option<String>)>,
}

fn render_log_log_chart(
    title: &str,
    subtitle: &str,
    y_label: &str,
    series: &[Series],
    h_ref_line: Option<(f64, &str)>,
    y_ticks: &[(f64, &str)],
) -> String {
    let w = 920usize;
    let h = 492usize;
    let mut s = svg_header(w, h, title, subtitle);

    let ml = 78.0f64;
    let mr = 42.0f64;
    let mt = 76.0f64;
    let mb = 114.0f64;
    let pw = w as f64 - ml - mr;
    let ph = h as f64 - mt - mb;

    let mut min_x = f64::INFINITY;
    let mut max_x = 0.0f64;
    let mut min_y = f64::INFINITY;
    let mut max_y = 0.0f64;
    for ser in series {
        for &(x, y, _) in &ser.points {
            if x > 0.0 && y > 0.0 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if let Some((ry, _)) = h_ref_line {
        max_y = max_y.max(ry * 1.25);
    }
    if !min_x.is_finite() || !min_y.is_finite() {
        let _ = writeln!(s, "</svg>");
        return s;
    }

    let x_lo = (min_x.log10().floor()).min(4.0);
    let x_hi = (max_x.log10().ceil()).max(7.5);
    let y_lo = y_ticks
        .first()
        .map(|(v, _)| v.log10())
        .unwrap_or_else(|| min_y.log10().floor());
    let y_hi = y_ticks
        .last()
        .map(|(v, _)| v.log10())
        .unwrap_or_else(|| max_y.log10().ceil());

    let sx = |x: f64| ml + ((x.log10() - x_lo) / (x_hi - x_lo)) * pw;
    let sy = |y: f64| mt + ph - ((y.log10().clamp(y_lo, y_hi) - y_lo) / (y_hi - y_lo)) * ph;

    for &(yv, lbl) in y_ticks {
        if yv.log10() < y_lo - 1e-6 || yv.log10() > y_hi + 1e-6 {
            continue;
        }
        let y = sy(yv);
        let _ = writeln!(
            s,
            r##"  <line x1="{ml:.1}" y1="{y:.1}" x2="{:.1}" y2="{y:.1}" stroke="{GRID}" stroke-width="1"/>"##,
            ml + pw
        );
        let _ = writeln!(
            s,
            r##"  <text x="{:.1}" y="{:.1}" text-anchor="end" class="ax mono">{}</text>"##,
            ml - 10.0,
            y + 4.0,
            xml_esc(lbl)
        );
    }

    let x_ticks: &[(f64, &str)] = &[
        (1e4, "10k"),
        (1e5, "100k"),
        (1e6, "1M"),
        (1e7, "10M"),
        (5e7, "50M"),
        (1e8, "100M"),
    ];
    for &(xv, lbl) in x_ticks {
        let lx = xv.log10();
        if lx < x_lo - 1e-6 || lx > x_hi + 1e-6 {
            continue;
        }
        let x = sx(xv);
        let _ = writeln!(
            s,
            r##"  <line x1="{x:.1}" y1="{mt:.1}" x2="{x:.1}" y2="{:.1}" stroke="{GRID}" stroke-width="1"/>"##,
            mt + ph
        );
        let _ = writeln!(
            s,
            r##"  <text x="{x:.1}" y="{:.1}" text-anchor="middle" class="ax mono">{lbl}</text>"##,
            mt + ph + 18.0
        );
    }

    let _ = writeln!(
        s,
        r##"  <line x1="{ml:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="{AXIS}" stroke-width="1.2"/>"##,
        mt + ph,
        ml + pw,
        mt + ph
    );
    let _ = writeln!(
        s,
        r##"  <line x1="{ml:.1}" y1="{mt:.1}" x2="{ml:.1}" y2="{:.1}" stroke="{AXIS}" stroke-width="1.2"/>"##,
        mt + ph
    );

    let _ = writeln!(
        s,
        r##"  <text x="{:.1}" y="{:.1}" text-anchor="middle" class="ax-title">Commit count (log scale)</text>"##,
        ml + pw / 2.0,
        mt + ph + 40.0
    );
    let _ = writeln!(
        s,
        r##"  <text x="20" y="{:.1}" text-anchor="middle" transform="rotate(-90 20 {:.1})" class="ax-title">{}</text>"##,
        mt + ph / 2.0,
        mt + ph / 2.0,
        xml_esc(y_label)
    );

    if let Some((ry, rlbl)) = h_ref_line {
        let y = sy(ry);
        let _ = writeln!(
            s,
            r##"  <line x1="{ml:.1}" y1="{y:.1}" x2="{:.1}" y2="{y:.1}" stroke="{C_CRIMSON}" stroke-width="1.4" stroke-dasharray="6,4"/>"##,
            ml + pw
        );
        let _ = writeln!(
            s,
            r##"  <text x="{:.1}" y="{:.1}" text-anchor="start" class="annot" style="fill:{C_CRIMSON}">{}</text>"##,
            ml + 8.0,
            y - 6.0,
            xml_esc(rlbl)
        );
    }

    for ser in series {
        if ser.points.is_empty() {
            continue;
        }
        let mut d = String::new();
        for (i, &(x, y, _)) in ser.points.iter().enumerate() {
            let px = sx(x);
            let py = sy(y);
            let _ = write!(d, "{}{px:.1},{py:.1}", if i == 0 { "M" } else { " L" });
        }
        let dash = if ser.dashed {
            r##" stroke-dasharray="5,4""##
        } else {
            ""
        };
        let _ = writeln!(
            s,
            r##"  <path d="{d}" fill="none" stroke="{}" stroke-width="2.2"{dash}/>"##,
            ser.color
        );
        for &(x, y, ref abort) in &ser.points {
            let px = sx(x);
            let py = sy(y);
            if let Some(lbl) = abort {
                if let Some(note_text) = lbl.strip_prefix("note:") {
                    let _ = writeln!(
                        s,
                        r##"  <circle cx="{px:.1}" cy="{py:.1}" r="3.6" fill="{}" stroke="{BG}" stroke-width="1.2"/>"##,
                        ser.color
                    );
                    let _ = writeln!(
                        s,
                        r##"  <text x="{:.1}" y="{:.1}" text-anchor="end" class="annot" style="fill:{}">{}</text>"##,
                        px - 6.0,
                        py + 15.0,
                        ser.color,
                        xml_esc(note_text)
                    );
                } else {
                    let _ = writeln!(
                        s,
                        r##"  <g stroke="{}" stroke-width="2.2"><line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}"/><line x1="{:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}"/></g>"##,
                        ser.color,
                        px - 4.5, py - 4.5, px + 4.5, py + 4.5,
                        px - 4.5, py + 4.5, px + 4.5, py - 4.5,
                    );
                    let dy = if ser.color == C_AMBER { -11.0 } else { -8.0 };
                    let _ = writeln!(
                        s,
                        r##"  <text x="{:.1}" y="{:.1}" text-anchor="end" class="annot" style="fill:{}">{}</text>"##,
                        px - 7.0,
                        py + dy,
                        ser.color,
                        xml_esc(lbl)
                    );
                }
            } else {
                let _ = writeln!(
                    s,
                    r##"  <circle cx="{px:.1}" cy="{py:.1}" r="3.4" fill="{}" stroke="{BG}" stroke-width="1.2"/>"##,
                    ser.color
                );
            }
        }
    }

    let active_series: Vec<&Series> = series.iter().filter(|ser| !ser.points.is_empty()).collect();
    let cols = 3usize;
    let col_w = (pw / cols as f64).max(220.0);
    for (idx, ser) in active_series.iter().enumerate() {
        let row = idx / cols;
        let col = idx % cols;
        let lx = ml + col as f64 * col_w;
        let ly = mt + ph + 66.0 + row as f64 * 22.0;
        let dash = if ser.dashed {
            r##" stroke-dasharray="4,3""##
        } else {
            ""
        };
        let _ = writeln!(
            s,
            r##"  <line x1="{lx:.1}" y1="{:.1}" x2="{:.1}" y2="{:.1}" stroke="{}" stroke-width="2.5"{dash}/>"##,
            ly - 4.0,
            lx + 18.0,
            ly - 4.0,
            ser.color
        );
        let _ = writeln!(
            s,
            r##"  <text x="{:.1}" y="{ly:.1}" class="legend">{}</text>"##,
            lx + 24.0,
            xml_esc(ser.label)
        );
    }

    let _ = writeln!(s, "</svg>");
    s
}

pub fn generate_all_charts(suite: &FullBenchmarkSuite, charts_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(charts_dir)?;

    {
        let collect_op = |op_name: &str| -> Vec<(f64, f64, Option<String>)> {
            suite
                .scaling_sweep
                .iter()
                .filter_map(|t| {
                    let m = op_of(t, op_name)?;
                    if m.status == "skipped" || m.wall_secs <= 0.0 {
                        return None;
                    }
                    let abort = if m.status != "ok" {
                        if op_name == "fsck_full" && t.commit_graph_bytes > 0 {
                            Some(format!("{} (w/ cg)", m.status))
                        } else {
                            Some(m.status.clone())
                        }
                    } else if op_name == "fsck_full" && t.commit_graph_bytes == 0 && t.commits >= 50_000_000 {
                        Some("note:ok (no cg)".to_string())
                    } else {
                        None
                    };
                    Some((t.commits as f64, m.wall_secs, abort))
                })
                .collect()
        };

        let gen_pts: Vec<(f64, f64, Option<String>)> = suite
            .scaling_sweep
            .iter()
            .map(|t| (t.commits as f64, t.gen_total_secs, None))
            .collect();

        let series = vec![
            Series { label: "redline gen", color: C_SLATE, dashed: true, points: gen_pts },
            Series { label: "rev-list (cold)", color: C_BLUE, dashed: false, points: collect_op("rev_list_cold") },
            Series { label: "rev-list (commit-graph)", color: C_TEAL, dashed: false, points: collect_op("rev_list_warm") },
            Series { label: "commit-graph write", color: C_AMBER, dashed: false, points: collect_op("commit_graph_write") },
            Series { label: "git fsck --full", color: C_CRIMSON, dashed: false, points: collect_op("fsck_full") },
            Series { label: "git index-pack", color: C_VIOLET, dashed: true, points: collect_op("git_index_pack") },
        ];

        let svg = render_log_log_chart(
            "Git Operation Latency Across Scale (10k → 100M Commits)",
            &format!("{} | {} | note: 100M fsck ran without commit-graph (cg write timed out)", suite.system.git_version, suite.system.cpu_model),
            "Wall-clock time (seconds, log scale)",
            &series,
            None,
            &[
                (0.001, "1 ms"),
                (0.01, "10 ms"),
                (0.1, "100 ms"),
                (1.0, "1 s"),
                (10.0, "10 s"),
                (100.0, "100 s"),
                (1000.0, "1000 s"),
            ],
        );
        fs::write(charts_dir.join("latency_scaling.svg"), svg)?;
    }

    {
        let mib = |b: u64| (b as f64 / (1024.0 * 1024.0)).max(1.0);
        let collect_rss = |op_name: &str| -> Vec<(f64, f64, Option<String>)> {
            suite
                .scaling_sweep
                .iter()
                .filter_map(|t| {
                    let m = op_of(t, op_name)?;
                    if m.status == "skipped" || m.peak_rss_bytes == 0 {
                        return None;
                    }
                    let abort = (m.status != "ok").then(|| m.status.clone());
                    Some((t.commits as f64, mib(m.peak_rss_bytes), abort))
                })
                .collect()
        };
        let gen_rss: Vec<(f64, f64, Option<String>)> = suite
            .scaling_sweep
            .iter()
            .filter(|t| t.gen_peak_rss_bytes > 0)
            .map(|t| (t.commits as f64, mib(t.gen_peak_rss_bytes), None))
            .collect();

        let phys_ram_mib = suite.system.mem_total_bytes as f64 / (1024.0 * 1024.0);
        let ram_label = format!("Physical RAM ({:.1} GiB)", phys_ram_mib / 1024.0);

        let series = vec![
            Series { label: "redline gen", color: C_SLATE, dashed: true, points: gen_rss },
            Series { label: "rev-list (cold)", color: C_BLUE, dashed: false, points: collect_rss("rev_list_cold") },
            Series { label: "rev-list (commit-graph)", color: C_TEAL, dashed: false, points: collect_rss("rev_list_warm") },
            Series { label: "commit-graph write", color: C_AMBER, dashed: false, points: collect_rss("commit_graph_write") },
            Series { label: "git fsck --full", color: C_CRIMSON, dashed: false, points: collect_rss("fsck_full") },
            Series { label: "git index-pack", color: C_VIOLET, dashed: true, points: collect_rss("git_index_pack") },
        ];

        let svg = render_log_log_chart(
            "Peak Resident Memory (RSS) Scaling & Hardware RAM Ceiling",
            "Kernel wait4(ru_maxrss) peak physical RSS (zram0 3.57:1 swap absorbs heap overflow above ~11 GiB)",
            "Peak RSS (MiB, log scale)",
            &series,
            Some((phys_ram_mib, &ram_label)),
            &[
                (5.0, "5 MiB"),
                (10.0, "10 MiB"),
                (100.0, "100 MiB"),
                (1024.0, "1 GiB"),
                (4096.0, "4 GiB"),
                (16384.0, "16 GiB"),
                (32768.0, "32 GiB"),
            ],
        );
        fs::write(charts_dir.join("memory_cliff.svg"), svg)?;
    }

    {
        let to_mib = |b: u64| (b as f64 / (1024.0 * 1024.0)).max(0.1);
        let pack_pts: Vec<(f64, f64, Option<String>)> = suite
            .scaling_sweep
            .iter()
            .map(|t| (t.commits as f64, to_mib(t.pack_bytes), None))
            .collect();
        let pack_idx_pts: Vec<(f64, f64, Option<String>)> = suite
            .scaling_sweep
            .iter()
            .map(|t| (t.commits as f64, to_mib(t.pack_bytes + t.idx_bytes), None))
            .collect();
        let with_cg_pts: Vec<(f64, f64, Option<String>)> = suite
            .scaling_sweep
            .iter()
            .filter(|t| t.commit_graph_bytes > 0)
            .map(|t| (t.commits as f64, to_mib(t.pack_bytes + t.idx_bytes + t.commit_graph_bytes), None))
            .collect();

        let series = vec![
            Series { label: ".pack only (~65 B/c)", color: C_SLATE, dashed: true, points: pack_pts },
            Series { label: ".pack + .idx (~93-101 B/c)", color: C_BLUE, dashed: false, points: pack_idx_pts },
            Series { label: ".pack + .idx + commit-graph (~155 B/c)", color: C_AMBER, dashed: false, points: with_cg_pts },
        ];

        let svg = render_log_log_chart(
            "On-Disk Repository Footprint Across Scale",
            "Depth-1 star-delta packfile (.pack), pack index (.idx v2), and commit-graph",
            "On-disk size (MiB, log scale)",
            &series,
            Some((2048.0, "2 GiB (.idx 64-bit offset threshold)")),
            &[
                (0.5, "512 KiB"),
                (1.0, "1 MiB"),
                (10.0, "10 MiB"),
                (100.0, "100 MiB"),
                (1024.0, "1 GiB"),
                (10240.0, "10 GiB"),
                (20480.0, "20 GiB"),
            ],
        );
        fs::write(charts_dir.join("disk_footprint.svg"), svg)?;
    }

    if !suite.gen_baselines.is_empty() {
        let svg = render_synthesis_bar_chart(suite);
        fs::write(charts_dir.join("synthesis_throughput.svg"), svg)?;
    }

    if !suite.pack_modes.is_empty() {
        let svg = render_pack_modes_chart(suite);
        fs::write(charts_dir.join("pack_layout_comparison.svg"), svg)?;
    }

    Ok(())
}

fn render_synthesis_bar_chart(suite: &FullBenchmarkSuite) -> String {
    let n = suite.gen_baselines.len();
    let w = 880usize;
    let h = 140 + n * 52;
    let mut s = svg_header(
        w,
        h,
        "Commit Synthesis Throughput: git CLI vs. git fast-import vs. redline",
        "Log-scale commits/sec on i7-1355U (12 threads, SHA-NI), verified with git fsck",
    );

    let ml = 250.0f64;
    let mr = 148.0f64;
    let mt = 76.0f64;
    let pw = w as f64 - ml - mr;

    let min_exp = 2.0f64; // 100/s
    let max_exp = 7.0f64; // 10M/s
    let sx = |v: f64| ml + ((v.max(100.0).log10() - min_exp) / (max_exp - min_exp)).clamp(0.0, 1.0) * pw;

    for (exp, lbl) in [(2.0, "100/s"), (3.0, "1k/s"), (4.0, "10k/s"), (5.0, "100k/s"), (6.0, "1M/s"), (7.0, "10M/s")] {
        let x = ml + ((exp - min_exp) / (max_exp - min_exp)) * pw;
        let _ = writeln!(
            s,
            r##"  <line x1="{x:.1}" y1="{mt:.1}" x2="{x:.1}" y2="{:.1}" stroke="{GRID}" stroke-width="1"/>"##,
            mt + (n as f64) * 52.0
        );
        let _ = writeln!(
            s,
            r##"  <text x="{x:.1}" y="{:.1}" text-anchor="middle" class="ax mono">{lbl}</text>"##,
            mt + (n as f64) * 52.0 + 18.0
        );
    }

    for (i, b) in suite.gen_baselines.iter().enumerate() {
        let y = mt + 10.0 + i as f64 * 52.0;
        let bw = (sx(b.commits_per_sec) - ml).max(4.0);
        let color = if b.method.contains("delta-stored") {
            C_CRIMSON
        } else if b.method.starts_with("redline") {
            C_BLUE
        } else {
            C_SLATE
        };
        let _ = writeln!(
            s,
            r##"  <text x="{:.1}" y="{:.1}" text-anchor="end" class="legend">{}</text>"##,
            ml - 12.0,
            y + 18.0,
            xml_esc(&b.method)
        );
        let _ = writeln!(
            s,
            r##"  <rect x="{ml:.1}" y="{y:.1}" width="{bw:.1}" height="28" rx="3" fill="{color}"/>"##
        );
        let _ = writeln!(
            s,
            r##"  <text x="{:.1}" y="{:.1}" class="ax mono" style="fill:{INK};font-weight:600">{}/s ({:.0} B/c)</text>"##,
            ml + bw + 8.0,
            y + 18.0,
            fmt_count(b.commits_per_sec as u64),
            b.bytes_per_commit
        );
    }

    let _ = writeln!(s, "</svg>");
    s
}

fn render_pack_modes_chart(suite: &FullBenchmarkSuite) -> String {
    let modes = &suite.pack_modes;
    let n = modes.len();
    let commits = modes.first().map(|m| m.commits).unwrap_or(0);
    let w = 880usize;
    let h = 155 + n * 58;
    let mut s = svg_header(
        w,
        h,
        &format!("Pack Layout & Topology Impact at {} Commits", fmt_count(commits)),
        "Comparing on-disk density (B/commit) vs. cold git rev-list and git fsck --full latency",
    );

    let ml = 195.0f64;
    let mt = 88.0f64;
    let left_w = 215.0f64;
    let right_x = ml + left_w + 100.0;
    let right_w = w as f64 - right_x - 68.0;

    let max_bpc = modes
        .iter()
        .map(|m| m.bytes_per_commit_total)
        .fold(100.0f64, f64::max)
        * 1.15;
    let max_sec = modes
        .iter()
        .flat_map(|m| [op_of(m, "rev_list_cold").map(|o| o.wall_secs).unwrap_or(0.0), op_of(m, "fsck_full").map(|o| o.wall_secs).unwrap_or(0.0)])
        .fold(1.0f64, f64::max)
        * 1.15;

    let _ = writeln!(s, r##"  <text x="{ml:.1}" y="{:.1}" class="ax-title">Total Size (B/commit)</text>"##, mt - 14.0);
    let _ = writeln!(s, r##"  <text x="{right_x:.1}" y="{:.1}" class="ax-title">Cold rev-list (blue) vs. fsck --full (red)</text>"##, mt - 14.0);

    for (i, m) in modes.iter().enumerate() {
        let y = mt + 8.0 + i as f64 * 58.0;
        let lbl = if m.topology.starts_with("dag") {
            format!("{} (4-branch DAG)", m.mode)
        } else if m.mode == "delta-star" {
            "delta-star (deflate L6)".to_string()
        } else {
            m.mode.clone()
        };
        let _ = writeln!(
            s,
            r##"  <text x="{:.1}" y="{:.1}" text-anchor="end" class="legend">{}</text>"##,
            ml - 12.0,
            y + 22.0,
            xml_esc(&lbl)
        );

        let bw = (m.bytes_per_commit_total / max_bpc) * left_w;
        let _ = writeln!(
            s,
            r##"  <rect x="{ml:.1}" y="{:.1}" width="{bw:.1}" height="20" rx="3" fill="{C_SLATE}"/>"##,
            y + 8.0
        );
        let _ = writeln!(
            s,
            r##"  <text x="{:.1}" y="{:.1}" class="ax mono">{:.1} B/c</text>"##,
            ml + bw + 6.0,
            y + 22.0,
            m.bytes_per_commit_total
        );

        if let Some(rl) = op_of(m, "rev_list_cold") {
            let rw = (rl.wall_secs / max_sec) * right_w;
            let _ = writeln!(
                s,
                r##"  <rect x="{right_x:.1}" y="{:.1}" width="{rw:.1}" height="14" rx="2" fill="{C_BLUE}"/>"##,
                y + 2.0
            );
            let _ = writeln!(
                s,
                r##"  <text x="{:.1}" y="{:.1}" class="ax mono">{:.2}s</text>"##,
                right_x + rw + 6.0,
                y + 13.0,
                rl.wall_secs
            );
        }
        if let Some(fs) = op_of(m, "fsck_full") {
            let fw = (fs.wall_secs / max_sec) * right_w;
            let _ = writeln!(
                s,
                r##"  <rect x="{right_x:.1}" y="{:.1}" width="{fw:.1}" height="14" rx="2" fill="{C_CRIMSON}"/>"##,
                y + 20.0
            );
            let _ = writeln!(
                s,
                r##"  <text x="{:.1}" y="{:.1}" class="ax mono">{:.2}s</text>"##,
                right_x + fw + 6.0,
                y + 31.0,
                fs.wall_secs
            );
        }
    }

    let _ = writeln!(s, "</svg>");
    s
}

pub fn format_scaling_markdown_table(tiers: &[TierResult]) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "| Commits | Gen Time | Gen Rate | Repo (.pack+.idx) | + Commit-Graph | `rev-list` Cold | `rev-list` Warm | `cg write` | `fsck --full` | Peak Git RSS |"
    );
    let _ = writeln!(
        s,
        "| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    let fmt_op = |m: Option<&CmdMetric>| -> String {
        match m {
            None => "-".to_string(),
            Some(x) if x.status == "ok" => format!("{:.2}s", x.wall_secs),
            Some(x) if x.status == "skipped" => "skipped".to_string(),
            Some(x) => format!("**{}** ({:.1}s)", x.status, x.wall_secs),
        }
    };
    for t in tiers {
        let peak_git_rss = t
            .ops
            .iter()
            .map(|o| o.peak_rss_bytes)
            .max()
            .unwrap_or(0);
        let _ = writeln!(
            s,
            "| {} | {:.2}s | {}/s | {} ({:.1} B/c) | {} | {} | {} | {} | {} | {} |",
            fmt_count(t.commits),
            t.gen_total_secs,
            fmt_count(t.gen_commits_per_sec as u64),
            fmt_bytes(t.pack_bytes + t.idx_bytes),
            t.bytes_per_commit_total,
            if t.commit_graph_bytes > 0 {
                fmt_bytes(t.commit_graph_bytes)
            } else {
                "-".to_string()
            },
            fmt_op(op_of(t, "rev_list_cold")),
            fmt_op(op_of(t, "rev_list_warm")),
            fmt_op(op_of(t, "commit_graph_write")),
            fmt_op(op_of(t, "fsck_full")),
            if peak_git_rss > 0 {
                fmt_bytes(peak_git_rss)
            } else {
                "-".to_string()
            },
        );
    }
    s
}
