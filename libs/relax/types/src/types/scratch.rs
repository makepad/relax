//! Thread-local per-body scratch interner overlay for transient `HAS_RE_INFER` types, lists,
//! region argument lists, constants and parameter environments.
//!
//! During `typeck`, `borrowck` (`renumber_mir` / NLL), and canonical trait-solver evaluations,
//! bodies intern millions of unique types containing body-local `RegionKind::ReVar(v)` variables.
//! None of those IDs can ever be shared across bodies or outlive the current body's check.
//! Routing them into a thread-local chunked overlay keeps global `Types` / `Lists` / `Regions` /
//! `ConstInterner` / `Envs` free of transient entries, eliminates cross-thread lock contention
//! during parallel checks, and reclaims all scratch memory as soon as each body finishes.
//!
//! Safety invariants:
//! - Every scratch ID has bit 31 (`SCRATCH_BIT`) set, bits 25..31 set to the active scope's
//!   nonzero generation (`1..=63`), and bits 0..25 set to its dense entry index.
//! - Chunks inside a `ScratchFrame` never move while the scope is alive, so `&Entry`, `&[T]`,
//!   `&[RegionId]`, and `&ParamEnv` references remain valid across subsequent scratch internings
//!   on the same thread.
//! - No `RefCell` borrow is ever held across recursive calls into `Types` or across the return
//!   of a reference.
//! - No permanent (global) entry may contain a scratch ID; reading a scratch ID outside its
//!   owning scope or with a mismatched generation panics immediately.

use super::{Entry, RegionArgsId, RegionId, TyId, TyKind};
use crate::consts::{Const, ConstKind};
use crate::fxhash::{FxHasher, HashMap};
use crate::next_solver::ParamEnv;
use crate::tcx::ParamEnvId;
use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const SCRATCH_BIT: u32 = 1 << 31;
const GEN_SHIFT: u32 = 25;
const GEN_MASK: u32 = 0x3F;
const IDX_MASK: u32 = (1 << GEN_SHIFT) - 1;

const ENTRY_CHUNK: usize = 256;
const WORD_CHUNK: usize = 2048;
const CONST_CHUNK: usize = 64;
const ENV_CHUNK: usize = 16;

static NEXT_TYPES_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_types_id() -> u64 {
    NEXT_TYPES_ID.fetch_add(1, Ordering::Relaxed)
}

#[inline(always)]
pub(crate) const fn is_scratch_raw(raw: u32) -> bool {
    raw & SCRATCH_BIT != 0
}

#[inline(always)]
fn pack(gen: u32, idx: usize) -> u32 {
    debug_assert!(gen >= 1 && gen <= GEN_MASK);
    assert!(idx <= IDX_MASK as usize, "relax: scratch type arena full");
    SCRATCH_BIT | (gen << GEN_SHIFT) | (idx as u32)
}

#[inline(always)]
fn unpack(raw: u32) -> (u32, usize) {
    debug_assert!(raw & SCRATCH_BIT != 0);
    ((raw >> GEN_SHIFT) & GEN_MASK, (raw & IDX_MASK) as usize)
}

#[inline]
fn hash_words(w: &[u32]) -> u32 {
    let mut h = FxHasher::default();
    w.hash(&mut h);
    (h.finish() >> 32) as u32
}

/// Append-only arena of immovable fixed-size chunks.
struct ChunkedArena<T, const CHUNK: usize> {
    chunks: Vec<*mut T>,
    len: usize,
}

impl<T, const CHUNK: usize> ChunkedArena<T, CHUNK> {
    fn new() -> Self {
        Self { chunks: Vec::new(), len: 0 }
    }

    fn push(&mut self, value: T) -> usize {
        let idx = self.len;
        let ci = idx / CHUNK;
        let off = idx % CHUNK;
        if ci == self.chunks.len() {
            let ptr = crate::zone_alloc::kept_with(|| {
                let layout = Layout::array::<T>(CHUNK).unwrap();
                let p = unsafe { alloc(layout) as *mut T };
                if p.is_null() {
                    handle_alloc_error(layout);
                }
                p
            });
            crate::zone_alloc::kept_with(|| self.chunks.push(ptr));
        }
        unsafe { self.chunks[ci].add(off).write(value) };
        self.len = idx + 1;
        idx
    }

    #[inline(always)]
    fn get_ptr(&self, idx: usize) -> *const T {
        assert!(idx < self.len, "relax: scratch index {idx} out of bounds (len {})", self.len);
        unsafe { self.chunks[idx / CHUNK].add(idx % CHUNK) }
    }

