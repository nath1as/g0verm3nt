//! `agd store` (hidden): what the mind's store holds and how to take it elsewhere.
//!
//! Works on the store `config.toml` names, local or homed. For a homed store, opening it takes
//! the home (the library's takeover): a daemon running on it is fenced and stops. Run these with
//! the daemon stopped. A local store cannot be opened while a daemon holds it.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use agd_aex::AexBackend;
use agd_runtime::config::AgdConfig;
use clap::{Args, Subcommand};

use crate::{CliError, Result, default_config_path, default_store_dir};

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct StoreArgs {
    #[command(subcommand)]
    pub sub: StoreSub,
    /// The daemon's store directory (state files, and the store itself for a local store).
    #[arg(long, value_name = "DIR", global = true)]
    pub store: Option<PathBuf>,
    /// Path to `config.toml` (its `[store]` section says where the store lives).
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum StoreSub {
    /// Logical and stored bytes per History kind and in total.
    Usage {
        #[arg(long)]
        json: bool,
    },
    /// Write the whole store as one archive file (extract it with aeXistence's `extract_archive`).
    Export {
        /// The archive to create (must not exist).
        file: PathBuf,
    },
    /// Carry a local store's state files (vault, chosen model, prices, MCP pins, eval summary)
    /// into the homed store `config.toml` names. One way; the vault must be encrypted.
    ImportState {
        /// The local daemon's store directory.
        #[arg(long, value_name = "DIR")]
        from: PathBuf,
        /// The local vault file when it is not `<from>/vault.json`.
        #[arg(long, value_name = "PATH")]
        vault_path: Option<PathBuf>,
    },
}

fn open(args: &StoreArgs, require_home: bool) -> Result<AexBackend> {
    let store = args.store.clone().unwrap_or_else(default_store_dir);
    let config_path = args.config.clone().unwrap_or_else(default_config_path);
    let config = AgdConfig::load_from_path_or_default(Some(&config_path))
        .map_err(|e| CliError::InvalidArgument(e.to_string()))?;
    if require_home && !config.store.is_homed() {
        return Err(CliError::InvalidArgument(format!(
            "{} does not set [store] home = \"s3\"; there is no home to import into",
            config_path.display()
        )));
    }
    // The vault key is the daemon's concern: these commands never read the vault.
    let opened = agd_runtime::store_home::open_backend(&store, &config, None, true)
        .map_err(|e| CliError::InvalidArgument(e.to_string()))?;
    if opened.homed {
        eprintln!(
            "agd: note: this took the store's home; a daemon running on it was fenced and is stopping"
        );
    }
    Ok(opened.backend)
}

fn human(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

pub async fn run_store(args: StoreArgs) -> Result<()> {
    match args.sub.clone() {
        StoreSub::Usage { json } => {
            let backend = open(&args, false)?;
            let usage = backend.usage()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&usage)?);
            } else {
                println!("store home: {}", usage.home);
                println!("{:<14} {:>14} {:>14}", "kind", "logical", "stored");
                for (kind, (logical, stored)) in &usage.by_kind {
                    println!("{kind:<14} {:>14} {:>14}", human(*logical), human(*stored));
                }
                println!("{:<14} {:>14} {:>14}", "total", human(usage.logical), human(usage.stored));
            }
            Ok(())
        }
        StoreSub::Export { file } => {
            let backend = open(&args, false)?;
            let mut out = fs::OpenOptions::new().write(true).create_new(true).open(&file)?;
            let (files, bytes) = backend.export_archive(&mut out)?;
            out.flush()?;
            out.sync_all()?;
            println!("wrote {files} files ({}) to {}", human(bytes), file.display());
            Ok(())
        }
        StoreSub::ImportState { from, vault_path } => {
            let backend = open(&args, true)?;
            let carried = agd_runtime::store_home::import_state_files(&from, vault_path.as_deref(), &backend)?;
            println!("carried into the home: {}", if carried.is_empty() { "nothing".into() } else { carried.join(", ") });
            Ok(())
        }
    }
}
