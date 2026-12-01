//! 3-tier precision secret redactor (`ARCHITECTURE.md` §8.2).
//!
//! Designed for zero false-positive corruption on BLAKE3/SHA-256 digests,
//! git commit SHAs, UUIDs, `Cargo.lock` checksums, and normal code identifiers.

use std::fmt;
use std::sync::{Arc, RwLock};

use aho_corasick::{AhoCorasick, MatchKind};
use serde::{Deserialize, Serialize};

/// Output returned by [`SecretRedactor::redact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionResult {
    pub text: String,
    pub count: usize,
    pub kinds: Vec<String>,
}

#[derive(Debug, Clone)]
struct Span {
    start: usize,
    end: usize,
    kind: &'static str,
    priority: u8,
}

/// 3-tier precision secret redactor:
/// 1. Known structured token prefixes, PEM private key blocks, Bearer headers, URL credentials
/// 2. Exact-match Aho-Corasick over daemon-held secrets (`len >= 8` chars)
/// 3. Context-gated high-entropy values immediately following credential keys (`=`, `:`),
///    explicitly excluding hex hashes (`[0-9a-fA-F]{32,128}`), UUIDs, prefixed digests,
///    and `checksum = "..."` lines.
///
/// Clones share one set of known secrets: a secret added through [`SecretRedactor::add_secret`]
/// on any clone is seen at once by every other clone (the engine, the tool dispatcher, the event
/// stream and the status publisher each hold one).
#[derive(Clone, Default)]
pub struct SecretRedactor {
    known: Arc<RwLock<KnownSecrets>>,
}

#[derive(Default)]
struct KnownSecrets {
    secrets: Vec<String>,
    matcher: Option<AhoCorasick>,
}

impl fmt::Debug for SecretRedactor {
    /// Never prints the known secrets, only how many there are.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self
            .known
            .read()
            .map(|k| k.secrets.len())
            .unwrap_or_else(|e| e.into_inner().secrets.len());
        f.debug_struct("SecretRedactor").field("known_secrets", &n).finish()
    }
}

impl KnownSecrets {
    fn build(mut secrets: Vec<String>) -> Self {
        secrets.retain(|s| s.chars().count() >= 8);
        secrets.sort_unstable();
        secrets.dedup();
        let matcher = if secrets.is_empty() {
            None
        } else {
            AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&secrets)
                .ok()
        };
        Self { secrets, matcher }
    }
}

const CONTEXT_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "secret",
    "token",
    "password",
    "passwd",
    "private_key",
    "access_key",
    "client_secret",
];

impl SecretRedactor {
    /// Builds a `SecretRedactor` with exact-match Tier 2 scanning for `known_secrets`
    /// (filtering out empty strings and strings shorter than 8 characters).
    pub fn new(known_secrets: &[String]) -> Self {
        Self {
            known: Arc::new(RwLock::new(KnownSecrets::build(known_secrets.to_vec()))),
        }
    }

    /// Register one more exact-match secret (ignored when shorter than 8 characters). Takes
    /// effect for every clone of this redactor before this call returns.
    pub fn add_secret(&self, secret: &str) {
        let mut known = self.known.write().unwrap_or_else(|e| e.into_inner());
        if secret.chars().count() < 8 || known.secrets.iter().any(|s| s == secret) {
            return;
        }
        let mut all = std::mem::take(&mut known.secrets);
        all.push(secret.to_string());
        *known = KnownSecrets::build(all);
    }

