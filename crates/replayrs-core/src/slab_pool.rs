//! Fixed-size chunked slab ring allocator (`Arc<SlabChunk>`) for zero-copy encoded packets.
//!
//! Why this exists:
//! Storing every video/audio packet as an individual `Arc<[u8]>` causes 3M..6M+ variable-size
//! heap allocations over an 8-hour session, creating allocator fragmentation and tail-latency
//! spikes (especially on 32-bit x86 under the 768 MiB ceiling).
//!
//! `SlabPool` packs packets sequentially into fixed-size `Arc<SlabChunk>` slabs (default 2 MiB
//! on 64-bit, 1 MiB on 32-bit) and recycles retired slabs via `Arc::get_mut` once all ring and
//! snapshot `PacketBytes` references drop — cutting heap allocations by >99% while preserving
//! O(1) zero-copy `Arc` cloning for snapshots and live taps.
//!
//! Safety (Miri / Stacked Borrows / Tree Borrows):
//! `SlabChunk` owns a raw `NonNull<u8>` buffer and NEVER forms an `&[u8]` over unwritten bytes.
//! Each byte subrange `[offset .. offset + len)` is written exactly once by the single owner
//! (`SlabPool`) before any `PacketBytes` referencing that range is created. Readers only ever
//! borrow their disjoint immutable subrange `[offset .. offset + len)`. A slab is only reset
//! and rewritten after `Arc::get_mut` proves `strong_count == 1 && weak_count == 0` with an
//! Acquire barrier against all prior `Drop`s on reader/snapshot threads.

use std::collections::VecDeque;
use std::fmt;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::Arc;

/// Default slab chunk size: 2 MiB on 64-bit, 1 MiB on 32-bit x86 for tighter recycling.
#[cfg(target_pointer_width = "64")]
pub const DEFAULT_SLAB_BYTES: usize = 2 * 1024 * 1024;
#[cfg(not(target_pointer_width = "64"))]
pub const DEFAULT_SLAB_BYTES: usize = 1024 * 1024;

pub struct SlabChunk {
    ptr: NonNull<u8>,
    capacity: usize,
}

// SAFETY: Disjoint initialized subranges are read-only once published; slab mutation only occurs
// on unexposed tail ranges by the exclusive `SlabPool` owner, or after `Arc::get_mut` confirms
// unique ownership.
unsafe impl Send for SlabChunk {}
unsafe impl Sync for SlabChunk {}

impl SlabChunk {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(64);
        let boxed = vec![0u8; cap].into_boxed_slice();
        let raw = Box::into_raw(boxed) as *mut u8;
        let ptr = NonNull::new(raw).expect("non-null SlabChunk allocation");
        Self { ptr, capacity: cap }
    }

    #[inline]
    unsafe fn write_at(&self, offset: usize, src: &[u8]) {
        debug_assert!(offset.checked_add(src.len()).is_some_and(|e| e <= self.capacity));
        std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.as_ptr().add(offset), src.len());
    }

    #[inline]
    unsafe fn slice(&self, offset: usize, len: usize) -> &[u8] {
        debug_assert!(offset.checked_add(len).is_some_and(|e| e <= self.capacity));
        std::slice::from_raw_parts(self.ptr.as_ptr().add(offset), len)
    }
}

impl Drop for SlabChunk {
    fn drop(&mut self) {
        unsafe {
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), self.capacity);
            drop(Box::from_raw(slice_ptr));
        }
    }
}

#[derive(Clone)]
enum PacketBytesInner {
    Slab {
        chunk: Arc<SlabChunk>,
        offset: u32,
        len: u32,
    },
    Standalone(Arc<[u8]>),
}

/// Zero-copy, `Arc`-backed encoded packet payload referencing either a slice inside a
/// fixed-size `SlabChunk` or a standalone `Arc<[u8]>` (for oversized packets or external tests).
#[derive(Clone)]
pub struct PacketBytes {
    inner: PacketBytesInner,
}

