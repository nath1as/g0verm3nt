//! The adapter over a homed store, on an in-memory home (no network): restart on a fresh cache,
//! takeover and fencing, durability bounds, flush failure and retry, the cache budget, usage and
//! export. `MemHome`/`FaultHome` stand in for S3 (the driver's fake server is not public).

use super::*;
use aex_trace::home::{FaultHome, Home, MemHome};
use agd_core::schema::keys;
use tempfile::TempDir;

fn open(
    tmp: &Path,
    name: &str,
    home: impl Home + Send + Sync + 'static,
    durability: StoreDurability,
    budget: Option<u64>,
    max_open: usize,
) -> AexBackend {
    AexBackend::open_homed(
        tmp.join(format!("{name}-store")),
        DynHome::new(home),
        tmp.join(format!("{name}-cache")),
        HomedOptions {
            durability,
            cache_budget_bytes: budget,
        },
        AexConfig {
            max_open_shards: max_open,
            sync_on_write: true,
        },
    )
    .unwrap()
}

fn proj() -> ShardId {
    ShardId::Project("homed".into())
}

fn texts(b: &AexBackend, shard: &ShardId) -> Vec<String> {
    b.list_prefix(shard, "", usize::MAX)
        .unwrap()
        .into_iter()
        .map(|f| String::from_utf8(f.value).unwrap())
        .collect()
}

#[test]
fn restart_on_a_fresh_cache_reads_everything_from_the_home() {
    let tmp = TempDir::new().unwrap();
    let home = MemHome::new();
    let digest;
    {
        let mut b = open(tmp.path(), "a", home.clone(), StoreDurability::Flush, None, 8);
        b.put_in_place(&ShardId::Continuum, &keys::core("identity"), Prop::Text, b"core")
            .unwrap();
        b.put_in_place(&proj(), &keys::decision(1), Prop::Text, b"adopt homes")
            .unwrap();
        b.mount(&ShardId::Continuum, "p", &proj(), 1, true).unwrap();
        b.telemetry_put(&[("raw/1".into(), b"t".to_vec())]).unwrap();
        b.apperception_put(&[("rec/1".into(), b"a".to_vec())]).unwrap();
        b.state_put("model.json", b"{\"m\":1}").unwrap();
        b.flush().unwrap();
        digest = b.shard_digest(&proj()).unwrap();
    }
    // A different machine: nothing of the first cache exists.
    let b = open(tmp.path(), "b", home, StoreDurability::Flush, None, 8);
    assert!(b.is_homed());
    assert_eq!(texts(&b, &proj()), vec!["adopt homes"]);
    assert_eq!(b.shard_digest(&proj()).unwrap(), digest);
    assert_eq!(b.mounts(&ShardId::Continuum).unwrap().len(), 1);
    assert!(b.known_shards().unwrap().contains(&proj()));
    assert_eq!(b.telemetry_scan("", 10, false).unwrap().len(), 1);
    assert_eq!(b.apperception_scan("", 10, false).unwrap().len(), 1);
    assert_eq!(b.state_all().unwrap()["model.json"], b"{\"m\":1}");
    // Hidden Histories stay hidden.
    assert_eq!(
        b.list_prefix(&ShardId::Continuum, "", usize::MAX).unwrap().len(),
        1
    );
}

#[test]
fn takeover_fences_the_first_instance_and_it_never_writes_again() {
    let tmp = TempDir::new().unwrap();
    let home = MemHome::new();
    let mut a = open(tmp.path(), "a", home.clone(), StoreDurability::Flush, None, 8);
    a.put_in_place(&proj(), "k/1", Prop::Text, b"acknowledged").unwrap();
    a.flush().unwrap();
    a.put_in_place(&proj(), "k/2", Prop::Text, b"unacknowledged").unwrap();
    assert!(a.fenced().is_none());

    // The second instance takes the home.
    let mut b = open(tmp.path(), "b", home.clone(), StoreDurability::Flush, None, 8);
    assert_eq!(texts(&b, &proj()), vec!["acknowledged"]);

    // The first notices at its next commit.
    let err = a.flush().unwrap_err();
    assert!(matches!(err, CoreError::Fenced { .. }), "{err:?}");
    assert!(a.fenced().is_some());
    let head_after_fence = home.head().unwrap().unwrap();
    // It writes nothing more: every call fails and the head does not move.
    assert!(matches!(
        a.put_in_place(&proj(), "k/3", Prop::Text, b"late"),
        Err(CoreError::Fenced { .. })
    ));
    assert!(matches!(a.flush(), Err(CoreError::Fenced { .. })));
    assert_eq!(home.head().unwrap().unwrap(), head_after_fence);

    // The second carries on, and never sees the first's later changes.
    b.put_in_place(&proj(), "k/4", Prop::Text, b"from the new holder").unwrap();
    b.flush().unwrap();
    assert_eq!(texts(&b, &proj()), vec!["acknowledged", "from the new holder"]);
    drop(a);
    let c = open(tmp.path(), "c", home, StoreDurability::Flush, None, 8);
    assert_eq!(texts(&c, &proj()), vec!["acknowledged", "from the new holder"]);
}