    /// Redacts sensitive material across all 3 tiers without overlapping or double-redacting.
    pub fn redact(&self, input: &str) -> RedactionResult {
        if input.is_empty() {
            return RedactionResult {
                text: String::new(),
                count: 0,
                kinds: Vec::new(),
            };
        }

        let mut spans = Vec::new();
        collect_tier1_spans(input, &mut spans);
        if let Some(matcher) = &self.known.read().unwrap_or_else(|e| e.into_inner()).matcher {
            collect_tier2_spans(input, matcher, &mut spans);
        }
        collect_tier3_spans(input, &mut spans);

        if spans.is_empty() {
            return RedactionResult {
                text: input.to_string(),
                count: 0,
                kinds: Vec::new(),
            };
        }

        let resolved = resolve_overlaps(spans);
        let mut out = String::with_capacity(input.len());
        let mut kinds = Vec::new();
        let mut cursor = 0;

        for span in &resolved {
            out.push_str(&input[cursor..span.start]);
            out.push_str("[REDACTED:");
            out.push_str(span.kind);
            out.push(']');
            cursor = span.end;

            let kind_str = span.kind.to_string();
            if !kinds.contains(&kind_str) {
                kinds.push(kind_str);
            }
        }
        out.push_str(&input[cursor..]);

        RedactionResult {
            text: out,
            count: resolved.len(),
            kinds,
        }
    }
}

fn resolve_overlaps(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| b.end.cmp(&a.end))
            .then_with(|| b.priority.cmp(&a.priority))
    });

    let mut chosen: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.start >= span.end {
            continue;
        }
        if let Some(last) = chosen.last_mut()
            && span.start < last.end
        {
            if span.end > last.end {
                last.end = span.end;
                if span.priority > last.priority {
                    last.kind = span.kind;
                    last.priority = span.priority;
                }
            }
            continue;
        }
        chosen.push(span);
    }
    chosen
}

fn collect_tier1_spans(input: &str, spans: &mut Vec<Span>) {
    collect_pem_blocks(input, spans);
    collect_bearer_tokens(input, spans);
    collect_url_credentials(input, spans);
    collect_prefixed_tokens(input, spans);
}

fn collect_pem_blocks(input: &str, spans: &mut Vec<Span>) {
    let mut search_from = 0;
    while let Some(rel_start) = input[search_from..].find("-----BEGIN ") {
        let start = search_from + rel_start;
        let header_search_start = start + "-----BEGIN ".len();
        let Some(rel_header_end) = input[header_search_start..].find("PRIVATE KEY-----") else {
            search_from = header_search_start;
            continue;
        };
        // Ensure the header line itself doesn't span across newlines.
        let label_end = header_search_start + rel_header_end;
        if input[header_search_start..label_end].contains('\n') || label_end - start > 96 {
            search_from = header_search_start;
            continue;
        }

        let body_start = label_end + "PRIVATE KEY-----".len();
        if let Some(rel_footer) = input[body_start..].find("-----END ") {
            let footer_start = body_start + rel_footer;
            let footer_label_start = footer_start + "-----END ".len();
            if let Some(rel_footer_end) = input[footer_label_start..].find("PRIVATE KEY-----") {
                let footer_label_end = footer_label_start + rel_footer_end;
                if !input[footer_label_start..footer_label_end].contains('\n') {
                    let end = footer_label_end + "PRIVATE KEY-----".len();
                    spans.push(Span {
                        start,
                        end,
                        kind: "pem_private_key",
                        priority: 3,
                    });
                    search_from = end;
                    continue;
                }
            }
        }
        search_from = body_start;
    }
}

fn collect_bearer_tokens(input: &str, spans: &mut Vec<Span>) {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let mut search_from = 0;

    while let Some(rel_idx) = lower[search_from..].find("authorization:") {
        let idx = search_from + rel_idx;
        // Require word boundary before "authorization:"
        if idx > 0 && is_ident_byte(bytes[idx - 1]) {
            search_from = idx + "authorization:".len();
            continue;
        }

        let mut pos = idx + "authorization:".len();
        while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
            pos += 1;
        }
        if lower[pos..].starts_with("bearer") {
            let after_bearer = pos + "bearer".len();
            if after_bearer < bytes.len()
                && (bytes[after_bearer] == b' ' || bytes[after_bearer] == b'\t')
            {
                let mut tok_start = after_bearer;
                while tok_start < bytes.len()
                    && (bytes[tok_start] == b' ' || bytes[tok_start] == b'\t')
                {
                    tok_start += 1;
                }
                let mut tok_end = tok_start;
                while tok_end < bytes.len() && is_bearer_token_byte(bytes[tok_end]) {
                    tok_end += 1;
                }
                if tok_end - tok_start >= 8 {
                    spans.push(Span {
                        start: tok_start,
                        end: tok_end,
                        kind: "bearer_token",
                        priority: 2,
                    });
                }
                search_from = tok_end.max(after_bearer);
                continue;
            }
        }
        search_from = pos;
    }
}

