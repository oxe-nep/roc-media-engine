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
    fn buffer_outliving_pool_is_freed() {
        let pool = FramePool::new(4);
        let a = pool.get();
        drop(pool);
        drop(a);
    }
}
