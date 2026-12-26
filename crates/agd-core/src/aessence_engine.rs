//! In-process Aessence integration engine for `agd-core` (zero-IO, `#![forbid(unsafe_code)]`).
//!
//! Keeps host authority, sandboxing, redaction, crypto, and OS I/O strictly in Rust while
//! delegating symbolic judgments, routing rules, declarative policy clash checks, scoped
//! analyticity (`AnalyticScope` / `Session::slice` / `ScopeBasis`), and minimax clarification
//! (`clarify::plan`) directly to Aessence.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use aessence::goals::Fulfillment;
use aessence::promises::lambda::clarify;
use aessence::promises::lambda::ssa::EpistemicDist;
use aessence::promises::lambda::{
    Access, AnalyticScope, Command, HostInputRef, InputType, Program, RegisterVmProgram, ScopeGap,
    ScopedRun, Session, TolerantProgram, VmScratch, VmVal,
};
use aessence::promises::Runtime;
use aessence::surface::{self, Env};
use aessence::{digest, Bounds, Channel, Link, Words};
use serde::{Deserialize, Serialize};

use crate::backend::ContinuumBackend;
use crate::schema::ShardId;

/// Default evaluation bounds for in-process scoped-analyticity checks.
pub const WORKSPACE_BOUNDS: Bounds = Bounds { cost: 64, depth: 4 };
/// Default logical query budget for `establish` / `run` / `slice`.
pub const WORKSPACE_BUDGET: usize = 64;
/// Bounded hot file-scope capacity (keeps `drifted` and `forbidden` entries pinned).
pub const MAX_ACTIVE_SCOPES: usize = 256;

/// Built-in `.aesp` scoped guard program enforcing observation, cleanliness,
/// rule compliance, and test continuity via real `within` capabilities.
pub const DEFAULT_GUARDS_AESP: &str = "\
ofType = prop => x => x ... prop\n\
isObserved = ofType(observed)\n\
isClean = ofType(clean)\n\
isAllowed = x => x is-not forbidden\n\
isTested = ofType(tested)\n\
inObs = within($observed)\n\
inRules = within($rules)\n\
inTests = within($tests)\n\
establishObs = x => isObserved(x) ? isClean(x) : isObserved(x)\n\
establishRules = x => isAllowed(x)\n\
establishTests = x => isTested(x)\n\
establishEmpty = x => isObserved(x)\n\
cleanAndAllowed = x => inObs(isClean)(x) ? inRules(isAllowed)(x) : inObs(isClean)(x)\n\
canEdit = x => inObs(isObserved)(x) ? cleanAndAllowed(x) : inObs(isObserved)(x)\n\
canCommit = x => canEdit(x) ? inTests(isTested)(x) : canEdit(x)\n";

/// Built-in `.aesp` turn-routing & epistemological-gate program compiled to `RegisterVmProgram`.
pub const DEFAULT_ROUTE_AESP: &str = "\
broadScope = lessInt(Int(3))(file_refs) ? Bool(true) : has_explore\n\
shortDirect = lessInt(prompt_len)(Int(120)) ? lessInt(file_refs)(Int(2)) : Bool(false)\n\
manyFiles = lessInt(Int(2))(file_refs)\n\
route_strategy = has_swarm ? \"swarm\" : broadScope ? \"explore\" : has_deep ? (equalInt(file_refs)(Int(0)) ? \"explore\" : \"batch\") : has_refactor ? \"batch\" : has_bugfix ? \"batch\" : shortDirect ? \"inline\" : readonly_lookup ? \"inline\" : \"probe\"\n\
route_tier = has_swarm ? \"standard\" : broadScope ? (has_deep ? \"deep\" : \"standard\") : has_deep ? \"deep\" : has_refactor ? (large_or_cross_crate ? \"standard\" : \"fast\") : has_bugfix ? (manyFiles ? \"standard\" : \"fast\") : shortDirect ? \"fast\" : readonly_lookup ? \"fast\" : \"standard\"\n\
route_conf_bps = has_swarm ? Int(8500) : broadScope ? Int(8500) : has_deep ? Int(8500) : has_refactor ? Int(8500) : has_bugfix ? Int(8500) : shortDirect ? Int(9000) : readonly_lookup ? Int(8500) : Int(5000)\n\
anyClear = has_swarm ? Bool(true) : broadScope ? Bool(true) : has_deep ? Bool(true) : has_refactor ? Bool(true) : has_bugfix ? Bool(true) : shortDirect ? Bool(true) : readonly_lookup ? Bool(true) : Bool(false)\n\
route_needs_probe = anyClear ? Bool(false) : Bool(true)\n\
gate_strip_taint = is_untrusted\n\
oneOrTwoFiles = lessInt(Int(0))(file_refs) ? lessInt(file_refs)(Int(3)) : Bool(false)\n\
gate_crossover_batch = oneOrTwoFiles ? (explicit_delegation ? Bool(false) : Bool(true)) : Bool(false)\n\
gate_low_conf_fallback = lessInt(confidence_bps)(Int(5500))\n\
clashA = has_swarm ? is_untrusted : Bool(false)\n\
clashB = readonly_lookup ? has_refactor : Bool(false)\n\
route_clash = clashA ? Bool(true) : clashB\n";

const ROUTE_INPUTS: [(&str, InputType); 12] = [
    ("prompt_len", InputType::Int),
    ("file_refs", InputType::Int),
    ("is_untrusted", InputType::Bool),
    ("explicit_delegation", InputType::Bool),
    ("has_swarm", InputType::Bool),
    ("has_explore", InputType::Bool),
    ("has_deep", InputType::Bool),
    ("has_refactor", InputType::Bool),
    ("has_bugfix", InputType::Bool),
    ("large_or_cross_crate", InputType::Bool),
    ("readonly_lookup", InputType::Bool),
    ("confidence_bps", InputType::Int),
];

const POLICY_INPUTS: [(&str, InputType); 5] = [
    ("principal", InputType::Text),
    ("tool", InputType::Text),
    ("target", InputType::Text),
    ("category", InputType::Text),
    ("taint", InputType::Text),
];

// ============================================================================
// A. In-Process AnalyticGuard (`AnalyticScope` / `Session::slice` / `ScopeBasis`)
// ============================================================================

fn format_question(words: &Words, via: Option<&str>) -> String {
    let obj = words.criterion.obj.as_deref().unwrap_or("?");
    let base = format!("{} {} {}", words.form, words.criterion.cop.name(), obj);
    match via {
        Some(v) => format!("{base} via {v}"),
        None => base,
    }
}