fn collect_url_credentials(input: &str, spans: &mut Vec<Span>) {
    let bytes = input.as_bytes();
    let mut search_from = 0;

    while let Some(rel_idx) = input[search_from..].find("://") {
        let sep_idx = search_from + rel_idx;
        search_from = sep_idx + 3;

        // Validate URL scheme immediately preceding "://"
        let mut scheme_start = sep_idx;
        while scheme_start > 0 && is_scheme_byte(bytes[scheme_start - 1]) {
            scheme_start -= 1;
        }
        if scheme_start == sep_idx || !bytes[scheme_start].is_ascii_alphabetic() {
            continue;
        }

        let auth_start = sep_idx + 3;
        let mut auth_end = auth_start;
        while auth_end < bytes.len() && !is_authority_terminator(bytes[auth_end]) {
            auth_end += 1;
        }

        let authority = &input[auth_start..auth_end];
        if let Some(rel_at) = authority.rfind('@') {
            let userinfo = &authority[..rel_at];
            if let Some(colon_pos) = userinfo.find(':') {
                let user = &userinfo[..colon_pos];
                let pass = &userinfo[colon_pos + 1..];
                if !user.is_empty() && !pass.is_empty() {
                    spans.push(Span {
                        start: auth_start,
                        end: auth_start + rel_at,
                        kind: "url_credential",
                        priority: 3,
                    });
                }
            }
        }
    }
}

fn collect_prefixed_tokens(input: &str, spans: &mut Vec<Span>) {
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if !bytes[i].is_ascii() || !input.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let at_boundary = i == 0 || !is_ident_byte(bytes[i - 1]);
        if !at_boundary {
            i += 1;
            continue;
        }

        let rest = &input[i..];

        if rest.starts_with("sk-ant-") {
            let end = scan_token_end(bytes, i + "sk-ant-".len(), is_token_byte);
            if end - i >= 20 {
                spans.push(Span {
                    start: i,
                    end,
                    kind: "anthropic_key",
                    priority: 3,
                });
                i = end;
                continue;
            }
        } else if rest.starts_with("sk-proj-") {
            let end = scan_token_end(bytes, i + "sk-proj-".len(), is_token_byte);
            if end - i >= 24 {
                spans.push(Span {
                    start: i,
                    end,
                    kind: "openai_key",
                    priority: 3,
                });
                i = end;
                continue;
            }
        } else if rest.starts_with("sk-") {
            let end = scan_token_end(bytes, i + "sk-".len(), is_token_byte);
            if end - i >= 24 {
                spans.push(Span {
                    start: i,
                    end,
                    kind: "api_key_sk",
                    priority: 2,
                });
                i = end;
                continue;
            }
        } else if rest.starts_with("github_pat_") {
            let end = scan_token_end(bytes, i + "github_pat_".len(), is_alnum_or_underscore);
            if end - i >= 27 {
                spans.push(Span {
                    start: i,
                    end,
                    kind: "github_pat",
                    priority: 3,
                });
                i = end;
                continue;
            }
        } else if rest.starts_with("ghp_") || rest.starts_with("gho_") || rest.starts_with("ghu_")
        {
            let end = scan_token_end(bytes, i + 4, is_alnum_or_underscore);
            if end - i >= 20 {
                spans.push(Span {
                    start: i,
                    end,
                    kind: "github_token",
                    priority: 3,
                });
                i = end;
                continue;
            }
        } else if rest.starts_with("AKIA") && bytes.len() >= i + 20 {
            let candidate = &bytes[i + 4..i + 20];
            let next_ok = bytes.len() == i + 20 || !is_ident_byte(bytes[i + 20]);
            if next_ok
                && candidate
                    .iter()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
            {
                spans.push(Span {
                    start: i,
                    end: i + 20,
                    kind: "aws_access_key",
                    priority: 3,
                });
                i += 20;
                continue;
            }
        } else if rest.starts_with("AIza") {
            let end = scan_token_end(bytes, i + 4, is_token_byte);
            if end - i >= 34 {
                spans.push(Span {
                    start: i,
                    end,
                    kind: "google_api_key",
                    priority: 3,
                });
                i = end;
                continue;
            }
        } else if rest.starts_with("xoxb-")
            || rest.starts_with("xoxa-")
            || rest.starts_with("xoxp-")
            || rest.starts_with("xoxr-")
            || rest.starts_with("xoxs-")
        {
            let end = scan_token_end(bytes, i + 5, is_token_byte);
            if end - i >= 17 {
                spans.push(Span {
                    start: i,
                    end,
                    kind: "slack_token",
                    priority: 3,
                });
                i = end;
                continue;
            }
        }

        i += 1;
    }
}

