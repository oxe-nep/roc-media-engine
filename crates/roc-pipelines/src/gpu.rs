//! Which NVIDIA GPU a channel encodes on.
//!
//! NVENC throughput is per GPU (an L4 has two engines: ~16-20 1080p50
//! channels), so with several GPUs channels are spread over them by id,
//! unless a channel names one. GPU 0 keeps the classic `nvh264enc` chain;
//! others select their device explicitly (see `nvenc_chain`).

use std::sync::atomic::{AtomicU32, Ordering};

/// 0 = not set yet (detect on first use).
static GPUS: AtomicU32 = AtomicU32::new(0);

/// Use `n` GPUs (from config). `None` = all detected.
pub fn set_gpu_count(n: Option<u32>) {
    let n = n.unwrap_or_else(detect_gpus).max(1);
    GPUS.store(n, Ordering::Relaxed);
    tracing::info!(gpus = n, "NVENC GPUs");
}

pub fn gpu_count() -> u32 {
    match GPUS.load(Ordering::Relaxed) {
        0 => {
            let n = detect_gpus().max(1);
            GPUS.store(n, Ordering::Relaxed);
            n
        }
        n => n,
    }
}

/// NVIDIA GPUs the driver exposes (`/proc/driver/nvidia/gpus/<pci>`), at least 1.
fn detect_gpus() -> u32 {
    std::fs::read_dir("/proc/driver/nvidia/gpus")
        .map(|rd| rd.flatten().count() as u32)
        .unwrap_or(1)
        .max(1)
}

/// GPU for channel `id`: its configured `gpu` if valid, else spread by id.
pub fn gpu_for_channel(id: u32, configured: Option<u32>) -> u32 {
    gpu_for(id, configured, gpu_count())
}

fn gpu_for(id: u32, configured: Option<u32>, gpus: u32) -> u32 {
    match configured {
        Some(g) if g < gpus => g,
        _ => id.saturating_sub(1) % gpus.max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::gpu_for;

    #[test]
    fn spreads_by_id_and_honours_override() {
        assert_eq!((1..=4).map(|id| gpu_for(id, None, 2)).collect::<Vec<_>>(), vec![0, 1, 0, 1]);
        assert_eq!(gpu_for(3, None, 1), 0);
        assert_eq!(gpu_for(3, Some(1), 2), 1);
        // A GPU that does not exist falls back to the spread.
        assert_eq!(gpu_for(3, Some(5), 2), 0);
    }
}
