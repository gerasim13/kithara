use std::{
    cell::RefCell,
    fmt::{self, Write as _},
    hash::{Hash as _, Hasher},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, ThreadId},
};

use arrayvec::{ArrayString, ArrayVec};
use kithara_platform::time::WallInstant;
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{
    field::RecordFields,
    filter::filter_fn,
    fmt::{
        FormattedFields,
        format::{DefaultFields, FormatFields, Writer},
    },
    layer::{Context, Layer},
    registry::LookupSpan,
};

mod consts {
    /// In-memory flight recorder: the last kithara events, whatever the fmt
    /// layer's filter admits to stdout. A red test's dump (panic or hang)
    /// carries this tail, so the evidence does not depend on guessing the right
    /// per-test tracing filter in advance.
    ///
    /// Two lanes so volume cannot evict signal: `#[kithara::probe]` sites fire
    /// on every call and would flush rare FSM-transition DEBUG lines out of a
    /// shared ring within milliseconds.
    pub(super) const MAX_EVENTS: usize = 256;
    pub(super) const RING_MASK: usize = MAX_EVENTS - 1;
    pub(super) const MAX_EVENT_BYTES: usize = 512;

    /// Capacity of the capture buffer for string and `Debug` fields.
    /// Four extra bytes beyond [`MAX_EVENT_BYTES`] guarantee that any char-boundary
    /// truncation in the capture buffer still exceeds [`MAX_EVENT_BYTES`] when
    /// formatted lazily, producing the exact same truncation point as eager formatting.
    pub(super) const MAX_CAPTURE_BYTES: usize = MAX_EVENT_BYTES + 4;

    /// How far back a repeat folds into an entry already in the ring.
    pub(super) const DEDUP_WINDOW: usize = 16;

    /// Inline text storage per ring entry; fits probe names and short messages
    /// without heap allocation while spilling longer payloads to a reusable string.
    pub(super) const INLINE_TEXT_BYTES: usize = 64;

    /// Inline span storage per ring entry.
    pub(super) const INLINE_SPANS: usize = 4;

    /// Inline field storage per ring entry; fits all `#[kithara::probe]` events
    /// without heap allocation.
    pub(super) const INLINE_FIELDS: usize = 8;

    /// Prune exited thread lanes when live registry exceeds this count.
    pub(super) const PRUNE_THRESHOLD: usize = 32;

    pub(super) const TAG_U64: u8 = 1;
    pub(super) const TAG_I64: u8 = 2;
    pub(super) const TAG_U128: u8 = 3;
    pub(super) const TAG_I128: u8 = 4;
    pub(super) const TAG_F64: u8 = 5;
    pub(super) const TAG_BOOL: u8 = 6;
    pub(super) const TAG_STR: u8 = 7;
    pub(super) const TAG_DEBUG: u8 = 8;
}

static EVENTS: Mutex<LaneRegistry> = Mutex::new(LaneRegistry::new());
static PROBES: Mutex<LaneRegistry> = Mutex::new(LaneRegistry::new());
static ORDER: AtomicU64 = AtomicU64::new(0);
static STARTED: OnceLock<WallInstant> = OnceLock::new();

thread_local! {
    static THREAD_RECORDER: ThreadRecorder = ThreadRecorder::new();
}

#[derive(Clone, Default)]
struct KeyHasher(u64);

impl KeyHasher {
    const SEED: u64 = 0x517c_c1b7_2722_0a95;

    const fn new() -> Self {
        Self(0)
    }

    #[inline]
    const fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::SEED);
    }

    #[inline]
    fn write_field_header(&mut self, name: &str, tag: u8) {
        let bytes = name.as_bytes();
        if bytes.len() <= 7 {
            let mut word = u64::from(tag) << 56;
            for (shift, &byte) in bytes.iter().enumerate() {
                word |= u64::from(byte) << (shift * 8);
            }
            self.mix(word ^ u64::try_from(bytes.len()).unwrap_or(0));
        } else {
            self.write(bytes);
            self.mix(0xff00 | u64::from(tag));
        }
    }
}

impl Hasher for KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, tail) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.mix(u64::from_ne_bytes(*chunk));
        }
        if !tail.is_empty() {
            let mut last = 0u64;
            for (shift, &byte) in tail.iter().enumerate() {
                last |= u64::from(byte) << (shift * 8);
            }
            self.mix(last);
        }
        self.mix(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.mix(u64::from(value));
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.mix(value);
    }

    #[inline]
    fn write_i64(&mut self, value: i64) {
        self.mix(value.cast_unsigned());
    }

    #[inline]
    fn write_u128(&mut self, value: u128) {
        let bytes = value.to_ne_bytes();
        let (low, high) = bytes.split_at(8);
        self.mix(u64::from_ne_bytes(low.try_into().unwrap_or([0; 8])));
        self.mix(u64::from_ne_bytes(high.try_into().unwrap_or([0; 8])));
    }

    #[inline]
    fn write_i128(&mut self, value: i128) {
        self.write_u128(value.cast_unsigned());
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.mix(u64::try_from(value).unwrap_or(u64::MAX));
    }
}

struct ThreadInfo {
    id: ThreadId,
    name: Option<Box<str>>,
    header_key: u64,
}

impl ThreadInfo {
    fn current() -> Self {
        let current = thread::current();
        let id = current.id();
        let name = current.name().map(Box::<str>::from);
        let mut key = KeyHasher::new();
        id.hash(&mut key);
        name.as_deref().hash(&mut key);
        Self {
            id,
            name,
            header_key: key.finish(),
        }
    }
}

struct ThreadLane {
    info: Arc<ThreadInfo>,
    ring: Mutex<Ring>,
    exited: AtomicBool,
}

impl ThreadLane {
    fn new(info: Arc<ThreadInfo>) -> Self {
        Self {
            info,
            ring: Mutex::new(Ring::default()),
            exited: AtomicBool::new(false),
        }
    }
}

struct ThreadRecorder {
    events: Arc<ThreadLane>,
    probes: Arc<ThreadLane>,
    scratch: RefCell<Box<CapturedEvent>>,
}

impl ThreadRecorder {
    fn new() -> Self {
        let info = Arc::new(ThreadInfo::current());
        let events = Arc::new(ThreadLane::new(Arc::clone(&info)));
        let probes = Arc::new(ThreadLane::new(info));
        register(&EVENTS, Arc::clone(&events));
        register(&PROBES, Arc::clone(&probes));
        Self {
            events,
            probes,
            scratch: RefCell::new(Box::new(CapturedEvent::empty())),
        }
    }

    fn lane(&self, lane: Lane) -> &ThreadLane {
        match lane {
            Lane::Event => &self.events,
            Lane::Probe => &self.probes,
        }
    }
}

impl Drop for ThreadRecorder {
    fn drop(&mut self) {
        self.events.exited.store(true, Ordering::Release);
        self.probes.exited.store(true, Ordering::Release);
    }
}

struct ArchivedEntry {
    info: Arc<ThreadInfo>,
    entry: Entry,
}

struct LaneRegistry {
    live: Vec<Arc<ThreadLane>>,
    archived: Vec<ArchivedEntry>,
}

impl LaneRegistry {
    const fn new() -> Self {
        Self {
            live: Vec::new(),
            archived: Vec::new(),
        }
    }

    fn prune_exited(&mut self) {
        let mut index = 0;
        let mut pruned = false;
        while index < self.live.len() {
            if self.live[index].exited.load(Ordering::Acquire) {
                let lane = self.live.swap_remove(index);
                lock(&lane.ring).drain_into(&lane.info, &mut self.archived);
                pruned = true;
            } else {
                index += 1;
            }
        }
        if pruned && self.archived.len() > consts::MAX_EVENTS {
            self.archived.sort_unstable_by_key(|item| item.entry.order);
            let drop_count = self.archived.len() - consts::MAX_EVENTS;
            self.archived.drain(..drop_count);
        }
    }
}

struct Ring {
    slots: Vec<Entry>,
    keys: [u64; consts::MAX_EVENTS],
    head: usize,
    len: usize,
}

impl Default for Ring {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            keys: [0; consts::MAX_EVENTS],
            head: 0,
            len: 0,
        }
    }
}

