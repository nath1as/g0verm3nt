//! Append only, scoped event persistence for synthesis minds.

use super::{Event, Mind};
use aex::{Cut, FactIn, Order, Present, PropSet, Region, Trace};
use serde::{Deserialize, Serialize};
use std::ops::ControlFlow;

const KEY_PREFIX: &[u8] = b"aessence/synthesis/journal/v1/";
const PROP_EVENT: &[u8] = b"event";
const FORMAT_VERSION: u8 = 1;
const MAX_SCOPE_BYTES: usize = 128;
const MAX_EVENT_BYTES: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    scope: String,
    revision: u64,
    event: Event,
}

/// A durable event journal. Events are validated before they are appended.
pub struct Journal<T: Trace> {
    present: Present<T>,
    scope: String,
    key: Vec<u8>,
    mind: Mind,
}

fn scope_key(scope: &str) -> Result<Vec<u8>, String> {
    let bytes = scope.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SCOPE_BYTES {
        return Err("synthesis scope must contain 1..=128 UTF-8 bytes".into());
    }
    let len = u16::try_from(bytes.len()).map_err(|_| "synthesis scope is too large")?;
    let mut key = Vec::with_capacity(KEY_PREFIX.len() + 2 + bytes.len());
    key.extend_from_slice(KEY_PREFIX);
    key.extend_from_slice(&len.to_be_bytes());
    key.extend_from_slice(bytes);
    Ok(key)
}

impl<T: Trace> Journal<T> {
    /// Open a scope and replay its complete ordered event history.
    pub fn open(present: Present<T>, scope: &str) -> Result<Self, String> {
        let key = scope_key(scope)?;
        let mut mind = Mind::default();
        let Some(cut) = Cut::single(PropSet::only(&[PROP_EVENT]), Region::prefix(&key)) else {
            return Err("could not construct synthesis journal query".into());
        };
        let extent = present.present().within(&cut);
        let mut replay_error = None;
        present
            .trace()
            .scan(&extent, Order::TimeAsc, &mut |row| {
                let result = (|| {
                    if row.len > MAX_EVENT_BYTES as u64 {
                        return Err("journal event exceeds 64 KiB".to_string());
                    }
                    let bytes = present
                        .trace()
                        .value_at(row.loc, row.len)
                        .map(|value| value.into_owned())
                        .map_err(|error| format!("read journal event: {error:?}"))?;
                    let envelope: Envelope = serde_json::from_slice(&bytes)
                        .map_err(|error| format!("corrupt synthesis journal event: {error}"))?;
                    if envelope.version != FORMAT_VERSION {
                        return Err(format!(
                            "stale synthesis journal version {}",
                            envelope.version
                        ));
                    }
                    if envelope.scope != scope {
                        return Err("journal event belongs to a different scope".into());
                    }
                    let next = mind
                        .revision()
                        .checked_add(1)
                        .ok_or_else(|| "journal revision overflow".to_string())?;
                    if row.key.strip_prefix(key.as_slice())
                        != Some(envelope.revision.to_be_bytes().as_slice())
                    {
                        return Err("journal event key disagrees with revision".into());
                    }
                    if envelope.revision != next {
                        return Err(format!(
                            "journal revision gap: expected {next}, found {}",
                            envelope.revision
                        ));
                    }
                    mind.apply(envelope.event)
                        .map_err(|error| format!("invalid journal event: {error}"))?;
                    if mind.revision() != envelope.revision {
                        return Err("journal event revision does not match applied state".into());
                    }
                    Ok(())
                })();
                match result {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(error) => {
                        replay_error = Some(error);
                        ControlFlow::Break(())
                    }
                }
            })
            .map_err(|error| format!("scan synthesis journal: {error:?}"))?;
        if let Some(error) = replay_error {
            return Err(error);
        }
        Ok(Self {
            present,
            scope: scope.to_owned(),
            key,
            mind,
        })
    }

    pub fn mind(&self) -> &Mind {
        &self.mind
    }