#[test]
fn a_kill_loses_at_most_the_batch_and_nothing_acknowledged() {
    let tmp = TempDir::new().unwrap();
    let mem = MemHome::new();
    let fault = FaultHome::new(mem.clone());
    let changes = 3u32;
    {
        let mut b = open(
            tmp.path(),
            "a",
            fault.clone(),
            StoreDurability::Batch { changes, millis: u64::MAX },
            None,
            8,
        );
        for i in 0..10 {
            b.put_in_place(&ShardId::Continuum, &format!("k/{i:02}"), Prop::Text, b"v")
                .unwrap();
        }
        // kill -9: no later request reaches the home, the drop of the handles commits nothing.
        fault.kill_at(Some(fault.requests()), false);
    }
    let b = open(tmp.path(), "b", mem, StoreDurability::Flush, None, 8);
    let kept = b.list_prefix(&ShardId::Continuum, "k/", usize::MAX).unwrap().len();
    assert!(kept >= 10 - changes as usize, "lost more than the batch: kept {kept} of 10");
    // The loss is a suffix: what is kept is the first facts.
    let keys_kept: Vec<String> = b
        .list_prefix(&ShardId::Continuum, "k/", usize::MAX)
        .unwrap()
        .into_iter()
        .map(|f| f.key)
        .collect();
    let want: Vec<String> = (0..kept).map(|i| format!("k/{i:02}")).collect();
    assert_eq!(keys_kept, want);
}

#[test]
fn flush_acknowledges_and_a_drop_right_after_loses_nothing() {
    let tmp = TempDir::new().unwrap();
    let mem = MemHome::new();
    let fault = FaultHome::new(mem.clone());
    {
        let mut b = open(tmp.path(), "a", fault.clone(), StoreDurability::Flush, None, 8);
        for i in 0..25 {
            b.put_in_place(&proj(), &format!("k/{i:02}"), Prop::Text, b"v").unwrap();
        }
        b.flush().unwrap();
        fault.kill_at(Some(fault.requests()), false);
        // Written after the flush: not acknowledged, and lost.
        b.put_in_place(&proj(), "k/zz", Prop::Text, b"late").unwrap();
    }
    let b = open(tmp.path(), "b", mem, StoreDurability::Flush, None, 8);
    assert_eq!(b.list_prefix(&proj(), "k/", usize::MAX).unwrap().len(), 25);
}

#[test]
fn a_failed_flush_is_an_error_and_the_next_one_ships_the_change() {
    let tmp = TempDir::new().unwrap();
    let mem = MemHome::new();
    let fault = FaultHome::new(mem.clone());
    let mut b = open(tmp.path(), "a", fault.clone(), StoreDurability::Flush, None, 8);
    b.put_in_place(&proj(), "k/1", Prop::Text, b"one").unwrap();
    fault.fail_at(Some(fault.requests()));
    let err = b.flush().unwrap_err();
    assert!(matches!(err, CoreError::Backend(_)), "{err:?}");
    assert!(b.fenced().is_none(), "a failed request is not a takeover");
    b.flush().unwrap();
    drop(b);
    let c = open(tmp.path(), "c", mem, StoreDurability::Flush, None, 8);
    assert_eq!(texts(&c, &proj()), vec!["one"]);
}

