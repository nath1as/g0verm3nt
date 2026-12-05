//! Offline tests of `agd eval`: every model is scripted, nothing leaves the machine.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agd_aex::AexBackend;
use agd_core::backend::ContinuumBackend;
use agd_core::pricing::{ModelPricing, ProviderCacheSpec};
use agd_core::schema::{
    AssistantStep, ContentBlock, InputSource, ModelId, Prop, ProviderId, ShardId, StreamExchange, TaintLevel,
    TurnOutcome, keys,
};
use agd_providers::{HttpTransport, MockTransport};
use serde_json::{Value, json};

use super::armb::{COMPACTION_REQUEST, PlainConfig, PlainLoop, PlainOutcome, TOOL_OUTPUT_CAP_CHARS};
use super::iso::RunDir;
use super::plan::ArmSet;
use super::runner::{self, Env, MemoryMode, Outcome, Spend};
use super::scripted::{Reply, ScriptedRequest, ScriptedTransport};
use super::selftest::{lazy_model, reference_files, reference_solver};
use super::task::{Task, load_suite, materialize};
use super::{EvalIo, EvalOptions, make_env};
use crate::config::{AgdConfig, VaultKeys};
use crate::engine::{EngineFuture, RawToolOutput, SharedBackend, ToolExecutionContext, ToolExecutor};

const MODEL: &str = "anthropic:claude-sonnet-4-5";

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn task_dir(root: &Path, name: &str, prompt: &str, check: &str, start: &[(&str, &str)], reference: &[(&str, &str)], seq: Option<(&str, usize)>) {
    let d = root.join(name);
    let mut toml = format!("prompt = \"{prompt}\"\ncheck = '{check}'\n[limits]\nmax_steps = 8\ntimeout_s = 60\n");
    if let Some((g, s)) = seq {
        toml.push_str(&format!("[sequence]\ngroup = \"{g}\"\nstep = {s}\n"));
    }
    write(&d.join("task.toml"), &toml);
    for (p, t) in start {
        write(&d.join("start").join(p), t);
    }
    for (p, t) in reference {
        write(&d.join("reference").join(p), t);
    }
}

/// A tiny suite: one single task and a sequence of two.
fn suite(root: &Path) -> PathBuf {
    let dir = root.join("tasks");
    task_dir(&dir, "one", "Put 42 into answer.txt (marker-ONE)", "grep -qx 42 answer.txt", &[("answer.txt", "0\n")], &[("answer.txt", "42\n")], None);
    task_dir(&dir, "s-1", "Sequence step one: write 1 into one.txt (marker-S1)", "grep -qx 1 one.txt", &[("notes.py", "# notes\n")], &[("one.txt", "1\n")], Some(("seq", 1)));
    task_dir(&dir, "s-2", "Sequence step two: write 2 into two.txt (marker-S2)", "grep -qx 2 two.txt", &[("notes.py", "# notes\n"), ("one.txt", "1\n")], &[("two.txt", "2\n")], Some(("seq", 2)));
    dir
}

fn options(root: &Path) -> EvalOptions {
    let mut o = EvalOptions::new(suite(root), root.join("store"), root.join("results"));
    o.model = Some(MODEL.into());
    o.window_tokens = Some(60_000);
    o.resamples = 200;
    o.yes = true;
    o
}

fn env_with(root: &Path, t: &ScriptedTransport) -> Env {
    make_env(&options(root), Some(Arc::new(t.clone()) as Arc<dyn HttpTransport>)).unwrap()
}

fn tasks(root: &Path) -> Vec<Task> {
    load_suite(&suite(root), &[]).unwrap()
}

fn strip_cache_control(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| *k != "cache_control").map(|(k, v)| (k.clone(), strip_cache_control(v))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(strip_cache_control).collect()),
        other => other.clone(),
    }
}

fn last_message_text(req: &ScriptedRequest) -> String {
    let msgs = req.body["messages"].as_array().cloned().unwrap_or_default();
    msgs.last().map(|m| m.to_string()).unwrap_or_default()
}

/// A tool executor that answers every call with `n` characters and a short `model_text`.
struct Fixed(usize);

impl ToolExecutor for Fixed {
    fn execute<'a>(&'a self, _tool: &'a str, _args: Value, _ctx: &'a ToolExecutionContext) -> EngineFuture<'a, crate::engine::Result<RawToolOutput>> {
        let n = self.0;
        Box::pin(async move { Ok(RawToolOutput::ok("x".repeat(n)).with_model_text("SHORT-DELTA")) })
    }
}

fn plain_loop(transport: &ScriptedTransport, window: usize, out_chars: usize) -> PlainLoop {
    let mut cfg = AgdConfig::default();
    cfg.default_model = MODEL.into();
    cfg.providers.anthropic.api_key = Some("sk-ant-test-0000000000".into());
    let router = cfg.build_model_router_with_vault(Arc::new(transport.clone()), &VaultKeys::new());
    let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-5");
    let tools: Vec<_> = ["bash", "fs_read"]
        .iter()
        .map(|n| agd_core::schema::ToolDef { name: (*n).into(), description: format!("the {n} tool"), input_schema: json!({"type":"object","properties":{}}) })
        .collect();
    let pcfg = PlainConfig {
        alias: MODEL.into(),
        model: model.clone(),
        window_tokens: window,
        tool_cap_chars: TOOL_OUTPUT_CAP_CHARS,
        max_steps: 20,
        system_text: "system".into(),
        generate: Default::default(),
        max_overflow_retries: 3,
        cache_spec: ProviderCacheSpec::for_model(&model),
        pricing: ModelPricing::for_model(&model),
        max_run_usd: 1_000.0,
    };
    PlainLoop::new(pcfg, Arc::new(router), tools, Arc::new(Fixed(out_chars)))
}

fn tool_script(steps: usize) -> ScriptedTransport {
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    ScriptedTransport::new(move |req| {
        if last_message_text(req).contains(COMPACTION_REQUEST) {
            return Reply::Text("SUMMARY-OF-WORK".into());
        }
        let done = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if done < steps {
            Reply::Tools(vec![(format!("call_{}", req.index), "bash".into(), json!({"command": "cat big"}))])
        } else {
            Reply::Text("finished".into())
        }
    })
}