impl PacketBytes {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match &self.inner {
            PacketBytesInner::Slab { chunk, offset, len } => unsafe {
                chunk.slice(*offset as usize, *len as usize)
            },
            PacketBytesInner::Standalone(arc) => arc,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.inner {
            PacketBytesInner::Slab { len, .. } => *len as usize,
            PacketBytesInner::Standalone(arc) => arc.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_slab_backed(&self) -> bool {
        matches!(self.inner, PacketBytesInner::Slab { .. })
    }
}

impl Deref for PacketBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for PacketBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl From<Arc<[u8]>> for PacketBytes {
    #[inline]
    fn from(arc: Arc<[u8]>) -> Self {
        Self {
            inner: PacketBytesInner::Standalone(arc),
        }
    }
}

impl From<Vec<u8>> for PacketBytes {
    #[inline]
    fn from(vec: Vec<u8>) -> Self {
        Self {
            inner: PacketBytesInner::Standalone(Arc::from(vec)),
        }
    }
}

impl From<&[u8]> for PacketBytes {
    #[inline]
    fn from(slice: &[u8]) -> Self {
        Self {
            inner: PacketBytesInner::Standalone(Arc::from(slice)),
        }
    }
}

impl<const N: usize> From<[u8; N]> for PacketBytes {
    #[inline]
    fn from(arr: [u8; N]) -> Self {
        Self {
            inner: PacketBytesInner::Standalone(Arc::from(arr)),
        }
    }
}

impl PartialEq for PacketBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for PacketBytes {}

impl fmt::Debug for PacketBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PacketBytes")
            .field("len", &self.len())
            .field("slab", &self.is_slab_backed())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SlabStats {
    pub chunk_size: usize,
    pub active_chunks: usize,
    pub total_chunks_allocated: u64,
    pub total_chunks_recycled: u64,
}

struct ActiveSlab {
    chunk: Arc<SlabChunk>,
    cursor: usize,
}

/// Single-owner chunked slab pool with automatic `Arc::get_mut` chunk recycling.
pub struct SlabPool {
    chunk_size: usize,
    max_idle_chunks: usize,
    current: Option<ActiveSlab>,
    retired: VecDeque<Arc<SlabChunk>>,
    total_chunks_allocated: u64,
    total_chunks_recycled: u64,
}

impl Default for SlabPool {
    fn default() -> Self {
        Self::new(DEFAULT_SLAB_BYTES)
    }
}

impl SlabPool {
    pub fn new(chunk_size: usize) -> Self {
        let clamped = chunk_size.clamp(4096, 16 * 1024 * 1024);
        Self {
            chunk_size: clamped,
            max_idle_chunks: 2,
            current: None,
            retired: VecDeque::new(),
            total_chunks_allocated: 0,
            total_chunks_recycled: 0,
        }
    }

    /// Copy `src` into the active slab chunk (zero heap allocation in the common case).
    /// Oversized packets (> half a slab) fall back to a standalone `Arc<[u8]>`.
    pub fn alloc_copy(&mut self, src: &[u8]) -> PacketBytes {
        if src.is_empty() {
            return PacketBytes::from(Arc::<[u8]>::from([]));
        }
        if src.len() > self.chunk_size / 2 || src.len() > u32::MAX as usize {
            return PacketBytes::from(src);
        }

        let need_new = match &self.current {
            Some(active) => active.cursor + src.len() > active.chunk.capacity,
            None => true,
        };

        if need_new {
            if let Some(old) = self.current.take() {
                self.retired.push_back(old.chunk);
            }
            let chunk = self.acquire_reusable_or_alloc();
            self.current = Some(ActiveSlab { chunk, cursor: 0 });
        }

        let active = self.current.as_mut().unwrap();
        let offset = active.cursor;
        unsafe {
            active.chunk.write_at(offset, src);
        }
        active.cursor = offset + src.len();

        PacketBytes {
            inner: PacketBytesInner::Slab {
                chunk: Arc::clone(&active.chunk),
                offset: offset as u32,
                len: src.len() as u32,
            },
        }
    }

    fn acquire_reusable_or_alloc(&mut self) -> Arc<SlabChunk> {
        // Check retired chunks for an unreferenced slab (Arc::get_mut confirms strong==1 && weak==0).
        if let Some(pos) = self
            .retired
            .iter_mut()
            .position(|c| Arc::get_mut(c).is_some())
        {
            let recycled = self.retired.remove(pos).unwrap();
            self.total_chunks_recycled += 1;
            return recycled;
        }
        self.total_chunks_allocated += 1;
        Arc::new(SlabChunk::new(self.chunk_size))
    }

