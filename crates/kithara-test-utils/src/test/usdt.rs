use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering, fence},
    },
    thread::{self, ThreadId},
};

use kithara_platform::{
    sync::{Arc, Notify},
    time::{WallInstant, timeout},
};
use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{
    filter::filter_fn,
    layer::{Context, Layer},
    registry::LookupSpan,
};

mod consts {
    /// Payload fields one probe firing can carry: the USDT provider's six `u64`
    /// arguments minus the operation id.
    pub(super) const MAX_FIELDS: usize = 5;
    pub(super) const CHUNK_LEN: usize = 1024;
    pub(super) const CALLSITE_CACHE_LEN: usize = 64;
    pub(super) const BATCH_SIZE: usize = 64;
    pub(super) const GATE_HEADROOM: usize = 16_384;
    pub(super) const MODE_FAST: u8 = 0;
    pub(super) const MODE_CAP_GATE: u8 = 1;
    pub(super) const MODE_CLOSED: u8 = 2;
}

/// Firings of one probe a scope's history holds. Past it that probe stops
/// entering the history and every reader of it fails, so a hot probe can
/// neither swell the process nor hand a census a silently truncated history,
/// while the other probes keep recording. The latest firing of each probe
/// stays readable either way. The history is bounded by this cap times the
/// probe call sites the process compiled.
pub const MAX_EVENTS: usize = 1 << 19;

/// One recorded firing. Every string is `'static`, so recording a firing
/// allocates nothing beyond the history itself.
#[derive(Clone, Copy, Debug)]
pub struct ProbeEvent {
    pub probe: &'static str,
    pub target: &'static str,
    /// Source file of the product function the probe is attached to.
    pub file: Option<&'static str>,
    /// Source line of that function.
    pub line: Option<u32>,
    /// Thread the probe fired on.
    pub thread: ThreadId,
    /// Real monotonic time at observer entry, before recorder lock contention.
    pub wall_time: WallInstant,
    fields: [(&'static str, u64); consts::MAX_FIELDS],
    len: usize,
}

impl ProbeEvent {
    #[must_use]
    pub fn field(&self, name: &str) -> Option<u64> {
        self.fields[..self.len]
            .iter()
            .find_map(|(key, value)| (*key == name).then_some(*value))
    }

    /// Every payload field this firing carried, in the order the probe named them.
    pub fn fields(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        self.fields[..self.len].iter().copied()
    }
}

#[derive(Clone, Copy)]
struct RecordedEvent {
    seq: u64,
    event: ProbeEvent,
}

#[derive(Default)]
struct ChunkedEvents {
    chunks: Vec<Vec<RecordedEvent>>,
    tail: Vec<RecordedEvent>,
}

impl ChunkedEvents {
    fn push(&mut self, item: RecordedEvent) {
        if self.tail.len() == consts::CHUNK_LEN {
            let full = std::mem::replace(&mut self.tail, Vec::with_capacity(consts::CHUNK_LEN));
            self.chunks.push(full);
        }
        self.tail.push(item);
    }

    fn clear_and_free(&mut self) {
        self.chunks = Vec::new();
        self.tail = Vec::new();
    }

    fn iter_matching<'a>(&'a self, probe_filter: Option<&'a str>) -> ChunkIter<'a> {
        ChunkIter {
            chunks: &self.chunks,
            tail: &self.tail,
            chunk_idx: 0,
            elem_idx: 0,
            probe_filter,
        }
    }
}

struct ChunkIter<'a> {
    chunks: &'a [Vec<RecordedEvent>],
    tail: &'a [RecordedEvent],
    chunk_idx: usize,
    elem_idx: usize,
    probe_filter: Option<&'a str>,
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = &'a RecordedEvent;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let slice = if self.chunk_idx < self.chunks.len() {
                self.chunks[self.chunk_idx].as_slice()
            } else if self.chunk_idx == self.chunks.len() {
                self.tail
            } else {
                return None;
            };
            if self.elem_idx >= slice.len() {
                self.chunk_idx += 1;
                self.elem_idx = 0;
                continue;
            }
            let item = &slice[self.elem_idx];
            self.elem_idx += 1;
            if self
                .probe_filter
                .is_none_or(|probe| item.event.probe == probe)
            {
                return Some(item);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct LocalTally {
    present: bool,
    latest: Option<ProbeEvent>,
    last_seq: u64,
    first_seq: u64,
    fired: usize,
    batch: usize,
}

impl LocalTally {
    const EMPTY: Self = Self {
        present: false,
        latest: None,
        last_seq: 0,
        first_seq: 0,
        fired: 0,
        batch: 0,
    };

    fn observe(&mut self, seq: u64, event: ProbeEvent) {
        if !self.present {
            self.present = true;
            self.first_seq = seq;
            self.last_seq = seq;
            self.latest = Some(event);
            return;
        }
        if seq < self.first_seq {
            self.first_seq = seq;
        }
        if self.latest.is_none() || seq >= self.last_seq {
            self.last_seq = seq;
            self.latest = Some(event);
        }
    }
}

#[derive(Default)]
struct LaneData {
    epoch: u64,
    events: ChunkedEvents,
    tallies: Vec<LocalTally>,
}

impl LaneData {
    fn reset(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.events.clear_and_free();
        self.tallies = Vec::new();
    }

    fn reset_if_needed(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.reset(epoch);
        }
    }

    fn tally_mut(&mut self, probe_id: usize) -> &mut LocalTally {
        if probe_id >= self.tallies.len() {
            self.tallies.resize(probe_id + 1, LocalTally::EMPTY);
        }
        &mut self.tallies[probe_id]
    }
}

struct ThreadLane {
    data: Mutex<LaneData>,
}

impl ThreadLane {
    fn new() -> Self {
        Self {
            data: Mutex::new(LaneData::default()),
        }
    }
}

struct CapState {
    epoch: u64,
    exact_fired: usize,
}

struct ProbeSlot {
    name: &'static str,
    mode: AtomicU8,
    approx_fired: AtomicUsize,
    cap: Mutex<CapState>,
}

impl ProbeSlot {
    fn new(name: &'static str) -> &'static Self {
        Box::leak(Box::new(Self {
            name,
            mode: AtomicU8::new(consts::MODE_FAST),
            approx_fired: AtomicUsize::new(0),
            cap: Mutex::new(CapState {
                epoch: 0,
                exact_fired: 0,
            }),
        }))
    }

    fn reset(&self, epoch: u64) {
        let mut cap = lock(&self.cap);
        cap.epoch = epoch;
        cap.exact_fired = 0;
        drop(cap);
        self.approx_fired.store(0, Ordering::Relaxed);
        self.mode.store(consts::MODE_FAST, Ordering::Relaxed);
    }

    fn enter_cap_gate(&self, epoch: u64, probe_id: usize) {
        let mut cap = lock(&self.cap);
        if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch
            || self.mode.load(Ordering::Acquire) != consts::MODE_FAST
        {
            return;
        }
        // Publish CapGate before touching live lanes so lock handoff drains
        // any concurrent fast-path writer before exact_fired is computed.
        self.mode.store(consts::MODE_CAP_GATE, Ordering::Release);
        let reg = lock(&REGISTRY);
        let mut total = reg
            .archived_tallies
            .get(probe_id)
            .filter(|tally| tally.present)
            .map_or(0, |tally| tally.fired);
        for lane in &reg.live {
            let data = lock(&lane.data);
            if data.epoch == epoch
                && let Some(tally) = data.tallies.get(probe_id)
                && tally.present
            {
                total = total.saturating_add(tally.fired);
            }
        }
        drop(reg);
        cap.epoch = epoch;
        cap.exact_fired = total;
        drop(cap);
        if total >= MAX_EVENTS {
            self.mode.store(consts::MODE_CLOSED, Ordering::Release);
        }
    }
}

struct Catalog {
    slots: Vec<&'static ProbeSlot>,
    by_name: BTreeMap<&'static str, usize>,
}

impl Catalog {
    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            by_name: BTreeMap::new(),
        }
    }

