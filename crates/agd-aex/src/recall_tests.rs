//! Recall on the nearest-match index against the scan it replaced, on both kinds of store; the
//! catch-up of an existing store; `match_text`; and the timing tables (ignored by default, see
//! `recall_timing_table`).

use super::matching::{MATCH_INDEX_THRESHOLD, MatchPath};
use super::*;
use aex_trace::home::MemHome;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// The recall of before the index, verbatim: every fact of every candidate shard listed, each
/// sketched per query. The reference the indexed recall is compared with.
pub(crate) fn reference_recall(
    b: &AexBackend,
    query: &str,
    shard_filter: Option<&ShardId>,
    limit: usize,
) -> Vec<RecallHit> {
    if limit == 0 || query.trim().is_empty() {
        return Vec::new();
    }
    let candidate_shards: Vec<ShardId> = match shard_filter {
        Some(target) => vec![target.clone()],
        None => b
            .known_shards()
            .unwrap()
            .into_iter()
            .filter(|s| !matches!(s, ShardId::External(_)))
            .collect(),
    };
    let query_sketch = compute_minhash_sketch(query);
    let mut hits = Vec::new();
    for shard in &candidate_shards {
        let facts = b.list_prefix(shard, "", usize::MAX).unwrap();
        for fact in facts {
            let scored = score_recall_candidate_with_mismatch(
                query,
                &fact.key,
                &fact.prop,
                &fact.value,
                |doc_text| {
                    let doc_sketch = compute_minhash_sketch(doc_text);
                    Distance::Mismatch.between(&query_sketch, &doc_sketch) as u64
                },
            );
            if let Some((score, snippet)) = scored {
                hits.push(RecallHit {
                    shard: fact.shard,
                    time: fact.time,
                    key: fact.key,
                    prop: fact.prop,
                    snippet,
                    score,
                    blake3_hex: fact.blake3_hex,
                });
            }
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.time.cmp(&a.time))
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.shard.cmp(&b.shard))
            .then_with(|| a.prop.cmp(&b.prop))
    });
    hits.truncate(limit);
    hits
}

pub(crate) struct Lcg(pub u64);
impl Lcg {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A vocabulary of 2,744 pseudo-words with a skewed frequency, so that texts overlap as notes
/// do (common words everywhere, most words rare).
pub(crate) fn vocabulary() -> Vec<String> {
    let syll = [
        "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "xi", "zu", "pra", "dre", "sto", "gli",
    ];
    let mut v = Vec::new();
    for a in 0..syll.len() {
        for b in 0..syll.len() {
            for c in 0..syll.len() {
                v.push(format!("{}{}{}", syll[a], syll[b], syll[c]));
            }
        }
    }
    v
}

fn word(rng: &mut Lcg, vocab: &[String]) -> String {
    // Squaring the draw skews towards the first words.
    let i = rng.below(vocab.len()) * rng.below(vocab.len()) / vocab.len();
    vocab[i].clone()
}

pub(crate) fn text(rng: &mut Lcg, vocab: &[String], lo: usize, hi: usize) -> String {
    let n = lo + rng.below(hi - lo + 1);
    (0..n)
        .map(|_| word(rng, vocab))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A query: a fragment of a stored note (as a mind recalling something it wrote), or, with
/// `fragment` false, a few words drawn at random (which may match nothing in particular).
pub(crate) fn query_of(rng: &mut Lcg, vocab: &[String], facts: &[(usize, String)], fragment: bool) -> String {
    if fragment && !facts.is_empty() {
        let (_, t) = &facts[rng.below(facts.len())];
        let words: Vec<&str> = t.split(' ').collect();
        let from = rng.below(words.len().saturating_sub(6).max(1));
        let to = (from + 6 + rng.below(5)).min(words.len());
        words[from..to].join(" ")
    } else {
        text(rng, vocab, 3, 7)
    }
}

pub(crate) fn query(rng: &mut Lcg, vocab: &[String], facts: &[(usize, String)]) -> String {
    let fragment = rng.below(3) > 0;
    query_of(rng, vocab, facts, fragment)
}

pub(crate) fn shards() -> [ShardId; 3] {
    [
        ShardId::Continuum,
        ShardId::Project("recallproj".into()),
        ShardId::Topic("recalltopic".into()),
    ]
}

pub(crate) enum Kind {
    Local,
    Homed,
}

pub(crate) struct Rig {
    tmp: TempDir,
    kind: Kind,
    home: MemHome,
    opens: u32,
    pub(crate) mode: RecallMode,
}

impl Rig {
    pub(crate) fn new(kind: Kind) -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
            kind,
            home: MemHome::new(),
            opens: 0,
            mode: RecallMode::Library,
        }
    }