    fn drop_elements(&mut self) {
        if std::mem::needs_drop::<T>() && self.len > 0 {
            for idx in 0..self.len {
                let ci = idx / CHUNK;
                let off = idx % CHUNK;
                unsafe { std::ptr::drop_in_place(self.chunks[ci].add(off)) };
            }
        }
        self.len = 0;
    }

    /// Clears all elements and releases extra chunks; keeps chunk 0 warm if `keep_first`.
    fn clear(&mut self, keep_first: bool) {
        self.drop_elements();
        let keep = if keep_first && !self.chunks.is_empty() { 1 } else { 0 };
        let layout = Layout::array::<T>(CHUNK).unwrap();
        for p in self.chunks.drain(keep..) {
            unsafe { dealloc(p as *mut u8, layout) };
        }
        if !keep_first {
            self.chunks.shrink_to_fit();
        }
    }
}

impl<T, const CHUNK: usize> Drop for ChunkedArena<T, CHUNK> {
    fn drop(&mut self) {
        self.clear(false);
    }
}

/// Append-only immovable word buffer for scratch `List<T>` and `RegionArgsId` slices.
struct ScratchWords {
    chunks: Vec<*mut u32>,
    used: usize,
    overflow: Vec<Box<[u32]>>,
}

impl ScratchWords {
    fn new() -> Self {
        Self { chunks: Vec::new(), used: 0, overflow: Vec::new() }
    }

    fn push_slice(&mut self, words: &[u32]) -> *const u32 {
        let n = words.len();
        if n == 0 {
            return std::ptr::NonNull::<u32>::dangling().as_ptr();
        }
        if n > WORD_CHUNK {
            let boxed = crate::zone_alloc::kept_with(|| words.to_vec().into_boxed_slice());
            let ptr = boxed.as_ptr();
            crate::zone_alloc::kept_with(|| self.overflow.push(boxed));
            return ptr;
        }
        if self.chunks.is_empty() || self.used + n > WORD_CHUNK {
            let ptr = crate::zone_alloc::kept_with(|| {
                let layout = Layout::array::<u32>(WORD_CHUNK).unwrap();
                let p = unsafe { alloc(layout) as *mut u32 };
                if p.is_null() {
                    handle_alloc_error(layout);
                }
                p
            });
            crate::zone_alloc::kept_with(|| self.chunks.push(ptr));
            self.used = 0;
        }
        let dst = unsafe { (*self.chunks.last().unwrap()).add(self.used) };
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), dst, n) };
        self.used += n;
        dst
    }

    fn clear(&mut self, keep_first: bool) {
        self.used = 0;
        self.overflow.clear();
        self.overflow.shrink_to_fit();
        let keep = if keep_first && !self.chunks.is_empty() { 1 } else { 0 };
        let layout = Layout::array::<u32>(WORD_CHUNK).unwrap();
        for p in self.chunks.drain(keep..) {
            unsafe { dealloc(p as *mut u8, layout) };
        }
        if !keep_first {
            self.chunks.shrink_to_fit();
        }
    }
}

impl Drop for ScratchWords {
    fn drop(&mut self) {
        self.clear(false);
    }
}

pub(crate) struct ScratchEnv {
    pub(crate) data: ParamEnv,
    pub(crate) flags: u32,
    pub(crate) canonical: std::sync::OnceLock<crate::next_solver::canonical::CanonicalParamEnvCacheEntry>,
}

/// Linear-probing open-addressing index storing `idx + 1` (0 = empty).
struct ScratchTable {
    slots: Vec<u32>,
    count: usize,
}

impl ScratchTable {
    fn new() -> Self {
        Self { slots: Vec::new(), count: 0 }
    }

    #[inline]
    fn find(&self, hash: u32, mut hit: impl FnMut(usize) -> bool) -> Option<usize> {
        let len = self.slots.len();
        if len == 0 {
            return None;
        }
        let mask = len - 1;
        let mut i = (hash as usize) & mask;
        loop {
            let s = unsafe { *self.slots.get_unchecked(i) };
            if s == 0 {
                return None;
            }
            let idx = (s - 1) as usize;
            if hit(idx) {
                return Some(idx);
            }
            i = (i + 1) & mask;
        }
    }

