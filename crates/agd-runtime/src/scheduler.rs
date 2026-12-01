//! Durable intentions scheduler, zero-cost idle/rest monitor (`Sleep` gate),
//! and interactive `AttentionLane::Now` approval broker (`ARCHITECTURE.md` §5, §8).

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agd_core::backend::ContinuumBackend;
use agd_core::policy::{PolicyRequest, PolicyVerdict};
use agd_core::schema::{Prop, Result as CoreResult, ShardId, keys};
use tokio::runtime::{Handle, RuntimeFlavor};

use crate::engine::{ApprovalDecision, ApprovalHandler};
use crate::hooks::can_fire_sleep;
use crate::ipc::SteeringQueue;

const MIN_INTERVAL_MS: u64 = 1_000;
const INTENTIONS_PREFIX: &str = "intentions/";
const DEFAULT_IDLE_GRACE_MS: u64 = 30_000;
const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 300;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub use agd_proto::{ApprovalAnswer, Intention, IntentionSchedule, OfferedAnswer, PendingApproval};

/// Durable intentions scheduler backed by `ShardId::Continuum` (`intentions/<id>`).
#[derive(Debug, Default, Clone)]
pub struct IntentionScheduler {
    intentions: BTreeMap<String, Intention>,
}

impl IntentionScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads all active intentions from `ShardId::Continuum`'s `Present`.
    pub fn load_from_backend<B: ContinuumBackend>(&mut self, backend: &B) -> CoreResult<usize> {
        let facts = backend.list_prefix(&ShardId::Continuum, INTENTIONS_PREFIX, usize::MAX)?;
        self.intentions.clear();
        for fact in facts {
            if fact.prop != Prop::Json {
                continue;
            }
            let intention: Intention = serde_json::from_slice(&fact.value)?;
            self.intentions.insert(intention.id.clone(), intention);
        }
        Ok(self.intentions.len())
    }

    /// Persists an intention into `ShardId::Continuum` and updates the in-memory schedule.
    pub fn upsert<B: ContinuumBackend>(
        &mut self,
        backend: &mut B,
        intention: Intention,
    ) -> CoreResult<()> {
        let encoded = serde_json::to_vec(&intention)?;
        let key = keys::intention(&intention.id);
        backend.put_in_place(&ShardId::Continuum, &key, Prop::Json, &encoded)?;
        self.intentions.insert(intention.id.clone(), intention);
        Ok(())
    }

    /// Cancels an intention by ejecting it from `Present` while preserving `History`.
    pub fn cancel<B: ContinuumBackend>(&mut self, backend: &mut B, id: &str) -> CoreResult<bool> {
        let key = keys::intention(id);
        let existed_in_mem = self.intentions.remove(id).is_some();
        let existed_in_backend = backend
            .get(&ShardId::Continuum, &key, &Prop::Json)?
            .is_some();
        if existed_in_mem || existed_in_backend {
            backend.eject(&ShardId::Continuum, &key, &Prop::Json)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Lists all active intentions in deterministic `id` order.
    pub fn list(&self) -> Vec<Intention> {
        self.intentions.values().cloned().collect()
    }

    /// Returns the earliest deadline (`fire_at_ms` / `next_fire_ms`) among enabled intentions.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.intentions
            .values()
            .filter(|item| item.enabled)
            .map(|item| item.schedule.next_fire_ms())
            .min()
    }

    /// Fires all enabled intentions due at or before `now_ms`, enqueuing follow-up messages
    /// on `steering` and updating/ejecting durable state in `ShardId::Continuum`.
    pub fn collect_due<B: ContinuumBackend>(
        &mut self,
        backend: &mut B,
        now_ms: u64,
        steering: &SteeringQueue,
    ) -> CoreResult<Vec<Intention>> {
        let mut due_ids: Vec<(u64, String)> = self
            .intentions
            .values()
            .filter(|item| item.enabled && item.schedule.next_fire_ms() <= now_ms)
            .map(|item| (item.schedule.next_fire_ms(), item.id.clone()))
            .collect();
        due_ids.sort();

        let mut fired = Vec::with_capacity(due_ids.len());
        for (_, id) in due_ids {
            let Some(mut item) = self.intentions.get(&id).cloned() else {
                continue;
            };
            item.fired_count = item.fired_count.saturating_add(1);
            let key = keys::intention(&item.id);

            match &mut item.schedule {
                IntentionSchedule::Once { .. } => {
                    item.enabled = false;
                    backend.eject(&ShardId::Continuum, &key, &Prop::Json)?;
                    self.intentions.remove(&item.id);
                }
                IntentionSchedule::Interval {
                    interval_ms,
                    next_fire_ms,
                } => {
                    let effective_interval = (*interval_ms).max(MIN_INTERVAL_MS);
                    *interval_ms = effective_interval;
                    let elapsed = now_ms.saturating_sub(*next_fire_ms);
                    let steps = (elapsed / effective_interval).saturating_add(1);
                    *next_fire_ms =
                        next_fire_ms.saturating_add(steps.saturating_mul(effective_interval));

                    let encoded = serde_json::to_vec(&item)?;
                    backend.put_in_place(&ShardId::Continuum, &key, Prop::Json, &encoded)?;
                    self.intentions.insert(item.id.clone(), item.clone());
                }
            }

            steering.push_follow_up(format!(
                "[scheduled:{}:{}] {}",
                item.source, item.id, item.prompt
            ));
            fired.push(item);
        }

        Ok(fired)
    }
}

