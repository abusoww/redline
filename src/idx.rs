use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use rayon::prelude::*;
use sha1::{Digest, Sha1};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IdxEntry {
    pub oid: [u8; 20],
    pub offset: u64,
    pub crc32: u32,
}

impl IdxEntry {
    #[inline(always)]
    fn to_bytes(&self) -> [u8; 32] {
        let mut buf = [0u8; 32];
        buf[0..20].copy_from_slice(&self.oid);
        buf[20..28].copy_from_slice(&self.offset.to_le_bytes());
        buf[28..32].copy_from_slice(&self.crc32.to_le_bytes());
        buf
    }

    #[inline(always)]
    fn from_bytes(buf: &[u8; 32]) -> Self {
        let mut oid = [0u8; 20];
        oid.copy_from_slice(&buf[0..20]);
        let offset = u64::from_le_bytes(buf[20..28].try_into().unwrap());
        let crc32 = u32::from_le_bytes(buf[28..32].try_into().unwrap());
        Self { oid, offset, crc32 }
    }
}

/// 256-bucket `.idx` v2 builder: in-memory (~32 B/obj) or spilled to disk.
pub enum IdxCollector {
    InMemory {
        buckets: Vec<Vec<IdxEntry>>,
        total: u64,
    },
    Spill {
        tmp_dir: PathBuf,
        writers: Vec<BufWriter<File>>,
        counts: [u32; 256],
        total: u64,
    },
}

impl IdxCollector {
    pub fn new(expected_objects: u64, spill_mode: bool, tmp_dir: &Path) -> io::Result<Self> {
        if !spill_mode {
            let mean = (expected_objects / 256) as usize;
            let per_bucket = mean + (mean / 50) + 4096;
            let mut buckets = Vec::with_capacity(256);
            for _ in 0..256 {
                buckets.push(Vec::with_capacity(per_bucket));
            }
            Ok(Self::InMemory { buckets, total: 0 })
        } else {
            if tmp_dir.exists() {
                fs::remove_dir_all(tmp_dir)?;
            }
            fs::create_dir_all(tmp_dir)?;
            let mut writers = Vec::with_capacity(256);
            for b in 0..256 {
                let p = tmp_dir.join(format!("b{b:02x}.bin"));
                let f = File::create(p)?;
                writers.push(BufWriter::with_capacity(64 * 1024, f));
            }
            Ok(Self::Spill {
                tmp_dir: tmp_dir.to_path_buf(),
                writers,
                counts: [0u32; 256],
                total: 0,
            })
        }
    }

    #[inline]
    pub fn push(&mut self, entry: IdxEntry) -> io::Result<()> {
        let b = entry.oid[0] as usize;
        match self {
            Self::InMemory { buckets, total } => {
                buckets[b].push(entry);
                *total += 1;
            }
            Self::Spill {
                writers,
                counts,
                total,
                ..
            } => {
                writers[b].write_all(&entry.to_bytes())?;
                counts[b] += 1;
                *total += 1;
            }
        }
        Ok(())
    }

    pub fn push_batch(&mut self, entries: &[IdxEntry]) -> io::Result<()> {
        match self {
            Self::InMemory { buckets, total } => {
                for &e in entries {
                    buckets[e.oid[0] as usize].push(e);
                }
                *total += entries.len() as u64;
            }
            Self::Spill {
                writers,
                counts,
                total,
                ..
            } => {
                for &e in entries {
                    let b = e.oid[0] as usize;
                    writers[b].write_all(&e.to_bytes())?;
                    counts[b] += 1;
                }
                *total += entries.len() as u64;
            }
        }
        Ok(())
    }