impl Ring {
    fn record(&mut self, event: &CapturedEvent, at_ns: u128) {
        let key = event.key.finish();
        let start = self.len.saturating_sub(consts::DEDUP_WINDOW);
        for logical in start..self.len {
            let phys = (self.head + logical) & consts::RING_MASK;
            if self.keys[phys] == key {
                let entry = &mut self.slots[phys];
                entry.repeats = entry.repeats.saturating_add(1);
                entry.first_ns = entry.first_ns.min(at_ns);
                entry.last_ns = entry.last_ns.max(at_ns);
                return;
            }
        }
        let order = ORDER.fetch_add(1, Ordering::Relaxed);
        if self.len < consts::MAX_EVENTS {
            let phys = self.len;
            self.keys[phys] = key;
            if phys < self.slots.len() {
                self.slots[phys].assign_from(event, key, order, at_ns);
            } else {
                self.slots
                    .push(Entry::from_captured(event, key, order, at_ns));
            }
            self.len += 1;
        } else {
            let phys = self.head;
            self.keys[phys] = key;
            self.slots[phys].assign_from(event, key, order, at_ns);
            self.head = (phys + 1) & consts::RING_MASK;
        }
    }

    fn iter(&self) -> impl Iterator<Item = &Entry> {
        (0..self.len).map(|offset| {
            let phys = (self.head + offset) & consts::RING_MASK;
            &self.slots[phys]
        })
    }

    fn drain_into(&mut self, info: &Arc<ThreadInfo>, archived: &mut Vec<ArchivedEntry>) {
        if self.head > 0 && self.len == self.slots.len() {
            self.slots.rotate_left(self.head);
        }
        for entry in self.slots.drain(..self.len) {
            archived.push(ArchivedEntry {
                info: Arc::clone(info),
                entry,
            });
        }
        self.head = 0;
        self.len = 0;
    }
}

type SpanRecord = (&'static str, Arc<str>);

#[derive(Default)]
struct SpansStore {
    inline: ArrayVec<SpanRecord, { consts::INLINE_SPANS }>,
    overflow: Vec<SpanRecord>,
}

impl SpansStore {
    fn from_captured(inline_src: &[SpanRecord], overflow_src: &[SpanRecord]) -> Self {
        let mut store = Self::default();
        store.assign_from(inline_src, overflow_src);
        store
    }

    fn assign_from(&mut self, inline_src: &[SpanRecord], overflow_src: &[SpanRecord]) {
        self.inline.clear();
        self.overflow.clear();
        for (name, fields) in inline_src.iter().chain(overflow_src.iter()) {
            let record = (*name, Arc::clone(fields));
            if let Err(err) = self.inline.try_push(record) {
                self.overflow.push(err.element());
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = &SpanRecord> {
        self.inline.iter().chain(self.overflow.iter())
    }
}

#[derive(Default)]
struct FieldsStore {
    inline: ArrayVec<RecordedField, { consts::INLINE_FIELDS }>,
    overflow: Vec<RecordedField>,
}

impl FieldsStore {
    fn from_captured(inline_src: &[RecordedField], overflow_src: &[RecordedField]) -> Self {
        let mut store = Self::default();
        store.assign_from(inline_src, overflow_src);
        store
    }

    fn assign_from(&mut self, inline_src: &[RecordedField], overflow_src: &[RecordedField]) {
        self.inline.clear();
        let _ = self.inline.try_extend_from_slice(inline_src);
        self.overflow.clear();
        if !overflow_src.is_empty() {
            self.overflow.extend_from_slice(overflow_src);
        }
    }

    fn iter(&self) -> impl Iterator<Item = &RecordedField> {
        self.inline.iter().chain(self.overflow.iter())
    }
}

#[derive(Default)]
struct TextStore {
    inline: ArrayString<{ consts::INLINE_TEXT_BYTES }>,
    heap: String,
    use_heap: bool,
}

impl TextStore {
    fn from_str(text: &str) -> Self {
        let mut store = Self::default();
        store.assign_from(text);
        store
    }

    fn assign_from(&mut self, text: &str) {
        if text.len() <= consts::INLINE_TEXT_BYTES {
            self.inline.clear();
            self.inline.push_str(text);
            self.use_heap = false;
        } else {
            self.heap.clear();
            self.heap.push_str(text);
            self.use_heap = true;
        }
    }

    fn as_str(&self) -> &str {
        if self.use_heap {
            &self.heap
        } else {
            self.inline.as_str()
        }
    }
}

fn encode_u128(value: u128) -> [u64; 2] {
    let bytes = value.to_ne_bytes();
    let (low, high) = bytes.split_at(8);
    [
        u64::from_ne_bytes(low.try_into().unwrap_or([0; 8])),
        u64::from_ne_bytes(high.try_into().unwrap_or([0; 8])),
    ]
}

fn decode_u128(words: [u64; 2]) -> u128 {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&words[0].to_ne_bytes());
    bytes[8..].copy_from_slice(&words[1].to_ne_bytes());
    u128::from_ne_bytes(bytes)
}

#[derive(Clone, Copy)]
struct RecordedField {
    name: &'static str,
    value: RawValue,
}

#[derive(Clone, Copy)]
enum RawValue {
    U64(u64),
    I64(i64),
    U128([u64; 2]),
    I128([u64; 2]),
    F64(f64),
    Bool(bool),
    Str {
        start: u16,
        end: u16,
        truncated: bool,
    },
    Debug {
        start: u16,
        end: u16,
        truncated: bool,
    },
}

/// One recorded structured event and how many times it repeated inside the window.
struct Entry {
    first_ns: u128,
    /// Hash of the counter-filtered thread, span, and event fields.
    key: u64,
    last_ns: u128,
    order: u64,
    repeats: u32,
    level: Level,
    target: &'static str,
    static_probe: Option<&'static str>,
    spans: SpansStore,
    fields: FieldsStore,
    text: TextStore,
}

impl Entry {
    fn from_captured(event: &CapturedEvent, key: u64, order: u64, at_ns: u128) -> Self {
        Self {
            first_ns: at_ns,
            key,
            last_ns: at_ns,
            order,
            repeats: 1,
            level: event.level,
            target: event.target,
            static_probe: event.static_probe,
            spans: SpansStore::from_captured(&event.spans_inline, &event.spans_overflow),
            fields: FieldsStore::from_captured(&event.fields_inline, &event.fields_overflow),
            text: TextStore::from_str(event.text.as_str()),
        }
    }

    fn assign_from(&mut self, event: &CapturedEvent, key: u64, order: u64, at_ns: u128) {
        self.first_ns = at_ns;
        self.key = key;
        self.last_ns = at_ns;
        self.order = order;
        self.repeats = 1;
        self.level = event.level;
        self.target = event.target;
        self.static_probe = event.static_probe;
        self.spans
            .assign_from(&event.spans_inline, &event.spans_overflow);
        self.fields
            .assign_from(&event.fields_inline, &event.fields_overflow);
        self.text.assign_from(event.text.as_str());
    }
}

/// Reusable capture scratchpad populated during `on_event` so folded events
/// never touch the heap and formatting is deferred until `tail()`/`probes_tail()`.
struct CapturedEvent {
    level: Level,
    target: &'static str,
    static_probe: Option<&'static str>,
    spans_inline: ArrayVec<SpanRecord, { consts::INLINE_SPANS }>,
    spans_overflow: Vec<SpanRecord>,
    fields_inline: ArrayVec<RecordedField, { consts::INLINE_FIELDS }>,
    fields_overflow: Vec<RecordedField>,
    text: ArrayString<{ consts::MAX_CAPTURE_BYTES }>,
    key: KeyHasher,
}

impl CapturedEvent {
    fn empty() -> Self {
        Self {
            level: Level::TRACE,
            target: "",
            static_probe: None,
            spans_inline: ArrayVec::new(),
            spans_overflow: Vec::new(),
            fields_inline: ArrayVec::new(),
            fields_overflow: Vec::new(),
            text: ArrayString::new(),
            key: KeyHasher::new(),
        }
    }

    fn reset(&mut self, lane: Lane, meta: &'static Metadata<'static>, thread_header_key: u64) {
        let static_probe = if matches!(lane, Lane::Probe)
            && !meta.name().starts_with("event ")
            && meta.fields().field("probe").is_none()
        {
            Some(meta.name())
        } else {
            None
        };
        self.reset_for_meta(meta, thread_header_key, static_probe);
    }

    fn reset_for_meta(
        &mut self,
        meta: &'static Metadata<'static>,
        thread_header_key: u64,
        static_probe: Option<&'static str>,
    ) {
        let level = *meta.level();
        let target = meta.target();
        self.level = level;
        self.target = target;
        self.static_probe = static_probe;
        self.spans_inline.clear();
        self.spans_overflow.clear();
        self.fields_inline.clear();
        self.fields_overflow.clear();
        self.text.clear();

        let mut key = KeyHasher::new();
        key.write_u8(level_tag(level));
        key.write(target.as_bytes());
        key.write_u8(0xff);
        key.write_u64(thread_header_key);
        if let Some(probe) = static_probe {
            key.write_field_header("probe", consts::TAG_STR);
            key.write_usize(probe.len());
            key.write(probe.as_bytes());
        }
        self.key = key;
    }

    fn push_span(&mut self, name: &'static str, fields: Arc<str>, span_key: u64) {
        self.key.write(name.as_bytes());
        self.key.write_u64(span_key);
        let record = (name, fields);
        if let Err(err) = self.spans_inline.try_push(record) {
            self.spans_overflow.push(err.element());
        }
    }

    fn push_field(&mut self, name: &'static str, value: RawValue) {
        let field = RecordedField { name, value };
        if self.fields_inline.try_push(field).is_err() {
            self.fields_overflow.push(field);
        }
    }

    fn push_bounded_text(&mut self, text: &str) -> (u16, u16, bool) {
        let start = u16::try_from(self.text.len()).unwrap_or(u16::MAX);
        let room = consts::MAX_CAPTURE_BYTES.saturating_sub(self.text.len());
        let truncated = if text.len() <= room {
            self.text.push_str(text);
            false
        } else {
            let mut end = room;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&text[..end]);
            true
        };
        let end = u16::try_from(self.text.len()).unwrap_or(u16::MAX);
        (start, end, truncated)
    }
}

const fn level_tag(level: Level) -> u8 {
    match level {
        Level::ERROR => 1,
        Level::WARN => 2,
        Level::INFO => 3,
        Level::DEBUG => 4,
        Level::TRACE => 5,
    }
}

/// The rings outlive every `loom::model` execution and are read from the
/// panic hook, so they stay on the real mutex rather than the platform one:
/// a loom-modelled lock created inside one execution panics the moment
/// anything touches it after that execution ends.
///
/// Poisoning is ignored on purpose — a dump that drops the tail because some
/// other thread died mid-record loses exactly the evidence it was taken for.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn register(registry: &Mutex<LaneRegistry>, lane: Arc<ThreadLane>) {
    let mut guard = lock(registry);
    if guard.live.len() >= consts::PRUNE_THRESHOLD {
        guard.prune_exited();
    }
    guard.live.push(lane);
}

#[must_use]
pub fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    RingLayer {
        started: *STARTED.get_or_init(WallInstant::now),
    }
    .with_filter(filter_fn(|meta| classify(meta).is_some()))
}

