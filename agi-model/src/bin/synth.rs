//! One local, line-oriented agent. Commands are scoped by the open journal.
mod common;
use aex::{
    aex_trace::{file::FileTrace, io::std::StdDir},
    HistoryId, Present, Trace,
};
use agi_model::synthesis::{Event, Journal};
use common::teach;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Read {
    Status,
    Assess,
    Explain { input: u64 },
    Definitions,
    Proposal { id: u64 },
    Evidence { id: u64 },
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Command {
    Read(Read),
    Write(Event),
}

fn handle<T: Trace>(log: &mut Journal<T>, line: &str) -> Result<Value, String> {
    match serde_json::from_str(line).map_err(|e| format!("invalid command {e}"))? {
        Command::Read(Read::Status) => {}
        Command::Read(Read::Proposal { id }) => return Ok(json!(log.mind().proposal(id)?)),
        Command::Read(Read::Definitions) => return Ok(json!(log.mind().definitions())),
        Command::Read(Read::Evidence { id }) => {
            return Ok(json!(log.mind().evidence(id).ok_or("unknown task")?))
        }
        Command::Read(Read::Assess) => return Ok(json!(log.mind().current()?.assess()?)),
        Command::Read(Read::Explain { input }) => {
            let q = log.mind().current()?;
            let grounds = q.grounds(input)?;
            let forecast = q.assess()?.forecasts[input as usize];
            return Ok(json!({"input":input,"forecast":forecast,"grounds":grounds}));
        }
        Command::Write(event) => log.submit(event)?,
    }
    Ok(json!(log.mind().status()?))
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: synth DIRECTORY SCOPE [--teach ID]";
    let dir = args.next().ok_or(usage)?;
    let scope = args.next().ok_or(usage)?;
    let lesson = match args.next().as_deref() {
        None => None,
        Some("--teach") => Some(
            args.next()
                .ok_or(usage)?
                .parse::<u64>()
                .map_err(|_| usage)?,
        ),
        _ => return Err(usage.into()),
    };
    if args.next().is_some() || scope.is_empty() || scope.len() > 128 {
        return Err(usage.into());
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let trace = FileTrace::open_or_create(StdDir::new(dir), HistoryId([0x53; 32]))
        .map_err(|e| format!("{e:?}"))?;
    let mut journal = Journal::open(Present::open(trace).map_err(|e| format!("{e:?}"))?, &scope)?;
    if let Some(id) = lesson {
        return teach(&mut journal, id);
    }
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let response = match handle(&mut journal, &line) {
            Ok(value) => json!({"ok":value}),
            Err(error) => json!({"error":error}),
        };
        writeln!(out, "{response}")
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
