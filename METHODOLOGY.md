# Methodology & Environment

## Test Machine

| Component | Specification |
| :--- | :--- |
| CPU | 13th Gen Intel Core i7-1355U — 2 P-cores (4 threads, 5.0 GHz boost) + 8 E-cores (8 threads, 3.7 GHz), 12 logical CPUs |
| ISA Extensions Used | `sha_ni` (hardware SHA-1), `ssse3`/`sse4_1` (register-only SIMD hex), `pclmulqdq` (CRC32) |
| Memory | 15.3 GiB physical RAM + 15.3 GiB `zram0` compressed RAM swap (`3.57:1` observed ratio via `/sys/block/zram0/mm_stat`) |
| Storage | Samsung MZVL4512HBLU-00BH1 NVMe SSD, `ext4` filesystem |
| OS / Kernel | Linux `7.3.9-1-cachyos` (`x86_64`) |
| Git | `git version 2.98.0` (standard `repositoryformatversion = 0`, bare repositories) |
| Compiler | `rustc 1.101.0` (`--release`, `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`) |

## Synthetic Repository Format

Every repository generated during benchmarking is a standard bare Git repository containing:
- `HEAD` (`ref: refs/heads/main\n`)
- `config` (`repositoryformatversion = 0`, `bare = true`)
- `refs/heads/main` pointing to the tip commit OID
- One or more `.pack` (version 2) + `.idx` (version 2) pairs under `objects/pack/`

### Commit Structure & SHA-1 Midstate Alignment

Each non-root single-parent commit has a fixed 168-byte body referencing Git's universal empty tree (`4b825dc642cb6eb9a060e54bf8d69288fbee4904`) and a 10-digit monotonically advancing Unix timestamp (incremented once per 256-commit block in linear mode, or per commit in DAG mode to avoid content-addressed cross-branch OID collisions):

```text
tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904
parent <40-hex parent SHA-1>
author red <r@l> <10-digit ts> +0000
committer red <r@l> <10-digit ts> +0000

r
```

With Git's loose/canonical object header (`commit 168\0`, 11 bytes), the constant prefix `commit 168\0tree <40>\nparent ` is **exact length 64 bytes** (one complete SHA-1 block), and the total hashed input is 179 bytes (`<= 183` bytes, fitting in 3 SHA-1 blocks). Precomputing Block 0 once reduces the sequential linear SHA-1 chain to **2 block compressions per commit** — the theoretical minimum for any valid non-root Git commit.

### Pack Encodings Tested

1. **`delta-stored` (default scaling sweep):** One full `OBJ_COMMIT` base every 256 commits; the remaining 255 commits in each block are depth-1 `OBJ_OFS_DELTA` entries pointing directly to that block's base via a 2-byte negative relative offset. Each 50-byte delta payload is wrapped in a spec-compliant RFC 1950 zlib stream containing a single RFC 1951 uncompressed stored block (`BTYPE = 00`, Adler-32 trailer).
2. **`delta-star` (`libdeflate` level 6):** Identical depth-1 star-delta structure compressed with `libdeflate` dynamic Huffman.
3. **`delta-chain` (depth-50):** Traditional chained `OBJ_OFS_DELTA` resetting to a full base every 50 commits (matching Git's default `pack.depth = 50`).
4. **`plain`:** Undeltified `OBJ_COMMIT` entries compressed with `libdeflate` level 1.
5. **`delta-stored + MIDX`:** Five packs of 1M commits each (`< 2 GiB`) indexed with `git multi-pack-index write`.
6. **`plain` + 4-branch DAG:** Four parallel lanes advancing with per-commit monotonic timestamps and 2-parent merge commits every 64 steps, drained into `main` so all `N` commits remain reachable from `HEAD`.

## Measurement Protocol

- **Process isolation & exact RSS:** Every timed operation (including synthesis baselines and `redline gen`) runs in its own child subprocess reaped directly via Linux `wait4(2)`. Reported peak RSS is `max(rusage.ru_maxrss * 1024, polled VmRSS)`, avoiding the Linux `fork()` parent-RSS inheritance artifact by keeping the harness parent process under `~6 MiB` RSS.
- **Timing precision:** The `wait4(WNOHANG)` polling loop uses adaptive intervals (`1 ms` for the first `100 ms`, `10 ms` up to `2 s`, `100 ms` thereafter), giving `±1 ms` accuracy on fast commands (`git log -n 100`) and negligible overhead on multi-minute runs.
- **System memory & safety guardrails:** Every 150 ms during long commands, the harness samples `/proc/meminfo` (`MemAvailable`, `SwapTotal`, `SwapFree`) and records `rusage.ru_majflt` (major page faults). Commands enforce a per-command wall-clock timeout (`600 s` at 50M, `420 s` at 100M) and an OOM safety guard (`MemAvailable + SwapFree < 1.28 GiB`) so breaking points are recorded cleanly without freezing the host.
- **Ephemeral cleanup:** Every tier's synthetic repository is deleted immediately after measurement before starting the next tier.
- **Correctness verification:** Every `rev-list --count HEAD` run asserts exact equality against the target commit count `N`. All pack modes, multi-pack + `MIDX`, external disk-spilled `.idx`, edge-case counts (`1, 2, 50, 255, 256, 257, 513`), and DAG topologies pass `git fsck --full --strict` and `git commit-graph verify` in automated integration tests.

## Caveats & Threats to Validity

1. **Empty trees vs. real monorepos:** All commits point to the empty tree (`4b825dc6...`), isolating commit-graph, pack-index, and commit-object scaling cleanly without blob/tree fanout variance. Real monorepos with millions of distinct trees and blobs will hit disk, delta-window, and `fsck` memory ceilings at significantly *lower* commit counts.
2. **Compressed RAM swap (`zram0`):** Because this host uses `zram0` (`3.57:1` compression on sparse Git heap slabs) rather than spinning/NVMe disk swap, Git survived memory pressure up to `~20–25 GiB` of virtual working set at 100M commits before saturating swap. On a 16 GiB host with *no* swap or disk-backed swap, `git fsck` and `git rev-list` will either OOM-kill earlier or degrade far more severely once RSS crosses ~12–14 GiB.
3. **Warm OS page cache during sequential tier tests:** Within a single tier, `git` commands run sequentially against the just-generated repository; cold vs. warm labels distinguish **without `commit-graph`** (`-c core.commitGraph=false`) versus **with `commit-graph`** (`-c core.commitGraph=true`), not dropped kernel page caches (`drop_caches` requires root). At 50M and 100M commits, the combined working set naturally exceeded RAM and forced real NVMe page-cache eviction (`665k–10.86M` major faults).
4. **Ultrabook thermal envelope:** The i7-1355U is a 15 W TDP mobile processor. Cool-burst synthesis at 10M commits reached `8.82M commits/s`, while sustained multi-tier runs thermally settled to `3.1M–5.9M commits/s` (and `1.6M–2.4M commits/s` when writing 6–13 GiB straight to NVMe).