    fn register_static(&mut self, name: &'static str) -> (usize, &'static ProbeSlot) {
        if let Some(&id) = self.by_name.get(name) {
            return (id, self.slots[id]);
        }
        let id = self.slots.len();
        let slot = ProbeSlot::new(name);
        self.slots.push(slot);
        self.by_name.insert(name, id);
        (id, slot)
    }

    fn intern(&mut self, name: &str) -> (usize, &'static ProbeSlot) {
        if let Some(&id) = self.by_name.get(name) {
            return (id, self.slots[id]);
        }
        let leaked: &'static str = Box::leak(name.into());
        self.register_static(leaked)
    }

    fn lookup(&self, name: &str) -> Option<(usize, &'static ProbeSlot)> {
        self.by_name.get(name).map(|&id| (id, self.slots[id]))
    }

    fn reset_slots(&self, epoch: u64) {
        for slot in &self.slots {
            slot.reset(epoch);
        }
    }
}

struct LaneRegistry {
    live: Vec<Arc<ThreadLane>>,
    archived_streams: Vec<ChunkedEvents>,
    archived_tallies: Vec<LocalTally>,
}

impl LaneRegistry {
    const fn new() -> Self {
        Self {
            live: Vec::new(),
            archived_streams: Vec::new(),
            archived_tallies: Vec::new(),
        }
    }

    fn clear(&mut self, epoch: u64) {
        self.archived_streams = Vec::new();
        self.archived_tallies = Vec::new();
        for lane in &self.live {
            lock(&lane.data).reset(epoch);
        }
    }

    fn archive_tally(&mut self, probe_id: usize, tally: &LocalTally) {
        if probe_id >= self.archived_tallies.len() {
            self.archived_tallies
                .resize(probe_id + 1, LocalTally::EMPTY);
        }
        let acc = &mut self.archived_tallies[probe_id];
        if let Some(event) = tally.latest {
            acc.observe(tally.last_seq, event);
        }
        if tally.present {
            if !acc.present {
                acc.present = true;
                acc.first_seq = tally.first_seq;
            } else if tally.first_seq < acc.first_seq {
                acc.first_seq = tally.first_seq;
            }
            acc.fired = acc.fired.saturating_add(tally.fired);
        }
    }

    fn archive_lane(&mut self, lane: &Arc<ThreadLane>) {
        self.live.retain(|entry| !Arc::ptr_eq(entry, lane));
        let mut data = lock(&lane.data);
        let active = ACTIVE_EPOCH.load(Ordering::Acquire);
        if active != 0 && data.epoch == active {
            let events = std::mem::take(&mut data.events);
            if !events.chunks.is_empty() || !events.tail.is_empty() {
                self.archived_streams.push(events);
            }
            let tallies = std::mem::take(&mut data.tallies);
            for (probe_id, tally) in tallies.iter().enumerate() {
                if tally.present {
                    self.archive_tally(probe_id, tally);
                }
            }
        }
        data.reset(0);
    }
}

