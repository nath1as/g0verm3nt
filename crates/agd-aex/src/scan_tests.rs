//! Recall by the cached scan (the default): exactly the result of the reference scan, at every
//! size, after edits, deletions, additions and a restart, on both kinds of store; nothing is
//! written to the store; the cache is bounded; `match_text` is exact too.

use super::matching::MatchPath;
use super::recall_tests::{
    Kind, Lcg, Rig, match_set, ms, populate, query, query_of, reference_match, reference_recall,
    shards, text, vocabulary,
};
use super::*;
use std::time::Instant;

fn scan_rig(kind: Kind) -> Rig {
    let mut r = Rig::new(kind);
    r.mode = RecallMode::Scan;
    r
}

/// Every query returns exactly the reference's answer: the same hits, scores, snippets, order.
fn exact(b: &AexBackend, rng: &mut Lcg, vocab: &[String], facts: &[(usize, String)], q: usize) {
    for round in 0..q {
        let limit = [3usize, 10, 32][round % 3];
        let text = query_of(rng, vocab, facts, round % 4 != 3);
        let want = reference_recall(b, &text, None, limit);
        let got = b.recall_similar(&text, None, limit).unwrap();
        assert_eq!(got, want, "query {round}: {text:?}");
        // One shard, as the tool's `shard` argument asks.
        let one = shards()[1].clone();
        assert_eq!(
            b.recall_similar(&text, Some(&one), limit).unwrap(),
            reference_recall(b, &text, Some(&one), limit),
            "query {round} on one shard"
        );
    }
}

fn key_of(i: usize) -> (String, Prop) {
    match i % 5 {
        0 => (format!("notes/n{i}"), Prop::Text),
        1 => (format!("decisions/d{i}"), Prop::Summary),
        2 => (format!("observed/src/f{i}.rs"), Prop::Text),
        3 => (format!("stream/{i:08}"), Prop::Text),
        _ => (format!("topic/t{i}"), Prop::Text),
    }
}

/// The whole life of a store: populate, ask, edit, delete, add, ask, restart, ask.
pub(crate) fn exact_through_life(kind: Kind, n: usize, queries: usize) {
    let mut rig = scan_rig(kind);
    let vocab = vocabulary();
    let mut rng = Lcg(7);
    let mut b = rig.open();
    let mut facts = populate(&mut b, &mut rng, &vocab, n, 0);
    exact(&b, &mut rng, &vocab, &facts, queries);

    // Edits and deletions made by the adapter, and found by the next query from the row hashes.
    let all = shards();
    for i in (0..n).step_by(11) {
        let (key, prop) = key_of(i);
        let t = text(&mut rng, &vocab, 8, 30);
        b.put_in_place(&all[i % all.len()], &key, prop, t.as_bytes())
            .unwrap();
        facts[i].1 = t;
    }
    for i in (3..n).step_by(13) {
        let (key, prop) = key_of(i);
        b.eject(&all[i % all.len()], &key, &prop).unwrap();
        facts[i].1 = String::new();
    }
    facts.extend(populate(&mut b, &mut rng, &vocab, n / 10 + 1, n));
    let live: Vec<(usize, String)> = facts
        .iter()
        .filter(|(_, t)| !t.is_empty())
        .cloned()
        .collect();
    exact(&b, &mut rng, &vocab, &live, queries);

    // Nothing was written for any of it: the Histories hold only what the writes made.
    // A restart: the cache starts empty, the answer is the same.
    b.flush().unwrap();
    drop(b);
    let b = rig.open();
    assert_eq!(b.recall_cache_usage().1, 0);
    exact(&b, &mut rng, &vocab, &live, queries);
    assert!(b.recall_cache_usage().1 > 0);
}

#[test]
fn the_cached_scan_is_exactly_the_reference_through_edits_deletions_and_a_restart_local() {
    exact_through_life(Kind::Local, 500, 9);
}

#[test]
fn the_cached_scan_is_exactly_the_reference_through_edits_deletions_and_a_restart_homed() {
    exact_through_life(Kind::Homed, 500, 9);
}

