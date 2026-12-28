# Methodology

## Hardware and software

| Item | Value |
| :--- | :--- |
| CPU | Intel Core i7-1355U (2 P-cores / 4T up to 5.0 GHz, 8 E-cores up to 3.7 GHz) |
| CPU features | `sha_ni`, `ssse3`, `sse4_1`, `pclmulqdq`, `avx2` |
| Memory | 15.3 GiB RAM + 15.3 GiB `zram0` swap (3.57:1 observed ratio in `/sys/block/zram0/mm_stat`) |
| Disk | Samsung MZVL4512HBLU-00BH1 NVMe, ext4 |
| OS | Linux 7.3.9-1-cachyos (`x86_64`) |
| Git | `git version 2.98.0` |
| Rust | `rustc 1.101.0` (`--release`, `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`) |

## Synthetic repo layout

Each test repo is a standard bare repository (`repositoryformatversion = 0`,
`bare = true`, `HEAD -> refs/heads/main`) with `.pack` v2 and `.idx` v2 files
under `objects/pack/`.

Every non-root single-parent commit is 168 bytes and points to Git's empty
tree (`4b825dc642cb6eb9a060e54bf8d69288fbee4904`):

```text
tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904
parent <40-hex parent SHA-1>
author red <r@l> <10-digit ts> +0000
committer red <r@l> <10-digit ts> +0000

r
```

With the 11-byte Git header `commit 168\0`, the constant prefix up through
`parent ` is 64 bytes, which is one exact SHA-1 block. The total hashed
input is 179 bytes (`<= 183`), so hashing fits in 3 SHA-1 blocks total.
Precomputing Block 0 leaves 2 block compressions per commit.

Timestamps advance by 1 second per 256-commit block in linear mode so all
256 commits in a block share the same suffix and differ only in the 40-byte
parent hash. In DAG mode, timestamps advance per commit so parallel branches
never produce duplicate OIDs.

Pack modes tested:
- `delta-stored`: 1 full `OBJ_COMMIT` base per 256 commits + 255 depth-1
  `OBJ_OFS_DELTA` entries pointing to that base (2-byte negative offset),
  wrapped in RFC 1950 zlib stored blocks (`BTYPE = 00`).
- `delta-star`: same depth-1 layout compressed with `libdeflate` level 6.
- `delta-chain`: chained `OBJ_OFS_DELTA` resetting to a base every 50
  commits (matching Git's default `pack.depth = 50`).
- `plain`: undeltified `OBJ_COMMIT` objects (`libdeflate` level 1).
- `delta-stored + MIDX`: 5 packs of 1M commits indexed with
  `git multi-pack-index write`.
- `plain` + DAG: 4 branches merged back into `main` every 64 steps, drained
  at the end so every commit is reachable from `HEAD`.

## Measurement

- Every timed command (including `redline gen`) runs in a child process
  reaped via `wait4(2)`. Peak RSS is `max(ru_maxrss * 1024, polled VmRSS)`.
  Keeping the harness parent under ~6 MiB avoids Linux's `fork()` parent
  RSS floor on small tiers.
- The `wait4(WNOHANG)` loop polls at 1 ms for the first 100 ms, 10 ms up to
  2 s, and 100 ms after that.
- `/proc/meminfo` is sampled every 150 ms. Commands abort cleanly on timeout
  (600 s at 50M, 420 s at 100M) or if `MemAvailable + SwapFree` drops below
  1.28 GiB.
- Every `rev-list --count HEAD` checks exact equality with `N`. All modes,
  multi-pack + MIDX, spilled `.idx`, edge counts (1, 2, 50, 255, 256, 257,
  513), and DAGs are verified with `git fsck --full --strict` and
  `git commit-graph verify` in `tests/git_compat.rs`.
- Each tier's scratch directory is deleted before the next tier starts.

## Caveats

- Empty trees only. Real monorepos with large trees and blobs hit disk and
  memory limits at much lower commit counts.
- `zram0` compresses sparse Git commit slabs at roughly 3.57:1, which let a
  15.3 GiB laptop finish 100M `rev-list` and `fsck` (no graph). A 16 GiB
  machine without swap or with disk swap would OOM or thrash earlier.
- Cold vs warm in the tables refers to `core.commitGraph=false` vs
  `core.commitGraph=true`, not dropped OS page caches. At 50M and 100M the
  working set exceeded RAM anyway and forced real page-cache eviction.
- The i7-1355U is a 15 W laptop CPU. Short cool bursts hit 8.8M commits/s;
  longer runs settle thermally to 3-6M commits/s (and 1.6-2.4M/s when
  writing 6-13 GiB to NVMe).