    fn insert(&mut self, hash: u32, idx: usize, hash_at: impl Fn(usize) -> u32) {
        if self.slots.is_empty() {
            self.slots = crate::zone_alloc::kept_with(|| vec![0u32; 128]);
        } else if (self.count + 1) * 4 > self.slots.len() * 3 {
            let new_len = self.slots.len() * 2;
            let mut new_slots = crate::zone_alloc::kept_with(|| vec![0u32; new_len]);
            let mask = new_len - 1;
            for &s in &self.slots {
                if s != 0 {
                    let h = hash_at((s - 1) as usize);
                    let mut i = (h as usize) & mask;
                    while new_slots[i] != 0 {
                        i = (i + 1) & mask;
                    }
                    new_slots[i] = s;
                }
            }
            self.slots = new_slots;
        }
        let mask = self.slots.len() - 1;
        let mut i = (hash as usize) & mask;
        while self.slots[i] != 0 {
            i = (i + 1) & mask;
        }
        self.slots[i] = idx as u32 + 1;
        self.count += 1;
    }

    fn clear(&mut self, keep_small: bool) {
        if self.count == 0 && (!keep_small || self.slots.len() <= 512) {
            return;
        }
        self.count = 0;
        if keep_small && self.slots.len() <= 512 {
            self.slots.fill(0);
        } else {
            self.slots = Vec::new();
        }
    }
}

struct ScratchFrame {
    owner: u64,
    gen: u32,
    entries: ChunkedArena<Entry, ENTRY_CHUNK>,
    ty_table: ScratchTable,
    words: ScratchWords,
    lists: Vec<(*const u32, u32, u32)>,
    list_table: ScratchTable,
    rargs: Vec<(*const u32, u32, u32)>,
    rarg_table: ScratchTable,
    consts: ChunkedArena<ConstKind, CONST_CHUNK>,
    const_map: HashMap<ConstKind, u32>,
    envs: ChunkedArena<ScratchEnv, ENV_CHUNK>,
    env_map: HashMap<ParamEnv, u32>,
}

impl ScratchFrame {
    fn new(owner: u64, gen: u32) -> Self {
        Self {
            owner,
            gen,
            entries: ChunkedArena::new(),
            ty_table: ScratchTable::new(),
            words: ScratchWords::new(),
            lists: Vec::new(),
            list_table: ScratchTable::new(),
            rargs: Vec::new(),
            rarg_table: ScratchTable::new(),
            consts: ChunkedArena::new(),
            const_map: HashMap::default(),
            envs: ChunkedArena::new(),
            env_map: HashMap::default(),
        }
    }

    fn reset(&mut self, keep_small: bool) {
        self.entries.clear(keep_small);
        self.ty_table.clear(keep_small);
        self.words.clear(keep_small);
        self.lists.clear();
        if !keep_small || self.lists.capacity() > 512 {
            self.lists = Vec::new();
        }
        self.list_table.clear(keep_small);
        self.rargs.clear();
        if !keep_small || self.rargs.capacity() > 512 {
            self.rargs = Vec::new();
        }
        self.rarg_table.clear(keep_small);
        self.consts.clear(false);
        if !self.const_map.is_empty() || self.const_map.capacity() > 0 {
            self.const_map = HashMap::default();
        }
        self.envs.clear(false);
        if !self.env_map.is_empty() || self.env_map.capacity() > 0 {
            self.env_map = HashMap::default();
        }
    }

    fn find_ty(&self, hash: u32, kind: &TyKind) -> Option<TyId> {
        let idx = self.ty_table.find(hash, |idx| {
            let e = unsafe { &*self.entries.get_ptr(idx) };
            e.hash == hash && e.kind == *kind
        })?;
        Some(TyId(pack(self.gen, idx)))
    }

    fn insert_ty(&mut self, mut entry: Entry, self_erased: bool) -> TyId {
        let idx = self.entries.len;
        let id = TyId(pack(self.gen, idx));
        if self_erased {
            entry.erased = id;
        }
        let hash = entry.hash;
        let pushed = self.entries.push(entry);
        debug_assert_eq!(pushed, idx);
        let entries = &self.entries;
        self.ty_table.insert(hash, idx, |j| unsafe { (*entries.get_ptr(j)).hash });
        id
    }

    fn intern_list(&mut self, w: &[u32]) -> u32 {
        let hash = hash_words(w);
        if let Some(idx) = self.list_table.find(hash, |idx| {
            let (ptr, len, h) = self.lists[idx];
            h == hash && len as usize == w.len() && unsafe { std::slice::from_raw_parts(ptr, len as usize) } == w
        }) {
            return pack(self.gen, idx);
        }
        let ptr = self.words.push_slice(w);
        let idx = self.lists.len();
        crate::zone_alloc::kept_with(|| self.lists.push((ptr, w.len() as u32, hash)));
        let lists = &self.lists;
        self.list_table.insert(hash, idx, |j| lists[j].2);
        pack(self.gen, idx)
    }