#[test]
fn the_cache_stays_within_its_budget_under_a_read_workload_larger_than_it() {
    let tmp = TempDir::new().unwrap();
    let home = MemHome::new();
    let budget = 64 * 1024u64;
    let big = vec![b'x'; 24 * 1024];
    let shards: Vec<ShardId> = (0..16).map(|i| ShardId::Topic(format!("t{i:02}"))).collect();
    {
        let mut b = open(tmp.path(), "a", home.clone(), StoreDurability::Flush, Some(budget), 3);
        for (i, s) in shards.iter().enumerate() {
            // Different content per shard so nothing deduplicates.
            let mut v = big.clone();
            v[0] = i as u8;
            b.put_in_place(s, "blob", Prop::Raw, &v).unwrap();
        }
        b.flush().unwrap();
    }
    let mut b = open(tmp.path(), "b", home, StoreDurability::Flush, Some(budget), 3);
    let total = shards.len() as u64 * big.len() as u64;
    assert!(total > 4 * budget);
    let control = b.control();
    for round in 0..2 {
        for (i, s) in shards.iter().enumerate() {
            let f = b.get(s, "blob", &Prop::Raw).unwrap().expect("present");
            assert_eq!(f.value[0], i as u8, "round {round}");
            // Held handles (3 of them) are never dropped: that is the slack.
            assert!(
                control.cached_bytes() <= budget + 3 * (big.len() as u64 + 16 * 1024),
                "cache {} over budget {budget}",
                control.cached_bytes()
            );
        }
    }
    // Eviction of handles did not lose anything.
    b.put_in_place(&shards[0], "blob2", Prop::Raw, b"more").unwrap();
    b.flush().unwrap();
}

#[test]
fn usage_and_export_then_extract_give_equal_digests() {
    use aex_trace::copy::extract_archive;
    let tmp = TempDir::new().unwrap();
    let home = MemHome::new();
    let mut b = open(tmp.path(), "a", home, StoreDurability::Flush, None, 8);
    b.put_in_place(&ShardId::Continuum, &keys::core("x"), Prop::Text, b"core").unwrap();
    for i in 0..5 {
        b.put_in_place(&proj(), &keys::decision(i), Prop::Text, format!("d{i}").as_bytes())
            .unwrap();
    }
    b.telemetry_put(&[("raw/1".into(), b"t".to_vec())]).unwrap();
    b.state_put("vault.json", b"enc").unwrap();
    b.flush().unwrap();
    let u = b.usage().unwrap();
    assert_eq!(u.home, "homed");
    assert!(u.logical > 0 && u.stored >= u.logical.min(1));
    for kind in ["continuum", "project", "telemetry", "daemon-state"] {
        assert!(u.by_kind.contains_key(kind), "{kind} in {:?}", u.by_kind);
    }
    let mut archive = Vec::new();
    let (files, bytes) = b.export_archive(&mut archive).unwrap();
    assert!(files > 0 && bytes > 0);

    let out = tmp.path().join("extracted");
    let aex = out.join("aex");
    std::fs::create_dir_all(&aex).unwrap();
    extract_archive(&mut archive.as_slice(), &StdDir::new(&aex)).unwrap();
    let local = AexBackend::open(&out).unwrap();
    assert!(!local.is_homed());
    for s in [ShardId::Continuum, proj()] {
        assert_eq!(b.shard_digest(&s).unwrap(), local.shard_digest(&s).unwrap(), "{s:?}");
    }
    assert_eq!(texts(&b, &proj()), texts(&local, &proj()));
    assert_eq!(local.state_all().unwrap()["vault.json"], b"enc");
    assert_eq!(local.usage().unwrap().logical, u.logical);
}

#[test]
fn local_usage_reports_kinds_too() {
    let tmp = TempDir::new().unwrap();
    let mut b = AexBackend::open(tmp.path()).unwrap();
    b.put_in_place(&proj(), "k", Prop::Text, b"v").unwrap();
    b.telemetry_put(&[("raw/1".into(), b"t".to_vec())]).unwrap();
    b.flush().unwrap();
    let u = b.usage().unwrap();
    assert_eq!(u.home, "dir");
    assert!(u.by_kind.contains_key("project") && u.by_kind.contains_key("telemetry"));
    assert_eq!(u.by_kind.values().map(|v| v.0).sum::<u64>(), u.logical);
}

