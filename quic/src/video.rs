//! Generation 2 wire and reassembly. Time is supplied in monotonic milliseconds; no I/O/JNI.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
pub const PAYLOAD: usize = 1080;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FRAMES: usize = 64;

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
}
#[derive(Debug, PartialEq)]
pub enum Event {
    Frame(Vec<u8>),
    Loss,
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
}
impl Reassembler {
    pub fn push(&mut self, bytes: &[u8], now: u64) {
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
                self.account(id, &f);
            }
            self.epoch = Some(h.epoch);
            self.next = 1;
            self.waiting = true;
            self.epoch_startup = true;
            self.request_at = now + 500;
            self.events.clear();
        }
        if (h.frame as u64) < self.next {
            if self
                .receipts
                .get_mut(&(h.epoch, h.frame))
                .is_some_and(|r| r.receive(h))
            {
                self.counters.received += 1;
            }
            return;
        }
        let f = self
            .frames
            .entry(h.frame)
            .or_insert_with(|| Frame::new(h, now));
        let was_complete = f.complete.is_some();
        f.insert(h, p, now);
        if !was_complete && f.complete.is_some() {
            self.counters.completed += 1;
            if f.rebuilt {
                self.counters.parity += 1;
            }
        }
        self.advance(now);
    }
    fn account(&mut self, id: u32, f: &Frame) {
        // No packet count can be inferred for an entirely absent frame. Parity-only full
        // blocks reveal a lower bound, not N; count only the data slots we know existed.
        let expected = f.n.unwrap_or_else(|| {
            f.blocks
                .iter()
                .map(|(&b, v)| b * 100 + v.k)
                .max()
                .unwrap_or(0)
        });
        self.counters.expected += expected as u64;
        self.counters.received += f.originals.len() as u64;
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
    fn abandon_before(&mut self, until: u64, now: u64, request: bool) {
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
        for id in ids {
            let f = self.frames.remove(&id).unwrap();
            if f.complete.is_some() {
                lost -= 1;
            }
            self.account(id, &f);
        }
        self.next = until;
        if lost != 0 {
            self.counters.lost += lost;
            self.waiting = true;
            if request && (!self.epoch_startup || now >= self.request_at) {
                self.events.push_back(Event::Loss);
                self.request_at = now + 500;
            }
        }
    }
    pub fn advance(&mut self, now: u64) {
        loop {
            if let Some(f) = self
                .frames
                .get(&(self.next as u32))
                .filter(|f| f.complete.is_some())
            {
                let key = f.key;
                let f = self.frames.remove(&(self.next as u32)).unwrap();
                self.account(self.next as u32, &f);
                self.next += 1;
                if key {
                    self.waiting = false;
                    self.epoch_startup = false;
                }
                if !self.waiting {
                    self.events.push_back(Event::Frame(f.unit()));
                }
                continue;
            }
            if let Some((&id, _)) = self
                .frames
                .iter()
                .find(|(_, f)| f.key && f.complete.is_some())
            {
                // A complete keyframe already satisfies recovery: don't request another.
                self.abandon_before(id as u64, now, false);
                continue;
            }
            let later = self
                .frames
                .iter()
                .filter(|(_, f)| f.complete.is_some())
                .min_by_key(|(_, f)| f.complete.unwrap())
                .map(|(&id, f)| (id, f.complete.unwrap()));
            if let Some((id, completed)) = later {
                if now.saturating_sub(completed) >= 20 {
                    self.abandon_before(id as u64, now, true);
                    continue;
                }
            }
            let expired = self
                .frames
                .iter()
                .filter(|(_, f)| now.saturating_sub(f.born) >= 1000)
                .map(|(&id, _)| id)
                .max();
            let oversized = self.frames.len() > MAX_FRAMES
                || self.frames.values().map(Frame::bytes).sum::<usize>() > MAX_BYTES;
            if let Some(id) =
                expired.or_else(|| oversized.then(|| *self.frames.first_key_value().unwrap().0))
            {
                self.abandon_before(id as u64 + 1, now, true);
                continue;
            }
            break;
        }
        if self.waiting && now >= self.request_at {
            self.events.push_back(Event::Loss);
            self.request_at = now + 500;
        }
    }
    pub fn pop(&mut self) -> Option<Event> {
        self.events.pop_front()
    }
    pub fn take_counters(&mut self) -> Counters {
        self.receipts.clear();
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
                lost: 0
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
}
