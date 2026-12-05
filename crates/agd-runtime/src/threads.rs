//! Independent conversation daemons share provider routes and user permissions. Each owns its
//! store, turn loop, mailboxes, event ring, worker archive and token counters.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agd_core::redact::SecretRedactor;
use agd_proto::{ConversationThread, DaemonStatusSnapshot, UsageReport};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, RwLock};

use crate::config::{AgdConfig, ConfigError};
use crate::daemon::{DaemonHost, DaemonHostConfig, Result, RunningDaemon};
use crate::ipc::ThreadEndpoint;
use crate::store_home::write_private;

pub(crate) const CATALOG_FILE: &str = "conversation-threads.json";
pub(crate) type StatusUpdate = Arc<dyn Fn(&DaemonStatusSnapshot) + Send + Sync>;

#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Totals {
    billed: f64,
    usage: UsageReport,
    calls: u64,
    questions: usize,
    task_summary: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    title: String,
    #[serde(default)]
    totals: Totals,
}

const IDLE_RETENTION: Duration = Duration::from_secs(120);

struct Activity {
    endpoint: Option<ThreadEndpoint>,
    used: Instant,
    workers: usize,
    has_background_work: bool,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            endpoint: None,
            used: Instant::now(),
            workers: 0,
            has_background_work: false,
        }
    }
}

#[derive(Default)]
struct Instance {
    daemon: AsyncMutex<Option<RunningDaemon>>,
    lease: Arc<()>,
    activity: Mutex<Activity>,
}

impl Instance {
    fn checkout(&self) -> Option<ThreadEndpoint> {
        let mut state = self.activity.lock().unwrap_or_else(|e| e.into_inner());
        state.used = Instant::now();
        let mut endpoint = state.endpoint.clone()?;
        endpoint.lease = Some(Arc::clone(&self.lease));
        Some(endpoint)
    }

    async fn retire_if_idle(&self) {
        let Ok(mut daemon) = self.daemon.try_lock() else {
            return;
        };
        {
            let mut active = self.activity.lock().unwrap_or_else(|e| e.into_inner());
            let Some(endpoint) = &active.endpoint else {
                return;
            };
            if active.used.elapsed() < IDLE_RETENTION
                || active.workers > 0
                || active.has_background_work
                || Arc::strong_count(&self.lease) > 1
                || !endpoint.state.is_continuum_idle()
                || endpoint.state.events.subscriber_count() > 0
                || endpoint.state.steering.steer_len() + endpoint.state.steering.follow_up_len() > 0
            {
                return;
            }
            active.endpoint = None;
        }
        if let Some(host) = daemon.take()
            && let Err(err) = Box::pin(host.shutdown()).await
        {
            tracing::warn!(error = %err, "could not close idle conversation");
        }
    }
}

struct Catalog {
    path: PathBuf,
    records: Mutex<BTreeMap<String, Record>>,
}

impl Catalog {
    fn save(&self, records: &BTreeMap<String, Record>) -> io::Result<()> {
        write_private(&self.path, &serde_json::to_vec(records)?)
    }

    fn register(&self, id: &str, initial_title: Option<String>) -> Result<()> {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if !records.contains_key(id) {
            let Some(title) = initial_title else {
                return Err(ConfigError::Invalid("Unknown conversation thread".into()).into());
            };
            records.insert(
                id.to_owned(),
                Record {
                    title,
                    totals: Totals::default(),
                },
            );
            if let Err(err) = self.save(&records) {
                records.remove(id);
                return Err(err.into());
            }
        }
        Ok(())
    }

    fn observe(&self, id: &str, status: &DaemonStatusSnapshot) {
        let totals = Totals {
            billed: status.total_billed_usd,
            usage: status.total_usage,
            calls: status.llm_calls,
            questions: status.pending_questions.len(),
            task_summary: task_summary(status),
        };
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = records.get_mut(id)
            && record.totals != totals
        {
            let previous = std::mem::replace(&mut record.totals, totals);
            if let Err(err) = self.save(&records) {
                records.get_mut(id).expect("record just updated").totals = previous;
                tracing::warn!(error = %err, "could not save conversation thread totals");
            }
        }
    }
}