fn collect_tier2_spans(input: &str, matcher: &AhoCorasick, spans: &mut Vec<Span>) {
    for mat in matcher.find_iter(input) {
        spans.push(Span {
            start: mat.start(),
            end: mat.end(),
            kind: "known_secret",
            priority: 4,
        });
    }
}

fn collect_tier3_spans(input: &str, spans: &mut Vec<Span>) {
    let mut line_offset = 0;
    for raw_line in input.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);

        if !is_checksum_line(line) {
            scan_line_for_context_secrets(line, line_offset, spans);
        }

        line_offset += raw_line.len();
    }
}

fn is_checksum_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("checksum") {
        let after = rest.trim_start();
        return after.starts_with('=') || after.starts_with(':');
    }
    false
}

fn scan_line_for_context_secrets(line: &str, base_offset: usize, spans: &mut Vec<Span>) {
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Skip until an identifier start (optionally preceded by a quote)
        if !is_key_byte(bytes[i]) {
            i += 1;
            continue;
        }

        let key_start = i;
        while i < bytes.len() && is_key_byte(bytes[i]) {
            i += 1;
        }
        let key_end = i;
        let key = &line[key_start..key_end];
        if !matches_context_key(key) {
            continue;
        }

        // Skip optional closing quote around JSON/TOML key
        let mut sep = key_end;
        if sep < bytes.len() && (bytes[sep] == b'"' || bytes[sep] == b'\'') {
            sep += 1;
        }
        while sep < bytes.len() && (bytes[sep] == b' ' || bytes[sep] == b'\t') {
            sep += 1;
        }
        if sep >= bytes.len() || (bytes[sep] != b'=' && bytes[sep] != b':') {
            continue;
        }
        sep += 1;
        while sep < bytes.len() && (bytes[sep] == b' ' || bytes[sep] == b'\t') {
            sep += 1;
        }
        if sep >= bytes.len() {
            continue;
        }

        let (val_start, val_end) = if bytes[sep] == b'"' || bytes[sep] == b'\'' {
            let quote = bytes[sep] as char;
            let inner_start = sep + 1;
            let mut inner_end = inner_start;
            let mut escaped = false;
            for (rel_idx, ch) in line[inner_start..].char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == quote {
                    inner_end = inner_start + rel_idx;
                    break;
                }
            }
            if inner_end <= inner_start {
                continue;
            }
            (inner_start, inner_end)
        } else {
            let mut end = sep;
            for (rel_idx, ch) in line[sep..].char_indices() {
                if ch.is_whitespace() || matches!(ch, ',' | ';' | ')' | ']' | '}' | '"' | '\'') {
                    break;
                }
                end = sep + rel_idx + ch.len_utf8();
            }
            (sep, end)
        };

        let val = &line[val_start..val_end];
        if should_redact_context_value(val) {
            spans.push(Span {
                start: base_offset + val_start,
                end: base_offset + val_end,
                kind: "high_entropy",
                priority: 1,
            });
        }
        i = val_end;
    }
}

fn matches_context_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    CONTEXT_KEYS.iter().any(|ctx| {
        lower == *ctx
            || lower.ends_with(&format!("_{ctx}"))
            || lower.ends_with(&format!("-{ctx}"))
            || lower.ends_with(&format!(".{ctx}"))
    })
}

