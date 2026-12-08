//! Recycled frame buffers. A 1080p 10-bit frame is ~5 MB; allocating one per
//! frame costs a page-fault storm, so buffers go back to the pool on drop
//! (including when GStreamer releases a buffer wrapped around one).

use std::sync::{Arc, Weak};

use parking_lot::Mutex;

type FreeList = Mutex<Vec<Vec<u8>>>;

pub struct FramePool {
    free: Arc<FreeList>,
    size: usize,
}

impl FramePool {
    pub fn new(size: usize) -> Self {
        FramePool { free: Arc::new(Mutex::new(Vec::new())), size }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Allocate `n` idle buffers up front and touch every page, so the
    /// receive thread does not stall on page faults for its first frames
    /// (that overflowed the NIC queue at stream start).
    pub fn prefill(&self, n: usize) {
        let mut free = self.free.lock();
        while free.len() < n.min(MAX_FREE) {
            // Non-zero fill: a zero memset on fresh calloc memory may be elided.
            free.push(vec![0x10u8; self.size]);
        }
    }

    pub fn get(&self) -> FrameBuf {
        let data = self.free.lock().pop().unwrap_or_else(|| vec![0u8; self.size]);
        FrameBuf { data, home: Arc::downgrade(&self.free) }
    }
}

/// Keep at most this many idle buffers per pool.
const MAX_FREE: usize = 8;

pub struct FrameBuf {
    data: Vec<u8>,
    home: Weak<FreeList>,
}

impl FrameBuf {
    fn empty() -> Self {
        FrameBuf { data: Vec::new(), home: Weak::new() }
    }
}

/// A received frame's memory: owned by one consumer, or shared (read-only)
/// when a sender also uses it (pass-through, multiviewer). Either way it goes
/// back to its pool when the last user drops it.
pub enum FrameData {
    Owned(FrameBuf),
    Shared(Arc<FrameBuf>),
}

impl FrameData {
    /// Switch to shared ownership and return a reference to hand out.
    pub fn share(&mut self) -> Arc<FrameBuf> {
        if let FrameData::Shared(a) = self {
            return a.clone();
        }
        let FrameData::Owned(b) = std::mem::replace(self, FrameData::Shared(Arc::new(FrameBuf::empty()))) else {
            unreachable!()
        };
        let a = Arc::new(b);
        *self = FrameData::Shared(a.clone());
        a
    }
}

impl AsRef<[u8]> for FrameData {
    fn as_ref(&self) -> &[u8] {
        match self {
            FrameData::Owned(b) => b.as_ref(),
            FrameData::Shared(a) => a.as_ref().as_ref(),
        }
    }
}

/// Shared frame as GStreamer buffer memory.
pub struct SharedFrame(pub Arc<FrameBuf>);

impl AsRef<[u8]> for SharedFrame {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref().as_ref()
    }
}

impl AsRef<[u8]> for FrameBuf {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl AsMut<[u8]> for FrameBuf {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
}

impl Drop for FrameBuf {
    fn drop(&mut self) {
        if let Some(home) = self.home.upgrade() {
            let mut free = home.lock();
            if free.len() < MAX_FREE {
                free.push(std::mem::take(&mut self.data));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_recycled() {
        let pool = FramePool::new(16);
        let mut a = pool.get();
        a.as_mut()[0] = 7;
        let ptr = a.as_ref().as_ptr();
        drop(a);
        let b = pool.get();
        assert_eq!(b.as_ref().as_ptr(), ptr);
        assert_eq!(b.as_ref()[0], 7, "recycled, not re-zeroed");
        assert_eq!(b.as_ref().len(), 16);
    }

    #[test]
    fn prefill_is_capped_and_used_first() {
        let pool = FramePool::new(8);
        pool.prefill(100);
        assert_eq!(pool.free.lock().len(), MAX_FREE);
        assert_eq!(pool.get().as_ref()[0], 0x10);
    }

    #[test]
    fn buffer_outliving_pool_is_freed() {
        let pool = FramePool::new(4);
        let a = pool.get();
        drop(pool);
        drop(a);
    }
}
