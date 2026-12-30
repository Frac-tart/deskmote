use std::sync::LazyLock;

const SHARD: usize = 1120;
const TABLE: usize = 256 * 256;
static GF: LazyLock<([u8; TABLE], [u8; 256])> = LazyLock::new(|| {
    let mut products = [0; TABLE];
    let mut inverses = [0; 256];
    for a in 1..256 {
        let mut value = a;
        let row = &mut products[a * 256..(a + 1) * 256];
        for bit in 0..8 {
            let n = 1 << bit;
            for b in 0..n {
                row[n + b] = row[b] ^ value as u8;
            }
            value = (value << 1) ^ if value >= 128 { 285 } else { 0 };
        }
        inverses[a] = row.iter().position(|&p| p == 1).unwrap() as u8;
    }
    (products, inverses)
});

fn add(dst: &mut [u8], src: &[u8], factor: usize) {
    let row = &GF.0[factor * 256..(factor + 1) * 256];
    for (a, &b) in dst.iter_mut().zip(src) {
        *a ^= row[b as usize];
    }
}

pub(super) fn parity(parts: &[Vec<u8>], index: usize) -> Option<Vec<u8>> {
    let size = parts.first()?.len();
    if !(1..=SHARD).contains(&size) || parts.len() > 64 || !(parts.len()..256).contains(&index) {
        return None;
    }
    let mut result = vec![0; size];
    for (j, part) in parts.iter().enumerate() {
        if part.len() != size {
            return None;
        }
        add(&mut result, part, GF.1[index ^ j] as usize);
    }
    Some(result)
}

// This host only sends shards. Recovery is exercised against the shared vectors.
#[cfg(test)]
pub(super) fn recover(
    k: usize,
    parts: &std::collections::BTreeMap<usize, Vec<u8>>,
) -> Option<Vec<u8>> {
    let size = parts.values().next()?.len();
    if !(1..=64).contains(&k)
        || !(k..=96).contains(&parts.len())
        || !(1..=SHARD).contains(&size)
        || parts.iter().any(|(&i, d)| i >= 256 || d.len() != size)
    {
        return None;
    }
    let missing: Vec<_> = (0..k).filter(|i| !parts.contains_key(i)).collect();
    let mut rows = Vec::new();
    for (&index, part) in parts.range(k..).take(missing.len()) {
        let mut row: Vec<_> = missing.iter().map(|&j| GF.1[index ^ j]).collect();
        row.extend(part);
        for (&j, data) in parts.range(..k) {
            add(&mut row[missing.len()..], data, GF.1[index ^ j] as usize);
        }
        rows.push(row);
    }
    for i in 0..missing.len() {
        let pivot = (i..rows.len()).find(|&j| rows[j][i] != 0)?;
        rows.swap(i, pivot);
        let factor = GF.1[rows[i][i] as usize] as usize * 256;
        for value in &mut rows[i] {
            *value = GF.0[factor + *value as usize];
        }
        let pivot = rows[i].clone();
        for (j, row) in rows.iter_mut().enumerate() {
            if j != i {
                let factor = row[i] as usize;
                add(row, &pivot, factor);
            }
        }
    }
    let mut output = Vec::with_capacity(k * size);
    let mut recovered = rows.iter();
    for j in 0..k {
        if let Some(data) = parts.get(&j) {
            output.extend(data);
        } else {
            output.extend(&recovered.next()?[missing.len()..]);
        }
    }
    Some(output)
}

fn redundancy(k: usize, loss: f64) -> usize {
    let p = (loss * 1.5).clamp(0.003, 1.);
    let cap = k.div_ceil(2);
    let mut probability = (1. - p).powi(k as i32);
    let mut success = probability;
    for m in 0..cap {
        if success >= 0.99 {
            return m;
        }
        probability *= (k + m) as f64 / (m + 1) as f64 * p;
        success += probability;
    }
    cap
}

pub struct FastFrame {
    pub sequence: u32,
    bytes: Vec<u8>,
    refresh: bool,
    size: usize,
    shards: usize,
    counts: Vec<usize>,
}

impl FastFrame {
    pub fn new(bytes: Vec<u8>, loss: f64) -> Option<Self> {
        if !(22..=crate::protocol::FRAME_MAX).contains(&bytes.len()) {
            return None;
        }
        let sequence = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let refresh = bytes[20] & 1 != 0;
        let size = bytes.len().div_ceil(bytes.len().div_ceil(SHARD));
        let shards = bytes.len().div_ceil(size);
        let blocks = shards.div_ceil(64);
        if blocks > u8::MAX as usize {
            return None;
        }
        let counts = (0..blocks)
            .map(|b| redundancy((shards - b * 64).min(64), loss))
            .collect();
        Some(Self {
            sequence,
            refresh,
            bytes,
            size,
            shards,
            counts,
        })
    }

    pub fn packets(&self) -> Vec<Vec<u8>> {
        (0..self.counts.len())
            .flat_map(|block| self.block(block, 0, false))
            .collect()
    }

    pub fn repair(&mut self, block: usize, missing: usize) -> Vec<Vec<u8>> {
        if block >= self.counts.len() || !(1..=64).contains(&missing) {
            return vec![];
        }
        let k = (self.shards - block * 64).min(64);
        let from = k + self.counts[block];
        self.counts[block] = (self.counts[block] + missing.min(k)).min(96 - k);
        self.block(block, from, true)
    }

    fn block(&self, block: usize, from: usize, repair: bool) -> Vec<Vec<u8>> {
        let start = block * 64 * self.size;
        let end = (start + 64 * self.size).min(self.bytes.len());
        let parts: Vec<_> = self.bytes[start..end]
            .chunks(self.size)
            .map(|bytes| {
                let mut shard = bytes.to_vec();
                shard.resize(self.size, 0);
                shard
            })
            .collect();
        let k = parts.len();
        let m = self.counts[block];
        (from..k + m)
            .map(|index| {
                let mut packet = Vec::with_capacity(15 + self.size);
                packet.push(2);
                packet.extend(self.sequence.to_be_bytes());
                packet.extend([
                    u8::from(self.refresh) | (u8::from(repair) << 1),
                    block as u8,
                    self.counts.len() as u8,
                    k as u8,
                    m as u8,
                    index as u8,
                ]);
                packet.extend((self.bytes.len() as u32).to_be_bytes());
                if let Some(part) = parts.get(index) {
                    packet.extend(part);
                } else {
                    packet.extend(parity(&parts, index).unwrap());
                }
                packet
            })
            .collect()
    }
}