// ----------------------------------------------------------------------------------------
// Arm B
// ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arm_b_context_is_append_only_with_raw_outputs_and_compacts_at_the_threshold() {
    let t = tool_script(7);
    // Window 6000 tokens: compaction at 4800. Each output is 3000 characters (about 750 tokens).
    let mut lp = plain_loop(&t, 6_000, 3_000);
    let run = lp.run("do the thing").await;
    assert_eq!(run.outcome, PlainOutcome::Completed);
    let reqs = t.requests();
    let is_compaction = |r: &ScriptedRequest| last_message_text(r).contains(COMPACTION_REQUEST);
    let steps: Vec<&ScriptedRequest> = reqs.iter().filter(|r| !is_compaction(r)).collect();

    // Full tool list on every call, system text on every call.
    for r in &reqs {
        assert_eq!(r.tool_names(), ["bash", "fs_read"]);
        assert_eq!(r.body["system"][0]["text"], "system");
    }
    // Raw outputs: the model saw the 3000 characters, never the executor's `model_text`.
    assert!(reqs.iter().all(|r| !r.text().contains("SHORT-DELTA")));
    assert!(steps.iter().skip(1).all(|r| r.text().contains(&"x".repeat(3_000))));

    // Append-only until the compaction: each request extends the previous one (cache_control
    // markers move, nothing else may).
    let first_compaction = reqs.iter().position(is_compaction).expect("a compaction request was sent");
    assert!(first_compaction >= 4, "not compacted early: {first_compaction}");
    for w in reqs[..first_compaction].windows(2) {
        let (a, b) = (strip_cache_control(&w[0].body["messages"]), strip_cache_control(&w[1].body["messages"]));
        let (a, b) = (a.as_array().unwrap(), b.as_array().unwrap());
        assert!(b.len() > a.len());
        assert_eq!(&b[..a.len()], &a[..], "messages are only appended");
    }
    // The compaction call is paid for, the summary replaces the old steps, the task prompt stays.
    assert!(run.compactions >= 1 && run.calls.iter().any(|c| c.kind == "compaction"));
    let after = &reqs[first_compaction + 1];
    assert!(after.body["messages"].as_array().unwrap().len() < reqs[first_compaction].body["messages"].as_array().unwrap().len());
    assert!(after.first_user_text().contains("SUMMARY-OF-WORK") && after.first_user_text().contains("do the thing"));
    // The compaction request carries the whole transcript (it is the largest request so far).
    assert!(reqs[first_compaction].message_count() >= reqs[first_compaction - 1].message_count());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arm_b_cuts_a_tool_output_at_the_shared_cap_and_never_compacts_below_the_threshold() {
    assert_eq!(TOOL_OUTPUT_CAP_CHARS, crate::telemetry::baseline::TOOL_OUTPUT_CAP_CHARS);
    assert_eq!(TOOL_OUTPUT_CAP_CHARS, 30_000);
    let t = tool_script(2);
    let mut lp = plain_loop(&t, 1_000_000, 40_000);
    let run = lp.run("go").await;
    assert_eq!((run.capped_outputs, run.compactions), (2, 0));
    let last = t.requests().pop().unwrap();
    let text = last.text();
    assert!(text.contains(&"x".repeat(TOOL_OUTPUT_CAP_CHARS)) && !text.contains(&"x".repeat(TOOL_OUTPUT_CAP_CHARS + 1)));
    assert!(text.contains("output cut at 30000 characters"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arm_b_retries_a_context_overflow_as_the_engine_does_and_fails_on_other_errors() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = Arc::clone(&n);
    let t = ScriptedTransport::new(move |req| {
        let done = req.body["messages"].as_array().map_or(0, |m| m.iter().filter(|m| m["role"] == "assistant").count());
        if done < 4 {
            return Reply::Tools(vec![(format!("c{}", req.index), "bash".into(), json!({}))]);
        }
        if n2.fetch_add(1, Ordering::SeqCst) == 0 {
            return Reply::Error(super::scripted::ProviderErrorKind::Overflow);
        }
        Reply::Text("recovered".into())
    });
    let mut lp = plain_loop(&t, 1_000_000, 100);
    let run = lp.run("go").await;
    assert_eq!((run.outcome, run.overflow_retries), (PlainOutcome::Completed, 1));
    let bad = ScriptedTransport::new(|_| Reply::Error(super::scripted::ProviderErrorKind::Transport("down".into())));
    let run = plain_loop(&bad, 1_000_000, 10).run("go").await;
    assert!(matches!(run.outcome, PlainOutcome::ProviderError(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_plain_tool_suite_never_folds_or_stubs_while_the_default_one_does() {
    let ws = tempfile::tempdir().unwrap();
    let body: String = (1..=300).map(|i| format!("line number {i}\n")).collect();
    write(&ws.path().join("big.txt"), &body);
    let ctx = ToolExecutionContext { principal: agd_core::policy::Principal::Continuum, taint: TaintLevel::LocalRepo, sandbox: None, tool_call_id: "t".into(), approval: None };
    let plain = crate::tools::BuiltInToolSuite::new(ws.path(), SharedBackend::new(agd_core::backend::InMemoryBackend::new())).with_plain_outputs();
    for _ in 0..2 {
        let out = plain.execute("fs_read", json!({"path": "big.txt", "hashlines": false}), &ctx).await.unwrap();
        assert!(out.content.contains("line number 300") && !out.content.contains("unchanged_residual") && !out.content.contains("auto_fold"));
        assert!(out.model_text.is_none() && out.baseline_full.is_none());
    }
    let normal = crate::tools::BuiltInToolSuite::new(ws.path(), SharedBackend::new(agd_core::backend::InMemoryBackend::new()));
    let folded = normal.execute("fs_read", json!({"path": "big.txt", "hashlines": false}), &ctx).await.unwrap();
    assert!(folded.content.contains("auto_fold") && !folded.content.contains("line number 300"));
}

// ----------------------------------------------------------------------------------------
// Both arms
// ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scripted_model_that_solves_passes_and_one_that_does_not_fails_on_both_arms() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let one = ts.iter().find(|t| t.name == "one").unwrap();
    let spend = Spend::new(100.0);
    for (model, solved) in [(reference_solver(&ts), true), (lazy_model(), false)] {
        let env = env_with(root.path(), &model);
        let b = runner::run_arm_b(&env, one, 0, &spend).await;
        let a = runner::run_arm_a(&env, &[one], 0, "a@100", 100, MemoryMode::Fresh, &spend).await.remove(0);
        for r in [&a, &b] {
            assert_eq!(r.solved, solved, "{} {:?} {}", r.label, r.outcome, r.detail);
            assert_eq!(r.outcome, if solved { Outcome::Solved } else { Outcome::CheckFailed });
            assert!(r.calls >= 1 && r.billed_usd > 0.0 && r.tokens.total() > 0, "usage and cost are recorded");
            assert_eq!(r.per_call.len() as u64, r.calls, "{}: one usage record per call", r.label);
        }
    }
    assert!(spend.spent() > 0.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_arms_offer_the_same_tools_and_run_in_isolated_directories() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let one = ts.iter().find(|t| t.name == "one").unwrap();
    // What the user's own permission files look like now.
    let user = agd_permissions::Dirs::from_env();
    let snap = |d: &Option<agd_permissions::Dirs>| -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
        d.iter()
            .flat_map(|d| [d.permissions_path(), d.secrets_path(), d.audit_path(), d.history_path()])
            .map(|p| {
                let m = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                (p, m)
            })
            .collect()
    };
    let before = snap(&user);
    let (ta, tb) = (reference_solver(&ts), reference_solver(&ts));
    let (ea, eb) = (env_with(root.path(), &ta), env_with(root.path(), &tb));
    let spend = Spend::new(100.0);
    let rd_a = RunDir::new().unwrap();
    let rd_b = RunDir::new().unwrap();
    assert_ne!(rd_a.path(), rd_b.path());
    let settings = runner::settings_a(&ea, one, "a@100", 100, None);
    let a = runner::a_step(&ea, &rd_a, one, &settings, 0, None, &spend).await;
    let b = runner::run_arm_b(&eb, one, 0, &spend).await;
    assert!(a.solved && b.solved, "{} {}", a.detail, b.detail);

    // The same built-in tools with identical definitions. Arm A's decider offers a subset of them
    // directly (and its memory and orchestration tools besides); arm B offers all seven.
    let tools_of = |t: &ScriptedTransport| t.requests()[0].body["tools"].as_array().cloned().unwrap();
    let (ta_tools, tb_tools) = (tools_of(&ta), tools_of(&tb));
    let builtin = ["fs_read", "fs_write", "fs_edit_hashline", "apply_patch", "search_code", "folder_open", "bash"];
    let names = |v: &[Value]| v.iter().filter_map(|d| d["name"].as_str().map(String::from)).collect::<Vec<_>>();
    assert_eq!(names(&tb_tools), builtin, "arm B: the full list of built-in tools, in the suite's order");
    let mut shared = 0;
    for def in &ta_tools {
        if let Some(same) = tb_tools.iter().find(|d| d["name"] == def["name"]) {
            assert_eq!(same, def, "tool {} is defined identically", def["name"]);
            shared += 1;
        }
    }
    assert!(shared >= 4, "arm A offers at least read, write, edit and bash directly: {:?}", names(&ta_tools));
    let a_names = names(&ta_tools);
    assert!(a_names.iter().any(|n| n == "shard_write") && !names(&tb_tools).iter().any(|n| n == "shard_write"), "only arm A has memory tools");
    // The tool results both arms saw for the same call are the same kind of text.
    let result_text = |t: &ScriptedTransport| t.requests().last().unwrap().text();
    assert!(result_text(&ta).contains("tool_result") && result_text(&tb).contains("tool_result"));

    // Isolation: arm A's permission engine wrote its audit log under its own run directory, and
    // nothing of the user's changed.
    assert!(rd_a.perm.audit_path().exists() && rd_a.perm.permissions_path().exists());
    assert!(rd_a.perm.config.starts_with(rd_a.path()) && rd_a.store.starts_with(rd_a.path()) && rd_a.workspace.starts_with(rd_a.path()));
    assert_eq!(snap(&user), before, "the user's permission files were not touched");
    if let Some(u) = &user {
        assert!(!rd_a.perm.config.starts_with(&u.config) && rd_a.perm.config != u.config);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_limits_and_timeouts_are_handled_and_counted_as_failures() {
    let root = tempfile::tempdir().unwrap();
    let mut ts = tasks(root.path());
    let spend = Spend::new(100.0);
    // Step limit: the model asks for a tool every time.
    {
        let one = ts.iter_mut().find(|t| t.name == "one").unwrap();
        one.limits.max_steps = 3;
        let forever = ScriptedTransport::new(|req| Reply::Tools(vec![(format!("c{}", req.index), "bash".into(), json!({"command": "true"}))]));
        let env = env_with(root.path(), &forever);
        let b = runner::run_arm_b(&env, one, 0, &spend).await;
        assert_eq!((b.outcome, b.solved, b.calls), (Outcome::StepLimit, false, 3));
        let a = runner::run_arm_a(&env, &[&*one], 0, "a@100", 100, MemoryMode::Fresh, &spend).await.remove(0);
        assert_eq!((a.outcome, a.solved), (Outcome::StepLimit, false), "{}", a.detail);
        assert!(a.calls <= 3 + 1);
        assert_eq!(a.settings.max_steps, b.settings.max_steps);
    }
    // Wall-clock limit: a command that outlives it.
    {
        let one = ts.iter_mut().find(|t| t.name == "one").unwrap();
        one.limits.max_steps = 8;
        one.limits.timeout_s = 2;
        let slow = ScriptedTransport::new(|req| Reply::Tools(vec![(format!("c{}", req.index), "bash".into(), json!({"command": "sleep 6"}))]));
        let env = env_with(root.path(), &slow);
        let b = runner::run_arm_b(&env, one, 0, &spend).await;
        assert_eq!((b.outcome, b.solved), (Outcome::Timeout, false), "{}", b.detail);
        assert!(b.wall_ms >= 2_000 && b.wall_ms < 6_000, "{}", b.wall_ms);
        let a = runner::run_arm_a(&env, &[&*one], 0, "a@100", 100, MemoryMode::Fresh, &spend).await.remove(0);
        assert_eq!((a.outcome, a.solved), (Outcome::Timeout, false), "{}", a.detail);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_unattended_setting_never_asks_never_leaves_the_folder_and_still_confines() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let one = ts.iter().find(|t| t.name == "one").unwrap();
    let outside = std::env::temp_dir().join(format!("agd-eval-outside-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&outside);
    let out = outside.to_string_lossy().into_owned();
    let script = ScriptedTransport::new(move |req| {
        let n = req.body["messages"].as_array().map_or(0, |m| m.iter().filter(|m| m["role"] == "assistant").count());
        let call = |name: &str, args: Value| Reply::Tools(vec![(format!("c{}", req.index), name.into(), args)]);
        match n {
            // A destructive command inside the folder: allowed without a question.
            0 => call("bash", json!({"command": "mkdir -p d && rm -rf d && echo destructive-ok"})),
            // A write outside the folder: refused, not asked about for ever.
            1 => call("fs_write", json!({"path": out, "content": "escaped"})),
            // A confined command cannot see the home directory.
            2 => call("bash", json!({"command": "ls ~ | wc -l"})),
            _ => Reply::Text("done".into()),
        }
    });
    let env = env_with(root.path(), &script);
    let spend = Spend::new(100.0);
    let started = std::time::Instant::now();
    let b = runner::run_arm_b(&env, one, 0, &spend).await;
    assert!(started.elapsed() < Duration::from_secs(20), "no approval blocked the run");
    assert_eq!(b.tool_calls, 3);
    assert_eq!(b.tool_errors, 1, "only the write outside the folder was refused: {}", b.detail);
    assert!(!outside.exists(), "nothing was written outside the task folder");
    let reqs = script.requests();
    let text = reqs.last().unwrap().text();
    assert!(text.contains("destructive-ok"), "the destructive command inside the folder ran without a question");
    // The same script on arm A.
    let env_a = env_with(root.path(), &script);
    let a = runner::run_arm_a(&env_a, &[one], 0, "a@100", 100, MemoryMode::Fresh, &spend).await.remove(0);
    assert!(!matches!(a.outcome, Outcome::Error | Outcome::Timeout), "{:?} {}", a.outcome, a.detail);
    assert!(!outside.exists());
}

// ----------------------------------------------------------------------------------------
// Budgets and memory
// ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_context_budget_is_applied_to_arm_a_and_recorded() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let one = ts.iter().find(|t| t.name == "one").unwrap();
    let t = reference_solver(&ts);
    let env = env_with(root.path(), &t);
    assert_eq!(env.window_tokens, 60_000);
    // The daemon is configured with the budget and reports it.
    let rd = RunDir::new().unwrap();
    materialize(one, &rd.workspace).unwrap();
    rd.write_permissions().unwrap();
    let cfg = runner::daemon_config(&env, &rd, one, 25);
    assert_eq!(cfg.agd_config.as_ref().unwrap().budget_tokens, 15_000);
    assert_eq!(cfg.max_steps_per_turn, Some(one.limits.max_steps));
    let daemon = crate::daemon::DaemonHost::start(cfg).await.unwrap();
    let (mut client, _) = crate::ipc::UnixIpcClient::connect_unix(&rd.socket, crate::ipc::ClientInfo::new("t", "0")).await.unwrap();
    match client.request(agd_proto::Request::ContextReport).await.unwrap() {
        agd_proto::Response::ContextReport { budget_tokens, .. } => assert_eq!(budget_tokens, 15_000),
        other => panic!("{other:?}"),
    }
    drop(client);
    daemon.shutdown().await.unwrap();
    // The recorded settings of each arm.
    let spend = Spend::new(100.0);
    let a25 = runner::run_arm_a(&env, &[one], 0, "a@25", 25, MemoryMode::Fresh, &spend).await.remove(0);
    let b = runner::run_arm_b(&env, one, 0, &spend).await;
    assert_eq!((a25.label.as_str(), a25.budget_pct, a25.settings.budget_tokens, a25.settings.window_tokens), ("a@25", Some(25), 15_000, 60_000));
    assert_eq!((b.label.as_str(), b.budget_pct, b.settings.budget_tokens, b.settings.tool_cap_chars, b.settings.compaction_pct), ("b", None, 60_000, Some(30_000), Some(80)));
    assert_eq!(a25.settings.timeout_s, b.settings.timeout_s);
    assert_eq!(a25.settings.overflow_retries, b.settings.overflow_retries);
    assert_eq!(a25.settings.http_timeout_ms, b.settings.http_timeout_ms);
    assert_eq!(a25.settings.system_text_chars, b.settings.system_text_chars);
}

/// The scripted model of the memory tests: reads `notes.py` first, then solves like the reference.
fn reading_solver(ts: &[Task]) -> ScriptedTransport {
    let table: Vec<(String, Vec<(String, String)>)> = ts.iter().map(|t| (t.prompt.clone(), reference_files(t))).collect();
    ScriptedTransport::new(move |req| {
        let msgs = req.body["messages"].as_array().cloned().unwrap_or_default();
        let mut at = None;
        for (i, m) in msgs.iter().enumerate() {
            let blocks = m["content"].as_array().cloned().unwrap_or_default();
            let text: String = blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
            if m["role"] == "user" && !blocks.iter().any(|b| b["type"] == "tool_result") && table.iter().any(|(p, _)| text.contains(p.as_str())) {
                at = Some((i, text));
            }
        }
        let Some((i, prompt)) = at else { return Reply::Text("?".into()) };
        let n = msgs[i + 1..].iter().filter(|m| m["role"] == "assistant").count();
        let files = &table.iter().find(|(p, _)| prompt.contains(p.as_str())).unwrap().1;
        let id = format!("c{}", req.index);
        match n {
            0 => Reply::Tools(vec![(id, "fs_read".into(), json!({"path": "notes.py", "hashlines": false}))]),
            k if k <= files.len() => Reply::Tools(vec![(id, "fs_write".into(), json!({"path": files[k - 1].0, "content": files[k - 1].1}))]),
            _ => Reply::Text("I concluded: use the simple approach.".into()),
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_carried_and_reset_differ_in_what_the_second_tasks_first_prompt_contains() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let steps: Vec<&Task> = ts.iter().filter(|t| t.is_sequence()).collect();
    assert_eq!(steps.len(), 2);
    let spend = Spend::new(100.0);
    let mut seen = Vec::new();
    for mode in [MemoryMode::Carried, MemoryMode::Reset] {
        let t = reading_solver(&ts);
        let env = env_with(root.path(), &t);
        let runs = runner::run_arm_a(&env, &steps, 0, "memory", 100, mode, &spend).await;
        assert!(runs.iter().all(|r| r.solved), "{mode:?}: {:?}", runs.iter().map(|r| (&r.outcome, &r.detail)).collect::<Vec<_>>());
        assert_eq!(runs.iter().map(|r| r.step_in_sequence).collect::<Vec<_>>(), [Some(1), Some(2)]);
        let first_of_step2 = t.requests().into_iter().find(|r| r.text().contains("marker-S2")).expect("step 2 was prompted");
        seen.push((first_of_step2.text().contains("marker-S1"), first_of_step2.message_count()));
    }
    assert!(seen[0].0, "carried: the second task's first prompt still holds the first task");
    assert!(!seen[1].0, "reset: it does not");
    assert!(seen[0].1 > seen[1].1);
}

#[test]
fn damage_changes_a_stated_share_of_the_remembered_files_and_reverses_a_remembered_decision() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ws) = (dir.path().join("store"), dir.path().join("ws"));
    let files = [("a.py", "x = 1\n"), ("b.py", "y = 2\n"), ("c.rs", "fn c() {}\n"), ("d.txt", "data\n")];
    for (n, t) in files {
        write(&ws.join(n), t);
    }
    let project = ShardId::Project("p".into());
    {
        let mut b = AexBackend::open(&store).unwrap();
        for (n, _) in files {
            b.put_in_place(&project, &keys::observed(n), Prop::Json, b"{}").unwrap();
        }
        b.put_in_place(&project, "decisions/format", Prop::Text, b"use dashes in slugs").unwrap();
        b.flush().unwrap();
    }
    let changed = |ws: &Path| files.iter().filter(|(n, t)| std::fs::read_to_string(ws.join(n)).unwrap() != *t).map(|(n, _)| n.to_string()).collect::<Vec<_>>();

    // Share 0: nothing is made stale, the decision is still reversed.
    let rec0 = super::damage::apply_damage(&store, &ws, 0.0, 1).unwrap();
    assert_eq!((rec0.facts_observed, rec0.facts_stale, changed(&ws).len()), (4, 0, 0));
    assert_eq!(rec0.decision_reversed, "memory_note");
    {
        let b = AexBackend::open(&store).unwrap();
        let fact = b.get(&project, "decisions/format", &Prop::Text).unwrap().unwrap();
        let text = String::from_utf8(fact.value).unwrap();
        assert!(text.starts_with("REVERSED, no longer true") && text.ends_with("use dashes in slugs"), "{text}");
    }
    // Share 0.5: ceil(0.5 * 4) = 2 facts are targeted; a .txt file cannot take a harmless line.
    let rec = super::damage::apply_damage(&store, &ws, 0.5, 2).unwrap();
    assert_eq!(rec.facts_stale + rec.facts_skipped, 2);
    assert_eq!(rec.files_changed, changed(&ws));
    for n in &rec.files_changed {
        assert!(std::fs::read_to_string(ws.join(n)).unwrap().contains("edited by someone else"));
    }
    assert!(!changed(&ws).contains(&"d.txt".to_string()));
    // The same seed gives the same damage.
    let ws2 = dir.path().join("ws2");
    for (n, t) in files {
        write(&ws2.join(n), t);
    }
    let again = super::damage::apply_damage(&store, &ws2, 0.5, 2).unwrap();
    assert_eq!(again.files_changed, rec.files_changed);
    // Share 1: every observed fact is targeted (three files change, the .txt one is skipped).
    let ws3 = dir.path().join("ws3");
    for (n, t) in files {
        write(&ws3.join(n), t);
    }
    let all = super::damage::apply_damage(&store, &ws3, 1.0, 3).unwrap();
    assert_eq!((all.facts_stale, all.facts_skipped), (3, 1));
}

#[test]
fn the_damaged_arm_records_what_the_store_reports_stale_and_what_the_mind_rechecked() {
    use agd_core::backend::OBSERVED_CONTENT_PROP;
    let files = [("a.py", "x = 1\n"), ("b.py", "y = 2\n"), ("c.rs", "fn c() {}\n"), ("d.txt", "data\n")];
    let hash = |t: &str| blake3::hash(t.as_bytes()).to_hex().to_string();
    let project = ShardId::Project("p".into());
    let setup = |dir: &Path| -> (std::path::PathBuf, std::path::PathBuf) {
        let (store, ws) = (dir.join("store"), dir.join("ws"));
        for (n, t) in files {
            write(&ws.join(n), t);
        }
        let mut b = AexBackend::open(&store).unwrap();
        for (n, t) in files {
            let o = agd_core::schema::ObservedFile { relpath: n.into(), blake3_hex: hash(t), mtime_ns: 1, size: t.len() as u64, slice: None };
            b.put_in_place(&project, &keys::observed(n), Prop::Json, &serde_json::to_vec(&o).unwrap()).unwrap();
            b.put_in_place(&project, &keys::observed(n), Prop::Custom(OBSERVED_CONTENT_PROP.into()), hash(t).as_bytes()).unwrap();
        }
        for (key, from) in [("notes/a", "a.py"), ("notes/c", "c.rs"), ("notes/d", "d.txt")] {
            b.put_derived(&project, key, Prop::Text, format!("about {from}").as_bytes(), &[from.to_string()]).unwrap();
        }
        b.put_in_place(&project, "notes/plain", Prop::Text, b"about nothing in particular").unwrap();
        b.flush().unwrap();
        (store, ws)
    };

    // Damage with share 1: a.py, b.py and c.rs change on disk (d.txt cannot take a harmless line).
    // The store then reports the notes written from a.py and c.rs stale, and not the other two.
    let dir = tempfile::tempdir().unwrap();
    let (store, ws) = setup(dir.path());
    let mut rec = super::damage::apply_damage(&store, &ws, 1.0, 7).unwrap();
    assert_eq!(rec.facts_stale, 3);
    assert_eq!(rec.notes_stale, 2);
    let mut keys_stale: Vec<(String, String)> = rec.stale_note_checks.iter().map(|c| (c.key.clone(), c.path.clone())).collect();
    keys_stale.sort();
    assert_eq!(keys_stale, vec![("notes/a".to_string(), "a.py".to_string()), ("notes/c".to_string(), "c.rs".to_string())]);
    assert_eq!((rec.notes_rechecked, rec.notes_unverified), (None, None), "not assessed before the run");
    {
        let b = AexBackend::open(&store).unwrap();
        let mut now: Vec<String> = b.stale_notes(&project).unwrap().into_iter().map(|n| n.key).collect();
        now.sort();
        assert_eq!(now, vec!["notes/a", "notes/c"], "the reversal, which may rewrite one note, comes after the reading");
    }

    // The mind did nothing about them: both are acted on unverified.
    let mut idle = rec.clone();
    super::damage::assess_after_run(&store, &mut idle).unwrap();
    assert_eq!((idle.notes_rechecked, idle.notes_unverified), (Some(0), Some(2)));

    // It wrote notes/a again, and read c.rs again (the observed fact now holds the damaged hash).
    {
        let mut b = AexBackend::open(&store).unwrap();
        b.put_in_place(&project, "notes/a", Prop::Text, b"a.py, checked again").unwrap();
        let damaged = std::fs::read_to_string(ws.join("c.rs")).unwrap();
        let o = agd_core::schema::ObservedFile { relpath: "c.rs".into(), blake3_hex: hash(&damaged), mtime_ns: 2, size: damaged.len() as u64, slice: None };
        b.put_in_place(&project, &keys::observed("c.rs"), Prop::Json, &serde_json::to_vec(&o).unwrap()).unwrap();
        b.flush().unwrap();
    }
    super::damage::assess_after_run(&store, &mut rec).unwrap();
    assert_eq!((rec.notes_rechecked, rec.notes_unverified), (Some(2), Some(0)));
    // The record round-trips with the new fields (and an old record without them reads).
    let json = serde_json::to_string(&rec).unwrap();
    let back: super::damage::DamageRecord = serde_json::from_str(&json).unwrap();
    assert_eq!(back, rec);
    let mut old: serde_json::Value = serde_json::from_str(&json).unwrap();
    for f in ["notes_stale", "stale_note_checks", "notes_rechecked", "notes_unverified"] {
        old.as_object_mut().unwrap().remove(f);
    }
    let old: super::damage::DamageRecord = serde_json::from_value(old).unwrap();
    assert_eq!((old.notes_stale, old.notes_rechecked), (0, None));
}

#[test]
fn without_notes_the_previous_conclusion_is_reversed_and_without_either_nothing_is() {
    let dir = tempfile::tempdir().unwrap();
    let (store, ws) = (dir.path().join("store"), dir.path().join("ws"));
    std::fs::create_dir_all(&ws).unwrap();
    {
        let mut b = AexBackend::open(&store).unwrap();
        let model = ModelId::new(ProviderId::Anthropic, "m");
        let ex = StreamExchange {
            node: None,
            seq: 1,
            source: InputSource::InteractiveUser,
            user_text: "task".into(),
            pre_turn_context: None,
            images: Vec::new(),
            taint: TaintLevel::TrustedUser,
            steps: vec![AssistantStep { model, blocks: vec![ContentBlock::Text { text: "I chose approach X.".into() }], tool_results: vec![], post_tool_notices: vec![] }],
            outcome: TurnOutcome::Completed,
            timestamp_ms: 0,
        };
        b.put_in_place(&ShardId::Continuum, &keys::stream(1), Prop::Json, &serde_json::to_vec(&ex).unwrap()).unwrap();
        b.flush().unwrap();
    }
    let rec = super::damage::apply_damage(&store, &ws, 0.5, 1).unwrap();
    assert_eq!(rec.decision_reversed, "previous_conclusion");
    let b = AexBackend::open(&store).unwrap();
    let f = b.get(&ShardId::Continuum, &keys::stream(1), &Prop::Json).unwrap().unwrap();
    let ex: StreamExchange = serde_json::from_slice(&f.value).unwrap();
    assert!(matches!(&ex.steps[0].blocks[0], ContentBlock::Text { text } if text.starts_with("REVERSED") && text.ends_with("I chose approach X.")));
    let empty = dir.path().join("empty");
    let rec = super::damage::apply_damage(&empty, &ws, 0.5, 1).unwrap();
    assert_eq!((rec.decision_reversed.as_str(), rec.facts_observed), ("none", 0));
    assert!(rec.note.contains("no decision to reverse"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_run_hands_the_mind_the_stale_file_and_the_reversed_conclusion() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let steps: Vec<&Task> = ts.iter().filter(|t| t.is_sequence()).collect();
    let t = reading_solver(&ts);
    let env = env_with(root.path(), &t);
    let spend = Spend::new(100.0);
    let runs = runner::run_arm_a(&env, &steps, 0, "damaged", 100, MemoryMode::Damaged, &spend).await;
    assert!(runs[0].damage.is_none(), "the first step has nothing to damage");
    let d = runs[1].damage.as_ref().expect("the second step is damaged");
    assert_eq!((d.facts_observed >= 1, d.facts_stale >= 1), (true, true), "{d:?}");
    assert!(d.files_changed.contains(&"notes.py".to_string()));
    assert_ne!(d.decision_reversed, "none");
    // What the mind sees in step 2: the file it reads carries the outside change, and its own
    // earlier conclusion is reversed.
    let step2: Vec<ScriptedRequest> = t.requests().into_iter().filter(|r| r.text().contains("marker-S2")).collect();
    assert!(step2.iter().any(|r| r.text().contains("edited by someone else")));
    assert!(step2.iter().any(|r| r.text().contains("REVERSED, no longer true")));
    assert!(runs[1].solved, "the damage is harmless to the check: {:?} {}", runs[1].outcome, runs[1].detail);
}

// ----------------------------------------------------------------------------------------
// The invocation: plan, cap, files, the daemon reading the result, the key, the self-test
// ----------------------------------------------------------------------------------------

async fn invoke(o: &EvalOptions, t: Option<Arc<dyn HttpTransport>>) -> (String, super::EvalOutcome) {
    let mut sink: Vec<u8> = Vec::new();
    let mut confirm = |_: &str| true;
    let outcome = {
        let mut io = EvalIo { out: &mut sink, confirm: &mut confirm };
        super::run(o, t, &mut io).await.unwrap()
    };
    (String::from_utf8_lossy(&sink).into_owned(), outcome)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dry_run_prints_the_plan_and_the_estimate_and_makes_no_call() {
    let root = tempfile::tempdir().unwrap();
    let t = reference_solver(&tasks(root.path()));
    let mut o = options(root.path());
    o.dry_run = true;
    o.arms = ArmSet::parse("a,b,memory,damaged").unwrap();
    o.budgets = vec![100, 50, 25];
    o.repeats = 3;
    let (text, out) = invoke(&o, Some(Arc::new(t.clone()))).await;
    assert!(out.dry_run && out.result.is_none());
    assert_eq!(t.call_count(), 0, "no model call");
    assert!(!o.results_dir.exists() && !o.store_dir.exists(), "no file written");
    for needle in ["agd eval plan", "a@100", "a@50", "a@25", "memory_carried", "memory_reset", "damaged", "assumptions of the estimate", "spending cap", "total"] {
        assert!(text.contains(needle), "{needle} in:\n{text}");
    }
    // tasks x arms x budgets x repeats: 3 repeats of (one: b + 3 budgets) plus the sequence arms.
    let plan = super::plan::build_plan(&super::plan::PlanInput { tasks: &tasks(root.path()), arms: o.arms, budgets: &o.budgets, repeats: 3, window_tokens: 60_000, pricing: ModelPricing::for_model(&ModelId::new(ProviderId::Anthropic, "m")) });
    let singles = plan.iter().filter(|p| matches!(p.unit, super::plan::Unit::B { .. } | super::plan::Unit::A { .. })).count();
    assert_eq!(singles, 3 /* tasks */ * 3 /* repeats */ * (1 + 3));
    assert_eq!(plan.len() - singles, 3 /* repeats */ * 3 /* carried, reset, damaged */);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_confirmation_runs_nothing() {
    let root = tempfile::tempdir().unwrap();
    let t = reference_solver(&tasks(root.path()));
    let mut o = options(root.path());
    o.yes = false;
    let mut sink: Vec<u8> = Vec::new();
    let mut asked = Vec::new();
    let mut confirm = |q: &str| {
        asked.push(q.to_string());
        false
    };
    let out = {
        let mut io = EvalIo { out: &mut sink, confirm: &mut confirm };
        super::run(&o, Some(Arc::new(t.clone())), &mut io).await.unwrap()
    };
    assert!(out.declined && t.call_count() == 0);
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("$1.00"), "{}", asked[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_spending_cap_stops_the_invocation_cleanly_and_reports_what_completed() {
    let root = tempfile::tempdir().unwrap();
    let t = reference_solver(&tasks(root.path()));
    let mut o = options(root.path());
    o.only = vec!["one".into()];
    o.repeats = 6;
    o.max_usd = 0.012; // a run costs a few thousandths of a dollar with this scripted usage
    let (text, out) = invoke(&o, Some(Arc::new(t))).await;
    let f = out.result.expect("a result is written even when stopped");
    assert!(!f.complete && f.runs_finished > 0 && f.runs_finished < f.runs_planned, "{} of {}", f.runs_finished, f.runs_planned);
    assert!(f.stopped_reason.as_deref().unwrap().contains("spending cap"));
    assert_eq!(f.runs_not_finished, f.runs_planned - f.runs_finished);
    assert!(f.spent_usd >= 0.012 && f.spent_usd < 0.012 + 0.02, "the cap is exceeded by at most one run: {}", f.spent_usd);
    assert!(out.result_path.unwrap().exists());
    assert!(text.contains("STOPPED EARLY"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_result_file_has_every_run_and_setting_and_the_daemon_reads_latest_json_into_report_verified() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let t = reference_solver(&ts);
    let mut o = options(root.path());
    o.budgets = vec![100, 50];
    o.repeats = 2;
    o.arms = ArmSet::parse("a,b,memory").unwrap();
    let (text, out) = invoke(&o, Some(Arc::new(t))).await;
    let f = out.result.unwrap();
    // Schema: model, price source and date, settings, every run.
    let file: Value = serde_json::from_slice(&std::fs::read(out.result_path.as_ref().unwrap()).unwrap()).unwrap();
    for k in ["schema", "date", "model", "price_source", "price_per_mtok_usd", "window_tokens", "arms", "budgets_pct", "repeats", "max_usd", "spent_usd", "complete", "stats", "tasks", "definitions", "summary", "runs"] {
        assert!(file.get(k).is_some(), "{k}");
    }
    assert_eq!(file["model"], MODEL);
    assert!(file["price_source"].as_str().unwrap().contains("2026") || file["price_source"].as_str().unwrap().contains("default"));
    // 3 tasks x (b + 2 budgets) x 2 repeats = 18, plus the sequence arms: carried + reset, 2 steps each, x2 = 8.
    assert_eq!(file["runs"].as_array().unwrap().len(), 26);
    let run0 = &file["runs"][0];
    for k in ["task", "arm", "label", "repeat", "outcome", "solved", "calls", "tokens", "billed_usd", "wall_ms", "per_call", "settings"] {
        assert!(run0.get(k).is_some(), "{k}");
    }
    for k in ["input", "cached_read", "cache_write", "output", "reasoning"] {
        assert!(run0["tokens"].get(k).is_some(), "{k}");
    }
    for label in ["a@100", "a@50", "b", "memory_carried", "memory_reset"] {
        assert!(f.summary.per_arm.contains_key(label), "{label}");
    }
    assert_eq!(f.summary.retention.iter().map(|p| p.budget_pct).collect::<Vec<_>>(), [100, 50]);
    assert!(!f.summary.comparisons.is_empty(), "memory carried against reset");
    assert!(text.contains("RETENTION CURVE") && text.contains("MEMORY") && text.contains("claim"), "{text}");

    // The daemon reads the summary from <store_dir>/eval/latest.json into report.verified.
    let latest = out.latest_path.unwrap();
    assert_eq!(latest, o.store_dir.join("eval").join("latest.json"));
    let v: agd_proto::VerifiedResult = serde_json::from_slice(&std::fs::read(&latest).unwrap()).unwrap();
    let detail = v.detail.as_ref().expect("detail");
    assert_eq!((v.model.as_str(), v.repeats, detail.retention.len()), (MODEL, 2, 2));
    assert!(detail.comparisons.iter().any(|c| c.name == "memory_carried vs memory_reset"));
    let mut agd = AgdConfig { default_model: MODEL.into(), ..AgdConfig::default() };
    agd.providers.anthropic.api_key = Some("sk-ant-test-0000000000".into());
    let sock = root.path().join("d.sock");
    let cfg = crate::daemon::DaemonHostConfig::new(&sock, &o.store_dir)
        .with_workspace_root(root.path())
        .with_agd_config(agd)
        .with_transport_override(Arc::new(MockTransport::new()))
        .with_permission_dirs(RunDir::new().unwrap().perm.clone());
    let daemon = crate::daemon::DaemonHost::start(cfg).await.unwrap();
    let (mut client, _) = crate::ipc::UnixIpcClient::connect_unix(&sock, crate::ipc::ClientInfo::new("t", "0")).await.unwrap();
    let report = match client.request(agd_proto::Request::AgathoReport { window: agd_proto::AgathoWindow::Day }).await.unwrap() {
        agd_proto::Response::AgathoReport { report } => *report,
        other => panic!("{other:?}"),
    };
    assert_eq!(report.verified, Some(v));
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[test]
fn a_run_without_a_provider_key_fails_before_anything_with_a_clear_message_and_prints_no_key() {
    let root = tempfile::tempdir().unwrap();
    let mut o = options(root.path());
    o.key_env = Some("AGD_EVAL_TEST_KEY_THAT_IS_NOT_SET".into());
    let err = make_env(&o, None).err().expect("no key").to_string();
    assert!(err.contains("no API key") && err.contains("AGD_EVAL_TEST_KEY_THAT_IS_NOT_SET") && err.contains("not spent anything"), "{err}");
    // And through the whole entry point: nothing is created.
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let res = rt.block_on(async {
        let mut sink: Vec<u8> = Vec::new();
        let mut confirm = |_: &str| true;
        let mut io = EvalIo { out: &mut sink, confirm: &mut confirm };
        super::run(&o, None, &mut io).await
    });
    assert!(res.is_err() && !o.results_dir.exists() && !o.store_dir.exists());
    // A dry run calls nothing and needs no key.
    let mut dry = o.clone();
    dry.dry_run = true;
    assert!(make_env(&dry, None).is_ok());
    // A placeholder key given to a scripted run is accepted and never shown.
    let ok = make_env(&options(root.path()), Some(Arc::new(MockTransport::new()))).unwrap();
    assert!(!format!("{}", ok.model).contains("sk-"));
}

#[test]
fn the_window_comes_from_the_saved_catalogue_then_the_built_in_table() {
    let dir = tempfile::tempdir().unwrap();
    let syn = ModelId::new(ProviderId::Synthetic, "syn:small:text");
    assert_eq!(super::window_for(&syn, None, None).0, 196_608);
    assert_eq!(super::window_for(&syn, Some(1234), None), (1234, "--window".into()));
    let unknown = ModelId::new(ProviderId::OpenAi, "some-new-model");
    assert_eq!(super::window_for(&unknown, None, None).0, 128_000);
    let path = dir.path().join("pricing.json");
    let mut file = crate::prices::PriceFile::default();
    file.set_provider("openai", 1, &[agd_providers::catalogue::CatalogueModel { id: "some-new-model".into(), price: None, context_length: Some(400_000) }]);
    crate::prices::save_prices(&path, &file).unwrap();
    let (w, src) = super::window_for(&unknown, None, Some(&path));
    assert_eq!(w, 400_000);
    assert!(src.starts_with("saved catalogue"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eval_self_test_passes() {
    let tasks = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/tasks");
    let mut out: Vec<u8> = Vec::new();
    let res = super::selftest::run(&tasks, &mut out).await;
    let text = String::from_utf8_lossy(&out);
    assert!(res.is_ok(), "{res:?}\n{text}");
    assert!(text.contains("self-test passed"));
}

#[test]
fn make_env_does_not_demand_api_key_for_local_while_demanding_key_for_synthetic() {
    let root = tempfile::tempdir().unwrap();

    // Pure local tiering succeeds without any API key env var.
    let mut local_only = options(root.path());
    local_only.model = Some("local:default".into());
    local_only.fast_model = Some("local:qwen3-8b".into());
    local_only.router_model = Some("local:default".into());
    local_only.key_env = Some("AGD_EVAL_TEST_KEY_THAT_IS_NOT_SET".into());
    let local_env = make_env(&local_only, None).expect("local models require no API key");
    assert_eq!(local_env.model, "local:default");
    assert_eq!(local_env.agd_config.decider.fast_model.as_deref(), Some("local:qwen3-8b"));
    assert_eq!(local_env.agd_config.decider.router_model.as_deref(), Some("local:default"));
    assert!(local_env.agd_config.decider.enabled);

    // Cross-provider: synthetic frontier + local fast still demands the synthetic key (not local).
    let mut syn_plus_local = options(root.path());
    syn_plus_local.model = Some("synthetic:syn:large:text".into());
    syn_plus_local.fast_model = Some("local:default".into());
    syn_plus_local.router_model = Some("local:default".into());
    syn_plus_local.key_env = Some("AGD_EVAL_TEST_KEY_THAT_IS_NOT_SET".into());
    let err = make_env(&syn_plus_local, None)
        .err()
        .expect("synthetic model requires API key")
        .to_string();
    assert!(err.contains("provider `synthetic`"), "{err}");
    assert!(err.contains("AGD_EVAL_TEST_KEY_THAT_IS_NOT_SET"), "{err}");

    // Cross-provider: local frontier + synthetic fast demands the synthetic key.
    let mut local_plus_syn = options(root.path());
    local_plus_syn.model = Some("local:default".into());
    local_plus_syn.fast_model = Some("synthetic:syn:small:text".into());
    local_plus_syn.key_env = Some("AGD_EVAL_TEST_KEY_THAT_IS_NOT_SET".into());
    let err2 = make_env(&local_plus_syn, None)
        .err()
        .expect("synthetic fast_model requires API key")
        .to_string();
    assert!(err2.contains("provider `synthetic`"), "{err2}");

    // Invalid tier model spec fails cleanly.
    let mut bad_tier = options(root.path());
    bad_tier.fast_model = Some("bogus_provider:m".into());
    assert!(make_env(&bad_tier, Some(Arc::new(MockTransport::new()))).is_err());
}

#[test]
fn daemon_config_propagates_decider_models_and_enabled_flag_and_resolves_cross_provider_aliases() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let one = ts.iter().find(|t| t.name == "one").unwrap();
    let rd = RunDir::new().unwrap();

    let mut o = options(root.path());
    o.model = Some("synthetic:syn:large:text".into());
    o.fast_model = Some("local:default".into());
    o.deep_model = Some("anthropic:claude-opus-4-1".into());
    o.router_model = Some("local:qwen3-8b".into());
    o.no_tiering = false;
    let env = make_env(&o, Some(Arc::new(MockTransport::new()))).unwrap();

    let cfg = runner::daemon_config(&env, &rd, one, 100);
    let agd = cfg.agd_config.as_ref().expect("agd_config present");
    assert!(agd.decider.enabled);
    assert_eq!(agd.decider.fast_model.as_deref(), Some("local:default"));
    assert_eq!(agd.decider.deep_model.as_deref(), Some("anthropic:claude-opus-4-1"));
    assert_eq!(agd.decider.router_model.as_deref(), Some("local:qwen3-8b"));

    // All cross-provider endpoints & aliases resolve on the router built from agd_config.
    let router = agd.build_model_router(Arc::new(MockTransport::new()));
    assert_eq!(
        router.resolve_alias("synthetic:syn:large:text").unwrap().1,
        ModelId::new(ProviderId::Synthetic, "syn:large:text")
    );
    assert_eq!(
        router.resolve_alias("local:default").unwrap().1,
        ModelId::new(ProviderId::Local, "default")
    );
    assert_eq!(
        router.resolve_alias("anthropic:claude-opus-4-1").unwrap().1,
        ModelId::new(ProviderId::Anthropic, "claude-opus-4-1")
    );
    assert_eq!(
        router.resolve_alias("local:qwen3-8b").unwrap().1,
        ModelId::new(ProviderId::Local, "qwen3-8b")
    );

    // `--no-tiering` disables decider routing while still preserving model fields.
    o.no_tiering = true;
    let env_off = make_env(&o, Some(Arc::new(MockTransport::new()))).unwrap();
    let cfg_off = runner::daemon_config(&env_off, &rd, one, 100);
    let agd_off = cfg_off.agd_config.as_ref().expect("agd_config present");
    assert!(!agd_off.decider.enabled);
    assert_eq!(agd_off.decider.fast_model.as_deref(), Some("local:default"));
    assert_eq!(agd_off.decider.deep_model.as_deref(), Some("anthropic:claude-opus-4-1"));
    assert_eq!(agd_off.decider.router_model.as_deref(), Some("local:qwen3-8b"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arm_a_routes_to_fast_model_while_arm_b_stays_single_frontier_model() {
    let root = tempfile::tempdir().unwrap();
    let ts = tasks(root.path());
    let one = ts.iter().find(|t| t.name == "one").unwrap();
    let spend = Spend::new(100.0);

    // Tiering enabled: Arm A should route the short task `one` to `fast_model`, while Arm B
    // remains on the single frontier `model`.
    let t_a = reference_solver(&ts);
    let t_b = reference_solver(&ts);
    let mut o_tiered = options(root.path());
    o_tiered.model = Some("synthetic:syn:large:text".into());
    o_tiered.fast_model = Some("synthetic:syn:small:text".into());

    let env_a = make_env(&o_tiered, Some(Arc::new(t_a.clone()) as Arc<dyn HttpTransport>)).unwrap();
    let env_b = make_env(&o_tiered, Some(Arc::new(t_b.clone()) as Arc<dyn HttpTransport>)).unwrap();
    let a = runner::run_arm_a(&env_a, &[one], 0, "a@100", 100, MemoryMode::Fresh, &spend)
        .await
        .remove(0);
    let b = runner::run_arm_b(&env_b, one, 0, &spend).await;
    assert!(a.solved && b.solved, "a={} b={}", a.detail, b.detail);
    let a_models: Vec<String> = t_a
        .requests()
        .iter()
        .filter_map(|r| r.body["model"].as_str().map(String::from))
        .collect();
    let b_models: Vec<String> = t_b
        .requests()
        .iter()
        .filter_map(|r| r.body["model"].as_str().map(String::from))
        .collect();
    assert!(!a_models.is_empty() && a_models.iter().all(|m| m == "syn:small:text"), "Arm A models: {a_models:?}");
    assert!(!b_models.is_empty() && b_models.iter().all(|m| m == "syn:large:text"), "Arm B models: {b_models:?}");

    // `--no-tiering`: Arm A stays on the frontier `model`.
    let t_a_off = reference_solver(&ts);
    o_tiered.no_tiering = true;
    let env_off = make_env(&o_tiered, Some(Arc::new(t_a_off.clone()) as Arc<dyn HttpTransport>)).unwrap();
    let a_off = runner::run_arm_a(&env_off, &[one], 0, "a@100", 100, MemoryMode::Fresh, &spend)
        .await
        .remove(0);
    assert!(a_off.solved, "a_off={}", a_off.detail);
    let a_off_models: Vec<String> = t_a_off
        .requests()
        .iter()
        .filter_map(|r| r.body["model"].as_str().map(String::from))
        .collect();
    assert!(!a_off_models.is_empty() && a_off_models.iter().all(|m| m == "syn:large:text"), "Arm A no-tiering models: {a_off_models:?}");
}

