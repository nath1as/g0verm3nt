//! The two kinds of store behind one type: a local directory (`Store<StdDir>`) and a homed store
//! (`HomeStore<DynHome, StdDir>`, cache in a local directory, truth in a `Home`). Nothing outside
//! this crate knows which one is open: [`Handle`] is a `Trace` either way, and [`Backing`] opens
//! them.

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::sync::Arc;

use cnt::cnt_core as aex_core;
use cnt::cnt_trace as aex_trace;

use aex_core::{
    Entry, Error as AexError, Extent, Hash32, HistoryId, Order, PropSet, Region, Result, RowRef,
    Sig, Time, Trace, TraceRead, ValueLoc,
};
use aex_trace::file::Durability;
use aex_trace::home::{Budget, Conflict, Home, HomeStore, Homed, Tag};
use aex_trace::io::Dir;
use aex_trace::io::std::StdDir;
use aex_trace::store::{Store, Stored};

/// Properties kept as deltas against similar values (storage compression only).
const SIMILAR_PROPS: [&[u8]; 2] = [b"text", b"summary"];
/// Properties kept compressed.
const COMPRESSED_PROPS: [&[u8]; 2] = [b"json", b"raw"];

/// Any [`Home`] (S3, in-memory, fault-injecting) behind one concrete type, so that the adapter
/// has one homed store type whatever the driver.
#[derive(Clone)]
pub struct DynHome(Arc<dyn Home + Send + Sync>);

impl DynHome {
    pub fn new<H: Home + Send + Sync + 'static>(home: H) -> Self {
        DynHome(Arc::new(home))
    }
}

impl Home for DynHome {
    fn get_range(&self, name: &str, off: u64, len: u64) -> Result<Vec<u8>> {
        self.0.get_range(name, off, len)
    }
    fn put_once(&self, name: &str, bytes: &[u8]) -> Result<()> {
        self.0.put_once(name, bytes)
    }
    fn head(&self) -> Result<Option<(Vec<u8>, Tag)>> {
        self.0.head()
    }
    fn commit_head(
        &self,
        bytes: &[u8],
        expect: Option<&Tag>,
    ) -> Result<core::result::Result<Tag, Conflict>> {
        self.0.commit_head(bytes, expect)
    }
    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.0.list(prefix)
    }
    fn delete(&self, name: &str) -> Result<()> {
        self.0.delete(name)
    }
}

pub(crate) type HStore = HomeStore<DynHome, StdDir>;
type HHistory = Homed<DynHome, StdDir>;

/// An open writer of one History, of either kind of store.
pub(crate) enum Handle {
    Local(Box<LocalHandle>),
    Homed(Box<HomedHandle>),
}

pub(crate) struct LocalHandle {
    stored: Stored<StdDir>,
    in_batch: bool,
}

pub(crate) struct HomedHandle {
    h: HHistory,
    /// The storage options are applied once the History has files (`Homed` has no pre-write
    /// option API: `with_trace` is `None` until the first change).
    options_applied: bool,
}

impl HomedHandle {
    fn apply_options(&mut self) {
        if self.options_applied {
            return;
        }
        let done = self.h.with_trace(|t| {
            let similar = t.similar().clone();
            let compressed = t.compressed().clone();
            for prop in SIMILAR_PROPS {
                if !similar.contains(prop) {
                    t.set_similar(prop, true);
                }
            }
            for prop in COMPRESSED_PROPS {
                if !compressed.contains(prop) {
                    t.set_compressed(prop, true);
                }
            }
        });
        if matches!(done, Ok(Some(()))) {
            self.options_applied = true;
        }
    }
}