    fn intern_rargs(&mut self, args: &[RegionId]) -> RegionArgsId {
        let w = unsafe { std::slice::from_raw_parts(args.as_ptr() as *const u32, args.len()) };
        let hash = hash_words(w);
        if let Some(idx) = self.rarg_table.find(hash, |idx| {
            let (ptr, len, h) = self.rargs[idx];
            h == hash && len as usize == w.len() && unsafe { std::slice::from_raw_parts(ptr, len as usize) } == w
        }) {
            return RegionArgsId(pack(self.gen, idx));
        }
        let ptr = self.words.push_slice(w);
        let idx = self.rargs.len();
        crate::zone_alloc::kept_with(|| self.rargs.push((ptr, w.len() as u32, hash)));
        let rargs = &self.rargs;
        self.rarg_table.insert(hash, idx, |j| rargs[j].2);
        RegionArgsId(pack(self.gen, idx))
    }

    fn intern_const(&mut self, kind: ConstKind) -> Const {
        if let Some(&idx) = self.const_map.get(&kind) {
            return Const(pack(self.gen, idx as usize));
        }
        let kind_owned = crate::zone_alloc::kept_with(|| kind.clone());
        let idx = self.consts.push(kind_owned);
        crate::zone_alloc::kept_with(|| self.const_map.insert(kind, idx as u32));
        Const(pack(self.gen, idx))
    }

    fn intern_env(&mut self, env: ParamEnv, flags: u32) -> ParamEnvId {
        if let Some(&idx) = self.env_map.get(&env) {
            return ParamEnvId::from_raw(pack(self.gen, idx as usize));
        }
        let key = crate::zone_alloc::kept_with(|| env.clone());
        let entry = ScratchEnv { data: env, flags, canonical: std::sync::OnceLock::new() };
        let idx = self.envs.push(entry);
        crate::zone_alloc::kept_with(|| self.env_map.insert(key, idx as u32));
        ParamEnvId::from_raw(pack(self.gen, idx))
    }
}

struct ScratchStack {
    frames: Vec<Box<ScratchFrame>>,
    pool: Option<Box<ScratchFrame>>,
    next_gen: u32,
}

impl ScratchStack {
    const fn new() -> Self {
        Self { frames: Vec::new(), pool: None, next_gen: 1 }
    }

    fn alloc_gen(&mut self) -> u32 {
        loop {
            let g = self.next_gen;
            self.next_gen = if g >= GEN_MASK { 1 } else { g + 1 };
            if !self.frames.iter().any(|f| f.gen == g) {
                return g;
            }
        }
    }

    fn push(&mut self, owner: u64) -> u32 {
        let gen = self.alloc_gen();
        let frame = match self.pool.take() {
            Some(mut f) => {
                f.owner = owner;
                f.gen = gen;
                f
            }
            None => crate::zone_alloc::kept_with(|| Box::new(ScratchFrame::new(owner, gen))),
        };
        crate::zone_alloc::kept_with(|| self.frames.push(frame));
        gen
    }

    fn pop(&mut self, expected_owner: u64, expected_gen: u32) {
        let mut frame = self.frames.pop().expect("relax: scratch scope stack underflow");
        debug_assert_eq!(frame.owner, expected_owner);
        debug_assert_eq!(frame.gen, expected_gen);
        if self.pool.is_none() {
            frame.reset(true);
            self.pool = Some(frame);
        } else {
            frame.reset(false);
        }
    }

    #[inline(always)]
    fn top_for(&self, owner: u64) -> Option<&ScratchFrame> {
        let top = self.frames.last()?;
        if top.owner == owner {
            return Some(top);
        }
        self.frames.iter().rev().skip(1).find(|f| f.owner == owner).map(|b| &**b)
    }

    #[inline(always)]
    fn find_live(&self, owner: u64, gen: u32) -> Option<&ScratchFrame> {
        let top = self.frames.last()?;
        if top.owner == owner && top.gen == gen {
            return Some(top);
        }
        self.frames.iter().rev().skip(1).find(|f| f.owner == owner && f.gen == gen).map(|b| &**b)
    }

    #[inline(always)]
    fn top_for_mut(&mut self, owner: u64) -> Option<&mut ScratchFrame> {
        if let Some(last) = self.frames.last() {
            if last.owner == owner {
                return self.frames.last_mut().map(|b| &mut **b);
            }
        }
        self.frames.iter_mut().rev().skip(1).find(|f| f.owner == owner).map(|b| &mut **b)
    }
}

thread_local! {
    /// Owner `Types::instance_id` of the active top scratch frame (0 when none is active).
    static ACTIVE_OWNER: Cell<u64> = const { Cell::new(0) };
    static STACK: RefCell<ScratchStack> = const { RefCell::new(ScratchStack::new()) };
}

