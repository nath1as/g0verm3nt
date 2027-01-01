//! Ephemeral membership of opaque observation digests. The caller supplies
//! separate keys for the two possible values and owns expiry and isolation.
use aex::{Alone, FactIn, HistoryId, Present, aex_trace::mem::MemTrace};

const ACCEPTED: &[u8] = b"accepted/v1";

pub struct History(Present<MemTrace>);

impl History {
    pub fn new(scope: [u8; 32]) -> Result<Self, String> {
        Present::open(MemTrace::new(HistoryId(scope)))
            .map(Self)
            .map_err(|e| format!("{e:?}"))
    }

    pub fn lookup(&self, keys: &[[u8; 32]; 2]) -> Result<Option<bool>, String> {
        let has = |key: &[u8; 32]| {
            self.0
                .value_now(key, ACCEPTED, &Alone)
                .map(|v| v.is_some())
                .map_err(|e| format!("{e:?}"))
        };
        match (has(&keys[0])?, has(&keys[1])?) {
            (false, false) => Ok(None),
            (true, false) => Ok(Some(false)),
            (false, true) => Ok(Some(true)),
            (true, true) => Err("inconsistent observation".into()),
        }
    }

    pub fn accept(&mut self, keys: &[[u8; 32]]) -> Result<(), String> {
        if keys.is_empty() {
            return Ok(());
        }
        let facts: Vec<_> = keys
            .iter()
            .map(|key| FactIn {
                key,
                prop: ACCEPTED,
                value: b"1",
            })
            .collect();
        self.0.arise(&facts).map_err(|e| format!("{e:?}"))?;
        Ok(())
    }
}

#[test]
fn separate_values_and_histories() {
    let mut h = History::new([1; 32]).unwrap();
    let pair = [[2; 32], [3; 32]];
    assert_eq!(h.lookup(&pair).unwrap(), None);
    h.accept(&[pair[0], [4; 32]]).unwrap();
    assert_eq!(h.lookup(&pair).unwrap(), Some(false));
    assert_eq!(History::new([5; 32]).unwrap().lookup(&pair).unwrap(), None);
    h.accept(&[pair[1]]).unwrap();
    assert!(h.lookup(&pair).is_err());
}