/// Snapshot of the recorded DEBUG-event tail, oldest first.
#[must_use]
pub fn tail() -> Vec<String> {
    snapshot(&EVENTS)
}

/// Snapshot of the recorded `#[kithara::probe]` tail, oldest first.
#[must_use]
pub fn probes_tail() -> Vec<String> {
    snapshot(&PROBES)
}

fn snapshot(registry: &Mutex<LaneRegistry>) -> Vec<String> {
    let mut guard = lock(registry);
    guard.prune_exited();
    let mut formatted = Vec::with_capacity(consts::MAX_EVENTS);
    for item in &guard.archived {
        formatted.push((item.entry.order, format_entry(&item.entry, &item.info)));
    }
    for lane in &guard.live {
        let ring = lock(&lane.ring);
        for entry in ring.iter() {
            formatted.push((entry.order, format_entry(entry, &lane.info)));
        }
    }
    drop(guard);
    formatted.sort_unstable_by_key(|(order, _)| *order);
    if formatted.len() > consts::MAX_EVENTS {
        let drop_count = formatted.len() - consts::MAX_EVENTS;
        formatted.drain(..drop_count);
    }
    formatted.into_iter().map(|(_, line)| line).collect()
}

fn format_entry(entry: &Entry, info: &ThreadInfo) -> String {
    let body = format_body(entry, info);
    let line = clamp(format!(
        "mono_ns={:039}..{:039} {body}",
        entry.first_ns, entry.last_ns
    ));
    if entry.repeats > 1 {
        format!("{line} (x{repeats})", repeats = entry.repeats)
    } else {
        line
    }
}

fn format_field(writer: &mut LineWriter, field: &RecordedField, text: &str) {
    let _ = writer.write_str(" ");
    if field.name != "message" {
        let _ = writer.write_str(field.name);
        let _ = writer.write_str("=");
    }
    match field.value {
        RawValue::U64(value) => {
            let _ = write!(writer, "{value:?}");
        }
        RawValue::I64(value) => {
            let _ = write!(writer, "{value:?}");
        }
        RawValue::U128(words) => {
            let value = decode_u128(words);
            let _ = write!(writer, "{value:?}");
        }
        RawValue::I128(words) => {
            let value = decode_u128(words).cast_signed();
            let _ = write!(writer, "{value:?}");
        }
        RawValue::F64(value) => {
            let _ = write!(writer, "{value:?}");
        }
        RawValue::Bool(value) => {
            let _ = write!(writer, "{value:?}");
        }
        RawValue::Str {
            start,
            end,
            truncated,
        } => {
            let slice = &text[usize::from(start)..usize::from(end)];
            let _ = write!(writer, "{slice:?}");
            if truncated {
                writer.truncated = true;
            }
        }
        RawValue::Debug {
            start,
            end,
            truncated,
        } => {
            let slice = &text[usize::from(start)..usize::from(end)];
            let _ = writer.write_str(slice);
            if truncated {
                writer.truncated = true;
            }
        }
    }
}

fn format_body(
    entry: &Entry,
    info: &ThreadInfo,
) -> ArrayString<{ consts::MAX_EVENT_BYTES + '\u{2026}'.len_utf8() }> {
    let mut writer = LineWriter::default();
    let _ = write!(
        writer,
        "{level} {target}: thread={id:?} thread_name={name:?}",
        level = entry.level,
        target = entry.target,
        id = info.id,
        name = info.name.as_deref(),
    );
    for (name, fields) in entry.spans.iter() {
        let _ = write!(writer, " {name}{{{fields}}}");
    }
    if let Some(probe) = entry.static_probe {
        let _ = write!(writer, " probe={probe:?}");
    }
    let text = entry.text.as_str();
    for field in entry.fields.iter() {
        format_field(&mut writer, field, text);
    }
    writer.finish()
}

#[derive(Default)]
struct LineWriter {
    line: ArrayString<{ consts::MAX_EVENT_BYTES + '\u{2026}'.len_utf8() }>,
    truncated: bool,
}

impl LineWriter {
    fn push_line(&mut self, text: &str) {
        if self.truncated {
            return;
        }
        let room = consts::MAX_EVENT_BYTES - self.line.len();
        if text.len() <= room {
            self.line.push_str(text);
            return;
        }
        let mut end = room;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.line.push_str(&text[..end]);
        self.truncated = true;
    }

    fn finish(mut self) -> ArrayString<{ consts::MAX_EVENT_BYTES + '\u{2026}'.len_utf8() }> {
        if self.truncated {
            self.line.push('\u{2026}');
        }
        self.line
    }
}

impl fmt::Write for LineWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.push_line(text);
        Ok(())
    }
}

struct RingLayer {
    started: WallInstant,
}

#[derive(Clone, Copy)]
enum Lane {
    Event,
    Probe,
}

/// Only kithara traffic: probe events (TRACE, `<crate>_probe` targets, one
/// per call of a probed production fn) and DEBUG-and-coarser events. The
/// recorder keeps their span context even when the fmt filter disables it,
/// without dependency chatter or non-probe TRACE firehoses.
fn classify(meta: &Metadata<'_>) -> Option<Lane> {
    if !meta.target().starts_with("kithara") {
        return None;
    }
    if meta.target().ends_with("_probe") {
        return Some(Lane::Probe);
    }
    (*meta.level() <= Level::DEBUG).then_some(Lane::Event)
}

impl<'writer> FormatFields<'writer> for RingLayer {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        DefaultFields::new().format_fields(writer, fields)
    }
}

struct SpanFields {
    fields: FormattedFields<RingLayer>,
    cached: Arc<str>,
    key: KeyHasher,
}