/// 2,000 and 10,000 facts (a reference scan costs a second per thousand facts):
/// `cargo test --offline --release -p agd-aex exact_at_2000_and_10000 -- --ignored`
#[test]
#[ignore = "large: run in a release build"]
fn exact_at_2000_and_10000_facts() {
    exact_through_life(Kind::Local, 2_000, 6);
    exact_through_life(Kind::Homed, 2_000, 4);
    exact_through_life(Kind::Local, 10_000, 3);
}

#[test]
fn recall_writes_nothing_and_leaves_head_time_alone() {
    let mut rig = scan_rig(Kind::Local);
    let mut b = rig.open();
    let proj = ShardId::Project("p".into());
    b.put_in_place(&proj, "notes/a", Prop::Text, b"alpha beta gamma")
        .unwrap();
    b.put_in_place(&proj, "notes/b", Prop::Text, b"delta epsilon")
        .unwrap();
    let before = b.shard_digest(&proj).unwrap();
    let head = b.head_time(&proj).unwrap();
    for _ in 0..3 {
        assert_eq!(
            b.recall_similar("alpha beta", Some(&proj), 5).unwrap()[0].key,
            "notes/a"
        );
    }
    assert_eq!(b.shard_digest(&proj).unwrap(), before);
    assert_eq!(b.head_time(&proj).unwrap(), head);
    assert_eq!(b.recall_index_pending(&proj).unwrap(), 0);
}

#[test]
fn the_cache_is_bounded_with_least_recently_used_shards_dropped_and_stays_exact() {
    let mut rig = scan_rig(Kind::Local);
    let vocab = vocabulary();
    let mut rng = Lcg(3);
    let mut b = rig.open();
    let facts = populate(&mut b, &mut rng, &vocab, 150, 0);
    let (bytes, count) = {
        b.recall_similar("anything at all", None, 3).unwrap();
        b.recall_cache_usage()
    };
    assert_eq!(count, 150);
    assert!(bytes > count * 400, "{bytes} bytes for {count} facts");
    // A cap that holds about one shard: the others are dropped as they are used, the answers
    // stay the reference's, and the total never exceeds the cap after a query.
    let cap = bytes / 3 + bytes / 20;
    b.set_recall_cache_cap(cap);
    for _ in 0..4 {
        let q = query(&mut rng, &vocab, &facts);
        assert_eq!(
            b.recall_similar(&q, None, 10).unwrap(),
            reference_recall(&b, &q, None, 10)
        );
        assert!(
            b.recall_cache_usage().0 <= cap,
            "{:?} > {cap}",
            b.recall_cache_usage()
        );
    }
    // A cap too small for any shard: nothing is kept, the answer is still exact.
    b.set_recall_cache_cap(1_000);
    let q = query(&mut rng, &vocab, &facts);
    assert_eq!(
        b.recall_similar(&q, None, 10).unwrap(),
        reference_recall(&b, &q, None, 10)
    );
    assert_eq!(b.recall_cache_usage(), (0, 0));
}

#[test]
fn match_text_by_cached_scan_is_exact_through_edits_removals_and_a_restart() {
    for kind in [Kind::Local, Kind::Homed] {
        let mut rig = scan_rig(kind);
        let vocab = vocabulary();
        let mut rng = Lcg(5);
        let b = rig.open();
        let mut items = match_set(&mut rng, &vocab, 120);
        b.match_put("threads", &items).unwrap();
        b.match_put("other", &[("x".into(), items[0].1.clone())])
            .unwrap();
        for round in 0..10 {
            if round == 4 {
                for it in items.iter_mut().take(4) {
                    it.1 = text(&mut rng, &vocab, 6, 20);
                }
                b.match_put("threads", &items[..4]).unwrap();
                b.match_remove(
                    "threads",
                    &items[4..7].iter().map(|i| i.0.clone()).collect::<Vec<_>>(),
                )
                .unwrap();
                items.drain(4..7);
            }
            let q = if round % 2 == 0 {
                items[rng.below(items.len())].1.clone()
            } else {
                text(&mut rng, &vocab, 3, 6)
            };
            let (got, path) = b.match_text_via("threads", &q, 5, None).unwrap();
            assert_eq!(path, MatchPath::Cached);
            assert_eq!(got, reference_match(&items, &q, 5), "round {round}");
        }
        b.flush().unwrap();
        drop(b);
        let b = rig.open();
        let q = items[3].1.clone();
        assert_eq!(
            b.match_text("threads", &q, 5).unwrap(),
            reference_match(&items, &q, 5)
        );
    }
}

