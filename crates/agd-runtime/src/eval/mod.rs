//! `agd eval`: the controlled experiment behind "X% cheaper with no drop in quality"
//! (docs/specs/AGATHO-METRICS.md sections 5 and 6, eval/README.md).
//!
//! Two arms with the same model, tools and tasks and real provider calls:
//!
//! * **A**: agathodaemon as it runs ([`runner::run_arm_a`]): a real daemon, a throwaway store
//!   and workspace, the permission engine in a folder-scoped unattended setting ([`iso`]);
//! * **B**: a plain append-only loop ([`armb`]) over the same router, tool implementations and
//!   permission engine.
//!
//! plus the arms of section 6.1 (context budgets, memory carried or reset, damaged memory). Every
//! run is checked by a command the harness runs itself; the statistics ([`stats`]) decide the
//! claim by a fixed rule. Nothing is spent without a stated estimate and a confirmation or
//! `--yes`, and `--max-usd` stops the invocation cleanly.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agd_core::schema::{ModelId, ProviderId};
use agd_providers::HttpTransport;

use crate::config::{AgdConfig, parse_model_spec};

pub mod armb;
pub mod damage;
pub mod iso;
pub mod plan;
pub mod prefix;
pub mod report;
pub mod runner;
pub mod scripted;
pub mod selftest;
#[cfg(test)]
mod tests;
pub mod stats;
pub mod swebench;
pub mod task;

use plan::{ArmSet, PlanInput, PlannedRun, Unit};
use report::{ResultFile, StatSettings, TaskInfo};
use runner::{Env, MemoryMode, Outcome, RunRecord, Spend};
use task::{Task, load_suite};

/// Default spending cap in US dollars.
pub const DEFAULT_MAX_USD: f64 = 1.00;
pub const DEFAULT_MARGIN_PTS: f64 = 3.0;
pub const DEFAULT_BUDGETS: &str = "100";

/// A few consecutive runs that fail before any call was made stop the invocation (a wrong key or
/// an unreachable provider would otherwise repeat for every planned run).
const MAX_CONSECUTIVE_DEAD_RUNS: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Task(#[from] task::TaskError),
    #[error("{0}")]
    Io(String),
}

#[derive(Debug, Clone)]
pub struct EvalOptions {
    pub tasks_dir: PathBuf,
    pub only: Vec<String>,
    /// Run only the tasks of this class (`task.toml`'s `class`).
    pub class: Option<String>,
    /// Sampling temperature of both arms (`None`: the provider's default).
    pub temperature: Option<f32>,
    /// Arm A: tool-output shaping switched off (`--a-disable`).
    pub a_disable: crate::tools::ToolAblation,
    /// Arm A: how tool results are shortened (`--a-elision`); `--a-disable elision` means `off`.
    pub a_elision: agd_core::elision::ElisionMode,
    pub arms: ArmSet,
    /// Arm M: append a cost meter line to every tool result.
    pub minimal_meter: bool,
    pub budgets: Vec<u32>,
    pub repeats: u32,
    pub model: Option<String>,
    pub fast_model: Option<String>,
    pub deep_model: Option<String>,
    pub router_model: Option<String>,
    pub no_tiering: bool,
    pub max_usd: f64,
    pub margin_pts: f64,
    pub dry_run: bool,
    pub yes: bool,
    pub json: bool,
    pub seed: u64,
    pub resamples: usize,
    pub damage_share: f64,
    /// Explicit window in tokens (else the catalogue's).
    pub window_tokens: Option<u64>,
    /// Where the saved catalogue (`pricing.json`) is read from, read-only, for the window.
    pub prices_file: Option<PathBuf>,
    pub results_dir: PathBuf,
    /// The store directory whose `eval/latest.json` the daemon reads.
    pub store_dir: PathBuf,
    pub swebench_dir: Option<PathBuf>,
    /// Read the provider key from this environment variable instead of the provider's usual one
    /// (tests, and a way to point at a dedicated key).
    pub key_env: Option<String>,
}

