//! `agd eval` and `agd eval self-test`: the controlled experiment (see `eval/README.md`).

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;

use agd_runtime::eval::{self, EvalIo, EvalOptions, plan};
use clap::{Args, Subcommand};

use crate::{CliError, Result, default_store_dir};

#[derive(Debug, Clone, PartialEq, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct EvalArgs {
    #[command(subcommand)]
    pub sub: Option<EvalSub>,
    /// Directory of task directories.
    #[arg(long, value_name = "DIR", default_value = "eval/tasks")]
    pub tasks: PathBuf,
    /// Run only this task (repeatable).
    #[arg(long = "task", value_name = "NAME")]
    pub task: Vec<String>,
    /// Run only the tasks of this class (`class` in task.toml; `short` when absent).
    #[arg(long, value_name = "CLASS")]
    pub class: Option<String>,
    /// Sampling temperature for both arms (default: the provider's own). There is no seed
    /// option: the provider layer has no seed field.
    #[arg(long, value_name = "T")]
    pub temperature: Option<f32>,
    /// Arm A: tool-output shaping to switch off, a comma list of `fold` (fs_read of a long file
    /// is whole), `residual` (a repeated read returns content, no stub), `hashline` (fs_read omits
    /// line hashes unless asked) `plain` (all shaping off, as arm B has it), `extras` (the model sees
    /// only B's seven core tools) `tier0` (no harness tier-0 sections: the system text is B's) and
    /// `elision` (tool results go to the model whole, cut only at B's hard cap).
    #[arg(long, value_name = "LIST", default_value = "")]
    pub a_disable: String,
    /// Arm A: how tool results are shortened for the model: `budget` (whole up to 3% of the
    /// context budget, 8 KiB to 30 KB; the legacy rules above), `legacy` (the fixed 8 KiB rules)
    /// or `off` (as `--a-disable elision`).
    #[arg(long, value_name = "MODE", default_value = "budget")]
    pub a_elision: String,
    /// Arms: any of `a` (agathodaemon), `b` (plain append-only loop), `m` (minimal: B's loop with
    /// one shell tool, a six-line system text and no compaction), `memory` (carried against
    /// reset memory on the sequences), `damaged` (carried memory made stale).
    #[arg(long, value_name = "LIST", default_value = "a,b")]
    pub arms: String,
    /// Arm M: append one line with the cumulative spend and context tokens to every tool result.
    #[arg(long)]
    pub minimal_meter: bool,
    /// Context budgets of arm A as percentages of the model's window (arm B is always at 100%).
    #[arg(long, value_name = "LIST", default_value = eval::DEFAULT_BUDGETS)]
    pub budgets: String,
    /// Runs per task per arm.
    #[arg(long, default_value_t = 1)]
    pub repeats: u32,
    /// Model (`provider:model`); default the daemon's default model (`AGD_MODEL` or the built-in).
    #[arg(long)]
    pub model: Option<String>,
    /// Fast model (`provider:model`) for Arm A tiered routing on simple/bounded turns.
    #[arg(long, value_name = "MODEL")]
    pub fast_model: Option<String>,
    /// Deep model (`provider:model`) for Arm A tiered routing on complex/high-risk turns.
    #[arg(long, value_name = "MODEL")]
    pub deep_model: Option<String>,
    /// Classifier model (`provider:model`) for Arm A tier-2 routing when rules are unsure.
    #[arg(long, value_name = "MODEL")]
    pub router_model: Option<String>,
    /// Disable tiered model routing on Arm A (always use `--model`).
    #[arg(long)]
    pub no_tiering: bool,
    /// Spending cap in US dollars: the invocation stops cleanly when it is reached.
    #[arg(long, default_value_t = eval::DEFAULT_MAX_USD)]
    pub max_usd: f64,
    /// Points arm A may be below arm B in solve rate for the claim to stand.
    #[arg(long, default_value_t = eval::DEFAULT_MARGIN_PTS)]
    pub margin_pts: f64,
    /// Print the plan and the cost estimate; call nothing, spend nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not ask for confirmation before spending.
    #[arg(long)]
    pub yes: bool,
    /// Print JSON instead of text (the plan with `--dry-run`, the result file otherwise).
    #[arg(long)]
    pub json: bool,
    /// Seed of the bootstrap.
    #[arg(long, default_value_t = eval::stats::DEFAULT_SEED)]
    pub seed: u64,
    /// Bootstrap resamples.
    #[arg(long, default_value_t = eval::stats::DEFAULT_RESAMPLES)]
    pub resamples: usize,
    /// Share of remembered file observations the damaged arm makes stale (0 to 1).
    #[arg(long, default_value_t = eval::damage::DEFAULT_DAMAGE_SHARE)]
    pub damage_share: f64,
    /// Context window of the model in tokens (default: the catalogue's).
    #[arg(long)]
    pub window: Option<u64>,
    /// Directory with the SWE-bench prerequisites (used only if all are present locally).
    #[arg(long, value_name = "DIR")]
    pub swebench: Option<PathBuf>,
    /// Where the full result file goes.
    #[arg(long, value_name = "DIR", default_value = "eval/results")]
    pub results_dir: PathBuf,
    /// The daemon store whose `eval/latest.json` is written (default: the daemon's store).
    #[arg(long, value_name = "DIR")]
    pub store: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Subcommand)]