    pub(crate) fn open(&mut self) -> AexBackend {
        let b = self.open_raw();
        b.set_recall_mode(self.mode);
        b
    }

    fn open_raw(&mut self) -> AexBackend {
        self.opens += 1;
        match self.kind {
            Kind::Local => AexBackend::open_with_config(
                self.tmp.path().join("store"),
                AexConfig {
                    max_open_shards: 8,
                    sync_on_write: false,
                },
            )
            .unwrap(),
            Kind::Homed => AexBackend::open_homed(
                self.tmp.path().join("hstore"),
                DynHome::new(self.home.clone()),
                self.tmp.path().join(format!("cache{}", self.opens)),
                HomedOptions {
                    durability: StoreDurability::Flush,
                    cache_budget_bytes: None,
                },
                AexConfig {
                    max_open_shards: 8,
                    sync_on_write: false,
                },
            )
            .unwrap(),
        }
    }
}

pub(crate) fn populate(
    b: &mut AexBackend,
    rng: &mut Lcg,
    vocab: &[String],
    n: usize,
    from: usize,
) -> Vec<(usize, String)> {
    let all = shards();
    let mut facts = Vec::new();
    b.begin_batch();
    for i in from..from + n {
        let shard = &all[i % all.len()];
        let t = text(rng, vocab, 8, 30);
        let (key, prop) = match i % 5 {
            0 => (format!("notes/n{i}"), Prop::Text),
            1 => (format!("decisions/d{i}"), Prop::Summary),
            2 => (format!("observed/src/f{i}.rs"), Prop::Text),
            3 => (format!("stream/{i:08}"), Prop::Text),
            _ => (format!("topic/t{i}"), Prop::Text),
        };
        b.put_in_place(shard, &key, prop, t.as_bytes()).unwrap();
        facts.push((i, t));
    }
    b.end_batch().unwrap();
    facts
}

/// Score from which a hit is a strong match (about a third of the query's words found as
/// words, or a shared phrase), as opposed to the tail of weak partial-word credits.
pub(crate) const STRONG: u64 = 2_000;

pub(crate) fn view(hits: &[RecallHit]) -> Vec<(&ShardId, &String, u64, u64)> {
    hits.iter()
        .map(|h| (&h.shard, &h.key, h.score, h.time))
        .collect()
}

/// The strong hits (score >= [`STRONG`]) of the indexed recall must be exactly those of the scan,
/// in the same order, and for a fragment query the first hit. The weak tail is reported, not asserted: a fact
/// that scores only through a few partial word credits can be far from the query in sketch
/// distance, and the nearest-match pool does not reach it.
fn same_top_k(
    b: &AexBackend,
    rng: &mut Lcg,
    vocab: &[String],
    facts: &[(usize, String)],
    q: usize,
) {
    let (mut identical, mut tail_found, mut tail_total) = (0usize, 0usize, 0usize);
    for round in 0..q {
        let limit = [3usize, 10][round % 2];
        let fragment = round % 4 != 3;
        let text = query_of(rng, vocab, facts, fragment);
        let want = reference_recall(b, &text, None, limit);
        let got = b.recall_similar(&text, None, limit).unwrap();
        let strong = |h: &[RecallHit]| -> Vec<RecallHit> {
            h.iter().filter(|x| x.score >= STRONG).cloned().collect()
        };
        assert_eq!(
            view(&strong(&got)),
            view(&strong(&want)),
            "query {round}: {text:?}"
        );
        if fragment {
            assert_eq!(
                got.first(),
                want.first(),
                "first hit of query {round}: {text:?}"
            );
        }
        identical += usize::from(got == want);
        tail_total += want.len();
        tail_found += want
            .iter()
            .filter(|w| got.iter().any(|g| g.shard == w.shard && g.key == w.key))
            .count();
    }
    println!(
        "top-k identical to the scan in {identical}/{q} queries; scan's hits found {tail_found}/{tail_total}"
    );
}