impl EvalOptions {
    pub fn new(tasks_dir: impl Into<PathBuf>, store_dir: impl Into<PathBuf>, results_dir: impl Into<PathBuf>) -> Self {
        Self {
            tasks_dir: tasks_dir.into(),
            only: Vec::new(),
            class: None,
            temperature: None,
            a_disable: Default::default(),
            a_elision: Default::default(),
            arms: ArmSet { a: true, b: true, minimal: false, memory: false, damaged: false },
            minimal_meter: false,
            budgets: vec![100],
            repeats: 1,
            model: None,
            fast_model: None,
            deep_model: None,
            router_model: None,
            no_tiering: false,
            max_usd: DEFAULT_MAX_USD,
            margin_pts: DEFAULT_MARGIN_PTS,
            dry_run: false,
            yes: false,
            json: false,
            seed: stats::DEFAULT_SEED,
            resamples: stats::DEFAULT_RESAMPLES,
            damage_share: damage::DEFAULT_DAMAGE_SHARE,
            window_tokens: None,
            prices_file: None,
            results_dir: results_dir.into(),
            store_dir: store_dir.into(),
            swebench_dir: None,
            key_env: None,
        }
    }
}

/// Where the output and the confirmation go.
pub struct EvalIo<'a> {
    pub out: &'a mut dyn Write,
    /// Asked with the question; `true` to go on.
    pub confirm: &'a mut dyn FnMut(&str) -> bool,
}