/// Convert an arbitrary workspace file path into a deterministic valid Aessence surface term.
pub fn path_to_term(raw_path: &str) -> String {
    let normalized = raw_path
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'))
        .replace('\\', "/");
    let trimmed = normalized.strip_prefix("./").unwrap_or(&normalized);
    let mut out = String::with_capacity(trimmed.len() + 6);
    out.push_str("file_");
    let mut prev_us = true;
    for ch in trimmed.chars() {
        let low = ch.to_ascii_lowercase();
        if low.is_ascii_alphanumeric() {
            out.push(low);
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.len() <= 5 {
        out.push_str("root");
    }
    if out.len() > 48 {
        let h = digest::blake3_hash(&[b"AESS_PATH_TERM_V1", trimmed.as_bytes()]);
        out.truncate(39);
        while out.ends_with('_') {
            out.pop();
        }
        out.push('_');
        for &b in &h[..4] {
            out.push_str(&format!("{b:02x}"));
        }
    }
    if surface::is_surface_term(&out) {
        out
    } else {
        let h = digest::blake3_hash(&[b"AESS_PATH_TERM_V1", trimmed.as_bytes()]);
        format!(
            "file_{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            h[0], h[1], h[2], h[3], h[4], h[5]
        )
    }
}

/// Serializable report of an Aessence [`ScopeGap`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeGapReport {
    pub reason: String,
    pub question: String,
    pub role: String,
}

impl ScopeGapReport {
    pub fn from_gap(gap: ScopeGap, question: String, is_result: bool) -> Self {
        let reason = match gap {
            ScopeGap::NotIncorporated => "not_incorporated",
            ScopeGap::BoundsChanged => "bounds_changed",
            ScopeGap::PolicyChanged => "policy_changed",
            ScopeGap::GroundsChanged => "grounds_changed",
        };
        Self {
            reason: reason.to_string(),
            question,
            role: if is_result { "result" } else { "guard" }.to_string(),
        }
    }
}

/// Result of checking a file edit `within` incorporated [`AnalyticScope`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WithinVerdict {
    SettledYes,
    SettledNo { question: String, detail: String },
    Outstanding { detail: String },
    Blocked(ScopeGapReport),
}

/// Placement alternative reported by `Session::slice`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopePlacementReport {
    pub question: String,
    pub alternatives: Vec<Vec<String>>,
}

/// Static `ScopeBasis` preflight checking whether `available_scopes` suffice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopePreflightReport {
    pub sufficient: bool,
    pub minimum_entries: usize,
    pub missing_scopes: Vec<String>,
}

/// Report returned by [`AnalyticGuard::slice_for_target`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSliceReport {
    pub settled: bool,
    pub minimum_entries: usize,
    pub static_basis_clauses: usize,
    pub placements: Vec<ScopePlacementReport>,
    pub scope_gap: Option<ScopeGapReport>,
    pub preflight: Option<ScopePreflightReport>,
}

/// Counts from syncing [`AnalyticGuard`] against a [`ContinuumBackend`] (`aeXistence`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendSyncStats {
    pub observed_synced: usize,
    pub drifted_synced: usize,
    pub stale_targets: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct FileState {
    observed: bool,
    clean: bool,
    drifted: bool,
    tested: bool,
    forbidden: bool,
}

impl FileState {
    fn to_links(&self) -> Vec<Link> {
        let mut links = Vec::with_capacity(5);
        if self.observed {
            links.push(Link::is("observed"));
        }
        if self.clean && !self.drifted {
            links.push(Link::is("clean"));
        }
        if self.drifted {
            links.push(Link::is("drifted"));
        }
        if self.tested {
            links.push(Link::is("tested"));
        }
        if self.forbidden {
            links.push(Link::is("forbidden"));
        }
        links
    }
}

fn parse_forbidden_terms(rules_src: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for raw in rules_src.lines() {
        let line = raw.trim();
        let low = line.to_ascii_lowercase();
        if low.contains("forbidden") || low.contains("do-not-edit") {
            if let Some(lhs) = low.split('=').next() {
                let term = lhs.trim().trim_start_matches('#').trim();
                if !term.is_empty() && !term.contains(' ') {
                    set.insert(term.to_string());
                }
            }
            for tok in line.split_whitespace() {
                let clean = tok.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '#'));
                if (clean.contains('/') || clean.contains('.')) && clean.len() >= 3 {
                    set.insert(clean.to_ascii_lowercase());
                }
            }
        }
    }
    set
}

fn build_env(
    file_states: &BTreeMap<String, FileState>,
    term_order: &[String],
    rules_src: &str,
) -> Result<Env, String> {
    let mut src = String::from(
        "observed =\nclean =\nforbidden =\ntested =\ndrifted =\nfile_root = observed clean\n",
    );
    for term in term_order {
        let Some(st) = file_states.get(term) else {
            continue;
        };
        let mut props = Vec::new();
        if st.observed {
            props.push("observed");
        }
        if st.clean && !st.drifted {
            props.push("clean");
        }
        if st.drifted {
            props.push("drifted");
        }
        if st.tested {
            props.push("tested");
        }
        if st.forbidden {
            props.push("forbidden");
        }
        src.push_str(&format!("{term} = {}\n", props.join(" ")));
    }
    if !rules_src.trim().is_empty() {
        let mut trial = src.clone();
        trial.push_str(rules_src);
        trial.push('\n');
        if let Ok(parsed) = surface::parse(&trial, Channel::Model) {
            let mut env = Env::new();
            if surface::run(&WORKSPACE_BOUNDS, &mut env, &parsed).is_ok() {
                return Ok(env);
            }
        }
    }
    let parsed = surface::parse(&src, Channel::Model).map_err(|e| e.to_string())?;
    let mut env = Env::new();
    surface::run(&WORKSPACE_BOUNDS, &mut env, &parsed).map_err(|e| e.to_string())?;
    Ok(env)
}

fn load_guard_program(custom_guards_aesp: Option<&str>) -> (Program, Vec<String>) {
    let mut problems = Vec::new();
    if let Some(extra) = custom_guards_aesp
        && !extra.trim().is_empty()
    {
        let combined = format!("{DEFAULT_GUARDS_AESP}\n{extra}\n");
        let tp = TolerantProgram::parse(&combined);
        for p in tp.problems() {
            problems.push(format!("line {}: {}: {}", p.line, p.name, p.message));
        }
        if tp.is_valid("canEdit")
            && problems.is_empty()
            && let Ok(prog) = Program::parse(&combined)
            && prog.command("canEdit(file_root)").is_ok()
        {
            return (prog, problems);
        }
        // Custom guards broke `canEdit` or had errors — fall back cleanly to built-in guards.
        if problems.is_empty() {
            problems.push("custom guards.aesp missing valid canEdit; using defaults".to_string());
        }
    }
    let base = Program::parse(DEFAULT_GUARDS_AESP).expect("DEFAULT_GUARDS_AESP must parse");
    (base, problems)
}