/// Per-query time of `match_text` by the cached scan, for the sets it is meant for.
/// `cargo test --offline --release -p agd-aex match_text_cached_times -- --ignored --nocapture`
#[test]
#[ignore = "measurement; prints a table"]
fn match_text_cached_times() {
    let vocab = vocabulary();
    let mut rng = Lcg(3);
    println!(
        "{:>7} {:>14} {:>14} {:>16}",
        "items", "uncached ms", "cached ms", "first cached ms"
    );
    for n in [10usize, 25, 50, 100, 200, 500] {
        let mut rig = scan_rig(Kind::Local);
        let b = rig.open();
        let items = match_set(&mut rng, &vocab, n);
        b.match_put("ns", &items).unwrap();
        let q = items[n / 2].1.clone();
        let t = Instant::now();
        b.match_text_via("ns", &q, 5, Some(MatchPath::Cached))
            .unwrap();
        let first = ms(t.elapsed());
        let reps = 200;
        let t = Instant::now();
        for _ in 0..reps {
            b.match_text_via("ns", &q, 5, Some(MatchPath::Cached))
                .unwrap();
        }
        let cached = ms(t.elapsed()) / reps as f64;
        let t = Instant::now();
        for _ in 0..10 {
            b.match_text_via("ns", &q, 5, Some(MatchPath::Scan))
                .unwrap();
        }
        let uncached = ms(t.elapsed()) / 10.0;
        println!("{n:>7} {uncached:>14.3} {cached:>14.4} {first:>16.2}");
    }
}

/// Old reference scan against the cached scan at 500, 2,000 and 10,000 facts on a real disk
/// directory: warm, first after a restart, memory of the cache, and equality of every answer.
/// `cargo test --offline --release -p agd-aex scan_timing_table -- --ignored --nocapture`
#[test]
#[ignore = "measurement; prints a table"]
fn scan_timing_table() {
    let sizes: Vec<usize> = std::env::var("RECALL_TIMING_SIZES")
        .ok()
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![500, 2_000, 10_000]);
    let vocab = vocabulary();
    println!(
        "{:>7} | {:>10} | {:>10} {:>12} {:>13} {:>9} | {:>10} {:>9} {:>9} | exact",
        "facts",
        "old scan",
        "warm",
        "1st (build)",
        "1st restart",
        "then",
        "cache MiB",
        "B/fact",
        "open ms"
    );
    for n in sizes {
        let mut rig = scan_rig(Kind::Local);
        let mut rng = Lcg(99);
        let mut b = rig.open();
        let facts = populate(&mut b, &mut rng, &vocab, n, 0);
        b.flush().unwrap();
        let queries: Vec<String> = (0..8).map(|_| query(&mut rng, &vocab, &facts)).collect();

        let t = Instant::now();
        let want: Vec<Vec<RecallHit>> = queries
            .iter()
            .map(|q| reference_recall(&b, q, None, 10))
            .collect();
        let old = ms(t.elapsed()) / queries.len() as f64;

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
        let identical = got.iter().zip(&want).filter(|(g, w)| g == w).count();
        let (bytes, count) = b.recall_cache_usage();
        b.flush().unwrap();
        drop(b);

        let t = Instant::now();
        let b = rig.open();
        let open = ms(t.elapsed());
        let t = Instant::now();
        b.recall_similar(&queries[0], None, 10).unwrap();
        let restart = ms(t.elapsed());
        let t = Instant::now();
        for q in &queries {
            b.recall_similar(q, None, 10).unwrap();
        }
        let then = ms(t.elapsed()) / queries.len() as f64;
        println!(
            "{n:>7} | {old:>10.1} | {warm:>10.2} {build:>12.0} {restart:>13.0} {then:>9.2} | {:>10.1} {:>9} {open:>9.1} | {identical}/{}",
            bytes as f64 / 1048576.0,
            bytes / count.max(1),
            queries.len()
        );
    }
}
