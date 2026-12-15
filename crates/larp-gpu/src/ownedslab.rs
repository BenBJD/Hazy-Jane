//! Host copies of memory the GPU owns outside the title's alias pool
//! (`crate::shadow`'s owned and uploaded copies), placed in reusable heaps
//! shared by many.
//!
//! Each such copy was a committed buffer of its own. Making one is a call
//! into the kernel, 1 to 3 ms on an RTX 5060, on the title's render thread
//! that binds the view asking for it. Placing a buffer in a heap made already
//! takes microseconds.
//!
//! Each 16 MiB heap tracks a monotonic virgin high-water offset (`bump`) and
//! a coalescing free list (`free`) of previously used ranges below `bump`:
//! - A range cut at `bump` (`dirty = false`) comes from virgin heap bytes
//!   guaranteed zeroed by `CreateHeap`.
//! - A range cut from `free` (`dirty = true`) reuses space whose prior
//!   `ID3D12Resource` has already been destroyed by the host runtime (notified
//!   via COM private data, matching `crate::heaps`). Callers zero reused
//!   ranges before first GPU read (via CPU memset for `SHARED` L0 heaps, or a
//!   queued copy from a static zero buffer for `DEFAULT` VRAM heaps).
//! - Allocations choose the fullest heap that fits so sparse heaps drain and
//!   return their 16 MiB to the driver immediately (keeping at most one empty
//!   spare while VRAM is under target, and zero spares at or over target).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, ID3D12Heap, ID3D12Resource,
};
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// The bytes of a heap.
const HEAP: u64 = 16 << 20;
/// The largest copy placed: one heap holds 16 of them at least.
pub(crate) const LARGEST: u64 = 1 << 20;
/// A buffer's placement alignment.
const ALIGN: u64 = 1 << 16;

/// The bytes of copies placed and alive, and of the heaps that hold them.
#[derive(Default)]
struct Counts {
    live: AtomicU64,
    kept: AtomicU64,
}

static COUNTS: Counts = Counts {
    live: AtomicU64::new(0),
    kept: AtomicU64::new(0),
};

static SHARED_COUNTS: Counts = Counts {
    live: AtomicU64::new(0),
    kept: AtomicU64::new(0),
};

/// Returns `[vram_live, vram_kept, ram_live, ram_kept]` in bytes for memory logs.
pub(crate) fn stats() -> [u64; 4] {
    [
        COUNTS.live.load(Relaxed),
        COUNTS.kept.load(Relaxed),
        SHARED_COUNTS.live.load(Relaxed),
        SHARED_COUNTS.kept.load(Relaxed),
    ]
}

struct SlabHeap<H> {
    heap: H,
    /// Monotonic high-water offset: `[bump..HEAP)` has never been placed and
    /// is guaranteed zero-initialized by `CreateHeap`.
    bump: u64,
    /// Coalesced freed ranges strictly below `bump` (previously used -> dirty).
    free: BTreeMap<u64, u64>,
    /// Total free bytes: `(HEAP - bump) + sum(free.values())`.
    free_bytes: u64,
}

impl<H> SlabHeap<H> {
    fn new(heap: H, first_bytes: u64) -> Self {
        Self {
            heap,
            bump: first_bytes,
            free: BTreeMap::new(),
            free_bytes: HEAP - first_bytes,
        }
    }

    fn empty(&self) -> bool {
        self.free_bytes == HEAP
    }

    fn virgin(&self) -> u64 {
        HEAP - self.bump
    }

    /// Returns `(offset, dirty)` if `bytes` fits in this heap.
    /// Prefers virgin space when available inside this heap to avoid zeroing,
    /// otherwise takes first-fit from `free` when `allow_reuse` is true.
    fn find(&self, bytes: u64, allow_reuse: bool) -> Option<(u64, bool)> {
        if self.virgin() >= bytes {
            return Some((self.bump, false));
        }
        if allow_reuse {
            if let Some((&at, _)) = self.free.iter().find(|&(_, &n)| n >= bytes) {
                return Some((at, true));
            }
        }
        None
    }

    fn take_found(&mut self, at: u64, bytes: u64, dirty: bool) {
        if dirty {
            let n = self.free.remove(&at).expect("free range present");
            debug_assert!(n >= bytes);
            if n > bytes {
                self.free.insert(at + bytes, n - bytes);
            }
        } else {
            debug_assert_eq!(at, self.bump);
            self.bump += bytes;
        }
        self.free_bytes -= bytes;
    }

