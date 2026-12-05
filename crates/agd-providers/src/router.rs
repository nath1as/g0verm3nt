//! Model router, local KV-slot concurrency guard, and exact `CostLedger` accounting.
//!
//! Coordinates endpoint profiles across all four wire dialects while isolating
//! `llama.cpp` slot `0` for primary `Continuum` turns (`MultiSlot`), preventing
//! `agd infer --no-hooks` deadlocks (`SingleSlotFailFast`), and dropping HTTP
//! slot locks immediately when streaming completes.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use agd_core::pricing::{CostLedger, UsageReport};
use agd_core::resolve::PromptPlan;
use agd_core::schema::{ModelId, ProviderId};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::types::{
    CurlTransport, DialectResponse, GenerateOptions, HttpTransport, ProviderDialect,
    ProviderError, Result, StreamEvent,
};

tokio::task_local! {
    /// Names the purpose of the calls made inside [`with_call_label`] for [`CallObserver`]s.
    static CALL_LABEL: &'static str;
}

/// Run `fut` so that every router call made inside it is reported to the [`CallObserver`] with
/// `label` (`decider`, `subagent`, `infer`, ...). Calls outside any label are reported as
/// `mind` for [`CallerRole::Continuum`] and `side_call` otherwise. Purely informational.
pub async fn with_call_label<F: std::future::Future>(label: &'static str, fut: F) -> F::Output {
    CALL_LABEL.scope(label, fut).await
}

/// How a routed call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallOutcome {
    Ok,
    ContextOverflow,
    /// The caller gave up after a wall-clock timeout; the call was cancelled (see
    /// [`ModelRouter::record_external_call`]).
    Timeout,
    /// Any other provider error, by class: `http_status`, `transport`, `decode`, `config`,
    /// `slot_busy`, `json`.
    Error(&'static str),
}

/// What a [`CallObserver`] is told after every routed call. Numbers and names only: no prompt
/// or reply text.
#[derive(Debug, Clone)]
pub struct CallObservation {
    pub model: ModelId,
    pub role: CallerRole,
    /// The call's purpose: see [`with_call_label`].
    pub label: &'static str,
    pub outcome: CallOutcome,
    /// Provider-reported usage; `None` when the call failed.
    pub usage: Option<UsageReport>,
    /// Wall time of the whole call, in milliseconds.
    pub total_ms: u64,
    /// Time until the first text, reasoning or tool-call event, when one arrived.
    pub first_token_ms: Option<u64>,
    /// The materializer's estimate of the prompt, in tokens.
    pub est_prompt_tokens: usize,
}

/// Receives a [`CallObservation`] after every call of a [`ModelRouter`]. Called inline on the
/// calling task after the ledger was updated; it must be quick and must not panic.
pub trait CallObserver: Send + Sync {
    fn call_finished(&self, observation: &CallObservation);
}

/// Distinguishes primary root Continuum inference from hook side-calls and subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallerRole {
    /// Primary Continuum turn; receives dedicated slot `0` on [`LocalSlotPolicy::MultiSlot`].
    Continuum,
    /// `agd infer --no-hooks` hook call or isolated subagent; uses slots `1..n_parallel`.
    SideCallOrSubagent,
}

/// Concurrency and KV-slot pinning policy for an inference endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalSlotPolicy {
    /// `llama.cpp` with `n_parallel >= 2`: slot `0` reserved for [`CallerRole::Continuum`],
    /// slots `1..n_parallel` pooled for [`CallerRole::SideCallOrSubagent`].
    MultiSlot { n_parallel: usize },
    /// Single-slot endpoint (`n_parallel == 1`) returning [`ProviderError::SlotBusy`] immediately
    /// when busy so hooks calling `agd infer` never deadlock.
    SingleSlotFailFast,
    /// Single-slot endpoint (`n_parallel == 1`) serializing callers via an async mutex, opting
    /// into KV eviction while releasing immediately on stream completion.
    SingleSlotAllowEviction,
    /// Concurrent pool with no explicit `id_slot` pinning (`vLLM`, `SGLang`, cloud APIs).
    UnboundedPool,
}

struct SideSlotRelease {
    slot_id: i32,
    free_slots: Arc<Mutex<VecDeque<i32>>>,
}

/// Per-endpoint concurrency controller implementing [`LocalSlotPolicy`].
#[derive(Debug)]
pub struct LocalSlotPool {
    endpoint_id: String,
    policy: LocalSlotPolicy,
    single_sem: Option<Arc<Semaphore>>,
    slot0_sem: Option<Arc<Semaphore>>,
    side_sem: Option<Arc<Semaphore>>,
    free_side_slots: Option<Arc<Mutex<VecDeque<i32>>>>,
}

impl LocalSlotPool {
    /// Build a concurrency controller for `endpoint_id` governed by `policy`.
    pub fn new(endpoint_id: impl Into<String>, policy: LocalSlotPolicy) -> Self {
        let endpoint_id = endpoint_id.into();
        match policy {
            LocalSlotPolicy::UnboundedPool => Self {
                endpoint_id,
                policy,
                single_sem: None,
                slot0_sem: None,
                side_sem: None,
                free_side_slots: None,
            },
            LocalSlotPolicy::SingleSlotFailFast | LocalSlotPolicy::SingleSlotAllowEviction => {
                Self {
                    endpoint_id,
                    policy,
                    single_sem: Some(Arc::new(Semaphore::new(1))),
                    slot0_sem: None,
                    side_sem: None,
                    free_side_slots: None,
                }
            }
            LocalSlotPolicy::MultiSlot { n_parallel } => {
                let side_count = n_parallel.saturating_sub(1);
                let mut queue = VecDeque::with_capacity(side_count);
                for slot in 1..n_parallel {
                    if let Ok(slot_i32) = i32::try_from(slot) {
                        queue.push_back(slot_i32);
                    }
                }
                let actual_side = queue.len();
                Self {
                    endpoint_id,
                    policy,
                    single_sem: None,
                    slot0_sem: (n_parallel >= 2).then(|| Arc::new(Semaphore::new(1))),
                    side_sem: (actual_side > 0).then(|| Arc::new(Semaphore::new(actual_side))),
                    free_side_slots: (actual_side > 0).then(|| Arc::new(Mutex::new(queue))),
                }
            }
        }
    }

