//! Prefix stability of the model calls of one run, seen from the final request body.
//!
//! [`RecordingTransport`] wraps the transport of a run (the real curl one, or a scripted one),
//! splits every request that offers tools into ordered segments (parameters, one per tool, one
//! per system block, one per message content block), hashes them and compares each request with
//! the previous one of the run. Nothing but hashes, labels, counts and times is kept: no body, no
//! header, no key. Eval only; the daemon and arm B know nothing about it.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use agd_providers::types::ProviderFuture;
use agd_providers::{BoxByteStream, HttpRequest, HttpTransport};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A provider's cache only looks back this many content blocks from a breakpoint.
pub const CACHE_LOOKBACK_BLOCKS: usize = 20;

/// How one call's request relates to the previous call's of the same run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixInfo {
    /// Leading segments identical to the previous request's.
    pub stable_segments: usize,
    pub total_segments: usize,
    /// Label of the first segment that differs (`params`, `tools[7]:shard_write`, `system[1]`,
    /// `msg[12].tool_result`, `truncated`); `None` when the request only appends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_changed: Option<String>,
    /// The previous request is an exact prefix of this one (cache_control markers ignored).
    pub appended_only: bool,
    /// Segment positions carrying a cache_control marker.
    pub breakpoints: Vec<usize>,
    /// Milliseconds since the previous call's request was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_ms: Option<u64>,
    /// Smallest distance in segments from a breakpoint of this request back to a breakpoint of
    /// the previous one that is still in the stable prefix; above [`CACHE_LOOKBACK_BLOCKS`] (or
    /// `None`) a lookback cache cannot find the previous entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookback_blocks: Option<usize>,
}

/// A request as ordered `(label, hash)` segments and the positions of its breakpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segments {
    pub items: Vec<(String, u64)>,
    pub breakpoints: Vec<usize>,
}

fn hash_of(v: &Value) -> u64 {
    let h = blake3::hash(v.to_string().as_bytes());
    u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap_or([0; 8]))
}

impl Segments {
    fn push(&mut self, label: String, v: &Value) {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut()
            && o.remove("cache_control").is_some()
        {
            self.breakpoints.push(self.items.len());
        }
        self.items.push((label, hash_of(&v)));
    }

    /// Split an Anthropic-dialect request body.
    pub fn from_body(body: &Value) -> Self {
        let mut s = Segments { items: Vec::new(), breakpoints: Vec::new() };
        if let Some(o) = body.as_object() {
            let params: serde_json::Map<String, Value> = o
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "tools" | "system" | "messages" | "max_tokens" | "temperature" | "stream"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            s.push("params".into(), &Value::Object(params));
        }
        for (i, t) in body["tools"].as_array().into_iter().flatten().enumerate() {
            s.push(format!("tools[{i}]:{}", t["name"].as_str().unwrap_or("?")), t);
        }
        match &body["system"] {
            Value::Array(a) => {
                for (i, b) in a.iter().enumerate() {
                    s.push(format!("system[{i}]"), b);
                }
            }
            Value::Null => {}
            other => s.push("system".into(), other),
        }
        for (j, m) in body["messages"].as_array().into_iter().flatten().enumerate() {
            match &m["content"] {
                Value::Array(a) => {
                    for b in a {
                        s.push(format!("msg[{j}].{}", b["type"].as_str().unwrap_or("?")), b);
                    }
                }
                other => s.push(format!("msg[{j}].{}", m["role"].as_str().unwrap_or("?")), other),
            }
        }
        s
    }
}

/// Compare a request with the previous one of the run.
pub fn compare(prev: Option<&Segments>, cur: &Segments, gap_ms: Option<u64>) -> PrefixInfo {
    let total = cur.items.len();
    let mut info = PrefixInfo {
        stable_segments: 0,
        total_segments: total,
        first_changed: None,
        appended_only: true,
        breakpoints: cur.breakpoints.clone(),
        gap_ms,
        lookback_blocks: None,
    };
    let Some(prev) = prev else { return info };
    let stable = prev.items.iter().zip(&cur.items).take_while(|(a, b)| a.1 == b.1).count();
    info.stable_segments = stable;
    info.appended_only = stable == prev.items.len();
    if !info.appended_only {
        info.first_changed = Some(cur.items.get(stable).map_or_else(|| "truncated".to_string(), |s| s.0.clone()));
    }
    info.lookback_blocks = cur
        .breakpoints
        .iter()
        .flat_map(|&b| prev.breakpoints.iter().filter(move |&&p| p < stable && p <= b).map(move |&p| b - p))
        .min();
    info
}