struct TlsLane {
    thread_id: ThreadId,
    lane: Arc<ThreadLane>,
    registered: bool,
    callsites: [Option<(usize, usize, &'static ProbeSlot)>; consts::CALLSITE_CACHE_LEN],
    extra_callsites: Vec<(usize, usize, &'static ProbeSlot)>,
    dyn_names: Vec<(&'static str, usize, &'static ProbeSlot)>,
}

impl TlsLane {
    fn new() -> Self {
        Self {
            thread_id: thread::current().id(),
            lane: Arc::new(ThreadLane::new()),
            registered: false,
            callsites: [None; consts::CALLSITE_CACHE_LEN],
            extra_callsites: Vec::new(),
            dyn_names: Vec::new(),
        }
    }

    fn ensure_registered(&mut self) -> Arc<ThreadLane> {
        if !self.registered {
            lock(&REGISTRY).live.push(Arc::clone(&self.lane));
            self.registered = true;
        }
        Arc::clone(&self.lane)
    }

    fn resolve_static(&mut self, addr: usize, name: &'static str) -> (usize, &'static ProbeSlot) {
        let bucket = (addr >> 4) & (consts::CALLSITE_CACHE_LEN - 1);
        if let Some((cached_addr, id, slot)) = self.callsites[bucket]
            && cached_addr == addr
        {
            return (id, slot);
        }
        if let Some(&(_, id, slot)) = self
            .extra_callsites
            .iter()
            .find(|(cached, ..)| *cached == addr)
        {
            return (id, slot);
        }
        let (id, slot) = lock(&CATALOG).register_static(name);
        if self.callsites[bucket].is_none() {
            self.callsites[bucket] = Some((addr, id, slot));
        } else {
            self.extra_callsites.push((addr, id, slot));
        }
        (id, slot)
    }

    fn resolve_dynamic(&mut self, name: &str) -> (usize, &'static ProbeSlot) {
        if let Some(&(_, id, slot)) = self.dyn_names.iter().find(|(cached, ..)| *cached == name) {
            return (id, slot);
        }
        let (id, slot) = lock(&CATALOG).intern(name);
        self.dyn_names.push((slot.name, id, slot));
        (id, slot)
    }
}

impl Drop for TlsLane {
    fn drop(&mut self) {
        if self.registered {
            lock(&REGISTRY).archive_lane(&self.lane);
        }
    }
}

thread_local! {
    static TLS_LANE: RefCell<TlsLane> = RefCell::new(TlsLane::new());
}

static CATALOG: Mutex<Catalog> = Mutex::new(Catalog::new());
static REGISTRY: Mutex<LaneRegistry> = Mutex::new(LaneRegistry::new());
static SCOPE: Mutex<()> = Mutex::new(());
static NESTING: Mutex<Option<(ThreadId, Arc<Notify>)>> = Mutex::new(None);
static WAIT_NOTIFY: Mutex<Option<Arc<Notify>>> = Mutex::new(None);
static ACTIVE_EPOCH: AtomicU64 = AtomicU64::new(0);
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
static WAITING: AtomicUsize = AtomicUsize::new(0);
static LAST_THREAD_DROPPED_WARNING: AtomicBool = AtomicBool::new(false);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Scope {
    recorded: Arc<Notify>,
    /// Held by the outermost scope on the recording thread; a nested scope
    /// carries `None` and leaves the serialisation to the one that opened it.
    /// Which of the two this is decides what dropping it does.
    serial: Option<MutexGuard<'static, ()>>,
}

/// Records every probe firing until the scope drops.
///
/// The process keeps one recording, so a scope taken while this thread already
/// holds one joins it rather than starting a second: the history survives until
/// the outermost scope drops. Another thread waits for that drop.
///
/// A nested scope closes before the one it joined, which is what holding it in
/// a local or a nested value gives. Outliving that one leaves it reading a
/// recording the outer drop already closed.
#[must_use]
pub fn scope() -> Scope {
    let here = thread::current().id();
    {
        let nesting = lock(&NESTING);
        if let Some((owner, recorded)) = nesting.as_ref()
            && *owner == here
        {
            return Scope {
                recorded: Arc::clone(recorded),
                serial: None,
            };
        }
    }
    let serial = lock(&SCOPE);
    let recorded = Arc::new(Notify::default());
    let epoch = NEXT_EPOCH.fetch_add(1, Ordering::Relaxed);
    SEQUENCE.store(0, Ordering::Relaxed);
    WAITING.store(0, Ordering::Relaxed);
    lock(&CATALOG).reset_slots(epoch);
    lock(&REGISTRY).clear(epoch);
    *lock(&WAIT_NOTIFY) = Some(Arc::clone(&recorded));
    *lock(&NESTING) = Some((here, Arc::clone(&recorded)));
    ACTIVE_EPOCH.store(epoch, Ordering::Release);
    Scope {
        recorded,
        serial: Some(serial),
    }
}

struct MergedTally {
    latest: ProbeEvent,
    last_seq: u64,
    first_seq: u64,
    fired: usize,
}

impl MergedTally {
    fn overflowed(&self) -> bool {
        self.fired > MAX_EVENTS
    }
}

fn merge_tally_into(dst: &mut Vec<Option<MergedTally>>, probe_id: usize, tally: &LocalTally) {
    if !tally.present {
        return;
    }
    let Some(event) = tally.latest else {
        return;
    };
    if probe_id >= dst.len() {
        dst.resize_with(probe_id + 1, || None);
    }
    match &mut dst[probe_id] {
        Some(acc) => {
            if tally.first_seq < acc.first_seq {
                acc.first_seq = tally.first_seq;
            }
            if tally.last_seq >= acc.last_seq {
                acc.last_seq = tally.last_seq;
                acc.latest = event;
            }
            acc.fired = acc.fired.saturating_add(tally.fired);
        }
        slot => {
            *slot = Some(MergedTally {
                latest: event,
                last_seq: tally.last_seq,
                first_seq: tally.first_seq,
                fired: tally.fired,
            });
        }
    }
}

struct StreamCursor<'a> {
    head: &'a RecordedEvent,
    iter: ChunkIter<'a>,
}

impl PartialEq for StreamCursor<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.head.seq == other.head.seq
    }
}