fn make_empty_scope(runtime: &mut Runtime<'static>, program: &Program) -> AnalyticScope<'static> {
    let compiled = program
        .prepare("establishEmpty(file_root)")
        .expect("prepare establishEmpty")
        .compile()
        .expect("compile establishEmpty");
    let (_, full) = compiled
        .establish(runtime, WORKSPACE_BUDGET, None)
        .expect("establish empty origin");
    full.only(&[]).expect("empty selection")
}

fn classify_scoped_run(run: ScopedRun) -> WithinVerdict {
    match run {
        ScopedRun::Answered(answer) => {
            let f = answer.demand.answer;
            let q = answer
                .demand
                .trace
                .last()
                .map(|s| format_question(&s.words, s.via.as_deref()))
                .unwrap_or_else(|| "guard".into());
            match f {
                Fulfillment::Yes => WithinVerdict::SettledYes,
                Fulfillment::No => WithinVerdict::SettledNo {
                    question: q,
                    detail: format!("settled No: {f:?}"),
                },
                other => WithinVerdict::Outstanding {
                    detail: format!("unsettled outcome for {q}: {other:?}"),
                },
            }
        }
        ScopedRun::Blocked {
            words,
            via,
            result,
            reason,
            ..
        } => {
            let q = format_question(&words, via.as_deref());
            WithinVerdict::Blocked(ScopeGapReport::from_gap(reason, q, result))
        }
    }
}

/// In-process scoped-analyticity guard backed by real Aessence `AnalyticScope`,
/// `Session`, `ScopeBasis`, and `Session::slice` synced directly from `aeXistence`.
pub struct AnalyticGuard {
    program: Program,
    rules_src: String,
    forbidden_terms: BTreeSet<String>,
    file_states: BTreeMap<String, FileState>,
    term_order: Vec<String>,
    last_touch: BTreeMap<String, u64>,
    access_clock: u64,
    max_active_scopes: usize,
    env: Env,
    runtime: Runtime<'static>,
    sessions: BTreeMap<String, Session<'static>>,
    edit_cmd_cache: BTreeMap<String, Command>,
    observed_terms: BTreeSet<String>,
    rule_terms: BTreeSet<String>,
    test_terms: BTreeSet<String>,
    pub enforce_observed: bool,
    pub problems: Vec<String>,
}

impl AnalyticGuard {
    pub fn new(
        rules_src: &str,
        custom_guards_aesp: Option<&str>,
        enforce_observed: bool,
    ) -> Result<Self, String> {
        Self::with_capacity(rules_src, custom_guards_aesp, enforce_observed, MAX_ACTIVE_SCOPES)
    }

    pub fn with_capacity(
        rules_src: &str,
        custom_guards_aesp: Option<&str>,
        enforce_observed: bool,
        max_active_scopes: usize,
    ) -> Result<Self, String> {
        let (program, problems) = load_guard_program(custom_guards_aesp);
        let forbidden_terms = parse_forbidden_terms(rules_src);
        let file_states = BTreeMap::new();
        let term_order = Vec::new();
        let env = build_env(&file_states, &term_order, rules_src)?;
        let runtime = Runtime::shared(Arc::new(env.clone()), WORKSPACE_BOUNDS);
        Ok(Self {
            program,
            rules_src: rules_src.to_string(),
            forbidden_terms,
            file_states,
            term_order,
            last_touch: BTreeMap::new(),
            access_clock: 0,
            max_active_scopes: max_active_scopes.max(4),
            env,
            runtime,
            sessions: BTreeMap::new(),
            edit_cmd_cache: BTreeMap::new(),
            observed_terms: BTreeSet::new(),
            rule_terms: BTreeSet::new(),
            test_terms: BTreeSet::new(),
            enforce_observed,
            problems,
        })
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        (
            self.observed_terms.len(),
            self.rule_terms.len(),
            self.test_terms.len(),
        )
    }

    fn touch(&mut self, term: &str) {
        self.access_clock = self.access_clock.saturating_add(1);
        self.last_touch.insert(term.to_string(), self.access_clock);
    }

    fn evict_cold_if_needed(&mut self) {
        while self.file_states.len() > self.max_active_scopes {
            let victim = self
                .file_states
                .iter()
                .filter(|(_, st)| !st.drifted && !st.forbidden)
                .min_by_key(|(t, _)| self.last_touch.get(*t).copied().unwrap_or(0))
                .map(|(t, _)| t.clone());
            let Some(term) = victim else {
                break;
            };
            self.file_states.remove(&term);
            self.term_order.retain(|x| x != &term);
            self.last_touch.remove(&term);
            self.sessions.remove(&term);
            self.edit_cmd_cache.remove(&term);
            self.observed_terms.remove(&term);
            self.rule_terms.remove(&term);
            self.test_terms.remove(&term);
        }
    }

    fn apply_terms_cow(&mut self, terms: &[String]) -> Result<(), String> {
        if terms.is_empty() {
            return Ok(());
        }
        let defs: Vec<(&str, Vec<Link>, u64)> = terms
            .iter()
            .filter_map(|t| {
                self.file_states
                    .get(t)
                    .map(|st| (t.as_str(), st.to_links(), 0u64))
            })
            .collect();
        if defs.is_empty() {
            return Ok(());
        }
        match self.env.apply_batch_defines(&defs) {
            Ok(changed) if changed == defs.len() => {
                self.runtime.refresh(Arc::new(self.env.clone()));
                Ok(())
            }
            _ => {
                let env = build_env(&self.file_states, &self.term_order, &self.rules_src)?;
                self.runtime.refresh(Arc::new(env.clone()));
                self.env = env;
                Ok(())
            }
        }
    }

    fn is_forbidden_path(&self, raw_path: &str, term: &str) -> bool {
        let low = raw_path.to_ascii_lowercase();
        let base = std::path::Path::new(raw_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(raw_path)
            .to_ascii_lowercase();
        self.forbidden_terms.contains(term)
            || term
                .strip_prefix("file_")
                .is_some_and(|s| self.forbidden_terms.contains(s))
            || self
                .forbidden_terms
                .iter()
                .any(|f| low == *f || base == *f || low.contains(f.as_str()))
    }

    pub fn incorporate_observed_batch(&mut self, paths: &[String]) -> Result<usize, String> {
        if paths.is_empty() {
            return Ok(0);
        }
        let mut terms = Vec::with_capacity(paths.len());
        for raw_path in paths {
            let term = path_to_term(raw_path);
            let forbidden = self.is_forbidden_path(raw_path, &term);
            let is_new = !self.file_states.contains_key(&term);
            let entry = self.file_states.entry(term.clone()).or_default();
            if is_new {
                self.term_order.push(term.clone());
            }
            entry.observed = true;
            entry.clean = true;
            entry.drifted = false;
            entry.forbidden = forbidden;
            self.touch(&term);
            terms.push(term);
        }
        self.evict_cold_if_needed();
        self.apply_terms_cow(&terms)?;

        let mut added = 0usize;
        for term in &terms {
            if !self.file_states.contains_key(term) {
                continue;
            }
            let obs_compiled = self
                .program
                .prepare(&format!("establishObs({term})"))?
                .compile()?;
            let (_, obs_scope) =
                obs_compiled.establish(&mut self.runtime, WORKSPACE_BUDGET, None)?;
            let rule_compiled = self
                .program
                .prepare(&format!("establishRules({term})"))?
                .compile()?;
            let (_, rule_scope) =
                rule_compiled.establish(&mut self.runtime, WORKSPACE_BUDGET, None)?;

            let mut session = Session::default();
            session.bind("observed", obs_scope)?;
            session.bind("rules", rule_scope)?;
            if self.test_terms.contains(term) {
                let t_compiled = self
                    .program
                    .prepare(&format!("establishTests({term})"))?
                    .compile()?;
                let (_, t_scope) =
                    t_compiled.establish(&mut self.runtime, WORKSPACE_BUDGET, None)?;
                session.bind("tests", t_scope)?;
            } else {
                session.bind("tests", make_empty_scope(&mut self.runtime, &self.program))?;
            }
            self.sessions.insert(term.clone(), session);
            self.observed_terms.insert(term.clone());
            self.rule_terms.insert(term.clone());
            if !self.edit_cmd_cache.contains_key(term)
                && let Ok(cmd) = self.program.command(&format!("canEdit({term})"))
            {
                self.edit_cmd_cache.insert(term.clone(), cmd);
            }
            added += 1;
        }
        Ok(added)
    }

    pub fn record_drift_batch(&mut self, paths: &[String]) -> Result<usize, String> {
        if paths.is_empty() {
            return Ok(0);
        }
        let mut terms = Vec::with_capacity(paths.len());
        for raw_path in paths {
            let term = path_to_term(raw_path);
            let forbidden = self.is_forbidden_path(raw_path, &term);
            let is_new = !self.file_states.contains_key(&term);
            let entry = self.file_states.entry(term.clone()).or_default();
            if is_new {
                self.term_order.push(term.clone());
            }
            entry.clean = false;
            entry.drifted = true;
            entry.forbidden = forbidden;
            self.touch(&term);
            terms.push(term);
        }
        self.apply_terms_cow(&terms)?;
        Ok(terms.len())
    }

    pub fn incorporate_test(&mut self, raw_path: &str, passed: bool) -> Result<(), String> {
        let term = path_to_term(raw_path);
        let is_new = !self.file_states.contains_key(&term);
        let entry = self.file_states.entry(term.clone()).or_default();
        if is_new {
            self.term_order.push(term.clone());
        }
        entry.tested = passed;
        self.touch(&term);
        self.apply_terms_cow(std::slice::from_ref(&term))?;
        if passed {
            self.test_terms.insert(term.clone());
        } else {
            self.test_terms.remove(&term);
        }
        if self.observed_terms.contains(&term) {
            let obs_compiled = self
                .program
                .prepare(&format!("establishObs({term})"))?
                .compile()?;
            let (_, obs_scope) =
                obs_compiled.establish(&mut self.runtime, WORKSPACE_BUDGET, None)?;
            let rule_compiled = self
                .program
                .prepare(&format!("establishRules({term})"))?
                .compile()?;
            let (_, rule_scope) =
                rule_compiled.establish(&mut self.runtime, WORKSPACE_BUDGET, None)?;
            let test_scope = if passed {
                let compiled = self
                    .program
                    .prepare(&format!("establishTests({term})"))?
                    .compile()?;
                compiled
                    .establish(&mut self.runtime, WORKSPACE_BUDGET, None)?
                    .1
            } else {
                make_empty_scope(&mut self.runtime, &self.program)
            };
            let mut session = Session::default();
            session.bind("observed", obs_scope)?;
            session.bind("rules", rule_scope)?;
            session.bind("tests", test_scope)?;
            self.sessions.insert(term, session);
        }
        Ok(())
    }

    /// Pull live `observed/` facts and `aeXistence` `stale_notes` (`why_not_open`) directly
    /// from the in-process [`ContinuumBackend`] with zero HTTP overhead.
    pub fn sync_from_backend(
        &mut self,
        backend: &impl ContinuumBackend,
        shard: &ShardId,
    ) -> Result<BackendSyncStats, String> {
        let stale_notes = backend
            .stale_notes(shard)
            .map_err(|e| format!("stale_notes({}): {e}", shard.slug()))?;
        let mut stale_set = BTreeSet::new();
        let mut stale_targets = Vec::new();
        for note in stale_notes {
            if stale_set.insert(note.changed.clone()) {
                stale_targets.push(note.changed);
            }
        }
        let stale_terms: BTreeSet<String> = stale_targets.iter().map(|p| path_to_term(p)).collect();

        let obs_facts = backend
            .list_prefix(shard, "observed/", 512)
            .map_err(|e| format!("list_prefix(observed/): {e}"))?;
        let mut to_observe = Vec::new();
        for fact in obs_facts {
            if let Some(rel) = fact.key.strip_prefix("observed/") {
                let term = path_to_term(rel);
                if !stale_terms.contains(&term) && !self.observed_terms.contains(&term) {
                    to_observe.push(rel.to_string());
                }
            }
        }
        let observed_synced = self.incorporate_observed_batch(&to_observe)?;

        let mut to_drift = Vec::new();
        for target in &stale_targets {
            let term = path_to_term(target);
            if !self.file_states.get(&term).is_some_and(|st| st.drifted) {
                to_drift.push(target.clone());
            }
        }
        let drifted_synced = self.record_drift_batch(&to_drift)?;

        Ok(BackendSyncStats {
            observed_synced,
            drifted_synced,
            stale_targets,
        })
    }

    fn make_empty_session(&mut self) -> Result<Session<'static>, String> {
        let mut s = Session::default();
        s.bind("observed", make_empty_scope(&mut self.runtime, &self.program))?;
        s.bind("rules", make_empty_scope(&mut self.runtime, &self.program))?;
        s.bind("tests", make_empty_scope(&mut self.runtime, &self.program))?;
        Ok(s)
    }

    pub fn is_path_drifted(&self, raw_path: &str) -> bool {
        let term = path_to_term(raw_path);
        self.file_states.get(&term).is_some_and(|st| st.drifted)
    }

    /// Check `canEdit(term)` strictly `within` incorporated `$observed` + `$rules` scopes.
    ///
    /// When `enforce_observed == false`, unobserved clean non-forbidden targets return
    /// [`WithinVerdict::Outstanding`] instead of blocking, while explicitly `forbidden` or
    /// `drifted` targets are ALWAYS blocked.
    pub fn check_edit_within(&mut self, raw_path: &str) -> Result<WithinVerdict, String> {
        let term = path_to_term(raw_path);
        self.touch(&term);
        if !self.edit_cmd_cache.contains_key(&term) {
            let cmd = self.program.command(&format!("canEdit({term})"))?;
            self.edit_cmd_cache.insert(term.clone(), cmd);
        }
        let run = if self.sessions.contains_key(&term) {
            let cmd = &self.edit_cmd_cache[&term];
            let session = self.sessions.get_mut(&term).expect("checked");
            session.run(cmd, &mut self.runtime, WORKSPACE_BUDGET, Access::Within, None)?
        } else {
            let mut empty = self.make_empty_session()?;
            let cmd = &self.edit_cmd_cache[&term];
            empty.run(cmd, &mut self.runtime, WORKSPACE_BUDGET, Access::Within, None)?
        };
        let verdict = classify_scoped_run(run);
        if !self.enforce_observed
            && let WithinVerdict::Blocked(ref gap) = verdict
            && gap.reason == "not_incorporated"
        {
            if self.is_forbidden_path(raw_path, &term) {
                return Ok(WithinVerdict::SettledNo {
                    question: format!("{term} is-not forbidden"),
                    detail: "forbidden by workspace rules.aess".to_string(),
                });
            }
            if self.file_states.get(&term).is_some_and(|st| st.drifted) {
                return Ok(WithinVerdict::Blocked(ScopeGapReport {
                    reason: "grounds_changed".to_string(),
                    question: format!("{term} ... clean"),
                    role: "guard".to_string(),
                }));
            }
            return Ok(WithinVerdict::Outstanding {
                detail: format!("unobserved target {raw_path} (non-strict analytic mode)"),
            });
        }
        Ok(verdict)
    }

    /// Static `ScopeBasis` preflight checking whether `available_scopes` suffice.
    pub fn preflight_scopes(
        &self,
        target: Option<&str>,
        custom_cmd: Option<&str>,
        available_scopes: &[String],
    ) -> Result<ScopePreflightReport, String> {
        let term = target.map(path_to_term).unwrap_or_else(|| "file_root".to_string());
        let cmd_str = custom_cmd
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("canEdit({term})"));
        let cmd = self.program.command(&cmd_str)?;
        let basis = cmd.scope_basis()?;
        let plan = basis.plan()?;
        let avail: BTreeSet<&str> = available_scopes.iter().map(String::as_str).collect();
        let mut missing = BTreeSet::new();
        for (_w, _via, clauses) in basis.clauses() {
            for group in clauses {
                if !group.iter().any(|name| avail.contains(name.as_str()))
                    && let Some(first) = group.first()
                {
                    missing.insert(first.clone());
                }
            }
        }
        let missing_scopes: Vec<String> = missing.into_iter().collect();
        Ok(ScopePreflightReport {
            sufficient: missing_scopes.is_empty(),
            minimum_entries: plan.minimum_entries(),
            missing_scopes,
        })
    }

    /// Compute the minimal incorporated slice (`Session::slice` + `ScopeBasis` preflight).
    pub fn slice_for_target(
        &mut self,
        target: &str,
        available_scopes: Option<&[String]>,
    ) -> Result<ScopeSliceReport, String> {
        let term = path_to_term(target);
        let cmd_str = format!("canEdit({term})");
        let cmd = self.program.command(&cmd_str)?;
        let basis = cmd.scope_basis()?;
        let static_basis_clauses = basis.clauses().len();
        let preflight = match available_scopes {
            Some(avail) => Some(self.preflight_scopes(Some(target), None, avail)?),
            None => None,
        };
        let (run, maybe_slice) = if let Some(session) = self.sessions.get_mut(&term) {
            session.slice(&cmd, &mut self.runtime, WORKSPACE_BUDGET, None)?
        } else {
            let mut empty = self.make_empty_session()?;
            empty.slice(&cmd, &mut self.runtime, WORKSPACE_BUDGET, None)?
        };
        match maybe_slice {
            Some(slice) => {
                let mut placements = Vec::new();
                for p in slice.plan.placements() {
                    let (w, via) = p.question();
                    let q_str = format_question(w, via);
                    let alts = p
                        .alternatives()
                        .iter()
                        .map(|g| g.iter().map(|s| (*s).to_string()).collect())
                        .collect();
                    placements.push(ScopePlacementReport {
                        question: q_str,
                        alternatives: alts,
                    });
                }
                Ok(ScopeSliceReport {
                    settled: matches!(run, ScopedRun::Answered(_)),
                    minimum_entries: slice.plan.minimum_entries(),
                    static_basis_clauses,
                    placements,
                    scope_gap: None,
                    preflight,
                })
            }
            None => {
                let gap = match run {
                    ScopedRun::Blocked {
                        words,
                        via,
                        result,
                        reason,
                        ..
                    } => Some(ScopeGapReport::from_gap(
                        reason,
                        format_question(&words, via.as_deref()),
                        result,
                    )),
                    ScopedRun::Answered(_) => None,
                };
                Ok(ScopeSliceReport {
                    settled: false,
                    minimum_entries: 0,
                    static_basis_clauses,
                    placements: Vec::new(),
                    scope_gap: gap,
                    preflight,
                })
            }
        }
    }
}

