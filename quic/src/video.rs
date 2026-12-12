//! Generation 2 wire and reassembly. Time is supplied in monotonic microseconds (or ms via legacy helpers); no I/O/JNI.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
pub const PAYLOAD: usize = 1080;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FRAMES: usize = 64;
const MAX_FEEDBACK_ENTRIES: usize = 67;
const LOSS_WINDOW_US: u64 = 1_000_000;
const SILENCE_US: u64 = 2_000_000;
const REPORT_INTERVAL_US: u64 = 50_000;
const REPORT_COMPLETE_MIN_US: u64 = 20_000;
const LATE_DEADLINE_US: u64 = 20_000;
const EXPIRY_US: u64 = 1_000_000;
const RETRY_US: u64 = 500_000;

pub fn mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = (a << 1) ^ if a & 128 != 0 { 0x1d } else { 0 };
        b >>= 1;
    }
    p
}
pub fn inverse(a: u8) -> u8 {
    assert_ne!(a, 0);
    let (mut base, mut power, mut result) = (a, 254, 1);
    while power != 0 {
        if power & 1 != 0 {
            result = mul(result, base);
        }
        base = mul(base, base);
        power >>= 1;
    }
    result
}
fn coefficient(k: usize, j: usize, i: usize) -> u8 {
    inverse((i ^ (k + j)) as u8)
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn encode(data: &[Vec<u8>], r: usize) -> Vec<Vec<u8>> {
    assert!(!data.is_empty() && data.len() + r <= 255);
    let len = data.iter().map(Vec::len).max().unwrap();
    (0..r)
        .map(|j| {
            let mut out = vec![0; len];
            for (i, d) in data.iter().enumerate() {
                let c = coefficient(data.len(), j, i);
                for (o, &v) in out.iter_mut().zip(d) {
                    *o ^= mul(c, v);
                }
            }
            out
        })
        .collect()
}

/// Solve only the missing columns (at most R), subtracting known data first.
fn rebuild(data: &mut [Option<Vec<u8>>], parity: &BTreeMap<usize, Vec<u8>>, len: usize) -> bool {
    let missing: Vec<_> = (0..data.len()).filter(|&i| data[i].is_none()).collect();
    let m = missing.len();
    if m == 0 {
        return true;
    }
    if parity.len() < m {
        return false;
    }
    let mut rows = Vec::with_capacity(m);
    let mut rhs = Vec::with_capacity(m);
    for (&j, p) in parity.iter().take(m) {
        let mut v = p.clone();
        if v.len() != len {
            return false;
        }
        for (i, d) in data.iter().enumerate() {
            if let Some(d) = d {
                let c = coefficient(data.len(), j, i);
                for (o, &b) in v.iter_mut().zip(d) {
                    *o ^= mul(c, b);
                }
            }
        }
        rows.push(
            missing
                .iter()
                .map(|&i| coefficient(data.len(), j, i))
                .collect::<Vec<_>>(),
        );
        rhs.push(v);
    }
    for col in 0..m {
        let Some(pivot) = (col..m).find(|&row| rows[row][col] != 0) else {
            return false;
        };
        rows.swap(col, pivot);
        rhs.swap(col, pivot);
        let scale = inverse(rows[col][col]);
        for x in &mut rows[col] {
            *x = mul(*x, scale);
        }
        for x in &mut rhs[col] {
            *x = mul(*x, scale);
        }
        for row in 0..m {
            if row == col {
                continue;
            }
            let scale = rows[row][col];
            for i in col..m {
                rows[row][i] ^= mul(scale, rows[col][i]);
            }
            for i in 0..len {
                rhs[row][i] ^= mul(scale, rhs[col][i]);
            }
        }
    }
    for (i, v) in missing.into_iter().zip(rhs) {
        data[i] = Some(v);
    }
    true
}

#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub flags: u8,
    pub epoch: u16,
    pub frame: u32,
    pub index: usize,
    pub k: usize,
    pub r: usize,
    pub block: usize,
    pub tail: usize,
    pub sent: u32,
}
impl Header {
    pub fn parse(bytes: &[u8]) -> Option<(Self, &[u8])> {
        if !(21..=1100).contains(&bytes.len()) || bytes[0] != 1 {
            return None;
        }
        let u16_at = |i| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
        let u32_at = |i| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
        let h = Self {
            flags: bytes[1],
            epoch: u16_at(2),
            frame: u32_at(4),
            index: u16_at(8) as usize,
            k: u16_at(10) as usize,
            r: bytes[12] as usize,
            block: bytes[13] as usize,
            tail: u16_at(14) as usize,
            sent: u32_at(16),
        };
        let p = &bytes[20..];
        if h.frame == 0 || !(1..=PAYLOAD).contains(&h.tail) || h.k == 0 {
            return None;
        }
        if h.parity() {
            if h.k > 100 || h.k + h.r > 255 || h.index >= h.r {
                return None;
            }
            // A short block must be the last; a singleton's parity is only tail bytes.
            if p.len() != if h.k == 1 { h.tail } else { PAYLOAD } {
                return None;
            }
        } else {
            if h.k > 25600 || h.index >= h.k || h.block != h.index / 100 || h.r + h.k.min(100) > 255
            {
                return None;
            }
            if p.len() != if h.index + 1 == h.k { h.tail } else { PAYLOAD } {
                return None;
            }
        }
        Some((h, p))
    }
    fn parity(self) -> bool {
        self.flags & 4 != 0
    }
    fn key(self) -> bool {
        self.flags & 1 != 0
    }
}