    /// Endpoint identifier associated with this pool.
    pub fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    /// Configured slot policy.
    pub fn policy(&self) -> LocalSlotPolicy {
        self.policy
    }

    /// Acquire a [`LocalSlotGuard`] for `role`, releasing automatically on `Drop`.
    pub async fn acquire(&self, role: CallerRole) -> Result<LocalSlotGuard> {
        match self.policy {
            LocalSlotPolicy::UnboundedPool => Ok(LocalSlotGuard {
                slot_id: None,
                side_release: None,
                permit: None,
            }),
            LocalSlotPolicy::SingleSlotFailFast => {
                let sem = self
                    .single_sem
                    .as_ref()
                    .ok_or_else(|| ProviderError::InvalidConfig("missing single slot sem".into()))?;
                let permit = sem
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| ProviderError::SlotBusy {
                        endpoint: self.endpoint_id.clone(),
                    })?;
                Ok(LocalSlotGuard {
                    slot_id: None,
                    side_release: None,
                    permit: Some(permit),
                })
            }
            LocalSlotPolicy::SingleSlotAllowEviction => {
                let sem = self
                    .single_sem
                    .as_ref()
                    .ok_or_else(|| ProviderError::InvalidConfig("missing single slot sem".into()))?;
                let permit = sem.clone().acquire_owned().await.map_err(|_| {
                    ProviderError::Transport(format!(
                        "slot semaphore closed on endpoint `{}`",
                        self.endpoint_id
                    ))
                })?;
                Ok(LocalSlotGuard {
                    slot_id: None,
                    side_release: None,
                    permit: Some(permit),
                })
            }
            LocalSlotPolicy::MultiSlot { n_parallel } => {
                if n_parallel < 2 {
                    return Err(ProviderError::InvalidConfig(format!(
                        "MultiSlot requires n_parallel >= 2 on endpoint `{}` (got {n_parallel})",
                        self.endpoint_id
                    )));
                }
                match role {
                    CallerRole::Continuum => {
                        let sem = self.slot0_sem.as_ref().ok_or_else(|| {
                            ProviderError::InvalidConfig("missing slot 0 semaphore".into())
                        })?;
                        let permit = sem.clone().acquire_owned().await.map_err(|_| {
                            ProviderError::Transport(format!(
                                "slot 0 semaphore closed on endpoint `{}`",
                                self.endpoint_id
                            ))
                        })?;
                        Ok(LocalSlotGuard {
                            slot_id: Some(0),
                            side_release: None,
                            permit: Some(permit),
                        })
                    }
                    CallerRole::SideCallOrSubagent => {
                        let sem = self.side_sem.as_ref().ok_or_else(|| {
                            ProviderError::InvalidConfig(format!(
                                "no side slots available on endpoint `{}`",
                                self.endpoint_id
                            ))
                        })?;
                        let free_slots = self.free_side_slots.as_ref().ok_or_else(|| {
                            ProviderError::InvalidConfig(format!(
                                "missing free slot queue on endpoint `{}`",
                                self.endpoint_id
                            ))
                        })?;
                        let permit = sem.clone().acquire_owned().await.map_err(|_| {
                            ProviderError::Transport(format!(
                                "side slot semaphore closed on endpoint `{}`",
                                self.endpoint_id
                            ))
                        })?;
                        let slot_id = {
                            let mut queue =
                                free_slots.lock().unwrap_or_else(|e| e.into_inner());
                            queue.pop_front().ok_or_else(|| {
                                ProviderError::Transport(format!(
                                    "side slot pool desynchronized on endpoint `{}`",
                                    self.endpoint_id
                                ))
                            })?
                        };
                        Ok(LocalSlotGuard {
                            slot_id: Some(slot_id),
                            side_release: Some(SideSlotRelease {
                                slot_id,
                                free_slots: Arc::clone(free_slots),
                            }),
                            permit: Some(permit),
                        })
                    }
                }
            }
        }
    }
}

/// RAII guard holding an acquired endpoint concurrency slot for the duration of an HTTP stream.
///
/// Automatically returns any assigned `MultiSlot` side slot ID and semaphore permit on `Drop`,
/// ensuring slot locks are never held across lifecycle hooks or tool executions.
pub struct LocalSlotGuard {
    slot_id: Option<i32>,
    side_release: Option<SideSlotRelease>,
    permit: Option<OwnedSemaphorePermit>,
}

impl LocalSlotGuard {
    /// Convenience constructor acquiring a slot from `pool` for `role`.
    pub async fn acquire(pool: &LocalSlotPool, role: CallerRole) -> Result<Self> {
        pool.acquire(role).await
    }

    /// Assigned `llama.cpp` `id_slot` (`Some(0)` for Continuum on `MultiSlot`, `Some(1..n)`
    /// for side-calls/subagents, or `None` for single-slot / unbounded endpoints).
    pub fn slot_id(&self) -> Option<i32> {
        self.slot_id
    }
}

impl fmt::Debug for LocalSlotGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalSlotGuard")
            .field("slot_id", &self.slot_id)
            .finish_non_exhaustive()
    }
}

impl Drop for LocalSlotGuard {
    fn drop(&mut self) {
        // Return the slot ID to the queue BEFORE dropping the semaphore permit so the next
        // woken waiter always observes the freed slot in `free_slots`.
        if let Some(rel) = self.side_release.take() {
            let mut queue = rel.free_slots.lock().unwrap_or_else(|e| e.into_inner());
            queue.push_back(rel.slot_id);
        }
        let _ = self.permit.take();
    }
}

/// Registered provider endpoint binding a wire dialect and its local concurrency policy.
#[derive(Clone)]
pub struct EndpointProfile {
    pub id: String,
    pub provider: ProviderId,
    pub dialect: Arc<dyn ProviderDialect>,
    pub slot_policy: LocalSlotPolicy,
}

impl EndpointProfile {
    /// Construct an [`EndpointProfile`] wrapping any [`ProviderDialect`].
    pub fn new(
        id: impl Into<String>,
        provider: ProviderId,
        dialect: Arc<dyn ProviderDialect>,
        slot_policy: LocalSlotPolicy,
    ) -> Self {
        Self {
            id: id.into(),
            provider,
            dialect,
            slot_policy,
        }
    }
}

impl fmt::Debug for EndpointProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointProfile")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("slot_policy", &self.slot_policy)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct RegisteredEndpoint {
    profile: EndpointProfile,
    slot_pool: Arc<LocalSlotPool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteTarget {
    endpoint_id: String,
    model: ModelId,
}