pub enum EvalSub {
    /// Check every task against its reference solution and run the whole pipeline against a
    /// scripted model. No provider is called.
    SelfTest {
        #[arg(long, value_name = "DIR", default_value = "eval/tasks")]
        tasks: PathBuf,
    },
}

fn invalid(e: impl std::fmt::Display) -> CliError {
    CliError::InvalidArgument(e.to_string())
}

pub async fn run_eval(args: EvalArgs) -> Result<()> {
    if let Some(EvalSub::SelfTest { tasks }) = args.sub {
        let mut out = io::stdout();
        return eval::selftest::run(&tasks, &mut out).await.map_err(invalid);
    }
    let store = args.store.clone().unwrap_or_else(default_store_dir);
    let mut opts = EvalOptions::new(args.tasks, &store, args.results_dir);
    opts.only = args.task;
    opts.class = args.class;
    opts.temperature = args.temperature;
    opts.a_disable = agd_runtime::tools::ToolAblation::parse(&args.a_disable).map_err(invalid)?;
    opts.a_elision = args.a_elision.parse().map_err(invalid)?;
    opts.arms = plan::ArmSet::parse(&args.arms).map_err(invalid)?;
    opts.minimal_meter = args.minimal_meter;
    opts.budgets = plan::parse_budgets(&args.budgets).map_err(invalid)?;
    opts.repeats = args.repeats;
    opts.model = args.model;
    opts.fast_model = args.fast_model;
    opts.deep_model = args.deep_model;
    opts.router_model = args.router_model;
    opts.no_tiering = args.no_tiering;
    opts.max_usd = args.max_usd;
    opts.margin_pts = args.margin_pts;
    opts.dry_run = args.dry_run;
    opts.yes = args.yes;
    opts.json = args.json;
    opts.seed = args.seed;
    opts.resamples = args.resamples;
    opts.damage_share = args.damage_share;
    opts.window_tokens = args.window;
    opts.swebench_dir = args.swebench;
    // The saved catalogue is read (never written) for the window of the model.
    opts.prices_file = Some(agd_runtime::prices::prices_path(&store.join(agd_runtime::vault::VAULT_FILE)));

    let mut stdout = io::stdout();
    let mut confirm = |question: &str| -> bool {
        if !io::stdin().is_terminal() {
            eprintln!("agd eval: confirmation needs a terminal; pass --yes to run without asking");
            return false;
        }
        eprint!("{question}");
        let _ = io::stderr().flush();
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line).is_ok() && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    };
    let mut io = EvalIo { out: &mut stdout, confirm: &mut confirm };
    eval::run(&opts, None, &mut io).await.map(|_| ()).map_err(invalid)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::EvalArgs;

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(flatten)]
        eval: EvalArgs,
    }

    #[test]
    fn eval_args_parse_tiering_flags() {
        let parsed = TestCli::try_parse_from([
            "eval",
            "--model",
            "synthetic:syn:large:text",
            "--fast-model",
            "local:default",
            "--deep-model",
            "anthropic:claude-opus-4-1",
            "--router-model",
            "local:qwen3-8b",
            "--no-tiering",
        ])
        .expect("tiering flags should parse");
        assert_eq!(parsed.eval.model.as_deref(), Some("synthetic:syn:large:text"));
        assert_eq!(parsed.eval.fast_model.as_deref(), Some("local:default"));
        assert_eq!(parsed.eval.deep_model.as_deref(), Some("anthropic:claude-opus-4-1"));
        assert_eq!(parsed.eval.router_model.as_deref(), Some("local:qwen3-8b"));
        assert!(parsed.eval.no_tiering);

        let defaults = TestCli::try_parse_from(["eval"]).expect("default args should parse");
        assert_eq!(defaults.eval.fast_model, None);
        assert_eq!(defaults.eval.deep_model, None);
        assert_eq!(defaults.eval.router_model, None);
        assert!(!defaults.eval.no_tiering);
    }
}