/// Action returned by [`IdleRestTracker::poll_idle`] to drive zero-cost daemon sleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleAction {
    /// Active work or pending queues remain; timer is reset.
    Active,
    /// Idle grace period in progress; sleep until at least the returned epoch ms.
    WaitUntilMs(u64),
    /// Grace period elapsed and `Sleep` has not yet fired for this idle stretch.
    FireSleepNow,
    /// `Sleep` already fired for this idle stretch; stay in zero-cost rest.
    Resting,
}

/// Tracks continuous idle quiescence and gates `HookEvent::Sleep` (`ContinuumIdle`).
#[derive(Debug, Clone)]
pub struct IdleRestTracker {
    idle_since_ms: Option<u64>,
    grace_ms: u64,
    sleep_fired_for_current_idle: bool,
}

impl IdleRestTracker {
    pub fn new(grace_ms: u64) -> Self {
        Self {
            idle_since_ms: None,
            grace_ms,
            sleep_fired_for_current_idle: false,
        }
    }

    pub fn grace_ms(&self) -> u64 {
        self.grace_ms
    }

    pub fn idle_since_ms(&self) -> Option<u64> {
        self.idle_since_ms
    }

    pub fn is_resting(&self) -> bool {
        self.sleep_fired_for_current_idle
    }

    /// Resets idle tracking when any turn, tool call, worker, or queue activity occurs.
    pub fn mark_active(&mut self) {
        self.idle_since_ms = None;
        self.sleep_fired_for_current_idle = false;
    }

    /// Evaluates idle quiescence via [`can_fire_sleep`] and decides whether to wait,
    /// fire `Sleep` once, or remain in zero-cost `Resting`.
    pub fn poll_idle(
        &mut self,
        now_ms: u64,
        open_turn: bool,
        active_workers: usize,
        pending_follow_ups: usize,
    ) -> IdleAction {
        self.poll_idle_with_approvals(now_ms, open_turn, 0, active_workers, pending_follow_ups)
    }

    /// Variant of [`Self::poll_idle`] that also accounts for pending `Now`-lane approvals.
    pub fn poll_idle_with_approvals(
        &mut self,
        now_ms: u64,
        open_turn: bool,
        pending_now_approvals: usize,
        active_workers: usize,
        pending_follow_ups: usize,
    ) -> IdleAction {
        let open_tool_calls = usize::from(open_turn);
        let completely_idle = !open_turn
            && pending_follow_ups == 0
            && can_fire_sleep(open_tool_calls, pending_now_approvals, active_workers);

        if !completely_idle {
            self.mark_active();
            return IdleAction::Active;
        }

        if self.sleep_fired_for_current_idle {
            return IdleAction::Resting;
        }

        let idle_since = *self.idle_since_ms.get_or_insert(now_ms);
        let fire_at = idle_since.saturating_add(self.grace_ms);
        if now_ms >= fire_at {
            self.sleep_fired_for_current_idle = true;
            IdleAction::FireSleepNow
        } else {
            IdleAction::WaitUntilMs(fire_at)
        }
    }
}