impl Handle {
    /// Applies the storage policies of the adapter to a fresh writer. `sync_on_write` selects
    /// `EveryChange` or `Os` for a local History; a homed one takes `durability` (its commit
    /// policy at the home).
    pub(crate) fn configure(&mut self, sync_on_write: bool, durability: Durability) {
        match self {
            Handle::Local(l) => {
                let stored = &mut l.stored;
                let (similar, compressed, mapped) = match stored.trace() {
                    Some(ft) => (
                        ft.similar().clone(),
                        ft.compressed().clone(),
                        ft.mapping_enabled(),
                    ),
                    None => Default::default(),
                };
                for prop in SIMILAR_PROPS {
                    if !similar.contains(prop) {
                        stored.set_similar(prop, true);
                    }
                }
                for prop in COMPRESSED_PROPS {
                    if !compressed.contains(prop) {
                        stored.set_compressed(prop, true);
                    }
                }
                stored.set_durability(if sync_on_write {
                    Durability::EveryChange
                } else {
                    Durability::Os
                });
                if !mapped {
                    let _ = stored.enable_mapping();
                }
            }
            Handle::Homed(h) => {
                if h.h.durability() != durability {
                    let _ = h.h.set_durability(durability);
                }
                h.apply_options();
            }
        }
    }

    /// Starts a group commit on a local History (one sync at [`Handle::end_batch`] instead of
    /// one per change). A homed History has its own commit policy, so nothing is done.
    pub(crate) fn begin_batch(&mut self) {
        if let Handle::Local(l) = self
            && !l.in_batch
        {
            l.stored.begin_batch();
            l.in_batch = true;
        }
    }

    pub(crate) fn end_batch(&mut self) -> Result<()> {
        if let Handle::Local(l) = self
            && l.in_batch
        {
            l.in_batch = false;
            return l.stored.commit_batch();
        }
        Ok(())
    }

    pub(crate) fn is_homed(&self) -> bool {
        matches!(self, Handle::Homed(_))
    }

    /// Makes what was written durable by this History's own means: a sync for a local one (unless
    /// a group commit is open), nothing for a homed one (its durability setting commits, and the
    /// daemon's `flush` acknowledges).
    pub(crate) fn sync_local(&mut self) -> Result<()> {
        match self {
            Handle::Local(l) if !l.in_batch => l.stored.sync(),
            _ => Ok(()),
        }
    }
}

macro_rules! delegate {
    ($self:ident, $m:ident ( $($a:expr),* )) => {
        match $self {
            Handle::Local(l) => l.stored.$m($($a),*),
            Handle::Homed(h) => h.h.$m($($a),*),
        }
    };
}

impl TraceRead for Handle {
    fn id(&self) -> HistoryId {
        delegate!(self, id())
    }
    fn len(&self) -> Time {
        delegate!(self, len())
    }
    fn floor(&self) -> Time {
        delegate!(self, floor())
    }
    fn entry(&self, t: Time) -> Result<Entry> {
        delegate!(self, entry(t))
    }
    fn digest(&self, t: Time) -> Result<Hash32> {
        delegate!(self, digest(t))
    }
    fn present_at(&self, t: Time) -> Result<Extent> {
        delegate!(self, present_at(t))
    }
    fn pruned(&self) -> &Extent {
        delegate!(self, pruned())
    }
    fn scan(
        &self,
        extent: &Extent,
        order: Order,
        visit: &mut dyn FnMut(&RowRef<'_>) -> ControlFlow<()>,
    ) -> Result<()> {
        delegate!(self, scan(extent, order, visit))
    }
    fn value_at<'a>(&'a self, loc: ValueLoc, len: u64) -> Result<Cow<'a, [u8]>> {
        delegate!(self, value_at(loc, len))
    }
    fn value<'a>(&'a self, time: Time, key: &[u8], prop: &[u8]) -> Result<Cow<'a, [u8]>> {
        delegate!(self, value(time, key, prop))
    }
    fn latest(
        &self,
        within: &Extent,
        region: &Region,
        props: &PropSet,
        visit: &mut dyn FnMut(&RowRef<'_>) -> ControlFlow<()>,
    ) -> Result<()> {
        delegate!(self, latest(within, region, props, visit))
    }
    fn origin(&self, t: Time) -> Result<Option<aex_core::Origin>> {
        delegate!(self, origin(t))
    }
    fn arises(
        &self,
        span: aex_core::TimeSpan,
        ops: &aex_core::OpSet,
        arg: Option<&[u8]>,
        visit: &mut dyn FnMut(Time, Option<&aex_core::Origin>) -> ControlFlow<()>,
    ) -> Result<()> {
        delegate!(self, arises(span, ops, arg, visit))
    }
}