/// RAII guard for a thread-local scratch interning scope.
pub struct ScratchGuard {
    active: Option<(u64, u32, u64)>,
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let Some((owner, gen, prev_owner)) = self.active.take() else { return };
        ACTIVE_OWNER.with(|c| c.set(prev_owner));
        let _ = STACK.try_with(|s| s.borrow_mut().pop(owner, gen));
    }
}

/// Unconditionally enters a fresh isolated scratch scope for `owner`.
#[inline]
pub(crate) fn enter(owner: u64) -> ScratchGuard {
    let prev = ACTIVE_OWNER.with(|c| c.replace(owner));
    let gen = STACK.with(|s| s.borrow_mut().push(owner));
    ScratchGuard { active: Some((owner, gen, prev)) }
}

/// Enters a fresh scratch scope for `owner` only if no scope for `owner` is already active.
#[inline]
pub(crate) fn enter_if_none(owner: u64) -> ScratchGuard {
    if is_active(owner) {
        return ScratchGuard { active: None };
    }
    enter(owner)
}

/// Whether `owner` has an active scratch scope on the calling thread.
#[inline(always)]
pub(crate) fn is_active(owner: u64) -> bool {
    let top = ACTIVE_OWNER.with(|c| c.get());
    if top == owner {
        return true;
    }
    if top == 0 {
        return false;
    }
    STACK.with(|s| s.borrow().top_for(owner).is_some())
}

/// Drops the warm pooled frame on the calling thread (if any).
pub(crate) fn trim_thread_pool() {
    let _ = STACK.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            s.pool = None;
        }
    });
}

#[inline(always)]
pub(crate) fn find_ty(owner: u64, hash: u32, kind: &TyKind) -> Option<TyId> {
    STACK.with(|s| s.borrow().top_for(owner)?.find_ty(hash, kind))
}

#[inline]
pub(super) fn insert_ty(owner: u64, entry: Entry, self_erased: bool) -> TyId {
    STACK.with(|s| {
        let mut st = s.borrow_mut();
        let frame = st.top_for_mut(owner).expect("relax: scratch type insert without active scope");
        frame.insert_ty(entry, self_erased)
    })
}

#[inline(always)]
pub(super) fn entry_ptr(owner: u64, t: TyId) -> *const Entry {
    let (gen, idx) = unpack(t.0);
    STACK.with(|s| {
        let st = s.borrow();
        let frame = st.find_live(owner, gen).expect("relax: scratch TyId escaped its scope");
        frame.entries.get_ptr(idx)
    })
}

#[inline]
pub(super) fn contains_ty(owner: u64, t: TyId) -> bool {
    let (gen, idx) = unpack(t.0);
    STACK.with(|s| {
        let st = s.borrow();
        st.find_live(owner, gen).is_some_and(|frame| idx < frame.entries.len)
    })
}

#[inline]
pub(crate) fn intern_list(owner: u64, w: &[u32]) -> u32 {
    STACK.with(|s| {
        let mut st = s.borrow_mut();
        let frame = st.top_for_mut(owner).expect("relax: scratch list intern without active scope");
        frame.intern_list(w)
    })
}

#[inline(always)]
pub(crate) fn list_words(owner: u64, raw: u32) -> (*const u32, usize) {
    let (gen, idx) = unpack(raw);
    STACK.with(|s| {
        let st = s.borrow();
        let frame = st.find_live(owner, gen).expect("relax: scratch List escaped its scope");
        let (ptr, len, _) = frame.lists[idx];
        (ptr, len as usize)
    })
}

#[inline]
pub(crate) fn intern_rargs(owner: u64, args: &[RegionId]) -> RegionArgsId {
    STACK.with(|s| {
        let mut st = s.borrow_mut();
        let frame = st.top_for_mut(owner).expect("relax: scratch region args intern without active scope");
        frame.intern_rargs(args)
    })
}

#[inline(always)]
pub(crate) fn rargs_slice(owner: u64, id: RegionArgsId) -> (*const RegionId, usize) {
    let (gen, idx) = unpack(id.0);
    STACK.with(|s| {
        let st = s.borrow();
        let frame = st.find_live(owner, gen).expect("relax: scratch RegionArgsId escaped its scope");
        let (ptr, len, _) = frame.rargs[idx];
        (ptr as *const RegionId, len as usize)
    })
}

