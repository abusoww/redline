# Results

Benchmarks against real `git 2.98.0` on a single 15.3 GiB laptop (i7-1355U,
12 threads, NVMe ext4, Linux 7.3.9 with 15.3 GiB zram swap). All repos were
generated locally and deleted after each tier.

## Scaling sweep (10k to 100M commits)

Linear empty-tree history (`delta-stored`, single packfile). Raw files:
[scaling_sweep.csv](../data/scaling_sweep.csv),
[benchmark_suite.json](../data/benchmark_suite.json).

| Commits | Repo (`.pack`+`.idx`) | `commit-graph` | `rev-list` cold | `rev-list` warm | `rev-parse` mid (cold -> warm) | `cg write` | `git index-pack` | `fsck --full` | Peak git RSS |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10k | 912 KiB (93.4 B/c) | 587 KiB | 0.013 s | 0.005 s | 0.009 s -> 0.003 s | 0.022 s | 0.029 s | 0.054 s | 15.3 MiB |
| 100k | 8.9 MiB (93.3 B/c) | 5.7 MiB | 0.081 s | 0.038 s | 0.050 s -> 0.018 s | 0.243 s | 0.222 s | 0.365 s | 64.5 MiB |
| 500k | 44.5 MiB (93.2 B/c) | 28.6 MiB | 0.476 s | 0.222 s | 0.273 s -> 0.110 s | 1.404 s | 0.924 s | 1.849 s | 272.5 MiB |
| 1M | 88.9 MiB (93.2 B/c) | 57.2 MiB | 0.954 s | 0.437 s | 0.557 s -> 0.222 s | 3.212 s | 1.990 s | 4.510 s | 542.8 MiB |
| 2.5M | 222.3 MiB (93.2 B/c) | 143.1 MiB | 2.909 s | 1.239 s | 1.472 s -> 0.579 s | 8.422 s | 5.111 s | 13.424 s | 1.01 GiB |
| 5M | 444.6 MiB (93.2 B/c) | 286.1 MiB | 7.513 s | 2.808 s | 4.109 s -> 1.259 s | 24.651 s | 11.626 s | 32.769 s | 2.00 GiB |
| 10M | 889.2 MiB (93.2 B/c) | 572.2 MiB | 23.753 s | 6.012 s | 8.119 s -> 2.602 s | 47.883 s | 24.341 s | 78.754 s | 4.00 GiB |
| 25M | 2.17 GiB (93.2 B/c) | 1.40 GiB | 53.613 s | 17.836 s | 26.152 s -> 7.415 s | 160.903 s | 69.822 s | 228.340 s | 10.13 GiB |
| 50M | 4.47 GiB (96.0 B/c)* | 2.79 GiB | 127.470 s | 95.365 s | 53.618 s -> 17.337 s | 293.301 s | 157.020 s | **timeout (600.8 s)**† | 11.21 GiB |
| 100M | 9.18 GiB (98.6 B/c)* | - | 306.659 s | - | 147.114 s -> - | **timeout (421.8 s)** | 226.311 s | 404.822 s‡ | 11.27 GiB |

*Packfile crossed 2 GiB at ~32.9M commits, switching later entries to 64-bit `.idx` offsets (+8 B/object).*
†*Ran with the 2.79 GiB commit-graph on disk (11.21 GiB RSS + 12.44 GiB zram, 1.12M major faults).*
‡*Ran without a commit-graph because `commit-graph write` timed out (11.27 GiB RSS, 8.21M major faults).*

![Git operation latency](../charts/latency_scaling.svg)
![Peak RSS scaling](../charts/memory_cliff.svg)
![On-disk footprint](../charts/disk_footprint.svg)

Notes on the cliffs:
- At 50M, warm `rev-list` jumped 5.35x over 25M (17.8 s -> 95.4 s) with
  664,775 major page faults because the 7.90 GiB commit heap pushed the
  2.79 GiB mmap'd commit-graph out of page cache. `rev-parse HEAD~25M` kept
  its 3.09x speedup (53.6 s -> 17.3 s) since half the chain still fit.
- At 100M, `rev-parse HEAD~50000000` pushed zram swap to 13.98 / 15.3 GiB,
  higher than `rev-list --count HEAD` over all 100M commits, because
  `rev-parse` keeps raw commit buffers (`save_commit_buffer`) in RAM while
  `rev-list --count` discards them.
- `git commit-graph write` timed out at 100M after filling 15.25 / 15.3 GiB
  of zram (10.86M major faults). `git index-pack` stayed linear at ~88 B/commit
  and finished 100M objects in 226.3 s (8.19 GiB RSS).

## A/B check: `commit-graph` vs `git fsck --full` (10M commits)

Run back-to-back on the same 10M repo before and after `commit-graph write`.
Raw file: [fsck_commit_graph_ab.csv](../data/fsck_commit_graph_ab.csv).