impl Default for IdleRestTracker {
    fn default() -> Self {
        Self::new(DEFAULT_IDLE_GRACE_MS)
    }
}

/// How a waiting approval is woken: a blocked thread (the policy layer's synchronous
/// [`ApprovalHandler`]) or a task awaiting an engine question.
#[derive(Debug)]
enum Waiter {
    Thread(SyncSender<ApprovalDecision>),
    Task(tokio::sync::oneshot::Sender<EngineAnswer>),
}

impl Waiter {
    fn wake(self, decision: ApprovalDecision, answer: Option<ApprovalAnswer>) {
        match self {
            Waiter::Thread(tx) => {
                let _ = tx.send(decision);
            }
            Waiter::Task(tx) => {
                let _ = tx.send(EngineAnswer { decision, answer });
            }
        }
    }
}

/// What a client answered to an engine question (see [`ApprovalBroker::ask_engine`]).
#[derive(Debug)]
pub struct EngineAnswer {
    pub decision: ApprovalDecision,
    /// The chosen answer among the offered ones; `None` from an old client (then `approve`
    /// means once and a rejection means no).
    pub answer: Option<ApprovalAnswer>,
}

impl EngineAnswer {
    /// The answer to apply: the explicit one when it is a real answer among `offered`, else the
    /// old-client mapping. An explicit answer that contradicts `approve` (a yes answer with a
    /// rejection or the reverse) is read as the safer one, no.
    pub fn resolved(&self) -> ApprovalAnswer {
        let approved = !matches!(self.decision, ApprovalDecision::Reject { .. });
        match self.answer {
            Some(a @ (ApprovalAnswer::No | ApprovalAnswer::Never)) => a,
            Some(a) if approved => a,
            Some(_) => ApprovalAnswer::No,
            None if approved => ApprovalAnswer::Once,
            None => ApprovalAnswer::No,
        }
    }
}

/// An engine question to put to the user through the broker.
#[derive(Debug, Clone)]
pub struct EngineQuestion {
    pub category: agd_core::policy::ActionCategory,
    pub target: String,
    pub taint: agd_core::schema::TaintLevel,
    pub operation: String,
    pub why: String,
    pub offered: Vec<OfferedAnswer>,
}

/// Why an engine question was not answered.
#[derive(Debug, PartialEq, Eq)]
pub enum AskOutcome {
    /// Nobody answered within the broker's timeout (or the daemon shut down first).
    Unanswered,
}

#[derive(Debug)]
struct ApprovalEntry {
    pending: PendingApproval,
    waiter: Waiter,
}

/// How many granted policy approvals the broker remembers for the effector's permission engine.
const GRANTED_MEMORY: usize = 64;

#[derive(Debug, Default)]
struct BrokerInner {
    next_seq: u64,
    entries: VecDeque<ApprovalEntry>,
    /// Approvals of the policy layer a client said yes to, with the category and target the
    /// client saw: `(id, category, target)`. The local effector hands them to its engine so a
    /// command the user just approved is not asked about a second time.
    granted: VecDeque<(String, agd_core::policy::ActionCategory, String)>,
}

/// Change notification delivered to an [`ApprovalBroker`] observer.
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalNotice {
    Requested(PendingApproval),
    /// Resolved by a client, rejected on timeout or rejected on shutdown.
    Resolved { id: String, approved: bool },
}

/// Callback invoked (outside the broker's lock, on the thread that caused the change).
pub type ApprovalObserver = Arc<dyn Fn(ApprovalNotice) + Send + Sync>;

#[derive(Default)]
struct ObserverSlot(RwLock<Option<ApprovalObserver>>);

impl std::fmt::Debug for ObserverSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ObserverSlot")
    }
}

/// Thread-safe broker bridging synchronous [`ApprovalHandler::decide`] calls
/// with asynchronous TUI / IPC resolution in FIFO order, failing closed on timeout.
#[derive(Debug)]
pub struct ApprovalBroker {
    timeout: Duration,
    inner: Mutex<BrokerInner>,
    observer: ObserverSlot,
}