impl Eq for StreamCursor<'_> {}

impl PartialOrd for StreamCursor<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StreamCursor<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.head.seq.cmp(&other.head.seq)
    }
}

fn merge_streams(streams: &[&ChunkedEvents], probe_filter: Option<&str>) -> Vec<ProbeEvent> {
    let mut heap = BinaryHeap::new();
    for stream in streams {
        let mut iter = stream.iter_matching(probe_filter);
        if let Some(head) = iter.next() {
            heap.push(Reverse(StreamCursor { head, iter }));
        }
    }
    if heap.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if heap.len() == 1
        && let Some(Reverse(single)) = heap.pop()
    {
        out.push(single.head.event);
        out.extend(single.iter.map(|item| item.event));
        return out;
    }
    while let Some(Reverse(mut cursor)) = heap.pop() {
        out.push(cursor.head.event);
        if let Some(next) = cursor.iter.next() {
            cursor.head = next;
            heap.push(Reverse(cursor));
        }
    }
    out
}

fn snapshot_all(probe_filter: Option<&str>) -> (Vec<ProbeEvent>, Vec<MergedTally>) {
    let epoch = ACTIVE_EPOCH.load(Ordering::Acquire);
    if epoch == 0 {
        return (Vec::new(), Vec::new());
    }
    let reg = lock(&REGISTRY);
    if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
        return (Vec::new(), Vec::new());
    }
    let mut live_guards = Vec::with_capacity(reg.live.len());
    for lane in &reg.live {
        live_guards.push(lock(&lane.data));
    }
    let mut tallies = Vec::new();
    for (probe_id, tally) in reg.archived_tallies.iter().enumerate() {
        merge_tally_into(&mut tallies, probe_id, tally);
    }
    let mut streams = Vec::with_capacity(reg.archived_streams.len() + live_guards.len());
    for stream in &reg.archived_streams {
        streams.push(stream);
    }
    for data in &live_guards {
        if data.epoch == epoch {
            for (probe_id, tally) in data.tallies.iter().enumerate() {
                merge_tally_into(&mut tallies, probe_id, tally);
            }
            streams.push(&data.events);
        }
    }
    let events = merge_streams(&streams, probe_filter);
    drop(live_guards);
    drop(reg);
    let mut merged = tallies.into_iter().flatten().collect::<Vec<_>>();
    merged.sort_unstable_by_key(|tally| tally.first_seq);
    (events, merged)
}

fn snapshot_probe_tally(probe: &str) -> Option<MergedTally> {
    let epoch = ACTIVE_EPOCH.load(Ordering::Acquire);
    if epoch == 0 {
        return None;
    }
    let (probe_id, _) = lock(&CATALOG).lookup(probe)?;
    let reg = lock(&REGISTRY);
    if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
        return None;
    }
    let mut dst = Vec::new();
    if let Some(tally) = reg.archived_tallies.get(probe_id) {
        merge_tally_into(&mut dst, probe_id, tally);
    }
    for lane in &reg.live {
        let data = lock(&lane.data);
        if data.epoch == epoch
            && let Some(tally) = data.tallies.get(probe_id)
        {
            merge_tally_into(&mut dst, probe_id, tally);
        }
    }
    drop(reg);
    dst.into_iter().flatten().next()
}

/// Every firing recorded by the live [`Scope`], in order.
///
/// # Panics
///
/// Panics when any probe overflowed [`MAX_EVENTS`] firings in this scope.
#[must_use]
pub fn events() -> Vec<ProbeEvent> {
    let (events, tallies) = snapshot_all(None);
    let overflowed = tallies
        .iter()
        .filter(|tally| tally.overflowed())
        .map(|tally| format!("{} x{}", tally.latest.probe, tally.fired))
        .collect::<Vec<_>>();
    assert!(
        overflowed.is_empty(),
        "usdt scope history overflowed {MAX_EVENTS} firings of {}; \
         read the probes under test with `events_of`",
        overflowed.join(", ")
    );
    events
}

/// The firings recorded so far, and whether any probe stopped entering them.
///
/// The reader for evidence written from a destructor: [`events`] fails on an
/// overflowed history, and a panic there aborts the process instead of
/// reporting the assertion the test was already failing.
#[must_use]
pub fn recorded() -> (Vec<ProbeEvent>, bool) {
    let (events, tallies) = snapshot_all(None);
    let overflowed = tallies.iter().any(MergedTally::overflowed);
    (events, overflowed)
}

