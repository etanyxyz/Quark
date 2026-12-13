//! Single-producer / single-consumer f32 PCM ring buffer (PLAN.md Phase 3).
//!
//! Holds interleaved stereo samples at 48 kHz. The decoder thread pushes,
//! the pacer pops exactly one 20 ms frame per tick. Lock-free via two atomic
//! indices (release/acquire); power-of-two capacity.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct PcmRing {
    buf: UnsafeCell<Vec<f32>>,
    mask: usize,          // capacity - 1
    /// Next sample to be written (producer).
    tail: AtomicUsize,
    /// Next sample to be read (consumer).
    head: AtomicUsize,
    /// Stereo frames handed out by `pop`/`drain` since the last `reset_counters`
    /// (used by the player to derive playback position without extra locks).
    delivered: AtomicUsize,
}

unsafe impl Send for PcmRing {}
unsafe impl Sync for PcmRing {}

impl PcmRing {
    /// Ring holding at least `frames` stereo frames.
    pub fn new(frames: usize) -> Self {
        let cap = (frames * 2).next_power_of_two();
        Self {
            buf: UnsafeCell::new(vec![0.0f32; cap]),
            mask: cap - 1,
            tail: AtomicUsize::new(0),
            head: AtomicUsize::new(0),
            delivered: AtomicUsize::new(0),
        }
    }

    /// Approx. 1.5 s of 48 kHz stereo audio (PLAN default).
    pub fn standard() -> Self {
        Self::new(48_000 * 3 / 2)
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    #[inline]
    pub fn len(&self) -> usize {
        let (t, h) = (
            self.tail.load(Ordering::Acquire),
            self.head.load(Ordering::Acquire),
        );
        t.wrapping_sub(h) & self.mask
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Free sample slots. A full ring reports capacity-1 free (classic SPSC).
    #[inline]
    pub fn free(&self) -> usize {
        self.capacity() - self.len() - 1
    }

    /// Producer push; returns how many samples were accepted (0..=src.len()).
    pub fn push(&self, src: &[f32]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let used = tail.wrapping_sub(head) & self.mask;
        let n = src.len().min(self.capacity() - 1 - used);
        if n == 0 {
            return 0;
        }
        let buf = unsafe { &mut *self.buf.get() };
        let start = tail & self.mask;
        let first = n.min(self.capacity() - start);
        buf[start..start + first].copy_from_slice(&src[..first]);
        if n > first {
            buf[..n - first].copy_from_slice(&src[first..n]);
        }
        self.tail.store(tail.wrapping_add(n), Ordering::Release);
        n
    }

    /// Consumer pop; returns samples copied into `dst`.
    pub fn pop(&self, dst: &mut [f32]) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head) & self.mask;
        let n = dst.len().min(avail);
        if n == 0 {
            return 0;
        }
        let buf = unsafe { &*self.buf.get() };
        let start = head & self.mask;
        let first = n.min(self.capacity() - start);
        dst[..first].copy_from_slice(&buf[start..start + first]);
        if n > first {
            dst[first..n].copy_from_slice(&buf[..n - first]);
        }
        self.head.store(head.wrapping_add(n), Ordering::Release);
        self.delivered.fetch_add(n / 2, Ordering::Relaxed);
        n
    }

    /// Consumer-side drop of everything currently queued (seek / stop).
    /// **Must be called from the consumer (pacer) thread**: the manager
    /// requests a drain through `PacerControls::drain()`, which the pacer
    /// services on its own tick — a concurrent `pop()` from another thread
    /// would race the head index and could re-expose discarded samples (#12).
    /// Samples the producer pushes after this may be lost; that is fine for
    /// seek semantics (the producer restarts anyway, gated by `stop`).
    /// `delivered` is *not* reset — position accounting is the caller's job
    /// (the pacer pops concurrently, so an implicit reset would race).
    pub fn drain(&self) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head) & self.mask;
        self.head.store(tail, Ordering::Release);
        avail
    }

    /// Reset the delivered counter (call only while no consumer is active).
    pub fn reset_delivered(&self) {
        self.delivered.store(0, Ordering::Relaxed);
    }

    /// Stereo frames popped since the last drain (playback-position basis).
    #[inline]
    pub fn delivered_frames(&self) -> usize {
        self.delivered.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn fifo_order_and_wrap() {
        let r = PcmRing::new(8); // capacity 16 samples
        assert_eq!(r.capacity(), 16);
        let a: Vec<f32> = (0..12).map(|x| x as f32).collect();
        assert_eq!(r.push(&a), 12);
        assert_eq!(r.len(), 12);
        let mut out = [0f32; 5];
        assert_eq!(r.pop(&mut out), 5);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0, 4.0]);
        // wrap around the end
        let b: Vec<f32> = (12..16).map(|x| x as f32).collect();
        assert_eq!(r.push(&b), 4);
        let mut all = vec![0f32; 11];
        assert_eq!(r.pop(&mut all), 11);
        assert_eq!(all, (5..16).map(|x| x as f32).collect::<Vec<_>>());
        assert!(r.is_empty());
    }

    #[test]
    fn push_respects_free_space() {
        let r = PcmRing::new(4); // cap 8, usable 7
        let big = vec![1f32; 100];
        let n = r.push(&big);
        assert_eq!(n, 7);
        assert_eq!(r.push(&big), 0);
        let mut one = [0f32; 3];
        assert_eq!(r.pop(&mut one), 3);
        assert_eq!(r.push(&big), 3);
    }

    #[test]
    fn drain_skips_queued() {
        let r = PcmRing::new(16);
        r.push(&vec![2f32; 20]);
        assert_eq!(r.drain(), 20);
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn spsc_threads() {
        let r = Arc::new(PcmRing::new(48)); // 96 samples
        let total = 100_000u32;
        let (tx, rx) = std::sync::mpsc::channel::<Vec<f32>>();

        let rc = Arc::clone(&r);
        let prod = std::thread::spawn(move || {
            let mut i = 0u32;
            let mut chunk = vec![0f32; 40];
            while i < total {
                for c in chunk.iter_mut() {
                    *c = i as f32;
                    i += 1;
                    if i == total {
                        break;
                    }
                }
                let mut off = 0;
                while off < chunk.len().min(total as usize) {
                    let n = rc.push(&chunk[off..]);
                    if n == 0 {
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    } else {
                        off += n;
                    }
                }
            }
        });

        let rc = Arc::clone(&r);
        let cons = std::thread::spawn(move || {
            let mut got = Vec::with_capacity(total as usize);
            let mut buf = vec![0f32; 64];
            while (got.len() as u32) < total {
                let n = rc.pop(&mut buf);
                if n == 0 {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                } else {
                    got.extend_from_slice(&buf[..n]);
                }
            }
            let _ = tx.send(got);
        });

        prod.join().unwrap();
        cons.join().unwrap();
        let got = rx.recv().unwrap();
        assert_eq!(got, (0..total).map(|x| x as f32).collect::<Vec<_>>());
    }
}
