# redline

An empirical teardown of Git's storage, memory, and traversal walls from **10,000 to 150,000,000 locally synthesized commits**.

All benchmarks were executed strictly locally against real `git 2.98.0` on a single 15.3 GiB laptop (no synthetic commits were ever pushed to GitHub). Every repository measured here is 100% spec-compliant `.pack` v2 + `.idx` v2 verified directly by `git rev-list`, `git index-pack`, `git commit-graph verify`, and `git fsck --full`.

---

## Key Findings

1. **`git fsck --full` breaks first — and `commit-graph` makes it 3.6× slower and 77% heavier.**
   On a 10M-commit A/B test, `git fsck --full` finished in **17.18 s / 2.25 GiB RSS** (`242 B/commit`) *without* a `commit-graph`, versus **62.12 s / 3.99 GiB RSS** (`429 B/commit`) *with* one. When a `commit-graph` is present, `git fsck` additionally invokes `verify_commit_graph()`, performing an OID-ordered cross-check that reloads commits and populates a second large in-memory working set. That explains why `fsck` stalled past **600 s** at **50M commits** (where `commit-graph` existed), yet finished in **404.8 s** at **100M commits** (where `commit-graph write` had already timed out).
2. **`commit-graph` acceleration collapses once heap + mmap exceed page cache.**
   `git rev-list --count HEAD` with `commit-graph` was **3.95× faster** at 10M (`6.01 s` vs `23.75 s`) and **3.00× faster** at 25M (`17.84 s` vs `53.61 s`). At **50M commits**, Git's `7.90 GiB` commit-struct heap evicted the `2.79 GiB` mmap'd `commit-graph` from page cache, triggering **664,775 major page faults** and causing warm `rev-list` to jump **5.35×** (`17.84 s → 95.37 s`) — shrinking the speedup to **1.34×**.
3. **Every Git command has a distinct, predictable per-commit RAM budget (which determines failure order).**
   Measured via kernel `wait4(ru_maxrss)` across linear runs before swap pressure:
   - `git index-pack`: **~88 B/commit** — most memory-efficient; survived **100M objects** in `226.3 s` (`8.19 GiB` RSS).
   - `git rev-list --count` (warm / cold): **~170–190 B/commit** — survived **100M commits** in `306.7 s` with `zram0` compression (`3.57:1`).
   - `git fsck --full` (no `commit-graph`): **~242 B/commit** — survived **100M commits** in `404.8 s`.
   - `git commit-graph write`: **~291–308 B/commit** — **collapsed at 100M**, saturating `15.25 / 15.3 GiB` of `zram0` (`10.86M` major faults).
   - `git fsck --full` (with `commit-graph`): **~429–435 B/commit** — **collapsed at 50M** (`11.21 GiB` RSS + `12.44 GiB` zram).
   - `git repack -ad`: **~569 B/commit** (plus ~2× temporary disk).
4. **`git rev-parse HEAD~N` retains commit buffers in memory.**
   Walking halfway through 100M commits (`git rev-parse HEAD~50000000`) drove `zram0` to **13.98 GiB** — *more* virtual memory than `git rev-list --count HEAD` used across all 100M commits — because `rev-parse` preserves raw commit buffers (`save_commit_buffer`) while `rev-list --count` frees them.
5. **Packfile v2 hits an RFC 1951 entropy floor at ~62–65 B/commit; zero-CPU stored deltas win on both write and read.**
   Each linear commit embeds a 40-char ASCII parent SHA-1 (20 bytes of irreducible entropy). Because zlib resets per object, `libdeflate` level 6–12 reaches a hard floor of **62.07 B/commit** (`.pack`) versus **65.24 B/commit** for uncompressed RFC 1950 zlib stored blocks (`delta-stored`) — saving just **3.17 B/commit** at **17×** slower generation and **26% slower** cold `git rev-list`.
6. **Depth-1 star-deltas crush depth-50 delta chains on `git fsck` and beat plain commits on cold reads.**
   At 5M commits, depth-1 star-deltas (`1` full base per `256` commits, 2-byte `OBJ_OFS_DELTA` offset) beat undeltified `plain` commits by **2.15×** on cold `rev-list` (`7.22 s` vs `15.54 s`) at **39% less disk** (`93.2` vs `153.6 B/c`), while traditional depth-50 `delta-chain` (matching `git repack` defaults) blew up `git fsck --full` to **58.02 s** (`2.36×` slower than depth-1 star-delta) due to OID-ordered random lookups repeatedly walking deep chains.
7. **Tip lookups stay O(1) even at 150,000,000 commits.**
   On a **150M-commit** repository (`5 × 30M` packs `< 2 GiB` each, `13.03 GiB` total, synthesized in `94.4 s`), `git log -n 100` returned in **12 ms** and `git rev-list --max-count=100000` returned in **116 ms**.