    fn put_back(&mut self, mut at: u64, mut bytes: u64) {
        debug_assert!(at + bytes <= self.bump);
        self.free_bytes += bytes;
        if let Some((&before, &n)) = self.free.range(..at).next_back()
            && before + n == at
        {
            self.free.remove(&before);
            at = before;
            bytes += n;
        }
        if let Some(&n) = self.free.get(&(at + bytes)) {
            self.free.remove(&(at + bytes));
            bytes += n;
        }
        self.free.insert(at, bytes);
    }
}

struct Slabs<H> {
    counts: &'static Counts,
    heaps: Vec<Option<SlabHeap<H>>>,
}

impl<H: Clone> Slabs<H> {
    const fn new(counts: &'static Counts) -> Self {
        Self { counts, heaps: Vec::new() }
    }

    /// Finds the fullest heap with room for `bytes` (aligned to `ALIGN`).
    fn take_existing(&mut self, bytes: u64, allow_reuse: bool) -> Option<(H, usize, u64, bool)> {
        let best = self
            .heaps
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                let h = slot.as_ref()?;
                if h.free_bytes < bytes {
                    return None;
                }
                let (at, dirty) = h.find(bytes, allow_reuse)?;
                Some((h.free_bytes, i, at, dirty))
            })
            .min_by_key(|&(free, ..)| free);
        let (_, idx, at, dirty) = best?;
        let h = self.heaps[idx].as_mut()?;
        h.take_found(at, bytes, dirty);
        self.counts.live.fetch_add(bytes, Relaxed);
        Some((h.heap.clone(), idx, at, dirty))
    }

    /// Installs a newly created heap (allocated off-lock) and cuts `[0..bytes)`.
    fn install(&mut self, heap: H, bytes: u64) -> (H, usize, u64, bool) {
        let entry = SlabHeap::new(heap.clone(), bytes);
        let idx = match self.heaps.iter().position(Option::is_none) {
            Some(i) => {
                self.heaps[i] = Some(entry);
                i
            }
            None => {
                self.heaps.push(Some(entry));
                self.heaps.len() - 1
            }
        };
        self.counts.kept.fetch_add(HEAP, Relaxed);
        self.counts.live.fetch_add(bytes, Relaxed);
        (heap, idx, 0, false)
    }

    /// Returns a range to its heap; if the heap becomes empty and should not be
    /// retained as a spare, removes and returns it for off-lock destruction.
    fn put_back(&mut self, idx: usize, at: u64, bytes: u64, keep_spare: bool) -> Option<H> {
        self.counts.live.fetch_sub(bytes, Relaxed);
        let h = self.heaps.get_mut(idx)?.as_mut()?;
        h.put_back(at, bytes);
        if !h.empty() {
            return None;
        }
        let has_other_empty = self
            .heaps
            .iter()
            .enumerate()
            .any(|(i, slot)| i != idx && slot.as_ref().is_some_and(SlabHeap::empty));
        if !keep_spare || has_other_empty {
            let removed = self.heaps[idx].take()?;
            self.counts.kept.fetch_sub(HEAP, Relaxed);
            return Some(removed.heap);
        }
        None
    }
}

/// Allocates from `slabs`, creating a new heap off-lock (serialized by `growth`)
/// only when no existing heap can satisfy `size`.
fn take_from<H: Clone>(
    slabs: &Mutex<Slabs<H>>,
    growth: &Mutex<()>,
    size: u64,
    enabled: bool,
    allow_reuse: bool,
    make: impl FnOnce() -> Option<H>,
) -> Option<(H, usize, u64, u64, bool)> {
    if !enabled || size == 0 || size > LARGEST {
        return None;
    }
    let bytes = size.next_multiple_of(ALIGN);
    if let Some((heap, idx, at, dirty)) = slabs.lock().unwrap_or_else(|e| e.into_inner()).take_existing(bytes, allow_reuse) {
        return Some((heap, idx, at, bytes, dirty));
    }
    let _g = growth.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((heap, idx, at, dirty)) = slabs.lock().unwrap_or_else(|e| e.into_inner()).take_existing(bytes, allow_reuse) {
        return Some((heap, idx, at, bytes, dirty));
    }
    let fresh = make()?;
    let (heap, idx, at, dirty) = slabs.lock().unwrap_or_else(|e| e.into_inner()).install(fresh, bytes);
    Some((heap, idx, at, bytes, dirty))
}

fn return_to<H: Clone>(slabs: &Mutex<Slabs<H>>, idx: usize, at: u64, bytes: u64, keep_spare: bool) {
    let released = slabs.lock().unwrap_or_else(|e| e.into_inner()).put_back(idx, at, bytes, keep_spare);
    // Drop the driver heap strictly outside the slabs mutex.
    drop(released);
}

