//! Minimal GGUF v3 writer for a Qwen3 LoRA output projection adapter.

use std::io::Write;
use std::path::Path;

const ALIGNMENT: u64 = 32;

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_string(out: &mut Vec<u8>, value: &str) -> Result<(), String> {
    put_u64(
        out,
        u64::try_from(value.len()).map_err(|_| "string too long".to_string())?,
    );
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn put_meta_string(out: &mut Vec<u8>, key: &str, value: &str) -> Result<(), String> {
    put_string(out, key)?;
    put_u32(out, 8); // GGUF metadata string
    put_string(out, value)
}

fn put_meta_u32(out: &mut Vec<u8>, key: &str, value: u32) -> Result<(), String> {
    put_string(out, key)?;
    put_u32(out, 4); // GGUF metadata uint32
    put_u32(out, value);
    Ok(())
}

fn put_meta_f32(out: &mut Vec<u8>, key: &str, value: f32) -> Result<(), String> {
    put_string(out, key)?;
    put_u32(out, 6); // GGUF metadata float32
    out.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_tensor_info(out: &mut Vec<u8>, name: &str, dims: &[u64], offset: u64) -> Result<(), String> {
    put_string(out, name)?;
    put_u32(
        out,
        u32::try_from(dims.len()).map_err(|_| "too many tensor dimensions".to_string())?,
    );
    for &dim in dims {
        put_u64(out, dim);
    }
    put_u32(out, 0); // GGML_TYPE_F32
    put_u64(out, offset);
    Ok(())
}

fn pad_to(out: &mut Vec<u8>, alignment: usize) {
    let rem = out.len() % alignment;
    if rem != 0 {
        out.resize(out.len() + alignment - rem, 0);
    }
}

/// Write a Qwen3 LoRA adapter for `output.weight`.
///
/// `a` is rank-major with each row of length `n_embd`. `b` supplies sparse
/// vocabulary rows, each of length `rank`; missing rows are written as zero.
pub fn write(
    path: &Path,
    a: &[Vec<f32>],
    b: &[(usize, Vec<f32>)],
    vocab: usize,
) -> Result<(), String> {
    let rank = a.len();
    if rank == 0 {
        return Err("rank must be nonzero".into());
    }
    let n_embd = a[0].len();
    if n_embd == 0 || a.iter().any(|row| row.len() != n_embd) {
        return Err("A must contain equally sized, nonempty rows".into());
    }
    if vocab == 0 {
        return Err("vocabulary size must be nonzero".into());
    }
    let mut b_data = vec![0.0f32; rank.checked_mul(vocab).ok_or("B tensor size overflow")?];
    let mut seen = vec![false; vocab];
    for (token, row) in b {
        if *token >= vocab {
            return Err(format!(
                "token index {token} is outside vocabulary size {vocab}"
            ));
        }
        if row.len() != rank {
            return Err(format!(
                "B row for token {token} has length {}, expected {rank}",
                row.len()
            ));
        }
        if std::mem::replace(&mut seen[*token], true) {
            return Err(format!("duplicate B token index {token}"));
        }
        let start = token * rank;
        b_data[start..start + rank].copy_from_slice(row);
    }

    let mut a_data = Vec::with_capacity(rank * n_embd);
    for row in a {
        a_data.extend_from_slice(row);
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"GGUF");
    put_u32(&mut out, 3);
    put_u64(&mut out, 2);
    put_u64(&mut out, 5);
    put_meta_string(&mut out, "general.architecture", "qwen3")?;
    put_meta_string(&mut out, "general.type", "adapter")?;
    put_meta_string(&mut out, "adapter.type", "lora")?;
    put_meta_f32(&mut out, "adapter.lora.alpha", rank as f32)?;
    put_meta_u32(&mut out, "general.alignment", ALIGNMENT as u32)?;

    let a_bytes = (a_data.len() as u64)
        .checked_mul(4)
        .ok_or("A tensor byte size overflow")?;
    let b_bytes = (b_data.len() as u64)
        .checked_mul(4)
        .ok_or("B tensor byte size overflow")?;
    let a_offset = 0;
    let b_offset = (a_bytes + ALIGNMENT - 1) & !(ALIGNMENT - 1);
    b_offset
        .checked_add(b_bytes)
        .ok_or("adapter data size overflow")?;
    put_tensor_info(
        &mut out,
        "output.weight.lora_a",
        &[n_embd as u64, rank as u64],
        a_offset,
    )?;
    put_tensor_info(
        &mut out,
        "output.weight.lora_b",
        &[rank as u64, vocab as u64],
        b_offset,
    )?;
    pad_to(&mut out, ALIGNMENT as usize);
    for value in a_data {
        out.extend_from_slice(&value.to_le_bytes());
    }
    pad_to(&mut out, ALIGNMENT as usize);
    for value in b_data {
        out.extend_from_slice(&value.to_le_bytes());
    }

    let mut file =
        std::fs::File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    file.write_all(&out)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("sync {}: {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_u32(data: &[u8], at: &mut usize) -> u32 {
        let value = u32::from_le_bytes(data[*at..*at + 4].try_into().unwrap());
        *at += 4;
        value
    }
    fn read_u64(data: &[u8], at: &mut usize) -> u64 {
        let value = u64::from_le_bytes(data[*at..*at + 8].try_into().unwrap());
        *at += 8;
        value
    }
    fn read_string<'a>(data: &'a [u8], at: &mut usize) -> &'a str {
        let len = read_u64(data, at) as usize;
        let value = std::str::from_utf8(&data[*at..*at + len]).unwrap();
        *at += len;
        value
    }

    #[test]
    fn writes_v3_metadata_shapes_and_sparse_zero_rows() {
        let path = std::env::temp_dir().join(format!("aessence-gguf-{}.gguf", std::process::id()));
        write(
            &path,
            &[vec![1.0, 2.0], vec![3.0, 4.0]],
            &[(1, vec![5.0, 6.0])],
            3,
        )
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&bytes[..4], b"GGUF");
        let mut at = 4;
        assert_eq!(read_u32(&bytes, &mut at), 3);
        assert_eq!(read_u64(&bytes, &mut at), 2);
        assert_eq!(read_u64(&bytes, &mut at), 5);
        assert_eq!(read_string(&bytes, &mut at), "general.architecture");
        assert_eq!(read_u32(&bytes, &mut at), 8);
        assert_eq!(read_string(&bytes, &mut at), "qwen3");
        // Skip the other four metadata entries, checking their keys and types.
        assert_eq!(read_string(&bytes, &mut at), "general.type");
        assert_eq!(read_u32(&bytes, &mut at), 8);
        assert_eq!(read_string(&bytes, &mut at), "adapter");
        assert_eq!(read_string(&bytes, &mut at), "adapter.type");
        assert_eq!(read_u32(&bytes, &mut at), 8);
        assert_eq!(read_string(&bytes, &mut at), "lora");
        assert_eq!(read_string(&bytes, &mut at), "adapter.lora.alpha");
        assert_eq!(read_u32(&bytes, &mut at), 6);
        assert_eq!(
            f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()),
            2.0
        );
        at += 4;
        assert_eq!(read_string(&bytes, &mut at), "general.alignment");
        assert_eq!(read_u32(&bytes, &mut at), 4);
        assert_eq!(read_u32(&bytes, &mut at), 32);
        let mut infos = Vec::new();
        for expected in ["output.weight.lora_a", "output.weight.lora_b"] {
            assert_eq!(read_string(&bytes, &mut at), expected);
            let nd = read_u32(&bytes, &mut at);
            let dims: Vec<u64> = (0..nd).map(|_| read_u64(&bytes, &mut at)).collect();
            assert_eq!(read_u32(&bytes, &mut at), 0);
            let offset = read_u64(&bytes, &mut at);
            infos.push((dims, offset));
        }
        assert_eq!(infos[0].0, vec![2, 2]);
        assert_eq!(infos[1].0, vec![2, 3]);
        assert_eq!(infos[0].1 % 32, 0);
        assert_eq!(infos[1].1 % 32, 0);
        let data_start = (at + 31) & !31;
        let a_start = data_start + infos[0].1 as usize;
        let b_start = data_start + infos[1].1 as usize;
        let a: Vec<f32> = bytes[a_start..a_start + 16]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|x| f32::from_le_bytes(*x))
            .collect();
        assert_eq!(a, vec![1.0, 2.0, 3.0, 4.0]);
        let b: Vec<f32> = bytes[b_start..b_start + 24]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|x| f32::from_le_bytes(*x))
            .collect();
        assert_eq!(b, vec![0.0, 0.0, 5.0, 6.0, 0.0, 0.0]);
    }

    #[test]
    fn rejects_bad_shapes_indices_and_duplicates() {
        let p =
            std::env::temp_dir().join(format!("aessence-gguf-invalid-{}.gguf", std::process::id()));
        assert!(write(&p, &[], &[], 2).is_err());
        assert!(write(&p, &[vec![1.0], vec![1.0, 2.0]], &[], 2).is_err());
        assert!(write(&p, &[vec![1.0]], &[(2, vec![1.0])], 2).is_err());
        assert!(write(&p, &[vec![1.0]], &[(0, vec![])], 2).is_err());
        assert!(write(&p, &[vec![1.0]], &[(0, vec![1.0]), (0, vec![2.0])], 2).is_err());
        assert!(!p.exists());
    }
}