fn equivalence(kind: Kind) {
    let mut rig = Rig::new(kind);
    let vocab = vocabulary();
    let mut rng = Lcg(7);
    let mut b = rig.open();
    // A small pool, so that 240 facts (80 a shard) are searched by the index and not contained
    // in its first answer; the production pool is measured in `recall_timing_table`.
    b.set_recall_pool(12, 3);
    let mut facts = populate(&mut b, &mut rng, &vocab, 240, 0);
    same_top_k(&b, &mut rng, &vocab, &facts, 16);

    // Edits (in place), deletions, additions: the index follows.
    let all = shards();
    for i in (0..240).step_by(11) {
        let shard = &all[i % all.len()];
        let key = match i % 5 {
            0 => format!("notes/n{i}"),
            1 => format!("decisions/d{i}"),
            2 => format!("observed/src/f{i}.rs"),
            3 => format!("stream/{i:08}"),
            _ => format!("topic/t{i}"),
        };
        let prop = if i % 5 == 1 {
            Prop::Summary
        } else {
            Prop::Text
        };
        let t = text(&mut rng, &vocab, 8, 30);
        b.put_in_place(shard, &key, prop, t.as_bytes()).unwrap();
        facts[i].1 = t;
    }
    for i in (3..240).step_by(13) {
        let shard = &all[i % all.len()];
        let (key, prop) = match i % 5 {
            0 => (format!("notes/n{i}"), Prop::Text),
            1 => (format!("decisions/d{i}"), Prop::Summary),
            2 => (format!("observed/src/f{i}.rs"), Prop::Text),
            3 => (format!("stream/{i:08}"), Prop::Text),
            _ => (format!("topic/t{i}"), Prop::Text),
        };
        b.eject(shard, &key, &prop).unwrap();
        facts[i].1 = String::new();
    }
    let more = populate(&mut b, &mut rng, &vocab, 24, 240);
    facts.extend(more);
    let live: Vec<(usize, String)> = facts
        .iter()
        .filter(|(_, t)| !t.is_empty())
        .cloned()
        .collect();
    same_top_k(&b, &mut rng, &vocab, &live, 16);

    // A fact written and queried at once is found without any wait.
    b.put_in_place(
        &all[1],
        "notes/fresh",
        Prop::Text,
        b"quasar zeppelin marmalade",
    )
    .unwrap();
    let hit = b
        .recall_similar("quasar zeppelin marmalade", None, 3)
        .unwrap();
    assert_eq!(hit[0].key, "notes/fresh");

    // A restart: the survey finds the index as it was left, and answers alike.
    b.flush().unwrap();
    drop(b);
    let b = rig.open();
    b.set_recall_pool(12, 3);
    same_top_k(&b, &mut rng, &vocab, &live, 12);
}

#[test]
fn indexed_recall_equals_the_scan_after_edits_and_deletions_local() {
    equivalence(Kind::Local);
}

#[test]
fn indexed_recall_equals_the_scan_after_edits_and_deletions_homed() {
    equivalence(Kind::Homed);
}

#[test]
fn the_index_is_hidden_and_does_not_move_head_time_or_mounts() {
    let mut rig = Rig::new(Kind::Local);
    let mut b = rig.open();
    let proj = ShardId::Project("p".into());
    b.put_in_place(&proj, "notes/a", Prop::Text, b"alpha beta gamma")
        .unwrap();
    b.put_in_place(&proj, "notes/b", Prop::Text, b"delta epsilon")
        .unwrap();
    b.mount(
        &ShardId::Continuum,
        "p",
        &proj,
        b.head_time(&proj).unwrap(),
        true,
    )
    .unwrap();
    let head = b.head_time(&proj).unwrap();
    let digest_len = b.shard_digest(&proj).unwrap().unwrap().0;
    let mount = b.mounts(&ShardId::Continuum).unwrap().remove(0);
    assert!(!b.is_mount_stale(&mount).unwrap());

    let hits = b.recall_similar("alpha beta", Some(&proj), 5).unwrap();
    assert_eq!(hits[0].key, "notes/a");
    // The History grew by the index entries, the logical head did not move.
    assert!(b.shard_digest(&proj).unwrap().unwrap().0 > digest_len);
    assert_eq!(b.head_time(&proj).unwrap(), head);
    assert!(!b.is_mount_stale(&mount).unwrap());
    // Listings and the catalog never show the markers.
    let keys: Vec<String> = b
        .list_prefix(&proj, "", usize::MAX)
        .unwrap()
        .into_iter()
        .map(|f| f.key)
        .collect();
    assert_eq!(keys, vec!["notes/a", "notes/b"]);
    assert!(b.list_prefix(&proj, "idx/", usize::MAX).unwrap().is_empty());
    let cat = b.compute_shard_catalog(&proj).unwrap();
    assert_eq!(cat.catalog.fact_count, 2);
    // A later write moves the head by its own entry only.
    b.put_in_place(&proj, "notes/c", Prop::Text, b"zeta eta")
        .unwrap();
    assert_eq!(
        b.head_time(&proj).unwrap(),
        b.shard_digest(&proj).unwrap().unwrap().0
    );
    assert!(b.is_mount_stale(&mount).unwrap());
    // The catalog stays current across indexing (its cut excludes the markers).
    b.recall_similar("zeta", Some(&proj), 5).unwrap();
    let standing = b.shard_standing(&proj).unwrap();
    // Only the catalog (computed before the write of notes/c) is stale; the markers are not
    // counted and are never stale-looking.
    assert_eq!(standing.stale, 1, "{standing:?}");
    b.compute_shard_catalog(&proj).unwrap();
    b.recall_similar("zeta", Some(&proj), 5).unwrap();
    assert_eq!(b.shard_standing(&proj).unwrap().stale, 0);
}