fn capture_into<S>(
    event: &Event<'_>,
    ctx: &Context<'_, S>,
    lane: Lane,
    meta: &'static Metadata<'static>,
    header_key: u64,
    scratch: &mut CapturedEvent,
) where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    scratch.reset(lane, meta, header_key);
    if let Some(scope) = ctx.event_scope(event) {
        for span in scope.from_root() {
            let extensions = span.extensions();
            if let Some(fields) = extensions.get::<SpanFields>() {
                scratch.push_span(span.name(), Arc::clone(&fields.cached), fields.key.finish());
            }
        }
    }
    event.record(&mut RawFieldVisitor(scratch));
}

impl<S> Layer<S> for RingLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut fields = FormattedFields::<Self>::new(String::new());
        if self.format_fields(fields.as_writer(), attrs).is_ok() {
            let mut key = KeyHasher::new();
            fields.fields.hash(&mut key);
            fields.fields = clamp(fields.fields);
            let cached = Arc::from(fields.fields.as_str());
            span.extensions_mut().insert(SpanFields {
                fields,
                cached,
                key,
            });
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut extensions = span.extensions_mut();
        if let Some(span) = extensions.get_mut::<SpanFields>() {
            let _ = self.add_fields(&mut span.fields, values);
            span.fields.fields.hash(&mut span.key);
            span.fields.fields = clamp(std::mem::take(&mut span.fields.fields));
            span.cached = Arc::from(span.fields.fields.as_str());
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let Some(lane) = classify(meta) else {
            return;
        };
        let at_ns = self.started.elapsed().as_nanos();
        let _ = THREAD_RECORDER.try_with(|recorder| {
            let thread_lane = recorder.lane(lane);
            let header_key = thread_lane.info.header_key;
            if let Ok(mut scratch) = recorder.scratch.try_borrow_mut() {
                capture_into(event, &ctx, lane, meta, header_key, &mut scratch);
                lock(&thread_lane.ring).record(&scratch, at_ns);
            } else {
                let mut scratch = CapturedEvent::empty();
                capture_into(event, &ctx, lane, meta, header_key, &mut scratch);
                lock(&thread_lane.ring).record(&scratch, at_ns);
            }
        });
    }
}

struct RawFieldVisitor<'a>(&'a mut CapturedEvent);

impl RawFieldVisitor<'_> {
    #[inline]
    fn should_hash(field: &Field) -> bool {
        let name = field.name();
        name != "seq" && name != "thread_seq"
    }

    #[inline]
    fn hash_field_header(&mut self, field: &Field, tag: u8) {
        self.0.key.write_field_header(field.name(), tag);
    }
}

impl Visit for RawFieldVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if Self::should_hash(field) {
            self.hash_field_header(field, consts::TAG_F64);
            self.0.key.write_u64(value.to_bits());
        }
        self.0.push_field(field.name(), RawValue::F64(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if Self::should_hash(field) {
            self.hash_field_header(field, consts::TAG_I64);
            self.0.key.write_i64(value);
        }
        self.0.push_field(field.name(), RawValue::I64(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if Self::should_hash(field) {
            self.hash_field_header(field, consts::TAG_U64);
            self.0.key.write_u64(value);
        }
        self.0.push_field(field.name(), RawValue::U64(value));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        if Self::should_hash(field) {
            self.hash_field_header(field, consts::TAG_I128);
            self.0.key.write_i128(value);
        }
        self.0.push_field(
            field.name(),
            RawValue::I128(encode_u128(value.cast_unsigned())),
        );
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        if Self::should_hash(field) {
            self.hash_field_header(field, consts::TAG_U128);
            self.0.key.write_u128(value);
        }
        self.0
            .push_field(field.name(), RawValue::U128(encode_u128(value)));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if Self::should_hash(field) {
            self.hash_field_header(field, consts::TAG_BOOL);
            self.0.key.write_u8(u8::from(value));
        }
        self.0.push_field(field.name(), RawValue::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if Self::should_hash(field) {
            self.hash_field_header(field, consts::TAG_STR);
            self.0.key.write_usize(value.len());
            self.0.key.write(value.as_bytes());
        }
        let (start, end, truncated) = self.0.push_bounded_text(value);
        self.0.push_field(
            field.name(),
            RawValue::Str {
                start,
                end,
                truncated,
            },
        );
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let hashed = Self::should_hash(field);
        if hashed {
            self.hash_field_header(field, consts::TAG_DEBUG);
        }
        let start = u16::try_from(self.0.text.len()).unwrap_or(u16::MAX);
        let mut capture = DebugCapture {
            text: &mut self.0.text,
            key: hashed.then_some(&mut self.0.key),
            truncated: false,
        };
        let _ = write!(capture, "{value:?}");
        let truncated = capture.truncated;
        if hashed {
            self.0.key.write_u8(0xff);
        }
        let end = u16::try_from(self.0.text.len()).unwrap_or(u16::MAX);
        self.0.push_field(
            field.name(),
            RawValue::Debug {
                start,
                end,
                truncated,
            },
        );
    }
}

struct DebugCapture<'a> {
    text: &'a mut ArrayString<{ consts::MAX_CAPTURE_BYTES }>,
    key: Option<&'a mut KeyHasher>,
    truncated: bool,
}

impl fmt::Write for DebugCapture<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if let Some(key) = self.key.as_mut() {
            key.write(text.as_bytes());
        }
        if self.truncated {
            return Ok(());
        }
        let room = consts::MAX_CAPTURE_BYTES.saturating_sub(self.text.len());
        if text.len() <= room {
            self.text.push_str(text);
            return Ok(());
        }
        let mut end = room;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&text[..end]);
        self.truncated = true;
        Ok(())
    }
}

