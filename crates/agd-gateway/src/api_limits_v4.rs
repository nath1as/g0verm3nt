//! v4 physical-limit API primitives (strictly volatile RAM, `#![forbid(unsafe_code)]`, zero new crates):
//! 1. Sampler-level tight output controls (`X-Agd-Tight-Output: true`)
//! 2. Volatile in-flight singleflight coalescing + 30s RAM idempotency shield (`CoalesceAndIdempotencyPool`)
//! 3. Pure-Rust RFC 1951/1952 `gzip` codec (`gzip_compress` / `gzip_decompress` with stored, fixed & dynamic Huffman)
//! 4. Rolling per-provider health/TTFT circuit-breaker & failover ranking (`ProviderHealthTracker`)
//! 5. Metastable cluster-leader novelty scoring on `S^{63}` with log-scaled attention sharpness (`arXiv:2312.10794`)

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::api_limits_v3::{
    REF_CACHED_USD_PER_MTOK, REF_OUTPUT_USD_PER_MTOK, REF_UNCACHED_USD_PER_MTOK,
};
use crate::jepa_router::{ReasoningBand, UpstreamProviderEntry};
use crate::openai_proxy::{UsageDialect, ZdrMeterSummary};

const IDEMP_TTL_SECS: u64 = 30;
const IDEMP_MAX_ENTRIES: usize = 256;
const PROVIDER_COOLDOWN_SECS: u64 = 30;

/// 1. Sampler-level output cutoff (`X-Agd-Tight-Output: true`).
///
/// Only activates when `tools` is absent/empty and the latest user prompt looks like a concise
/// code/JSON request. Never shrinks an explicit small caller cap (`< 256`).
pub fn apply_tight_output_controls(
    req_json: &mut Value,
    dialect: UsageDialect,
    band: ReasoningBand,
) -> bool {
    let has_tools = req_json
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if has_tools {
        return false;
    }
    let user_text = match dialect {
        UsageDialect::OpenAiResponses => req_json
            .get("input")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .rev()
                    .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            })
            .and_then(|m| m.get("content").and_then(Value::as_str))
            .unwrap_or(""),
        _ => req_json
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .rev()
                    .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            })
            .and_then(|m| match m.get("content") {
                Some(Value::String(s)) => Some(s.as_str()),
                Some(Value::Array(b)) => b
                    .iter()
                    .find(|x| x.get("type").and_then(Value::as_str) == Some("text"))
                    .and_then(|x| x.get("text").and_then(Value::as_str)),
                _ => None,
            })
            .unwrap_or(""),
    };
    let lower = user_text.to_ascii_lowercase();
    const CUES: &[&str] = &[
        "def ",
        "fn ",
        "function ",
        "code only",
        "return only",
        "json",
        "patch only",
    ];
    if !CUES.iter().any(|c| lower.contains(c)) {
        return false;
    }
    let cap: u64 = match band {
        ReasoningBand::Minimal | ReasoningBand::Low => 256,
        ReasoningBand::Medium => 512,
        ReasoningBand::High => return false,
    };

    let mut changed = false;
    let max_key = if dialect == UsageDialect::OpenAiResponses {
        "max_output_tokens"
    } else {
        "max_tokens"
    };
    if let Some(obj) = req_json.as_object_mut() {
        let should_set = match obj.get(max_key).and_then(Value::as_u64) {
            None => true,
            Some(cur) => cur >= 256 && cur > cap,
        };
        if should_set {
            obj.insert(max_key.to_string(), json!(cap));
            changed = true;
        }
        match dialect {
            UsageDialect::OpenAi => {
                if obj.get("stop").is_none() {
                    obj.insert(
                        "stop".to_string(),
                        json!(["\n\nExplanation:", "\n\nSummary:", "\n\nNote:"]),
                    );
                    changed = true;
                }
            }
            UsageDialect::Anthropic => {
                if obj.get("stop_sequences").is_none() {
                    obj.insert(
                        "stop_sequences".to_string(),
                        json!(["\n\nExplanation:", "\n\nSummary:", "\n\nNote:"]),
                    );
                    changed = true;
                }
            }
            UsageDialect::OpenAiResponses => {}
        }
    }
    changed
}

/// Strictly volatile cached outcome shared across singleflight followers or 30s idempotency retries.
#[derive(Clone)]
pub struct CachedProxyOutcome {
    pub status: u16,
    pub content_type: String,
    pub body: Zeroizing<Vec<u8>>,
    pub route: String,
    pub selected_model: String,
    pub zero_token_hit: bool,
    pub truncation_escalated: bool,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tokens_saved: u64,
}

type InflightKey = (String, [u8; 32]);
type IdempKey = (String, [u8; 32]);

struct IdempEntry {
    expires_at_unix: u64,
    outcome: Arc<CachedProxyOutcome>,
}

/// Guard held by a singleflight leader; publishing notifies all attached followers, dropping
/// without publishing removes the slot so followers fall through cleanly.
pub struct SingleflightGuard {
    pool: Arc<CoalesceAndIdempotencyPool>,
    key: InflightKey,
    tx: Option<watch::Sender<Option<Arc<CachedProxyOutcome>>>>,
}

impl SingleflightGuard {
    pub fn publish(mut self, outcome: Arc<CachedProxyOutcome>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(outcome));
        }
        let mut map = self.pool.inflight.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&self.key);
    }
}

impl Drop for SingleflightGuard {
    fn drop(&mut self) {
        let mut map = self.pool.inflight.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&self.key);
    }
}