// ============================================================================
// B. `.aesp` Compiled Register-VM Turn Routing & 4-Valued Epistemic Status
// ============================================================================

/// Four-valued epistemic status derived from Aessence's [`EpistemicDist`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpistemicStatus {
    Yes,
    No,
    Outstanding,
    Distinction,
}

/// Map a confidence score (basis points), certainty threshold, and clash flag through
/// Aessence's bipolar 4-valued [`EpistemicDist`].
pub fn epistemic_from_confidence_and_clash(
    conf_bps: u16,
    sure_at_bps: u16,
    clash: bool,
) -> (EpistemicStatus, EpistemicDist) {
    let p_yes = (conf_bps.min(10_000) as f32) / 10_000.0;
    let p_no = if clash { 0.85 } else { 0.0 };
    let dist = EpistemicDist::from_bipolar(p_yes, p_no);
    let threshold = (sure_at_bps.min(10_000) as f32) / 10_000.0;
    let val = dist.abstain_below(threshold, 0.35);
    let status = match val {
        aessence::promises::lambda::ssa::EpistemicVal::Distinction => EpistemicStatus::Distinction,
        aessence::promises::lambda::ssa::EpistemicVal::Yes => EpistemicStatus::Yes,
        aessence::promises::lambda::ssa::EpistemicVal::No => EpistemicStatus::No,
        aessence::promises::lambda::ssa::EpistemicVal::Outstanding => EpistemicStatus::Outstanding,
    };
    (status, dist)
}