    /// Validate and append one event, updating the in-memory mind only on success.
    pub fn submit(&mut self, event: Event) -> Result<(), String> {
        let mut candidate = self.mind.clone();
        candidate
            .apply(event.clone())
            .map_err(|error| format!("invalid synthesis event: {error}"))?;
        let expected = self
            .mind
            .revision()
            .checked_add(1)
            .ok_or_else(|| "journal revision overflow".to_string())?;
        if candidate.revision() != expected {
            return Err("synthesis event did not advance exactly one revision".into());
        }
        let envelope = Envelope {
            version: FORMAT_VERSION,
            scope: self.scope.clone(),
            revision: expected,
            event,
        };
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|error| format!("serialize synthesis event: {error}"))?;
        if bytes.len() > MAX_EVENT_BYTES {
            return Err("synthesis journal event exceeds 64 KiB".into());
        }
        // Present retains the current value at each key. Give every
        // revision a distinct point under the length-prefixed scope.
        let mut key = self.key.clone();
        key.extend_from_slice(&expected.to_be_bytes());
        self.present
            .arise_in_place(&[FactIn {
                key: &key,
                prop: PROP_EVENT,
                value: &bytes,
            }])
            .map_err(|error| format!("append synthesis event: {error:?}"))?;
        self.mind = candidate;
        Ok(())
    }

    pub fn into_present(self) -> Present<T> {
        self.present
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aex::{aex_trace::mem::MemTrace, HistoryId};

    fn new_present() -> Present<MemTrace> {
        Present::open(MemTrace::new(HistoryId([0x53; 32]))).unwrap()
    }

    #[test]
    fn scoped_histories_replay_independently() {
        let mut first = Journal::open(new_present(), "first").unwrap();
        first.submit(Event::Begin { id: 8, budget: 4 }).unwrap();
        let present = first.into_present();
        let first = Journal::open(present, "first").unwrap();
        assert_eq!(first.mind().revision(), 1);
        let present = first.into_present();
        let second = Journal::open(present, "second").unwrap();
        assert_eq!(second.mind().revision(), 0);
        assert!(Journal::open(second.into_present(), "").is_err());
    }

    #[test]
    fn malformed_or_gapped_history_is_rejected() {
        let mut journal = Journal::open(new_present(), "broken").unwrap();
        journal.submit(Event::Begin { id: 8, budget: 4 }).unwrap();
        let present = journal.into_present();
        let mut key = scope_key("broken").unwrap();
        key.extend_from_slice(&3u64.to_be_bytes());
        let bytes = serde_json::to_vec(&Envelope {
            version: FORMAT_VERSION,
            scope: "broken".into(),
            revision: 3,
            event: Event::Begin { id: 9, budget: 4 },
        })
        .unwrap();
        let mut present = present;
        present
            .arise_in_place(&[FactIn {
                key: &key,
                prop: PROP_EVENT,
                value: &bytes,
            }])
            .unwrap();
        assert!(Journal::open(present, "broken").is_err());

        let mut present = new_present();
        present
            .arise_in_place(&[FactIn {
                key: &key,
                prop: PROP_EVENT,
                value: b"{",
            }])
            .unwrap();
        assert!(Journal::open(present, "broken").is_err());
    }

    #[test]
    fn rejected_event_does_not_change_the_journal() {
        let mut journal = Journal::open(new_present(), "atomic").unwrap();
        let bad = Event::Answer {
            revision: 99,
            input: 0,
            value: true,
        };
        assert!(journal.submit(bad).is_err());
        assert_eq!(journal.mind().revision(), 0);
    }

    #[test]
    fn grounded_terms_replay_by_scope_and_retract_ambiguity() {
        let mut journal = Journal::open(new_present(), "terms-a").unwrap();
        journal
            .submit(Event::Define {
                term: "bank".into(),
                meaning: "river edge".into(),
                ground: "A bank can mean a river edge.".into(),
                source: Some("local note".into()),
            })
            .unwrap();
        journal
            .submit(Event::Define {
                term: "BANK".into(),
                meaning: "financial institution".into(),
                ground: "A bank can mean a financial institution.".into(),
                source: None,
            })
            .unwrap();
        assert_eq!(journal.mind().meanings("Bank").len(), 2);
        assert!(journal.mind().resolve("bank").is_none());
        let present = journal.into_present();
        let mut replayed = Journal::open(present, "terms-a").unwrap();
        assert_eq!(replayed.mind().terms().len(), 2);
        assert_eq!(
            Journal::open(replayed.into_present(), "terms-b")
                .unwrap()
                .mind()
                .terms()
                .len(),
            0
        );
        replayed = Journal::open(new_present(), "terms-c").unwrap();
        replayed
            .submit(Event::Define {
                term: "bank".into(),
                meaning: "river edge".into(),
                ground: "A bank can mean a river edge.".into(),
                source: None,
            })
            .unwrap();
        replayed
            .submit(Event::Define {
                term: "bank".into(),
                meaning: "financial institution".into(),
                ground: "A bank can mean a financial institution.".into(),
                source: None,
            })
            .unwrap();
        let id = replayed.mind().terms()[0].id;
        replayed.submit(Event::Forget { id }).unwrap();
        assert_eq!(
            replayed.mind().resolve("BANK").unwrap().meaning,
            "financial institution"
        );
    }

    #[test]
    fn grounded_terms_reject_unquoted_or_unclean_text_and_stay_out_of_switch_evidence() {
        let mut journal = Journal::open(new_present(), "terms-validation").unwrap();
        let invalid = [
            ("term", "meaning", "no matching quotes", None),
            ("term", "not here", "term appears here", None),
            ("term", "meaning", "term meaning\n", None),
            (" term", "meaning", "term meaning", None),
            ("<|term", "meaning", "<|term meaning", None),
        ];
        for (term, meaning, ground, source) in invalid {
            assert!(journal
                .submit(Event::Define {
                    term: term.into(),
                    meaning: meaning.into(),
                    ground: ground.into(),
                    source: source.map(str::to_owned),
                })
                .is_err());
        }
        journal
            .submit(Event::Define {
                term: "term".into(),
                meaning: "meaning".into(),
                ground: "term means meaning".into(),
                source: None,
            })
            .unwrap();
        assert_eq!(journal.mind().terms().len(), 1);
        assert!(journal.mind().definitions().is_empty());
        assert!(journal.mind().evidence(1).is_none());
    }
}