pub enum SingleflightRole {
    Leader(SingleflightGuard),
    Follower(watch::Receiver<Option<Arc<CachedProxyOutcome>>>),
}

/// 2. Volatile in-flight singleflight coalescing & bounded 30s idempotency cache (strictly RAM).
#[derive(Default)]
pub struct CoalesceAndIdempotencyPool {
    inflight: Mutex<HashMap<InflightKey, watch::Sender<Option<Arc<CachedProxyOutcome>>>>>,
    idemp: Mutex<HashMap<IdempKey, IdempEntry>>,
}

impl CoalesceAndIdempotencyPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hash_request_key(path: &str, body: &[u8]) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"agd-sf-v1:");
        h.update(path.as_bytes());
        h.update(b"\0");
        h.update(body);
        *h.finalize().as_bytes()
    }

    pub fn hash_idempotency_key(raw: &str) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"agd-idemp-v1:");
        h.update(raw.as_bytes());
        *h.finalize().as_bytes()
    }

    pub fn begin_singleflight(
        self: &Arc<Self>,
        tenant_id: &str,
        key_hash: [u8; 32],
    ) -> SingleflightRole {
        let key = (tenant_id.to_string(), key_hash);
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing_tx) = map.get(&key) {
            return SingleflightRole::Follower(existing_tx.subscribe());
        }
        let (tx, _rx) = watch::channel(None);
        map.insert(key.clone(), tx.clone());
        SingleflightRole::Leader(SingleflightGuard {
            pool: Arc::clone(self),
            key,
            tx: Some(tx),
        })
    }

    pub fn get_idempotent(
        &self,
        tenant_id: &str,
        idemp_key: &str,
        now_secs: u64,
    ) -> Option<Arc<CachedProxyOutcome>> {
        let key = (tenant_id.to_string(), Self::hash_idempotency_key(idemp_key));
        let mut map = self.idemp.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at_unix > now_secs);
        map.get(&key).map(|e| Arc::clone(&e.outcome))
    }

    pub fn put_idempotent(
        &self,
        tenant_id: &str,
        idemp_key: &str,
        outcome: Arc<CachedProxyOutcome>,
        now_secs: u64,
    ) {
        let key = (tenant_id.to_string(), Self::hash_idempotency_key(idemp_key));
        let mut map = self.idemp.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at_unix > now_secs);
        if map.len() >= IDEMP_MAX_ENTRIES
            && let Some(oldest_k) = map
                .iter()
                .min_by_key(|(_, v)| v.expires_at_unix)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_k);
        }
        map.insert(
            key,
            IdempEntry {
                expires_at_unix: now_secs.saturating_add(IDEMP_TTL_SECS),
                outcome,
            },
        );
    }

    /// Cryptographically drop all volatile entries owned by `tenant_id` (T5 delete hook).
    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut inf = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        inf.retain(|(t, _), _| t != tenant_id);
        let mut idem = self.idemp.lock().unwrap_or_else(|e| e.into_inner());
        idem.retain(|(t, _), _| t != tenant_id);
    }
}

/// 3. Pure-Rust RFC 1951/1952 `gzip` codec (`#![forbid(unsafe_code)]`, zero external crates).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320u32;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

const DEFLATE_LEN_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const DEFLATE_LEN_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DEFLATE_DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DEFLATE_DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

struct BitWriter {
    out: Vec<u8>,
    bit_buf: u64,
    bit_len: u32,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            bit_buf: 0,
            bit_len: 0,
        }
    }

    fn write_bits_lsb(&mut self, value: u32, n: u32) {
        if n == 0 {
            return;
        }
        self.bit_buf |= u64::from(value) << self.bit_len;
        self.bit_len += n;
        while self.bit_len >= 8 {
            self.out.push((self.bit_buf & 0xff) as u8);
            self.bit_buf >>= 8;
            self.bit_len -= 8;
        }
    }

    fn write_bits_msb(&mut self, value: u32, n: u32) {
        let mut rev = 0u32;
        let mut v = value;
        for _ in 0..n {
            rev = (rev << 1) | (v & 1);
            v >>= 1;
        }
        self.write_bits_lsb(rev, n);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_len > 0 {
            self.out.push((self.bit_buf & 0xff) as u8);
            self.bit_buf = 0;
            self.bit_len = 0;
        }
        self.out
    }
}

fn write_fixed_litlen(bw: &mut BitWriter, sym: u16) {
    if sym <= 143 {
        bw.write_bits_msb(0x30 + u32::from(sym), 8);
    } else if sym <= 255 {
        bw.write_bits_msb(0x190 + u32::from(sym - 144), 9);
    } else if sym <= 279 {
        bw.write_bits_msb(u32::from(sym - 256), 7);
    } else {
        bw.write_bits_msb(0xC0 + u32::from(sym - 280), 8);
    }
}

fn write_fixed_match(bw: &mut BitWriter, len: usize, dist: usize) {
    let lidx = if len == 258 {
        28
    } else {
        let mut idx = 0usize;
        for (i, &base) in DEFLATE_LEN_BASE.iter().enumerate() {
            if base <= len {
                idx = i;
            } else {
                break;
            }
        }
        idx
    };
    write_fixed_litlen(bw, 257 + lidx as u16);
    let lextra = DEFLATE_LEN_EXTRA[lidx];
    if lextra > 0 {
        bw.write_bits_lsb((len - DEFLATE_LEN_BASE[lidx]) as u32, lextra);
    }

    let mut didx = 0usize;
    for (i, &base) in DEFLATE_DIST_BASE.iter().enumerate() {
        if base <= dist {
            didx = i;
        } else {
            break;
        }
    }
    bw.write_bits_msb(didx as u32, 5);
    let dextra = DEFLATE_DIST_EXTRA[didx];
    if dextra > 0 {
        bw.write_bits_lsb((dist - DEFLATE_DIST_BASE[didx]) as u32, dextra);
    }
}