/// Input features for [`AespRouteProgram`].
#[derive(Debug, Clone, Copy, Default)]
pub struct RouteFeatures {
    pub prompt_len: i64,
    pub file_refs: i64,
    pub is_untrusted: bool,
    pub explicit_delegation: bool,
    pub has_swarm: bool,
    pub has_explore: bool,
    pub has_deep: bool,
    pub has_refactor: bool,
    pub has_bugfix: bool,
    pub large_or_cross_crate: bool,
    pub readonly_lookup: bool,
    pub confidence_bps: i64,
}

impl RouteFeatures {
    fn lookup<'a>(&self, name: &str) -> HostInputRef<'a> {
        match name {
            "prompt_len" => HostInputRef::Int(self.prompt_len),
            "file_refs" => HostInputRef::Int(self.file_refs),
            "is_untrusted" => HostInputRef::Bool(self.is_untrusted),
            "explicit_delegation" => HostInputRef::Bool(self.explicit_delegation),
            "has_swarm" => HostInputRef::Bool(self.has_swarm),
            "has_explore" => HostInputRef::Bool(self.has_explore),
            "has_deep" => HostInputRef::Bool(self.has_deep),
            "has_refactor" => HostInputRef::Bool(self.has_refactor),
            "has_bugfix" => HostInputRef::Bool(self.has_bugfix),
            "large_or_cross_crate" => HostInputRef::Bool(self.large_or_cross_crate),
            "readonly_lookup" => HostInputRef::Bool(self.readonly_lookup),
            "confidence_bps" => HostInputRef::Int(self.confidence_bps),
            _ => HostInputRef::Bool(false),
        }
    }
}

