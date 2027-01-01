//! One scheduled check. The gateway supplies the rules and sufficient grounds.
//! A local replay can use only fresh host booleans. Never persist provider text.
#![forbid(unsafe_code)]

use agd_client::hosted::post_decision;
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Parser)]
#[command(about = "Check a Xenosynthesis decision once. Print only initial or changed answers.")]
struct Options {
    /// Trusted /v1/decisions JSON file, refreshed by the caller.
    request: PathBuf,
    /// Dedicated private directory for this watch.
    #[arg(long)]
    state: PathBuf,
    /// Permit the gateway to classify records explicitly listed in allow_provider.
    #[arg(long)]
    execute: bool,
    /// Print check counts and token usage to stderr even on silent ticks.
    #[arg(long)]
    report: bool,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    value: bool,
    because: BTreeMap<String, bool>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    scope: String,
    answers: BTreeMap<String, Option<Answer>>,
}

fn bounded_json(file: File) -> Result<Value> {
    let mut bytes = vec![];
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "read failed")?;
    if bytes.len() > 65536 {
        return Err("file exceeds 64 KiB");
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid JSON")
}

// Bind the baseline to the operator, endpoint, policy, slot types and exact
// predicates. Input readings and record revisions are the varying observations.
fn identity(request: &Value, origin: &str, key: &str, session: Option<&str>) -> Result<String> {
    let mut policy = request.clone();
    let inputs = policy["inputs"].as_object_mut().ok_or("missing inputs")?;
    for v in inputs.values_mut() {
        if v.is_boolean() {
            *v = Value::Null;
        } else {
            let probe = v.as_object_mut().ok_or("invalid record")?;
            for (name, limit) in [("text", 65536), ("revision", 256)] {
                if !probe
                    .get(name)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty() && s.len() <= limit)
                {
                    return Err("invalid record text or revision");
                }
                probe.remove(name);
            }
        }
    }
    let secret = blake3::derive_key("xeno-watch session v1", key.as_bytes());
    let bytes = serde_json::to_vec(&(origin, session, policy)).map_err(|_| "invalid policy")?;
    Ok(blake3::keyed_hash(&secret, &bytes).to_hex().to_string())
}

impl Snapshot {
    fn holds(&self, request: &Value) -> bool {
        let Some(inputs) = request["inputs"].as_object() else {
            return false;
        };
        // Check just the sufficient facts. A record object can never satisfy a
        // stored Boolean, even if its text and revision appear unchanged.
        !self.answers.is_empty()
            && self.answers.values().all(|answer| {
                answer.as_ref().is_some_and(|a| {
                    a.because
                        .iter()
                        .all(|(name, b)| inputs.get(name).and_then(Value::as_bool) == Some(*b))
                })
            })
    }

    fn from_receipt(scope: String, request: &Value, receipt: &Value) -> Result<Self> {
        let invalid = "invalid decision receipt";
        let goals = receipt["goals"].as_object().ok_or(invalid)?;
        let expected = request["goals"].as_object().ok_or(invalid)?;
        if goals.is_empty() || goals.len() != expected.len() {
            return Err(invalid);
        }
        let mut answers = BTreeMap::new();
        for (name, goal) in goals {
            if !expected.contains_key(name) {
                return Err(invalid);
            }
            let answer = if goal.is_null() {
                None
            } else {
                let value = goal["value"].as_bool().ok_or(invalid)?;
                let ground = goal["grounds"]
                    .as_array()
                    .ok_or(invalid)?
                    .iter()
                    .filter_map(Value::as_array)
                    .min_by_key(|g| {
                        let host_only = g.iter().all(|slot| {
                            slot.as_str()
                                .is_some_and(|s| request["inputs"][s].is_boolean())
                        });
                        (!host_only, g.len())
                    })
                    .ok_or(invalid)?;
                let mut because = BTreeMap::new();
                for slot in ground {
                    let slot = slot.as_str().ok_or(invalid)?;
                    let b = receipt["evidence"][slot].as_bool().ok_or(invalid)?;
                    let input = request["inputs"].get(slot).ok_or(invalid)?;
                    if input.is_boolean() && input != b {
                        return Err(invalid);
                    }
                    because.insert(slot.to_owned(), b);
                }
                Some(Answer { value, because })
            };
            answers.insert(name.clone(), answer);
        }
        Ok(Self { scope, answers })
    }

    fn changes(&self, previous: Option<&Self>) -> BTreeMap<&str, Value> {
        let mut out = BTreeMap::new();
        for (name, now) in &self.answers {
            let before = previous.and_then(|s| s.answers.get(name));
            let value = |a: &Option<Answer>| a.as_ref().map(|a| a.value);
            if before.is_some_and(|a| value(a) == value(now)) {
                continue;
            }
            let event = match before {
                Some(old) => json!({"previous":old,"current":now}),
                None => json!({"current":now}),
            };
            out.insert(name.as_str(), event);
        }
        out
    }
}