static SLABS: Mutex<Slabs<ID3D12Heap>> = Mutex::new(Slabs::new(&COUNTS));
static SHARED: Mutex<Slabs<ID3D12Heap>> = Mutex::new(Slabs::new(&SHARED_COUNTS));
static GROWTH: [Mutex<()>; 2] = [const { Mutex::new(()) }; 2];

fn keep_spare(shared: bool) -> bool {
    if shared {
        return true;
    }
    !crate::cardmem::figures().is_some_and(|f| f.budget != 0 && f.used >= f.target())
}

/// Owned-copy slab placement defaults on (VGLALALA, vodka#1634).
fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::perf_flags::env_bool(&ON, "LARP_COPY_SLAB", "owned-copy slab heaps")
}

/// A reserved range in a slab heap, returned to the pool on drop unless
/// transferred onto a placed `ID3D12Resource` via [`attach`].
pub(crate) struct Reservation {
    heap: Option<ID3D12Heap>,
    shared: bool,
    idx: usize,
    at: u64,
    bytes: u64,
    armed: bool,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.armed {
            let slabs = if self.shared { &SHARED } else { &SLABS };
            return_to(slabs, self.idx, self.at, self.bytes, keep_spare(self.shared));
        }
        // Drop the heap reference strictly after unlocking the pool.
        let _ = self.heap.take();
    }
}

/// Private-data COM object attached to a placed `ID3D12Resource`. Holds a
/// reference to the backing `ID3D12Heap` and returns the range to `SLABS` /
/// `SHARED` only when D3D12 destroys the resource (after all GPU work finishes).
#[repr(C)]
struct SlabPiece {
    methods: &'static Methods,
    refs: AtomicU32,
    heap: Option<ID3D12Heap>,
    shared: bool,
    idx: usize,
    at: u64,
    bytes: u64,
}

#[repr(C)]
struct Methods {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods {
    query_interface: SlabPiece::query_interface,
    add_ref: SlabPiece::add_ref,
    release: SlabPiece::release,
};

const SLAB_KEY: GUID = GUID::from_u128(0x6d3b_7c2e_4f11_48a5_9c0e_2d7a_81b4_0f53);

impl SlabPiece {
    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: `iid` is a valid GUID pointer from COM callers; `out` is checked non-null.
        if !iid.is_null() && unsafe { *iid } == IUnknown::IID {
            unsafe {
                Self::add_ref(this);
                *out = this;
            }
            windows::Win32::Foundation::S_OK
        } else {
            // SAFETY: `out` is checked non-null.
            unsafe { *out = std::ptr::null_mut() };
            windows::Win32::Foundation::E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `SlabPiece`.
        unsafe { &*this.cast::<SlabPiece>() }.refs.fetch_add(1, Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `SlabPiece`.
        let left = unsafe { &*this.cast::<SlabPiece>() }
            .refs
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            - 1;
        if left == 0 {
            // SAFETY: last reference; allocated via `Box::into_raw` in `attach`.
            let mut piece = unsafe { Box::from_raw(this.cast::<SlabPiece>()) };
            let slabs = if piece.shared { &SHARED } else { &SLABS };
            return_to(slabs, piece.idx, piece.at, piece.bytes, keep_spare(piece.shared));
            // Drop heap reference strictly off-lock.
            let _ = piece.heap.take();
        }
        left
    }
}

/// Transfers a [`Reservation`] onto `buffer` so its range is held until D3D12
/// destroys `buffer` and the backing `ID3D12Heap` stays alive at least as long.
pub(crate) fn attach(buffer: &ID3D12Resource, mut res: Reservation) -> bool {
    let Some(heap) = res.heap.take() else { return false };
    res.armed = false;
    let piece = Box::into_raw(Box::new(SlabPiece {
        methods: &METHODS,
        refs: AtomicU32::new(1),
        heap: Some(heap),
        shared: res.shared,
        idx: res.idx,
        at: res.at,
        bytes: res.bytes,
    }));
    // SAFETY: `SlabPiece` is `#[repr(C)]` with its `IUnknown` vtable pointer first.
    let unknown = unsafe { IUnknown::from_raw(piece.cast()) };
    // SAFETY: `buffer` is a live D3D12 resource; it retains `unknown` until destruction.
    if unsafe { buffer.SetPrivateDataInterface(&SLAB_KEY, &unknown) }.is_err() {
        // Keep the range permanently reserved rather than risking aliasing a live buffer.
        std::mem::forget(unknown);
        return false;
    }
    true
}

/// A range for an owned copy in VRAM (`(heap, offset, reservation, dirty)`),
/// or `None` to commit on its own. When `dirty` is true, the caller must zero
/// the range before first GPU read.
pub(crate) fn place(size: u64, allow_reuse: bool) -> Option<(ID3D12Heap, u64, Reservation, bool)> {
    let (heap, idx, at, bytes, dirty) =
        take_from(&SLABS, &GROWTH[0], size, enabled(), allow_reuse, || make(false))?;
    let res = Reservation { heap: Some(heap.clone()), shared: false, idx, at, bytes, armed: true };
    Some((heap, at, res, dirty))
}

/// Places a small UAV buffer in the VRAM (`shared == false`) or L0 system-RAM
/// (`shared == true`) slab pool. Returns `(buffer, dirty)`.
pub(crate) fn shadow_buffer(
    size: u64,
    shared: bool,
    allow_reuse: bool,
) -> Option<(ID3D12Resource, bool)> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if size == 0 || size > LARGEST || !crate::perf_flags::env_bool(&ON, "LARP_SHADOW_SLABS", "pool small shadow buffers") {
        return None;
    }
    let (heap, idx, at, bytes, dirty) = if shared {
        take_from(&SHARED, &GROWTH[1], size, true, allow_reuse, || make(true))?
    } else {
        take_from(&SLABS, &GROWTH[0], size, enabled(), allow_reuse, || make(false))?
    };
    let res = Reservation { heap: Some(heap.clone()), shared, idx, at, bytes, armed: true };
    let buffer = crate::host::host()?.uav_buffer_from(&heap, at, size)?;
    if !attach(&buffer, res) {
        return None;
    }
    crate::host::note_buffer(if shared { "shared" } else { "unordered access" }, &buffer, size);
    Some((buffer, dirty))
}

fn properties(shared: bool) -> D3D12_HEAP_PROPERTIES {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_PAGE_PROPERTY_WRITE_BACK, D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0,
    };
    if shared {
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        }
    } else {
        D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }
    }
}