#[inline]
fn lz77_hash3(data: &[u8], pos: usize) -> usize {
    (((data[pos] as usize) << 10) ^ ((data[pos + 1] as usize) << 5) ^ (data[pos + 2] as usize))
        & 0x7FFF
}

fn deflate_fixed_lz77(data: &[u8]) -> Vec<u8> {
    const WINDOW: usize = 32_768;
    const WIN_MASK: usize = WINDOW - 1;
    const MIN_MATCH: usize = 3;
    const MAX_MATCH: usize = 258;
    const MAX_CHAIN: usize = 64;

    let mut bw = BitWriter::with_capacity(data.len().min(65_536) + 16);
    // BFINAL = 1, BTYPE = 01 (fixed Huffman) written LSB-first.
    bw.write_bits_lsb(0b011, 3);

    let n = data.len();
    let mut head = vec![-1i32; 32_768];
    let mut prev = vec![-1i32; WINDOW];
    let mut pos = 0usize;

    while pos < n {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        if pos + MIN_MATCH <= n {
            let h = lz77_hash3(data, pos);
            let mut candidate = head[h];
            prev[pos & WIN_MASK] = candidate;
            head[h] = pos as i32;

            let max_len = (n - pos).min(MAX_MATCH);
            let mut steps = 0usize;
            while candidate >= 0 && steps < MAX_CHAIN {
                let cpos = candidate as usize;
                let dist = pos - cpos;
                if dist == 0 || dist > WINDOW {
                    break;
                }
                if data[cpos] == data[pos]
                    && data[cpos + best_len.min(max_len - 1)]
                        == data[pos + best_len.min(max_len - 1)]
                {
                    let mut mlen = 0usize;
                    while mlen < max_len && data[cpos + mlen] == data[pos + mlen] {
                        mlen += 1;
                    }
                    if mlen >= MIN_MATCH && mlen > best_len {
                        best_len = mlen;
                        best_dist = dist;
                        if best_len == max_len {
                            break;
                        }
                    }
                }
                let next = prev[cpos & WIN_MASK];
                if next >= candidate {
                    break;
                }
                candidate = next;
                steps += 1;
            }
        }

        if best_len >= MIN_MATCH {
            write_fixed_match(&mut bw, best_len, best_dist);
            let end = pos + best_len;
            pos += 1;
            while pos < end {
                if pos + MIN_MATCH <= n {
                    let h = lz77_hash3(data, pos);
                    prev[pos & WIN_MASK] = head[h];
                    head[h] = pos as i32;
                }
                pos += 1;
            }
        } else {
            write_fixed_litlen(&mut bw, u16::from(data[pos]));
            pos += 1;
        }
    }

    // End-of-block symbol 256.
    write_fixed_litlen(&mut bw, 256);
    bw.finish()
}

fn deflate_stored(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return vec![0x01, 0x00, 0x00, 0xff, 0xff];
    }
    let mut out = Vec::with_capacity(data.len() + (data.len() / u16::MAX as usize + 1) * 5);
    let mut offset = 0usize;
    while offset < data.len() {
        let take = (data.len() - offset).min(u16::MAX as usize);
        let is_final = offset + take == data.len();
        out.push(if is_final { 0x01 } else { 0x00 });
        let len = take as u16;
        let nlen = !len;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&data[offset..offset + take]);
        offset += take;
    }
    out
}

/// Compress `data` as a standards-compliant RFC 1952 gzip member using pure-Rust RFC 1951
/// hash-chained LZ77 + fixed Huffman coding (automatically falling back to stored blocks when
/// incompressible). Validated against both `gzip_decompress` and Python `gzip.decompress`.
pub fn gzip_compress(data: &[u8]) -> Vec<u8> {
    let payload = if data.is_empty() {
        deflate_stored(data)
    } else {
        let fixed = deflate_fixed_lz77(data);
        let stored_len = data.len() + (data.len() / u16::MAX as usize + 1) * 5;
        if fixed.len() < stored_len {
            fixed
        } else {
            deflate_stored(data)
        }
    };
    let mut out = Vec::with_capacity(payload.len() + 18);
    // RFC 1952 fixed 10-byte header.
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff]);
    out.extend_from_slice(&payload);
    let crc = crc32_ieee(data);
    let isize_val = data.len() as u32;
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&isize_val.to_le_bytes());
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u64,
    bit_len: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_len: 0,
        }
    }

    fn ensure(&mut self, n: u32) -> Result<(), String> {
        while self.bit_len < n {
            if self.byte_pos >= self.data.len() {
                return Err("unexpected EOF in deflate stream".to_string());
            }
            self.bit_buf |= u64::from(self.data[self.byte_pos]) << self.bit_len;
            self.byte_pos += 1;
            self.bit_len += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_len -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop_bits = self.bit_len & 7;
        self.bit_buf >>= drop_bits;
        self.bit_len -= drop_bits;
    }

    fn read_aligned_bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        self.align_byte();
        let mut out = Vec::with_capacity(n);
        while out.len() < n && self.bit_len >= 8 {
            out.push((self.bit_buf & 0xff) as u8);
            self.bit_buf >>= 8;
            self.bit_len -= 8;
        }
        let rem = n - out.len();
        if self.byte_pos + rem > self.data.len() {
            return Err("unexpected EOF in stored deflate block".to_string());
        }
        out.extend_from_slice(&self.data[self.byte_pos..self.byte_pos + rem]);
        self.byte_pos += rem;
        Ok(out)
    }
}