/// The latest firing of `probe` recorded by the live [`Scope`].
#[must_use]
pub fn last(probe: &str) -> Option<ProbeEvent> {
    snapshot_probe_tally(probe).map(|tally| tally.latest)
}

/// Number of firings of `probe`, including any past the history cap.
#[must_use]
pub fn count(probe: &str) -> usize {
    snapshot_probe_tally(probe).map_or(0, |tally| tally.fired)
}

/// Every firing of `probe` recorded by the live [`Scope`], in order. Fails
/// only when that probe overflowed, whatever the other probes did.
///
/// # Panics
///
/// Panics when `probe` overflowed [`MAX_EVENTS`] firings in this scope.
#[must_use]
pub fn events_of(probe: &str) -> Vec<ProbeEvent> {
    if let Some(tally) = snapshot_probe_tally(probe) {
        assert!(
            !tally.overflowed(),
            "usdt scope history overflowed {MAX_EVENTS} firings of {probe} \
             ({} fired); scope the observation to the operation under test",
            tally.fired
        );
    } else {
        return Vec::new();
    }
    snapshot_all(Some(probe)).0
}

struct WaitGuard;

impl Drop for WaitGuard {
    fn drop(&mut self) {
        WAITING.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Scope {
    #[must_use]
    pub fn events(&self) -> Vec<ProbeEvent> {
        events()
    }

    #[must_use]
    pub fn events_of(&self, probe: &str) -> Vec<ProbeEvent> {
        events_of(probe)
    }

    #[must_use]
    pub fn last(&self, probe: &str) -> Option<ProbeEvent> {
        last(probe)
    }

    /// Describe a wait that ran out of budget: which probes it did see, so
    /// the failure names the missing firing.
    fn unsatisfied_wait() -> String {
        let (events, tallies) = snapshot_all(None);
        let overflowed = tallies.iter().any(MergedTally::overflowed);
        let mut counts: Vec<(&'static str, usize, ProbeEvent)> = Vec::new();
        for event in &events {
            match counts.iter_mut().find(|(probe, ..)| *probe == event.probe) {
                Some((_, count, latest)) => {
                    *count += 1;
                    *latest = *event;
                }
                None => counts.push((event.probe, 1, *event)),
            }
        }
        counts.sort_unstable_by_key(|(_, count, _)| Reverse(*count));
        let seen = counts
            .iter()
            .map(|(probe, count, latest)| {
                let fields = latest
                    .fields()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{probe} x{count} [{fields}]")
            })
            .collect::<Vec<_>>()
            .join("; ");
        let overflow = if overflowed {
            let probes = tallies
                .iter()
                .filter(|tally| tally.overflowed())
                .map(|tally| format!("{} x{}", tally.latest.probe, tally.fired))
                .collect::<Vec<_>>()
                .join(", ");
            format!(" (history overflowed on {probes})")
        } else {
            String::new()
        };
        format!(
            "usdt scope condition never held; \
             recorded {} firings{overflow}, latest of each: {seen}",
            events.len()
        )
    }

    /// Resolves once the firings recorded so far satisfy `holds`,
    /// re-checking after every newly recorded firing.
    ///
    /// The wait runs under the hang watchdog, so a condition the product never
    /// satisfies fails the test with what was recorded instead of parking it
    /// until the runner kills the binary. The budget is real time, so the
    /// caller runs under `flash(false)`: a virtual clock jumps the deadline
    /// while the work it waits on runs on a real-time thread.
    ///
    /// # Panics
    ///
    /// Panics when `holds` has not held within the watchdog budget.
    #[crate::kithara::hang_watchdog(ctx = String)]
    pub async fn wait_for<F>(&self, mut holds: F)
    where
        F: FnMut(&[ProbeEvent]) -> bool,
    {
        loop {
            let recorded = self.recorded.notified();
            let guard = {
                WAITING.fetch_add(1, Ordering::SeqCst);
                WaitGuard
            };
            let current = snapshot_all(None).0;
            if holds(&current) {
                return;
            }
            let woken = timeout(__hang_detector.remaining(), recorded).await;
            drop(guard);
            if woken.is_err() {
                hang_tick!(Self::unsatisfied_wait());
            } else {
                hang_tick!();
            }
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        if self.serial.is_none() {
            return;
        }
        *lock(&NESTING) = None;
        ACTIVE_EPOCH.store(0, Ordering::Release);
        *lock(&WAIT_NOTIFY) = None;
        WAITING.store(0, Ordering::Relaxed);
        lock(&REGISTRY).clear(0);
    }
}

#[must_use]
pub fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    UsdtLayer.with_filter(filter_fn(|meta| {
        meta.is_event() && meta.target().ends_with("_probe")
    }))
}

struct UsdtLayer;

fn notify_waiters() {
    fence(Ordering::SeqCst);
    if WAITING.load(Ordering::Acquire) > 0
        && let Some(notify) = lock(&WAIT_NOTIFY).clone()
    {
        notify.notify_one();
    }
}

fn push_field(
    fields: &mut [(&'static str, u64); consts::MAX_FIELDS],
    len: &mut usize,
    field: &Field,
    value: u64,
) {
    if let Some(slot) = fields.get_mut(*len) {
        *slot = (field.name(), value);
        *len += 1;
    }
}

struct StaticFieldVisitor {
    fields: [(&'static str, u64); consts::MAX_FIELDS],
    len: usize,
}

impl Visit for StaticFieldVisitor {
    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}

    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(value) = u64::try_from(value) {
            push_field(&mut self.fields, &mut self.len, field, value);
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        push_field(&mut self.fields, &mut self.len, field, value);
    }
}

struct DynFieldVisitor<'a> {
    tls: &'a mut TlsLane,
    resolved: Option<(usize, &'static ProbeSlot)>,
    fields: [(&'static str, u64); consts::MAX_FIELDS],
    len: usize,
}

impl Visit for DynFieldVisitor<'_> {
    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}

    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(value) = u64::try_from(value) {
            push_field(&mut self.fields, &mut self.len, field, value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "probe" {
            self.resolved = Some(self.tls.resolve_dynamic(value));
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        push_field(&mut self.fields, &mut self.len, field, value);
    }
}

fn record_fast(
    epoch: u64,
    probe_id: usize,
    slot: &'static ProbeSlot,
    recorded_event: ProbeEvent,
    lane: &ThreadLane,
) -> bool {
    let mut need_gate = false;
    let mut fallback = false;
    let mut batch_added = 0usize;
    {
        let mut data = lock(&lane.data);
        if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
            return false;
        }
        if slot.mode.load(Ordering::Acquire) != consts::MODE_FAST {
            fallback = true;
        } else {
            data.reset_if_needed(epoch);
            let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            data.events.push(RecordedEvent {
                seq,
                event: recorded_event,
            });
            let tally = data.tally_mut(probe_id);
            tally.observe(seq, recorded_event);
            tally.fired += 1;
            tally.batch += 1;
            if tally.batch >= consts::BATCH_SIZE {
                batch_added = tally.batch;
                tally.batch = 0;
            }
        }
        drop(data);
    }
    if batch_added > 0 {
        let approx = slot.approx_fired.fetch_add(batch_added, Ordering::Relaxed) + batch_added;
        if approx >= MAX_EVENTS - consts::GATE_HEADROOM {
            need_gate = true;
        }
    }
    if need_gate {
        slot.enter_cap_gate(epoch, probe_id);
    }
    if fallback {
        return match slot.mode.load(Ordering::Acquire) {
            consts::MODE_CLOSED => record_closed(epoch, probe_id, recorded_event, lane),
            _ => record_gated(epoch, probe_id, slot, recorded_event, lane),
        };
    }
    true
}

fn record_gated(
    epoch: u64,
    probe_id: usize,
    slot: &'static ProbeSlot,
    recorded_event: ProbeEvent,
    lane: &ThreadLane,
) -> bool {
    let (admitted, seq, should_close) = {
        let mut cap = lock(&slot.cap);
        if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
            return false;
        }
        if cap.epoch != epoch {
            cap.epoch = epoch;
            cap.exact_fired = 0;
        }
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let (admitted, should_close) = if cap.exact_fired < MAX_EVENTS {
            cap.exact_fired += 1;
            (true, cap.exact_fired == MAX_EVENTS)
        } else {
            (false, true)
        };
        drop(cap);
        (admitted, seq, should_close)
    };
    if should_close {
        slot.mode.store(consts::MODE_CLOSED, Ordering::Release);
    }
    let mut data = lock(&lane.data);
    if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
        return false;
    }
    data.reset_if_needed(epoch);
    if admitted {
        data.events.push(RecordedEvent {
            seq,
            event: recorded_event,
        });
    }
    let tally = data.tally_mut(probe_id);
    tally.observe(seq, recorded_event);
    tally.fired += 1;
    drop(data);
    true
}

fn record_closed(
    epoch: u64,
    probe_id: usize,
    recorded_event: ProbeEvent,
    lane: &ThreadLane,
) -> bool {
    let mut data = lock(&lane.data);
    if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
        return false;
    }
    data.reset_if_needed(epoch);
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tally = data.tally_mut(probe_id);
    tally.observe(seq, recorded_event);
    tally.fired += 1;
    drop(data);
    true
}

fn record_reentrant_or_teardown(
    epoch: u64,
    wall_time: WallInstant,
    metadata: &'static Metadata<'static>,
    event: &Event<'_>,
) {
    struct TempVisitor {
        probe: Option<&'static str>,
        fields: [(&'static str, u64); consts::MAX_FIELDS],
        len: usize,
    }
    impl Visit for TempVisitor {
        fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}

        fn record_i64(&mut self, field: &Field, value: i64) {
            if let Ok(value) = u64::try_from(value) {
                push_field(&mut self.fields, &mut self.len, field, value);
            }
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "probe" {
                self.probe = Some(lock(&CATALOG).intern(value).1.name);
            }
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            push_field(&mut self.fields, &mut self.len, field, value);
        }
    }

    let static_name = (!metadata.name().starts_with("event ")).then_some(metadata.name());
    let mut visitor = TempVisitor {
        probe: static_name,
        fields: [("", 0); consts::MAX_FIELDS],
        len: 0,
    };
    event.record(&mut visitor);
    let Some(probe) = visitor.probe else {
        return;
    };
    let (probe_id, slot) = lock(&CATALOG).register_static(probe);
    let recorded_event = ProbeEvent {
        probe: slot.name,
        target: metadata.target(),
        file: metadata.file(),
        line: metadata.line(),
        thread: thread::current().id(),
        wall_time,
        fields: visitor.fields,
        len: visitor.len,
    };
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let admitted = {
        let mut cap = lock(&slot.cap);
        if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
            return;
        }
        if cap.epoch != epoch {
            cap.epoch = epoch;
            cap.exact_fired = 0;
        }
        if cap.exact_fired < MAX_EVENTS {
            cap.exact_fired += 1;
            true
        } else {
            false
        }
    };
    let mut tally = LocalTally::EMPTY;
    tally.observe(seq, recorded_event);
    tally.fired = 1;
    let mut reg = lock(&REGISTRY);
    if ACTIVE_EPOCH.load(Ordering::Acquire) != epoch {
        return;
    }
    reg.archive_tally(probe_id, &tally);
    if admitted {
        let mut chunk = ChunkedEvents::default();
        chunk.push(RecordedEvent {
            seq,
            event: recorded_event,
        });
        reg.archived_streams.push(chunk);
    }
    drop(reg);
    if !LAST_THREAD_DROPPED_WARNING.swap(true, Ordering::Relaxed) {
        tracing::trace!("probe fired after thread-local lane drop");
    }
    notify_waiters();
}

impl<S: Subscriber> Layer<S> for UsdtLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let epoch = ACTIVE_EPOCH.load(Ordering::Acquire);
        if epoch == 0 {
            return;
        }
        let wall_time = WallInstant::now();
        let metadata = event.metadata();
        let static_name = (!metadata.name().starts_with("event ")).then_some(metadata.name());
        let has_probe_field = metadata.fields().field("probe").is_some();

        let captured = TLS_LANE.try_with(|cell| {
            let Ok(mut tls) = cell.try_borrow_mut() else {
                return None;
            };
            let (probe_id, slot, fields, len) = if let Some(name) = static_name
                && !has_probe_field
            {
                let (id, slot) = tls.resolve_static(std::ptr::from_ref(metadata) as usize, name);
                let mut visitor = StaticFieldVisitor {
                    fields: [("", 0); consts::MAX_FIELDS],
                    len: 0,
                };
                event.record(&mut visitor);
                (id, slot, visitor.fields, visitor.len)
            } else {
                let initial = static_name
                    .map(|name| tls.resolve_static(std::ptr::from_ref(metadata) as usize, name));
                let mut visitor = DynFieldVisitor {
                    tls: &mut tls,
                    resolved: initial,
                    fields: [("", 0); consts::MAX_FIELDS],
                    len: 0,
                };
                event.record(&mut visitor);
                let (id, slot) = visitor.resolved?;
                (id, slot, visitor.fields, visitor.len)
            };
            let recorded_event = ProbeEvent {
                probe: slot.name,
                target: metadata.target(),
                file: metadata.file(),
                line: metadata.line(),
                thread: tls.thread_id,
                wall_time,
                fields,
                len,
            };
            let lane = tls.ensure_registered();
            Some((probe_id, slot, recorded_event, lane))
        });

        let Ok(maybe_captured) = captured else {
            record_reentrant_or_teardown(epoch, wall_time, metadata, event);
            return;
        };
        let Some((probe_id, slot, recorded_event, lane)) = maybe_captured else {
            return;
        };

        let recorded_ok = match slot.mode.load(Ordering::Acquire) {
            consts::MODE_FAST => record_fast(epoch, probe_id, slot, recorded_event, &lane),
            consts::MODE_CLOSED => record_closed(epoch, probe_id, recorded_event, &lane),
            _ => record_gated(epoch, probe_id, slot, recorded_event, &lane),
        };
        if recorded_ok {
            notify_waiters();
        }
    }
}

#[cfg(test)]
mod test_support {
    use super::*;

    pub(super) fn catalog_len() -> usize {
        lock(&CATALOG).by_name.len()
    }

    pub(super) fn recorded_probe_count() -> usize {
        snapshot_all(None).1.len()
    }

    pub(super) fn overflowed_summary() -> Vec<(&'static str, usize)> {
        snapshot_all(None)
            .1
            .into_iter()
            .filter(MergedTally::overflowed)
            .map(|tally| (tally.latest.probe, tally.fired))
            .collect()
    }

    pub(super) fn set_probe_fired_for_test(probe: &str, fired: usize) {
        let epoch = ACTIVE_EPOCH.load(Ordering::Acquire);
        let (probe_id, slot) = lock(&CATALOG).intern(probe);
        {
            let mut reg = lock(&REGISTRY);
            if let Some(acc) = reg.archived_tallies.get_mut(probe_id) {
                acc.fired = 0;
            }
            for lane in &reg.live {
                let mut data = lock(&lane.data);
                if data.epoch == epoch
                    && let Some(tally) = data.tallies.get_mut(probe_id)
                {
                    tally.fired = 0;
                    tally.batch = 0;
                }
            }
        }
        let lane = TLS_LANE.with(|cell| cell.borrow_mut().ensure_registered());
        {
            let mut data = lock(&lane.data);
            data.reset_if_needed(epoch);
            let tally = data.tally_mut(probe_id);
            tally.fired = fired;
            tally.batch = 0;
            drop(data);
        }
        slot.approx_fired.store(fired, Ordering::Relaxed);
        let mut cap = lock(&slot.cap);
        cap.epoch = epoch;
        cap.exact_fired = fired;
        drop(cap);
        let next_mode = if fired >= MAX_EVENTS {
            consts::MODE_CLOSED
        } else if fired >= MAX_EVENTS - consts::GATE_HEADROOM {
            consts::MODE_CAP_GATE
        } else {
            consts::MODE_FAST
        };
        slot.mode.store(next_mode, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "tests/usdt_keyed_parity.rs"]
mod keyed_parity;

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use kithara_platform::time::{Duration, WallInstant};

    use super::{MAX_EVENTS, SCOPE, count, events, events_of, lock, recorded, scope};

    fn fire(probe: &'static str, value: u64) {
        tracing::event!(target: "kithara_test_probe", tracing::Level::TRACE, probe = probe, value = value);
    }

    #[test]
    fn a_scope_dates_firings_on_the_real_monotonic_clock() {
        crate::test::setup_tracing();
        let trace = scope();
        let before = WallInstant::now();
        fire("first", 1);
        crate::test::wall_sleep(Duration::from_millis(2));
        fire("second", 2);
        let after = WallInstant::now();
        let events = trace.events();
        drop(trace);
        assert_eq!(events.len(), 2);
        assert!(events[0].wall_time >= before);
        assert!(events[1].wall_time <= after);
        assert!(
            events[1].wall_time.duration_since(events[0].wall_time) >= Duration::from_millis(2)
        );
    }

    #[test]
    fn a_scope_records_every_probe_in_order() {
        crate::test::setup_tracing();
        let trace = scope();
        assert_eq!(count("first"), 0);
        fire("first", 1);
        fire("second", 2);
        assert_eq!(count("first"), 1);

        let events = trace.events();
        drop(trace);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].probe, "first");
        assert_eq!(events[1].field("value"), Some(2));
    }

    #[test]
    fn per_thread_lanes_merge_in_exact_firing_order() {
        crate::test::setup_tracing();
        let trace = scope();
        let turn = Arc::new(AtomicUsize::new(0));
        let steps = 400usize;
        let t0 = {
            let turn = Arc::clone(&turn);
            std::thread::spawn(move || {
                for step in (0..steps).step_by(2) {
                    while turn.load(Ordering::Acquire) != step {
                        std::hint::spin_loop();
                    }
                    fire("ordered_pair", step as u64);
                    turn.store(step + 1, Ordering::Release);
                }
            })
        };
        let t1 = {
            let turn = Arc::clone(&turn);
            std::thread::spawn(move || {
                for step in (1..steps).step_by(2) {
                    while turn.load(Ordering::Acquire) != step {
                        std::hint::spin_loop();
                    }
                    fire("ordered_pair", step as u64);
                    turn.store(step + 1, Ordering::Release);
                }
            })
        };
        t0.join().expect("thread 0");
        t1.join().expect("thread 1");

        let ordered = trace.events_of("ordered_pair");
        drop(trace);
        assert_eq!(ordered.len(), steps);
        let values = ordered
            .iter()
            .map(|event| event.field("value").expect("value field"))
            .collect::<Vec<_>>();
        let expected = (0..steps as u64).collect::<Vec<_>>();
        assert_eq!(values, expected);
    }

    #[test]
    fn an_overflowing_history_keeps_the_latest_firing() {
        crate::test::setup_tracing();
        let trace = scope();
        for value in 0..=MAX_EVENTS as u64 {
            fire("tick", value);
        }

        let last = trace.last("tick");
        assert_eq!(count("tick"), MAX_EVENTS + 1);
        drop(trace);

        assert_eq!(
            last.and_then(|event| event.field("value")),
            Some(MAX_EVENTS as u64)
        );
    }

    #[test]
    #[should_panic(expected = "overflowed")]
    fn an_overflowing_history_fails_its_reader() {
        crate::test::setup_tracing();
        let trace = scope();
        for value in 0..=MAX_EVENTS as u64 {
            fire("tick", value);
        }

        let _ = trace.events();
    }

    #[test]
    fn a_hot_probe_leaves_the_history_of_another_readable() {
        crate::test::setup_tracing();
        let trace = scope();
        fire("quiet", 1);
        for value in 0..=MAX_EVENTS as u64 {
            fire("hot", value);
        }
        fire("quiet", 2);

        let quiet = trace.events_of("quiet");
        drop(trace);

        assert_eq!(quiet.len(), 2);
        assert_eq!(quiet[1].field("value"), Some(2));
    }

    #[test]
    #[should_panic(expected = "overflowed")]
    fn an_overflowed_probe_fails_its_own_reader() {
        crate::test::setup_tracing();
        let _trace = scope();
        for value in 0..=MAX_EVENTS as u64 {
            fire("hot", value);
        }

        let _ = events_of("hot");
    }

    #[test]
    fn a_complete_history_reads_back_untruncated() {
        crate::test::setup_tracing();
        let _trace = scope();
        fire("first", 1);
        fire("second", 2);

        let (events, truncated) = recorded();

        assert!(!truncated);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn an_overflowing_history_reads_back_truncated_for_a_destructor() {
        crate::test::setup_tracing();
        let _trace = scope();
        for value in 0..=MAX_EVENTS as u64 {
            fire("tick", value);
        }

        let (events, truncated) = recorded();

        assert!(truncated);
        assert_eq!(events.len(), MAX_EVENTS);
    }

    #[test]
    fn a_nested_scope_joins_the_live_recording() {
        crate::test::setup_tracing();
        let outer = scope();
        fire("before", 1);
        let nested = scope();
        fire("during", 2);

        assert_eq!(nested.events().len(), 2);

        drop(nested);
        fire("after", 3);

        let events = outer.events();
        drop(outer);
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn only_the_outermost_scope_closes_the_recording() {
        crate::test::setup_tracing();
        let outer = scope();
        fire("kept", 1);
        drop(scope());

        assert_eq!(outer.events().len(), 1);

        drop(outer);

        let _serial = lock(&SCOPE);
        assert!(events().is_empty());
    }
}