fn should_redact_context_value(val: &str) -> bool {
    if val.chars().count() < 20 {
        return false;
    }
    if is_excluded_digest_or_id(val) {
        return false;
    }
    shannon_entropy(val) >= 3.8
}

/// Excludes pure hex digests (`[0-9a-fA-F]{32,128}`), UUIDs (`8-4-4-4-12`),
/// and prefixed digests (`sha256-`, `sha512-`, `blake3:`, `git:`).
fn is_excluded_digest_or_id(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    if lower.starts_with("sha256-")
        || lower.starts_with("sha256:")
        || lower.starts_with("sha512-")
        || lower.starts_with("sha512:")
        || lower.starts_with("blake3:")
        || lower.starts_with("blake3-")
        || lower.starts_with("git:")
    {
        return true;
    }

    if (32..=128).contains(&val.len()) && val.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }

    is_uuid(val)
}

fn is_uuid(val: &str) -> bool {
    let b = val.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, byte) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Computes Shannon entropy in bits per character.
pub fn shannon_entropy(s: &str) -> f64 {
    let len = s.chars().count();
    if len == 0 {
        return 0.0;
    }
    let mut counts = std::collections::HashMap::<char, usize>::new();
    for ch in s.chars() {
        *counts.entry(ch).or_insert(0) += 1;
    }
    let total = len as f64;
    let mut entropy = 0.0;
    for count in counts.into_values() {
        let p = (count as f64) / total;
        entropy -= p * p.log2();
    }
    entropy
}