impl ApprovalBroker {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            inner: Mutex::new(BrokerInner::default()),
            observer: ObserverSlot::default(),
        }
    }

    /// Register the observer told about every request and resolution.
    pub fn set_observer(&self, observer: ApprovalObserver) {
        *self.observer.0.write().unwrap_or_else(|e| e.into_inner()) = Some(observer);
    }

    fn notify(&self, notice: ApprovalNotice) {
        let observer = self
            .observer
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(observer) = observer {
            observer(notice);
        }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Lists currently waiting `Now`-lane escalations in FIFO order.
    pub fn pending(&self) -> Vec<PendingApproval> {
        let guard = self.inner.lock().expect("approval broker mutex poisoned");
        guard.entries.iter().map(|e| e.pending.clone()).collect()
    }

    /// Takes the category and target of a policy approval a client approved, by id (what the
    /// user saw). Single use: the second call for an id finds nothing. Ids that were never
    /// approved here, or are older than the last [`GRANTED_MEMORY`], are unknown.
    pub fn take_granted(&self, id: &str) -> Option<(agd_core::policy::ActionCategory, String)> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pos = guard.granted.iter().position(|(gid, _, _)| gid == id)?;
        guard.granted.remove(pos).map(|(_, c, t)| (c, t))
    }

    /// Whether `id` is a policy approval a client approved and nobody has taken yet.
    pub fn is_granted(&self, id: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.granted.iter().any(|(gid, _, _)| gid == id)
    }

    /// Returns the number of currently waiting `Now`-lane escalations.
    pub fn pending_count(&self) -> usize {
        self.inner
            .lock()
            .expect("approval broker mutex poisoned")
            .entries
            .len()
    }

    /// Resolves a waiting escalation by `id`, waking the blocked tool check immediately.
    pub fn resolve(&self, id: &str, decision: ApprovalDecision) -> bool {
        self.resolve_with_answer(id, decision, None)
    }

    /// [`Self::resolve`] with the answer a client chose among the ones the approval offered
    /// (only an engine question looks at it).
    pub fn resolve_with_answer(
        &self,
        id: &str,
        decision: ApprovalDecision,
        answer: Option<ApprovalAnswer>,
    ) -> bool {
        let entry = {
            let mut guard = self.inner.lock().expect("approval broker mutex poisoned");
            let pos = guard.entries.iter().position(|e| e.pending.id == id);
            pos.and_then(|idx| guard.entries.remove(idx))
        };
        if let Some(entry) = entry {
            let approved = !matches!(decision, ApprovalDecision::Reject { .. });
            if approved && matches!(entry.waiter, Waiter::Thread(_)) {
                let mut guard = self.inner.lock().expect("approval broker mutex poisoned");
                guard.granted.push_back((
                    entry.pending.id.clone(),
                    entry.pending.category,
                    entry.pending.target.clone(),
                ));
                while guard.granted.len() > GRANTED_MEMORY {
                    guard.granted.pop_front();
                }
            }
            // Notify first so `Resolved` precedes anything the woken turn goes on to emit.
            self.notify(ApprovalNotice::Resolved {
                id: entry.pending.id.clone(),
                approved,
            });
            entry.waiter.wake(decision, answer);
            true
        } else {
            false
        }
    }

    /// Rejects all currently pending escalations (typically on daemon shutdown).
    pub fn cancel_all(&self) {
        let drained: Vec<ApprovalEntry> = {
            let mut guard = self.inner.lock().expect("approval broker mutex poisoned");
            guard.entries.drain(..).collect()
        };
        for entry in drained {
            let id = entry.pending.id.clone();
            entry.waiter.wake(
                ApprovalDecision::Reject {
                    note: Some("daemon shutting down".to_string()),
                },
                None,
            );
            self.notify(ApprovalNotice::Resolved {
                id,
                approved: false,
            });
        }
    }
}

/// Removes an engine question from the broker when its future ends or is dropped (the tool was
/// cancelled), telling observers it is gone.
struct QuestionGuard<'a> {
    broker: &'a ApprovalBroker,
    id: String,
}