---

## Scaling Sweep (`10k → 100M` Commits)

Linear empty-tree history (`delta-stored`, single packfile, `git 2.98.0` on i7-1355U, 15.3 GiB RAM + 15.3 GiB `zram0`). Raw data: [scaling_sweep.csv](data/scaling_sweep.csv) · [benchmark_suite.json](data/benchmark_suite.json).

| Commits | Repo (`.pack`+`.idx`) | `commit-graph` | `rev-list` Cold | `rev-list` Warm | `rev-parse` Mid (Cold → Warm) | `cg write` | `git index-pack` | `fsck --full` | Peak Git RSS |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10k | 912 KiB (93.4 B/c) | 587 KiB | 0.013 s | 0.005 s | 0.009 s → 0.003 s | 0.022 s | 0.029 s | 0.054 s | 15.3 MiB |
| 100k | 8.9 MiB (93.3 B/c) | 5.7 MiB | 0.081 s | 0.038 s | 0.050 s → 0.018 s | 0.243 s | 0.222 s | 0.365 s | 64.5 MiB |
| 500k | 44.5 MiB (93.2 B/c) | 28.6 MiB | 0.476 s | 0.222 s | 0.273 s → 0.110 s | 1.404 s | 0.924 s | 1.849 s | 272.5 MiB |
| 1M | 88.9 MiB (93.2 B/c) | 57.2 MiB | 0.954 s | 0.437 s | 0.557 s → 0.222 s | 3.212 s | 1.990 s | 4.510 s | 542.8 MiB |
| 2.5M | 222.3 MiB (93.2 B/c) | 143.1 MiB | 2.909 s | 1.239 s | 1.472 s → 0.579 s | 8.422 s | 5.111 s | 13.424 s | 1.01 GiB |
| 5M | 444.6 MiB (93.2 B/c) | 286.1 MiB | 7.513 s | 2.808 s | 4.109 s → 1.259 s | 24.651 s | 11.626 s | 32.769 s | 2.00 GiB |
| 10M | 889.2 MiB (93.2 B/c) | 572.2 MiB | 23.753 s | 6.012 s | 8.119 s → 2.602 s | 47.883 s | 24.341 s | 78.754 s | 4.00 GiB |
| 25M | 2.17 GiB (93.2 B/c) | 1.40 GiB | 53.613 s | 17.836 s | 26.152 s → 7.415 s | 160.903 s | 69.822 s | 228.340 s | 10.13 GiB |
| 50M | 4.47 GiB (96.0 B/c)* | 2.79 GiB | 127.470 s | 95.365 s | 53.618 s → 17.337 s | 293.301 s | 157.020 s | **timeout (600.8 s)**† | 11.21 GiB |
| 100M | 9.18 GiB (98.6 B/c)* | — | 306.659 s | — | 147.114 s → — | **timeout (421.8 s)** | 226.311 s | 404.822 s‡ | 11.27 GiB |

*\*Packfile crossed 2 GiB at ~32.9M commits, activating `.idx` v2 64-bit offsets (+8 B/object past 2 GiB).*
*†Ran with the `2.79 GiB` `commit-graph` present (`11.21 GiB` RSS + `12.44 GiB` zram, `1.12M` major faults).*
*‡Ran without a `commit-graph` because `commit-graph write` timed out (`11.27 GiB` RSS, `8.21M` major faults).*

![Git Operation Latency Across Scale](charts/latency_scaling.svg)

![Peak Resident Memory Scaling & RAM Ceiling](charts/memory_cliff.svg)

![On-Disk Repository Footprint](charts/disk_footprint.svg)

---

## Controlled A/B Proof: `commit-graph` vs. `git fsck --full` (10M Commits)

To isolate the 50M vs. 100M `fsck` inversion, `git fsck --full` was run back-to-back on the same 10M-commit repository before and after `git commit-graph write --reachable`. Raw data: [fsck_commit_graph_ab.csv](data/fsck_commit_graph_ab.csv).

| Operation (10,000,000 commits) | Wall Time | Peak RSS | RSS / Commit | Delta |
| :--- | ---: | ---: | ---: | ---: |
| `git fsck --full` **(no `commit-graph`)** | **17.18 s** | **2.25 GiB** (2,307 MiB) | 241.9 B/c | baseline |
| `git commit-graph write --reachable` | 38.44 s | 2.73 GiB (2,800 MiB) | 293.6 B/c | — |
| `git fsck --full` **(with `commit-graph`)** | **62.12 s** | **3.99 GiB** (4,089 MiB) | 428.8 B/c | **3.62× slower, +77% RAM** |

---