#[derive(Default)]
struct RouteTables {
    endpoints: HashMap<String, RegisteredEndpoint>,
    aliases: HashMap<String, RouteTarget>,
}

/// Routes model aliases to registered [`EndpointProfile`]s, guards local slots strictly across
/// the HTTP stream lifetime, and accumulates completed [`UsageReport`](agd_core::pricing::UsageReport)s
/// into an `Arc<std::sync::Mutex<CostLedger>>`.
///
/// The endpoint and alias tables sit behind one `RwLock`, so a router shared as
/// `Arc<ModelRouter>` can have a provider replaced at runtime ([`Self::replace_provider`],
/// [`Self::remove_provider`]) while turns run. Each call resolves its alias once, clones the
/// endpoint (dialect and slot pool are `Arc`s) and releases the lock before any I/O, so a call
/// already in flight finishes with the endpoint it started with and the next call sees the new
/// one. The ledger is not part of the tables and survives every swap.
pub struct ModelRouter {
    transport: Arc<dyn HttpTransport>,
    tables: Arc<RwLock<RouteTables>>,
    ledger: Arc<Mutex<CostLedger>>,
    /// The configured spend guard applies to the whole process, including independent conversations.
    root_ledger: Arc<Mutex<CostLedger>>,
    thread_spend: Arc<Mutex<f64>>,
    observer: RwLock<Option<Arc<dyn CallObserver>>>,
}

impl Default for ModelRouter {
    fn default() -> Self {
        Self::new(Arc::new(CurlTransport::new()))
    }
}