fn catch_up(kind: Kind) {
    let mut rig = Rig::new(kind);
    let vocab = vocabulary();
    let mut rng = Lcg(21);
    let mut b = rig.open();
    let facts = populate(&mut b, &mut rng, &vocab, 240, 0);
    b.flush().unwrap();
    drop(b);
    // A store that was never indexed (as one written before this change): a fresh process.
    let b = rig.open();
    b.set_recall_index_budget(Duration::ZERO);
    let proj = shards()[1].clone();
    let mut last = usize::MAX;
    let mut calls = 0;
    // Each call indexes at least one key and reports the rest; the answers stay those of the scan
    // while it catches up.
    loop {
        let text = query(&mut rng, &vocab, &facts);
        let want = reference_recall(&b, &text, Some(&proj), 5);
        let got = b.recall_similar(&text, Some(&proj), 5).unwrap();
        assert_eq!(got, want, "during catch-up, call {calls}");
        let pending = b.recall_index_pending(&proj).unwrap();
        assert!(pending < last || pending == 0, "{pending} !< {last}");
        last = pending;
        calls += 1;
        if pending == 0 {
            break;
        }
        assert!(calls < 400, "catch-up does not finish");
    }
    assert!(calls > 3, "the budget did bound a call ({calls})");
    // Done: a second process finds nothing left to index.
    b.flush().unwrap();
    drop(b);
    let b = rig.open();
    b.set_recall_index_budget(Duration::ZERO);
    let _ = b.recall_similar("anything", Some(&proj), 5).unwrap();
    assert_eq!(b.recall_index_pending(&proj).unwrap(), 0);
}

#[test]
fn catch_up_of_an_existing_store_is_bounded_resumable_and_correct_local() {
    catch_up(Kind::Local);
}

#[test]
fn catch_up_of_an_existing_store_is_bounded_resumable_and_correct_homed() {
    catch_up(Kind::Homed);
}

#[test]
fn queries_naming_a_noise_prefix_still_reach_those_keys() {
    let mut rig = Rig::new(Kind::Local);
    let mut b = rig.open();
    b.put_in_place(
        &ShardId::Continuum,
        "receipts/r1",
        Prop::Json,
        b"{\"cmd\":\"cargo test\"}",
    )
    .unwrap();
    b.put_in_place(
        &ShardId::Continuum,
        "notes/x",
        Prop::Text,
        b"cargo test is how we check",
    )
    .unwrap();
    for q in ["receipts cargo test", "cargo test"] {
        assert_eq!(
            b.recall_similar(q, None, 5).unwrap(),
            reference_recall(&b, q, None, 5),
            "{q}"
        );
    }
}

pub(crate) fn match_set(rng: &mut Lcg, vocab: &[String], n: usize) -> Vec<(String, String)> {
    (0..n)
        .map(|i| (format!("item-{i:05}"), text(rng, vocab, 6, 20)))
        .collect()
}