## Pack Layout & Graph Topology Matrix (5M Commits)

Six repository representations at `5,000,000` commits, comparing pack encoding, delta depth, multi-pack + `multi-pack-index` (`MIDX`), and a 4-branch merge DAG (`merge_every = 64`). Raw data: [pack_modes.csv](data/pack_modes.csv).

| Representation (5M commits) | Gen Time | Repo Size (B/c) | `rev-list` Cold | `rev-list` Warm | `cg write` | `fsck --full` | `fsck` Peak RSS |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `delta-stored` (depth-1 star, stored) | 0.90 s | 93.2 B/c | 7.22 s | 4.01 s | 20.84 s | 34.87 s | 2.00 GiB |
| `delta-star` (depth-1 star, deflate L6) | 15.58 s | **90.1 B/c** | 9.13 s | 2.70 s | 24.05 s | **24.56 s** | 1.99 GiB |
| `delta-chain` (depth-50 chained) | 0.98 s | 93.4 B/c | 5.91 s | 2.50 s | 18.34 s | **58.02 s** | 2.16 GiB |
| `plain` (undeltified `OBJ_COMMIT`) | 9.77 s | 153.6 B/c | 15.54 s | 2.41 s | 26.56 s | 39.98 s | 2.28 GiB |
| `delta-stored + MIDX` (`5 × 1M` packs) | **0.79 s** | 93.2 B/c | 6.11 s | 2.50 s | 17.94 s | 24.96 s | 2.03 GiB |
| `plain` + 4-branch merge DAG | 27.67 s | 153.2 B/c | 18.54 s | 2.61 s | 32.98 s | 43.00 s | 2.28 GiB |

![Pack Layout & Topology Comparison](charts/pack_layout_comparison.svg)

---

## Synthesis Throughput & Maximum Local Scale

Synthesizing packfiles directly in Rust (Block-0 64-byte SHA-1 midstate + x86_64 SHA-NI register-only hex loop + 4-stage pipeline + 256-bucket parallel radix `.idx` builder) versus standard Git CLI paths. Raw data: [synthesis_baselines.csv](data/synthesis_baselines.csv) · [engine_limits.csv](data/engine_limits.csv).

| Synthesis Path | Commits Tested | Wall Time | Throughput | Peak RSS | Disk (B/commit) | vs. `git commit` |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `git commit --allow-empty` loop | 500 | 2.84 s | 176 /s | — | 499.3 B/c | 1× |
| `git fast-import` (piped stream) | 500,000 | 7.01 s | 71.3k /s | 52.6 MiB | 153.5 B/c | 405× |
| Direct pack (`plain`, libdeflate L1) | 5,000,000 | 11.97 s | 417.7k /s | 244.1 MiB | 153.6 B/c | 2,372× |
| Direct pack (`delta-star`, libdeflate L6) | 5,000,000 | 13.70 s | 364.9k /s | 254.7 MiB | 90.1 B/c | 2,072× |
| **Direct pack (`delta-stored`, SHA-NI)** | **5,000,000** | **0.85 s** | **5.90M /s** | **217.2 MiB** | **93.2 B/c** | **33,506×** |

![Synthesis Throughput Comparison](charts/synthesis_throughput.svg)

### Pushing to Hardware Disk & Memory Limits (`100M` Spill & `150M` Multi-Pack)

| Limit Probe | Commits | Packs | Wall Time | Throughput | Pure SHA-NI Chain | Peak RSS | On-Disk Size | Real `git` Spot Checks |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| Bounded-RAM external-spill `.idx` | **100,000,000** | 1 | 128.26 s | 780k /s | 7.23 s (`13.8M/s`) | **603.9 MiB** | 9.18 GiB (`98.6 B/c`) | `count-objects` 0.30 s; `log -n 100` 3.49 s |
| Multi-pack `< 2 GiB` (`5 × 30M`, 32-bit `.idx`) | **150,000,000** | 5 | **94.40 s** | **1.59M /s** | 8.81 s (`17.0M/s`) | **1.33 GiB** | **13.03 GiB** (`93.2 B/c`) | `count-objects` 0.33 s; `log -n 100` **12 ms**; `rev-list -n 100k` **116 ms** |

*(Cool-CPU burst at 10M commits reached **8.82M commits/s** end-to-end in `1.134 s`, with the P-core SHA-NI chain running at `15.53M–17.02M hashes/s`.)*

---

## Files

- [METHODOLOGY.md](METHODOLOGY.md) — Hardware, kernel, Git configuration, measurement primitives, packfile binary layout, and caveats.
- `data/` — Raw CSV and JSON datasets for every table and chart above.
- `charts/` — Self-contained SVG plots generated directly from `data/benchmark_suite.json`.
