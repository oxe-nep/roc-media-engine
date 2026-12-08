//! ST 2110-20 video receive path for roc-media-engine.
//!
//! NMOS (IS-05) decides what to receive; this crate receives it: DPDK flow
//! rules steer each leg of a routed stream into an RX queue, packets from both
//! legs are merged per ST 2022-7, and 2110-20 payload is assembled into
//! frames that go to GStreamer (`intervideosink channel=st2110-rx{N}`).

pub mod assembler;
pub mod format;
pub mod pool;
pub mod rtp;
pub mod rx;
mod service;

#[cfg(feature = "gst")]
pub mod gst_sink;

pub use service::{start, Service};
