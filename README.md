# redline

**150,000,000 Git commits in 94 seconds. On a laptop.**

redline writes Git packfiles directly instead of calling `git commit`, then
runs real `git` against the result from 10k up to 150M commits to see what
breaks first.

```
$ redline gen --commits 150000000 --out big.git --commits-per-pack 30000000
generated 150.00M commits (delta-stored, linear, 5 packs) in 94.398s (1.59M/s)

$ git --git-dir big.git log -n 100 --format=%H | wc -l     # 12 ms
100
```

All runs were local and deleted after measurement. Only the tool, raw data,
and charts live in this repo.

## Speed

| method | commits/sec | disk / commit |
| :-- | --: | --: |
| `git commit --allow-empty` loop | 176 | 499 B |
| `git fast-import` | 71,300 | 154 B |
| **redline** | **5,900,000** | **93 B** |

Peak burst on a cool CPU reached 8.82M commits/s (10M commits in 1.13 s).

![throughput](charts/synthesis_throughput.svg)

## Where Git breaks

Measured on an i7-1355U, 15.3 GiB RAM (+ zram swap), git 2.98.0.

| commits | `rev-list --count` | `commit-graph write` | `fsck --full` | peak git RAM |
| --: | --: | --: | --: | --: |
| 1M | 0.95 s | 3.2 s | 4.5 s | 0.5 GiB |
| 10M | 24 s | 48 s | 79 s | 4.0 GiB |
| 25M | 54 s | 161 s | 228 s | 10.1 GiB |
| 50M | 127 s | 293 s | **timed out (10 min)** | 11.2 GiB |
| 100M | 307 s | **timed out (7 min)** | 405 s | 11.3 GiB |

Things that stood out:

- `git fsck --full` dies first, and the commit-graph is the reason. When a
  commit-graph is on disk, fsck verifies it too by cross-checking commits in
  OID order, which made it 3.6x slower and 77% heavier on RAM in a 10M A/B
  test (17.2 s / 2.25 GiB without vs 62.1 s / 3.99 GiB with). That is why
  fsck timed out at 50M (commit-graph present) yet finished at 100M
  (commit-graph write had already timed out).
- The commit-graph stops helping around 50M commits. Git's 7.9 GiB commit
  heap evicted the 2.79 GiB mmap'd commit-graph from page cache, causing
  664,775 major page faults and dropping the `rev-list` speedup from 3.95x
  at 10M down to 1.34x at 50M.
- Every git command scales at a fairly fixed bytes-per-commit in RAM:
  `index-pack` ~88 B, `rev-list` ~180 B, `fsck` (no graph) ~242 B,
  `commit-graph write` ~300 B, `fsck` (with graph) ~430 B, `repack` ~569 B.
  `git rev-parse HEAD~50000000` also holds onto raw commit buffers, pushing
  swap higher than `rev-list --count` over all 100M commits.
- Tip queries stay flat. `git log -n 100` returned in 12 ms on 150M commits.

![latency](charts/latency_scaling.svg)
![memory](charts/memory_cliff.svg)

Full tables, pack-layout matrix, and hardware notes are in
[docs/RESULTS.md](docs/RESULTS.md) and [docs/METHODOLOGY.md](docs/METHODOLOGY.md).
Raw CSV/JSON outputs are in [data/](data/).

## How it works

A bare Git repo is just `HEAD`, `config`, a ref, a `.pack` file, and its
sorted `.idx` file. In a linear empty-tree history, only the 40-char parent
SHA-1 changes from one commit to the next.

Every 168-byte commit starts with the exact same 64 bytes (`commit 168\0` +
`tree <empty>\n` + `parent `), so redline computes that first SHA-1 block
once and only runs two block compressions per commit using x86 SHA-NI
instructions (15-17M hashes/sec on one P-core). Worker threads pack 255 out
of every 256 commits as depth-1 `OBJ_OFS_DELTA` entries pointing back to
their block base, wrapped in uncompressed zlib stored blocks (~93 B/commit
including `.idx`). A writer thread streams the pack and its SHA-1 to disk
while a 256-bucket radix sort builds the `.idx` file. Every generated repo
is standard `gitformat-pack(5)` and passes `git fsck --full --strict`.

## Build and run

Tested on Linux x86-64 with Rust 1.101+. Non-SHA-NI CPUs fall back to
portable SHA-1 automatically.

```sh
cargo build --release

# generate 10M commits and verify with real git fsck
./target/release/redline gen --commits 10000000 --out /tmp/10m.git --verify

# 150M commits across 5 packs (<2 GiB each, keeps .idx at 32-bit offsets)
./target/release/redline gen --commits 150000000 --out /tmp/150m.git \
    --commits-per-pack 30000000

# run a benchmark sweep
./target/release/redline bench --scratch /tmp/scratch --data-out out/data \
    --charts-out out/charts --tiers 10000,100000,1000000,10000000 --baselines
```

Useful `gen` flags:

| flag | effect |
| :-- | :-- |
| `--mode` | `delta-stored` (default), `delta-star`, `delta-chain`, `plain` |
| `--commits-per-pack N` | split into multiple packs of at most N commits |
| `--spill-idx true` | build `.idx` on disk (100M commits in ~600 MiB RAM) |
| `--topology dag` | 4-branch merge graph instead of a linear chain |

Run `cargo test` for unit tests and real `git fsck` / `commit-graph` / `midx`
integration tests.

## Don't push synthetic repos to GitHub

A 100M-commit repo is ~9 GiB of pack data. GitHub rejects packs over 2 GiB
and flags synthetic commit floods. Generate locally, run your tests, delete
the scratch directory.

## License

MIT