fn clamp(mut text: String) -> String {
    if text.len() <= consts::MAX_EVENT_BYTES {
        return text;
    }
    let mut end = consts::MAX_EVENT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('\u{2026}');
    text.into_boxed_str().into_string()
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        collections::VecDeque,
        fmt::{self, Write as _},
        hash::{DefaultHasher, Hash as _, Hasher as _},
        sync::{Arc, Mutex, MutexGuard, PoisonError},
        thread,
    };

    use arrayvec::ArrayString;
    use tracing::{
        Event, Subscriber,
        callsite::Callsite as _,
        debug,
        field::{Field, Visit},
        span::{Attributes, Id, Record},
    };
    use tracing_subscriber::{
        field::RecordFields,
        filter::filter_fn,
        fmt::{
            FormattedFields,
            format::{DefaultFields, FormatFields, Writer},
        },
        layer::{Context, Layer, SubscriberExt},
        registry::LookupSpan,
    };

    use super::{
        CapturedEvent, Entry, LineWriter, RawFieldVisitor, Ring, ThreadInfo, clamp, classify,
        consts::{DEDUP_WINDOW, MAX_EVENT_BYTES, MAX_EVENTS, RING_MASK},
        format_body, format_entry, layer, lock, probes_tail, tail,
    };
    use crate::kithara;

    const FOLD_COUNTERS: &[&str] = &["seq", "thread_seq"];

    impl CapturedEvent {
        fn new(meta: &'static tracing::Metadata<'static>, thread_header_key: u64) -> Self {
            let mut scratch = Self::empty();
            scratch.reset_for_meta(meta, thread_header_key, None);
            scratch
        }
    }

    impl Ring {
        fn entry(&self, index: usize) -> &Entry {
            let phys = (self.head + index) & RING_MASK;
            &self.slots[phys]
        }

        fn entry_mut(&mut self, index: usize) -> &mut Entry {
            let phys = (self.head + index) & RING_MASK;
            &mut self.slots[phys]
        }

        fn back(&self) -> Option<&Entry> {
            self.len.checked_sub(1).map(|idx| self.entry(idx))
        }
    }

    /// The rings are process-global and the capacity tests flood them, so a
    /// concurrent marker lookup would find its entry evicted. Each test holds
    /// this lock from its emissions through its assertions.
    static FLIGHT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn with_recorder(body: impl FnOnce()) -> MutexGuard<'static, ()> {
        let guard = FLIGHT_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_test_writer())
            .with(layer());
        tracing::subscriber::with_default(subscriber, body);
        guard
    }

    fn without_timestamps(line: &str) -> &str {
        line.split_once(' ').expect("monotonic timestamp prefix").1
    }

    /// Reference eager formatting layer mirroring the previous implementation
    /// line-for-line, used by the equivalence tests to pin identical dump text.
    #[derive(Clone)]
    struct ReferenceEagerLayer {
        events: Arc<Mutex<VecDeque<ReferenceEntry>>>,
        probes: Arc<Mutex<VecDeque<ReferenceEntry>>>,
    }

    struct ReferenceEntry {
        first_ns: u128,
        key: u64,
        last_ns: u128,
        line: String,
        repeats: u32,
    }

    struct ReferenceSpanFields {
        fields: FormattedFields<ReferenceEagerLayer>,
        key: DefaultHasher,
    }

    #[derive(Default)]
    struct ReferenceEventText {
        key: DefaultHasher,
        line: ArrayString<{ MAX_EVENT_BYTES + '\u{2026}'.len_utf8() }>,
        truncated: bool,
    }

    impl ReferenceEventText {
        fn push_line(&mut self, text: &str) {
            if self.truncated {
                return;
            }
            let room = MAX_EVENT_BYTES - self.line.len();
            if text.len() <= room {
                self.line.push_str(text);
                return;
            }
            let mut end = room;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.line.push_str(&text[..end]);
            self.truncated = true;
        }

        fn finish(mut self) -> (String, u64) {
            if self.truncated {
                self.line.push('\u{2026}');
            }
            (self.line.to_string(), self.key.finish())
        }
    }

    impl fmt::Write for ReferenceEventText {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.push_line(text);
            self.key.write(text.as_bytes());
            Ok(())
        }
    }

    struct ReferenceLineOnly<'a>(&'a mut ReferenceEventText);

    impl fmt::Write for ReferenceLineOnly<'_> {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0.push_line(text);
            Ok(())
        }
    }

    struct ReferenceVisitor<'a>(&'a mut ReferenceEventText);

    impl Visit for ReferenceVisitor<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            let write_one = |writer: &mut dyn fmt::Write| -> fmt::Result {
                writer.write_str(" ")?;
                if field.name() != "message" {
                    writer.write_str(field.name())?;
                    writer.write_str("=")?;
                }
                write!(writer, "{value:?}")
            };
            if FOLD_COUNTERS.contains(&field.name()) {
                let _ = write_one(&mut ReferenceLineOnly(self.0));
            } else {
                let _ = write_one(self.0);
            }
        }
    }

    impl ReferenceEagerLayer {
        fn new() -> Self {
            Self {
                events: Arc::new(Mutex::new(VecDeque::new())),
                probes: Arc::new(Mutex::new(VecDeque::new())),
            }
        }

        fn record(ring: &Mutex<VecDeque<ReferenceEntry>>, line: &str, key: u64, at_ns: u128) {
            let mut guard = lock(ring);
            let window = guard.len().saturating_sub(DEDUP_WINDOW);
            if let Some(entry) = guard.iter_mut().skip(window).find(|entry| entry.key == key) {
                entry.repeats = entry.repeats.saturating_add(1);
                entry.first_ns = entry.first_ns.min(at_ns);
                entry.last_ns = entry.last_ns.max(at_ns);
                return;
            }
            if guard.len() == MAX_EVENTS {
                guard.pop_front();
            }
            guard.push_back(ReferenceEntry {
                first_ns: at_ns,
                key,
                last_ns: at_ns,
                line: line.to_owned(),
                repeats: 1,
            });
        }

        fn snapshot(ring: &Mutex<VecDeque<ReferenceEntry>>) -> Vec<String> {
            lock(ring)
                .iter()
                .map(|entry| {
                    let line = clamp(format!(
                        "mono_ns={:039}..{:039} {}",
                        entry.first_ns, entry.last_ns, entry.line
                    ));
                    if entry.repeats > 1 {
                        format!("{line} (x{repeats})", repeats = entry.repeats)
                    } else {
                        line
                    }
                })
                .collect()
        }
    }

    impl<'writer> FormatFields<'writer> for ReferenceEagerLayer {
        fn format_fields<R: RecordFields>(
            &self,
            writer: Writer<'writer>,
            fields: R,
        ) -> fmt::Result {
            DefaultFields::new().format_fields(writer, fields)
        }
    }

    impl<S> Layer<S> for ReferenceEagerLayer
    where
        S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            let Some(span) = ctx.span(id) else {
                return;
            };
            let mut fields = FormattedFields::<Self>::new(String::new());
            if self.format_fields(fields.as_writer(), attrs).is_ok() {
                let mut key = DefaultHasher::new();
                fields.fields.hash(&mut key);
                fields.fields = clamp(fields.fields);
                span.extensions_mut()
                    .insert(ReferenceSpanFields { fields, key });
            }
        }

        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
            let Some(span) = ctx.span(id) else {
                return;
            };
            let mut extensions = span.extensions_mut();
            if let Some(span) = extensions.get_mut::<ReferenceSpanFields>() {
                let _ = self.add_fields(&mut span.fields, values);
                span.fields.fields.hash(&mut span.key);
                span.fields.fields = clamp(std::mem::take(&mut span.fields.fields));
            }
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            let meta = event.metadata();
            let Some(lane) = classify(meta) else {
                return;
            };
            let thread = thread::current();
            let mut text = ReferenceEventText::default();
            let _ = write!(
                text,
                "{level} {target}: thread={id:?} thread_name={name:?}",
                level = meta.level(),
                target = meta.target(),
                id = thread.id(),
                name = thread.name(),
            );
            if let Some(scope) = ctx.event_scope(event) {
                for span in scope.from_root() {
                    let extensions = span.extensions();
                    if let Some(fields) = extensions.get::<ReferenceSpanFields>() {
                        let _ = write!(
                            ReferenceLineOnly(&mut text),
                            " {name}{{{fields}}}",
                            name = span.name(),
                            fields = fields.fields,
                        );
                        text.key.write(span.name().as_bytes());
                        text.key.write_u64(fields.key.finish());
                    }
                }
            }
            event.record(&mut ReferenceVisitor(&mut text));
            let (line, key) = text.finish();
            let ring = match lane {
                super::Lane::Event => &self.events,
                super::Lane::Probe => &self.probes,
            };
            Self::record(ring, &line, key, 0);
        }
    }

    fn emit_equivalence_events(marker: &str, long_utf8: &str, long_utf8_b: &str) {
        debug!(
            target: "kithara_flight_equiv",
            marker,
            u64_val = 42u64,
            i64_val = -7i64,
            u128_val = 123_456_789_012_345_678u128,
            i128_val = -987_654_321_098_765_432i128,
            f64_val = 1.25f64,
            flag = true,
            quoted = "hello \"world\"\n",
            "structured event body"
        );
        debug!(target: "kithara_flight_equiv", marker, payload = long_utf8, "oversized");
        debug!(target: "kithara_flight_equiv", marker, payload = long_utf8_b, "oversized");
    }

    fn emit_equivalence_probes(marker: &str) {
        let span = tracing::debug_span!(
            target: "kithara_flight_equiv",
            "render_lane",
            lane = 3u64,
            ready = tracing::field::Empty,
        );
        let _entered = span.enter();
        for seq in 10..14u64 {
            tracing::trace!(
                target: "kithara_flight_equiv_probe",
                probe = "pcm_consumed_geometry",
                marker,
                seq,
                thread_seq = seq + 100,
                output_start = 512u64,
                frames = 128u64,
                words = 2u64,
            );
        }
        span.record("ready", true);
        tracing::trace!(
            target: "kithara_flight_equiv_probe",
            probe = "pcm_consumed_geometry",
            marker,
            seq = 14u64,
            thread_seq = 114u64,
            output_start = 640u64,
            frames = 128u64,
            words = 2u64,
        );
    }

    fn emit_equivalence_worker_thread(marker: &'static str) {
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let worker = thread::Builder::new()
            .name("equiv-worker".to_owned())
            .spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    let _inner = tracing::debug_span!(
                        target: "kithara_flight_equiv",
                        "worker_span",
                        deck = 2u64,
                    )
                    .entered();
                    for seq in 0..3u64 {
                        tracing::trace!(
                            target: "kithara_flight_equiv_probe",
                            probe = "pcm_consumed_identity",
                            marker,
                            seq,
                            track = 99u64,
                        );
                    }
                    debug!(target: "kithara_flight_equiv", marker, deck = 2u64, "worker done");
                });
            })
            .expect("spawn equivalence worker");
        worker.join().expect("join equivalence worker");
    }

    #[kithara::test]
    fn deferred_and_eager_paths_produce_identical_dump_text() {
        let reference = ReferenceEagerLayer::new();
        let ref_events = Arc::clone(&reference.events);
        let ref_probes = Arc::clone(&reference.probes);
        let marker = "equiv_seq_marker_928374";
        let long_utf8 = format!("{}{}", "\u{1f980}".repeat(MAX_EVENT_BYTES), "tail_a");
        let long_utf8_b = format!("{}{}", "\u{1f980}".repeat(MAX_EVENT_BYTES), "tail_b");

        let _guard = FLIGHT_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let subscriber = tracing_subscriber::registry()
            .with(reference.with_filter(filter_fn(|meta| classify(meta).is_some())))
            .with(layer());
        tracing::subscriber::with_default(subscriber, || {
            emit_equivalence_events(marker, &long_utf8, &long_utf8_b);
            emit_equivalence_probes(marker);
            emit_equivalence_worker_thread(marker);
        });

        let expected_events: Vec<_> = ReferenceEagerLayer::snapshot(&ref_events)
            .into_iter()
            .filter(|line| line.contains(marker))
            .map(|line| without_timestamps(&line).to_owned())
            .collect();
        let actual_events: Vec<_> = tail()
            .into_iter()
            .filter(|line| line.contains(marker))
            .map(|line| without_timestamps(&line).to_owned())
            .collect();
        assert_eq!(actual_events, expected_events);
        assert_eq!(actual_events.len(), 4);

        let expected_probes: Vec<_> = ReferenceEagerLayer::snapshot(&ref_probes)
            .into_iter()
            .filter(|line| line.contains(marker))
            .map(|line| without_timestamps(&line).to_owned())
            .collect();
        let actual_probes: Vec<_> = probes_tail()
            .into_iter()
            .filter(|line| line.contains(marker))
            .map(|line| without_timestamps(&line).to_owned())
            .collect();
        assert_eq!(actual_probes, expected_probes);
        assert_eq!(actual_probes.len(), 3);
    }

    #[kithara::test]
    fn line_writer_matches_clamp_at_every_utf8_boundary() {
        for prefix_bytes in 0..=MAX_EVENT_BYTES {
            let prefix = "x".repeat(prefix_bytes);
            for ending in ["", "a", "\u{e9}", "\u{20ac}", "\u{1f980}"] {
                for tail_text in ["", "after the retained line"] {
                    let mut writer = LineWriter::default();
                    let mut owned = String::new();
                    for chunk in [prefix.as_str(), "", ending, tail_text] {
                        writer.write_str(chunk).unwrap();
                        owned.push_str(chunk);
                    }
                    assert_eq!(writer.finish().as_str(), clamp(owned));
                }
            }
        }
    }

    #[kithara::test]
    fn raw_capture_preserves_thread_span_and_signed_counter_keys() {
        let callsite = tracing::callsite! {
            name: "flight key parity",
            kind: tracing::metadata::Kind::EVENT,
            fields: message, seq, thread_seq, ready,
        };
        let meta = callsite.metadata();
        let fields = meta.fields();
        let mut context_keys = Vec::new();
        for thread_key in [7u64, 8] {
            for span_key in [11u64, 12] {
                let mut keys = Vec::new();
                for (seq, thread_seq) in [(-7i64, -9i64), (8, 10)] {
                    let mut captured = CapturedEvent::new(meta, thread_key);
                    captured.push_span("worker", Arc::from("lane=11"), span_key);
                    let mut visitor = RawFieldVisitor(&mut captured);
                    visitor.record_str(&fields.field("message").unwrap(), "parity");
                    visitor.record_i64(&fields.field("seq").unwrap(), seq);
                    visitor.record_i64(&fields.field("thread_seq").unwrap(), thread_seq);
                    visitor.record_bool(&fields.field("ready").unwrap(), true);
                    keys.push(captured.key.finish());
                }
                assert_eq!(keys[0], keys[1]);
                context_keys.push(keys[0]);
            }
        }
        context_keys.sort_unstable();
        context_keys.dedup();
        assert_eq!(context_keys.len(), 4);
    }

    #[kithara::test]
    fn long_debug_runs_once_per_firing_and_hashes_the_unretained_suffix() {
        struct LongDebug<'a> {
            calls: &'a Cell<usize>,
            ending: &'a str,
        }

        impl fmt::Debug for LongDebug<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.calls.set(self.calls.get() + 1);
                for _ in 0..MAX_EVENT_BYTES {
                    f.write_str("\u{1f980}")?;
                }
                f.write_str(self.ending)
            }
        }

        let callsite = tracing::callsite! {
            name: "long flight field",
            kind: tracing::metadata::Kind::EVENT,
            fields: payload,
        };
        let meta = callsite.metadata();
        let field = meta.fields().field("payload").unwrap();
        let info = ThreadInfo::current();
        let calls = Cell::new(0);
        let mut ring = Ring::default();
        for (index, ending) in ["left", "left", "right"].into_iter().enumerate() {
            let mut captured = CapturedEvent::new(meta, info.header_key);
            let value = LongDebug {
                calls: &calls,
                ending,
            };
            RawFieldVisitor(&mut captured).record_debug(&field, &value);
            ring.record(&captured, index as u128);
        }
        assert_eq!(calls.get(), 3);
        assert_eq!(ring.len, 2);
        assert_eq!(ring.entry(0).repeats, 2);
        assert_eq!((ring.entry(0).first_ns, ring.entry(0).last_ns), (0, 1));
        assert_eq!(ring.entry(1).repeats, 1);
        assert_eq!(
            format_body(ring.entry(0), &info).as_str(),
            format_body(ring.entry(1), &info).as_str()
        );
        assert!(format_body(ring.entry(0), &info).ends_with('\u{2026}'));
        assert_ne!(ring.entry(0).key, ring.entry(1).key);
    }

    #[kithara::test]
    fn a_debug_error_keeps_partial_text_and_following_fields() {
        struct PartialDebug<'a>(&'a Cell<usize>);

        impl fmt::Debug for PartialDebug<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.set(self.0.get() + 1);
                f.write_str("partial")?;
                Err(fmt::Error)
            }
        }

        let callsite = tracing::callsite! {
            name: "fallible flight field",
            kind: tracing::metadata::Kind::EVENT,
            fields: payload, ready,
        };
        let meta = callsite.metadata();
        let fields = meta.fields();
        let info = ThreadInfo::current();
        let calls = Cell::new(0);
        let mut captured = CapturedEvent::new(meta, info.header_key);
        let mut visitor = RawFieldVisitor(&mut captured);
        visitor.record_debug(&fields.field("payload").unwrap(), &PartialDebug(&calls));
        visitor.record_bool(&fields.field("ready").unwrap(), true);
        let key = captured.key.finish();
        let entry = Entry::from_captured(&captured, key, 0, 0);
        let body = format_body(&entry, &info);
        assert_eq!(calls.get(), 1);
        assert!(body.ends_with(" payload=partial ready=true"), "{body}");
    }

    #[kithara::test]
    fn fold_window_keeps_the_first_line_order_and_saturating_count() {
        let callsite = tracing::callsite! {
            name: "fold window test",
            kind: tracing::metadata::Kind::EVENT,
            fields: tag, seq,
        };
        let meta = callsite.metadata();
        let fields = meta.fields();
        let info = ThreadInfo::current();
        let make = |tag: u64, seq: u64| {
            let mut captured = CapturedEvent::new(meta, info.header_key);
            let mut visitor = RawFieldVisitor(&mut captured);
            visitor.record_u64(&fields.field("tag").unwrap(), tag);
            visitor.record_u64(&fields.field("seq").unwrap(), seq);
            captured
        };

        for intervening in [15u64, 16] {
            let mut ring = Ring::default();
            ring.record(&make(0, 100), 17);
            for tag in 1..=intervening {
                ring.record(&make(tag, 0), 23);
            }
            ring.record(&make(0, 200), 7);
            assert!(format_body(ring.entry(0), &info).contains("seq=100"));
            if intervening == 15 {
                assert_eq!(ring.len, 16);
                assert_eq!(ring.entry(0).repeats, 2);
                assert_eq!((ring.entry(0).first_ns, ring.entry(0).last_ns), (7, 17));
            } else {
                assert_eq!(ring.len, 18);
                assert_eq!(ring.entry(0).repeats, 1);
                assert_eq!((ring.entry(0).first_ns, ring.entry(0).last_ns), (17, 17));
                assert!(format_body(ring.back().unwrap(), &info).contains("seq=200"));
            }
        }

        let mut ring = Ring::default();
        ring.record(&make(7, 1), 17);
        ring.entry_mut(0).repeats = u32::MAX;
        ring.record(&make(7, 2), 31);
        let formatted = format_entry(ring.entry(0), &info);
        assert!(formatted.starts_with(&format!("mono_ns={:039}..{:039} ", 17, 31)));
        assert!(formatted.ends_with(&format!(" (x{})", u32::MAX)));
    }

    #[kithara::test]
    fn ring_capacity_preserves_exact_insertion_order() {
        let callsite = tracing::callsite! {
            name: "ring capacity test",
            kind: tracing::metadata::Kind::EVENT,
            fields: idx,
        };
        let meta = callsite.metadata();
        let field = meta.fields().field("idx").unwrap();
        let info = ThreadInfo::current();
        let mut ring = Ring::default();
        for idx in 0..=MAX_EVENTS as u64 {
            let mut captured = CapturedEvent::new(meta, info.header_key);
            RawFieldVisitor(&mut captured).record_u64(&field, idx);
            ring.record(&captured, u128::from(idx));
        }
        assert_eq!(ring.len, MAX_EVENTS);
        for (index, entry) in ring.iter().enumerate() {
            let expected = (index + 1) as u64;
            assert!(format_body(entry, &info).contains(&format!("idx={expected}")));
            assert_eq!(entry.repeats, 1);
            assert_eq!(
                (entry.first_ns, entry.last_ns),
                (expected.into(), expected.into())
            );
        }
    }

    #[kithara::test]
    fn repeated_events_keep_their_monotonic_interval() {
        let callsite = tracing::callsite! {
            name: "monotonic interval test",
            kind: tracing::metadata::Kind::EVENT,
            fields: tag,
        };
        let meta = callsite.metadata();
        let field = meta.fields().field("tag").unwrap();
        let info = ThreadInfo::current();
        let mut ring = Ring::default();
        for at_ns in [17u128, 31, 23] {
            let mut captured = CapturedEvent::new(meta, info.header_key);
            RawFieldVisitor(&mut captured).record_u64(&field, 7);
            ring.record(&captured, at_ns);
        }
        let formatted = format_entry(ring.entry(0), &info);
        assert!(formatted.starts_with(&format!("mono_ns={:039}..{:039} ", 17, 31)));
        assert!(formatted.ends_with(" tag=7 (x3)"), "{formatted}");
    }

    #[kithara::test]
    fn debug_event_lands_in_the_tail_with_fields() {
        let _guard = with_recorder(|| {
            debug!(target: "kithara_flight_test", marker = 41, "unique recorder probe");
        });

        let line = tail()
            .into_iter()
            .rev()
            .find(|line| line.contains("unique recorder probe"))
            .expect("recorded event must be in the tail");
        assert!(line.contains("kithara_flight_test"), "{line}");
        assert!(line.contains("marker=41"), "{line}");
    }

    #[kithara::test]
    fn a_probe_repeat_folds_across_a_changed_sequence() {
        let _guard = with_recorder(|| {
            let _span = tracing::debug_span!(
                target: "kithara_flight_test",
                "worker_lane",
                lane = 7u64,
            )
            .entered();
            for seq in 0..4u64 {
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "fold_across_seq_marker",
                    seq,
                    ready = true,
                );
            }
        });

        let folded = probes_tail()
            .into_iter()
            .filter(|line| line.contains("fold_across_seq_marker"))
            .collect::<Vec<_>>();

        assert_eq!(folded.len(), 1, "{folded:?}");
        assert!(folded[0].contains("worker_lane{lane=7}"), "{folded:?}");
        assert!(folded[0].ends_with("(x4)"), "{folded:?}");
    }

    #[kithara::test]
    fn identical_probes_in_different_lanes_do_not_fold() {
        let _guard = with_recorder(|| {
            for lane in [11u64, 12] {
                let _span = tracing::debug_span!(
                    target: "kithara_flight_test",
                    "worker_lane",
                    lane,
                )
                .entered();
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "lane_split_marker",
                    seq = 1u64,
                );
            }
        });

        let entries = probes_tail()
            .into_iter()
            .filter(|line| line.contains("lane_split_marker"))
            .collect::<Vec<_>>();

        assert_eq!(entries.len(), 2, "{entries:?}");
        for lane in [11, 12] {
            assert!(
                entries
                    .iter()
                    .any(|line| line.contains(&format!("worker_lane{{lane={lane}}}"))),
                "{entries:?}"
            );
        }
    }

    #[kithara::test(native)]
    fn identical_probes_from_different_workers_do_not_fold() {
        let mut ids = Vec::new();
        let _guard = with_recorder(|| {
            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            for _ in 0..2 {
                let dispatch = dispatch.clone();
                let worker = thread::Builder::new()
                    .name("flight-worker".to_owned())
                    .spawn(move || {
                        tracing::dispatcher::with_default(&dispatch, || {
                            tracing::trace!(
                                target: "kithara_flight_test_probe",
                                probe = "worker_split_marker",
                                seq = 1u64,
                            );
                            thread::current().id()
                        })
                    })
                    .expect("recorder worker starts");
                ids.push(worker.join().expect("recorder worker joins"));
            }
        });

        let entries = probes_tail()
            .into_iter()
            .filter(|line| line.contains("worker_split_marker"))
            .collect::<Vec<_>>();

        assert_ne!(ids[0], ids[1]);
        assert_eq!(entries.len(), 2, "{entries:?}");
        for id in ids {
            assert!(
                entries
                    .iter()
                    .any(|line| line.contains(&format!("thread={id:?}"))),
                "{entries:?}"
            );
        }
        assert!(
            entries
                .iter()
                .all(|line| line.contains("thread_name=Some(\"flight-worker\")")),
            "{entries:?}"
        );
    }

    #[kithara::test]
    fn recorded_span_fields_follow_updates() {
        let _guard = with_recorder(|| {
            let span = tracing::debug_span!(
                target: "kithara_flight_test",
                "worker_lane",
                lane = 19u64,
                ready = tracing::field::Empty,
            );
            let _entered = span.enter();
            tracing::trace!(
                target: "kithara_flight_test_probe",
                probe = "updated_span_marker",
                seq = 1u64,
            );
            span.record("ready", true);
            tracing::trace!(
                target: "kithara_flight_test_probe",
                probe = "updated_span_marker",
                seq = 2u64,
            );
        });

        let entries = probes_tail()
            .into_iter()
            .filter(|line| line.contains("updated_span_marker"))
            .collect::<Vec<_>>();

        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries[0].contains("worker_lane{lane=19}"), "{entries:?}");
        assert!(
            entries[1].contains("worker_lane{lane=19 ready=true}"),
            "{entries:?}"
        );
    }

    #[kithara::test]
    fn a_truncated_parent_span_keeps_lane_repeat_keys_distinct() {
        let context = "\u{1f980}".repeat(MAX_EVENT_BYTES);
        let _guard = with_recorder(|| {
            let _parent = tracing::debug_span!(
                target: "kithara_flight_test",
                "long_span_key_marker",
                context = context.as_str(),
            )
            .entered();
            for lane in [23u64, 24] {
                let _span = tracing::debug_span!(
                    target: "kithara_flight_test",
                    "worker_lane",
                    lane,
                )
                .entered();
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "bounded_context_key",
                    seq = 1u64,
                );
            }
        });

        let entries = probes_tail()
            .into_iter()
            .filter(|line| line.contains("long_span_key_marker"))
            .collect::<Vec<_>>();

        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries.iter().all(|line| {
            line.len() <= MAX_EVENT_BYTES + '\u{2026}'.len_utf8() && line.ends_with('\u{2026}')
        }));
        assert_eq!(
            without_timestamps(&entries[0]),
            without_timestamps(&entries[1])
        );
    }

    #[kithara::test]
    fn a_long_span_keeps_lane_fields_after_truncation_distinct() {
        let context = "\u{1f980}".repeat(MAX_EVENT_BYTES);
        let _guard = with_recorder(|| {
            for lane in [23u64, 24] {
                let _span = tracing::debug_span!(
                    target: "kithara_flight_test",
                    "long_lane_key_marker",
                    context = context.as_str(),
                    lane,
                )
                .entered();
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "bounded_lane_key",
                    seq = 1u64,
                );
            }
        });

        let entries = probes_tail()
            .into_iter()
            .filter(|line| line.contains("long_lane_key_marker"))
            .collect::<Vec<_>>();

        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries.iter().all(|line| {
            line.len() <= MAX_EVENT_BYTES + '\u{2026}'.len_utf8() && line.ends_with('\u{2026}')
        }));
        assert_eq!(
            without_timestamps(&entries[0]),
            without_timestamps(&entries[1])
        );
    }

    #[kithara::test]
    fn a_long_span_keeps_recorded_lane_updates_distinct() {
        let context = "\u{1f980}".repeat(MAX_EVENT_BYTES);
        let _guard = with_recorder(|| {
            let span = tracing::debug_span!(
                target: "kithara_flight_test",
                "long_lane_update_marker",
                context = context.as_str(),
                lane = tracing::field::Empty,
            );
            let _entered = span.enter();
            for lane in [23u64, 24] {
                span.record("lane", lane);
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "bounded_lane_update",
                    seq = 1u64,
                );
            }
        });

        let entries = probes_tail()
            .into_iter()
            .filter(|line| line.contains("long_lane_update_marker"))
            .collect::<Vec<_>>();

        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(
            without_timestamps(&entries[0]),
            without_timestamps(&entries[1])
        );
    }

    #[kithara::test]
    fn a_folded_probe_counts_every_firing() {
        let _guard = with_recorder(|| {
            for seq in 0..4u64 {
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "fold_count_marker",
                    seq,
                );
            }
        });

        let line = probes_tail()
            .into_iter()
            .rev()
            .find(|line| line.contains("fold_count_marker"))
            .expect("folded probe must be in the probe tail");

        assert!(line.ends_with("(x4)"), "{line}");
    }

    #[kithara::test]
    fn a_changed_probe_argument_opens_a_new_entry() {
        let _guard = with_recorder(|| {
            for ready in [false, true] {
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "argument_split_marker",
                    seq = 1u64,
                    ready,
                );
            }
        });

        let entries = probes_tail()
            .into_iter()
            .filter(|line| line.contains("argument_split_marker"))
            .collect::<Vec<_>>();

        assert_eq!(entries.len(), 2, "{entries:?}");
    }

    #[kithara::test]
    fn a_folded_probe_keeps_the_first_sequence_it_saw() {
        let _guard = with_recorder(|| {
            for seq in 5..8u64 {
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "kept_sequence_marker",
                    seq,
                );
            }
        });

        let line = probes_tail()
            .into_iter()
            .rev()
            .find(|line| line.contains("kept_sequence_marker"))
            .expect("folded probe must be in the probe tail");

        assert!(line.contains("seq=5"), "{line}");
    }

    #[kithara::test]
    fn non_kithara_and_trace_events_are_not_recorded() {
        let _guard = with_recorder(|| {
            debug!(target: "hyper_util::client", "foreign dependency chatter");
            tracing::trace!(target: "kithara_flight_test", "too fine for the ring");
        });

        let recorded = tail();
        assert!(
            !recorded
                .iter()
                .any(|line| line.contains("foreign dependency chatter")),
            "foreign target must not be recorded"
        );
        assert!(
            !recorded
                .iter()
                .any(|line| line.contains("too fine for the ring")),
            "non-probe TRACE must not be recorded"
        );
    }

    #[kithara::test]
    fn probe_trace_events_land_in_their_own_lane() {
        let _guard = with_recorder(|| {
            tracing::trace!(
                target: "kithara_flight_test_probe",
                probe = "flight_probe_marker",
                seq = 7u64,
                "probe firing"
            );
        });

        let line = probes_tail()
            .into_iter()
            .rev()
            .find(|line| line.contains("flight_probe_marker"))
            .expect("probe firing must be in the probe tail");
        assert!(line.contains("seq=7"), "{line}");
        assert!(
            !tail()
                .iter()
                .any(|line| line.contains("flight_probe_marker")),
            "probe volume must not occupy the event lane"
        );
    }

    #[kithara::test]
    fn probe_volume_does_not_evict_events() {
        let _guard = with_recorder(|| {
            debug!(target: "kithara_flight_test", "rare transition marker");
            for seq in 0..=MAX_EVENTS {
                tracing::trace!(
                    target: "kithara_flight_test_probe",
                    probe = "flood",
                    seq = seq as u64,
                    "probe flood"
                );
            }
        });

        assert!(
            tail()
                .iter()
                .any(|line| line.contains("rare transition marker")),
            "a probe flood must not evict the rare DEBUG event"
        );
    }

    #[kithara::test]
    fn ring_keeps_only_the_newest_events() {
        let _guard = with_recorder(|| {
            for index in 0..=MAX_EVENTS {
                debug!(target: "kithara_flight_test", index, "capacity probe");
            }
        });

        let recorded = tail();
        assert!(recorded.len() <= MAX_EVENTS);
        assert!(
            recorded.iter().any(|line| {
                line.contains("capacity probe") && line.contains(&format!("index={MAX_EVENTS}"))
            }),
            "newest event must survive"
        );
    }

    #[kithara::test]
    fn a_repeated_line_is_counted_instead_of_filling_the_ring() {
        let _guard = with_recorder(|| {
            for _ in 0..5 {
                debug!(target: "kithara_flight_test", "steady state line");
            }
        });

        let recorded: Vec<String> = tail()
            .into_iter()
            .filter(|line| line.contains("steady state line"))
            .collect();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
    }

    #[kithara::test]
    fn a_repeated_line_carries_its_repeat_count() {
        let _guard = with_recorder(|| {
            for _ in 0..5 {
                debug!(target: "kithara_flight_test", "counted line");
            }
        });

        let line = tail()
            .into_iter()
            .rev()
            .find(|line| line.contains("counted line"))
            .expect("the repeated line must be in the tail");
        assert!(line.contains("(x5)"), "{line}");
    }

    #[kithara::test]
    fn a_repeating_cycle_does_not_evict_the_history() {
        let _guard = with_recorder(|| {
            debug!(target: "kithara_flight_test", "rare transition before the flood");
            for _ in 0..MAX_EVENTS {
                debug!(target: "kithara_flight_test", "cycle step one");
                debug!(target: "kithara_flight_test", "cycle step two");
                debug!(target: "kithara_flight_test", "cycle step three");
            }
        });

        assert!(
            tail()
                .iter()
                .any(|line| line.contains("rare transition before the flood")),
            "a repeating cycle must not evict the transition that preceded it"
        );
    }

    #[kithara::test]
    fn an_event_field_is_formatted_once() {
        struct Counted<'a>(&'a Cell<usize>);

        impl fmt::Debug for Counted<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.set(self.0.get() + 1);
                f.write_str("counted")
            }
        }

        let calls = Cell::new(0);
        let _guard = FLIGHT_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let subscriber = tracing_subscriber::registry().with(layer());
        tracing::subscriber::with_default(subscriber, || {
            debug!(target: "kithara_flight_test", value = ?Counted(&calls), "format once probe");
        });

        assert_eq!(calls.get(), 1);
        let line = tail()
            .into_iter()
            .rev()
            .find(|line| line.contains("format once probe"))
            .expect("the event must be in the tail");
        assert!(line.contains("value=counted"), "{line}");
    }

    #[kithara::test]
    fn fields_differing_after_the_retained_line_do_not_fold() {
        let prefix = "x".repeat(MAX_EVENT_BYTES * 2);
        let _guard = with_recorder(|| {
            for ending in ["left", "right"] {
                let payload = format!("{prefix}{ending}");
                debug!(target: "kithara_flight_test", payload = payload.as_str(), "full field identity");
            }
        });

        let events: Vec<_> = tail()
            .into_iter()
            .filter(|line| line.contains("full field identity"))
            .collect();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            events.iter().all(|line| !line.contains("(x2)")),
            "{events:?}"
        );
    }

    #[kithara::test]
    fn oversized_event_is_truncated_at_a_char_boundary() {
        let payload = "\u{1f980}".repeat(MAX_EVENT_BYTES);
        let _guard = with_recorder(|| {
            debug!(target: "kithara_flight_test", oversized = payload.as_str(), "boundary probe");
        });

        let line = tail()
            .into_iter()
            .rev()
            .find(|line| line.contains("boundary probe"))
            .expect("truncated event must still be recorded");
        assert!(line.len() <= MAX_EVENT_BYTES + '\u{2026}'.len_utf8());
        assert!(line.ends_with('\u{2026}'), "{line}");
    }
}