impl Drop for QuestionGuard<'_> {
    fn drop(&mut self) {
        let removed = {
            let mut guard = self.broker.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .entries
                .iter()
                .position(|e| e.pending.id == self.id)
                .map(|pos| guard.entries.remove(pos))
                .is_some()
        };
        if removed {
            self.broker.notify(ApprovalNotice::Resolved {
                id: self.id.clone(),
                approved: false,
            });
        }
    }
}

impl ApprovalBroker {
    /// Puts an engine question to the clients and waits for an answer. The approval carries the
    /// engine's operation, reason and offered answers (each with the rule it would create); a
    /// client answers with `ResolveApproval`, optionally naming one of them. Unanswered within
    /// [`Self::timeout`] (nobody attached, say) it ends with [`AskOutcome::Unanswered`] and the
    /// approval is withdrawn. Dropping the future withdraws it too.
    pub async fn ask_engine(&self, q: EngineQuestion) -> Result<EngineAnswer, AskOutcome> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (id, announced) = {
            let mut guard = self.inner.lock().expect("approval broker mutex poisoned");
            guard.next_seq = guard.next_seq.saturating_add(1);
            let id = format!("apr-{:06}", guard.next_seq);
            let mut pending = PendingApproval::new(
                id.clone(),
                q.category,
                q.target,
                q.why.clone(),
                q.taint,
                now_epoch_ms(),
            );
            pending.operation = Some(q.operation);
            pending.why = Some(q.why);
            pending.offered = q.offered;
            guard.entries.push_back(ApprovalEntry {
                pending: pending.clone(),
                waiter: Waiter::Task(tx),
            });
            (id, pending)
        };
        let _guard = QuestionGuard {
            broker: self,
            id: id.clone(),
        };
        self.notify(ApprovalNotice::Requested(announced));
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(_)) | Err(_) => Err(AskOutcome::Unanswered),
        }
    }
}

impl Default for ApprovalBroker {
    fn default() -> Self {
        Self::new(Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS))
    }
}

impl ApprovalHandler for ApprovalBroker {
    fn decide(&self, req: &PolicyRequest, verdict: &PolicyVerdict) -> ApprovalDecision {
        self.decide_with_id(req, verdict).0
    }