impl Handle {
    fn after_change<R>(&mut self, r: Result<R>) -> Result<R> {
        if r.is_ok()
            && let Handle::Homed(h) = self
        {
            h.apply_options();
        }
        r
    }
}

impl Trace for Handle {
    fn append(&mut self, sig: Sig, values: &[&[u8]]) -> Result<(Time, Hash32)> {
        let r = delegate!(self, append(sig, values));
        self.after_change(r)
    }
    fn append_hashed(&mut self, sig: Sig, values: &[&[u8]]) -> Result<(Time, Hash32)> {
        let r = delegate!(self, append_hashed(sig, values));
        self.after_change(r)
    }
    fn append_unkept(&mut self, sig: Sig, values: &[&[u8]]) -> Result<(Time, Hash32)> {
        let r = delegate!(self, append_unkept(sig, values));
        self.after_change(r)
    }
    fn begin_value(&mut self) -> Result<()> {
        delegate!(self, begin_value())
    }
    fn write_value(&mut self, piece: &[u8]) -> Result<()> {
        delegate!(self, write_value(piece))
    }
    fn append_pieces(&mut self, key: &[u8], prop: &[u8]) -> Result<(Time, Hash32)> {
        let r = delegate!(self, append_pieces(key, prop));
        self.after_change(r)
    }
    fn prune(&mut self, extent: &Extent) -> Result<u64> {
        delegate!(self, prune(extent))
    }
    fn restore(&mut self, time: Time, key: &[u8], prop: &[u8], value: &[u8]) -> Result<()> {
        delegate!(self, restore(time, key, prop, value))
    }
    fn truncate(&mut self, upto: Time) -> Result<()> {
        delegate!(self, truncate(upto))
    }
    /// A local History is synced. A homed one is not committed here: `sync` of a homed History
    /// is the store-wide `flush`, which the adapter calls once (see `Backing::flush`), never per
    /// write.
    fn sync(&mut self) -> Result<()> {
        match self {
            Handle::Local(l) => l.stored.sync(),
            Handle::Homed(_) => Ok(()),
        }
    }
}

/// The store itself, of either kind.
#[derive(Clone)]
pub(crate) enum Backing {
    Local(Store<StdDir>),
    Homed(HStore),
}

impl Backing {
    pub(crate) fn open_local(dir: StdDir) -> Result<Self> {
        Store::open(dir).map(Backing::Local)
    }

    pub(crate) fn open_homed(home: DynHome, cache: StdDir, budget_bytes: Option<u64>) -> Result<Self> {
        Store::open_homed(home, cache, Budget { bytes: budget_bytes }).map(Backing::Homed)
    }

    pub(crate) fn is_homed(&self) -> bool {
        matches!(self, Backing::Homed(_))
    }

    pub(crate) fn writer(&self, id: HistoryId, name: &str) -> Result<Handle> {
        match self {
            Backing::Local(s) => Ok(Handle::Local(Box::new(LocalHandle {
                stored: s.writer(id, Some(name))?,
                in_batch: false,
            }))),
            Backing::Homed(s) => Ok(Handle::Homed(Box::new(HomedHandle {
                h: s.writer(id)?,
                options_applied: false,
            }))),
        }
    }

    pub(crate) fn histories(&self) -> Result<Vec<HistoryId>> {
        match self {
            Backing::Local(s) => s.histories(),
            Backing::Homed(s) => s.histories(),
        }
    }

    /// Local: syncs the store directory. Homed: commits every change so far and returns only
    /// once a head naming them is in the home (acknowledged).
    pub(crate) fn sync_store(&self) -> Result<()> {
        match self {
            Backing::Local(s) => s.dir().sync(),
            Backing::Homed(s) => s.flush(),
        }
    }

    pub(crate) fn fenced(&self) -> Option<u64> {
        match self {
            Backing::Local(_) => None,
            Backing::Homed(s) => s.fenced(),
        }
    }

    pub(crate) fn homed(&self) -> Option<&HStore> {
        match self {
            Backing::Homed(s) => Some(s),
            Backing::Local(_) => None,
        }
    }
}

/// Whether `e` says another instance took the home.
pub(crate) fn fenced_at(e: &AexError) -> Option<u64> {
    match e {
        AexError::Fenced { at } => Some(*at),
        _ => None,
    }
}
