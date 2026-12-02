//! Notes the mind writes with `shard_write ... from: [paths]` are derivations of the content facts
//! of those files: the store says which are stale, the materialised memory marks them, and only
//! that mark changes what the model is sent. On a local and on a homed store.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agd_aex::home::MemHome;
use agd_aex::{AexBackend, AexConfig, DynHome, HomedOptions, StoreDurability};
use agd_core::backend::{ContinuumBackend, StaleNote};
use agd_core::policy::Principal;
use agd_core::resolve::{CachePolicy, MaterializeInput, PromptPlan, Resolve};
use agd_core::schema::{ModelId, ProviderId, ShardId, TaintLevel};
use agd_providers::anthropic::{AnthropicConfig, AnthropicDialect};
use agd_providers::router::{EndpointProfile, LocalSlotPolicy, ModelRouter};
use agd_providers::types::MockTransport;
use serde_json::json;

use crate::effector::testing::RecordingEffector;
use crate::engine::{
    SharedBackend, ToolExecutionContext, ToolExecutor, ToolRegistry, load_tier1_mounts,
    stale_note_suffix,
};
use crate::orchestration_tools::{OrchestrationToolSuite, TOOL_SHARD_WRITE};
use crate::scheduler::IntentionScheduler;
use crate::tools::{BuiltInToolSuite, TOOL_FS_READ, TOOL_FS_WRITE};

const PROJECT: &str = "proj-test";

fn ctx() -> ToolExecutionContext {
    ToolExecutionContext {
        principal: Principal::Continuum,
        taint: TaintLevel::TrustedUser,
        sandbox: None,
        tool_call_id: "tc".into(),
        approval: None,
    }
}

fn router() -> Arc<ModelRouter> {
    let dialect = Arc::new(AnthropicDialect::new(AnthropicConfig::anthropic(
        "sk-ant-test-key",
    )));
    let model = ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6");
    Arc::new(
        ModelRouter::new(Arc::new(MockTransport::new()))
            .with_endpoint(EndpointProfile::new(
                "anthropic-main",
                ProviderId::Anthropic,
                dialect,
                LocalSlotPolicy::UnboundedPool,
            ))
            .with_alias("sonnet", "anthropic-main", model),
    )
}

struct World {
    rec: Arc<RecordingEffector>,
    backend: SharedBackend<AexBackend>,
    builtin: Arc<BuiltInToolSuite<AexBackend>>,
    notes: OrchestrationToolSuite<AexBackend>,
    project: ShardId,
}

fn world(backend: AexBackend, tmp: &std::path::Path) -> World {
    let rec = Arc::new(RecordingEffector::new(&[
        ("/ws/src/a.rs", "fn a() {}\n"),
        ("/ws/src/b.rs", "fn b() {}\n"),
    ]));
    let backend = SharedBackend::new(backend);
    let builtin = Arc::new(
        BuiltInToolSuite::new("/ws", backend.clone())
            .with_effector(rec.clone())
            .with_project_id(PROJECT),
    );
    let notes = OrchestrationToolSuite::new(
        tmp,
        backend.clone(),
        Arc::new(Mutex::new(IntentionScheduler::new())),
        router(),
        "sonnet",
    )
    .with_builtin_tools(builtin.clone());
    World {
        rec,
        backend,
        builtin,
        notes,
        project: ShardId::Project(PROJECT.into()),
    }
}