async fn check(opts: Options) -> Result<()> {
    let key = std::env::var("XENOSYNTHESIS_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .ok_or("set XENOSYNTHESIS_API_KEY")?;
    let session = std::env::var("XENOSYNTHESIS_SESSION_KEY").ok();
    if session.as_ref().is_some_and(|s| s.trim().len() < 16) {
        return Err("session key must have at least 16 bytes");
    }
    let origin = std::env::var("XENOSYNTHESIS_ORIGIN")
        .unwrap_or_else(|_| "https://api.xenosynthesis.com".into());
    let dir = &opts.state;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)
        .map_err(|_| "cannot create state directory")?;
    let metadata = dir
        .symlink_metadata()
        .map_err(|_| "cannot inspect state directory")?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err("state directory must be private (mode 0700)");
    }
    let lock = File::open(dir).map_err(|_| "cannot open state directory")?;
    lock.try_lock().map_err(|_| "cannot lock watch directory")?;
    let mut request = bounded_json(File::open(&opts.request).map_err(|_| "cannot read request")?)?;
    if !opts.execute {
        request
            .as_object_mut()
            .ok_or("expected decision object")?
            .remove("allow_provider");
    }
    let scope = identity(&request, &origin, &key, session.as_deref())?;
    let path = dir.join("last.json");
    let previous = read_previous(&path)?.filter(|s| s.scope == scope);
    if previous.as_ref().is_some_and(|s| s.holds(&request)) {
        if opts.report {
            eprintln!(
                "{}",
                json!({"gateway_calls":0,"provider_calls":0,"local_proof":true})
            );
        }
        return Ok(());
    }

    let receipt = post_decision(&origin, &key, session.as_deref(), &request)
        .await
        .map_err(|_| "gateway check failed, baseline unchanged")?;
    let next = Snapshot::from_receipt(scope, &request, &receipt)?;
    if opts.report {
        let sent = receipt["sent"]
            .as_array()
            .ok_or("missing sent records")?
            .len();
        eprintln!(
            "{}",
            json!({"gateway_calls":1,"provider_calls":usize::from(sent > 0),
            "records_sent":sent,"usage":receipt["usage"]})
        );
    }
    let changes = next.changes(previous.as_ref());
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| "cannot stage state")?;
    serde_json::to_writer(&mut tmp, &next).map_err(|_| "cannot write state")?;
    tmp.as_file().sync_all().map_err(|_| "cannot sync state")?;
    if !changes.is_empty() {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{}", json!({"changes":changes}))
            .and_then(|_| out.flush())
            .map_err(|_| "cannot emit change")?;
    }
    tmp.persist(path).map_err(|_| "cannot commit state")?;
    Ok(())
}

fn read_previous(path: &Path) -> Result<Option<Snapshot>> {
    match File::open(path) {
        Ok(file) => serde_json::from_value(bounded_json(file)?)
            .map(Some)
            .map_err(|_| "invalid baseline"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("cannot read baseline"),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(message) = check(Options::parse()).await {
        eprintln!("xeno-watch: {message}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Value {
        json!({"scope":"ci","subject":"main","model":"test","inputs":{
            "ready":true, "manual":true,
            "note":{"source":"pr","criterion":"approved?","revision":"r1","text":"ok"}},
            "goals":{"ship":"note ? Bool(true) : (ready ? manual : Bool(false))"}})
    }

    #[test]
    fn prefer_replayable_grounds_but_recheck_external_or_missing_evidence() {
        let req = request();
        let mut receipt = json!({"goals":{"ship":{"value":true,"grounds":[["note"],["manual","ready"]]}},
            "evidence":{"note":true,"manual":true,"ready":true}});
        let snapshot = Snapshot::from_receipt("test".into(), &req, &receipt).unwrap();
        assert!(snapshot.holds(&req));
        receipt["goals"]["ship"]["grounds"] = json!([["note"]]);
        let observed = Snapshot::from_receipt("test".into(), &req, &receipt).unwrap();
        assert!(!observed.holds(&req));
        assert!(observed.changes(Some(&snapshot)).is_empty());
        receipt["evidence"]["note"] = Value::Null;
        assert!(Snapshot::from_receipt("test".into(), &req, &receipt).is_err());
        receipt["goals"]["ship"] = Value::Null;
        let open = Snapshot::from_receipt("test".into(), &req, &receipt).unwrap();
        assert!(!open.holds(&req));
        assert!(!open.changes(Some(&observed)).is_empty());
    }

    #[test]
    fn no_replay_across_authority_rule_or_slot_type() {
        let id = |r: &Value| identity(r, "https://example.test", "token", None).unwrap();
        let mut r = request();
        let before = id(&r);
        r["inputs"]["ready"] = json!(false);
        r["inputs"]["note"]["revision"] = json!("2");
        assert_eq!(before, id(&r));
        assert_ne!(
            before,
            identity(&r, "https://example.test", "another", None).unwrap()
        );
        for path in [
            "/scope",
            "/subject",
            "/model",
            "/goals/ship",
            "/inputs/note/criterion",
            "/inputs/note/source",
        ] {
            let mut other = r.clone();
            *other.pointer_mut(path).unwrap() = json!("other");
            assert_ne!(before, id(&other));
        }
        r["inputs"]["note"] = json!(true);
        assert_ne!(before, id(&r));
    }
}