pub(crate) fn reference_match(items: &[(String, String)], query: &str, k: usize) -> Vec<(String, u64)> {
    let q = compute_minhash_sketch(query);
    let mut v: Vec<(String, u64)> = items
        .iter()
        .map(|(id, t)| {
            (
                id.clone(),
                Distance::Mismatch.between(&q, &compute_minhash_sketch(t)) as u64,
            )
        })
        .collect();
    v.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(k);
    v
}

fn matching(kind: Kind) {
    let mut rig = Rig::new(kind);
    let vocab = vocabulary();
    let mut rng = Lcg(5);
    let b = rig.open();
    assert!(b.match_text("threads", "anything", 3).unwrap().is_empty());
    for n in [30usize, MATCH_INDEX_THRESHOLD + 150] {
        let ns = format!("ns{n}");
        let mut items = match_set(&mut rng, &vocab, n);
        b.match_put(&ns, &items).unwrap();
        // Another namespace never leaks in.
        b.match_put("other", &[("item-other".into(), items[0].1.clone())])
            .unwrap();
        for round in 0..12 {
            if round == 6 {
                // Edit three, remove three.
                for it in items.iter_mut().take(3) {
                    it.1 = text(&mut rng, &vocab, 6, 20);
                }
                b.match_put(&ns, &items[..3]).unwrap();
                b.match_remove(
                    &ns,
                    &items[3..6].iter().map(|i| i.0.clone()).collect::<Vec<_>>(),
                )
                .unwrap();
                items.drain(3..6);
            }
            let q = if round % 2 == 0 {
                items[rng.below(items.len())].1.clone()
            } else {
                text(&mut rng, &vocab, 3, 6)
            };
            let want = reference_match(&items, &q, 5);
            let (auto, path) = b.match_text_via(&ns, &q, 5, None).unwrap();
            assert_eq!(
                path,
                if n >= MATCH_INDEX_THRESHOLD {
                    MatchPath::Index
                } else {
                    MatchPath::Scan
                }
            );
            assert_eq!(auto, want, "{ns} round {round}");
            for forced in [MatchPath::Scan, MatchPath::Index] {
                let (got, p) = b.match_text_via(&ns, &q, 5, Some(forced)).unwrap();
                assert_eq!(p, forced);
                assert_eq!(got, want, "{ns} {forced:?} round {round}");
            }
        }
    }
    // The set survives a restart and is not a shard.
    b.flush().unwrap();
    drop(b);
    let b = rig.open();
    assert_eq!(b.match_text("ns30", "x", 100).unwrap().len(), 27);
    assert!(
        !b.known_shards()
            .unwrap()
            .iter()
            .any(|s| s.slug().contains("match"))
    );
}

#[test]
fn match_text_scan_and_index_agree_with_the_reference_local() {
    matching(Kind::Local);
}

#[test]
fn match_text_scan_and_index_agree_with_the_reference_homed() {
    matching(Kind::Homed);
}

/// `RECALL_TIMING_LIMIT=max` forces the index for any size; default is the production limit.
fn timing_limit() -> usize {
    match std::env::var("RECALL_TIMING_LIMIT").as_deref() {
        Ok("max") => usize::MAX,
        _ => 400,
    }
}