    /// Release excess idle retired slabs back to the OS so RAM shrinks cleanly after trimming.
    pub fn reclaim_idle(&mut self) {
        let mut idle_seen = 0usize;
        let max_idle = self.max_idle_chunks;
        self.retired.retain_mut(|c| {
            if Arc::get_mut(c).is_some() {
                idle_seen += 1;
                idle_seen <= max_idle
            } else {
                true
            }
        });
    }

    /// Drop all pool references to slabs (any in-flight snapshot keeps its own `Arc` safely).
    pub fn clear(&mut self) {
        self.current = None;
        self.retired.clear();
    }

    pub fn stats(&self) -> SlabStats {
        SlabStats {
            chunk_size: self.chunk_size,
            active_chunks: usize::from(self.current.is_some()) + self.retired.len(),
            total_chunks_allocated: self.total_chunks_allocated,
            total_chunks_recycled: self.total_chunks_recycled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn slab_recycles_chunks_and_preserves_snapshot_safety() {
        let mut pool = SlabPool::new(4096); // 4 KiB slabs for fast deterministic wrap
        let mut ring: VecDeque<PacketBytes> = VecDeque::new();
        let mut snapshot: Vec<PacketBytes> = Vec::new();

        for i in 0..500u32 {
            let byte = (i & 0xFF) as u8;
            let payload = [byte; 512];
            let pkt = pool.alloc_copy(&payload);
            assert!(pkt.is_slab_backed());
            assert_eq!(pkt.len(), 512);
            ring.push_back(pkt);

            // Keep ring bounded to ~16 packets (8 KiB = 2 slabs)
            while ring.len() > 16 {
                ring.pop_front();
            }

            // Capture a zero-copy snapshot mid-run and hold it while ring keeps advancing
            if i == 20 {
                snapshot = ring.iter().cloned().collect();
            }
            if i % 32 == 0 {
                pool.reclaim_idle();
            }
        }

        // Verify snapshot bytes were NEVER overwritten while held across 480 subsequent packets!
        assert_eq!(snapshot.len(), 16);
        for (idx, pkt) in snapshot.iter().enumerate() {
            let expected_i = (20 - 15 + idx) as u32;
            let expected_byte = (expected_i & 0xFF) as u8;
            assert!(pkt.iter().all(|&b| b == expected_byte));
        }

        // Drop snapshot -> slabs become eligible for recycling
        drop(snapshot);
        for i in 500..600u32 {
            let payload = [(i & 0xFF) as u8; 512];
            ring.push_back(pool.alloc_copy(&payload));
            while ring.len() > 16 {
                ring.pop_front();
            }
        }
        pool.reclaim_idle();

        let st = pool.stats();
        assert!(
            st.total_chunks_recycled >= 50,
            "Expected heavy chunk recycling, got {:?}",
            st
        );
        assert!(
            st.total_chunks_allocated <= 10,
            "Expected >98% fewer allocations than 600 packets, got {:?}",
            st
        );

        // Oversized packet falls back cleanly to Standalone
        let big = vec![0x77u8; 3000]; // > 4096 / 2
        let big_pkt = pool.alloc_copy(&big);
        assert!(!big_pkt.is_slab_backed());
        assert_eq!(&*big_pkt, big.as_slice());

        // Clear releases all pool slab refs
        pool.clear();
        assert_eq!(pool.stats().active_chunks, 0);
    }

    #[test]
    fn concurrent_snapshot_reader_and_slab_writer_miri_safe() {
        let mut pool = SlabPool::new(4096);
        let mut snap = Vec::new();
        for i in 0..16u8 {
            snap.push(pool.alloc_copy(&[i; 200]));
        }

        // Spawn reader thread reading snapshot slices concurrently while writer continues
        // appending into the SAME active slab chunk + rotating into new slabs!
        let reader = thread::spawn(move || {
            for _ in 0..8 {
                for (i, pkt) in snap.iter().enumerate() {
                    assert_eq!(pkt.len(), 200);
                    assert!(pkt.iter().all(|&b| b == i as u8));
                }
                thread::yield_now();
            }
        });

        for i in 16..120u8 {
            let p = pool.alloc_copy(&[i; 200]);
            assert_eq!(p[0], i);
        }

        reader.join().unwrap();
    }
}