    fn decide_with_id(
        &self,
        req: &PolicyRequest,
        verdict: &PolicyVerdict,
    ) -> (ApprovalDecision, Option<String>) {
        let reason = match verdict {
            PolicyVerdict::Ask { reason, .. } | PolicyVerdict::Deny { reason } => reason.clone(),
            PolicyVerdict::Allow => "policy allowed".to_string(),
            PolicyVerdict::Sandbox(profile) => format!("sandboxed ({profile})"),
        };

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let (id, announced) = {
            let mut guard = self.inner.lock().expect("approval broker mutex poisoned");
            guard.next_seq = guard.next_seq.saturating_add(1);
            let id = format!("apr-{:06}", guard.next_seq);
            let pending = PendingApproval::new(
                id.clone(),
                req.category,
                req.target.clone(),
                reason,
                req.taint,
                now_epoch_ms(),
            );
            guard.entries.push_back(ApprovalEntry {
                pending: pending.clone(),
                waiter: Waiter::Thread(tx),
            });
            (id, pending)
        };
        self.notify(ApprovalNotice::Requested(announced));

        let recv_result = match Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| rx.recv_timeout(self.timeout))
            }
            _ => rx.recv_timeout(self.timeout),
        };

        let timed_out = {
            let mut guard = self.inner.lock().expect("approval broker mutex poisoned");
            guard
                .entries
                .iter()
                .position(|e| e.pending.id == id)
                .map(|pos| guard.entries.remove(pos))
                .is_some()
        };
        if timed_out {
            self.notify(ApprovalNotice::Resolved {
                id: id.clone(),
                approved: false,
            });
        }

        let decision = match recv_result {
            Ok(decision) => decision,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                ApprovalDecision::Reject {
                    note: Some("approval timed out".to_string()),
                }
            }
        };
        (decision, Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agd_core::policy::ActionCategory;
    use agd_core::schema::TaintLevel;
    use agd_core::backend::InMemoryBackend;
    use agd_core::policy::Principal;
    use agd_core::schema::AttentionLane;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn once_and_interval_intentions_persist_collect_and_cancel() {
        let mut backend = InMemoryBackend::new();
        let mut scheduler = IntentionScheduler::new();
        let steering = SteeringQueue::new();

        let once = Intention::once("one-shot", "summarize inbox", 1_500, 1_000);
        let mut interval = Intention::interval("heartbeat", "check status", 500, 2_000, 1_000);
        interval.source = "cron".to_string();

        scheduler.upsert(&mut backend, once).unwrap();
        scheduler.upsert(&mut backend, interval).unwrap();

        // Verify reload from backend reconstructs identical active intentions.
        let mut reloaded = IntentionScheduler::new();
        assert_eq!(reloaded.load_from_backend(&backend).unwrap(), 2);
        assert_eq!(reloaded.next_deadline_ms(), Some(1_500));

        // Before deadline: nothing due.
        let none_due = reloaded.collect_due(&mut backend, 1_499, &steering).unwrap();
        assert!(none_due.is_empty());
        assert_eq!(steering.follow_up_len(), 0);

        // At 1_500: Once fires and is ejected from Present while remaining in History.
        let first_due = reloaded.collect_due(&mut backend, 1_500, &steering).unwrap();
        assert_eq!(first_due.len(), 1);
        assert_eq!(first_due[0].id, "one-shot");
        assert!(!first_due[0].enabled);
        assert_eq!(first_due[0].fired_count, 1);
        assert_eq!(
            steering.pop_follow_up().as_deref(),
            Some("[scheduled:intention:one-shot] summarize inbox")
        );
        assert!(
            backend
                .get(&ShardId::Continuum, &keys::intention("one-shot"), &Prop::Json)
                .unwrap()
                .is_none()
        );
        assert_eq!(backend.history(&ShardId::Continuum).len(), 2);
        assert_eq!(reloaded.next_deadline_ms(), Some(2_000));

        // Re-running at 1_999 must not refire Once.
        assert!(
            reloaded
                .collect_due(&mut backend, 1_999, &steering)
                .unwrap()
                .is_empty()
        );

        // At 2_500: Interval (clamped to >= 1_000ms) fires and advances cleanly past 2_500 -> 3_000.
        let second_due = reloaded.collect_due(&mut backend, 2_500, &steering).unwrap();
        assert_eq!(second_due.len(), 1);
        assert_eq!(second_due[0].id, "heartbeat");
        assert_eq!(second_due[0].fired_count, 1);
        assert_eq!(
            second_due[0].schedule,
            IntentionSchedule::Interval {
                interval_ms: 1_000,
                next_fire_ms: 3_000,
            }
        );
        assert_eq!(
            steering.pop_follow_up().as_deref(),
            Some("[scheduled:cron:heartbeat] check status")
        );
        assert_eq!(reloaded.next_deadline_ms(), Some(3_000));

        // Cancel ejects from Present while preserving History.
        let history_before = backend.history(&ShardId::Continuum).len();
        assert!(reloaded.cancel(&mut backend, "heartbeat").unwrap());
        assert!(!reloaded.cancel(&mut backend, "heartbeat").unwrap());
        assert!(reloaded.list().is_empty());
        assert_eq!(reloaded.next_deadline_ms(), None);
        assert_eq!(backend.history(&ShardId::Continuum).len(), history_before);
        assert!(
            backend
                .get(
                    &ShardId::Continuum,
                    &keys::intention("heartbeat"),
                    &Prop::Json
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn idle_rest_tracker_fires_sleep_once_after_grace_and_rests() {
        let mut tracker = IdleRestTracker::new(5_000);

        // Active work resets and stays Active.
        assert_eq!(tracker.poll_idle(1_000, true, 0, 0), IdleAction::Active);
        assert_eq!(tracker.poll_idle(1_100, false, 1, 0), IdleAction::Active);
        assert_eq!(tracker.poll_idle(1_200, false, 0, 1), IdleAction::Active);

        // Newly idle waits for grace deadline.
        assert_eq!(
            tracker.poll_idle(2_000, false, 0, 0),
            IdleAction::WaitUntilMs(7_000)
        );
        assert_eq!(
            tracker.poll_idle(6_999, false, 0, 0),
            IdleAction::WaitUntilMs(7_000)
        );

        // Grace elapsed -> fires Sleep exactly once, then enters zero-cost Resting.
        assert_eq!(
            tracker.poll_idle(7_000, false, 0, 0),
            IdleAction::FireSleepNow
        );
        assert!(tracker.is_resting());
        assert_eq!(tracker.poll_idle(7_001, false, 0, 0), IdleAction::Resting);
        assert_eq!(tracker.poll_idle(50_000, false, 0, 0), IdleAction::Resting);

        // New active turn resets tracker so the next idle cycle can fire Sleep again.
        tracker.mark_active();
        assert!(!tracker.is_resting());
        assert_eq!(tracker.idle_since_ms(), None);

        let mut immediate = IdleRestTracker::new(0);
        assert_eq!(
            immediate.poll_idle(100, false, 0, 0),
            IdleAction::FireSleepNow
        );
        assert_eq!(immediate.poll_idle(100, false, 0, 0), IdleAction::Resting);
    }

    #[test]
    fn approval_broker_resolves_concurrently_and_times_out_fail_closed() {
        let broker = Arc::new(ApprovalBroker::new(Duration::from_secs(2)));
        let req = PolicyRequest {
            principal: Principal::Continuum,
            taint: TaintLevel::TrustedUser,
            tool: "bash".into(),
            category: ActionCategory::HostShell,
            target: "rm -rf /tmp/demo".into(),
        };
        let verdict = PolicyVerdict::Ask {
            lane: AttentionLane::Now,
            reason: "host shell requires approval".into(),
        };

        // 1. Concurrent Approve resolution.
        let broker_worker = Arc::clone(&broker);
        let req_clone = req.clone();
        let verdict_clone = verdict.clone();
        let handle = thread::spawn(move || broker_worker.decide(&req_clone, &verdict_clone));

        let pending_id = loop {
            let list = broker.pending();
            if let Some(first) = list.first() {
                assert_eq!(first.category, ActionCategory::HostShell);
                assert_eq!(first.target, "rm -rf /tmp/demo");
                break first.id.clone();
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert!(broker.resolve(&pending_id, ApprovalDecision::Approve));
        assert!(!broker.resolve(&pending_id, ApprovalDecision::Approve));
        assert_eq!(handle.join().unwrap(), ApprovalDecision::Approve);
        assert!(broker.pending().is_empty());

        // 2. Concurrent Reject resolution via cancel_all.
        let broker_worker = Arc::clone(&broker);
        let req_clone = req.clone();
        let verdict_clone = verdict.clone();
        let handle = thread::spawn(move || broker_worker.decide(&req_clone, &verdict_clone));
        while broker.pending_count() == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        broker.cancel_all();
        assert_eq!(
            handle.join().unwrap(),
            ApprovalDecision::Reject {
                note: Some("daemon shutting down".to_string())
            }
        );
        assert!(broker.pending().is_empty());

        // 3. Fail-closed timeout.
        let short_broker = ApprovalBroker::new(Duration::from_millis(20));
        assert_eq!(
            short_broker.decide(&req, &verdict),
            ApprovalDecision::Reject {
                note: Some("approval timed out".to_string())
            }
        );
        assert!(short_broker.pending().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_broker_works_inside_multithread_tokio_runtime() {
        let broker = Arc::new(ApprovalBroker::new(Duration::from_secs(2)));
        let req = PolicyRequest {
            principal: Principal::Continuum,
            taint: TaintLevel::UntrustedExternal,
            tool: "desktop_click".into(),
            category: ActionCategory::DesktopInput,
            target: "button:ok".into(),
        };
        let verdict = PolicyVerdict::Ask {
            lane: AttentionLane::Now,
            reason: "desktop input requires approval".into(),
        };

        let resolver_broker = Arc::clone(&broker);
        let resolver = tokio::spawn(async move {
            loop {
                if let Some(item) = resolver_broker.pending().first() {
                    assert!(resolver_broker.resolve(
                        &item.id,
                        ApprovalDecision::ApproveWithNote("approved in tui".into()),
                    ));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let decision = broker.decide(&req, &verdict);
        resolver.await.unwrap();
        assert_eq!(
            decision,
            ApprovalDecision::ApproveWithNote("approved in tui".into())
        );
    }

    fn engine_question() -> EngineQuestion {
        EngineQuestion {
            category: ActionCategory::HostShell,
            target: "rm -rf build".into(),
            taint: TaintLevel::TrustedUser,
            operation: "run command".into(),
            why: "destructive action".into(),
            offered: vec![OfferedAnswer { answer: ApprovalAnswer::Once, rule: None }],
        }
    }

    #[tokio::test]
    async fn an_engine_question_is_answered_with_the_chosen_answer_and_withdrawn_when_unanswered() {
        let broker = Arc::new(ApprovalBroker::new(Duration::from_millis(400)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        broker.set_observer(Arc::new(move |n| sink.lock().unwrap().push(n)));

        let b = Arc::clone(&broker);
        let ask = tokio::spawn(async move { b.ask_engine(engine_question()).await });
        let pending = loop {
            if let Some(p) = broker.pending().first() {
                break p.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(pending.operation.as_deref(), Some("run command"));
        assert_eq!(pending.why.as_deref(), Some("destructive action"));
        assert_eq!(pending.offered.len(), 1);
        assert!(broker.resolve_with_answer(
            &pending.id,
            ApprovalDecision::Approve,
            Some(ApprovalAnswer::Here)
        ));
        let answer = ask.await.unwrap().unwrap();
        assert_eq!(answer.resolved(), ApprovalAnswer::Here);

        // Unanswered: withdrawn after the timeout, observers told.
        let out = broker.ask_engine(engine_question()).await;
        assert_eq!(out.unwrap_err(), AskOutcome::Unanswered);
        assert_eq!(broker.pending_count(), 0);
        let notices = seen.lock().unwrap();
        assert_eq!(
            notices.iter().filter(|n| matches!(n, ApprovalNotice::Requested(_))).count(),
            2
        );
        assert!(matches!(notices.last(), Some(ApprovalNotice::Resolved { approved: false, .. })));
    }

    #[test]
    fn answers_of_old_and_contradicting_clients_are_read_safely() {
        let mk = |decision, answer| EngineAnswer { decision, answer };
        let reject = || ApprovalDecision::Reject { note: None };
        // Old client: approve is once, a rejection is no.
        assert_eq!(mk(ApprovalDecision::Approve, None).resolved(), ApprovalAnswer::Once);
        assert_eq!(mk(reject(), None).resolved(), ApprovalAnswer::No);
        // An explicit refusal wins; a yes answer with a rejection reads as no.
        assert_eq!(mk(ApprovalDecision::Approve, Some(ApprovalAnswer::Never)).resolved(), ApprovalAnswer::Never);
        assert_eq!(mk(reject(), Some(ApprovalAnswer::Everywhere)).resolved(), ApprovalAnswer::No);
        assert_eq!(
            mk(ApprovalDecision::Approve, Some(ApprovalAnswer::Everywhere)).resolved(),
            ApprovalAnswer::Everywhere
        );
    }

    #[test]
    fn a_policy_approval_a_client_approved_is_remembered_for_the_engine() {
        let broker = Arc::new(ApprovalBroker::new(Duration::from_secs(5)));
        let b = Arc::clone(&broker);
        let h = thread::spawn(move || {
            let req = PolicyRequest {
                principal: Principal::Continuum,
                taint: TaintLevel::UntrustedExternal,
                tool: "bash".into(),
                category: ActionCategory::HostShell,
                target: "make install".into(),
            };
            b.decide_with_id(
                &req,
                &PolicyVerdict::Ask { lane: AttentionLane::Now, reason: "taint".into() },
            )
        });
        let id = loop {
            if let Some(p) = broker.pending().first() {
                break p.id.clone();
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert!(!broker.is_granted(&id));
        assert!(broker.resolve(&id, ApprovalDecision::Approve));
        let (decision, got) = h.join().unwrap();
        assert!(matches!(decision, ApprovalDecision::Approve));
        assert_eq!(got.as_deref(), Some(id.as_str()));
        assert!(broker.is_granted(&id));
        assert_eq!(
            broker.take_granted(&id),
            Some((ActionCategory::HostShell, "make install".to_string()))
        );
        // Single use.
        assert!(broker.take_granted(&id).is_none());
        assert!(broker.take_granted("apr-never-sent").is_none());
    }
}