impl World {
    async fn read(&self, path: &str) {
        let out = self
            .builtin
            .execute(TOOL_FS_READ, json!({ "path": path }), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
    }

    async fn note(&self, key: &str, content: &str, from: &[&str]) -> String {
        let mut args =
            json!({ "shard": format!("project:{PROJECT}"), "key": key, "content": content });
        if !from.is_empty() {
            args["from"] = json!(from);
        }
        let out = self
            .notes
            .execute(TOOL_SHARD_WRITE, args, &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        out.content
    }

    fn stale(&self) -> Vec<(String, String)> {
        self.backend
            .stale_notes(&self.project)
            .unwrap()
            .into_iter()
            .map(|n: StaleNote| (n.key, n.changed))
            .collect()
    }

    /// The memory as Tier 1 renders it: the project mounted into the continuum.
    fn plan(&mut self) -> PromptPlan {
        let mut b = self.backend.clone();
        if b.mounts(&ShardId::Continuum).unwrap().is_empty() {
            let head = b.head_time(&self.project).unwrap();
            b.mount(&ShardId::Continuum, "project", &self.project, head, true)
                .unwrap();
        }
        let mut registry = ToolRegistry::new();
        self.notes.register_into(&mut registry);
        let input = MaterializeInput {
            now_ms: 1_000,
            last_turn_ms: Some(1_000),
            target_model: ModelId::new(ProviderId::Anthropic, "claude-sonnet-4-6"),
            last_model: None,
            supports_vision: false,
            budget_tokens: 100_000,
            chars_per_token: 4.0,
            frozen_tools: registry.frozen_tools(),
            tier0_core: vec![("identity".into(), "the mind".into())],
            tier1_preface: None,
            tier1_mounts: load_tier1_mounts(&b, &ShardId::Continuum, &HashMap::new()).unwrap(),
            tier1_stale_tokens: 0,
            max_single_file_diffs: None,
            security_ejection_pending: false,
            wake_pending: false,
            focus_switched: false,
            clean_requested: false,
            tier2_exchanges: Vec::new(),
            unmount_tombstones: Vec::new(),
            partial_gaps: Vec::new(),
            absent_gaps: Vec::new(),
        };
        Resolve::new(CachePolicy::default())
            .materialize(&input)
            .unwrap()
    }
}

fn tier1_text(plan: &PromptPlan) -> String {
    serde_json::to_string(&plan.messages).unwrap()
}

async fn scenario(backend: AexBackend, tmp: &std::path::Path) {
    let mut w = world(backend, tmp);
    w.read("src/a.rs").await;
    w.note("notes/a", "a does nothing", &["src/a.rs"]).await;
    w.note("notes/ab", "a and b are twins", &["src/a.rs", "src/b.rs"])
        .await; // b never read: its fact is made from the disk
    w.note("notes/free", "a note about nothing in particular", &[])
        .await;
    assert!(w.stale().is_empty(), "current when written");
    let before = w.plan();
    assert!(!tier1_text(&before).contains("may be out of date"));

    // A touch (mtime only): the refresh the drift scan runs sees the same content.
    w.rec.put("/ws/src/a.rs", "fn a() {}\n");
    assert_eq!(w.builtin.refresh_note_sources().await, 0);
    assert!(
        w.stale().is_empty(),
        "an mtime-only change leaves notes current"
    );

    // A content change behind the mind's back.
    w.rec.put("/ws/src/a.rs", "fn a() { println!(); }\n");
    assert_eq!(w.builtin.refresh_note_sources().await, 1);
    assert_eq!(
        w.stale(),
        vec![
            ("notes/a".to_string(), "src/a.rs".to_string()),
            ("notes/ab".to_string(), "src/a.rs".to_string())
        ]
    );
    let after = w.plan();
    // Only the stale suffix differs: tools, Tier 0 and the breakpoints are byte-identical.
    assert_eq!(
        serde_json::to_string(&before.tools).unwrap(),
        serde_json::to_string(&after.tools).unwrap()
    );
    assert_eq!(
        serde_json::to_string(&before.system_blocks).unwrap(),
        serde_json::to_string(&after.system_blocks).unwrap()
    );
    let suffix = stale_note_suffix("src/a.rs");
    assert_eq!(suffix, " [may be out of date: src/a.rs changed]");
    let (b_text, a_text) = (tier1_text(&before), tier1_text(&after));
    assert_eq!(a_text.matches("may be out of date").count(), 2, "{a_text}");
    assert_eq!(
        a_text.replace(&suffix, ""),
        b_text,
        "the suffix is the only difference"
    );
    assert!(
        a_text.contains("notes/free (text): a note about nothing in particular\\n")
            || a_text.contains("notes/free (text): a note about nothing in particular")
    );

    // Re-reading the file refreshes its observed facts and does not make the notes current.
    w.read("src/a.rs").await;
    assert_eq!(w.stale().len(), 2);
    // Writing the note again from the file as it is makes it current; the other stays flagged.
    w.note("notes/a", "a prints now", &["src/a.rs"]).await;
    assert_eq!(
        w.stale(),
        vec![("notes/ab".to_string(), "src/a.rs".to_string())]
    );
    // The mind's own write of a file flags the notes written from it, too.
    let out = w
        .builtin
        .execute(
            TOOL_FS_WRITE,
            json!({ "path": "src/a.rs", "content": "fn a() { 1 }\n" }),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(w.stale().len(), 2);
    // A note without `from` is never stale.
    assert!(w.stale().iter().all(|(k, _)| k != "notes/free"));

    // `from` needs the project shard, a readable file, and mode in_place.
    let bad = |args: serde_json::Value| {
        let notes = &w.notes;
        async move { notes.execute(TOOL_SHARD_WRITE, args, &ctx()).await.unwrap() }
    };
    let topic =
        bad(json!({"shard": "topic:t", "key": "notes/t", "content": "x", "from": ["src/a.rs"]}))
            .await;
    assert!(
        topic.is_error && topic.content.contains("project shard"),
        "{}",
        topic.content
    );
    let missing = bad(json!({"shard": format!("project:{PROJECT}"), "key": "notes/m", "content": "x", "from": ["src/none.rs"]})).await;
    assert!(
        missing.is_error && missing.content.contains("cannot read"),
        "{}",
        missing.content
    );
    let append = bad(json!({"shard": format!("project:{PROJECT}"), "key": "notes/m", "content": "x", "mode": "append", "from": ["src/a.rs"]})).await;
    assert!(append.is_error, "{}", append.content);
    // The context report counts them; a file that is gone is a change too.
    w.rec.put("/ws/src/b.rs", "fn b() { 2 }\n");
    w.builtin.refresh_note_sources().await;
    assert_eq!(w.stale().len(), 2);
}

#[tokio::test]
async fn notes_written_from_files_are_flagged_by_the_store_and_marked_in_memory_local() {
    let tmp = tempfile::tempdir().unwrap();
    let backend = AexBackend::open(tmp.path().join("store")).unwrap();
    scenario(backend, tmp.path()).await;
}

#[tokio::test]
async fn notes_written_from_files_are_flagged_by_the_store_and_marked_in_memory_homed() {
    let tmp = tempfile::tempdir().unwrap();
    let backend = AexBackend::open_homed(
        tmp.path().join("hstore"),
        DynHome::new(MemHome::new()),
        tmp.path().join("cache"),
        HomedOptions {
            durability: StoreDurability::Flush,
            cache_budget_bytes: None,
        },
        AexConfig {
            max_open_shards: 8,
            sync_on_write: false,
        },
    )
    .unwrap();
    scenario(backend, tmp.path()).await;
}

#[tokio::test]
async fn standing_survives_a_daemon_restart() {
    let tmp = tempfile::tempdir().unwrap();
    {
        let w = world(
            AexBackend::open(tmp.path().join("store")).unwrap(),
            tmp.path(),
        );
        w.read("src/a.rs").await;
        w.note("notes/a", "a does nothing", &["src/a.rs"]).await;
        w.rec.put("/ws/src/a.rs", "changed\n");
        w.builtin.refresh_note_sources().await;
        assert_eq!(w.stale().len(), 1);
        w.backend.inner().lock().unwrap().flush().unwrap();
    }
    // A new process on the same store: nothing is re-derived, the standing is the store's.
    let w = world(
        AexBackend::open(tmp.path().join("store")).unwrap(),
        tmp.path(),
    );
    assert_eq!(
        w.stale(),
        vec![("notes/a".to_string(), "src/a.rs".to_string())]
    );
    // The watch list comes from the store too: the refresh still follows the file, and a file
    // that is as the note read it makes the note current again (the library's rule: the
    // execution is open when the facts are the ones it read).
    w.rec.put("/ws/src/a.rs", "fn a() {}\n");
    assert_eq!(w.builtin.refresh_note_sources().await, 1);
    assert!(w.stale().is_empty());
}