#[derive(Debug)]
pub struct EvalOutcome {
    pub dry_run: bool,
    pub result: Option<ResultFile>,
    pub result_path: Option<PathBuf>,
    pub latest_path: Option<PathBuf>,
    /// The user declined the confirmation.
    pub declined: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The context window of `model` in tokens and where the number comes from.
pub fn window_for(model: &ModelId, explicit: Option<u64>, prices_file: Option<&Path>) -> (u64, String) {
    if let Some(w) = explicit {
        return (w, "--window".into());
    }
    let provider = match model.provider {
        ProviderId::Anthropic => "anthropic",
        ProviderId::OpenAi => "openai",
        ProviderId::Gemini => "gemini",
        ProviderId::Synthetic => "synthetic",
        _ => "local",
    };
    if let Some(p) = prices_file {
        let file = crate::prices::load_prices(p);
        if let Some(len) = file.model(provider, &model.model).and_then(|m| m.context_length) {
            return (len, format!("saved catalogue {}", p.display()));
        }
    }
    let name = model.model.to_ascii_lowercase();
    let builtin = match (model.provider, name.as_str()) {
        (ProviderId::Synthetic, "syn:small:text") => Some(196_608),
        (ProviderId::Anthropic, n) if n.contains("sonnet") || n.contains("opus") || n.contains("haiku") => Some(200_000),
        _ => None,
    };
    match builtin {
        Some(w) => (w, "built-in table (catalogue listing of 2026-12-01)".into()),
        None => (128_000, "default 128000 (no catalogue entry for this model)".into()),
    }
}

fn provider_names(p: ProviderId) -> Option<(&'static str, &'static str)> {
    // (endpoint id, default key environment variable)
    match p {
        ProviderId::Anthropic => Some(("anthropic", "ANTHROPIC_API_KEY")),
        ProviderId::OpenAi => Some(("openai", "OPENAI_API_KEY")),
        ProviderId::Gemini => Some(("gemini", "GEMINI_API_KEY")),
        ProviderId::Synthetic => Some(("synthetic", "SYNTHETIC_API_KEY")),
        _ => None,
    }
}

/// Build the shared environment of the runs. Fails before anything is spent when the provider
/// has no key in the environment. The key is never printed.
pub fn make_env(opts: &EvalOptions, transport: Option<Arc<dyn HttpTransport>>) -> Result<Env, EvalError> {
    // The model: --model, else what the daemon would use (`AGD_MODEL` or the built-in default).
    // `config.toml` is deliberately not read.
    let mut cfg = AgdConfig::default();
    cfg.apply_env_overrides();
    let model = opts.model.clone().unwrap_or_else(|| cfg.default_model.clone());
    let model_id = parse_model_spec(&model).ok_or_else(|| EvalError::Usage(format!("unknown model `{model}` (use provider:model, for example anthropic:claude-sonnet-4-5)")))?;
    cfg.default_model = model.clone();
    let mut referenced_models = vec![model_id.clone()];
    for (flag, spec_opt) in [
        ("--fast-model", &opts.fast_model),
        ("--deep-model", &opts.deep_model),
        ("--router-model", &opts.router_model),
    ] {
        if let Some(spec) = spec_opt {
            let id = parse_model_spec(spec).ok_or_else(|| {
                EvalError::Usage(format!(
                    "unknown model `{spec}` for {flag} (use provider:model, for example anthropic:claude-sonnet-4-5 or local:default)"
                ))
            })?;
            referenced_models.push(id);
        }
    }
    cfg.decider.enabled = !opts.no_tiering;
    cfg.decider.fast_model = opts.fast_model.clone();
    cfg.decider.deep_model = opts.deep_model.clone();
    cfg.decider.router_model = opts.router_model.clone();
    if let Some(var) = &opts.key_env {
        cfg.providers.anthropic.api_key_env = var.clone();
        cfg.providers.openai.api_key_env = var.clone();
        cfg.providers.gemini.api_key_env = var.clone();
        cfg.providers.synthetic.api_key_env = var.clone();
    }
    for referenced in &referenced_models {
        if let Some((endpoint, env_var)) = provider_names(referenced.provider) {
            let env_var = opts.key_env.as_deref().unwrap_or(env_var);
            // A dry run calls nothing, so it needs no key; a scripted transport gets a placeholder.
            let key = match &transport {
                Some(_) => "sk-eval-scripted-0000000000".to_string(),
                None if opts.dry_run => "sk-eval-dry-run-0000000000".to_string(),
                None => cfg
                    .config_or_env_key(endpoint)
                    .map(|(k, _)| k)
                    .ok_or_else(|| EvalError::Usage(format!("no API key for provider `{endpoint}`: set {env_var} in the environment. agd eval uses only the environment, never your agd vault, config or secrets file, and it has not spent anything.")))?,
            };
            match referenced.provider {
                ProviderId::Anthropic => cfg.providers.anthropic.api_key = Some(key),
                ProviderId::OpenAi => cfg.providers.openai.api_key = Some(key),
                ProviderId::Gemini => cfg.providers.gemini.api_key = Some(key),
                ProviderId::Synthetic => cfg.providers.synthetic.api_key = Some(key),
                _ => {}
            }
        }
        // Ensure pricing lookup succeeds for every referenced model (local models resolve to $0).
        let _ = runner::price_of(referenced);
    }
    let (window_tokens, window_source) = window_for(&model_id, opts.window_tokens, opts.prices_file.as_deref());
    let (pricing, price_source, _) = runner::price_of(&model_id);
    Ok(Env {
        model,
        model_id,
        agd_config: cfg,
        transport,
        window_tokens: window_tokens as usize,
        window_source,
        pricing,
        price_source,
        seed: opts.seed,
        damage_share: opts.damage_share,
        temperature: opts.temperature,
        a_disable: opts.a_disable,
        a_elision: opts.a_elision,
        minimal_meter: opts.minimal_meter,
    })
}

fn load_tasks(opts: &EvalOptions, out: &mut dyn Write) -> Result<Vec<Task>, EvalError> {
    let mut tasks = load_suite(&opts.tasks_dir, &opts.only)?;
    if let Some(dir) = swebench::locate(opts.swebench_dir.as_deref()) {
        let d = swebench::discover(&dir);
        if d.missing.is_empty() {
            tasks.extend(d.tasks.into_iter().filter(|t| opts.only.is_empty() || opts.only.contains(&t.name)));
        } else {
            let _ = writeln!(out, "SWE-bench tasks not offered; missing: {}", d.missing.join("; "));
        }
    }
    if let Some(class) = &opts.class {
        tasks.retain(|t| &t.class == class);
        if tasks.is_empty() {
            return Err(EvalError::Usage(format!("no tasks of class `{class}`")));
        }
    }
    if tasks.is_empty() {
        return Err(EvalError::Usage("no tasks to run".into()));
    }
    Ok(tasks)
}

fn usd(v: f64) -> String {
    if v != 0.0 && v.abs() < 0.01 { format!("${v:.4}") } else { format!("${v:.2}") }
}

/// The plan and estimate as text (also what `--dry-run` prints).
pub fn render_plan(opts: &EvalOptions, env: &Env, tasks: &[Task], plan: &[PlannedRun]) -> String {
    let total = plan::total(plan);
    let mut o = String::new();
    o.push_str("agd eval plan\n");
    o.push_str(&format!(
        "  model {} · window {} tokens ({})\n  prices {} · ${}/${}/${}/${} per Mtok (input, cached read, cache write, output)\n",
        env.model, env.window_tokens, env.window_source, env.price_source, env.pricing.input_per_mtok_usd, env.pricing.cached_input_per_mtok_usd, env.pricing.cache_write_per_mtok_usd, env.pricing.output_per_mtok_usd
    ));
    if let Some(t) = opts.temperature {
        o.push_str(&format!("  temperature {t} (both arms)\n"));
    }
    if opts.arms.a {
        o.push_str(&format!("  arm A elision {}\n", env.a_elision_mode().as_str()));
    }
    if opts.arms.a && opts.a_disable != Default::default() {
        o.push_str(&format!("  arm A tool shaping disabled: {}\n", opts.a_disable.names().join(", ")));
    }
    if opts.no_tiering || opts.fast_model.is_some() || opts.deep_model.is_some() || opts.router_model.is_some() {
        o.push_str(&format!(
            "  arm A tiering {} · fast {} · deep {} · router {}\n",
            if opts.no_tiering { "off" } else { "on" },
            opts.fast_model.as_deref().unwrap_or("-"),
            opts.deep_model.as_deref().unwrap_or("-"),
            opts.router_model.as_deref().unwrap_or("-"),
        ));
    }
    let seqs = task::sequences(tasks);
    let singles = tasks.len() - seqs.values().map(Vec::len).sum::<usize>();
    o.push_str(&format!(
        "  tasks {} ({} single, {} in {} sequence{}) · repeats {} · arms {} · budgets {}%\n",
        tasks.len(),
        singles,
        seqs.values().map(Vec::len).sum::<usize>(),
        seqs.len(),
        if seqs.len() == 1 { "" } else { "s" },
        opts.repeats,
        opts.arms.names().join(","),
        opts.budgets.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
    ));
    let mut by: BTreeMap<String, (usize, plan::Estimate)> = BTreeMap::new();
    for p in plan {
        let e = by.entry(p.unit.label()).or_default();
        e.0 += 1;
        e.1.add(&p.est);
    }
    o.push_str(&format!("\n  {:<16} {:>5} {:>8} {:>13} {:>13} {:>9}\n", "arm", "runs", "calls", "input+cached", "output", "cost"));
    for (label, (n, e)) in &by {
        o.push_str(&format!(
            "  {:<16} {:>5} {:>8} {:>13} {:>13} {:>9}\n",
            label,
            n,
            e.calls,
            e.input_tokens + e.cached_read_tokens + e.cache_write_tokens,
            e.output_tokens,
            usd(e.cost_usd)
        ));
    }
    o.push_str(&format!(
        "  {:<16} {:>5} {:>8} {:>13} {:>13} {:>9}\n",
        "total",
        plan.len(),
        total.calls,
        total.input_tokens + total.cached_read_tokens + total.cache_write_tokens,
        total.output_tokens,
        usd(total.cost_usd)
    ));
    o.push_str(&format!("\n  spending cap {} (--max-usd): ", usd(opts.max_usd)));
    if total.cost_usd > opts.max_usd {
        o.push_str(&format!("the estimate is ABOVE it; the run would stop early with {} of {} runs finished at best.\n", "fewer", plan.len()));
    } else {
        o.push_str("the estimate is within it.\n");
    }
    o.push_str("\n  assumptions of the estimate:\n");
    for a in [
        format!("a typical task takes its `estimate.calls` hint (default 8) LLM calls, at most its step limit; each call adds its `tool_tokens_per_call` hint (default 700) tokens of tool output and 150 tokens of its own call to the context"),
        format!("the first call sends {} tokens (tool list, system text, prompt) and writes the provider cache; later calls read the previous prompt from the cache and write what is new; {} output tokens per call", plan::BASE_PROMPT_TOKENS, plan::OUTPUT_TOKENS_PER_CALL),
        "arm A is priced like arm B (no saving assumed), with its context capped at its budget; arm B's context is capped at 80% of the window (it compacts there)".to_string(),
        format!("arm M is priced like arm B with a first call of {} tokens (one tool, a six-line system text) and its context capped at the full window (it never compacts)", plan::MINIMAL_BASE_PROMPT_TOKENS),
        "sequence arms add the earlier steps' tokens as carried memory (not for reset); the damaged arm runs the whole sequence again".to_string(),
        "real runs vary widely around this; --max-usd is the hard limit (checked before every run and after every call)".to_string(),
    ] {
        o.push_str(&format!("    - {a}\n"));
    }
    o
}

fn plan_json(opts: &EvalOptions, env: &Env, plan: &[PlannedRun]) -> serde_json::Value {
    let total = plan::total(plan);
    serde_json::json!({
        "model": env.model,
        "window_tokens": env.window_tokens,
        "price_source": env.price_source,
        "arms": opts.arms.names(),
        "budgets_pct": opts.budgets,
        "repeats": opts.repeats,
        "max_usd": opts.max_usd,
        "runs": plan.len(),
        "estimate": total,
        "plan": plan,
    })
}

/// Run the whole invocation: plan, estimate, confirmation, runs, statistics, files, report.
pub async fn run(opts: &EvalOptions, transport: Option<Arc<dyn HttpTransport>>, io: &mut EvalIo<'_>) -> Result<EvalOutcome, EvalError> {
    if opts.repeats == 0 {
        return Err(EvalError::Usage("--repeats must be at least 1".into()));
    }
    if !(opts.max_usd.is_finite() && opts.max_usd > 0.0) {
        return Err(EvalError::Usage("--max-usd must be a positive number".into()));
    }
    if let Some(t) = opts.temperature
        && !(t.is_finite() && t >= 0.0)
    {
        return Err(EvalError::Usage("--temperature must be a non-negative number".into()));
    }
    // Fails first when there is no key: nothing is read, built or spent before this.
    let env = make_env(opts, transport.clone())?;
    let tasks = load_tasks(opts, io.out)?;
    let plan = plan::build_plan(&PlanInput {
        tasks: &tasks,
        arms: opts.arms,
        budgets: &opts.budgets,
        repeats: opts.repeats,
        window_tokens: env.window_tokens as u64,
        pricing: env.pricing,
    });
    if plan.is_empty() {
        return Err(EvalError::Usage("the plan is empty (memory arms need a sequence of at least two tasks)".into()));
    }
    if opts.json && opts.dry_run {
        let _ = writeln!(io.out, "{}", serde_json::to_string_pretty(&plan_json(opts, &env, &plan)).unwrap_or_default());
    } else {
        let _ = write!(io.out, "{}", render_plan(opts, &env, &tasks, &plan));
    }
    if opts.dry_run {
        let _ = writeln!(io.out, "\n(dry run: nothing was called and nothing was spent)");
        return Ok(EvalOutcome { dry_run: true, result: None, result_path: None, latest_path: None, declined: false });
    }
    if !opts.yes && !(io.confirm)(&format!("Spend up to {} on about {} real model calls? [y/N] ", usd(opts.max_usd), plan::total(&plan).calls)) {
        let _ = writeln!(io.out, "not confirmed; nothing was called.");
        return Ok(EvalOutcome { dry_run: false, result: None, result_path: None, latest_path: None, declined: true });
    }
    if env.transport.is_none() && !iso::sandbox_available(&std::env::temp_dir()) {
        return Err(EvalError::Usage("no working sandbox (bubblewrap) on this machine: unattended runs would be refused every command. Install bubblewrap or run on a machine that has it.".into()));
    }

    let started = now_ms();
    let spend = Spend::new(opts.max_usd);
    let mut runs: Vec<RunRecord> = Vec::new();
    let mut dead = 0usize;
    let mut stopped_reason = None;
    let headline = opts.budgets.iter().copied().max().unwrap_or(100);
    let seqs = task::sequences(&tasks);
    'plan: for p in &plan {
        let new: Vec<RunRecord> = match &p.unit {
            Unit::B { task } => {
                let t = tasks.iter().find(|t| &t.name == task).expect("planned task exists");
                vec![runner::run_arm_b(&env, t, p.repeat, &spend).await]
            }
            Unit::M { task } => {
                let t = tasks.iter().find(|t| &t.name == task).expect("planned task exists");
                vec![runner::run_arm_m(&env, t, p.repeat, &spend).await]
            }
            Unit::A { task, budget_pct } => {
                let t = tasks.iter().find(|t| &t.name == task).expect("planned task exists");
                runner::run_arm_a(&env, &[t], p.repeat, &p.unit.label(), *budget_pct, MemoryMode::Fresh, &spend).await
            }
            Unit::Sequence { group, mode } => {
                let steps = &seqs[group];
                let mode = match mode.as_str() {
                    "carried" => MemoryMode::Carried,
                    "reset" => MemoryMode::Reset,
                    _ => MemoryMode::Damaged,
                };
                runner::run_arm_a(&env, steps, p.repeat, &p.unit.label(), headline, mode, &spend).await
            }
        };
        for r in &new {
            if r.outcome == Outcome::Error && r.calls == 0 {
                dead += 1;
            } else if r.outcome != Outcome::Skipped {
                dead = 0;
            }
        }
        let _ = writeln!(
            io.out,
            "  {} {} #{}: {}{}",
            new.first().map_or("", |r| r.label.as_str()),
            match &p.unit {
                Unit::B { task } | Unit::M { task } | Unit::A { task, .. } => task.clone(),
                Unit::Sequence { group, .. } => group.clone(),
            },
            p.repeat + 1,
            new.iter().map(|r| format!("{:?}", r.outcome).to_lowercase()).collect::<Vec<_>>().join(","),
            new.iter().find(|r| r.outcome == Outcome::Error && !r.detail.is_empty()).map_or(String::new(), |r| format!(" ({})", r.detail))
        );
        runs.extend(new);
        if dead >= MAX_CONSECUTIVE_DEAD_RUNS {
            stopped_reason = Some(format!("{MAX_CONSECUTIVE_DEAD_RUNS} runs in a row failed before any model call; the last said: {}", runs.last().map_or("", |r| r.detail.as_str())));
            break 'plan;
        }
        if spend.reached() {
            stopped_reason = Some(format!("the spending cap of {} was reached", usd(opts.max_usd)));
            break 'plan;
        }
    }
    let finished_ms = now_ms();
    let planned_steps: u64 = plan
        .iter()
        .map(|p| match &p.unit {
            Unit::Sequence { group, .. } => seqs[group].len() as u64,
            _ => 1,
        })
        .sum();
    let finished = runs.iter().filter(|r| r.outcome.counts_as_run()).count() as u64;
    let st = StatSettings { seed: opts.seed, resamples: opts.resamples, alpha: stats::DEFAULT_ALPHA, margin_pts: opts.margin_pts };
    let summary = report::summarize_runs(&runs, &st, env.window_tokens as u64);
    let file = ResultFile {
        schema: report::RESULT_SCHEMA,
        date: agd_core::pricing::iso_date(started),
        started_ms: started,
        finished_ms,
        model: env.model.clone(),
        price_source: env.price_source.clone(),
        price_per_mtok_usd: report::PriceNote {
            input: env.pricing.input_per_mtok_usd,
            cached_input: env.pricing.cached_input_per_mtok_usd,
            cache_write: env.pricing.cache_write_per_mtok_usd,
            output: env.pricing.output_per_mtok_usd,
        },
        window_tokens: env.window_tokens as u64,
        window_source: env.window_source.clone(),
        arms: report::arm_names(&opts.arms),
        budgets_pct: opts.budgets.clone(),
        repeats: opts.repeats,
        max_usd: opts.max_usd,
        spent_usd: spend.spent(),
        complete: stopped_reason.is_none() && finished == planned_steps,
        runs_planned: planned_steps,
        runs_finished: finished,
        runs_not_finished: planned_steps.saturating_sub(finished),
        stopped_reason,
        stats: st,
        temperature: opts.temperature,
        a_disabled: if opts.arms.a { opts.a_disable.names() } else { Vec::new() },
        a_elision: opts.arms.a.then(|| env.a_elision_mode()),
        tasks: tasks
            .iter()
            .map(|t| TaskInfo {
                name: t.name.clone(),
                source: format!("{:?}", t.source).to_lowercase(),
                sequence: t.sequence.as_ref().map(|s| s.group.clone()),
                step: t.sequence.as_ref().map(|s| s.step),
                class: t.class.clone(),
            })
            .collect(),
        definitions: report::definitions(opts.margin_pts),
        summary,
        runs,
    };
    let (rp, lp) = report::write_files(&file, &opts.results_dir, &opts.store_dir).map_err(|e| EvalError::Io(e.to_string()))?;
    if opts.json {
        let _ = writeln!(io.out, "{}", serde_json::to_string_pretty(&file).unwrap_or_default());
    } else {
        let _ = write!(io.out, "\n{}", report::render_text(&file, Some((&rp, lp.as_deref()))));
        if let Some(r) = &file.stopped_reason {
            let _ = writeln!(io.out, "stopped: {r}");
        }
    }
    Ok(EvalOutcome { dry_run: false, result: Some(file), result_path: Some(rp), latest_path: lp, declined: false })
}
