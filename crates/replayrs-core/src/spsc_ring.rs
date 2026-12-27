//! Zero-dependency, cache-line-aligned lock-free Single-Producer Single-Consumer ring buffer
//! for interleaved stereo `i16` PCM samples.
//!
//! Uses a raw heap allocation (`NonNull<i16>`) so producer and consumer never form overlapping
//! `&[i16]` / `&mut [i16]` slice references across the shared ring buffer (Miri / Stacked Borrows safe).

use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Lock-free power-of-two SPSC audio sample ring capacity (16,384 stereo frames = 341.3 ms @ 48 kHz).
pub const SPSC_CAP: usize = 32_768;
const SPSC_MASK: usize = SPSC_CAP - 1;

#[repr(align(64))]
struct CachePaddedAtomic(AtomicUsize);

pub struct SpscAudioRing {
    head: CachePaddedAtomic,
    tail: CachePaddedAtomic,
    ptr: NonNull<i16>,
}

// SAFETY: SpscAudioRing enforces single-producer / single-consumer disjoint index access
// synchronized via Release/Acquire atomics on `head` and `tail`.
unsafe impl Send for SpscAudioRing {}
unsafe impl Sync for SpscAudioRing {}

impl Drop for SpscAudioRing {
    fn drop(&mut self) {
        unsafe {
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), SPSC_CAP);
            drop(Box::from_raw(slice_ptr));
        }
    }
}

impl Default for SpscAudioRing {
    fn default() -> Self {
        Self::new()
    }
}

impl SpscAudioRing {
    pub fn new() -> Self {
        let boxed = vec![0i16; SPSC_CAP].into_boxed_slice();
        let raw = Box::into_raw(boxed) as *mut i16;
        let ptr = NonNull::new(raw).expect("non-null SPSC audio ring allocation");
        Self {
            head: CachePaddedAtomic(AtomicUsize::new(0)),
            tail: CachePaddedAtomic(AtomicUsize::new(0)),
            ptr,
        }
    }

    #[inline]
    pub fn available(&self) -> usize {
        let t = self.tail.0.load(Ordering::Acquire);
        let h = self.head.0.load(Ordering::Relaxed);
        t.wrapping_sub(h)
    }

    /// Producer-only: push as many even stereo-aligned samples from `src` as fit without blocking.
    #[inline]
    pub fn push_slice(&self, src: &[i16]) -> usize {
        let even_len = src.len() & !1;
        if even_len == 0 {
            return 0;
        }
        let t = self.tail.0.load(Ordering::Relaxed);
        let h = self.head.0.load(Ordering::Acquire);
        let free = (SPSC_CAP.saturating_sub(t.wrapping_sub(h))) & !1;
        let to_write = even_len.min(free);
        if to_write == 0 {
            return 0;
        }
        let idx = t & SPSC_MASK;
        let first = (SPSC_CAP - idx).min(to_write);
        let second = to_write - first;
        unsafe {
            let base = self.ptr.as_ptr();
            std::ptr::copy_nonoverlapping(src.as_ptr(), base.add(idx), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first), base, second);
            }
        }
        self.tail.0.store(t.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Producer-only: push `count` (rounded down to stereo pair) silent zero samples without blocking.
    #[inline]
    pub fn push_zeros(&self, count: usize) -> usize {
        let even_len = count & !1;
        if even_len == 0 {
            return 0;
        }
        let t = self.tail.0.load(Ordering::Relaxed);
        let h = self.head.0.load(Ordering::Acquire);
        let free = (SPSC_CAP.saturating_sub(t.wrapping_sub(h))) & !1;
        let to_write = even_len.min(free);
        if to_write == 0 {
            return 0;
        }
        let idx = t & SPSC_MASK;
        let first = (SPSC_CAP - idx).min(to_write);
        let second = to_write - first;
        unsafe {
            let base = self.ptr.as_ptr();
            std::ptr::write_bytes(base.add(idx), 0, first);
            if second > 0 {
                std::ptr::write_bytes(base, 0, second);
            }
        }
        self.tail.0.store(t.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Consumer-only: pop up to `dst.len()` (stereo-even) samples into `dst`.
    #[inline]
    pub fn pop_into(&self, dst: &mut [i16]) -> usize {
        let want = dst.len() & !1;
        if want == 0 {
            return 0;
        }
        let h = self.head.0.load(Ordering::Relaxed);
        let t = self.tail.0.load(Ordering::Acquire);
        let avail = t.wrapping_sub(h) & !1;
        let to_read = want.min(avail);
        if to_read == 0 {
            return 0;
        }
        let idx = h & SPSC_MASK;
        let first = (SPSC_CAP - idx).min(to_read);
        let second = to_read - first;
        unsafe {
            let base = self.ptr.as_ptr() as *const i16;
            std::ptr::copy_nonoverlapping(base.add(idx), dst.as_mut_ptr(), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(base, dst.as_mut_ptr().add(first), second);
            }
        }
        self.head.0.store(h.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// Consumer-only: discard all buffered samples cleanly (safe against concurrent producer).
    #[inline]
    pub fn clear_consumer(&self) {
        let t = self.tail.0.load(Ordering::Acquire);
        self.head.0.store(t, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn wraparound_and_zero_fill_integrity() {
        let ring = SpscAudioRing::new();
        assert_eq!(ring.available(), 0);
        assert_eq!(ring.push_slice(&[1]), 0); // odd length truncated to 0

        let mut chunk = vec![0i16; 1024];
        for cycle in 0..80usize {
            for (i, s) in chunk.iter_mut().enumerate() {
                *s = ((cycle * 31 + i) & 0x7FFF) as i16;
            }
            assert_eq!(ring.push_slice(&chunk), 1024);
            let mut out = vec![0i16; 1024];
            assert_eq!(ring.pop_into(&mut out), 1024);
            assert_eq!(out, chunk);
        }

        // Test push_zeros across wraparound and clear_consumer
        assert_eq!(ring.push_zeros(2048), 2048);
        assert_eq!(ring.available(), 2048);
        let mut zeros = vec![42i16; 1024];
        assert_eq!(ring.pop_into(&mut zeros), 1024);
        assert!(zeros.iter().all(|&v| v == 0));
        ring.clear_consumer();
        assert_eq!(ring.available(), 0);
    }

    #[test]
    fn concurrent_producer_consumer_integrity() {
        let ring = Arc::new(SpscAudioRing::new());
        let prod_ring = Arc::clone(&ring);
        let total_samples: usize = 65_536; // 2 full wraps (fast under Miri too)

        let producer = thread::spawn(move || {
            let mut sent = 0usize;
            let mut buf = [0i16; 256];
            while sent < total_samples {
                let n = (total_samples - sent).min(buf.len());
                for (i, v) in buf[..n].iter_mut().enumerate() {
                    *v = ((sent + i) % 30_000) as i16;
                }
                let wrote = prod_ring.push_slice(&buf[..n]);
                if wrote == 0 {
                    thread::yield_now();
                } else {
                    sent += wrote;
                }
            }
        });

        let mut received = 0usize;
        let mut out = [0i16; 256];
        while received < total_samples {
            let got = ring.pop_into(&mut out);
            if got == 0 {
                thread::yield_now();
                continue;
            }
            for (i, &v) in out[..got].iter().enumerate() {
                assert_eq!(
                    v,
                    ((received + i) % 30_000) as i16,
                    "mismatch at sample {}",
                    received + i
                );
            }
            received += got;
        }

        producer.join().unwrap();
        assert_eq!(ring.available(), 0);
    }
}