/// Output of evaluating the `.aesp` static routing `RegisterVmProgram`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AespStaticRoute {
    pub strategy: String,
    pub tier: String,
    pub confidence_bps: u16,
    pub needs_probe: bool,
    pub clash: bool,
}

/// Output of evaluating the `.aesp` Tier-3 epistemological gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AespGateFlags {
    pub strip_taint: bool,
    pub crossover_batch: bool,
    pub low_conf_fallback: bool,
}

/// Pre-compiled `.aesp` `RegisterVmProgram` suite for zero-allocation turn routing.
pub struct AespRouteProgram {
    vm_strategy: RegisterVmProgram,
    vm_tier: RegisterVmProgram,
    vm_conf: RegisterVmProgram,
    vm_probe: RegisterVmProgram,
    vm_strip_taint: RegisterVmProgram,
    vm_crossover: RegisterVmProgram,
    vm_low_conf: RegisterVmProgram,
    vm_clash: RegisterVmProgram,
    empty_env: Env,
}

impl AespRouteProgram {
    pub fn from_source(source: &str) -> Result<(Self, Vec<String>), String> {
        let tp = TolerantProgram::parse_with_inputs(&ROUTE_INPUTS, source);
        let problems: Vec<String> = tp
            .problems()
            .iter()
            .map(|p| format!("line {}: {}: {}", p.line, p.name, p.message))
            .collect();
        let prog = tp.program();
        let this = Self {
            vm_strategy: prog.compile_register_vm("route_strategy")?,
            vm_tier: prog.compile_register_vm("route_tier")?,
            vm_conf: prog.compile_register_vm("route_conf_bps")?,
            vm_probe: prog.compile_register_vm("route_needs_probe")?,
            vm_strip_taint: prog.compile_register_vm("gate_strip_taint")?,
            vm_crossover: prog.compile_register_vm("gate_crossover_batch")?,
            vm_low_conf: prog.compile_register_vm("gate_low_conf_fallback")?,
            vm_clash: prog.compile_register_vm("route_clash")?,
            empty_env: Env::new(),
        };
        Ok((this, problems))
    }

    fn eval_vm(
        &self,
        vm: &RegisterVmProgram,
        f: &RouteFeatures,
        rt: &mut Runtime<'_>,
        scratch: &mut VmScratch,
    ) -> Result<VmVal, String> {
        let inputs: Vec<HostInputRef<'_>> = vm
            .input_names
            .iter()
            .map(|n| f.lookup(n.as_str()))
            .collect();
        vm.eval_aesp_ref(&inputs, rt, scratch)
    }

    pub fn eval_static(&self, features: &RouteFeatures) -> Result<AespStaticRoute, String> {
        let mut rt = Runtime::new(&self.empty_env, WORKSPACE_BOUNDS);
        let mut scratch = VmScratch::default();
        let strategy = match self.eval_vm(&self.vm_strategy, features, &mut rt, &mut scratch)? {
            VmVal::Text(s) => s,
            other => return Err(format!("route_strategy expected Text, got {other:?}")),
        };
        let tier = match self.eval_vm(&self.vm_tier, features, &mut rt, &mut scratch)? {
            VmVal::Text(s) => s,
            other => return Err(format!("route_tier expected Text, got {other:?}")),
        };
        let confidence_bps = match self.eval_vm(&self.vm_conf, features, &mut rt, &mut scratch)? {
            VmVal::Int(n) => n.clamp(0, 10_000) as u16,
            other => return Err(format!("route_conf_bps expected Int, got {other:?}")),
        };
        let needs_probe = match self.eval_vm(&self.vm_probe, features, &mut rt, &mut scratch)? {
            VmVal::Bool(b) => b,
            other => return Err(format!("route_needs_probe expected Bool, got {other:?}")),
        };
        let clash = match self.eval_vm(&self.vm_clash, features, &mut rt, &mut scratch)? {
            VmVal::Bool(b) => b,
            other => return Err(format!("route_clash expected Bool, got {other:?}")),
        };
        Ok(AespStaticRoute {
            strategy,
            tier,
            confidence_bps,
            needs_probe,
            clash,
        })
    }