/// A short overview of explicit tasks and worker runs. Individual tool updates do not
/// change the summary unless the assignment or its outcome changes.
pub(crate) fn task_summary(status: &DaemonStatusSnapshot) -> Option<String> {
    let mut parts = Vec::new();
    for (state, label) in [
        ("completed", "completed"),
        ("in_progress", "in progress"),
        ("blocked", "blocked"),
        ("failed", "failed"),
    ] {
        let n = status.tasks.iter().filter(|t| t.status == state).count();
        if n > 0 {
            parts.push(format!("{n} {label}"));
        }
    }
    let mut workers = BTreeMap::<&str, usize>::new();
    for worker in status.worker_activity.iter().chain(&status.recent_workers) {
        let outcome = match worker.outcome.as_deref() {
            None => "running",
            Some("completed") => "completed",
            Some("failed") => "failed",
            Some("blocked" | "question" | "needs input") => "blocked",
            _ => "stopped",
        };
        *workers.entry(outcome).or_default() += 1;
    }
    for (outcome, n) in workers {
        let noun = if n == 1 { "worker" } else { "workers" };
        parts.push(format!("{n} {noun} {outcome}"));
    }
    let title = status
        .tasks
        .iter()
        .find(|t| t.status == "blocked" || t.status == "in_progress")
        .map(|t| &t.title)
        .or_else(|| status.worker_activity.first().map(|w| &w.task))
        .or_else(|| status.tasks.last().map(|t| &t.title))
        .or_else(|| status.recent_workers.last().map(|w| &w.task));
    if let Some(title) = title {
        let title: String = title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(70)
            .collect();
        if !title.is_empty() {
            parts.push(title);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(crate) struct ThreadDirectory {
    parent: DaemonHostConfig,
    catalog: Arc<Catalog>,
    redactor: SecretRedactor,
    instances: Arc<Mutex<BTreeMap<String, Arc<Instance>>>>,
    /// Active opens share the read lock; shutdown waits for any in-progress boots.
    closed: RwLock<bool>,
}

impl ThreadDirectory {
    pub(crate) fn new(parent: DaemonHostConfig, redactor: SecretRedactor) -> Result<Self> {
        let path = parent.store_dir.join(CATALOG_FILE);
        let records = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err.into()),
        };
        let instances = Arc::new(Mutex::new(BTreeMap::<String, Arc<Instance>>::new()));
        let weak = Arc::downgrade(&instances);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(IDLE_RETENTION / 2).await;
                let Some(instances) = weak.upgrade() else {
                    break;
                };
                let slots: Vec<_> = instances
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .cloned()
                    .collect();
                for slot in slots {
                    slot.retire_if_idle().await;
                }
            }
        });
        Ok(Self {
            parent,
            catalog: Arc::new(Catalog {
                path,
                records: Mutex::new(records),
            }),
            redactor,
            instances,
            closed: RwLock::new(false),
        })
    }

    fn child_config(&self, id: &str) -> Result<DaemonHostConfig> {
        let mut child = self.parent.clone();
        let mut config = match child.agd_config.take() {
            Some(config) => config,
            None => AgdConfig::load_from_path_or_default(child.config_path.as_deref())?,
        };
        if child.store_home.is_some() {
            return Err(ConfigError::Invalid("This custom object store provides a single writer namespace; a separate conversation requires a directory or a namespaced S3 store".into()).into());
        }
        if config.store.is_homed() {
            config.store.prefix.push_str(&format!("threads/{id}/"));
            config.store.cache_dir = config
                .store
                .cache_dir
                .map(|dir| dir.join("threads").join(id));
        }
        let vault_path = self
            .parent
            .vault_path
            .clone()
            .unwrap_or_else(|| self.parent.store_dir.join(crate::vault::VAULT_FILE));
        if let Some(model) =
            crate::model_state::load_model(&crate::model_state::model_state_path(&vault_path))
        {
            config.default_model = model;
        }
        child.vault_path = Some(vault_path);
        child.agd_config = Some(config);
        child.store_dir = self.parent.store_dir.join("threads").join(id);
        // A managed host's lock names the root socket, its sole IPC entry point.
        child.lock_path = child.store_dir.join("daemon.lock");
        child.continuum_id = format!("{}-{id}", self.parent.continuum_id);
        child.managed_thread = true;
        child.price_refresh = Some(false);
        child.router_override = child
            .router_override
            .map(|router| Arc::new(router.for_conversation()));
        child.telemetry_store = None;
        child.record_store = None;
        Ok(child)
    }

    pub(crate) async fn open(
        &self,
        id: &str,
        initial_title: Option<&str>,
    ) -> Result<ThreadEndpoint> {
        if id.is_empty()
            || id.len() > 96
            || id == "main"
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err(ConfigError::Invalid("Invalid conversation thread id".into()).into());
        }
        let closed = self.closed.read().await;
        if *closed {
            return Err(
                ConfigError::Invalid("Conversation threads are shutting down".into()).into(),
            );
        }
        let title = initial_title.map(|t| {
            let clean = self.redactor.redact(t);
            let line: String = clean
                .text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(80)
                .collect();
            if line.is_empty() {
                "New thread".into()
            } else {
                line
            }
        });
        if title.is_none()
            && !self
                .catalog
                .records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(id)
        {
            return Err(ConfigError::Invalid("Unknown conversation thread".into()).into());
        }
        let instance = self
            .instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.to_owned())
            .or_default()
            .clone();
        if let Some(endpoint) = instance.checkout() {
            return Ok(endpoint);
        }
        let mut daemon = instance.daemon.lock().await;
        if let Some(endpoint) = instance.checkout() {
            return Ok(endpoint);
        }
        let mut child = self.child_config(id)?;
        let catalog = Arc::clone(&self.catalog);
        let weak = Arc::downgrade(&instance);
        let report_id = id.to_owned();
        child.managed_status = Some(Arc::new(move |status| {
            if let Some(slot) = weak.upgrade() {
                let mut activity = slot.activity.lock().unwrap_or_else(|e| e.into_inner());
                activity.workers = status.active_workers;
                activity.has_background_work =
                    status.intentions_count > 0 || !status.pending_approvals.is_empty();
                if !status.continuum_idle {
                    activity.used = Instant::now();
                }
            }
            catalog.observe(&report_id, status);
        }));
        let started = Box::pin(DaemonHost::start(child)).await?;
        if let Err(err) = self.catalog.register(id, title) {
            let _ = Box::pin(started.shutdown()).await;
            return Err(err);
        }
        let endpoint = started.thread_endpoint();
        instance
            .activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .endpoint = Some(endpoint);
        *daemon = Some(started);
        Ok(instance.checkout().expect("newly started conversation"))
    }

    pub(crate) async fn list(&self) -> Result<Vec<ConversationThread>> {
        let instances = self.instances.lock().unwrap_or_else(|e| e.into_inner());
        let records = self
            .catalog
            .records
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(records
            .iter()
            .map(|(id, record)| {
                let (running, latest_event_id) = instances.get(id).map(|slot| {
                    let activity = slot.activity.lock().unwrap_or_else(|e| e.into_inner());
                    let endpoint = activity.endpoint.as_ref();
                    (activity.workers > 0 || endpoint.is_some_and(|e| !e.state.is_continuum_idle()),
                     endpoint.and_then(|e| e.state.events.latest_event_id()))
                }).unwrap_or_default();
                ConversationThread {
                    latest_event_id,
                    id: id.clone(),
                    title: self.redactor.redact(&record.title).text,
                    running,
                    pending_question_count: record.totals.questions,
                    task_summary: record
                        .totals
                        .task_summary
                        .as_deref()
                        .map(|text| self.redactor.redact(text).text),
                }
            })
            .collect())
    }

    pub(crate) async fn aggregate_status(&self, status: &mut DaemonStatusSnapshot) {
        let instances = self.instances.lock().unwrap_or_else(|e| e.into_inner());
        let records = self
            .catalog
            .records
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (id, record) in records.iter() {
            status.total_usage.accumulate(&record.totals.usage);
            status.total_billed_usd += record.totals.billed;
            status.llm_calls += record.totals.calls;
            if let Some(slot) = instances.get(id) {
                let active = slot.activity.lock().unwrap_or_else(|e| e.into_inner());
                let Some(endpoint) = &active.endpoint else {
                    continue;
                };
                status.continuum_idle &= endpoint.state.is_continuum_idle();
                status.queued_steers += endpoint.state.steering.steer_len();
                status.queued_follow_ups += endpoint.state.steering.follow_up_len();
                status.active_workers += active.workers;
            }
        }
        status.kv_cache_hit_pct = status.total_usage.cache_hit_ratio() * 100.0;
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        let mut closed = self.closed.write().await;
        *closed = true;
        let instances =
            std::mem::take(&mut *self.instances.lock().unwrap_or_else(|e| e.into_inner()));
        let results = futures::future::join_all(instances.into_values().map(|slot| async move {
            if let Some(daemon) = slot.daemon.lock().await.take() {
                Box::pin(daemon.shutdown()).await
            } else {
                Ok(())
            }
        }))
        .await;
        results.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EffectorMode;

    #[tokio::test]
    async fn idle_threads_release_the_host_and_resume_from_their_private_store() {
        let tmp = tempfile::tempdir().unwrap();
        let config = DaemonHostConfig::new(tmp.path().join("main.sock"), tmp.path().join("store"))
            .with_agd_config(AgdConfig {
                effector: EffectorMode::Client,
                ..Default::default()
            });
        let redactor = SecretRedactor::new(&["a-test-secret".into()]);
        let directory = ThreadDirectory::new(config.clone(), redactor.clone()).unwrap();
        assert!(
            directory
                .open("../escape", Some("unsafe id"))
                .await
                .is_err()
        );
        assert!(directory.open("missing", None).await.is_err());
        assert!(directory.list().await.unwrap().is_empty());
        let endpoint = directory
            .open("notes", Some("review a-test-secret"))
            .await
            .unwrap();
        let second = directory
            .open("notes", Some("keep original title"))
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&endpoint.state, &second.state));
        drop(second);
        let crate::ipc::IpcResponse::Status(mut status) = endpoint
            .control
            .handle(crate::ipc::IpcRequest::Status)
            .await
            .unwrap()
        else {
            panic!("status response missing")
        };
        assert_eq!(task_summary(&status), None);
        status.tasks.push(agd_proto::TaskActivity {
            parent_id: None,
            id: "validate".into(),
            title: "Validate output".into(),
            status: "in_progress".into(),
            result: None,
            origin_tool_call_id: "tool-1".into(),
        });
        status.recent_workers.push(agd_proto::WorkerActivity {
            task: "inspect files".into(),
            outcome: Some("completed".into()),
            ..Default::default()
        });
        status.total_usage.input_tokens = 185;
        status.total_billed_usd = 0.075;
        status.llm_calls = 2;
        directory.catalog.observe("notes", &status);
        let slot = Arc::clone(&directory.instances.lock().unwrap()["notes"]);
        slot.activity.lock().unwrap().used = Instant::now() - IDLE_RETENTION;
        slot.retire_if_idle().await;
        assert!(
            slot.daemon.lock().await.is_some(),
            "an in-flight request holds a lease"
        );
        let rx = endpoint.state.events.subscribe();
        drop(endpoint);
        slot.retire_if_idle().await;
        assert!(
            slot.daemon.lock().await.is_some(),
            "subscribed thread remains available"
        );
        drop(rx);
        slot.retire_if_idle().await;
        assert!(slot.daemon.lock().await.is_none());
        let list = directory.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].task_summary.as_deref(),
            Some("1 in progress · 1 worker completed · Validate output")
        );
        assert!(!list[0].running);
        assert!(!list[0].title.contains("a-test-secret"));
        directory.shutdown().await.unwrap();

        let reopened = ThreadDirectory::new(config, redactor).unwrap();
        assert_eq!(reopened.list().await.unwrap(), list);
        assert!(
            reopened.instances.lock().unwrap().is_empty(),
            "listing does not boot any thread"
        );
        let mut totals = status;
        reopened.aggregate_status(&mut totals).await;
        assert_eq!(totals.total_usage.input_tokens, 370);
        assert_eq!(totals.llm_calls, 4);
        let _continued = reopened.open("notes", None).await.unwrap();
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn responses_cache_keys_follow_the_thread_and_workspace_across_restart() {
        use agd_proto::{Request, Response, SubmitQueueMode, TranscriptItem};
        use agd_providers::MockTransport;

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("private-workspace");
        let other = dir.path().join("other-workspace");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&other).unwrap();
        let transport = Arc::new(MockTransport::new());
        let mut settings = AgdConfig {
            default_model: "openai:gpt-5".into(),
            ..Default::default()
        };
        settings.providers.openai.api_key = Some("mock-test-key".into());
        let config = DaemonHostConfig::new(dir.path().join("main.sock"), dir.path().join("store"))
            .with_agd_config(settings)
            .with_workspace_root(&work)
            .with_transport_override(transport.clone());
        let key = async |directory: &ThreadDirectory,
                         thread: &str,
                         workspace: &std::path::Path,
                         tag: &str| {
            let ep = directory.open(thread, Some(thread)).await.unwrap();
            transport.push_sse_chunks([
                format!("data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{tag}\"}}\n\n"),
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":1}}}\n\n".into(),
            ]);
            assert!(matches!(
                ep.control
                    .handle(Request::SubmitPrompt { reply_to: None,
                        source: "tui".into(),
                        mode: SubmitQueueMode::StartOrSteer,
                        message: format!("hello {tag}"),
                        model_alias: None,
                        workspace: Some(workspace.to_string_lossy().into_owned()),
                    })
                    .await
                    .unwrap(),
                Response::Ack { accepted: true, .. }
            ));
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let Response::StreamSnapshot(s) =
                        ep.control.handle(Request::StreamSnapshot).await.unwrap()
                    else {
                        panic!("snapshot expected")
                    };
                    if s.status.continuum_idle
                        && s.transcript
                            .iter()
                            .any(|t| matches!(t, TranscriptItem::Assistant { text, .. } if text == tag))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let requests = transport.take_recorded();
            let req = requests
                .iter()
                .find(|r| r.url.ends_with("/responses"))
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            body["prompt_cache_key"].as_str().unwrap().to_string()
        };
        let first = ThreadDirectory::new(config.clone(), SecretRedactor::new(&[])).unwrap();
        let original = key(&first, "private-thread", &work, "one").await;
        assert!(original.starts_with("agd-") && !original.contains("private"));
        assert_ne!(original, key(&first, "private-thread", &other, "two").await);
        assert_ne!(
            original,
            key(&first, "another-thread", &work, "three").await
        );
        first.shutdown().await.unwrap();
        let resumed = ThreadDirectory::new(config, SecretRedactor::new(&[])).unwrap();
        assert_eq!(
            original,
            key(&resumed, "private-thread", &work, "four").await
        );
        resumed.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn homed_thread_has_its_own_remote_prefix_and_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AgdConfig::default();
        cfg.store.home = crate::config::StoreHomeKind::S3;
        cfg.store.prefix = "tenant/".into();
        cfg.store.cache_dir = Some(tmp.path().join("cache"));
        let root = DaemonHostConfig::new(tmp.path().join("sock"), tmp.path().join("store"))
            .with_agd_config(cfg);
        let directory = ThreadDirectory::new(root, SecretRedactor::new(&[])).unwrap();
        let child = directory.child_config("research").unwrap();
        let config = child.agd_config.unwrap();
        assert_eq!(config.store.prefix, "tenant/threads/research/");
        assert_eq!(
            config.store.cache_dir.unwrap(),
            tmp.path().join("cache/threads/research")
        );
        assert_eq!(
            child.vault_path.unwrap(),
            tmp.path().join("store/vault.json")
        );
        assert_eq!(child.store_dir, tmp.path().join("store/threads/research"));
        assert_eq!(child.price_refresh, Some(false));
    }
}