| Command (10M commits) | Wall time | Peak RSS | RSS / commit |
| :--- | ---: | ---: | ---: |
| `git fsck --full` (no commit-graph) | 17.18 s | 2.25 GiB (2,307 MiB) | 241.9 B/c |
| `git commit-graph write --reachable` | 38.44 s | 2.73 GiB (2,800 MiB) | 293.6 B/c |
| `git fsck --full` (with commit-graph) | 62.12 s | 3.99 GiB (4,089 MiB) | 428.8 B/c |

With a commit-graph present, `git fsck` runs `verify_commit_graph()`, which
iterates commits in OID order and reloads them to cross-check against the
packfile. That makes `fsck` 3.62x slower and +77% heavier on RAM.

## Pack layout and topology comparison (5M commits)

Raw file: [pack_modes.csv](../data/pack_modes.csv).

| Layout (5M commits) | Gen time | Disk (B/c) | `rev-list` cold | `rev-list` warm | `cg write` | `fsck --full` | `fsck` RSS |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `delta-stored` (depth-1 star, stored) | 0.90 s | 93.2 | 7.22 s | 4.01 s | 20.84 s | 34.87 s | 2.00 GiB |
| `delta-star` (depth-1 star, deflate L6) | 15.58 s | 90.1 | 9.13 s | 2.70 s | 24.05 s | 24.56 s | 1.99 GiB |
| `delta-chain` (depth-50 chained) | 0.98 s | 93.4 | 5.91 s | 2.50 s | 18.34 s | 58.02 s | 2.16 GiB |
| `plain` (full `OBJ_COMMIT`) | 9.77 s | 153.6 | 15.54 s | 2.41 s | 26.56 s | 39.98 s | 2.28 GiB |
| `delta-stored + MIDX` (5 x 1M packs) | 0.79 s | 93.2 | 6.11 s | 2.50 s | 17.94 s | 24.96 s | 2.03 GiB |
| `plain` + 4-branch DAG (`merge/64`) | 27.67 s | 153.2 | 18.54 s | 2.61 s | 32.98 s | 43.00 s | 2.28 GiB |

![Pack layout comparison](../charts/pack_layout_comparison.svg)

Two takeaways from this table:
- Each 50-byte delta contains a 40-char ASCII parent SHA-1 (20 bytes of
  entropy). Since zlib resets per object, dynamic Huffman at `libdeflate`
  levels 6 to 12 bottoms out at 62.07 B/c in `.pack` vs 65.24 B/c for stored
  blocks. Saving 3.17 B/c costs 17x slower generation and 26% slower cold
  `rev-list`.
- Chained depth-50 deltas (`delta-chain`) walk fast in reverse pack order
  (`rev-list`), but blow up `fsck` to 58.0 s because `fsck` visits objects
  in OID order and keeps chasing deep delta chains. Depth-1 star-deltas
  avoid that.

## Synthesis baselines and upper limits

Raw files: [synthesis_baselines.csv](../data/synthesis_baselines.csv),
[engine_limits.csv](../data/engine_limits.csv).

| Method | Commits | Wall time | Rate | Peak RSS | Disk (B/c) |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `git commit --allow-empty` loop | 500 | 2.84 s | 176 /s | - | 499.3 |
| `git fast-import` | 500,000 | 7.01 s | 71.3k /s | 52.6 MiB | 153.5 |
| `redline` (`plain`, L1) | 5,000,000 | 11.97 s | 417.7k /s | 244.1 MiB | 153.6 |
| `redline` (`delta-star`, L6) | 5,000,000 | 13.70 s | 364.9k /s | 254.7 MiB | 90.1 |
| `redline` (`delta-stored`, SHA-NI) | 5,000,000 | 0.85 s | 5.90M /s | 217.2 MiB | 93.2 |

![Synthesis throughput](../charts/synthesis_throughput.svg)

Upper-limit runs on the same laptop (~17 GiB free on `/home`):

| Probe | Commits | Packs | Time | Rate | Pure SHA-NI chain | Peak RSS | Disk | Git spot checks |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| Disk-spilled `.idx` | 100,000,000 | 1 | 128.26 s | 780k /s | 7.23 s (13.8M/s) | 603.9 MiB | 9.18 GiB (98.6 B/c) | `count-objects` 0.30 s; `log -n 100` 3.49 s |
| Multi-pack (<2 GiB each) | 150,000,000 | 5 | 94.40 s | 1.59M /s | 8.81 s (17.0M/s) | 1.33 GiB | 13.03 GiB (93.2 B/c) | `count-objects` 0.33 s; `log -n 100` 12 ms; `rev-list -n 100k` 116 ms |

See [METHODOLOGY.md](METHODOLOGY.md) for machine details and caveats.
