use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use clap::ValueEnum;
use libdeflater::{CompressionLvl, Compressor};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::hasher::{
    BASE_TIMESTAMP, COMMIT_BODY_LEN, COMMIT_PREFIX_LEN, COMMIT_SUFFIX_LEN, CommitChainHasher,
    EMPTY_TREE_OID, build_commit_body, build_merge_commit_body, build_root_commit_body,
    hash_commit_body, oid_to_hex, oid_to_hex_string,
};
use crate::idx::{BufHashingWriter, IdxCollector, IdxEntry};
use crate::progress::{GenPhase, LiveTelemetry};

pub const STAR_BLOCK_SIZE: usize = 256;
pub const CHAIN_DEPTH_LIMIT: usize = 50;
const CHUNK_BLOCKS: usize = 512; // 512 * 256 = 131,072 commits per pipeline chunk

const OBJ_COMMIT: u8 = 1;
const OBJ_TREE: u8 = 2;
const OBJ_OFS_DELTA: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum PackMode {
    /// Depth-1 star-delta (1 base per 256 commits) compressed with libdeflate (smallest + fastest Git reads)
    DeltaStar,
    /// Depth-1 star-delta wrapped in RFC 1950 zlib stored blocks (no compression, fastest)
    DeltaStored,
    /// Traditional depth-50 chained OFS_DELTA (mimics `git repack` default pack.depth=50)
    DeltaChain,
    /// Undeltified full OBJ_COMMIT entries compressed with libdeflate (baseline)
    Plain,
}