pub(crate) fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Prints the time of a `match_text` by scan and by index at several sizes (the basis of
/// [`MATCH_INDEX_THRESHOLD`]).
/// `cargo test --offline --release -p agd-aex match_text_scan_and_index_times -- --ignored --nocapture`
#[test]
#[ignore = "measurement; prints a table"]
fn match_text_scan_and_index_times() {
    let vocab = vocabulary();
    let mut rng = Lcg(3);
    println!(
        "{:>7} {:>12} {:>12} {:>14}",
        "items", "scan ms", "index ms", "index build ms"
    );
    for n in [25usize, 50, 100, 200, 400, 1000, 3000] {
        let mut rig = Rig::new(Kind::Local);
        let b = rig.open();
        let items = match_set(&mut rng, &vocab, n);
        b.match_put("ns", &items).unwrap();
        let q = items[n / 2].1.clone();
        let t = Instant::now();
        let build = {
            b.match_text_via("ns", &q, 5, Some(MatchPath::Index))
                .unwrap();
            ms(t.elapsed())
        };
        let reps = 20;
        let t = Instant::now();
        for _ in 0..reps {
            b.match_text_via("ns", &q, 5, Some(MatchPath::Scan))
                .unwrap();
        }
        let scan = ms(t.elapsed()) / reps as f64;
        let t = Instant::now();
        for _ in 0..reps {
            b.match_text_via("ns", &q, 5, Some(MatchPath::Index))
                .unwrap();
        }
        let idx = ms(t.elapsed()) / reps as f64;
        println!("{n:>7} {scan:>12.3} {idx:>12.3} {build:>14.1}");
    }
}

/// Old scan against the index at 500, 2,000 and 10,000 facts on a real disk directory, with the
/// start-up cost of a fresh process. Set `RECALL_TIMING_SIZES=100,300` for a quick run.
/// `cargo test --offline --release -p agd-aex recall_timing_table -- --ignored --nocapture`
#[test]
#[ignore = "measurement; prints a table"]
fn recall_timing_table() {
    let sizes: Vec<usize> = std::env::var("RECALL_TIMING_SIZES")
        .ok()
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![500, 2_000, 10_000]);
    let vocab = vocabulary();
    println!(
        "{:>7} | {:>9} {:>10} | {:>13} {:>10} | {:>8} {:>15} {:>13} | identical top-10",
        "facts",
        "scan ms",
        "index ms",
        "1st (catch-up)",
        "survey ms",
        "open ms",
        "1st after start",
        "then"
    );
    for n in sizes {
        let mut rig = Rig::new(Kind::Local);
        let mut rng = Lcg(99);
        let mut b = rig.open();
        let facts = populate(&mut b, &mut rng, &vocab, n, 0);
        b.flush().unwrap();
        let queries: Vec<String> = (0..8).map(|_| query(&mut rng, &vocab, &facts)).collect();

        // Old scan.
        let t = Instant::now();
        let want: Vec<Vec<RecallHit>> = queries
            .iter()
            .map(|q| reference_recall(&b, q, None, 10))
            .collect();
        let scan = ms(t.elapsed()) / queries.len() as f64;

        // Index: the first query pays the catch-up (unbounded here), then warm queries.
        b.set_recall_index_budget(Duration::from_secs(3600));
        b.set_recall_index_limit(timing_limit());
        let t = Instant::now();
        let first = b.recall_similar(&queries[0], None, 10).unwrap();
        let build = ms(t.elapsed());
        let t = Instant::now();
        let got: Vec<Vec<RecallHit>> = queries
            .iter()
            .map(|q| b.recall_similar(q, None, 10).unwrap())
            .collect();
        let warm = ms(t.elapsed()) / queries.len() as f64;
        assert_eq!(first, got[0]);
        let agree = got.iter().zip(&want).filter(|(g, w)| g == w).count();
        let strong = |h: &Vec<RecallHit>| -> Vec<RecallHit> {
            h.iter().filter(|x| x.score >= STRONG).cloned().collect()
        };
        let agree_strong = got
            .iter()
            .zip(&want)
            .filter(|(g, w)| view(&strong(g)) == view(&strong(w)))
            .count();
        b.flush().unwrap();
        drop(b);

        // A fresh process on the indexed store: opening, the first recall (survey of each shard
        // and the library building its vantage-point trees from the sketches it reads), then
        // recalls with everything in memory.
        let t = Instant::now();
        let b = rig.open();
        b.set_recall_index_limit(timing_limit());
        let open = ms(t.elapsed());
        let t = Instant::now();
        let _ = b.recall_similar(&queries[0], None, 10).unwrap();
        let first_after = ms(t.elapsed());
        let t = Instant::now();
        for q in &queries {
            b.recall_similar(q, None, 10).unwrap();
        }
        let second = ms(t.elapsed()) / queries.len() as f64;
        println!(
            "{n:>7} | {scan:>9.1} {warm:>10.2} | {build:>13.0} {:>10} | {open:>8.1} {first_after:>15.1} {second:>13.2} | {agree}/{} (strong hits identical in {agree_strong})",
            "-",
            queries.len(),
        );
    }
}