    pub fn finish_idx(self, idx_path: &Path, pack_sha1: [u8; 20]) -> io::Result<(u64, [u8; 20], f64, f64)> {
        use std::time::Instant;
        match self {
            Self::InMemory { mut buckets, .. } => {
                let t_sort = Instant::now();
                buckets.par_iter_mut().for_each(|bucket| {
                    radix_sort_bucket(bucket);
                });
                let sort_secs = t_sort.elapsed().as_secs_f64();

                let t_write = Instant::now();
                let mut fanout = [0u32; 256];
                let mut acc = 0u32;
                for (i, b) in buckets.iter().enumerate() {
                    acc = acc
                        .checked_add(b.len() as u32)
                        .expect("packfile v2 supports at most 2^32 - 1 objects");
                    fanout[i] = acc;
                }

                let file = File::create(idx_path)?;
                let mut w = BufHashingWriter::new(file, 4 * 1024 * 1024);

                let mut hdr = Vec::with_capacity(8 + 256 * 4);
                hdr.extend_from_slice(b"\xfftOc");
                hdr.extend_from_slice(&2u32.to_be_bytes());
                for &c in &fanout {
                    hdr.extend_from_slice(&c.to_be_bytes());
                }
                w.write_all(&hdr)?;

                let max_bucket = buckets.iter().map(|b| b.len()).max().unwrap_or(0);
                let mut stage = Vec::with_capacity(max_bucket * 20);

                for bucket in &buckets {
                    stage.clear();
                    for e in bucket {
                        stage.extend_from_slice(&e.oid);
                    }
                    w.write_all(&stage)?;
                }

                for bucket in &buckets {
                    stage.clear();
                    for e in bucket {
                        stage.extend_from_slice(&e.crc32.to_be_bytes());
                    }
                    w.write_all(&stage)?;
                }

                let mut large_offsets: Vec<u64> = Vec::new();
                for bucket in &buckets {
                    stage.clear();
                    for e in bucket {
                        if e.offset < 0x8000_0000 {
                            stage.extend_from_slice(&(e.offset as u32).to_be_bytes());
                        } else {
                            let idx = large_offsets.len() as u32;
                            large_offsets.push(e.offset);
                            stage.extend_from_slice(&(0x8000_0000u32 | idx).to_be_bytes());
                        }
                    }
                    w.write_all(&stage)?;
                }

                if !large_offsets.is_empty() {
                    stage.clear();
                    for &ofs in &large_offsets {
                        stage.extend_from_slice(&ofs.to_be_bytes());
                    }
                    w.write_all(&stage)?;
                }

                w.write_all(&pack_sha1)?;
                let (mut inner, idx_sha1, bytes_before_trailer) = w.finalize()?;
                inner.write_all(&idx_sha1)?;
                inner.flush()?;
                let write_secs = t_write.elapsed().as_secs_f64();
                Ok((bytes_before_trailer + 20, idx_sha1, sort_secs, write_secs))
            }
            Self::Spill {
                tmp_dir,
                mut writers,
                counts,
                ..
            } => {
                let t_sort = Instant::now();
                for w in &mut writers {
                    w.flush()?;
                }
                drop(writers);

                let mut fanout = [0u32; 256];
                let mut acc = 0u32;
                for i in 0..256 {
                    acc = acc
                        .checked_add(counts[i])
                        .expect("packfile v2 supports at most 2^32 - 1 objects");
                    fanout[i] = acc;
                }

                // sort 8 buckets at a time to cap RAM
                for chunk_start in (0..256).step_by(8) {
                    let chunk_end = (chunk_start + 8).min(256);
                    (chunk_start..chunk_end)
                        .into_par_iter()
                        .try_for_each(|b| -> io::Result<()> {
                            let n = counts[b] as usize;
                            if n == 0 {
                                return Ok(());
                            }
                            let path = tmp_dir.join(format!("b{b:02x}.bin"));
                            let mut entries = read_bucket_file(&path, n)?;
                            radix_sort_bucket(&mut entries);
                            let oid_path = tmp_dir.join(format!("o{b:02x}.bin"));
                            let meta_path = tmp_dir.join(format!("m{b:02x}.bin"));
                            {
                                let mut ow =
                                    BufWriter::with_capacity(512 * 1024, File::create(&oid_path)?);
                                let mut mw =
                                    BufWriter::with_capacity(512 * 1024, File::create(&meta_path)?);
                                for e in &entries {
                                    ow.write_all(&e.oid)?;
                                    mw.write_all(&e.crc32.to_be_bytes())?;
                                    mw.write_all(&e.offset.to_le_bytes())?;
                                }
                                ow.flush()?;
                                mw.flush()?;
                            }
                            // drop the raw bucket now to keep peak temp disk low
                            fs::remove_file(&path)?;
                            Ok(())
                        })?;
                }
                let sort_secs = t_sort.elapsed().as_secs_f64();

                let t_write = Instant::now();
                let file = File::create(idx_path)?;
                let mut w = BufHashingWriter::new(file, 4 * 1024 * 1024);

                w.write_all(b"\xfftOc")?;
                w.write_all(&2u32.to_be_bytes())?;
                for &c in &fanout {
                    w.write_all(&c.to_be_bytes())?;
                }

                let mut io_buf = vec![0u8; 1024 * 1024];
                for b in 0..256 {
                    if counts[b] == 0 {
                        continue;
                    }
                    let oid_path = tmp_dir.join(format!("o{b:02x}.bin"));
                    {
                        let mut f = File::open(&oid_path)?;
                        loop {
                            let r = f.read(&mut io_buf)?;
                            if r == 0 {
                                break;
                            }
                            w.write_all(&io_buf[..r])?;
                        }
                    }
                    fs::remove_file(&oid_path)?;
                }

                let mut meta_chunk = vec![0u8; 12 * 65536];
                let mut out_chunk = Vec::with_capacity(4 * 65536);
                for b in 0..256 {
                    if counts[b] == 0 {
                        continue;
                    }
                    let meta_path = tmp_dir.join(format!("m{b:02x}.bin"));
                    let mut r = BufReader::with_capacity(512 * 1024, File::open(&meta_path)?);
                    let mut remaining = counts[b] as usize;
                    while remaining > 0 {
                        let take = remaining.min(65536);
                        r.read_exact(&mut meta_chunk[..take * 12])?;
                        out_chunk.clear();
                        for rec in meta_chunk[..take * 12].chunks_exact(12) {
                            out_chunk.extend_from_slice(&rec[0..4]);
                        }
                        w.write_all(&out_chunk)?;
                        remaining -= take;
                    }
                }

                let mut large_offsets: Vec<u64> = Vec::new();
                for b in 0..256 {
                    if counts[b] == 0 {
                        continue;
                    }
                    let meta_path = tmp_dir.join(format!("m{b:02x}.bin"));
                    {
                        let mut r = BufReader::with_capacity(512 * 1024, File::open(&meta_path)?);
                        let mut remaining = counts[b] as usize;
                        while remaining > 0 {
                            let take = remaining.min(65536);
                            r.read_exact(&mut meta_chunk[..take * 12])?;
                            out_chunk.clear();
                            for rec in meta_chunk[..take * 12].chunks_exact(12) {
                                let ofs = u64::from_le_bytes(rec[4..12].try_into().unwrap());
                                if ofs < 0x8000_0000 {
                                    out_chunk.extend_from_slice(&(ofs as u32).to_be_bytes());
                                } else {
                                    let idx = large_offsets.len() as u32;
                                    large_offsets.push(ofs);
                                    out_chunk.extend_from_slice(&(0x8000_0000u32 | idx).to_be_bytes());
                                }
                            }
                            w.write_all(&out_chunk)?;
                            remaining -= take;
                        }
                    }
                    fs::remove_file(&meta_path)?;
                }

                for &ofs in &large_offsets {
                    w.write_all(&ofs.to_be_bytes())?;
                }

                w.write_all(&pack_sha1)?;
                let (mut inner, idx_sha1, bytes_before_trailer) = w.finalize()?;
                inner.write_all(&idx_sha1)?;
                inner.flush()?;
                let _ = fs::remove_dir_all(&tmp_dir);
                let write_secs = t_write.elapsed().as_secs_f64();
                Ok((bytes_before_trailer + 20, idx_sha1, sort_secs, write_secs))
            }
        }
    }
}