#[inline]
pub(crate) fn intern_const(owner: u64, kind: ConstKind) -> Const {
    STACK.with(|s| {
        let mut st = s.borrow_mut();
        let frame = st.top_for_mut(owner).expect("relax: scratch Const intern without active scope");
        frame.intern_const(kind)
    })
}

#[inline]
pub(crate) fn const_kind_clone(owner: u64, ct: Const) -> ConstKind {
    let (gen, idx) = unpack(ct.0);
    STACK.with(|s| {
        let st = s.borrow();
        let frame = st.find_live(owner, gen).expect("relax: scratch Const escaped its scope");
        unsafe { (&*frame.consts.get_ptr(idx)).clone() }
    })
}

#[inline]
pub(crate) fn intern_env(owner: u64, env: ParamEnv, flags: u32) -> ParamEnvId {
    STACK.with(|s| {
        let mut st = s.borrow_mut();
        let frame = st.top_for_mut(owner).expect("relax: scratch ParamEnv intern without active scope");
        frame.intern_env(env, flags)
    })
}

#[inline(always)]
pub(crate) fn env_ptr(owner: u64, id: ParamEnvId) -> *const ScratchEnv {
    let (gen, idx) = unpack(id.raw());
    STACK.with(|s| {
        let st = s.borrow();
        let frame = st.find_live(owner, gen).expect("relax: scratch ParamEnvId escaped its scope");
        frame.envs.get_ptr(idx)
    })
}

#[cfg(test)]
mod tests {
    use crate::consts::{AliasConst, AliasConstKind, Const, ConstKind, GenericArg, IsRigid, ScalarInt, ValTree};
    use crate::crate_image::Codec;
    use crate::next_solver::{ParamEnv, Predicate, PredicateKind, ClauseKind};
    use crate::program::DefId;
    use crate::tcx::{EvalCx, EvalState, Tcx, TypingEnv};
    use crate::types::{FnHeader, List, RegionArgsId, RegionId, RegionKind, TyId, TyKind, TypeFlags, Types};

