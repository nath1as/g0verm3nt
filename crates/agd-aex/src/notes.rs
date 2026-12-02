//! Notes as derivations of the files they are about.
//!
//! A note the mind writes with `from: [paths]` is the product of one derivation of [`NOTE_OP`]
//! (argument: the note's key) whose questions are the hidden `observed/<path>` content facts of
//! those files. The library then says, from hashes alone, whether the note is stale and which
//! fact it no longer matches (`Present::why_not_open`); nothing here keeps a list of notes or of
//! what they depend on. Each write is a derivation of its own (the text is the mind's, not a
//! function of what was read, so an earlier execution is never reused for it); a note rewritten
//! with the same key and a new `from` arises in place and is current again.

use super::*;
use aex::Execution;
use agd_core::schema::keys;

/// Operator name of a note derivation.
pub(crate) const NOTE_OP: &[u8] = b"agd/note/v1";

fn content_prop_set() -> PropSet {
    PropSet::only(&[OBSERVED_CONTENT_PROP.as_bytes()])
}

pub(crate) fn write_derived(
    present: &mut Present<Handle>,
    key: &str,
    prop: &str,
    value: &[u8],
    from: &[String],
) -> Result<u64> {
    let mut paths: Vec<&String> = from.iter().collect();
    paths.sort();
    paths.dedup();
    let token = present
        .derive_begin(NOTE_OP, key.as_bytes())
        .map_err(|e| map_aex_err("Present::derive_begin(note)", e))?;
    let made = (|| {
        for path in paths {
            present.derive_ask(
                token,
                &Region::point(keys::observed(path).as_bytes()),
                &content_prop_set(),
                &Alone,
                &mut |_, _, _| ControlFlow::Continue(()),
            )?;
        }
        present.derive_end(
            token,
            &[FactIn {
                key: key.as_bytes(),
                prop: prop.as_bytes(),
                value,
            }],
            true,
            &Alone,
        )
    })();
    made.map_err(|e| {
        present.derive_drop(token);
        map_aex_err("Present::derive_end(note)", e)
    })
}

/// The notes now standing that were written as derivations: (key, time of the derivation, its
/// origin). A note that was written again as a plain fact is not among them: the execution is
/// older than the point at its key.
fn standing_notes(present: &Present<Handle>) -> Result<Vec<(String, u64, aex_core::Origin)>> {
    let len = present.len();
    if len == 0 {
        return Ok(Vec::new());
    }
    let span = aex_core::TimeSpan::new(1, len).map_err(|e| map_aex_err("TimeSpan", e))?;
    let mut execs: Vec<(u64, aex_core::Origin)> = Vec::new();
    present
        .trace()
        .arises(
            span,
            &aex_core::OpSet::only(&[NOTE_OP], false),
            None,
            &mut |time, origin| {
                if let Some(o) = origin {
                    execs.push((time, o.clone()));
                }
                ControlFlow::Continue(())
            },
        )
        .map_err(|e| map_aex_err("Trace::arises(note)", e))?;
    let mut out = Vec::new();
    for (time, origin) in execs {
        let Ok(key) = std::str::from_utf8(&origin.arg) else {
            continue;
        };
        let mut is_present = false;
        present
            .latest(
                &Region::point(origin.arg.as_ref()),
                &user_props(),
                &mut |row| {
                    if row.time == time {
                        is_present = true;
                    }
                    ControlFlow::Continue(())
                },
            )
            .map_err(|e| map_aex_err("Present::latest(note)", e))?;
        if is_present {
            out.push((key.to_string(), time, origin));
        }
    }
    Ok(out)
}

/// Notes whose execution is no longer open, with the first file that differs.
pub(crate) fn stale(present: &Present<Handle>) -> Result<Vec<StaleNote>> {
    let mut out = Vec::new();
    for (key, time, origin) in standing_notes(present)? {
        let exec = Execution {
            history: present.id(),
            time,
            origin,
        };
        let why = present
            .why_not_open(&exec, &Alone)
            .map_err(|e| map_aex_err("Present::why_not_open(note)", e))?;
        let Some(not_open) = why else {
            continue;
        };
        let seen = String::from_utf8_lossy(&not_open.key).into_owned();
        let changed = seen.strip_prefix("observed/").unwrap_or(&seen).to_string();
        // The prop of the note's point (a note has one product).
        let mut prop = Prop::Text;
        present
            .latest(&Region::point(key.as_bytes()), &user_props(), &mut |row| {
                if row.time == time {
                    prop = prop_from_bytes(row.prop);
                }
                ControlFlow::Continue(())
            })
            .map_err(|e| map_aex_err("Present::latest(note prop)", e))?;
        out.push(StaleNote { key, prop, changed });
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

/// The files the standing notes were derived from, read from the cuts of their executions.
pub(crate) fn sources(present: &Present<Handle>) -> Result<Vec<String>> {
    let mut paths = BTreeSet::new();
    for (_key, _time, origin) in standing_notes(present)? {
        let Some(cut) = origin.cut.as_ref() else {
            continue;
        };
        for part in cut.parts() {
            for range in part.region.ranges() {
                // A point is the range [key, key + NUL).
                let lo = range.lo.as_bytes();
                let is_point = range.hi.as_ref().is_some_and(|hi| {
                    hi.as_bytes().len() == lo.len() + 1
                        && hi.as_bytes().starts_with(lo)
                        && hi.as_bytes().last() == Some(&0)
                });
                if is_point
                    && let Ok(k) = std::str::from_utf8(lo)
                    && let Some(path) = k.strip_prefix("observed/")
                {
                    paths.insert(path.to_string());
                }
            }
        }
    }
    Ok(paths.into_iter().collect())
}