fn read_bucket_file(path: &Path, count: usize) -> io::Result<Vec<IdxEntry>> {
    let mut f = File::open(path)?;
    let mut raw = vec![0u8; count * 32];
    f.read_exact(&mut raw)?;
    let mut entries = Vec::with_capacity(count);
    for chunk in raw.chunks_exact(32) {
        entries.push(IdxEntry::from_bytes(chunk.try_into().unwrap()));
    }
    Ok(entries)
}

/// 1-byte MSD radix pass on oid[1] then unstable sort; sub-buckets stay small
/// because SHA-1 bytes are uniform.
fn radix_sort_bucket(entries: &mut [IdxEntry]) {
    if entries.len() <= 512 {
        entries.sort_unstable_by(|a, b| a.oid[1..].cmp(&b.oid[1..]));
        return;
    }

    let mut counts = [0usize; 256];
    for e in entries.iter() {
        counts[e.oid[1] as usize] += 1;
    }

    let mut offsets = [0usize; 256];
    let mut acc = 0usize;
    for i in 0..256 {
        offsets[i] = acc;
        acc += counts[i];
    }

    let mut scratch = vec![
        IdxEntry {
            oid: [0u8; 20],
            offset: 0,
            crc32: 0,
        };
        entries.len()
    ];
    let mut cursors = offsets;
    for &e in entries.iter() {
        let b = e.oid[1] as usize;
        scratch[cursors[b]] = e;
        cursors[b] += 1;
    }

    for i in 0..256 {
        let start = offsets[i];
        let end = start + counts[i];
        if end - start > 1 {
            scratch[start..end].sort_unstable_by(|a, b| a.oid[2..].cmp(&b.oid[2..]));
        }
    }

    entries.copy_from_slice(&scratch);
}