struct HuffTable {
    max_bits: u32,
    counts: [u32; 16],
    symbols: Vec<u16>,
}

impl HuffTable {
    fn build(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u32; 16];
        let mut max_bits = 0u32;
        for &len in lengths {
            if len > 15 {
                return Err("huffman code length exceeds 15".to_string());
            }
            if len > 0 {
                counts[len as usize] += 1;
                max_bits = max_bits.max(u32::from(len));
            }
        }
        if max_bits == 0 {
            return Ok(Self {
                max_bits: 0,
                counts,
                symbols: Vec::new(),
            });
        }
        let mut offsets = [0usize; 16];
        for bits in 1..15 {
            offsets[bits + 1] = offsets[bits] + counts[bits] as usize;
        }
        let total = offsets[15] + counts[15] as usize;
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let l = len as usize;
                symbols[offsets[l]] = sym as u16;
                offsets[l] += 1;
            }
        }
        Ok(Self {
            max_bits,
            counts,
            symbols,
        })
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, String> {
        if self.max_bits == 0 {
            return Err("empty huffman table".to_string());
        }
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for len in 1..=self.max_bits {
            code |= br.read_bits(1)?;
            let count = self.counts[len as usize];
            if code < first + count {
                let pos = index + (code - first) as usize;
                return self
                    .symbols
                    .get(pos)
                    .copied()
                    .ok_or_else(|| "huffman symbol out of bounds".to_string());
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid huffman code".to_string())
    }
}

fn fixed_litlen_and_dist() -> Result<(HuffTable, HuffTable), String> {
    let mut lit = vec![0u8; 288];
    for (i, slot) in lit.iter_mut().enumerate() {
        *slot = if i <= 143 {
            8
        } else if i <= 255 {
            9
        } else if i <= 279 {
            7
        } else {
            8
        };
    }
    let dist = vec![5u8; 32];
    Ok((HuffTable::build(&lit)?, HuffTable::build(&dist)?))
}

fn decode_dynamic_tables(br: &mut BitReader<'_>) -> Result<(HuffTable, HuffTable), String> {
    let hlit = br.read_bits(5)? as usize + 257;
    let hdist = br.read_bits(5)? as usize + 1;
    let hclen = br.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 32 {
        return Err("invalid dynamic huffman header counts".to_string());
    }
    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut cl_lengths = [0u8; 19];
    for i in 0..hclen {
        cl_lengths[CL_ORDER[i]] = br.read_bits(3)? as u8;
    }
    let cl_table = HuffTable::build(&cl_lengths)?;
    let mut all_lens = Vec::with_capacity(hlit + hdist);
    while all_lens.len() < hlit + hdist {
        let sym = cl_table.decode(br)?;
        match sym {
            0..=15 => all_lens.push(sym as u8),
            16 => {
                let prev = *all_lens
                    .last()
                    .ok_or_else(|| "repeat code 16 without previous length".to_string())?;
                let repeat = br.read_bits(2)? as usize + 3;
                for _ in 0..repeat {
                    all_lens.push(prev);
                }
            }
            17 => {
                let repeat = br.read_bits(3)? as usize + 3;
                all_lens.resize(all_lens.len() + repeat, 0);
            }
            18 => {
                let repeat = br.read_bits(7)? as usize + 11;
                all_lens.resize(all_lens.len() + repeat, 0);
            }
            _ => return Err("invalid code-length symbol".to_string()),
        }
    }
    if all_lens.len() > hlit + hdist {
        return Err("dynamic huffman lengths overflowed".to_string());
    }
    Ok((
        HuffTable::build(&all_lens[..hlit])?,
        HuffTable::build(&all_lens[hlit..])?,
    ))
}

fn decode_huffman_block(
    br: &mut BitReader<'_>,
    lit_table: &HuffTable,
    dist_table: &HuffTable,
    out: &mut Vec<u8>,
    max_out: usize,
) -> Result<(), String> {
    loop {
        let sym = lit_table.decode(br)? as usize;
        if sym < 256 {
            if out.len() >= max_out {
                return Err("gzip payload exceeds max_out limit".to_string());
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else if sym <= 285 {
            let lidx = sym - 257;
            let len = DEFLATE_LEN_BASE[lidx] + br.read_bits(DEFLATE_LEN_EXTRA[lidx])? as usize;
            let dsym = dist_table.decode(br)? as usize;
            if dsym >= 30 {
                return Err("invalid deflate distance symbol".to_string());
            }
            let dist = DEFLATE_DIST_BASE[dsym] + br.read_bits(DEFLATE_DIST_EXTRA[dsym])? as usize;
            if dist == 0 || dist > out.len() {
                return Err("invalid deflate back-reference distance".to_string());
            }
            if out.len().saturating_add(len) > max_out {
                return Err("gzip payload exceeds max_out limit".to_string());
            }
            for _ in 0..len {
                let b = out[out.len() - dist];
                out.push(b);
            }
        } else {
            return Err("invalid deflate literal/length symbol".to_string());
        }
    }
}

/// Decompress a single RFC 1952 gzip member (stored, fixed Huffman, and dynamic Huffman)
/// with strict `max_out` zip-bomb protection and CRC32/ISIZE verification.
pub fn gzip_decompress(data: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    if data.len() < 18 {
        return Err("gzip stream too short".to_string());
    }
    if data[0] != 0x1f || data[1] != 0x8b || data[2] != 0x08 {
        return Err("invalid gzip header magic/method".to_string());
    }
    let flg = data[3];
    let mut pos = 10usize;
    if (flg & 0x04) != 0 {
        if pos + 2 > data.len() {
            return Err("truncated gzip FEXTRA".to_string());
        }
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    if (flg & 0x08) != 0 {
        let end = data[pos..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| "unterminated gzip FNAME".to_string())?;
        pos += end + 1;
    }
    if (flg & 0x10) != 0 {
        let end = data[pos..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| "unterminated gzip FCOMMENT".to_string())?;
        pos += end + 1;
    }
    if (flg & 0x02) != 0 {
        pos += 2;
    }
    if pos + 8 > data.len() {
        return Err("truncated gzip payload/trailer".to_string());
    }

    let deflate_slice = &data[pos..data.len() - 8];
    let trailer = &data[data.len() - 8..];
    let expected_crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    let expected_isize = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);

    let mut br = BitReader::new(deflate_slice);
    let mut out = Vec::new();
    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                let hdr = br.read_aligned_bytes(4)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err("invalid stored block LEN/NLEN".to_string());
                }
                if out.len().saturating_add(len) > max_out {
                    return Err("gzip payload exceeds max_out limit".to_string());
                }
                let block = br.read_aligned_bytes(len)?;
                out.extend_from_slice(&block);
            }
            1 => {
                let (lt, dt) = fixed_litlen_and_dist()?;
                decode_huffman_block(&mut br, &lt, &dt, &mut out, max_out)?;
            }
            2 => {
                let (lt, dt) = decode_dynamic_tables(&mut br)?;
                decode_huffman_block(&mut br, &lt, &dt, &mut out, max_out)?;
            }
            _ => return Err("invalid deflate block type 3".to_string()),
        }
        if bfinal != 0 {
            break;
        }
    }

    let actual_crc = crc32_ieee(&out);
    if actual_crc != expected_crc {
        return Err("gzip CRC32 mismatch".to_string());
    }
    if (out.len() as u32) != expected_isize {
        return Err("gzip ISIZE mismatch".to_string());
    }
    Ok(out)
}