/// A transport that records the prefix stability of the requests that offer tools (the model
/// calls of the run; side calls without tools are passed on unrecorded).
pub struct RecordingTransport {
    inner: Arc<dyn HttpTransport>,
    log: Mutex<Vec<(Instant, Segments)>>,
}

impl RecordingTransport {
    pub fn new(inner: Arc<dyn HttpTransport>) -> Arc<Self> {
        Arc::new(Self { inner, log: Mutex::new(Vec::new()) })
    }

    /// One record per recorded request, oldest first.
    pub fn infos(&self) -> Vec<PrefixInfo> {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        (0..log.len())
            .map(|i| {
                let gap = i.checked_sub(1).map(|p| u64::try_from(log[i].0.duration_since(log[p].0).as_millis()).unwrap_or(u64::MAX));
                compare(i.checked_sub(1).map(|p| &log[p].1), &log[i].1, gap)
            })
            .collect()
    }
}

impl HttpTransport for RecordingTransport {
    fn post_stream<'a>(&'a self, req: HttpRequest) -> ProviderFuture<'a, agd_providers::Result<BoxByteStream>> {
        if let Ok(body) = serde_json::from_slice::<Value>(&req.body)
            && body["tools"].as_array().is_some_and(|t| !t.is_empty())
        {
            self.log.lock().unwrap_or_else(|e| e.into_inner()).push((Instant::now(), Segments::from_body(&body)));
        }
        self.inner.post_stream(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(tools: &[&str], sys: &str, msgs: &[&str], bp: Option<usize>) -> Value {
        let tools: Vec<Value> = tools.iter().map(|n| json!({"name": n, "description": "d", "input_schema": {}})).collect();
        let messages: Vec<Value> = msgs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut b = json!({"type": "text", "text": t});
                if bp == Some(i) {
                    b["cache_control"] = json!({"type": "ephemeral"});
                }
                json!({"role": "user", "content": [b]})
            })
            .collect();
        json!({"model": "m", "max_tokens": 10, "tools": tools, "system": [{"type": "text", "text": sys, "cache_control": {"type": "ephemeral"}}], "messages": messages})
    }

    fn info(prev: &Value, cur: &Value) -> PrefixInfo {
        compare(Some(&Segments::from_body(prev)), &Segments::from_body(cur), Some(5))
    }

    #[test]
    fn append_only_ignores_the_moving_breakpoint() {
        let a = body(&["x", "y"], "s", &["u1", "u2"], Some(1));
        let b = body(&["x", "y"], "s", &["u1", "u2", "u3", "u4"], Some(3));
        let i = info(&a, &b);
        assert!(i.appended_only && i.first_changed.is_none());
        assert_eq!((i.stable_segments, i.total_segments), (6, 8));
        assert_eq!(i.breakpoints, vec![3, 7]);
        assert_eq!(i.lookback_blocks, Some(0));
        assert_eq!(i.gap_ms, Some(5));
        let first = compare(None, &Segments::from_body(&a), None);
        assert!(first.appended_only && first.stable_segments == 0 && first.gap_ms.is_none());
    }

    #[test]
    fn a_changed_middle_segment_is_named() {
        let a = body(&["x", "y"], "s", &["u1", "u2", "u3"], None);
        let b = body(&["x", "y"], "s", &["u1", "CHANGED", "u3", "u4"], None);
        let i = info(&a, &b);
        assert!(!i.appended_only);
        assert_eq!(i.first_changed.as_deref(), Some("msg[1].text"));
        assert_eq!(i.stable_segments, 5);
        let short = body(&["x", "y"], "s", &["u1"], None);
        let t = info(&a, &short);
        assert!(!t.appended_only && t.first_changed.as_deref() == Some("truncated"));
    }

    #[test]
    fn a_changed_tool_list_is_named() {
        let a = body(&["x", "y"], "s", &["u1"], None);
        let swapped = body(&["x", "z"], "s", &["u1"], None);
        assert_eq!(info(&a, &swapped).first_changed.as_deref(), Some("tools[1]:z"));
        let grown = body(&["x", "y", "z"], "s", &["u1"], None);
        let i = info(&a, &grown);
        assert!(!i.appended_only);
        assert_eq!(i.first_changed.as_deref(), Some("tools[2]:z"));
        let sys = body(&["x", "y"], "s2", &["u1"], None);
        assert_eq!(info(&a, &sys).first_changed.as_deref(), Some("system[0]"));
    }
}