fn make(shared: bool) -> Option<ID3D12Heap> {
    let host = crate::host::host()?;
    let counts = if shared { &SHARED_COUNTS } else { &COUNTS };
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: properties(shared),
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
    let Some(heap) = made.as_ref().ok().and(heap) else {
        static SAID: [std::sync::Once; 2] = [const { std::sync::Once::new() }; 2];
        SAID[usize::from(shared)].call_once(|| {
            tracing::warn!(error = ?made.err(), shared, "host copies: no heap to place them in: each is made on its own (said once)")
        });
        return None;
    };
    crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
    crate::host::name(&heap, || if shared { "shared buffer copies".to_owned() } else { "GPU buffer copies".to_owned() });
    tracing::debug!(
        shared,
        live_mb = counts.live.load(Relaxed) >> 20,
        kept_mb = (counts.kept.load(Relaxed) + HEAP) >> 20,
        "host copies: a heap made for buffer copies"
    );
    Some(heap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Weak};

    fn counts() -> &'static Counts {
        Box::leak(Box::default())
    }

    #[test]
    fn empty_heap_releases_after_unlock_and_respects_spare_policy() {
        struct Probe(Weak<Mutex<Slabs<Arc<Probe>>>>, Arc<AtomicU64>);
        impl Drop for Probe {
            fn drop(&mut self) {
                if let Some(slabs) = self.0.upgrade() {
                    assert!(slabs.try_lock().is_ok(), "heap released under the placement lock");
                    self.1.fetch_add(1, Relaxed);
                }
            }
        }

        for keep in [true, false] {
            let c = counts();
            let slabs = Arc::new(Mutex::new(Slabs::new(c)));
            let growth = Mutex::new(());
            let released = Arc::new(AtomicU64::new(0));
            let make = || Arc::new(Probe(Arc::downgrade(&slabs), released.clone()));
            let (h, idx, at, bytes, dirty) = take_from(&slabs, &growth, ALIGN, true, true, || Some(make())).unwrap();
            assert!(!dirty);
            drop(h);
            return_to(&slabs, idx, at, bytes, keep);
            assert_eq!(released.load(Relaxed), u64::from(!keep));
            assert_eq!(c.kept.load(Relaxed), if keep { HEAP } else { 0 });
            assert_eq!(c.live.load(Relaxed), 0);
        }
    }

    #[test]
    fn reused_ranges_coalesce_and_mark_dirty_while_virgin_ranges_stay_clean() {
        let c = counts();
        let slabs = Mutex::new(Slabs::new(c));
        let growth = Mutex::new(());
        // Fill a single heap with 16 * 1 MiB blocks (virgin -> dirty == false).
        let mut holds = Vec::new();
        for i in 0..16u64 {
            let (h, idx, at, bytes, dirty) =
                take_from(&slabs, &growth, LARGEST, true, true, || Some(1u32)).unwrap();
            assert_eq!((h, idx, at, bytes, dirty), (1, 0, i * LARGEST, LARGEST, false));
            holds.push((idx, at, bytes));
        }
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (HEAP, HEAP));
        // Free two adjacent 1 MiB blocks (blocks 4 and 5) -> coalesce to 2 MiB.
        return_to(&slabs, holds[4].0, holds[4].1, holds[4].2, true);
        return_to(&slabs, holds[5].0, holds[5].1, holds[5].2, true);
        // With allow_reuse=false, must allocate a second heap (virgin, dirty=false).
        let (h2, idx2, at2, bytes2, dirty2) =
            take_from(&slabs, &growth, LARGEST, true, false, || Some(2u32)).unwrap();
        assert_eq!((h2, idx2, at2, bytes2, dirty2), (2, 1, 0, LARGEST, false));
        // With allow_reuse=true, prefers fullest heap (heap 0 has 2 MiB free < heap 1's 15 MiB)
        // and reuses offset 4 MiB with dirty=true!
        let (h3, idx3, at3, bytes3, dirty3) =
            take_from(&slabs, &growth, LARGEST, true, true, || unreachable!()).unwrap();
        assert_eq!((h3, idx3, at3, bytes3, dirty3), (1, 0, 4 * LARGEST, LARGEST, true));
        let (_, _, at4, _, dirty4) =
            take_from(&slabs, &growth, LARGEST, true, true, || unreachable!()).unwrap();
        assert_eq!((at4, dirty4), (5 * LARGEST, true));
    }

    #[test]
    fn pinned_survivors_do_not_leak_heaps_under_streaming_churn() {
        let c = counts();
        let slabs = Mutex::new(Slabs::new(c));
        let growth = Mutex::new(());
        let mut alive: BTreeMap<u32, Vec<(usize, u64, u64)>> = BTreeMap::new();
        let mut forever = Vec::new();
        let mut next_heap = 1u32;
        for n in 0..50_000u32 {
            if let Some(dead) = alive.remove(&n) {
                for (idx, at, bytes) in dead {
                    return_to(&slabs, idx, at, bytes, false);
                }
            }
            let (_, idx, at, bytes, _) = take_from(&slabs, &growth, ALIGN, true, true, || {
                let id = next_heap;
                next_heap += 1;
                Some(id)
            })
            .unwrap();
            if n % 200 == 0 {
                // Persistent buffer mixed into streaming churn.
                forever.push((idx, at, bytes));
            } else {
                alive.entry(n + 250).or_default().push((idx, at, bytes));
            }
        }
        // ~250 persistent + ~250 short-lived = ~500 * 64 KiB = ~32 MiB live.
        // Without reuse this leaked hundreds of MiB; with reuse it fits in <= 3 heaps (48 MiB).
        let live = c.live.load(Relaxed);
        let kept = c.kept.load(Relaxed);
        assert!(kept <= live + 2 * HEAP, "live={live} kept={kept}");
    }

    #[test]
    fn disabled_and_oversized_requests_fall_back_cleanly() {
        let c = counts();
        let slabs = Mutex::new(Slabs::new(c));
        let growth = Mutex::new(());
        assert!(take_from(&slabs, &growth, ALIGN, false, true, || unreachable!()).is_none());
        assert!(take_from(&slabs, &growth, 0, true, true, || unreachable!()).is_none());
        assert!(take_from(&slabs, &growth, LARGEST + 1, true, true, || unreachable!()).is_none());
        assert!(take_from(&slabs, &growth, ALIGN, true, true, || None::<u32>).is_none());
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (0, 0));
    }

    #[test]
    fn shared_properties_match_write_back_l0_and_have_separate_counts() {
        use windows::Win32::Graphics::Direct3D12::*;
        let shared = properties(true);
        assert_eq!(shared.Type, D3D12_HEAP_TYPE_CUSTOM);
        assert_eq!(shared.CPUPageProperty, D3D12_CPU_PAGE_PROPERTY_WRITE_BACK);
        assert_eq!(shared.MemoryPoolPreference, D3D12_MEMORY_POOL_L0);
        assert_eq!(properties(false).Type, D3D12_HEAP_TYPE_DEFAULT);
        assert!(!std::ptr::eq(&COUNTS, &SHARED_COUNTS));
        assert!(shadow_buffer(0, true, true).is_none());
        assert!(shadow_buffer(LARGEST + 1, false, true).is_none());
    }
}