#[derive(Clone, Debug, Default)]
struct ProviderStats {
    error_ema: f64,
    ttft_ema_ms: f64,
    cooldown_until_unix: u64,
}

/// 4. Strictly numeric per-provider rolling health/TTFT circuit-breaker & failover ranker.
#[derive(Default)]
pub struct ProviderHealthTracker {
    stats: Mutex<BTreeMap<String, ProviderStats>>,
}

impl ProviderHealthTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_success(&self, provider_id: &str, ttft_ms: f64) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.entry(provider_id.to_string()).or_default();
        st.error_ema *= 0.8;
        if ttft_ms.is_finite() && ttft_ms >= 0.0 {
            st.ttft_ema_ms = if st.ttft_ema_ms == 0.0 {
                ttft_ms
            } else {
                st.ttft_ema_ms * 0.7 + ttft_ms * 0.3
            };
        }
        st.cooldown_until_unix = 0;
    }

    pub fn record_failure(&self, provider_id: &str, now_unix: u64) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.entry(provider_id.to_string()).or_default();
        st.error_ema = (st.error_ema * 0.7 + 0.3).min(1.0);
        st.cooldown_until_unix = now_unix.saturating_add(PROVIDER_COOLDOWN_SECS);
    }

    /// Adaptive hold window for cold KV-prefix leader serialization, sized from rolling TTFT EMA
    /// (`1.15x`, clamped to `250..=4000 ms`).
    pub fn adaptive_prefix_hold_ms(&self, provider_id: Option<&str>, fallback_ms: u64) -> u64 {
        let map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let ema = if let Some(pid) = provider_id {
            map.get(pid).map_or(0.0, |s| s.ttft_ema_ms)
        } else if let Some(def) = map.get("default") {
            def.ttft_ema_ms
        } else {
            map.values().map(|s| s.ttft_ema_ms).fold(0.0f64, f64::max)
        };
        if ema > 0.0 && ema.is_finite() {
            ((ema * 1.15).round() as u64).clamp(250, 4_000)
        } else {
            fallback_ms.clamp(250, 4_000)
        }
    }

    /// Rank eligible ZDR providers: healthy (non-cooling) before cooling, then effective USD cost,
    /// breaking near-ties (`< $0.05/M`) by lower rolling TTFT EMA.
    pub fn rank_providers<'a>(
        &self,
        providers: &'a [UpstreamProviderEntry],
        cache_hit_ratio: f64,
        out_to_in_ratio: f64,
        require_zdr: bool,
        now_unix: u64,
    ) -> Vec<&'a UpstreamProviderEntry> {
        let h = cache_hit_ratio.clamp(0.0, 1.0);
        let r = if out_to_in_ratio.is_finite() && out_to_in_ratio >= 0.0 {
            out_to_in_ratio
        } else {
            0.0
        };
        let map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let mut ranked: Vec<(bool, f64, f64, &'a UpstreamProviderEntry)> = providers
            .iter()
            .filter(|p| {
                (!require_zdr || p.zdr_supported)
                    && p.input_usd_per_mtok.is_finite()
                    && p.cached_input_usd_per_mtok.is_finite()
                    && p.output_usd_per_mtok.is_finite()
                    && p.input_usd_per_mtok >= 0.0
                    && p.cached_input_usd_per_mtok >= 0.0
                    && p.output_usd_per_mtok >= 0.0
            })
            .map(|p| {
                let eff = (1.0 - h) * p.input_usd_per_mtok
                    + h * p.cached_input_usd_per_mtok
                    + r * p.output_usd_per_mtok;
                let st = map.get(&p.provider_id);
                let cooling = st.is_some_and(|s| s.cooldown_until_unix > now_unix);
                let ttft = st.map_or(0.0, |s| s.ttft_ema_ms);
                (cooling, eff, ttft, p)
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                if (a.1 - b.1).abs() < 0.05 {
                    a.2.total_cmp(&b.2)
                } else {
                    a.1.total_cmp(&b.1)
                }
            })
        });
        ranked.into_iter().map(|(_, _, _, p)| p).collect()
    }
}