/// Buffers writes before feeding SHA-1 so small fields don't thrash Sha1::update.
pub struct BufHashingWriter<W: Write> {
    inner: W,
    buf: Vec<u8>,
    hasher: Sha1,
    written: u64,
}

impl<W: Write> BufHashingWriter<W> {
    pub fn new(inner: W, capacity: usize) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(capacity),
            hasher: Sha1::new(),
            written: 0,
        }
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.hasher.update(&self.buf);
            self.inner.write_all(&self.buf)?;
            self.written += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }

    #[inline]
    pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        if self.buf.len() + data.len() <= self.buf.capacity() {
            self.buf.extend_from_slice(data);
            return Ok(());
        }
        self.flush_buf()?;
        if data.len() >= self.buf.capacity() {
            self.hasher.update(data);
            self.inner.write_all(data)?;
            self.written += data.len() as u64;
        } else {
            self.buf.extend_from_slice(data);
        }
        Ok(())
    }

    pub fn finalize(mut self) -> io::Result<(W, [u8; 20], u64)> {
        self.flush_buf()?;
        let digest = self.hasher.finalize();
        let mut sha = [0u8; 20];
        sha.copy_from_slice(&digest);
        Ok((self.inner, sha, self.written))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_memory_and_spill_idx_are_byte_identical_including_64bit_offsets() {
        let tmp_base = std::env::temp_dir().join("redline_idx_test");
        let _ = fs::remove_dir_all(&tmp_base);
        fs::create_dir_all(&tmp_base).unwrap();

        let mut entries = Vec::with_capacity(5000);
        for i in 0u64..5000 {
            let mut h = Sha1::new();
            h.update(i.to_le_bytes());
            let d = h.finalize();
            let mut oid = [0u8; 20];
            oid.copy_from_slice(&d);
            let offset = if i % 2 == 0 {
                12 + i * 100
            } else {
                0x8000_0000 + i * 1000
            };
            entries.push(IdxEntry {
                oid,
                offset,
                crc32: (i as u32).wrapping_mul(2654435761),
            });
        }

        let pack_sha = [0xABu8; 20];
        let mem_idx = tmp_base.join("mem.idx");
        let spill_idx = tmp_base.join("spill.idx");

        let mut c_mem = IdxCollector::new(5000, false, &tmp_base.join("t1")).unwrap();
        c_mem.push_batch(&entries).unwrap();
        let (sz1, sha1_1, _, _) = c_mem.finish_idx(&mem_idx, pack_sha).unwrap();

        let mut c_spill = IdxCollector::new(5000, true, &tmp_base.join("t2")).unwrap();
        c_spill.push_batch(&entries).unwrap();
        let (sz2, sha1_2, _, _) = c_spill.finish_idx(&spill_idx, pack_sha).unwrap();

        assert_eq!(sz1, sz2);
        assert_eq!(sha1_1, sha1_2);
        assert_eq!(fs::read(&mem_idx).unwrap(), fs::read(&spill_idx).unwrap());

        let _ = fs::remove_dir_all(&tmp_base);
    }
}