#[test]
fn shard_history_ids_differ_from_the_librarys_derive() {
    // `HistoryId::derive(namespace, name)` tags with `cnt/history/1` and length-prefixes; ours
    // hashes `agathodaemon/shard/v1:<slug>`. They are different ids for every shard.
    for s in [ShardId::Continuum, proj(), ShardId::Topic("x".into())] {
        let ours = shard_history_id(&s);
        for ns in [&b"shard"[..], b"agathodaemon/shard/v1", b"agathodaemon"] {
            assert_ne!(ours, HistoryId::derive(ns, s.slug().as_bytes()));
        }
    }
}

#[test]
fn catalog_standing_and_recall_work_on_a_homed_store() {
    let tmp = TempDir::new().unwrap();
    let home = MemHome::new();
    let mut b = open(tmp.path(), "a", home.clone(), StoreDurability::Flush, None, 8);
    b.put_in_place(&proj(), "notes/a", Prop::Text, b"zebra crossing notes").unwrap();
    b.put_in_place(&proj(), "notes/b", Prop::Text, b"quiet harbour").unwrap();
    let r = b.compute_shard_catalog(&proj()).unwrap();
    assert_eq!(r.catalog.fact_count, 2);
    assert_eq!(b.shard_standing(&proj()).unwrap().current, 1);
    assert!(!b.recall_similar("zebra", None, 5).unwrap().is_empty());
    b.flush().unwrap();
    drop(b);
    let b = open(tmp.path(), "b", home, StoreDurability::Flush, None, 8);
    assert_eq!(b.get_shard_catalog(&proj()).unwrap().unwrap().fact_count, 2);
    assert!(!b.recall_similar("zebra", None, 5).unwrap().is_empty());
}

fn bench_dir() -> TempDir {
    // `AGD_BENCH_DIR` points at a real disk (a tmpfs `/tmp` makes fsync free).
    match std::env::var_os("AGD_BENCH_DIR") {
        Some(d) => TempDir::new_in(d).unwrap(),
        None => TempDir::new().unwrap(),
    }
}

/// Quick benchmark-style check of group commit on a local store (numbers printed with
/// `--nocapture`): the same writes, one sync each versus one sync for the burst.
#[test]
fn group_commit_makes_a_burst_of_local_writes_cheaper() {
    let n = 200usize;
    let run = |batched: bool| {
        let tmp = bench_dir();
        let mut b = AexBackend::open(tmp.path()).unwrap();
        let start = std::time::Instant::now();
        if batched {
            b.begin_batch();
        }
        for i in 0..n {
            b.append(&ShardId::Continuum, &keys::stream(i as u64), Prop::Json, b"{\"a\":1}")
                .unwrap();
        }
        if batched {
            b.end_batch().unwrap();
        }
        let took = start.elapsed();
        assert_eq!(
            b.list_prefix(&ShardId::Continuum, "stream/", usize::MAX).unwrap().len(),
            n
        );
        took
    };
    let one_by_one = run(false);
    let burst = run(true);
    let telemetry = {
        let tmp = bench_dir();
        let b = AexBackend::open(tmp.path()).unwrap();
        let start = std::time::Instant::now();
        for i in 0..n {
            b.telemetry_put(&[(format!("raw/{i:04}"), b"x".to_vec())]).unwrap();
        }
        start.elapsed()
    };
    println!(
        "group commit, {n} appends: one sync each {one_by_one:?}, one sync for the burst {burst:?}; \
         {n} telemetry_put calls {telemetry:?}"
    );
}

/// What `retry_transient_lock` guarded against: a sibling thread forking (the effector spawns
/// children) while a History is created. `Store::writer` now holds the creation lock into the
/// trace (aexistence chunk 87), so creation under constant forking must not see `locked`.
#[test]
fn creating_histories_while_another_thread_forks_never_sees_locked() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let forker = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = std::process::Command::new("true").status();
            }
        })
    };
    let tmp = TempDir::new().unwrap();
    let mut b = AexBackend::open_with_config(
        tmp.path(),
        AexConfig {
            max_open_shards: 2,
            sync_on_write: false,
        },
    )
    .unwrap();
    for i in 0..150 {
        b.put_in_place(&ShardId::Topic(format!("s{i}")), "k", Prop::Text, b"v")
            .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    forker.join().unwrap();
}