/// 5. Metastable cluster-leader novelty scoring (`arXiv:2312.10794`).
///
/// Projects each turn onto a 64-dim unit sphere `S^{63}` using signed hashed identifier tokens,
/// computes pairwise log-scaled attention density `d_i = sum_j exp(beta * <x_i, x_j>)` with
/// `beta = ln(max(N, 2))`, and returns `1.0 / d_i`. Distinct cluster-leader turns score high
/// while dense duplicate distractor mass scores low and is evicted first.
pub fn cluster_leader_novelty_scores(texts: &[&str]) -> Vec<f32> {
    let n = texts.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![1.0];
    }
    const DIM: usize = 64;
    let mut vecs: Vec<[f32; DIM]> = Vec::with_capacity(n);
    for &text in texts {
        let mut v = [0.0f32; DIM];
        for tok in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| t.len() >= 3)
            .take(256)
        {
            let h = blake3::hash(tok.as_bytes());
            let b = h.as_bytes();
            let idx = (b[0] as usize) % DIM;
            let sign = if (b[1] & 1) == 0 { 1.0f32 } else { -1.0f32 };
            v[idx] += sign;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 1e-6 {
            for x in &mut v {
                *x /= norm;
            }
        }
        vecs.push(v);
    }

    let beta = (n.max(2) as f32).ln().max(1.0);
    let mut scores = Vec::with_capacity(n);
    for i in 0..n {
        let mut density = 0.0f32;
        for j in 0..n {
            let mut dot = 0.0f32;
            for d in 0..DIM {
                dot += vecs[i][d] * vecs[j][d];
            }
            density += (beta * dot).exp();
        }
        scores.push(if density > 0.0 { 1.0 / density } else { 0.0 });
    }
    scores
}

/// 6. Per-tenant sliding-window RPM/TPM rate limiter (strictly volatile RAM, 60s window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitConfig {
    pub default_rpm: u32,
    pub default_tpm: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            default_rpm: 120,
            default_tpm: 2_000_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitRejection {
    pub reason: &'static str,
    pub retry_after_secs: u64,
}

#[derive(Default)]
struct TenantWindow {
    reqs: VecDeque<u64>,
    tokens: VecDeque<(u64, u64)>,
}

impl TenantWindow {
    fn prune(&mut self, now_secs: u64) {
        while let Some(&ts) = self.reqs.front() {
            if now_secs.saturating_sub(ts) >= 60 {
                self.reqs.pop_front();
            } else {
                break;
            }
        }
        while let Some(&(ts, _)) = self.tokens.front() {
            if now_secs.saturating_sub(ts) >= 60 {
                self.tokens.pop_front();
            } else {
                break;
            }
        }
    }

    fn used_tokens(&self) -> u64 {
        self.tokens.iter().map(|(_, t)| *t).sum()
    }
}

pub struct TenantRateLimiter {
    config: RateLimitConfig,
    windows: Mutex<HashMap<String, TenantWindow>>,
}

impl Default for TenantRateLimiter {
    fn default() -> Self {
        Self::new(RateLimitConfig::default())
    }
}

impl TenantRateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        Self {
            config,
            windows: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> RateLimitConfig {
        self.config
    }

    /// Check RPM and TPM headroom for `tenant_id`; on success records the request timestamp.
    /// Call [`Self::record_actual_tokens`] after the response completes to charge exact tokens.
    pub fn check_and_record_request(
        &self,
        tenant_id: &str,
        est_tokens: u64,
        now_secs: u64,
    ) -> Result<(), RateLimitRejection> {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        let win = map.entry(tenant_id.to_string()).or_default();
        win.prune(now_secs);

        if self.config.default_rpm > 0 && win.reqs.len() >= self.config.default_rpm as usize {
            let oldest = win.reqs.front().copied().unwrap_or(now_secs);
            let retry = 60u64.saturating_sub(now_secs.saturating_sub(oldest)).max(1);
            return Err(RateLimitRejection {
                reason: "rate limit exceeded: requests per minute",
                retry_after_secs: retry,
            });
        }

        let used_tok = win.used_tokens();
        if self.config.default_tpm > 0 && used_tok.saturating_add(est_tokens) > self.config.default_tpm
        {
            let oldest = win
                .tokens
                .front()
                .map(|(ts, _)| *ts)
                .unwrap_or(now_secs);
            let retry = 60u64.saturating_sub(now_secs.saturating_sub(oldest)).max(1);
            return Err(RateLimitRejection {
                reason: "rate limit exceeded: tokens per minute",
                retry_after_secs: retry,
            });
        }

        win.reqs.push_back(now_secs);
        Ok(())
    }