    pub fn eval_gate(&self, features: &RouteFeatures) -> Result<AespGateFlags, String> {
        let mut rt = Runtime::new(&self.empty_env, WORKSPACE_BOUNDS);
        let mut scratch = VmScratch::default();
        let strip_taint =
            matches!(self.eval_vm(&self.vm_strip_taint, features, &mut rt, &mut scratch)?, VmVal::Bool(true));
        let crossover_batch =
            matches!(self.eval_vm(&self.vm_crossover, features, &mut rt, &mut scratch)?, VmVal::Bool(true));
        let low_conf_fallback =
            matches!(self.eval_vm(&self.vm_low_conf, features, &mut rt, &mut scratch)?, VmVal::Bool(true));
        Ok(AespGateFlags {
            strip_taint,
            crossover_batch,
            low_conf_fallback,
        })
    }
}

/// Process-wide cached built-in [`AespRouteProgram`].
pub fn default_route_program() -> &'static AespRouteProgram {
    static DEFAULT: OnceLock<AespRouteProgram> = OnceLock::new();
    DEFAULT.get_or_init(|| {
        let (prog, problems) = AespRouteProgram::from_source(DEFAULT_ROUTE_AESP)
            .expect("DEFAULT_ROUTE_AESP must compile");
        assert!(
            problems.is_empty(),
            "DEFAULT_ROUTE_AESP had problems: {problems:?}"
        );
        prog
    })
}

// ============================================================================
// C. `.aesp` Declarative Policy Layer + Distinction Clash Detection
// ============================================================================

/// Four-valued outcome of evaluating opposite `.aesp` policy predicates independently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AespPolicyOutcome {
    Allow,
    Deny,
    Outstanding,
    Clash { reason: String },
}

/// Pre-compiled `.aesp` policy program evaluating `allow_action` and `deny_action` independently.
pub struct AespPolicyProgram {
    allow_vm: Option<RegisterVmProgram>,
    deny_vm: Option<RegisterVmProgram>,
    pub problems: Vec<String>,
    empty_env: Env,
}

impl AespPolicyProgram {
    pub fn compile(source: &str) -> Result<Self, String> {
        let tp = TolerantProgram::parse_with_inputs(&POLICY_INPUTS, source);
        let problems: Vec<String> = tp
            .problems()
            .iter()
            .map(|p| format!("line {}: {}: {}", p.line, p.name, p.message))
            .collect();
        let prog = tp.program();
        let allow_vm = prog.compile_register_vm("allow_action").ok();
        let deny_vm = prog.compile_register_vm("deny_action").ok();
        if allow_vm.is_none() && deny_vm.is_none() && !problems.is_empty() {
            return Err(format!("invalid .aesp policy: {problems:?}"));
        }
        Ok(Self {
            allow_vm,
            deny_vm,
            problems,
            empty_env: Env::new(),
        })
    }

    pub fn evaluate(
        &self,
        principal: &str,
        tool: &str,
        target: &str,
        category: &str,
        taint: &str,
    ) -> AespPolicyOutcome {
        let mut rt = Runtime::new(&self.empty_env, WORKSPACE_BOUNDS);
        let mut scratch = VmScratch::default();
        let lookup = |name: &str| match name {
            "principal" => HostInputRef::Text(principal),
            "tool" => HostInputRef::Text(tool),
            "target" => HostInputRef::Text(target),
            "category" => HostInputRef::Text(category),
            "taint" => HostInputRef::Text(taint),
            _ => HostInputRef::Text(""),
        };
        let mut eval_flag = |vm: &RegisterVmProgram| -> bool {
            let inputs: Vec<HostInputRef<'_>> =
                vm.input_names.iter().map(|n| lookup(n.as_str())).collect();
            matches!(
                vm.eval_aesp_ref(&inputs, &mut rt, &mut scratch),
                Ok(VmVal::Bool(true))
            )
        };
        let allow = self.allow_vm.as_ref().is_some_and(&mut eval_flag);
        let deny = self.deny_vm.as_ref().is_some_and(&mut eval_flag);
        match (allow, deny) {
            (true, false) => AespPolicyOutcome::Allow,
            (false, true) => AespPolicyOutcome::Deny,
            (false, false) => AespPolicyOutcome::Outstanding,
            (true, true) => AespPolicyOutcome::Clash {
                reason: format!(
                    "aessence policy Distinction clash: both allow_action and deny_action fired for tool='{tool}' target='{target}'"
                ),
            },
        }
    }
}

/// Content-addressed BLAKE3 cache of compiled `.aesp` policy programs.
pub fn compile_cached_aesp_policy(source: &str) -> Result<Arc<AespPolicyProgram>, String> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Arc<AespPolicyProgram>>>> = OnceLock::new();
    let key: [u8; 32] = blake3::hash(source.as_bytes()).into();
    let map_lock = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map_lock.lock()
        && let Some(hit) = guard.get(&key)
    {
        return Ok(Arc::clone(hit));
    }
    let compiled = Arc::new(AespPolicyProgram::compile(source)?);
    if let Ok(mut guard) = map_lock.lock() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(key, Arc::clone(&compiled));
    }
    Ok(compiled)
}

// ============================================================================
// D. Exact Minimax Clarification Planner (`aessence::promises::lambda::clarify`)
// ============================================================================

/// Closed 3-valued answer for a candidate interpretation under a clarifying question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClarifyAnswer {
    Yes,
    No,
    Outstanding,
}

impl From<ClarifyAnswer> for Fulfillment {
    fn from(v: ClarifyAnswer) -> Self {
        match v {
            ClarifyAnswer::Yes => Fulfillment::Yes,
            ClarifyAnswer::No => Fulfillment::No,
            ClarifyAnswer::Outstanding => Fulfillment::Outstanding,
        }
    }
}

/// A clarifying question with positive cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClarificationOption {
    pub question: String,
    pub cost: u32,
}

/// A candidate interpretation described by its answers to each [`ClarificationOption`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClarificationCandidate {
    pub label: String,
    pub answers: Vec<ClarifyAnswer>,
}

/// Minimax optimal clarification plan preserving all first-step ties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClarificationPlan {
    pub groups: Vec<Vec<usize>>,
    pub optimal_first_indices: Vec<usize>,
    pub optimal_first_questions: Vec<String>,
    pub worst_cost: u64,
}