/// Where the start-up of a recall goes, in one shard of `RECALL_BREAKDOWN_SIZES` facts: the
/// index writes, the survey of a fresh process, and the library's first `nearest_to`.
/// `cargo test --offline --release -p agd-aex recall_startup_breakdown -- --ignored --nocapture`
#[test]
#[ignore = "measurement; prints a table"]
fn recall_startup_breakdown() {
    let sizes: Vec<usize> = std::env::var("RECALL_BREAKDOWN_SIZES")
        .ok()
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![250, 500, 1000, 2000]);
    let vocab = vocabulary();
    println!(
        "{:>6} | {:>12} {:>12} {:>14} {:>12}",
        "facts", "index ms", "survey ms", "1st nearest ms", "2nd ms"
    );
    for n in sizes {
        let mut rig = Rig::new(Kind::Local);
        let mut rng = Lcg(5);
        let mut b = rig.open();
        let proj = ShardId::Project("one".into());
        b.begin_batch();
        for i in 0..n {
            let t = text(&mut rng, &vocab, 8, 30);
            b.put_in_place(&proj, &format!("notes/n{i}"), Prop::Text, t.as_bytes())
                .unwrap();
        }
        b.end_batch().unwrap();
        let t = Instant::now();
        b.recall_index_all(&proj).unwrap();
        let index = ms(t.elapsed());
        b.flush().unwrap();
        drop(b);
        let b = rig.open();
        b.set_recall_index_limit(usize::MAX);
        b.set_recall_index_budget(Duration::ZERO);
        let t = Instant::now();
        let pending = b.recall_index_pending(&proj).unwrap();
        let survey = ms(t.elapsed());
        assert_eq!(pending, 0);
        let q = text(&mut rng, &vocab, 4, 6);
        let t = Instant::now();
        b.recall_similar(&q, Some(&proj), 10).unwrap();
        let first = ms(t.elapsed());
        let t = Instant::now();
        b.recall_similar(&q, Some(&proj), 10).unwrap();
        let second = ms(t.elapsed());
        println!("{n:>6} | {index:>12.0} {survey:>12.1} {first:>14.0} {second:>12.2}");
    }
}

/// `present_at` and a past read, as `Sketches::sketch_of` does for every execution: cost against
/// the live points and against the length of the History.
#[test]
#[ignore = "measurement; prints a table"]
fn present_at_cost_probe() {
    use aex_trace::store::Store;
    for n in [500usize, 1000, 2000] {
        for ejected in [false, true] {
            let tmp = TempDir::new().unwrap();
            let store = Store::open(StdDir::new(tmp.path())).unwrap();
            let w = store.writer(HistoryId([9; 32]), Some("p")).unwrap();
            let mut p = Present::open(w).unwrap();
            for i in 0..n {
                p.arise_in_place(&[FactIn {
                    key: format!("k/{i:06}").as_bytes(),
                    prop: b"text",
                    value: b"some text here",
                }])
                .unwrap();
                if ejected {
                    let len = p.len();
                    let cut = Cut::single(
                        PropSet::only(&[b"text"]),
                        Region::point(format!("k/{i:06}").as_bytes()),
                    )
                    .unwrap();
                    p.eject(&Expr::Within(Box::new(Expr::Now(p.id(), len)), cut), &Alone)
                        .unwrap();
                }
            }
            let t = Instant::now();
            let reps = 20;
            for r in 0..reps {
                let _ = p.trace().present_at((n / 2 + r) as u64).unwrap();
            }
            println!(
                "n={n} ejected={ejected}: present_at {:.3} ms each; len {}",
                ms(t.elapsed()) / reps as f64,
                p.len()
            );
        }
    }
}

#[test]
fn a_shard_over_the_limit_is_scanned_while_the_index_is_cold() {
    let mut rig = Rig::new(Kind::Local);
    let vocab = vocabulary();
    let mut rng = Lcg(11);
    let mut b = rig.open();
    let facts = populate(&mut b, &mut rng, &vocab, 60, 0);
    b.flush().unwrap();
    drop(b);
    let b = rig.open();
    b.set_recall_index_limit(10);
    let proj = shards()[1].clone();
    for _ in 0..4 {
        let q = query(&mut rng, &vocab, &facts);
        // Exactly the scan's answer, tail included.
        assert_eq!(
            b.recall_similar(&q, Some(&proj), 10).unwrap(),
            reference_recall(&b, &q, Some(&proj), 10)
        );
    }
    // Nothing was indexed meanwhile (the shard is scanned); with a larger limit it is.
    assert_eq!(b.recall_index_pending(&proj).unwrap(), 0);
    b.set_recall_index_limit(usize::MAX);
    let q = query(&mut rng, &vocab, &facts);
    assert!(!b.recall_similar(&q, Some(&proj), 10).unwrap().is_empty());
    b.set_recall_index_budget(Duration::from_secs(60));
    assert_eq!(b.recall_index_pending(&proj).unwrap(), 0);
}