struct Block {
    k: usize,
    parity: BTreeMap<usize, Vec<u8>>,
}
struct Frame {
    key: bool,
    flags: u8,
    r: usize,
    tail: usize,
    born: u64,
    n: Option<usize>,
    data: BTreeMap<usize, Vec<u8>>,
    blocks: BTreeMap<usize, Block>,
    originals: BTreeSet<usize>,
    rebuilt: bool,
    complete: Option<u64>,
}
impl Frame {
    fn new(h: Header, now: u64) -> Self {
        Self {
            key: h.key(),
            flags: h.flags & !4,
            r: h.r,
            tail: h.tail,
            born: now,
            n: None,
            data: BTreeMap::new(),
            blocks: BTreeMap::new(),
            originals: BTreeSet::new(),
            rebuilt: false,
            complete: None,
        }
    }
    fn bytes(&self) -> usize {
        self.data.values().map(Vec::len).sum::<usize>()
            + self
                .blocks
                .values()
                .flat_map(|b| b.parity.values())
                .map(Vec::len)
                .sum::<usize>()
    }
    fn insert(&mut self, h: Header, p: &[u8], now: u64) {
        if self.flags != h.flags & !4 || self.r != h.r || self.tail != h.tail {
            return;
        }
        let n = if !h.parity() {
            Some(h.k)
        } else if h.k < 100 {
            Some(h.block * 100 + h.k)
        } else {
            None
        };
        if let Some(n) = n {
            if self.n.is_some_and(|old| old != n)
                || self.data.keys().any(|&i| i >= n)
                || self
                    .blocks
                    .iter()
                    .any(|(&b, v)| b * 100 >= n || v.k != (n - b * 100).min(100))
            {
                return;
            }
            self.n = Some(n);
        }
        if self.complete.is_some() {
            if !h.parity() {
                self.originals.insert(h.index);
            }
            return;
        }
        if h.parity() {
            if self
                .n
                .is_some_and(|n| h.block * 100 >= n || h.k != (n - h.block * 100).min(100))
            {
                return;
            }
            let b = self.blocks.entry(h.block).or_insert_with(|| Block {
                k: h.k,
                parity: BTreeMap::new(),
            });
            if b.k != h.k {
                return;
            }
            b.parity.entry(h.index).or_insert_with(|| p.to_vec());
        } else if let std::collections::btree_map::Entry::Vacant(e) = self.data.entry(h.index) {
            e.insert(p.to_vec());
            self.originals.insert(h.index);
        }
        if !h.parity() {
            self.originals.insert(h.index);
        }
        let Some(n) = self.n else {
            return;
        };
        for (&b, block) in &self.blocks {
            let start = b * 100;
            let missing = (start..start + block.k)
                .filter(|i| !self.data.contains_key(i))
                .count();
            if missing == 0 || missing > block.parity.len() {
                continue;
            }
            let mut data: Vec<_> = (start..start + block.k)
                .map(|i| self.data.get(&i).cloned())
                .collect();
            if rebuild(
                &mut data,
                &block.parity,
                if n == start + 1 { self.tail } else { PAYLOAD },
            ) {
                self.rebuilt = true;
                for (offset, d) in data.into_iter().enumerate() {
                    let i = start + offset;
                    let mut d = d.unwrap();
                    if i + 1 == n {
                        d.truncate(self.tail);
                    }
                    self.data.insert(i, d);
                }
            }
        }
        if self.data.len() == n {
            self.complete = Some(now);
        }
    }
    fn unit(&self) -> Vec<u8> {
        self.data.values().flatten().copied().collect()
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct Counters {
    pub completed: u64,
    pub parity: u64,
    pub lost: u64,
    pub expected: u64,
    pub received: u64,
    pub reports: u64,
    pub fb_bytes: u64,
    /// Generation 3: losses that started a wait.
    pub nacks: u64,
    /// Generation 3: recovery frames handed on to end a wait.
    pub recov: u64,
    /// Generation 3: waits ended by a keyframe.
    pub key_end: u64,
    /// Generation 3: sum of wait time, loss to resume (µs).
    pub wait_us: u64,
}
/// A generation 3 wait that ended (TEST ONLY log line in Kotlin).
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct WaitEnd {
    pub loss: u32,
    pub recovery: bool,
    pub wait_us: u64,
}
#[derive(Debug, PartialEq)]
pub enum Event {
    Frame(Vec<u8>),
    Loss,
}
struct FrameReport {
    first_us: u32,
    last_us: u32,
    received: u16,
    expected: u16,
}
struct ClosedFrame {
    closed_at_us: u64,
    epoch: u16,
    frame: u32,
    expected: u64,
    received: u64,
}
// Receipt bitmaps survive hand-off until the next report, so a reordered original arriving
// after parity completed a frame is still received, not spuriously reported as packet loss.
struct Receipt {
    n: usize,
    flags: u8,
    tail: usize,
    r: usize,
    bits: Vec<u64>,
}
impl Receipt {
    fn receive(&mut self, h: Header) -> bool {
        if h.parity()
            || h.k != self.n
            || h.flags != self.flags
            || h.tail != self.tail
            || h.r != self.r
        {
            return false;
        }
        let mask = 1u64 << (h.index % 64);
        let slot = &mut self.bits[h.index / 64];
        let fresh = *slot & mask == 0;
        *slot |= mask;
        fresh
    }
}
#[derive(Default)]
pub struct Reassembler {
    epoch: Option<u16>,
    next: u64,
    frames: BTreeMap<u32, Frame>,
    events: VecDeque<Event>,
    receipts: BTreeMap<(u16, u32), Receipt>,
    waiting: bool,
    epoch_startup: bool,
    request_at: u64,
    counters: Counters,
    fb_seq: u16,
    highest: u32,
    completed: u32,
    completed_bitmap: u32,
    fb_entries: BTreeMap<u32, FrameReport>,
    closed_frames: VecDeque<ClosedFrame>,
    first_datagram_us: Option<u64>,
    last_datagram_us: Option<u64>,
    last_report_us: Option<u64>,
    completed_since_report: bool,
    gen3: bool,
    decoded: u32,
    decoded_bitmap: u32,
    decoded_set: VecDeque<u32>,
    nack: Option<u32>,
    wait: Option<(u64, u32)>,
    report_now: bool,
    wait_ends: VecDeque<WaitEnd>,
}
impl Reassembler {
    /// The negotiated QUIC generation; below 3 the reassembler is step 2's, byte for byte.
    pub fn set_generation(&mut self, generation: u32) {
        self.gen3 = generation >= 3;
    }
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn push(&mut self, bytes: &[u8], now_ms: u64) {
        self.push_us(bytes, now_ms.saturating_mul(1000));
    }
    pub fn push_us(&mut self, bytes: &[u8], now_us: u64) {
        let Some((h, p)) = Header::parse(bytes) else {
            return;
        };
        let _sent = h.sent; // reserved for step 3 delay estimates, never compared across clocks
        if let Some(epoch) = self.epoch {
            // Serial arithmetic also permits the u16 epoch to wrap on a long-lived session.
            if h.epoch != epoch && h.epoch.wrapping_sub(epoch) >= 0x8000 {
                return;
            }
        }
        if self.epoch != Some(h.epoch) {
            let old = std::mem::take(&mut self.frames);
            for (id, f) in old {
                self.account(id, &f, now_us);
            }
            self.epoch = Some(h.epoch);
            self.next = 1;
            self.waiting = true;
            self.epoch_startup = true;
            self.request_at = now_us + RETRY_US;
            self.events.clear();
            self.highest = 0;
            self.completed = 0;
            self.completed_bitmap = 0;
            self.fb_entries.clear();
            self.completed_since_report = false;
            self.decoded = 0;
            self.decoded_bitmap = 0;
            self.decoded_set.clear();
            // Frame numbers are per epoch; a wait carries on until the new epoch's keyframe.
            self.nack = None;
        }
        self.first_datagram_us.get_or_insert(now_us);
        self.last_datagram_us = Some(now_us);
        self.highest = self.highest.max(h.frame);
        self.record_arrival(h, now_us);
        if (h.frame as u64) < self.next {
            if self
                .receipts
                .get_mut(&(h.epoch, h.frame))
                .is_some_and(|r| r.receive(h))
            {
                self.counters.received += 1;
                if let Some(c) = self
                    .closed_frames
                    .iter_mut()
                    .rev()
                    .find(|c| c.epoch == h.epoch && c.frame == h.frame)
                {
                    c.received = (c.received + 1).min(c.expected);
                }
            }
            return;
        }
        let f = self
            .frames
            .entry(h.frame)
            .or_insert_with(|| Frame::new(h, now_us));
        let was_complete = f.complete.is_some();
        f.insert(h, p, now_us);
        if !was_complete && f.complete.is_some() {
            self.counters.completed += 1;
            if f.rebuilt {
                self.counters.parity += 1;
            }
            self.record_completed(h.frame);
            self.completed_since_report = true;
        }
        self.advance_us(now_us);
    }
    fn record_arrival(&mut self, h: Header, now_us: u64) {
        let known_nr = if !h.parity() {
            Some((h.k, h.r))
        } else if h.k < 100 {
            Some((h.block * 100 + h.k, h.r))
        } else {
            self.frames
                .get(&h.frame)
                .and_then(|f| f.n.map(|n| (n, f.r)))
                .or_else(|| self.receipts.get(&(h.epoch, h.frame)).map(|r| (r.n, r.r)))
        };
        let expected =
            known_nr.map(|(n, r)| (n + n.div_ceil(100) * r).min(u16::MAX as usize) as u16);
        let ts = now_us as u32;
        self.fb_entries
            .entry(h.frame)
            .and_modify(|e| {
                e.last_us = ts;
                e.received = e.received.saturating_add(1);
                if e.expected == 0 {
                    if let Some(exp) = expected {
                        e.expected = exp;
                    }
                }
            })
            .or_insert(FrameReport {
                first_us: ts,
                last_us: ts,
                received: 1,
                expected: expected.unwrap_or(0),
            });
    }
    fn record_completed(&mut self, frame: u32) {
        if self.completed == 0 {
            self.completed = frame;
            self.completed_bitmap = 1;
        } else if frame > self.completed {
            let shift = frame - self.completed;
            self.completed_bitmap = if shift >= 32 {
                1
            } else {
                (self.completed_bitmap << shift) | 1
            };
            self.completed = frame;
        } else {
            let diff = self.completed - frame;
            if diff < 32 {
                self.completed_bitmap |= 1u32 << diff;
            }
        }
    }
    fn prune_closed(&mut self, now_us: u64) {
        while self
            .closed_frames
            .front()
            .is_some_and(|c| now_us.saturating_sub(c.closed_at_us) > LOSS_WINDOW_US)
        {
            self.closed_frames.pop_front();
        }
    }
    fn account(&mut self, id: u32, f: &Frame, now_us: u64) {
        // No packet count can be inferred for an entirely absent frame. Parity-only full
        // blocks reveal a lower bound, not N; count only the data slots we know existed.
        let expected = f.n.unwrap_or_else(|| {
            f.blocks
                .iter()
                .map(|(&b, v)| b * 100 + v.k)
                .max()
                .unwrap_or(0)
        });
        let received = f.originals.len() as u64;
        self.counters.expected += expected as u64;
        self.counters.received += received;
        if expected > 0 {
            self.prune_closed(now_us);
            self.closed_frames.push_back(ClosedFrame {
                closed_at_us: now_us,
                epoch: self.epoch.unwrap(),
                frame: id,
                expected: expected as u64,
                received: received.min(expected as u64),
            });
        }
        if let Some(n) = f.n {
            let mut receipt = Receipt {
                n,
                flags: f.flags,
                tail: f.tail,
                r: f.r,
                bits: vec![0; n.div_ceil(64)],
            };
            for &i in &f.originals {
                receipt.bits[i / 64] |= 1u64 << (i % 64);
            }
            self.receipts.insert((self.epoch.unwrap(), id), receipt);
            // Payloads still obey 64 frames / 8 MB. Accounting-only bitmaps are bounded too.
            while self.receipts.len() > 256 {
                self.receipts.pop_first();
            }
        }
    }
    fn abandon_before(&mut self, until: u64, now_us: u64, request: bool) {
        if until <= self.next {
            return;
        }
        let ids: Vec<_> = self
            .frames
            .keys()
            .copied()
            .take_while(|&id| (id as u64) < until)
            .collect();
        let mut lost = until - self.next;
        let first_lost = (self.next..until)
            .find(|&id| !self.frames.get(&(id as u32)).is_some_and(|f| f.complete.is_some()))
            .map(|id| id as u32);
        for id in ids {
            let f = self.frames.remove(&id).unwrap();
            if f.complete.is_some() {
                lost -= 1;
            }
            self.account(id, &f, now_us);
        }
        self.next = until;
        if lost != 0 {
            self.counters.lost += lost;
            self.waiting = true;
            if self.gen3 {
                // Generation 3: nack at once; kind 44 only 500 ms on (advance_us), then every 500 ms.
                if request && self.nack.is_none() {
                    let first = first_lost.unwrap_or(self.next as u32);
                    self.nack = Some(first);
                    self.report_now = true;
                    if self.wait.is_none() {
                        self.counters.nacks += 1;
                        self.wait = Some((now_us, first));
                        if !self.epoch_startup {
                            self.request_at = now_us + RETRY_US;
                        }
                    }
                }
            } else if request && (!self.epoch_startup || now_us >= self.request_at) {
                self.events.push_back(Event::Loss);
                self.request_at = now_us + RETRY_US;
            }
        }
    }
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn advance(&mut self, now_ms: u64) {
        self.advance_us(now_ms.saturating_mul(1000));
    }
    pub fn advance_us(&mut self, now_us: u64) {
        loop {
            if let Some(f) = self
                .frames
                .get(&(self.next as u32))
                .filter(|f| f.complete.is_some())
            {
                let key = f.key;
                let id = self.next as u32;
                let f = self.frames.remove(&id).unwrap();
                self.account(id, &f, now_us);
                self.next += 1;
                let unit = f.unit();
                if self.waiting && (key || self.accepts_recovery(&f, &unit)) {
                    self.waiting = false;
                    if key {
                        self.epoch_startup = false;
                    }
                    self.end_wait(!key, now_us);
                }
                if !self.waiting {
                    self.note_decoded(id);
                    self.events.push_back(Event::Frame(unit));
                }
                continue;
            }
            if let Some((&id, _)) = self.frames.iter().find(|(_, f)| {
                f.complete.is_some()
                    && (f.key
                        || (self.waiting
                            && self.gen3
                            && f.flags & 2 != 0
                            && self.accepts_recovery(f, &f.unit())))
            }) {
                // A complete keyframe (or, waiting in generation 3, an acceptable recovery
                // frame) already satisfies recovery: don't request another.
                self.abandon_before(id as u64, now_us, false);
                continue;
            }
            let later = self
                .frames
                .iter()
                .filter(|(_, f)| f.complete.is_some())
                .min_by_key(|(_, f)| f.complete.unwrap())
                .map(|(&id, f)| (id, f.complete.unwrap()));
            if let Some((id, completed)) = later {
                if now_us.saturating_sub(completed) >= LATE_DEADLINE_US {
                    self.abandon_before(id as u64, now_us, true);
                    continue;
                }
            }
            let expired = self
                .frames
                .iter()
                .filter(|(_, f)| now_us.saturating_sub(f.born) >= EXPIRY_US)
                .map(|(&id, _)| id)
                .max();
            let oversized = self.frames.len() > MAX_FRAMES
                || self.frames.values().map(Frame::bytes).sum::<usize>() > MAX_BYTES;
            if let Some(id) =
                expired.or_else(|| oversized.then(|| *self.frames.first_key_value().unwrap().0))
            {
                self.abandon_before(id as u64 + 1, now_us, true);
                continue;
            }
            break;
        }
        if self.waiting && now_us >= self.request_at {
            self.events.push_back(Event::Loss);
            self.request_at = now_us + RETRY_US;
        }
    }
    /// Build a type 2 feedback datagram (section 6.1) if a video datagram arrived in the last 2 s.
    pub fn feedback(&mut self, now_us: u64) -> Option<Vec<u8>> {
        let last = self.last_datagram_us?;
        if now_us.saturating_sub(last) >= SILENCE_US {
            return None;
        }
        self.prune_closed(now_us);
        let (expected, received) = self
            .closed_frames
            .iter()
            .fold((0u64, 0u64), |(e, r), c| (e + c.expected, r + c.received));
        let lost = expected.saturating_sub(received);
        let loss_permille = if expected == 0 {
            0u16
        } else {
            ((lost as u128 * 1000) / expected as u128).min(1000) as u16
        };

        self.fb_seq = self.fb_seq.wrapping_add(1);
        self.last_report_us = Some(now_us);
        self.completed_since_report = false;

        let entries = std::mem::take(&mut self.fb_entries);
        // Version 2's 8-byte trailer leaves room for one entry fewer (33 + 66 × 16 = 1089).
        let max = if self.gen3 { MAX_FEEDBACK_ENTRIES - 1 } else { MAX_FEEDBACK_ENTRIES };
        let skip = entries.len().saturating_sub(max);
        let count = entries.len() - skip;
        let mut out = Vec::with_capacity(33 + count * 16);
        out.push(2);
        out.push(if self.gen3 { 2 } else { 1 });
        out.extend(self.fb_seq.to_be_bytes());
        out.extend(self.epoch.unwrap_or(0).to_be_bytes());
        out.extend(self.highest.to_be_bytes());
        out.extend(self.completed.to_be_bytes());
        out.extend(self.completed_bitmap.to_be_bytes());
        let nack = match self.nack {
            Some(f) if self.gen3 && self.waiting => f,
            _ => 0xFFFF_FFFF,
        };
        out.extend(nack.to_be_bytes());
        out.extend(loss_permille.to_be_bytes());
        out.push(count as u8);
        for (frame, e) in entries.into_iter().skip(skip) {
            out.extend(frame.to_be_bytes());
            out.extend(e.first_us.to_be_bytes());
            out.extend(e.last_us.to_be_bytes());
            out.extend(e.received.to_be_bytes());
            out.extend(e.expected.to_be_bytes());
        }
        if self.gen3 {
            out.extend(self.decoded.to_be_bytes());
            out.extend(self.decoded_bitmap.to_be_bytes());
        }
        self.report_now = false;
        debug_assert!(out.len() <= 1100);
        self.counters.reports += 1;
        self.counters.fb_bytes += out.len() as u64;
        Some(out)
    }
    /// Cadence: every 50 ms while datagrams arrived in the last 2 s, plus right after a frame
    /// completes if >= 20 ms have passed since the last report.
    pub fn maybe_feedback(&mut self, now_us: u64) -> Option<Vec<u8>> {
        let last = self.last_datagram_us?;
        if now_us.saturating_sub(last) >= SILENCE_US {
            return None;
        }
        let due = (self.gen3 && self.report_now) || match self.last_report_us {
            Some(prev) => {
                let elapsed = now_us.saturating_sub(prev);
                elapsed >= REPORT_INTERVAL_US
                    || (self.completed_since_report && elapsed >= REPORT_COMPLETE_MIN_US)
            }
            None => {
                self.completed_since_report
                    || self
                        .first_datagram_us
                        .is_some_and(|first| now_us.saturating_sub(first) >= REPORT_INTERVAL_US)
            }
        };
        if due {
            self.feedback(now_us)
        } else {
            None
        }
    }
    /// Generation 3: a recovery frame (flags bit1) whose unit `ref` (bytes 4..8) is a frame
    /// handed on in this epoch.
    fn accepts_recovery(&self, f: &Frame, unit: &[u8]) -> bool {
        self.gen3
            && f.flags & 2 != 0
            && unit.len() >= 8
            && self
                .decoded_set
                .contains(&u32::from_be_bytes(unit[4..8].try_into().unwrap()))
    }
    fn end_wait(&mut self, recovery: bool, now_us: u64) {
        self.nack = None;
        let Some((since, loss)) = self.wait.take() else {
            return;
        };
        let wait_us = now_us.saturating_sub(since);
        if recovery {
            self.counters.recov += 1;
        } else {
            self.counters.key_end += 1;
        }
        self.counters.wait_us += wait_us;
        if self.wait_ends.len() >= 32 {
            self.wait_ends.pop_front();
        }
        self.wait_ends.push_back(WaitEnd {
            loss,
            recovery,
            wait_us,
        });
    }
    fn note_decoded(&mut self, frame: u32) {
        if self.decoded_set.len() >= 64 {
            self.decoded_set.pop_front();
        }
        self.decoded_set.push_back(frame);
        if self.decoded == 0 || frame.wrapping_sub(self.decoded) >= 32 {
            self.decoded_bitmap = 1;
        } else {
            self.decoded_bitmap = (self.decoded_bitmap << frame.wrapping_sub(self.decoded)) | 1;
        }
        self.decoded = frame;
    }
    pub fn take_wait_ends(&mut self) -> Vec<WaitEnd> {
        self.wait_ends.drain(..).collect()
    }
    pub fn pop(&mut self) -> Option<Event> {
        self.events.pop_front()
    }
    pub fn take_counters(&mut self) -> Counters {
        // Receipts stay (bounded to 256): a late original after this read must still
        // correct the rolling loss window that feedback reports.
        std::mem::take(&mut self.counters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hex(v: &[u8]) -> String {
        v.iter().map(|b| format!("{b:02x}")).collect()
    }
    #[test]
    fn exact_contract_vector() {
        let d = vec![
            (0..10).collect(),
            (0..10).map(|i| i * 7 + 3).collect(),
            vec![255, 0, 128, 1],
        ];
        let p = encode(&d, 2);
        assert_eq!(hex(&p[0]), "70f1f30c76109aec6026");
        assert_eq!(hex(&p[1]), "50454040a0ea86955ca4");
        assert_eq!(coefficient(3, 0, 0), 244);
        assert_eq!(coefficient(3, 1, 2), 122);
        assert_eq!(mul(0x53, 0xca), 143);
        assert_eq!(inverse(0x53), 140);
    }
    #[test]
    fn every_small_block_erasure_pattern() {
        for k in 1..=6 {
            for r in 0..=3 {
                let d: Vec<Vec<u8>> = (0..k)
                    .map(|i| (0..17).map(|j| (i * 41 + j * 7) as u8).collect())
                    .collect();
                let p = encode(&d, r);
                for mask in 0u32..1 << (k + r) {
                    if mask.count_ones() as usize > r {
                        continue;
                    }
                    let mut data: Vec<_> = d
                        .iter()
                        .enumerate()
                        .map(|(i, v)| (mask & (1 << i) == 0).then(|| v.clone()))
                        .collect();
                    let parity = p
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| mask & (1 << (k + j)) == 0)
                        .map(|(j, v)| (j, v.clone()))
                        .collect();
                    assert!(rebuild(&mut data, &parity, 17));
                    assert_eq!(data.into_iter().map(Option::unwrap).collect::<Vec<_>>(), d);
                }
            }
        }
    }
    fn packet(
        epoch: u16,
        frame: u32,
        key: bool,
        parity: bool,
        index: usize,
        k: usize,
        r: usize,
        block: usize,
        tail: usize,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut v = vec![1, u8::from(key) | if parity { 4 } else { 0 }];
        v.extend(epoch.to_be_bytes());
        v.extend(frame.to_be_bytes());
        v.extend((index as u16).to_be_bytes());
        v.extend((k as u16).to_be_bytes());
        v.extend([r as u8, block as u8]);
        v.extend((tail as u16).to_be_bytes());
        v.extend(123u32.to_be_bytes());
        v.extend(payload);
        v
    }
    fn packets(epoch: u16, frame: u32, key: bool, n: usize, r: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
        let unit: Vec<_> = (0..(n - 1) * PAYLOAD + 37)
            .map(|i| (i * 13 + frame as usize) as u8)
            .collect();
        let d: Vec<_> = unit.chunks(PAYLOAD).map(|p| p.to_vec()).collect();
        let mut out: Vec<_> = d
            .iter()
            .enumerate()
            .map(|(i, p)| packet(epoch, frame, key, false, i, n, r, i / 100, 37, p))
            .collect();
        for (b, block) in d.chunks(100).enumerate() {
            for (j, p) in encode(block, r).iter().enumerate() {
                out.push(packet(epoch, frame, key, true, j, block.len(), r, b, 37, p));
            }
        }
        (unit, out)
    }
    fn feed(v: &mut Reassembler, ps: &[Vec<u8>], now: u64) {
        for p in ps {
            v.push(p, now);
        }
    }
    fn drain(v: &mut Reassembler) -> Vec<Event> {
        std::iter::from_fn(|| v.pop()).collect()
    }
    #[test]
    fn every_small_frame_loss_pattern_including_all_data() {
        for n in 1..=4 {
            let (unit, ps) = packets(1, 1, true, n, 2);
            for mask in 0u32..1 << ps.len() {
                if mask.count_ones() > 2 {
                    continue;
                }
                let mut v = Reassembler::default();
                for (i, p) in ps.iter().enumerate().rev() {
                    if mask & (1 << i) == 0 {
                        v.push(p, 0);
                    }
                }
                assert_eq!(
                    drain(&mut v),
                    vec![Event::Frame(unit.clone())],
                    "n={n} mask={mask}"
                );
            }
        }
    }
    #[test]
    fn random_multiblock_keyframes_with_tail_and_parity_loss() {
        let mut seed = 0x12345678u32;
        for n in [101, 200, 237] {
            let (unit, ps) = packets(1, 1, true, n, 20);
            for _ in 0..5 {
                let mut groups: BTreeMap<usize, Vec<Vec<u8>>> = BTreeMap::new();
                for p in &ps {
                    groups.entry(p[13] as usize).or_default().push(p.clone());
                }
                let mut received = Vec::new();
                for (_, mut group) in groups {
                    for i in (1..group.len()).rev() {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        group.swap(i, seed as usize % (i + 1));
                    }
                    received.extend(group.into_iter().skip(20));
                }
                received.reverse();
                let mut v = Reassembler::default();
                feed(&mut v, &received, 0);
                assert_eq!(drain(&mut v), vec![Event::Frame(unit.clone())]);
                assert_eq!(v.take_counters().parity, 1);
            }
        }
    }
    #[test]
    fn ordering_duplicates_and_twenty_ms_from_later_completion() {
        let mut v = Reassembler::default();
        let (one, p1) = packets(1, 1, true, 1, 0);
        feed(&mut v, &p1, 0);
        feed(&mut v, &p1, 1);
        let (two, p2) = packets(1, 2, false, 2, 0);
        let (three, p3) = packets(1, 3, false, 1, 0);
        feed(&mut v, &p3, 10);
        v.advance(29);
        assert_eq!(drain(&mut v), vec![Event::Frame(one)]);
        feed(&mut v, &p2, 29);
        assert_eq!(drain(&mut v), vec![Event::Frame(two), Event::Frame(three)]);
        feed(&mut v, &p2, 40);
        assert!(drain(&mut v).is_empty());
        assert_eq!(
            v.take_counters(),
            Counters {
                completed: 3,
                expected: 4,
                received: 4,
                ..Counters::default()
            }
        );
    }
    #[test]
    fn gap_loss_suppresses_deltas_and_retries_until_keyframe() {
        let mut v = Reassembler::default();
        feed(&mut v, &packets(1, 1, true, 1, 0).1, 0);
        drain(&mut v);
        feed(&mut v, &packets(1, 3, false, 1, 0).1, 10);
        v.advance(29);
        assert!(drain(&mut v).is_empty());
        v.advance(30);
        assert_eq!(drain(&mut v), vec![Event::Loss]);
        v.advance(529);
        assert!(drain(&mut v).is_empty());
        v.advance(530);
        assert_eq!(drain(&mut v), vec![Event::Loss]);
        feed(&mut v, &packets(1, 4, false, 1, 0).1, 540);
        assert!(drain(&mut v).is_empty());
        let (unit, ps) = packets(1, 6, true, 1, 0);
        feed(&mut v, &ps, 550);
        assert_eq!(drain(&mut v), vec![Event::Frame(unit)]);
        v.advance(2000);
        assert!(drain(&mut v).is_empty());
        assert_eq!(v.take_counters().lost, 2);
    }
    #[test]
    fn incomplete_loss_and_keyframe_ends_wait_immediately() {
        let mut v = Reassembler::default();
        feed(&mut v, &packets(1, 1, true, 1, 0).1, 0);
        drain(&mut v);
        let p2 = packets(1, 2, false, 2, 0).1;
        feed(&mut v, &p2[..1], 5);
        let (unit, p3) = packets(1, 3, true, 1, 0);
        feed(&mut v, &p3, 10);
        assert_eq!(drain(&mut v), vec![Event::Frame(unit)]);
        assert_eq!(v.take_counters().lost, 1);
        feed(&mut v, &p2[1..], 11);
        assert!(drain(&mut v).is_empty());
    }
    #[test]
    fn epoch_change_drops_old_waits_500ms_and_wraps() {
        let mut v = Reassembler::default();
        feed(&mut v, &packets(65535, 1, true, 2, 0).1[..1], 0);
        feed(&mut v, &packets(0, 2, false, 1, 0).1, 10);
        feed(&mut v, &packets(65535, 1, true, 2, 0).1, 11);
        assert!(drain(&mut v).is_empty());
        // New epochs get 500ms for their first keyframe, including an initial gap.
        v.advance(30);
        assert!(drain(&mut v).is_empty());
        let (unit, ps) = packets(0, 3, true, 1, 0);
        feed(&mut v, &ps, 31);
        assert_eq!(drain(&mut v), vec![Event::Frame(unit)]);
        let mut fresh = Reassembler::default();
        feed(&mut fresh, &packets(2, 1, true, 2, 0).1[..1], 0);
        fresh.advance(499);
        assert!(drain(&mut fresh).is_empty());
        fresh.advance(500);
        assert_eq!(drain(&mut fresh), vec![Event::Loss]);
    }
    #[test]
    fn bounds_expiry_and_no_resurrection() {
        let mut v = Reassembler::default();
        for id in 1..=65 {
            feed(&mut v, &packets(1, id, true, 2, 0).1[..1], 0);
        }
        assert!(v.frames.len() <= 64);
        assert_eq!(v.next, 2);
        v.advance(1000);
        assert!(v.frames.is_empty());
        assert_eq!(v.next, 66);
        feed(&mut v, &packets(1, 1, true, 2, 0).1, 1001);
        assert!(v.frames.is_empty());
        let mut v = Reassembler::default();
        let ps = packets(1, 1, true, 8000, 0).1;
        feed(&mut v, &ps[..7999], 0);
        assert!(v.frames.values().map(Frame::bytes).sum::<usize>() <= MAX_BYTES);
        assert!(v.next > 1);
    }
    #[test]
    fn malformed_headers_and_conflicting_metadata_are_ignored() {
        let (_, ps) = packets(1, 1, true, 2, 1);
        for len in 0..20 {
            assert!(Header::parse(&ps[0][..len]).is_none());
        }
        for (offset, value) in [(0, 2), (13, 1), (14, 255), (12, 255)] {
            let mut p = ps[0].clone();
            p[offset] = value;
            assert!(Header::parse(&p).is_none());
        }
        let mut v = Reassembler::default();
        v.push(&ps[0], 0);
        let mut bad = ps[1].clone();
        bad[1] = 0;
        v.push(&bad, 1);
        assert!(drain(&mut v).is_empty());
        v.push(&ps[1], 2);
        assert!(matches!(v.pop(), Some(Event::Frame(_))));
    }
    #[test]
    fn parity_does_not_count_late_originals_as_loss_or_count_duplicates() {
        let (_, ps) = packets(1, 1, true, 3, 2);
        let mut v = Reassembler::default();
        feed(&mut v, &ps[1..], 0);
        assert!(matches!(v.pop(), Some(Event::Frame(_))));
        v.push(&ps[0], 5);
        v.push(&ps[0], 6);
        assert_eq!(
            v.take_counters(),
            Counters {
                completed: 1,
                parity: 1,
                expected: 3,
                received: 3,
                lost: 0,
                ..Counters::default()
            }
        );
        v.push(&ps[0], 7);
        assert_eq!(v.take_counters(), Counters::default());
    }
    #[test]
    fn incomplete_frame_deadline_is_later_completion_not_first_packet() {
        let mut v = Reassembler::default();
        feed(&mut v, &packets(1, 1, true, 1, 0).1, 0);
        drain(&mut v);
        feed(&mut v, &packets(1, 2, false, 2, 0).1[..1], 1);
        feed(&mut v, &packets(1, 3, false, 2, 0).1[..1], 10);
        v.advance(100);
        assert!(drain(&mut v).is_empty());
        feed(&mut v, &packets(1, 3, false, 2, 0).1[1..], 100);
        v.advance(119);
        assert!(drain(&mut v).is_empty());
        v.advance(120);
        assert_eq!(drain(&mut v), vec![Event::Loss]);
        assert_eq!(v.take_counters().lost, 1);
    }
    #[test]
    fn held_frame_originals_after_block_repair_are_counted() {
        let (_, ps) = packets(1, 2, false, 101, 2);
        let mut v = Reassembler::default();
        feed(&mut v, &packets(1, 1, true, 1, 0).1, 0);
        drain(&mut v);
        v.take_counters();
        // Repair block 0, then receive its original before completing block 1.
        feed(&mut v, &ps[1..100], 1);
        v.push(&ps[101], 2);
        v.push(&ps[0], 3);
        v.push(&ps[100], 4);
        assert!(matches!(v.pop(), Some(Event::Frame(_))));
        let c = v.take_counters();
        assert_eq!(c.received, 101);
        assert_eq!(c.expected, 101);
        assert_eq!(c.parity, 1);
    }
    #[test]
    fn feedback_exact_contract_vector() {
        let mut v = Reassembler::default();
        // Close frame 36 with 3 lost out of 246 data packets, then complete frames 37..=40 (1 packet each).
        // Total closed over the last 1 s: 250 expected, 247 received -> 3/250 = 12 ‰.
        // Completed frames: 37, 38, 39, 40 -> completed = 40, bitmap = 0x0000_000F (frame 36 missing).
        let p36 = packets(3, 36, false, 246, 0).1;
        for p in &p36[..243] {
            v.push_us(p, 500_000);
        }
        v.push_us(&packets(3, 37, true, 1, 0).1[0], 600_000);
        v.push_us(&packets(3, 38, false, 1, 0).1[0], 700_000);
        v.push_us(&packets(3, 39, false, 1, 0).1[0], 800_000);
        v.push_us(&packets(3, 40, false, 1, 0).1[0], 900_000);
        // Flush prior frame entries and reset sequence so the vector report is seq 1.
        assert!(v.feedback(950_000).is_some());
        v.fb_seq = 0;

        // Frame 41: 7 of 8 packets received between 1_000_000 and 1_004_500 µs (still open).
        let p41 = packets(3, 41, false, 8, 0).1;
        let times = [
            1_000_000u64,
            1_000_750,
            1_001_500,
            1_002_250,
            1_003_000,
            1_003_750,
            1_004_500,
        ];
        for (p, &t) in p41[..7].iter().zip(&times) {
            v.push_us(p, t);
        }

        let fb = v.feedback(1_005_000).unwrap();
        assert_eq!(fb.len(), 41);
        assert_eq!(
            hex(&fb),
            "02010001000300000029000000280000000fffffffff000c0100000029000f4240000f53d400070008"
        );
    }
    #[test]
    fn feedback_arrival_time_u32_wraparound() {
        let mut v = Reassembler::default();
        let p = packets(1, 1, true, 3, 0).1;
        let t0 = (u32::MAX as u64) - 500;
        let t1 = (u32::MAX as u64) + 1; // wraps to 0
        let t2 = (u32::MAX as u64) + 1501; // wraps to 1500
        v.push_us(&p[0], t0);
        v.push_us(&p[1], t1);
        v.push_us(&p[2], t2);

        let fb = v.feedback(t2 + 100).unwrap();
        assert_eq!(fb.len(), 41);
        assert_eq!(fb[24], 1);
        let first = u32::from_be_bytes(fb[29..33].try_into().unwrap());
        let last = u32::from_be_bytes(fb[33..37].try_into().unwrap());
        assert_eq!(first, t0 as u32);
        assert_eq!(last, t2 as u32);
        assert_eq!(last.wrapping_sub(first), 2001);
        assert_eq!(u16::from_be_bytes(fb[37..39].try_into().unwrap()), 3);
        assert_eq!(u16::from_be_bytes(fb[39..41].try_into().unwrap()), 3);
    }
    #[test]
    fn feedback_caps_at_67_entries_dropping_oldest() {
        let mut v = Reassembler::default();
        for frame in 1..=70u32 {
            let p = packets(1, frame, frame == 1, 1, 0).1;
            v.push_us(&p[0], frame as u64 * 1000);
        }
        let fb = v.feedback(71_000).unwrap();
        assert_eq!(fb[24], 67);
        assert_eq!(fb.len(), 25 + 67 * 16);
        assert!(fb.len() <= 1100);
        for i in 0..67usize {
            let off = 25 + i * 16;
            let frame = u32::from_be_bytes(fb[off..off + 4].try_into().unwrap());
            assert_eq!(frame, (i + 4) as u32);
        }
    }
    #[test]
    fn feedback_none_after_two_seconds_of_silence_and_before_any_video() {
        let mut v = Reassembler::default();
        assert!(v.feedback(0).is_none());
        assert!(v.maybe_feedback(0).is_none());

        v.push_us(&packets(1, 1, true, 1, 0).1[0], 1_000_000);
        assert!(v.feedback(2_999_999).is_some());
        assert!(v.feedback(3_000_000).is_none());
        assert!(v.feedback(5_000_000).is_none());
        assert!(v.maybe_feedback(3_000_000).is_none());
    }
    #[test]
    fn feedback_clears_entries_and_counts_reports_and_bytes() {
        let mut v = Reassembler::default();
        v.push_us(&packets(1, 1, true, 1, 0).1[0], 10_000);
        let first = v.feedback(20_000).unwrap();
        assert_eq!(first.len(), 41);
        assert_eq!(u16::from_be_bytes(first[2..4].try_into().unwrap()), 1);
        assert_eq!(first[24], 1);

        // Second report within 2 s with no new packets has 0 entries and incremented seq.
        let second = v.feedback(70_000).unwrap();
        assert_eq!(second.len(), 25);
        assert_eq!(u16::from_be_bytes(second[2..4].try_into().unwrap()), 2);
        assert_eq!(second[24], 0);

        let c = v.take_counters();
        assert_eq!(c.reports, 2);
        assert_eq!(c.fb_bytes, 41 + 25);
    }
    #[test]
    fn feedback_cadence_50ms_and_20ms_on_completion() {
        let mut v = Reassembler::default();
        // Frame 1 completes at 10_000 -> first report fires immediately.
        v.push_us(&packets(1, 1, true, 1, 0).1[0], 10_000);
        assert!(v.maybe_feedback(10_000).is_some());

        // Frame 2 completes 19 ms later -> suppressed (< 20 ms).
        v.push_us(&packets(1, 2, false, 1, 0).1[0], 29_000);
        assert!(v.maybe_feedback(29_000).is_none());

        // At +20 ms since last report, completion triggers immediately.
        let fb = v.maybe_feedback(30_000).unwrap();
        assert_eq!(fb[24], 1);

        // Without another completion, nothing at +49 ms, fires at +50 ms.
        assert!(v.maybe_feedback(79_999).is_none());
        let fb = v.maybe_feedback(80_000).unwrap();
        assert_eq!(fb[24], 0);
    }
    #[test]
    fn feedback_counts_parity_and_unknown_expected_until_k_known() {
        let mut v = Reassembler::default();
        // 101 data packets + 2 parity per block -> total expected = 101 + 2 * 2 = 105.
        let (_, ps) = packets(1, 1, true, 101, 2);
        // Block 0 parity packet (k == 100) does not reveal N yet -> expected == 0.
        v.push_us(&ps[101], 1_000);
        let fb = v.feedback(2_000).unwrap();
        assert_eq!(u16::from_be_bytes(fb[37..39].try_into().unwrap()), 1);
        assert_eq!(u16::from_be_bytes(fb[39..41].try_into().unwrap()), 0);

        // Once a data packet arrives, expected becomes K + R*blocks = 105.
        v.push_us(&ps[0], 3_000);
        let fb = v.feedback(4_000).unwrap();
        assert_eq!(u16::from_be_bytes(fb[37..39].try_into().unwrap()), 1);
        assert_eq!(u16::from_be_bytes(fb[39..41].try_into().unwrap()), 105);

        // Complete a 2-packet frame with 1 parity packet; parity arriving after handoff is still counted.
        let (_, p2) = packets(1, 2, true, 2, 1);
        v.push_us(&p2[0], 10_000);
        v.push_us(&p2[1], 11_000);
        v.push_us(&p2[2], 12_000);
        let fb = v.feedback(13_000).unwrap();
        assert_eq!(u16::from_be_bytes(fb[37..39].try_into().unwrap()), 3);
        assert_eq!(u16::from_be_bytes(fb[39..41].try_into().unwrap()), 3);
    }

    /// One datagram, one unit: token = frame, then `ref`, then a few message bytes.
    fn unit_packet(epoch: u16, frame: u32, flags: u8, reference: u32) -> (Vec<u8>, Vec<u8>) {
        let mut unit = frame.to_be_bytes().to_vec();
        unit.extend(reference.to_be_bytes());
        unit.extend([9, 8, 7]);
        let mut v = vec![1, flags];
        v.extend(epoch.to_be_bytes());
        v.extend(frame.to_be_bytes());
        v.extend(0u16.to_be_bytes());
        v.extend(1u16.to_be_bytes());
        v.extend([0, 0]);
        v.extend((unit.len() as u16).to_be_bytes());
        v.extend(123u32.to_be_bytes());
        v.extend(&unit);
        (unit, v)
    }
    fn gen3() -> Reassembler {
        let mut v = Reassembler::default();
        v.set_generation(3);
        v
    }
    fn nack_of(fb: &[u8]) -> u32 {
        u32::from_be_bytes(fb[18..22].try_into().unwrap())
    }
    fn trailer(fb: &[u8]) -> (u32, u32) {
        let n = fb.len();
        (
            u32::from_be_bytes(fb[n - 8..n - 4].try_into().unwrap()),
            u32::from_be_bytes(fb[n - 4..].try_into().unwrap()),
        )
    }
    /// Frames 1 (key) and 2 handed on; 3 lost (half arrives), 4 complete at 10 ms; the
    /// 20 ms rule abandons 3 at 30 ms.
    fn gen3_loss_at_frame_3(v: &mut Reassembler) {
        let (u1, p1) = unit_packet(1, 1, 1, 0xFFFF_FFFF);
        let (u2, p2) = unit_packet(1, 2, 0, 0xFFFF_FFFF);
        v.push(&p1, 0);
        v.push(&p2, 1);
        assert_eq!(drain(v), vec![Event::Frame(u1), Event::Frame(u2)]);
        v.push(&packets(1, 3, false, 2, 0).1[0], 2);
        v.push(&unit_packet(1, 4, 0, 0xFFFF_FFFF).1, 10);
        v.advance(29);
        assert!(drain(v).is_empty());
    }
    #[test]
    fn feedback_v2_exact_contract_vector() {
        let mut v = gen3();
        v.epoch = Some(3);
        v.last_datagram_us = Some(0);
        v.fb_seq = 1;
        v.highest = 45;
        v.completed = 45;
        v.completed_bitmap = 3;
        v.waiting = true;
        v.nack = Some(43);
        v.decoded = 42;
        v.decoded_bitmap = 7;
        let fb = v.feedback(1000).unwrap();
        assert_eq!(fb.len(), 33);
        assert_eq!(
            hex(&fb),
            "020200020003".to_owned() + "0000002d0000002d000000030000002b0000000000002a00000007"
        );
    }
    #[test]
    fn gen3_nack_set_at_once_repeats_and_clears_on_recovery() {
        let mut v = gen3();
        gen3_loss_at_frame_3(&mut v);
        let before = v.feedback(25_000).unwrap();
        assert_eq!((before[1], nack_of(&before)), (2, 0xFFFF_FFFF));
        assert_eq!(trailer(&before), (2, 3));
        v.advance(30);
        // No kind 44 at the loss in generation 3; the report goes out at once (5 ms after the last).
        assert!(drain(&mut v).is_empty());
        let fb = v.maybe_feedback(30_000).unwrap();
        assert_eq!(nack_of(&fb), 3);
        assert!(v.maybe_feedback(31_000).is_none());
        let fb = v.maybe_feedback(80_000).unwrap();
        assert_eq!(nack_of(&fb), 3);
        assert_eq!(trailer(&fb), (2, 3));
        // Frame 5: a recovery frame from frame 2, which was handed on.
        let (u5, p5) = unit_packet(1, 5, 2, 2);
        v.push(&p5, 90);
        assert_eq!(drain(&mut v), vec![Event::Frame(u5)]);
        let fb = v.feedback(100_000).unwrap();
        assert_eq!(nack_of(&fb), 0xFFFF_FFFF);
        assert_eq!(trailer(&fb), (5, 0b11001));
        let (u6, p6) = unit_packet(1, 6, 0, 0xFFFF_FFFF);
        v.push(&p6, 100);
        assert_eq!(drain(&mut v), vec![Event::Frame(u6)]);
        let c = v.take_counters();
        assert_eq!((c.nacks, c.recov, c.key_end, c.wait_us), (1, 1, 0, 60_000));
        assert_eq!(
            v.take_wait_ends(),
            vec![WaitEnd {
                loss: 3,
                recovery: true,
                wait_us: 60_000
            }]
        );
    }
    #[test]
    fn gen3_recovery_with_unknown_ref_keeps_waiting_and_keyframe_ends_it() {
        let mut v = gen3();
        gen3_loss_at_frame_3(&mut v);
        v.advance(30);
        v.push(&unit_packet(1, 5, 2, 4).1, 40); // frame 4 was never handed on
        v.push(&unit_packet(1, 6, 2, 99).1, 41);
        assert!(drain(&mut v).is_empty());
        assert_eq!(nack_of(&v.feedback(50_000).unwrap()), 3);
        let (u7, p7) = unit_packet(1, 7, 1, 0xFFFF_FFFF);
        v.push(&p7, 130);
        assert_eq!(drain(&mut v), vec![Event::Frame(u7)]);
        assert_eq!(nack_of(&v.feedback(140_000).unwrap()), 0xFFFF_FFFF);
        let c = v.take_counters();
        assert_eq!((c.nacks, c.recov, c.key_end, c.wait_us), (1, 0, 1, 100_000));
        assert!(!v.take_wait_ends()[0].recovery);
    }
    #[test]
    fn gen3_recovery_frame_while_not_waiting_is_a_delta() {
        let mut v = gen3();
        let (u1, p1) = unit_packet(1, 1, 1, 0xFFFF_FFFF);
        let (u2, p2) = unit_packet(1, 2, 2, 77);
        v.push(&p1, 0);
        v.push(&p2, 1);
        assert_eq!(drain(&mut v), vec![Event::Frame(u1), Event::Frame(u2)]);
        assert_eq!(v.take_counters().recov, 0);
    }
    #[test]
    fn gen3_recovery_ref_must_be_from_this_epoch() {
        let mut v = gen3();
        let (u1, p1) = unit_packet(1, 1, 1, 0xFFFF_FFFF);
        v.push(&p1, 0);
        assert_eq!(drain(&mut v), vec![Event::Frame(u1)]);
        // Epoch 2 starts waiting for its keyframe; a recovery from epoch 1's frame 1 is refused.
        v.push(&unit_packet(2, 1, 2, 1).1, 10);
        assert!(drain(&mut v).is_empty());
    }
    #[test]
    fn gen3_kind_44_only_after_500ms_then_every_500ms() {
        let mut v = gen3();
        gen3_loss_at_frame_3(&mut v);
        v.advance(30);
        assert!(drain(&mut v).is_empty());
        v.advance(529);
        assert!(drain(&mut v).is_empty());
        v.advance(530);
        assert_eq!(drain(&mut v), vec![Event::Loss]);
        v.advance(1029);
        assert!(drain(&mut v).is_empty());
        v.advance(1030);
        assert_eq!(drain(&mut v), vec![Event::Loss]);
        // A second loss while waiting changes neither the nack nor the retry clock.
        v.push(&packets(1, 5, false, 2, 0).1[0], 1031);
        v.push(&unit_packet(1, 6, 0, 0xFFFF_FFFF).1, 1032);
        v.advance(1060);
        assert!(drain(&mut v).is_empty());
        assert_eq!(nack_of(&v.feedback(1_070_000).unwrap()), 3);
        assert_eq!(v.take_counters().nacks, 1);
    }
    #[test]
    fn gen2_report_stays_version_1_and_ignores_recovery_frames() {
        let mut v = Reassembler::default();
        v.set_generation(2);
        gen3_loss_at_frame_3(&mut v);
        v.advance(30);
        assert_eq!(drain(&mut v), vec![Event::Loss]);
        let fb = v.feedback(31_000).unwrap();
        assert_eq!((fb[1], nack_of(&fb), fb[24] as usize), (1, 0xFFFF_FFFF, 4));
        assert_eq!(fb.len(), 25 + 4 * 16);
        v.push(&unit_packet(1, 5, 2, 2).1, 40);
        assert!(drain(&mut v).is_empty());
        let c = v.take_counters();
        assert_eq!((c.nacks, c.recov, c.key_end, c.wait_us), (0, 0, 0, 0));
    }
    #[test]
    fn gen3_feedback_caps_at_66_entries_within_1100_bytes() {
        let mut v = Reassembler::default();
        v.set_generation(3);
        for f in 1..=80u32 {
            let (_, ps) = packets(1, f, f == 1, 1, 0);
            feed(&mut v, &ps, f as u64);
        }
        let fb = v.feedback(100_000).unwrap();
        assert_eq!(fb[24], 66);
        assert!(fb.len() <= 1100, "{}", fb.len());
    }
}