/// Compute the exact minimax cheapest clarifying question using `aessence::clarify::plan`.
pub fn plan_clarification(
    candidates: &[ClarificationCandidate],
    questions: &[ClarificationOption],
) -> Result<ClarificationPlan, String> {
    let rows: Vec<Vec<Fulfillment>> = candidates
        .iter()
        .map(|c| c.answers.iter().copied().map(Into::into).collect())
        .collect();
    let prices: Vec<u32> = questions.iter().map(|q| q.cost).collect();
    let plan = clarify::plan(&rows, &prices)?;
    let optimal_first_questions = plan
        .first
        .iter()
        .filter_map(|&idx| questions.get(idx).map(|q| q.question.clone()))
        .collect();
    Ok(ClarificationPlan {
        groups: plan.groups,
        optimal_first_indices: plan.first,
        optimal_first_questions,
        worst_cost: plan.worst_cost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::InMemoryBackend;
    use crate::schema::{Prop, TaintLevel};

    #[test]
    fn analytic_guard_syncs_from_in_memory_backend_detects_drift_and_slices() {
        let mut backend = InMemoryBackend::new();
        backend
            .put_in_place(&ShardId::Continuum, "observed/src/lib.rs", Prop::Json, b"{}")
            .unwrap();
        backend
            .put_in_place(&ShardId::Continuum, "observed/README.md", Prop::Json, b"{}")
            .unwrap();

        let mut guard = AnalyticGuard::new("secret_rs = forbidden\n", None, true).unwrap();
        let sync1 = guard.sync_from_backend(&backend, &ShardId::Continuum).unwrap();
        assert_eq!(sync1.observed_synced, 2);
        assert_eq!(sync1.drifted_synced, 0);

        assert_eq!(guard.check_edit_within("src/lib.rs").unwrap(), WithinVerdict::SettledYes);
        assert!(matches!(
            guard.check_edit_within("src/blind.rs").unwrap(),
            WithinVerdict::Blocked(g) if g.reason == "not_incorporated"
        ));

        // Simulate external drift on src/lib.rs; unrelated README.md must survive.
        guard.record_drift_batch(&["src/lib.rs".into()]).unwrap();
        assert!(matches!(
            guard.check_edit_within("src/lib.rs").unwrap(),
            WithinVerdict::Blocked(g) if g.reason == "grounds_changed"
        ));
        assert_eq!(guard.check_edit_within("README.md").unwrap(), WithinVerdict::SettledYes);

        let sl_miss = guard
            .slice_for_target("README.md", Some(&["observed".into()]))
            .unwrap();
        assert!(sl_miss.settled);
        assert_eq!(sl_miss.preflight.as_ref().unwrap().sufficient, false);
        assert_eq!(sl_miss.preflight.as_ref().unwrap().missing_scopes, vec!["rules"]);

        let sl_ok = guard
            .slice_for_target("README.md", Some(&["observed".into(), "rules".into()]))
            .unwrap();
        assert!(sl_ok.preflight.as_ref().unwrap().sufficient);

        // Non-strict mode allows unobserved clean targets as Outstanding, still blocks drift/forbidden.
        let mut non_strict = AnalyticGuard::new("secret_rs = forbidden\n", None, false).unwrap();
        assert!(matches!(
            non_strict.check_edit_within("src/new.rs").unwrap(),
            WithinVerdict::Outstanding { .. }
        ));
        assert!(matches!(
            non_strict.check_edit_within("secret.rs").unwrap(),
            WithinVerdict::SettledNo { .. }
        ));
    }

    #[test]
    fn aesp_route_vm_matches_static_decider_and_flags_clash() {
        let prog = default_route_program();
        let swarm = prog
            .eval_static(&RouteFeatures {
                has_swarm: true,
                is_untrusted: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(swarm.strategy, "swarm");
        assert_eq!(swarm.tier, "standard");
        assert!(swarm.clash);

        let probe = prog
            .eval_static(&RouteFeatures {
                prompt_len: 200,
                file_refs: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(probe.strategy, "probe");
        assert!(probe.needs_probe);
        assert_eq!(probe.confidence_bps, 5_000);

        let (status_ok, _) = epistemic_from_confidence_and_clash(9_000, 7_000, false);
        let (status_out, _) = epistemic_from_confidence_and_clash(5_000, 7_000, false);
        let (status_clash, _) = epistemic_from_confidence_and_clash(9_000, 7_000, true);
        assert_eq!(status_ok, EpistemicStatus::Yes);
        assert_eq!(status_out, EpistemicStatus::Outstanding);
        assert_eq!(status_clash, EpistemicStatus::Distinction);
        let _ = TaintLevel::TrustedUser;
    }

    #[test]
    fn aesp_policy_detects_distinction_clash_and_evaluates_independently() {
        let src = "\
allow_action = equalText(category)(\"read\")\n\
deny_action = containsText(target)(\"secret\")\n";
        let pol = compile_cached_aesp_policy(src).unwrap();
        assert_eq!(
            pol.evaluate("continuum", "fs_read", "README.md", "read", "local_repo"),
            AespPolicyOutcome::Allow
        );
        assert_eq!(
            pol.evaluate("continuum", "fs_write", "secret.txt", "worktree_edit", "local_repo"),
            AespPolicyOutcome::Deny
        );
        assert_eq!(
            pol.evaluate("continuum", "fs_write", "src/lib.rs", "worktree_edit", "local_repo"),
            AespPolicyOutcome::Outstanding
        );
        assert!(matches!(
            pol.evaluate("continuum", "fs_read", "secret.txt", "read", "local_repo"),
            AespPolicyOutcome::Clash { .. }
        ));
    }

    #[test]
    fn clarify_plan_picks_cheapest_minimax_question_and_preserves_ties() {
        let questions = vec![
            ClarificationOption {
                question: "Is it a read-only check?".into(),
                cost: 2,
            },
            ClarificationOption {
                question: "Which crate owns the file?".into(),
                cost: 1,
            },
            ClarificationOption {
                question: "Run full audit?".into(),
                cost: 1,
            },
        ];
        let candidates = vec![
            ClarificationCandidate {
                label: "read_core".into(),
                answers: vec![ClarifyAnswer::Yes, ClarifyAnswer::Yes, ClarifyAnswer::Yes],
            },
            ClarificationCandidate {
                label: "edit_core".into(),
                answers: vec![ClarifyAnswer::No, ClarifyAnswer::No, ClarifyAnswer::Outstanding],
            },
            ClarificationCandidate {
                label: "edit_rt".into(),
                answers: vec![ClarifyAnswer::No, ClarifyAnswer::Outstanding, ClarifyAnswer::No],
            },
        ];
        let plan = plan_clarification(&candidates, &questions).unwrap();
        assert_eq!(plan.worst_cost, 1);
        assert_eq!(plan.optimal_first_indices, vec![1, 2]);
        assert_eq!(plan.optimal_first_questions.len(), 2);
    }
}
