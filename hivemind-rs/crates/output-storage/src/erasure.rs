//! Systematic Reed-Solomon coding over GF(256). The first `k` shards carry the
//! data unchanged. Each parity shard is a Cauchy combination, so any `k` of the
//! `n` shards form an invertible system and rebuild the data.

use anyhow::{bail, ensure, Result};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shard {
    pub index: u8,
    pub bytes: Vec<u8>,
}

impl Shard {
    #[must_use]
    pub fn sha256(&self) -> String {
        format!("sha256:{}", hex::encode(Sha256::digest(&self.bytes)))
    }
}

struct Tables {
    exp: [u8; 512],
    log: [u8; 256],
}

fn tables() -> &'static Tables {
    use std::sync::OnceLock;
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for (i, slot) in exp.iter_mut().enumerate().take(255) {
            *slot = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        Tables { exp, log }
    })
}

fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let t = tables();
    t.exp[t.log[a as usize] as usize + t.log[b as usize] as usize]
}

fn inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    let t = tables();
    t.exp[255 - t.log[a as usize] as usize]
}

/// Row `index` of the encoding matrix: identity for data shards, Cauchy for parity.
fn matrix_row(index: usize, k: usize) -> Vec<u8> {
    if index < k {
        let mut row = vec![0u8; k];
        row[index] = 1;
        row
    } else {
        // x = index, y = column: distinct because index >= k > column, so x ^ y != 0.
        (0..k).map(|c| inv(index as u8 ^ c as u8)).collect()
    }
}

fn check_params(k: usize, n: usize) -> Result<()> {
    ensure!(k >= 1 && n >= k && n <= 255, "invalid shard counts {k}/{n}");
    Ok(())
}

/// Splits `data` into `n` shards, any `k` of which rebuild it.
pub fn encode(data: &[u8], k: usize, n: usize) -> Result<Vec<Shard>> {
    check_params(k, n)?;
    let shard_len = data.len().div_ceil(k).max(1);
    let mut padded = data.to_vec();
    padded.resize(shard_len * k, 0);
    let mut shards = Vec::with_capacity(n);
    for index in 0..n {
        let row = matrix_row(index, k);
        let mut bytes = vec![0u8; shard_len];
        for (column, coefficient) in row.iter().enumerate() {
            if *coefficient == 0 {
                continue;
            }
            let source = &padded[column * shard_len..(column + 1) * shard_len];
            for (out, byte) in bytes.iter_mut().zip(source) {
                *out ^= mul(*coefficient, *byte);
            }
        }
        shards.push(Shard {
            index: index as u8,
            bytes,
        });
    }
    Ok(shards)
}

/// Rebuilds the first `original_len` bytes from any `k` distinct shards.
pub fn decode(shards: &[Shard], k: usize, n: usize, original_len: usize) -> Result<Vec<u8>> {
    check_params(k, n)?;
    let mut chosen: Vec<&Shard> = Vec::with_capacity(k);
    for shard in shards {
        ensure!((shard.index as usize) < n, "shard index out of range");
        if chosen.iter().any(|s| s.index == shard.index) {
            continue;
        }
        chosen.push(shard);
        if chosen.len() == k {
            break;
        }
    }
    if chosen.len() < k {
        bail!("need {k} distinct shards, have {}", chosen.len());
    }
    let shard_len = chosen[0].bytes.len();
    ensure!(
        chosen.iter().all(|s| s.bytes.len() == shard_len),
        "shards differ in length"
    );
    ensure!(
        original_len <= shard_len * k,
        "original length exceeds the shards"
    );

    // Invert the k x k matrix of the chosen rows (Gauss-Jordan).
    let mut a: Vec<Vec<u8>> = chosen
        .iter()
        .map(|s| matrix_row(s.index as usize, k))
        .collect();
    let mut b: Vec<Vec<u8>> = (0..k)
        .map(|i| {
            let mut row = vec![0u8; k];
            row[i] = 1;
            row
        })
        .collect();
    for col in 0..k {
        let pivot = (col..k)
            .find(|&r| a[r][col] != 0)
            .ok_or_else(|| anyhow::anyhow!("shards are not independent"))?;
        a.swap(col, pivot);
        b.swap(col, pivot);
        let scale = inv(a[col][col]);
        for j in 0..k {
            a[col][j] = mul(a[col][j], scale);
            b[col][j] = mul(b[col][j], scale);
        }
        for r in 0..k {
            if r != col && a[r][col] != 0 {
                let factor = a[r][col];
                for j in 0..k {
                    let (x, y) = (mul(factor, a[col][j]), mul(factor, b[col][j]));
                    a[r][j] ^= x;
                    b[r][j] ^= y;
                }
            }
        }
    }

    let mut out = vec![0u8; shard_len * k];
    for (row, inverse_row) in b.iter().enumerate() {
        let target = &mut out[row * shard_len..(row + 1) * shard_len];
        for (column, coefficient) in inverse_row.iter().enumerate() {
            if *coefficient == 0 {
                continue;
            }
            for (o, byte) in target.iter_mut().zip(&chosen[column].bytes) {
                *o ^= mul(*coefficient, *byte);
            }
        }
    }
    out.truncate(original_len);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 + 7) as u8).collect()
    }

    #[test]
    fn data_shards_hold_the_data_unchanged() {
        let data = sample(30);
        let shards = encode(&data, 3, 5).unwrap();
        assert_eq!(shards.len(), 5);
        let joined: Vec<u8> = shards[..3].iter().flat_map(|s| s.bytes.clone()).collect();
        assert_eq!(&joined[..30], &data[..]);
    }

    #[test]
    fn any_k_of_n_shards_rebuild_the_data_for_every_combination() {
        for len in [0usize, 1, 2, 3, 29, 30, 1000] {
            let data = sample(len);
            let shards = encode(&data, 3, 5).unwrap();
            for a in 0..5 {
                for b in a + 1..5 {
                    for c in b + 1..5 {
                        let pick = vec![shards[c].clone(), shards[a].clone(), shards[b].clone()];
                        assert_eq!(
                            decode(&pick, 3, 5, len).unwrap(),
                            data,
                            "{a}{b}{c} len {len}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn too_few_or_duplicate_shards_are_refused() {
        let data = sample(100);
        let shards = encode(&data, 3, 5).unwrap();
        assert!(decode(&shards[..2], 3, 5, 100).is_err());
        let dup = vec![shards[0].clone(), shards[0].clone(), shards[1].clone()];
        assert!(decode(&dup, 3, 5, 100).is_err());
        let mut uneven = shards[..3].to_vec();
        uneven[1].bytes.pop();
        assert!(decode(&uneven, 3, 5, 100).is_err());
        assert!(encode(&data, 0, 5).is_err());
        assert!(encode(&data, 6, 5).is_err());
    }

    #[test]
    fn a_flipped_byte_changes_the_rebuilt_data() {
        let data = sample(90);
        let mut shards = encode(&data, 3, 5).unwrap();
        shards[3].bytes[0] ^= 1;
        let pick = vec![shards[3].clone(), shards[1].clone(), shards[2].clone()];
        assert_ne!(decode(&pick, 3, 5, 90).unwrap(), data);
    }

    #[test]
    fn encoding_is_deterministic() {
        assert_eq!(
            encode(&sample(77), 3, 5).unwrap(),
            encode(&sample(77), 3, 5).unwrap()
        );
    }
}