impl ModelRouter {
    /// Create a router using `transport` and a fresh [`CostLedger`].
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self::new_with_ledger(transport, Arc::new(Mutex::new(CostLedger::new())))
    }

    /// Create a router sharing an externally managed [`CostLedger`].
    pub fn new_with_ledger(
        transport: Arc<dyn HttpTransport>,
        ledger: Arc<Mutex<CostLedger>>,
    ) -> Self {
        Self {
            transport,
            tables: Arc::new(RwLock::new(RouteTables::default())),
            root_ledger: Arc::clone(&ledger),
            thread_spend: Arc::new(Mutex::new(0.0)),
            ledger,
            observer: RwLock::new(None),
        }
    }

    /// Share the current provider configuration and slot pools, with separate conversation usage.
    pub fn for_conversation(&self) -> Self {
        let ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner()).with_fresh_usage();
        Self {
            transport: Arc::clone(&self.transport),
            tables: Arc::clone(&self.tables),
            root_ledger: Arc::clone(&self.root_ledger),
            thread_spend: Arc::clone(&self.thread_spend),
            ledger: Arc::new(Mutex::new(ledger)),
            observer: RwLock::new(None),
        }
    }

    pub fn exceeds_usd_budget(&self, limit: f64) -> bool {
        let spent = *self.thread_spend.lock().unwrap_or_else(|e| e.into_inner());
        self.root_ledger.lock().unwrap_or_else(|e| e.into_inner()).exceeds_usd_budget(limit - spent)
    }

    fn record_usage(&self, model: &ModelId, usage: UsageReport) {
        let cost = self.ledger.lock().unwrap_or_else(|e| e.into_inner()).record(model, usage);
        if !Arc::ptr_eq(&self.ledger, &self.root_ledger) {
            *self.thread_spend.lock().unwrap_or_else(|e| e.into_inner()) += cost;
        }
    }

    /// Report every later call to `observer` (replacing a previous one).
    pub fn set_observer(&self, observer: Arc<dyn CallObserver>) {
        *self.observer.write().unwrap_or_else(|e| e.into_inner()) = Some(observer);
    }

    /// The transport this router sends its calls through.
    pub fn transport(&self) -> &Arc<dyn HttpTransport> {
        &self.transport
    }

    fn read_tables(&self) -> std::sync::RwLockReadGuard<'_, RouteTables> {
        self.tables.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_tables(&self) -> std::sync::RwLockWriteGuard<'_, RouteTables> {
        self.tables.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Register or replace an [`EndpointProfile`], initializing its [`LocalSlotPool`].
    pub fn register_endpoint(&mut self, profile: EndpointProfile) {
        let slot_pool = Arc::new(LocalSlotPool::new(profile.id.clone(), profile.slot_policy));
        let id = profile.id.clone();
        self.write_tables()
            .endpoints
            .insert(id, RegisteredEndpoint { profile, slot_pool });
    }

    /// Builder-style variant of [`Self::register_endpoint`].
    pub fn with_endpoint(mut self, profile: EndpointProfile) -> Self {
        self.register_endpoint(profile);
        self
    }

    /// Map a human/config alias (e.g. `"sonnet"`, `"syn:large:text"`, `"local"`) to `(endpoint_id, ModelId)`.
    pub fn register_alias(
        &mut self,
        alias: impl Into<String>,
        endpoint_id: impl Into<String>,
        model: ModelId,
    ) {
        self.write_tables()
            .aliases
            .insert(
                alias.into(),
                RouteTarget {
                    endpoint_id: endpoint_id.into(),
                    model,
                },
            );
    }

    /// Builder-style variant of [`Self::register_alias`].
    pub fn with_alias(
        mut self,
        alias: impl Into<String>,
        endpoint_id: impl Into<String>,
        model: ModelId,
    ) -> Self {
        self.register_alias(alias, endpoint_id, model);
        self
    }

    /// Atomically replace one endpoint and every alias that routes to it: under a single write
    /// lock the old endpoint's aliases are dropped, `profile` gets a fresh [`LocalSlotPool`] and
    /// `aliases` (`(alias, model)` pairs, all routed to `profile.id`) are installed. A reader sees
    /// either the old state or the new one, never a mixture. Calls already in flight keep the
    /// endpoint they resolved.
    pub fn replace_provider(&self, profile: EndpointProfile, aliases: Vec<(String, ModelId)>) {
        let id = profile.id.clone();
        let slot_pool = Arc::new(LocalSlotPool::new(id.clone(), profile.slot_policy));
        let mut tables = self.write_tables();
        tables.aliases.retain(|_, target| target.endpoint_id != id);
        tables
            .endpoints
            .insert(id.clone(), RegisteredEndpoint { profile, slot_pool });
        for (alias, model) in aliases {
            tables.aliases.insert(
                alias,
                RouteTarget {
                    endpoint_id: id.clone(),
                    model,
                },
            );
        }
    }

    /// Atomically remove an endpoint and every alias that routes to it.
    pub fn remove_provider(&self, endpoint_id: &str) {
        let mut tables = self.write_tables();
        tables.endpoints.remove(endpoint_id);
        tables
            .aliases
            .retain(|_, target| target.endpoint_id != endpoint_id);
    }

    /// Access the shared [`CostLedger`].
    pub fn ledger(&self) -> &Arc<Mutex<CostLedger>> {
        &self.ledger
    }

    /// A copy of an endpoint profile by ID.
    pub fn endpoint(&self, endpoint_id: &str) -> Option<EndpointProfile> {
        self.read_tables()
            .endpoints
            .get(endpoint_id)
            .map(|e| e.profile.clone())
    }

    /// An endpoint's [`LocalSlotPool`] by endpoint ID.
    pub fn slot_pool(&self, endpoint_id: &str) -> Option<Arc<LocalSlotPool>> {
        self.read_tables()
            .endpoints
            .get(endpoint_id)
            .map(|e| Arc::clone(&e.slot_pool))
    }

    fn resolve_registered(&self, alias: &str) -> Result<(RegisteredEndpoint, ModelId)> {
        let tables = self.read_tables();
        if let Some(target) = tables.aliases.get(alias) {
            let registered = tables.endpoints.get(&target.endpoint_id).ok_or_else(|| {
                ProviderError::InvalidConfig(format!(
                    "alias `{alias}` points to unregistered endpoint `{}`",
                    target.endpoint_id
                ))
            })?;
            return Ok((registered.clone(), target.model.clone()));
        }

        if let Some((prefix, model_name)) = alias.split_once(':') {
            let endpoint_key = match prefix.trim().to_ascii_lowercase().as_str() {
                "syn" => "synthetic".to_string(),
                other => other.to_string(),
            };
            let clean_model = model_name.trim();
            if !clean_model.is_empty()
                && let Some(registered) = tables.endpoints.get(&endpoint_key)
            {
                let model = ModelId::new(registered.profile.provider, clean_model);
                return Ok((registered.clone(), model));
            }
        }

        Err(ProviderError::InvalidConfig(format!(
            "unknown model alias `{alias}`"
        )))
    }

    /// Resolve `alias` to its registered `(EndpointProfile, ModelId)`.
    pub fn resolve_alias(&self, alias: &str) -> Result<(EndpointProfile, ModelId)> {
        let (registered, model) = self.resolve_registered(alias)?;
        Ok((registered.profile, model))
    }

    /// Acquire the endpoint's [`LocalSlotGuard`] for `alias` and `role`.
    pub async fn acquire_slot(&self, alias: &str, role: CallerRole) -> Result<LocalSlotGuard> {
        let (registered, _) = self.resolve_registered(alias)?;
        registered.slot_pool.acquire(role).await
    }

    /// Report a call that did not go through [`Self::generate`] to the ledger and the
    /// [`CallObserver`]: a key-validation request, or a call its caller cancelled after a
    /// wall-clock timeout (`CallOutcome::Timeout`, no usage). `usage` of a successful call is
    /// priced into the ledger exactly as a routed call's is. The label is the one set by
    /// [`with_call_label`] around the caller, else `label`. Never fails.
    #[allow(clippy::too_many_arguments)]
    pub fn record_external_call(
        &self,
        model: &ModelId,
        role: CallerRole,
        label: &'static str,
        outcome: CallOutcome,
        usage: Option<UsageReport>,
        total_ms: u64,
        first_token_ms: Option<u64>,
        est_prompt_tokens: usize,
    ) {
        if let (CallOutcome::Ok, Some(usage)) = (outcome, usage) {
            self.record_usage(model, usage);
        }
        let observer = self.observer.read().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(observer) = observer else {
            return;
        };
        let obs = CallObservation {
            model: model.clone(),
            role,
            label: CALL_LABEL.try_with(|l| *l).unwrap_or(label),
            outcome,
            usage,
            total_ms,
            first_token_ms,
            est_prompt_tokens,
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observer.call_finished(&obs)));
    }

    /// The call to `alias` was cancelled by the caller's wall-clock timeout after `elapsed`:
    /// observe it with outcome `timeout`. An unknown alias is ignored.
    pub fn record_timeout(
        &self,
        alias: &str,
        role: CallerRole,
        elapsed: std::time::Duration,
        est_prompt_tokens: usize,
    ) {
        let Ok((_, model)) = self.resolve_alias(alias) else {
            return;
        };
        let default_label = match role {
            CallerRole::Continuum => "mind",
            CallerRole::SideCallOrSubagent => "side_call",
        };
        self.record_external_call(
            &model,
            role,
            default_label,
            CallOutcome::Timeout,
            None,
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            None,
            est_prompt_tokens,
        );
    }

    /// Dispatch a streaming inference call for `alias` using the router's configured transport.
    pub async fn generate(
        &self,
        alias: &str,
        role: CallerRole,
        plan: &PromptPlan,
        opts: &GenerateOptions,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<DialectResponse> {
        self.generate_with_transport(self.transport.as_ref(), alias, role, plan, opts, on_event)
            .await
    }

    /// Dispatch a streaming inference call for `alias` using an explicit `transport`.
    ///
    /// Acquires the endpoint's [`LocalSlotGuard`] ONLY for the duration of the HTTP stream,
    /// drops it immediately when streaming completes, and records usage into [`CostLedger`].
    pub async fn generate_with_transport(
        &self,
        transport: &dyn HttpTransport,
        alias: &str,
        role: CallerRole,
        plan: &PromptPlan,
        opts: &GenerateOptions,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<DialectResponse> {
        let (registered, target_model) = self.resolve_registered(alias)?;

        let started = std::time::Instant::now();
        let slot_guard = registered.slot_pool.acquire(role).await?;
        let mut effective_opts = opts.clone();
        if let Some(slot_id) = slot_guard.slot_id() {
            effective_opts.local_slot_id = Some(slot_id);
        } else {
            effective_opts.local_slot_id = None;
        }

        // Time to first token, observed without changing what the caller sees.
        let mut first_token_ms: Option<u64> = None;
        let mut timed = |ev: StreamEvent| {
            if first_token_ms.is_none()
                && matches!(
                    ev,
                    StreamEvent::TextDelta { .. }
                        | StreamEvent::ReasoningDelta { .. }
                        | StreamEvent::ToolUseCompleted { .. }
                )
            {
                first_token_ms =
                    Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            }
            on_event(ev)
        };
        let stream_result = registered
            .profile
            .dialect
            .generate(
                transport,
                &target_model.model,
                plan,
                &effective_opts,
                &mut timed,
            )
            .await;

        // Release slot immediately on stream completion (before ledger lock or any caller hooks/tools).
        drop(slot_guard);

        let observer = self
            .observer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let notify = |outcome: CallOutcome, usage: Option<UsageReport>| {
            let Some(observer) = &observer else {
                return;
            };
            let label = CALL_LABEL.try_with(|l| *l).unwrap_or(match role {
                CallerRole::Continuum => "mind",
                CallerRole::SideCallOrSubagent => "side_call",
            });
            let obs = CallObservation {
                model: target_model.clone(),
                role,
                label,
                outcome,
                usage,
                total_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                first_token_ms,
                est_prompt_tokens: plan.estimated_tokens,
            };
            // A misbehaving observer must never fail a call.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.call_finished(&obs)
            }));
        };

        let response = match stream_result {
            Ok(r) => r,
            Err(err) => {
                notify(
                    match &err {
                        ProviderError::ContextOverflow { .. } => CallOutcome::ContextOverflow,
                        ProviderError::SlotBusy { .. } => CallOutcome::Error("slot_busy"),
                        ProviderError::HttpStatus { .. } => CallOutcome::Error("http_status"),
                        ProviderError::Transport(_) => CallOutcome::Error("transport"),
                        ProviderError::Decode(_) => CallOutcome::Error("decode"),
                        ProviderError::InvalidConfig(_) => CallOutcome::Error("config"),
                        ProviderError::Json(_) => CallOutcome::Error("json"),
                    },
                    None,
                );
                return Err(err);
            }
        };
        self.record_usage(&target_model, response.usage);
        notify(CallOutcome::Ok, Some(response.usage));

        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashSet, VecDeque};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::Bytes;
    use agd_core::pricing::{ModelPricing, UsageReportExt};
    use agd_core::resolve::SystemBlock;
    use agd_core::schema::{ContentBlock, MessageRole, TaintLevel};
    use agd_core::wire::WireMessage;
    use tokio::sync::Notify;

    use crate::chat_completions::{ChatCompletionsConfig, ChatCompletionsDialect};
    use crate::openai_responses::{OpenAiResponsesConfig, OpenAiResponsesDialect};
    use crate::types::{BoxByteStream, HttpRequest, MockTransport, ProviderFuture};

    fn minimal_plan(prompt: &str) -> PromptPlan {
        PromptPlan {
            tools: Vec::new(),
            system_blocks: vec![SystemBlock {
                text: "System".into(),
                cache_breakpoint: None,
            }],
            messages: vec![WireMessage::new(
                MessageRole::User,
                vec![ContentBlock::Text {
                    text: prompt.to_string(),
                }],
            )],
            estimated_tokens: 20,
            effective_taint: TaintLevel::TrustedUser,
            rebase_trigger: agd_core::resolve::RebaseTrigger::None,
            manifest: String::new(),
            bp1_active: false,
            bp2_active: false,
            bp3_message_index: None,
        }
    }

    struct GatedCall {
        started: Arc<Notify>,
        release: Arc<Notify>,
        chunks: Vec<Bytes>,
    }

    #[derive(Default)]
    struct GatedTransport {
        recorded: Mutex<Vec<HttpRequest>>,
        queue: Mutex<VecDeque<GatedCall>>,
    }

    impl GatedTransport {
        fn push_gated(&self, started: Arc<Notify>, release: Arc<Notify>, chunks: Vec<String>) {
            self.queue.lock().unwrap().push_back(GatedCall {
                started,
                release,
                chunks: chunks.into_iter().map(Bytes::from).collect(),
            });
        }

        fn take_recorded(&self) -> Vec<HttpRequest> {
            std::mem::take(&mut *self.recorded.lock().unwrap())
        }
    }

    impl HttpTransport for GatedTransport {
        fn post_stream<'a>(&'a self, req: HttpRequest) -> ProviderFuture<'a, Result<BoxByteStream>> {
            self.recorded.lock().unwrap().push(req);
            let next = self.queue.lock().unwrap().pop_front();
            Box::pin(async move {
                let call = next.ok_or_else(|| {
                    ProviderError::Transport("missing scripted gated call".into())
                })?;
                let started = call.started;
                let release = call.release;
                let chunks = call.chunks;
                let stream = futures::stream::unfold(
                    (Some((started, release)), VecDeque::from(chunks)),
                    |(gate, mut rest)| async move {
                        if let Some((started, release)) = gate {
                            started.notify_one();
                            release.notified().await;
                        }
                        rest.pop_front().map(|chunk| (Ok(chunk), (None, rest)))
                    },
                );
                Ok(Box::pin(stream) as BoxByteStream)
            })
        }
    }

    fn chat_ok_chunks(text: &str, prompt_tokens: u64, cached: u64, completion: u64) -> Vec<String> {
        vec![
            format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}]}}\n\n"
            ),
            format!(
                "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{prompt_tokens},\"prompt_tokens_details\":{{\"cached_tokens\":{cached}}},\"completion_tokens\":{completion}}}}}\n\ndata: [DONE]\n\n"
            ),
        ]
    }

    fn synthetic_profile(key: &str) -> EndpointProfile {
        EndpointProfile::new(
            "synthetic",
            ProviderId::Synthetic,
            Arc::new(ChatCompletionsDialect::new(ChatCompletionsConfig::synthetic(key))),
            LocalSlotPolicy::UnboundedPool,
        )
    }

    #[tokio::test]
    async fn replace_provider_swaps_endpoint_and_aliases_atomically_and_keeps_the_ledger() {
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(chat_ok_chunks("one", 100, 0, 10));
        transport.push_sse_chunks(chat_ok_chunks("two", 100, 0, 10));
        let mut router = ModelRouter::new(transport.clone());
        router.register_endpoint(synthetic_profile("old-key-00000000"));
        let model = ModelId::new(ProviderId::Synthetic, "syn:small:text");
        router.register_alias("default", "synthetic", model.clone());
        router.register_alias("stale", "synthetic", model.clone());
        let router = Arc::new(router);
        let opts = GenerateOptions::default();

        router
            .generate("default", CallerRole::Continuum, &minimal_plan("a"), &opts, &mut |_| {})
            .await
            .unwrap();
        let before = router.ledger().lock().unwrap().total_cost_usd();
        assert_eq!(router.ledger().lock().unwrap().call_count(), 1);

        // The new key's endpoint replaces the old; the alias set is exactly the new one.
        router.replace_provider(
            synthetic_profile("new-key-00000000"),
            vec![("default".to_string(), model.clone())],
        );
        assert!(router.resolve_alias("stale").is_err(), "aliases of the old endpoint are dropped");
        assert!(router.resolve_alias("default").is_ok());
        router
            .generate("default", CallerRole::Continuum, &minimal_plan("b"), &opts, &mut |_| {})
            .await
            .unwrap();

        // The ledger is the same object and kept accumulating.
        assert_eq!(router.ledger().lock().unwrap().call_count(), 2);
        assert!(router.ledger().lock().unwrap().total_cost_usd() > before);
        let recorded = transport.take_recorded();
        let bearer = |r: &crate::types::HttpRequest| {
            r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("authorization")).map(|(_, v)| v.clone())
        };
        assert_eq!(bearer(&recorded[0]).as_deref(), Some("Bearer old-key-00000000"));
        assert_eq!(bearer(&recorded[1]).as_deref(), Some("Bearer new-key-00000000"));

        router.remove_provider("synthetic");
        assert!(router.resolve_alias("default").is_err());
        assert!(router.endpoint("synthetic").is_none());
        assert_eq!(router.ledger().lock().unwrap().call_count(), 2);
    }

    #[test]
    fn conversations_share_provider_updates_and_spending_guard_with_independent_usage() {
        let mut router = ModelRouter::new(Arc::new(MockTransport::new()));
        router.register_endpoint(synthetic_profile("k-00000000"));
        let worker = router.for_conversation();
        let model = ModelId::new(ProviderId::Synthetic, "synthetic-model");
        router.register_alias("shared", "synthetic", model.clone());
        assert_eq!(worker.resolve_alias("shared").unwrap().1, model);
        assert!(Arc::ptr_eq(&router.slot_pool("synthetic").unwrap(), &worker.slot_pool("synthetic").unwrap()));
        worker.record_usage(&model, UsageReport { input_tokens: 100_000, ..Default::default() });
        assert!(router.exceeds_usd_budget(0.0));
        assert!(worker.exceeds_usd_budget(0.0));
        assert_eq!(worker.ledger().lock().unwrap().call_count(), 1);
        assert_eq!(router.ledger().lock().unwrap().call_count(), 0);
        router.remove_provider("synthetic");
        assert!(worker.resolve_alias("shared").is_err());
    }

    #[derive(Default)]
    struct Collect(Mutex<Vec<CallObservation>>);

    impl CallObserver for Collect {
        fn call_finished(&self, o: &CallObservation) {
            self.0.lock().unwrap().push(o.clone());
        }
    }

    struct Panicky;

    impl CallObserver for Panicky {
        fn call_finished(&self, _: &CallObservation) {
            panic!("observer bug");
        }
    }

    #[tokio::test]
    async fn observer_sees_every_call_with_label_usage_timing_and_failures() {
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(chat_ok_chunks("one", 100, 0, 10));
        transport.push_sse_chunks(chat_ok_chunks("two", 100, 0, 10));
        let mut router = ModelRouter::new(transport.clone());
        router.register_endpoint(synthetic_profile("k-00000000"));
        router.register_alias(
            "default",
            "synthetic",
            ModelId::new(ProviderId::Synthetic, "syn:small:text"),
        );
        let seen = Arc::new(Collect::default());
        router.set_observer(seen.clone());
        let opts = GenerateOptions::default();
        let plan = minimal_plan("a");

        let mut events = 0;
        router
            .generate("default", CallerRole::Continuum, &plan, &opts, &mut |_| events += 1)
            .await
            .unwrap();
        assert!(events > 0, "the caller still sees every stream event");
        with_call_label(
            "decider",
            router.generate("default", CallerRole::SideCallOrSubagent, &plan, &opts, &mut |_| {}),
        )
        .await
        .unwrap();
        // No more scripted responses: the next call fails and is observed as a transport error.
        assert!(router
            .generate("default", CallerRole::SideCallOrSubagent, &plan, &opts, &mut |_| {})
            .await
            .is_err());

        let obs = seen.0.lock().unwrap().clone();
        assert_eq!(obs.len(), 3);
        assert_eq!((obs[0].label, obs[0].role), ("mind", CallerRole::Continuum));
        assert_eq!(obs[0].outcome, CallOutcome::Ok);
        assert_eq!(obs[0].usage.unwrap().input_tokens, 100);
        assert!(obs[0].first_token_ms.is_some());
        assert_eq!(obs[0].est_prompt_tokens, 20);
        assert_eq!(obs[1].label, "decider");
        assert_eq!(obs[2].label, "side_call");
        assert!(matches!(obs[2].outcome, CallOutcome::Error(_)));
        assert!(obs[2].usage.is_none());
        // The ledger recorded exactly the successful calls.
        assert_eq!(router.ledger().lock().unwrap().call_count(), 2);
    }

    #[tokio::test]
    async fn a_panicking_observer_never_fails_a_call() {
        let transport = Arc::new(MockTransport::new());
        transport.push_sse_chunks(chat_ok_chunks("one", 100, 0, 10));
        let mut router = ModelRouter::new(transport);
        router.register_endpoint(synthetic_profile("k-00000000"));
        router.register_alias(
            "default",
            "synthetic",
            ModelId::new(ProviderId::Synthetic, "syn:small:text"),
        );
        router.set_observer(Arc::new(Panicky));
        let r = router
            .generate(
                "default",
                CallerRole::Continuum,
                &minimal_plan("a"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await;
        assert!(r.is_ok());
    }

    #[test]
    fn endpoint_and_request_debug_never_print_the_api_key() {
        let key = "debug-secret-key-12345678";
        let profile = synthetic_profile(key);
        assert!(!format!("{profile:?}").contains(key));
        let cfg = ChatCompletionsConfig::synthetic(key);
        assert!(!format!("{cfg:?}").contains(key));
        let req = crate::types::HttpRequest {
            url: "https://x".into(),
            headers: vec![("Authorization".into(), format!("Bearer {key}"))],
            body: Vec::new(),
            timeout_ms: 1,
            method: Default::default(),
        };
        let debug = format!("{req:?}");
        assert!(!debug.contains(key) && debug.contains("Authorization"), "{debug}");
        for text in [
            format!("{:?}", crate::AnthropicConfig::synthetic(key)),
            format!("{:?}", crate::GeminiConfig::new(key)),
            format!("{:?}", crate::OpenAiResponsesConfig::new(key)),
        ] {
            assert!(!text.contains(key), "{text}");
        }
    }

    #[tokio::test]
    async fn single_slot_fail_fast_returns_slot_busy_without_deadlocking() {
        let transport = Arc::new(GatedTransport::default());
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        transport.push_gated(
            Arc::clone(&started),
            Arc::clone(&release),
            chat_ok_chunks("continuum done", 100, 50, 10),
        );
        transport.push_gated(
            Arc::new(Notify::new()),
            {
                let r = Arc::new(Notify::new());
                r.notify_one();
                r
            },
            chat_ok_chunks("hook infer ok", 20, 0, 5),
        );

        let llama = Arc::new(ChatCompletionsDialect::new(ChatCompletionsConfig::llama_cpp(
            "http://127.0.0.1:8080",
        )));
        let router = Arc::new(
            ModelRouter::new(transport.clone())
                .with_endpoint(EndpointProfile::new(
                    "local-llama",
                    ProviderId::Local,
                    llama,
                    LocalSlotPolicy::SingleSlotFailFast,
                ))
                .with_alias(
                    "local",
                    "local-llama",
                    ModelId::new(ProviderId::Local, "qwen3-32b"),
                ),
        );

        let router_bg = Arc::clone(&router);
        let handle = tokio::spawn(async move {
            router_bg
                .generate(
                    "local",
                    CallerRole::Continuum,
                    &minimal_plan("main turn"),
                    &GenerateOptions::default(),
                    &mut |_| {},
                )
                .await
        });

        // Wait until Continuum is actively streaming inside `post_stream`.
        started.notified().await;

        // Hook calling `agd infer` while Continuum is in-flight MUST fail fast with SlotBusy!
        let err = router
            .generate(
                "local",
                CallerRole::SideCallOrSubagent,
                &minimal_plan("hook side call"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderError::SlotBusy { ref endpoint } if endpoint == "local-llama"
        ));

        // Finish Continuum stream; guard releases immediately on Drop.
        release.notify_one();
        let main_resp = handle.await.unwrap().unwrap();
        assert_eq!(
            main_resp.blocks,
            vec![ContentBlock::Text {
                text: "continuum done".into()
            }]
        );

        // Subsequent hook call succeeds immediately once stream finished.
        let side_resp = router
            .generate(
                "local",
                CallerRole::SideCallOrSubagent,
                &minimal_plan("hook retry"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            side_resp.blocks,
            vec![ContentBlock::Text {
                text: "hook infer ok".into()
            }]
        );

        // Verify SingleSlotFailFast never injects `id_slot`.
        let recorded = transport.take_recorded();
        assert_eq!(recorded.len(), 2);
        let req0: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        assert!(req0.get("id_slot").is_none());
    }

    #[tokio::test]
    async fn single_slot_allow_eviction_serializes_and_releases_on_stream_end() {
        let transport = Arc::new(GatedTransport::default());
        let started_1 = Arc::new(Notify::new());
        let release_1 = Arc::new(Notify::new());
        let started_2 = Arc::new(Notify::new());
        let release_2 = Arc::new(Notify::new());

        transport.push_gated(
            Arc::clone(&started_1),
            Arc::clone(&release_1),
            chat_ok_chunks("first", 50, 0, 5),
        );
        transport.push_gated(
            Arc::clone(&started_2),
            Arc::clone(&release_2),
            chat_ok_chunks("second", 50, 0, 5),
        );

        let llama = Arc::new(ChatCompletionsDialect::new(ChatCompletionsConfig::llama_cpp(
            "http://127.0.0.1:8080",
        )));
        let router = Arc::new(
            ModelRouter::new(transport)
                .with_endpoint(EndpointProfile::new(
                    "local-evict",
                    ProviderId::Local,
                    llama,
                    LocalSlotPolicy::SingleSlotAllowEviction,
                ))
                .with_alias(
                    "local",
                    "local-evict",
                    ModelId::new(ProviderId::Local, "qwen3-8b"),
                ),
        );

        let r1 = Arc::clone(&router);
        let t1 = tokio::spawn(async move {
            r1.generate(
                "local",
                CallerRole::Continuum,
                &minimal_plan("one"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
        });
        started_1.notified().await;

        let second_entered = Arc::new(AtomicUsize::new(0));
        let second_entered_clone = Arc::clone(&second_entered);
        let r2 = Arc::clone(&router);
        let t2 = tokio::spawn(async move {
            let res = r2
                .generate(
                    "local",
                    CallerRole::SideCallOrSubagent,
                    &minimal_plan("two"),
                    &GenerateOptions::default(),
                    &mut |_| {},
                )
                .await;
            second_entered_clone.fetch_add(1, Ordering::SeqCst);
            res
        });

        tokio::task::yield_now().await;
        assert_eq!(second_entered.load(Ordering::SeqCst), 0);

        release_1.notify_one();
        assert!(t1.await.unwrap().is_ok());

        started_2.notified().await;
        release_2.notify_one();
        assert!(t2.await.unwrap().is_ok());
        assert_eq!(second_entered.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn multi_slot_pins_continuum_to_slot_0_and_isolates_side_slots() {
        // 1. Direct LocalSlotPool concurrency & slot-recycling check for n_parallel = 3.
        let pool = Arc::new(LocalSlotPool::new(
            "llama-multi",
            LocalSlotPolicy::MultiSlot { n_parallel: 3 },
        ));

        let g_cont = pool.acquire(CallerRole::Continuum).await.unwrap();
        assert_eq!(g_cont.slot_id(), Some(0));

        // While Continuum holds slot 0, two SideCallOrSubagent callers get slots 1 and 2.
        let g_side1 = pool.acquire(CallerRole::SideCallOrSubagent).await.unwrap();
        let g_side2 = pool.acquire(CallerRole::SideCallOrSubagent).await.unwrap();
        let assigned: HashSet<i32> = [g_side1.slot_id().unwrap(), g_side2.slot_id().unwrap()]
            .into_iter()
            .collect();
        assert_eq!(assigned, HashSet::from([1, 2]));

        // A 3rd side-call waits until one side slot drops (never touching slot 0!).
        let pool_bg = Arc::clone(&pool);
        let side3_fut = tokio::spawn(async move {
            let g = pool_bg.acquire(CallerRole::SideCallOrSubagent).await.unwrap();
            g.slot_id()
        });
        tokio::task::yield_now().await;
        assert!(!side3_fut.is_finished());

        let expected_recycled = g_side1.slot_id().unwrap();
        drop(g_side1);
        let got_slot = side3_fut.await.unwrap();
        assert_eq!(got_slot, Some(expected_recycled));

        drop(g_side2);
        drop(g_cont);

        // 2. End-to-end ModelRouter dispatch verifying `id_slot` on outbound HTTP JSON!
        let mock = Arc::new(MockTransport::new());
        mock.push_sse_chunks(chat_ok_chunks("c0", 100, 80, 10));
        mock.push_sse_chunks(chat_ok_chunks("s1", 40, 0, 5));

        let llama = Arc::new(ChatCompletionsDialect::new(ChatCompletionsConfig::llama_cpp(
            "http://127.0.0.1:8080",
        )));
        let router = ModelRouter::new(mock.clone())
            .with_endpoint(EndpointProfile::new(
                "llama-multi",
                ProviderId::Local,
                llama,
                LocalSlotPolicy::MultiSlot { n_parallel: 3 },
            ))
            .with_alias(
                "local",
                "llama-multi",
                ModelId::new(ProviderId::Local, "qwen3-32b"),
            );

        router
            .generate(
                "local",
                CallerRole::Continuum,
                &minimal_plan("primary"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
        router
            .generate(
                "local",
                CallerRole::SideCallOrSubagent,
                &minimal_plan("side"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap();

        let recorded = mock.take_recorded();
        let body_cont: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
        let body_side: serde_json::Value = serde_json::from_slice(&recorded[1].body).unwrap();
        assert_eq!(body_cont["cache_prompt"], true);
        assert_eq!(body_cont["id_slot"], 0);
        assert_eq!(body_side["cache_prompt"], true);
        let side_slot = body_side["id_slot"].as_i64().unwrap();
        assert!(side_slot == 1 || side_slot == 2);
    }

    #[tokio::test]
    async fn model_router_records_exact_token_and_usd_usage_in_cost_ledger() {
        let mock = Arc::new(MockTransport::new());

        // Call 1: Synthetic Kimi K3.1-Pro (500k uncached, 500k cached, 100k output).
        mock.push_sse_chunks([
            "data: {\"choices\":[{\"delta\":{\"content\":\"syn ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000000,\"prompt_tokens_details\":{\"cached_tokens\":500000},\"completion_tokens\":100000}}\n\ndata: [DONE]\n\n",
        ]);
        // Call 2: OpenAI gpt-5 (200k uncached, 800k cached, 50k output).
        mock.push_sse_chunks([
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"openai ok\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1000000,\"input_tokens_details\":{\"cached_tokens\":800000},\"output_tokens\":50000,\"output_tokens_details\":{\"reasoning_tokens\":10000}}}}\n\n",
        ]);

        let synthetic_dialect = Arc::new(ChatCompletionsDialect::new(
            ChatCompletionsConfig::synthetic("syn-test"),
        ));
        let openai_dialect = Arc::new(OpenAiResponsesDialect::new(OpenAiResponsesConfig::new(
            "sk-test",
        )));

        let kimi_model = ModelId::new(ProviderId::Synthetic, "kimi-k3.1-pro");
        let gpt5_model = ModelId::new(ProviderId::OpenAi, "gpt-5");

        let router = ModelRouter::new(mock)
            .with_endpoint(EndpointProfile::new(
                "syn-openai",
                ProviderId::Synthetic,
                synthetic_dialect,
                LocalSlotPolicy::UnboundedPool,
            ))
            .with_endpoint(EndpointProfile::new(
                "openai",
                ProviderId::OpenAi,
                openai_dialect,
                LocalSlotPolicy::UnboundedPool,
            ))
            .with_alias("syn:large:text", "syn-openai", kimi_model.clone())
            .with_alias("gpt5", "openai", gpt5_model.clone());

        router
            .generate(
                "syn:large:text",
                CallerRole::Continuum,
                &minimal_plan("hello kimi"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
        router
            .generate(
                "gpt5",
                CallerRole::Continuum,
                &minimal_plan("hello gpt5"),
                &GenerateOptions::default(),
                &mut |_| {},
            )
            .await
            .unwrap();

        let ledger = router.ledger().lock().unwrap();
        assert_eq!(ledger.call_count(), 2);

        let kimi_entry = ledger.model_entry(&kimi_model).unwrap();
        assert_eq!(kimi_entry.usage.input_tokens, 500_000);
        assert_eq!(kimi_entry.usage.cached_input_tokens, 500_000);
        assert_eq!(kimi_entry.usage.output_tokens, 100_000);
        // Kimi K3.1-Pro: $0.60/M in, $0.15/M cached (0.25x), $2.50/M out => 0.30 + 0.075 + 0.25 = 0.625
        assert!((kimi_entry.cost_usd - 0.625).abs() < 1e-12);

        let gpt5_entry = ledger.model_entry(&gpt5_model).unwrap();
        assert_eq!(gpt5_entry.usage.input_tokens, 200_000);
        assert_eq!(gpt5_entry.usage.cached_input_tokens, 800_000);
        assert_eq!(gpt5_entry.usage.output_tokens, 50_000);
        assert_eq!(gpt5_entry.usage.reasoning_tokens, 10_000);
        let expected_gpt5 = gpt5_entry
            .usage
            .cost_usd(&ModelPricing::for_model(&gpt5_model));
        assert!((gpt5_entry.cost_usd - expected_gpt5).abs() < 1e-12);
        assert!((ledger.total_cost_usd() - (0.625 + expected_gpt5)).abs() < 1e-12);
    }
}