    /// Record exact tokens consumed by a completed request inside the tenant's 60s window.
    pub fn record_actual_tokens(&self, tenant_id: &str, tokens: u64, now_secs: u64) {
        if tokens == 0 {
            return;
        }
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        let win = map.entry(tenant_id.to_string()).or_default();
        win.prune(now_secs);
        win.tokens.push_back((now_secs, tokens));
    }

    /// Cryptographically drop volatile rate-limit state for `tenant_id` (T5 delete hook).
    pub fn purge_tenant(&self, tenant_id: &str) {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(tenant_id);
    }
}

/// Estimate cumulative actual USD spend for a tenant from content-free counters only.
pub fn estimate_actual_usd(summary: &ZdrMeterSummary) -> f64 {
    let uncached = summary
        .prompt_tokens
        .saturating_sub(summary.cached_prompt_tokens);
    (uncached as f64 / 1_000_000.0) * REF_UNCACHED_USD_PER_MTOK
        + (summary.cached_prompt_tokens as f64 / 1_000_000.0) * REF_CACHED_USD_PER_MTOK
        + (summary.completion_tokens as f64 / 1_000_000.0) * REF_OUTPUT_USD_PER_MTOK
}

/// Enforce an optional per-request hard spend cap (`X-Agd-Max-Usd`).
/// Returns `Err((spent_usd, max_usd))` when `spent_usd >= max_usd`.
pub fn check_spend_cap(summary: &ZdrMeterSummary, max_usd: f64) -> Result<(), (f64, f64)> {
    if !max_usd.is_finite() || max_usd < 0.0 {
        return Ok(());
    }
    let spent = estimate_actual_usd(summary);
    if spent >= max_usd {
        Err((spent, max_usd))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tight_output_controls_cap_concise_code_requests_without_shrinking_small_caps() {
        let mut req = json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "Write def add(a, b) code only" }]
        });
        assert!(apply_tight_output_controls(
            &mut req,
            UsageDialect::OpenAi,
            ReasoningBand::Low
        ));
        assert_eq!(req["max_tokens"], 256);
        assert!(req["stop"].is_array());

        let mut small = json!({
            "max_tokens": 96,
            "messages": [{ "role": "user", "content": "Return JSON only" }]
        });
        apply_tight_output_controls(&mut small, UsageDialect::OpenAi, ReasoningBand::Minimal);
        assert_eq!(small["max_tokens"], 96);
    }

    #[tokio::test]
    async fn singleflight_coalesces_and_idempotency_purges_per_tenant() {
        let pool = Arc::new(CoalesceAndIdempotencyPool::new());
        let key = CoalesceAndIdempotencyPool::hash_request_key("/v1/chat/completions", b"hello");
        let leader = pool.begin_singleflight("t1", key);
        let follower = pool.begin_singleflight("t1", key);
        let (guard, mut rx) = match (leader, follower) {
            (SingleflightRole::Leader(g), SingleflightRole::Follower(r)) => (g, r),
            _ => panic!("expected leader + follower"),
        };
        let outcome = Arc::new(CachedProxyOutcome {
            status: 200,
            content_type: "application/json".to_string(),
            body: Zeroizing::new(br#"{"ok":true}"#.to_vec()),
            route: "fast".to_string(),
            selected_model: "m".to_string(),
            zero_token_hit: false,
            truncation_escalated: false,
            prompt_tokens: 10,
            cached_prompt_tokens: 5,
            completion_tokens: 2,
            tokens_saved: 40,
        });
        guard.publish(Arc::clone(&outcome));
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().as_ref().unwrap().status, 200);

        pool.put_idempotent("t1", "ik-1", outcome, 1_000);
        assert!(pool.get_idempotent("t1", "ik-1", 1_010).is_some());
        assert!(pool.get_idempotent("t1", "ik-1", 1_040).is_none());

        pool.put_idempotent(
            "t1",
            "ik-2",
            Arc::new(CachedProxyOutcome {
                status: 200,
                content_type: "application/json".to_string(),
                body: Zeroizing::new(b"{}".to_vec()),
                route: "fast".to_string(),
                selected_model: "m".to_string(),
                zero_token_hit: false,
                truncation_escalated: false,
                prompt_tokens: 0,
                cached_prompt_tokens: 0,
                completion_tokens: 0,
                tokens_saved: 0,
            }),
            1_000,
        );
        pool.purge_tenant("t1");
        assert!(pool.get_idempotent("t1", "ik-2", 1_005).is_none());
    }

    #[test]
    fn pure_rust_gzip_lz77_fixed_huffman_ratios_and_python_parity() {
        let empty = b"";
        assert_eq!(gzip_decompress(&gzip_compress(empty), 1024).unwrap(), empty);

        let tiny = b"hi";
        assert_eq!(gzip_decompress(&gzip_compress(tiny), 1024).unwrap(), tiny);

        let rep_json =
            r#"{"role":"tool","name":"read_file","content":"pub fn alpha_beta(x: i32) -> i32 { x + 1 }\n"}"#
                .repeat(60);
        let compressed = gzip_compress(rep_json.as_bytes());
        assert!(
            compressed.len() * 3 <= rep_json.len(),
            "expected >= 3x compression on repetitive JSON, got {} -> {}",
            rep_json.len(),
            compressed.len()
        );
        assert_eq!(
            gzip_decompress(&compressed, 1024 * 1024).unwrap(),
            rep_json.as_bytes()
        );

        // >64 KiB payload (exceeds single stored block & exercises 32 KiB LZ77 sliding window).
        let big_payload = format!(
            "{}\n{}",
            "{\"event\":\"log\",\"message\":\"repeated compiler diagnostic line for gzip\"}\n"
                .repeat(1000),
            (0..256).map(|i| (i as u8) as char).collect::<String>()
        );
        let big_gz = gzip_compress(big_payload.as_bytes());
        assert!(big_payload.len() > 65_536);
        assert!(big_gz.len() * 3 <= big_payload.len());
        assert_eq!(
            gzip_decompress(&big_gz, 4 * 1024 * 1024).unwrap(),
            big_payload.as_bytes()
        );

        // Verify parity with Python stdlib gzip (both directions).
        let out = std::process::Command::new("python3")
            .args([
                "-c",
                "import gzip,sys; sys.stdout.buffer.write(gzip.decompress(sys.stdin.buffer.read()))",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn();
        if let Ok(mut child) = out {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(&big_gz).unwrap();
            let res = child.wait_with_output().unwrap();
            assert!(res.status.success(), "python3 gzip.decompress failed");
            assert_eq!(res.stdout, big_payload.as_bytes());
        }

        let out_dyn = std::process::Command::new("python3")
            .args([
                "-c",
                "import gzip,sys; sys.stdout.buffer.write(gzip.compress(sys.stdin.buffer.read()))",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn();
        if let Ok(mut child) = out_dyn {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(rep_json.as_bytes())
                .unwrap();
            let res = child.wait_with_output().unwrap();
            if res.status.success() {
                assert_eq!(
                    gzip_decompress(&res.stdout, 1024 * 1024).unwrap(),
                    rep_json.as_bytes()
                );
            }
        }
    }

    #[test]
    fn rate_limiter_enforces_rpm_tpm_window_purge_and_spend_cap() {
        let rl = TenantRateLimiter::new(RateLimitConfig {
            default_rpm: 2,
            default_tpm: 100,
        });
        assert!(rl.check_and_record_request("t1", 40, 1_000).is_ok());
        rl.record_actual_tokens("t1", 60, 1_000);
        assert!(rl.check_and_record_request("t1", 30, 1_010).is_ok());
        rl.record_actual_tokens("t1", 30, 1_010);
        // 3rd request inside 60s window hits RPM.
        let rej_rpm = rl.check_and_record_request("t1", 1, 1_020).unwrap_err();
        assert!(rej_rpm.retry_after_secs >= 1);
        assert!(rej_rpm.reason.contains("requests"));
        // After 60s, window expires and tenant is allowed again.
        assert!(rl.check_and_record_request("t1", 10, 1_061).is_ok());

        // Check TPM rejection independently (existing 70 tokens + est 40 > 100).
        let rl_tpm = TenantRateLimiter::new(RateLimitConfig {
            default_rpm: 10,
            default_tpm: 100,
        });
        assert!(rl_tpm.check_and_record_request("t1", 40, 1_000).is_ok());
        rl_tpm.record_actual_tokens("t1", 70, 1_000);
        let rej_tpm = rl_tpm.check_and_record_request("t1", 40, 1_010).unwrap_err();
        assert!(rej_tpm.reason.contains("tokens"));
        // Other tenant unaffected.
        assert!(rl_tpm.check_and_record_request("t2", 50, 1_010).is_ok());
        // T5 purge clears tenant window.
        rl_tpm.purge_tenant("t1");
        assert!(rl_tpm.check_and_record_request("t1", 90, 1_011).is_ok());

        // Spend cap check.
        let s = ZdrMeterSummary {
            requests_total: 10,
            prompt_tokens: 1_000_000,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            ..ZdrMeterSummary::default()
        };
        assert!(check_spend_cap(&s, 5.0).is_ok());
        let (spent, cap) = check_spend_cap(&s, 2.5).unwrap_err();
        assert!((spent - 3.0).abs() < 1e-6);
        assert!((cap - 2.5).abs() < 1e-6);
    }

    #[test]
    fn provider_health_tracker_demotes_cooling_provider_and_cluster_novelty_isolates_leader() {
        let tracker = ProviderHealthTracker::new();
        tracker.record_failure("p-cheap", 100);
        tracker.record_success("p-backup", 40.0);
        let providers = [
            UpstreamProviderEntry {
                provider_id: "p-cheap".to_string(),
                endpoint_url: "https://cheap.example.com/v1/chat/completions".to_string(),
                api_key: None,
                input_usd_per_mtok: 1.0,
                cached_input_usd_per_mtok: 0.1,
                output_usd_per_mtok: 4.0,
                zdr_supported: true,
            },
            UpstreamProviderEntry {
                provider_id: "p-backup".to_string(),
                endpoint_url: "https://backup.example.com/v1/chat/completions".to_string(),
                api_key: None,
                input_usd_per_mtok: 2.0,
                cached_input_usd_per_mtok: 0.2,
                output_usd_per_mtok: 8.0,
                zdr_supported: true,
            },
        ];
        let ranked = tracker.rank_providers(&providers, 0.5, 0.05, true, 110);
        assert_eq!(ranked[0].provider_id, "p-backup");
        let recovered = tracker.rank_providers(&providers, 0.5, 0.05, true, 140);
        assert_eq!(recovered[0].provider_id, "p-cheap");

        let scores = cluster_leader_novelty_scores(&[
            "Compiling dep alpha beta gamma delta",
            "Compiling dep alpha beta gamma delta",
            "Compiling dep alpha beta gamma delta",
            "unique_bug_symbol parse_listen_port mismatch",
        ]);
        assert!(
            scores[3] > scores[0],
            "expected unique leader turn to outscore dense duplicates: {scores:?}"
        );
    }
}