    #[test]
    fn scratch_isolates_re_infer_types_lists_rargs_consts_and_envs() {
        let tcx = Tcx::new();
        let tys = &tcx.tys;

        // Pre-intern erased permanent targets so we can assert zero permanent growth for scratch items.
        let r_erased_ref = tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED));
        let r_erased_args = tys.intern_region_args(&[RegionId::ERASED]);
        let erased_adt = tys.intern(TyKind::Adt(DefId(42), tys.mk_list(&[r_erased_ref]), r_erased_args));
        let erased_tuple = tys.intern(TyKind::Tuple(tys.mk_list(&[r_erased_ref, tys.bool_])));
        let erased_ct = tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
            kind: AliasConstKind::Anon { def_id: DefId(99) },
            args: vec![GenericArg::Lifetime(RegionId::ERASED)].into(),
        }));
        let erased_arr = tys.mk_array(r_erased_ref, erased_ct);

        let before_tys = tys.len();
        let before_rargs = tys.region_counts().1;
        let (before_words, before_consts) = tys.list_const_counts();

        {
            let _guard = tys.enter_scratch();
            let r0 = tys.intern_region(RegionKind::ReVar(0));
            let r1 = tys.intern_region(RegionKind::ReVar(1));

            let ref0 = tys.intern(TyKind::Ref(false, tys.i32_, r0));
            assert!(ref0.is_scratch());
            assert_eq!(ref0, tys.intern(TyKind::Ref(false, tys.i32_, r0)));
            assert_eq!(tys.lookup(&TyKind::Ref(false, tys.i32_, r0)), Some(ref0));
            assert_eq!(tys.erase_regions(ref0), r_erased_ref);
            assert!(!tys.erase_regions(ref0).is_scratch());

            let rargs = tys.intern_region_args(&[r0]);
            assert!(rargs.is_scratch());
            assert_eq!(tys.region_args(rargs), &[r0]);
            assert_eq!(rargs, tys.intern_region_args(&[r0]));

            let list = tys.mk_list(&[ref0]);
            assert!(list.is_scratch());
            assert_eq!(tys.list(list), &[ref0]);
            assert_eq!(list, tys.mk_list(&[ref0]));

            let adt = tys.intern(TyKind::Adt(DefId(42), list, rargs));
            assert!(adt.is_scratch());
            assert_eq!(tys.erase_regions(adt), erased_adt);

            let tup = tys.intern(TyKind::Tuple(tys.mk_list(&[ref0, tys.bool_])));
            assert!(tup.is_scratch());
            assert_eq!(tys.erase_regions(tup), erased_tuple);

            let ct = tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
                kind: AliasConstKind::Anon { def_id: DefId(99) },
                args: vec![GenericArg::Lifetime(r1)].into(),
            }));
            assert!(ct.is_scratch());
            assert_eq!(ct, tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
                kind: AliasConstKind::Anon { def_id: DefId(99) },
                args: vec![GenericArg::Lifetime(r1)].into(),
            })));
            let arr = tys.mk_array(ref0, ct);
            assert!(arr.is_scratch());
            assert_eq!(tys.erase_regions(arr), erased_arr);

            // Scratch ValTree branch bypasses global valtree map.
            let leaf = Const::new_value(tys, ValTree::from_scalar_int(tys, ScalarInt::try_from_uint(7, 4).unwrap()), ref0);
            assert!(leaf.is_scratch());
            let branch = ValTree::from_branches(tys, &[leaf]);
            let agg = Const::new_value(tys, branch, tup);
            assert!(agg.is_scratch());
            assert_eq!(agg.try_to_value(tys).unwrap().ty, tup);

            // Scratch ParamEnv with ReVar stays in scratch frame and supports canonical cell.
            let pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(ref0, r1)));
            let env_id = tcx.intern_param_env(ParamEnv { clauses: vec![pred.clone()].into() });
            assert!(env_id.is_scratch());
            assert_eq!(tcx.param_env_by_id(env_id).clauses.as_ref(), &[pred]);
            assert!(tcx.param_env_flags(env_id) & TypeFlags::HAS_RE_INFER.bits() != 0);
            assert!(tcx.canonical_param_env(env_id).get().is_none());

            // Nested scope can read outer scratch IDs, and outer IDs remain valid after inner drops.
            {
                let _inner = tys.enter_scratch();
                assert!(*tys.kind(ref0) == TyKind::Ref(false, tys.i32_, r0));
                let inner_fn = tys.intern(TyKind::FnPtr(tys.mk_list(&[ref0]), tys.unit, FnHeader::RUST, 0));
                assert!(inner_fn.is_scratch());
                assert_eq!(tys.list(match *tys.kind(inner_fn) { TyKind::FnPtr(ps, ..) => ps, _ => unreachable!() }), &[ref0]);
            }
            assert!(*tys.kind(ref0) == TyKind::Ref(false, tys.i32_, r0));
            assert_eq!(tys.list(list), &[ref0]);
        }

        // Global interners did not grow from any of the scratch types, lists, rargs, or consts
        // (except possibly a permanent FnPtr erased target created by inner_fn's erasure).
        assert_eq!(tys.region_counts().1, before_rargs);
        assert_eq!(tys.list_const_counts().1, before_consts);
        // No global entry holds HAS_RE_INFER.
        for i in 0..tys.len() {
            let t = TyId(i as u32);
            assert!(!tys.flags(t).intersects(TypeFlags::HAS_RE_INFER), "global TyId({i}) unexpectedly has HAS_RE_INFER");
        }
        // Only at most the permanent erased FnPtr + its 1-element list could have been interned globally.
        assert!(tys.len() <= before_tys + 1);
        assert!(tys.list_const_counts().0 <= before_words + 2);
    }

    #[test]
    fn scratch_reclaims_across_scopes_and_parallel_threads() {
        let tys = std::sync::Arc::new(Types::new());
        // Pre-warm canonical erased ref so all scratch erasures hit global cache.
        let _ = tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED));
        let _ = tys.intern(TyKind::Tuple(tys.mk_list(&[
            tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED)),
            tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED)),
        ])));
        let before = tys.len();

        std::thread::scope(|s| {
            for tid in 0..4u32 {
                let tys = tys.clone();
                s.spawn(move || {
                    for round in 0..25u32 {
                        let _g = tys.enter_scratch();
                        for v in 0..40u32 {
                            let r = tys.intern_region(RegionKind::ReVar((tid * 50 + v) % 450));
                            let t1 = tys.intern(TyKind::Ref(false, tys.i32_, r));
                            let t2 = tys.intern(TyKind::Tuple(tys.mk_list(&[t1, t1])));
                            assert!(t1.is_scratch() && t2.is_scratch());
                            assert!(!tys.erase_regions(t2).is_scratch());
                            let _ = round;
                        }
                    }
                    super::trim_thread_pool();
                });
            }
        });
        assert_eq!(tys.len(), before);
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_scratch_ty_panics_on_read() {
        let tys = Types::new();
        let leaked = {
            let _g = tys.enter_scratch();
            let r = tys.intern_region(RegionKind::ReVar(0));
            tys.intern(TyKind::Ref(false, tys.i32_, r))
        };
        let _ = tys.kind(leaked);
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_inner_scratch_ty_panics_in_outer_scope() {
        let tys = Types::new();
        let _outer = tys.enter_scratch();
        let leaked_inner = {
            let _inner = tys.enter_scratch();
            let r = tys.intern_region(RegionKind::ReVar(3));
            tys.intern(TyKind::Ref(false, tys.u32_, r))
        };
        let _ = tys.kind(leaked_inner);
    }

    #[test]
    #[should_panic(expected = "scratch TyId cannot be serialized")]
    fn scratch_ty_cannot_be_serialized() {
        let tys = Types::new();
        let _g = tys.enter_scratch();
        let r = tys.intern_region(RegionKind::ReVar(0));
        let t = tys.intern(TyKind::Ref(false, tys.i32_, r));
        let mut buf = Vec::new();
        t.put(&mut buf);
    }

    #[test]
    fn typeck_and_borrowck_leave_zero_re_infer_types_in_global_tcx() {
        let src = r#"#![no_std]
            struct Wrapper<'a, T>(&'a T, &'a mut u32);
            trait Tr<'a> { fn get(&'a self) -> &'a u32; }
            impl<'a, T> Tr<'a> for Wrapper<'a, T> {
                fn get(&'a self) -> &'a u32 { self.1 }
            }
            fn pick<'a>(a: &'a u32, b: &'a u32, flag: bool) -> &'a u32 {
                if flag { a } else { b }
            }
            fn use_closure<'a>(x: &'a mut u32, y: &'a u32) -> u32 {
                let f = |z: &u32| -> u32 { *z + 1 };
                let r = pick(x, y, true);
                f(r)
            }
            fn generic_ref<'a, T: Copy>(w: &'a Wrapper<'a, T>) -> (&'a T, u32) {
                (w.0, *w.get())
            }
        "#;
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(src, 2021, "scratch_e2e");
        let defs: Vec<DefId> = (0..prog.defs.len())
            .map(|i| DefId(i as u32))
            .filter(|&d| prog.def(d).krate == user && matches!(prog.def(d).kind, crate::program::DefKind::Fn | crate::program::DefKind::AssocFn))
            .collect();
        assert!(defs.len() >= 4);

        let state = EvalState::new();
        let mut checked_bodies = 0usize;
        for def in defs {
            let body = tcx.typeck(&prog, def);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            body.assert_no_scratch();
            if body.body.is_none() {
                continue;
            }
            let env = TypingEnv {
                limit: crate::tcx::RecursionLimit::for_item(&prog, def),
                param_env: body.param_env.unwrap_or_default(),
                mode: crate::tcx::TypingMode::borrowck(&tcx, &prog, def),
            };
            let cx = EvalCx::new(&prog, &tcx, env, &state);
            let verdict = crate::borrowck::check_body(&cx, &prog, &tcx, &body);
            assert!(verdict.errors.is_empty() && verdict.unchecked.is_empty(), "errors={:?} unchecked={:?}", verdict.errors, verdict.unchecked);
            checked_bodies += 1;
        }
        assert!(checked_bodies >= 4);

        // Zero global TyId entries should hold HAS_RE_INFER after full typeck + borrowck!
        let mut re_infer_global = 0usize;
        for i in 0..tcx.tys.len() {
            if tcx.tys.flags(TyId(i as u32)).intersects(TypeFlags::HAS_RE_INFER) {
                re_infer_global += 1;
            }
        }
        assert_eq!(re_infer_global, 0, "global Types retained {re_infer_global} HAS_RE_INFER entries");

        // Passing a scratch TyId into Tcx::is_freeze / resolve_instance_raw erases before caching.
        {
            let _g = tcx.tys.enter_scratch();
            let r = tcx.tys.intern_region(RegionKind::ReVar(0));
            let sref = tcx.tys.intern(TyKind::Ref(false, tcx.tys.u32_, r));
            assert!(sref.is_scratch());
            assert!(tcx.is_freeze(&prog, TypingEnv::fully_monomorphized(&prog), sref));
            let pick_def = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.def(d).krate == user && prog.name(d) == "pick").unwrap();
            let _ = tcx.resolve_instance_raw(&prog, TypingEnv::fully_monomorphized(&prog), pick_def, &[]);
            let _ = List::<TyId>::EMPTY;
            let _ = RegionArgsId::EMPTY;
        }
        // Re-check freeze outside the scratch scope (would panic if scratch TyId entered the cache key).
        assert!(tcx.is_freeze(&prog, TypingEnv::fully_monomorphized(&prog), tcx.tys.intern(TyKind::Ref(false, tcx.tys.u32_, RegionId::ERASED))));
    }
}