impl PackMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeltaStar => "delta-star",
            Self::DeltaStored => "delta-stored",
            Self::DeltaChain => "delta-chain",
            Self::Plain => "plain",
        }
    }

        pub fn est_bytes_per_commit(self) -> u64 {
        match self {
            Self::DeltaStar => 78,
            Self::DeltaStored => 98,
            Self::DeltaChain => 78,
            Self::Plain => 165,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Topology {
    Linear,
    Dag { branches: usize, merge_every: usize },
}

#[derive(Clone, Debug)]
pub struct PackConfig {
    pub commits: u64,
    pub mode: PackMode,
    pub topology: Topology,
    pub compression_level: i32,
    pub commits_per_pack: Option<u64>,
    pub spill_idx: Option<bool>,
    pub quiet: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackBuildStats {
    pub commits: u64,
    pub pack_files: usize,
    pub mode: String,
    pub topology: String,
    pub compression_level: i32,
    pub tip_oid: String,
    pub hash_backend: String,
    pub idx_spill: bool,
    pub total_secs: f64,
    pub hash_secs: f64,
    pub pack_secs: f64,
    pub idx_secs: f64,
    pub idx_sort_secs: f64,
    pub idx_write_secs: f64,
    pub commits_per_sec: f64,
    pub hash_commits_per_sec: f64,
    pub pack_bytes: u64,
    pub idx_bytes: u64,
    pub total_repo_bytes: u64,
    pub bytes_per_commit_pack: f64,
    pub bytes_per_commit_total: f64,
}

/// Pin the serial hash thread to cpu 0 (P-core on hybrid Intel parts).
#[cfg(target_os = "linux")]
fn pin_thread_to_pcore0() {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(0, &mut set);
        let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

#[cfg(not(target_os = "linux"))]
fn pin_thread_to_pcore0() {}

#[inline(always)]
pub fn encode_pack_obj_header(obj_type: u8, size: u64, out: &mut Vec<u8>) {
    let mut b = ((obj_type & 0x07) << 4) | ((size & 0x0f) as u8);
    let mut rem = size >> 4;
    while rem > 0 {
        out.push(b | 0x80);
        b = (rem & 0x7f) as u8;
        rem >>= 7;
    }
    out.push(b);
}

/// OFS_DELTA negative relative offset encoding (gitformat-pack(5)).
#[inline(always)]
pub fn encode_ofs_delta(mut ofs: u64, out: &mut Vec<u8>) {
    debug_assert!(ofs > 0);
    let mut buf = [0u8; 10];
    let mut pos = 9usize;
    buf[pos] = (ofs & 0x7f) as u8;
    ofs >>= 7;
    while ofs > 0 {
        ofs -= 1;
        pos -= 1;
        buf[pos] = 0x80 | ((ofs & 0x7f) as u8);
        ofs >>= 7;
    }
    out.extend_from_slice(&buf[pos..]);
}

/// 50-byte delta replacing only the 40-hex parent inside a 168-byte commit.
#[inline(always)]
pub fn build_parent_delta(parent_oid: &[u8; 20]) -> [u8; 50] {
    let mut delta = [0u8; 50];
    // src_size = 168 (LEB128: [0xA8, 0x01])
    delta[0] = (COMMIT_BODY_LEN as u8 & 0x7f) | 0x80;
    delta[1] = (COMMIT_BODY_LEN >> 7) as u8;
    // dst_size = 168
    delta[2] = delta[0];
    delta[3] = delta[1];
    // COPY(offset=0, size=53): flag 0x90 (bit7=copy, bit4=size1)
    delta[4] = 0x90;
    delta[5] = COMMIT_PREFIX_LEN as u8;
    // INSERT(len=40, parent_hex)
    delta[6] = 40;
    oid_to_hex(parent_oid, (&mut delta[7..47]).try_into().unwrap());
    // COPY(offset=93, size=75): flag 0x91 (bit7=copy, bit0=offset1, bit4=size1)
    delta[47] = 0x91;
    delta[48] = (COMMIT_PREFIX_LEN + 40) as u8;
    delta[49] = COMMIT_SUFFIX_LEN as u8;
    delta
}

/// RFC 1950 zlib stored block (uncompressed). Caller must pass len <= 5552.
#[inline(always)]
pub fn zlib_store_small(raw: &[u8], out: &mut Vec<u8>) {
    debug_assert!(raw.len() <= 5552);
    let len = raw.len() as u16;
    let nlen = !len;
    out.push(0x78);
    out.push(0x01);
    out.push(0x01);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&nlen.to_le_bytes());
    out.extend_from_slice(raw);
    // single mod at the end is safe for len <= 5552
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in raw {
        s1 += b as u32;
        s2 += s1;
    }
    s1 %= 65521;
    s2 %= 65521;
    let adler = (s2 << 16) | s1;
    out.extend_from_slice(&adler.to_be_bytes());
}

#[inline]
fn zlib_compress_into(
    comp: &mut Compressor,
    raw: &[u8],
    scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    let bound = comp.zlib_compress_bound(raw.len());
    if scratch.len() < bound {
        scratch.resize(bound, 0);
    }
    let n = comp
        .zlib_compress(raw, scratch)
        .expect("libdeflate zlib compress");
    out.extend_from_slice(&scratch[..n]);
}

struct LinearHashChunk {
    blocks: Vec<LinearBlock>,
}

struct LinearBlock {
    ts: u64,
    first_parent: [u8; 20],
    oids: Vec<[u8; 20]>,
}

struct PackedChunk {
    blocks: Vec<(Vec<u8>, Vec<IdxEntry>)>,
}

struct IdxChunk {
    base_ofs: u64,
    block_lens: Vec<u64>,
    entries_per_block: Vec<Vec<IdxEntry>>,
}

fn pack_linear_block(
    block: &LinearBlock,
    mode: PackMode,
    comp: &mut Compressor,
    zbuf: &mut Vec<u8>,
) -> (Vec<u8>, Vec<IdxEntry>) {
    let n = block.oids.len();
    let est_cap = n * match mode {
        PackMode::Plain => 136,
        PackMode::DeltaStored => 68,
        PackMode::DeltaStar | PackMode::DeltaChain => 52,
    } + 256;
    let mut out = Vec::with_capacity(est_cap);
    let mut entries = Vec::with_capacity(n);

    let mut base_ofs: usize = 0;
    let mut prev_ofs: usize = 0;

    for i in 0..n {
        let parent_oid = if i == 0 {
            block.first_parent
        } else {
            block.oids[i - 1]
        };
        let cur_oid = block.oids[i];
        let obj_start = out.len();

        let emit_full = match mode {
            PackMode::Plain => true,
            PackMode::DeltaStar | PackMode::DeltaStored => i == 0,
            PackMode::DeltaChain => i % CHAIN_DEPTH_LIMIT == 0,
        };

        if emit_full {
            let body = build_commit_body(&parent_oid, block.ts);
            encode_pack_obj_header(OBJ_COMMIT, body.len() as u64, &mut out);
            zlib_compress_into(comp, &body, zbuf, &mut out);
            base_ofs = obj_start;
        } else {
            let delta = build_parent_delta(&parent_oid);
            let ref_ofs = match mode {
                PackMode::DeltaChain => prev_ofs,
                PackMode::DeltaStar | PackMode::DeltaStored => base_ofs,
                PackMode::Plain => unreachable!(),
            };
            let neg_ofs = (obj_start - ref_ofs) as u64;
            encode_pack_obj_header(OBJ_OFS_DELTA, delta.len() as u64, &mut out);
            encode_ofs_delta(neg_ofs, &mut out);
            if mode == PackMode::DeltaStored {
                zlib_store_small(&delta, &mut out);
            } else {
                zlib_compress_into(comp, &delta, zbuf, &mut out);
            }
        }

        let crc32 = crc32fast::hash(&out[obj_start..]);
        entries.push(IdxEntry {
            oid: cur_oid,
            offset: obj_start as u64,
            crc32,
        });
        prev_ofs = obj_start;
    }

    (out, entries)
}

pub fn generate_packs(
    pack_dir: &Path,
    cfg: &PackConfig,
    telemetry: &Arc<LiveTelemetry>,
) -> io::Result<([u8; 20], PackBuildStats)> {
    assert!(cfg.commits >= 1, "commit count must be >= 1");

    let t_total = Instant::now();
    let hasher = CommitChainHasher::new();
    let hash_backend = hasher.backend_name().to_string();

    let use_spill = cfg.spill_idx.unwrap_or_else(|| {
        // spill .idx to disk if 32 B/obj exceeds 35% of MemAvailable
        let mem = crate::progress::read_meminfo();
        let per_pack_objs = cfg.commits_per_pack.unwrap_or(cfg.commits) + 1;
        let est_idx_ram = per_pack_objs.saturating_mul(32);
        est_idx_ram > (mem.mem_available_bytes * 35 / 100)
    });

    match cfg.topology {
        Topology::Linear => generate_linear_packs(pack_dir, cfg, telemetry, hash_backend, use_spill, t_total),
        Topology::Dag { branches, merge_every } => {
            generate_dag_pack(pack_dir, cfg, telemetry, &hasher, hash_backend, use_spill, branches, merge_every, t_total)
        }
    }
}

fn generate_linear_packs(
    pack_dir: &Path,
    cfg: &PackConfig,
    telemetry: &Arc<LiveTelemetry>,
    hash_backend: String,
    use_spill: bool,
    t_total: Instant,
) -> io::Result<([u8; 20], PackBuildStats)> {
    let commits_per_pack = cfg.commits_per_pack.unwrap_or(cfg.commits).max(1);
    let comp_lvl = CompressionLvl::new(cfg.compression_level)
        .unwrap_or_else(|_| CompressionLvl::fastest());

    let mut total_pack_bytes = 0u64;
    let mut total_idx_bytes = 0u64;
    let mut total_hash_secs = 0.0f64;
    let mut total_pack_secs = 0.0f64;
    let mut total_idx_secs = 0.0f64;
    let mut total_idx_sort_secs = 0.0f64;
    let mut total_idx_write_secs = 0.0f64;
    let mut pack_files = 0usize;

    let mut remaining_commits = cfg.commits;
    let mut global_block_idx = 0u64;
    let mut prev_tip_oid = [0u8; 20];

    while remaining_commits > 0 {
        let is_first_pack = pack_files == 0;
        let pack_commits = remaining_commits.min(commits_per_pack);
        let num_objects = pack_commits + u64::from(is_first_pack);
        assert!(
            num_objects <= u32::MAX as u64,
            "single packfile cannot exceed 2^32 - 1 objects; use --commits-per-pack"
        );

        let tmp_pack = pack_dir.join(format!(".redline-tmp-{pack_files}.pack"));
        let tmp_idx = pack_dir.join(format!(".redline-tmp-{pack_files}.idx"));
        let tmp_spill = pack_dir.join(format!(".redline-spill-{pack_files}"));

        telemetry.set_phase(GenPhase::Pack);
        let t_pack = Instant::now();

        let file = File::create(&tmp_pack)?;
        let mut pw = BufHashingWriter::new(file, 4 * 1024 * 1024);
        let mut idx_collector = IdxCollector::new(num_objects, use_spill, &tmp_spill)?;

        pw.write_all(b"PACK")?;
        pw.write_all(&2u32.to_be_bytes())?;
        pw.write_all(&(num_objects as u32).to_be_bytes())?;
        let mut cur_pack_ofs: u64 = 12;

        let mut comp = Compressor::new(comp_lvl);
        let mut zbuf = Vec::with_capacity(512);

        let non_root_commits = if is_first_pack {
            let mut obj = Vec::with_capacity(32);
            encode_pack_obj_header(OBJ_TREE, 0, &mut obj);
            zlib_compress_into(&mut comp, &[], &mut zbuf, &mut obj);
            let tree_crc = crc32fast::hash(&obj);
            pw.write_all(&obj)?;
            idx_collector.push(IdxEntry {
                oid: EMPTY_TREE_OID,
                offset: cur_pack_ofs,
                crc32: tree_crc,
            })?;
            cur_pack_ofs += obj.len() as u64;

            let root_body = build_root_commit_body(BASE_TIMESTAMP);
            let root_oid = hash_commit_body(&root_body);
            obj.clear();
            encode_pack_obj_header(OBJ_COMMIT, root_body.len() as u64, &mut obj);
            zlib_compress_into(&mut comp, &root_body, &mut zbuf, &mut obj);
            let root_crc = crc32fast::hash(&obj);
            pw.write_all(&obj)?;
            idx_collector.push(IdxEntry {
                oid: root_oid,
                offset: cur_pack_ofs,
                crc32: root_crc,
            })?;
            cur_pack_ofs += obj.len() as u64;
            telemetry.commits_hashed.fetch_add(1, Ordering::Relaxed);
            telemetry.commits_packed.fetch_add(1, Ordering::Relaxed);
            telemetry.pack_bytes.store(total_pack_bytes + cur_pack_ofs, Ordering::Relaxed);

            prev_tip_oid = root_oid;
            pack_commits - 1
        } else {
            pack_commits
        };

        if non_root_commits > 0 {
            let (hash_tx, hash_rx) = mpsc::sync_channel::<LinearHashChunk>(4);
            let (pack_tx, pack_rx) = mpsc::sync_channel::<PackedChunk>(4);
            let (idx_tx, idx_rx) = mpsc::sync_channel::<IdxChunk>(4);

            let start_parent = prev_tip_oid;
            let start_block_idx = global_block_idx;
            let tel_hash = Arc::clone(telemetry);

            let hash_handle = thread::spawn(move || -> ([u8; 20], u64, f64) {
                pin_thread_to_pcore0();
                let local_hasher = CommitChainHasher::new();
                let mut left = non_root_commits;
                let mut prev = start_parent;
                let mut blk_idx = start_block_idx;
                let mut pure_hash_secs = 0.0f64;

                while left > 0 {
                    let t0 = Instant::now();
                    let mut blocks = Vec::with_capacity(CHUNK_BLOCKS);
                    for _ in 0..CHUNK_BLOCKS {
                        if left == 0 {
                            break;
                        }
                        let take = (left as usize).min(STAR_BLOCK_SIZE);
                        let ts = BASE_TIMESTAMP + 1 + blk_idx;
                        let first_parent = prev;
                        let mut oids = vec![[0u8; 20]; take];
                        prev = local_hasher.hash_chain_same_ts(prev, ts, &mut oids);
                        blocks.push(LinearBlock {
                            ts,
                            first_parent,
                            oids,
                        });
                        blk_idx += 1;
                        left -= take as u64;
                        tel_hash.commits_hashed.fetch_add(take as u64, Ordering::Relaxed);
                    }
                    pure_hash_secs += t0.elapsed().as_secs_f64();
                    if hash_tx.send(LinearHashChunk { blocks }).is_err() {
                        break;
                    }
                }
                (prev, blk_idx, pure_hash_secs)
            });

            let idx_handle = thread::spawn(move || -> io::Result<IdxCollector> {
                let mut idx_collector = idx_collector;
                while let Ok(chunk) = idx_rx.recv() {
                    let mut ofs = chunk.base_ofs;
                    for (blk_len, mut blk_entries) in
                        chunk.block_lens.into_iter().zip(chunk.entries_per_block)
                    {
                        for e in &mut blk_entries {
                            e.offset += ofs;
                        }
                        idx_collector.push_batch(&blk_entries)?;
                        ofs += blk_len;
                    }
                }
                Ok(idx_collector)
            });

            let tel_write = Arc::clone(telemetry);
            let pack_base_bytes = total_pack_bytes;
            let writer_handle = thread::spawn(move || -> io::Result<(BufHashingWriter<File>, u64)> {
                let mut pw = pw;
                let mut ofs = cur_pack_ofs;

                while let Ok(chunk) = pack_rx.recv() {
                    let base_ofs = ofs;
                    let mut block_lens = Vec::with_capacity(chunk.blocks.len());
                    let mut entries_per_block = Vec::with_capacity(chunk.blocks.len());
                    let mut chunk_commits = 0u64;

                    for (blk_bytes, blk_entries) in chunk.blocks {
                        pw.write_all(&blk_bytes)?;
                        let len = blk_bytes.len() as u64;
                        ofs += len;
                        chunk_commits += blk_entries.len() as u64;
                        block_lens.push(len);
                        entries_per_block.push(blk_entries);
                    }

                    tel_write
                        .commits_packed
                        .fetch_add(chunk_commits, Ordering::Relaxed);
                    tel_write
                        .pack_bytes
                        .store(pack_base_bytes + ofs, Ordering::Relaxed);

                    if idx_tx
                        .send(IdxChunk {
                            base_ofs,
                            block_lens,
                            entries_per_block,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                drop(idx_tx);
                Ok((pw, ofs))
            });

            let mode = cfg.mode;
            while let Ok(hash_chunk) = hash_rx.recv() {
                let packed_blocks: Vec<(Vec<u8>, Vec<IdxEntry>)> = hash_chunk
                    .blocks
                    .par_iter()
                    .map_init(
                        || (Compressor::new(comp_lvl), Vec::with_capacity(512)),
                        |(comp, zbuf), block| pack_linear_block(block, mode, comp, zbuf),
                    )
                    .collect();

                if pack_tx.send(PackedChunk { blocks: packed_blocks }).is_err() {
                    break;
                }
            }
            drop(pack_tx);

            let (new_tip, new_blk_idx, pure_hash_secs) =
                hash_handle.join().expect("hash thread panicked");
            prev_tip_oid = new_tip;
            global_block_idx = new_blk_idx;
            total_hash_secs += pure_hash_secs;

            let (pw_done, _ofs_done) =
                writer_handle.join().expect("writer thread panicked")?;
            pw = pw_done;
            idx_collector = idx_handle.join().expect("idx thread panicked")?;
        }

        let (mut inner_pw, pack_sha1, bytes_before_trailer) = pw.finalize()?;
        inner_pw.write_all(&pack_sha1)?;
        inner_pw.flush()?;
        drop(inner_pw);
        let this_pack_bytes = bytes_before_trailer + 20;
        total_pack_bytes += this_pack_bytes;
        total_pack_secs += t_pack.elapsed().as_secs_f64();

        telemetry.set_phase(GenPhase::Index);
        let t_idx = Instant::now();
        let (this_idx_bytes, _idx_sha1, sort_secs, write_secs) =
            idx_collector.finish_idx(&tmp_idx, pack_sha1)?;
        total_idx_bytes += this_idx_bytes;
        total_idx_secs += t_idx.elapsed().as_secs_f64();
        total_idx_sort_secs += sort_secs;
        total_idx_write_secs += write_secs;

        let pack_hex = oid_to_hex_string(&pack_sha1);
        let final_pack = pack_dir.join(format!("pack-{pack_hex}.pack"));
        let final_idx = pack_dir.join(format!("pack-{pack_hex}.idx"));
        fs::rename(&tmp_pack, &final_pack)?;
        fs::rename(&tmp_idx, &final_idx)?;

        pack_files += 1;
        remaining_commits -= pack_commits;
    }

    let total_secs = t_total.elapsed().as_secs_f64().max(1e-6);
    let total_repo_bytes = total_pack_bytes + total_idx_bytes;

    let stats = PackBuildStats {
        commits: cfg.commits,
        pack_files,
        mode: cfg.mode.as_str().to_string(),
        topology: "linear".to_string(),
        compression_level: cfg.compression_level,
        tip_oid: oid_to_hex_string(&prev_tip_oid),
        hash_backend,
        idx_spill: use_spill,
        total_secs,
        hash_secs: total_hash_secs,
        pack_secs: total_pack_secs,
        idx_secs: total_idx_secs,
        idx_sort_secs: total_idx_sort_secs,
        idx_write_secs: total_idx_write_secs,
        commits_per_sec: cfg.commits as f64 / total_secs,
        hash_commits_per_sec: if total_hash_secs > 1e-6 {
            cfg.commits as f64 / total_hash_secs
        } else {
            cfg.commits as f64 / total_secs
        },
        pack_bytes: total_pack_bytes,
        idx_bytes: total_idx_bytes,
        total_repo_bytes,
        bytes_per_commit_pack: total_pack_bytes as f64 / cfg.commits as f64,
        bytes_per_commit_total: total_repo_bytes as f64 / cfg.commits as f64,
    };

    Ok((prev_tip_oid, stats))
}

#[allow(clippy::too_many_arguments)]
fn generate_dag_pack(
    pack_dir: &Path,
    cfg: &PackConfig,
    telemetry: &Arc<LiveTelemetry>,
    hasher: &CommitChainHasher,
    hash_backend: String,
    use_spill: bool,
    branches: usize,
    merge_every: usize,
    t_total: Instant,
) -> io::Result<([u8; 20], PackBuildStats)> {
    let branches = branches.max(2);
    let merge_every = merge_every.max(4);
    let num_objects = cfg.commits + 1;
    assert!(num_objects <= u32::MAX as u64, "DAG pack exceeds u32 object limit");

    let comp_lvl = CompressionLvl::new(cfg.compression_level)
        .unwrap_or_else(|_| CompressionLvl::fastest());
    let mut comp = Compressor::new(comp_lvl);
    let mut zbuf = Vec::with_capacity(512);

    let tmp_pack = pack_dir.join(".redline-tmp-dag.pack");
    let tmp_idx = pack_dir.join(".redline-tmp-dag.idx");
    let tmp_spill = pack_dir.join(".redline-spill-dag");

    telemetry.set_phase(GenPhase::Pack);
    let t_pack = Instant::now();

    let file = File::create(&tmp_pack)?;
    let mut pw = BufHashingWriter::new(file, 4 * 1024 * 1024);
    let mut idx_collector = IdxCollector::new(num_objects, use_spill, &tmp_spill)?;

    pw.write_all(b"PACK")?;
    pw.write_all(&2u32.to_be_bytes())?;
    pw.write_all(&(num_objects as u32).to_be_bytes())?;
    let mut cur_ofs: u64 = 12;

    let mut obj = Vec::with_capacity(256);

    encode_pack_obj_header(OBJ_TREE, 0, &mut obj);
    zlib_compress_into(&mut comp, &[], &mut zbuf, &mut obj);
    let crc = crc32fast::hash(&obj);
    pw.write_all(&obj)?;
    idx_collector.push(IdxEntry {
        oid: EMPTY_TREE_OID,
        offset: cur_ofs,
        crc32: crc,
    })?;
    cur_ofs += obj.len() as u64;

    let root_body = build_root_commit_body(BASE_TIMESTAMP);
    let root_oid = hash_commit_body(&root_body);
    obj.clear();
    encode_pack_obj_header(OBJ_COMMIT, root_body.len() as u64, &mut obj);
    zlib_compress_into(&mut comp, &root_body, &mut zbuf, &mut obj);
    let crc = crc32fast::hash(&obj);
    pw.write_all(&obj)?;
    idx_collector.push(IdxEntry {
        oid: root_oid,
        offset: cur_ofs,
        crc32: crc,
    })?;
    cur_ofs += obj.len() as u64;
    telemetry.commits_hashed.fetch_add(1, Ordering::Relaxed);
    telemetry.commits_packed.fetch_add(1, Ordering::Relaxed);

    let mut tips = vec![root_oid; branches];
    let mut dirty = vec![false; branches];
    let mut emitted: u64 = 1;

    // keep enough tail commits to merge every side branch back into main
    let mut step: usize = 0;
    while emitted < cfg.commits {
        let dirty_others: usize = dirty[1..].iter().filter(|&&d| d).count();
        let remaining = (cfg.commits - emitted) as usize;

        if remaining <= dirty_others {
            let lane = dirty[1..]
                .iter()
                .position(|&d| d)
                .map(|p| p + 1)
                .unwrap_or(1);
            let ts = BASE_TIMESTAMP + emitted;
            let body = build_merge_commit_body(&tips[0], &tips[lane], ts);
            let oid = hash_commit_body(&body);
            obj.clear();
            encode_pack_obj_header(OBJ_COMMIT, body.len() as u64, &mut obj);
            zlib_compress_into(&mut comp, &body, &mut zbuf, &mut obj);
            let crc = crc32fast::hash(&obj);
            pw.write_all(&obj)?;
            idx_collector.push(IdxEntry {
                oid,
                offset: cur_ofs,
                crc32: crc,
            })?;
            cur_ofs += obj.len() as u64;
            tips[0] = oid;
            dirty[lane] = false;
        } else if step > 0 && step % merge_every == 0 && dirty_others > 0 {
            let lane = 1 + ((step / merge_every) % (branches - 1));
            let lane = if dirty[lane] {
                lane
            } else {
                dirty[1..].iter().position(|&d| d).map(|p| p + 1).unwrap()
            };
            let ts = BASE_TIMESTAMP + emitted;
            let body = build_merge_commit_body(&tips[0], &tips[lane], ts);
            let oid = hash_commit_body(&body);
            obj.clear();
            encode_pack_obj_header(OBJ_COMMIT, body.len() as u64, &mut obj);
            zlib_compress_into(&mut comp, &body, &mut zbuf, &mut obj);
            let crc = crc32fast::hash(&obj);
            pw.write_all(&obj)?;
            idx_collector.push(IdxEntry {
                oid,
                offset: cur_ofs,
                crc32: crc,
            })?;
            cur_ofs += obj.len() as u64;
            tips[0] = oid;
            tips[lane] = oid;
            dirty[lane] = false;
        } else {
            let lane = step % branches;
            // don't start a side branch we won't have room to merge back
            let lane = if lane != 0 && !dirty[lane] && remaining <= dirty_others + 1 {
                0
            } else {
                lane
            };

            let ts = BASE_TIMESTAMP + emitted;
            let parent_oid = tips[lane];
            let oid = hasher.hash_single(parent_oid, ts);

            obj.clear();
            // per-commit ts avoids duplicate OIDs across branches
            let body = build_commit_body(&parent_oid, ts);
            encode_pack_obj_header(OBJ_COMMIT, body.len() as u64, &mut obj);
            zlib_compress_into(&mut comp, &body, &mut zbuf, &mut obj);

            let crc = crc32fast::hash(&obj);
            pw.write_all(&obj)?;
            idx_collector.push(IdxEntry {
                oid,
                offset: cur_ofs,
                crc32: crc,
            })?;
            cur_ofs += obj.len() as u64;
            tips[lane] = oid;
            if lane != 0 {
                dirty[lane] = true;
            }
        }

        step += 1;
        emitted += 1;
        if emitted & 0x3FFF == 0 || emitted == cfg.commits {
            telemetry.commits_hashed.store(emitted, Ordering::Relaxed);
            telemetry.commits_packed.store(emitted, Ordering::Relaxed);
            telemetry.pack_bytes.store(cur_ofs, Ordering::Relaxed);
        }
    }

    let (mut inner_pw, pack_sha1, bytes_before_trailer) = pw.finalize()?;
    inner_pw.write_all(&pack_sha1)?;
    inner_pw.flush()?;
    drop(inner_pw);
    let pack_bytes = bytes_before_trailer + 20;
    let pack_secs = t_pack.elapsed().as_secs_f64();

    telemetry.set_phase(GenPhase::Index);
    let t_idx = Instant::now();
    let (idx_bytes, _, idx_sort_secs, idx_write_secs) =
        idx_collector.finish_idx(&tmp_idx, pack_sha1)?;
    let idx_secs = t_idx.elapsed().as_secs_f64();

    let pack_hex = oid_to_hex_string(&pack_sha1);
    fs::rename(&tmp_pack, pack_dir.join(format!("pack-{pack_hex}.pack")))?;
    fs::rename(&tmp_idx, pack_dir.join(format!("pack-{pack_hex}.idx")))?;

    let total_secs = t_total.elapsed().as_secs_f64().max(1e-6);
    let total_repo_bytes = pack_bytes + idx_bytes;

    let stats = PackBuildStats {
        commits: cfg.commits,
        pack_files: 1,
        mode: cfg.mode.as_str().to_string(),
        topology: format!("dag(b={branches},m={merge_every})"),
        compression_level: cfg.compression_level,
        tip_oid: oid_to_hex_string(&tips[0]),
        hash_backend,
        idx_spill: use_spill,
        total_secs,
        hash_secs: pack_secs,
        pack_secs,
        idx_secs,
        idx_sort_secs,
        idx_write_secs,
        commits_per_sec: cfg.commits as f64 / total_secs,
        hash_commits_per_sec: cfg.commits as f64 / pack_secs.max(1e-6),
        pack_bytes,
        idx_bytes,
        total_repo_bytes,
        bytes_per_commit_pack: pack_bytes as f64 / cfg.commits as f64,
        bytes_per_commit_total: total_repo_bytes as f64 / cfg.commits as f64,
    };

    Ok((tips[0], stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::ZlibDecoder;
    use std::io::Read;

    fn decode_ofs_delta(bytes: &[u8]) -> (u64, usize) {
        let mut i = 0;
        let mut c = bytes[i];
        let mut ofs = (c & 0x7f) as u64;
        i += 1;
        while (c & 0x80) != 0 {
            c = bytes[i];
            ofs = ((ofs + 1) << 7) | ((c & 0x7f) as u64);
            i += 1;
        }
        (ofs, i)
    }

    #[test]
    fn test_ofs_delta_roundtrip_and_spec_example() {
        let mut buf = Vec::new();
        encode_ofs_delta(177, &mut buf);
        assert_eq!(buf, vec![0x80, 0x31], "must match gitformat-pack(5) example");

        for ofs in [
            1u64, 2, 126, 127, 128, 129, 177, 16510, 16511, 16512, 65535, 1_000_000, 100_000_000,
        ] {
            buf.clear();
            encode_ofs_delta(ofs, &mut buf);
            let (dec, used) = decode_ofs_delta(&buf);
            assert_eq!(dec, ofs, "roundtrip failed for {ofs}");
            assert_eq!(used, buf.len());
        }
    }

    #[test]
    fn test_zlib_store_small_valid_zlib() {
        let delta = build_parent_delta(&EMPTY_TREE_OID);
        let mut z = Vec::new();
        zlib_store_small(&delta, &mut z);

        let mut dec = ZlibDecoder::new(&z[..]);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        assert_eq!(out, delta);
    }

    #[test]
    fn test_parent_delta_reconstructs_exact_commit() {
        let base_body = build_commit_body(&EMPTY_TREE_OID, BASE_TIMESTAMP + 5);
        let target_parent = [0x5Au8; 20];
        let target_body = build_commit_body(&target_parent, BASE_TIMESTAMP + 5);
        let delta = build_parent_delta(&target_parent);

        // Apply delta instructions per gitformat-pack(5)
        let mut p = 0usize;
        let read_varint = |buf: &[u8], pos: &mut usize| -> usize {
            let mut val = 0usize;
            let mut shift = 0;
            loop {
                let b = buf[*pos];
                *pos += 1;
                val |= ((b & 0x7f) as usize) << shift;
                if (b & 0x80) == 0 {
                    break;
                }
                shift += 7;
            }
            val
        };
        let src_sz = read_varint(&delta, &mut p);
        let dst_sz = read_varint(&delta, &mut p);
        assert_eq!(src_sz, base_body.len());
        assert_eq!(dst_sz, target_body.len());

        let mut reconstructed = Vec::with_capacity(dst_sz);
        while p < delta.len() {
            let cmd = delta[p];
            p += 1;
            if (cmd & 0x80) != 0 {
                let mut ofs = 0usize;
                let mut sz = 0usize;
                if (cmd & 0x01) != 0 { ofs |= delta[p] as usize; p += 1; }
                if (cmd & 0x02) != 0 { ofs |= (delta[p] as usize) << 8; p += 1; }
                if (cmd & 0x04) != 0 { ofs |= (delta[p] as usize) << 16; p += 1; }
                if (cmd & 0x08) != 0 { ofs |= (delta[p] as usize) << 24; p += 1; }
                if (cmd & 0x10) != 0 { sz |= delta[p] as usize; p += 1; }
                if (cmd & 0x20) != 0 { sz |= (delta[p] as usize) << 8; p += 1; }
                if (cmd & 0x40) != 0 { sz |= (delta[p] as usize) << 16; p += 1; }
                if sz == 0 { sz = 0x10000; }
                reconstructed.extend_from_slice(&base_body[ofs..ofs + sz]);
            } else {
                let len = cmd as usize;
                reconstructed.extend_from_slice(&delta[p..p + len]);
                p += len;
            }
        }
        assert_eq!(reconstructed, target_body);
    }
}