fn scan_token_end(bytes: &[u8], start: usize, pred: fn(u8) -> bool) -> usize {
    let mut end = start;
    while end < bytes.len() && pred(bytes[end]) {
        end += 1;
    }
    end
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_alnum_or_underscore(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_bearer_token_byte(b: u8) -> bool {
    b.is_ascii_graphic()
        && !matches!(
            b,
            b'"' | b'\'' | b'`' | b')' | b']' | b'}' | b',' | b';'
        )
}

fn is_scheme_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')
}

fn is_authority_terminator(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'#' | b'"' | b'\'' | b')' | b']' | b'>')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_secret_is_seen_by_every_clone_and_never_printed() {
        let a = SecretRedactor::new(&[]);
        let b = a.clone();
        let key = "plainkeyvalue-zz81";
        assert_eq!(b.redact(&format!("x {key} y")).count, 0);
        a.add_secret(key);
        a.add_secret(key);
        a.add_secret("short");
        let out = b.redact(&format!("x {key} y"));
        assert_eq!(out.count, 1, "{out:?}");
        assert!(!out.text.contains(key));
        assert!(!format!("{a:?}").contains(key));
        assert!(format!("{a:?}").contains("known_secrets: 1"));
    }

    #[test]
    fn redacts_tier1_provider_keys_and_tokens() {
        let redactor = SecretRedactor::new(&[]);
        let sample = "\
anthropic=sk-ant-api03-abcdef1234567890XYZ
openai_proj=sk-proj-AbCdEf1234567890GhIjKlMn
openai_std=sk-1234567890abcdefghijklmnop
gh_classic=ghp_1234567890abcdef1234567890abcdef
gh_oauth=gho_1234567890abcdef1234567890abcdef
gh_user=ghu_1234567890abcdef1234567890abcdef
gh_pat=github_pat_11ABCDEFG0123456789_abcdef123456
aws=AKIAIOSFODNN7EXAMPLE
gemini=AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namWE
slack=xoxb-123456789012-1234567890123-AbCdEfGhIjKl
";
        let res = redactor.redact(sample);
        assert_eq!(res.count, 10);
        assert!(!res.text.contains("sk-ant-api03"));
        assert!(!res.text.contains("sk-proj-"));
        assert!(!res.text.contains("sk-1234567890"));
        assert!(!res.text.contains("ghp_"));
        assert!(!res.text.contains("gho_"));
        assert!(!res.text.contains("ghu_"));
        assert!(!res.text.contains("github_pat_"));
        assert!(!res.text.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!res.text.contains("AIzaSyDaGmWKa4JsXZ"));
        assert!(!res.text.contains("xoxb-123456789012"));
    }

    #[test]
    fn redacts_pem_blocks_bearer_headers_and_url_credentials_preserving_scheme_and_host() {
        let redactor = SecretRedactor::new(&[]);
        let sample = "\
-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7M
-----END RSA PRIVATE KEY-----
Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.sig
proxy=https://alice:sup3rS3cretPass@proxy.example.com:8443/api?x=1
";
        let res = redactor.redact(sample);
        assert_eq!(res.count, 3);
        assert!(!res.text.contains("MIIEowIBAAKCAQEA"));
        assert!(res.text.contains("[REDACTED:pem_private_key]"));
        assert!(res.text.contains("Authorization: Bearer [REDACTED:bearer_token]"));
        assert!(
            res.text
                .contains("https://[REDACTED:url_credential]@proxy.example.com:8443/api?x=1")
        );
        assert!(!res.text.contains("sup3rS3cretPass"));
        assert!(!res.text.contains("alice:"));
    }

    #[test]
    fn redacts_tier2_daemon_known_secrets_with_exact_precision() {
        let redactor = SecretRedactor::new(&[
            "short".to_string(),
            "custom_daemon_secret_9911".to_string(),
            "another-exact-env-value!".to_string(),
        ]);
        let input = "keeping short word; leaking custom_daemon_secret_9911 and another-exact-env-value!";
        let res = redactor.redact(input);
        assert_eq!(res.count, 2);
        assert_eq!(
            res.text,
            "keeping short word; leaking [REDACTED:known_secret] and [REDACTED:known_secret]"
        );
        assert_eq!(res.kinds, vec!["known_secret".to_string()]);
    }

    #[test]
    fn redacts_context_gated_high_entropy_secrets() {
        let redactor = SecretRedactor::new(&[]);
        let input = r#"
api_key = "xK9$mP2!qR7#vL4@nW8zB3yH5&cF6"
client_secret: T7!pQ9$zW2@kL5#mN8&vR4*xB6^jC1
"#;
        let res = redactor.redact(input);
        assert_eq!(res.count, 2);
        assert!(!res.text.contains("xK9$mP2!qR7#vL4@nW8zB3yH5&cF6"));
        assert!(!res.text.contains("T7!pQ9$zW2@kL5#mN8&vR4*xB6^jC1"));
        assert!(res.text.contains(r#"api_key = "[REDACTED:high_entropy]""#));
        assert!(res.text.contains("client_secret: [REDACTED:high_entropy]"));
    }

    #[test]
    fn never_corrupts_hashes_git_shas_uuids_cargo_lock_checksums_or_identifiers() {
        let redactor = SecretRedactor::new(&[]);
        let blake3_hex = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let sha256_hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let git_sha = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let input = format!(
            "\
blake3_hash = \"{blake3_hex}\"
token = \"{sha256_hex}\"
api_key = \"{git_sha}\"
secret = \"{uuid}\"
digest1 = \"sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\"
digest2 = \"blake3:9f86d081884c7d659a2feaa0c55ad015\"
digest3 = \"git:4b825dc642cb6eb9a060e54bf8d69288fbee4904\"
checksum = \"47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\"
fn calculate_observability_threshold_metric() {{}}
"
        );
        let res = redactor.redact(&input);
        assert_eq!(res.count, 0, "unexpected redactions: {:?}", res);
        assert_eq!(res.text, input);
        assert!(res.kinds.is_empty());
    }

    #[test]
    fn handles_multibyte_utf8_punctuation_and_emoji_without_panicking() {
        let redactor = SecretRedactor::new(&[]);
        let input = "lines 1–450 — half-open window (now – window, now] … 🦀sk-ant-api03-abcdef1234567890XYZ–done";
        let res = redactor.redact(input);
        assert_eq!(res.count, 1);
        assert!(res.text.contains("🦀[REDACTED:anthropic_key]–done"));
    }
}
