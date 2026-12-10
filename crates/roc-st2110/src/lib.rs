//! ST 2110 receive path for roc-media-engine (2110-20 video, 2110-30 audio).
//!
//! NMOS (IS-05) decides what to receive; this crate receives it: DPDK flow
//! rules steer each leg of a routed stream into an RX queue, packets from both
//! legs are merged per ST 2022-7, video is assembled into frames and audio into
//! 5 ms chunks, and both are pushed, timestamped from their RTP (PTP) time,
//! into the `appsrc`s of the `ST 2110 (N)` channel graph (A/V sync preserved).

pub mod netif;
pub mod assembler;
pub mod audio;
pub mod clock;
pub mod convert;
pub mod format;
pub mod module;
pub mod monitor;
pub mod multiview;
pub mod pool;
pub mod delay;
pub mod recorder;
pub mod rtp;
pub mod rx;
pub mod scope;
mod service;
pub mod stream;
pub mod tap;
pub mod tc_burn;
pub mod tx;

#[cfg(feature = "gst")]
pub mod gst_sink;
#[cfg(feature = "gst")]
pub mod gst_source;
#[cfg(feature = "gst")]
pub mod generator;
#[cfg(feature = "gst")]
pub mod playback;
#[cfg(feature = "mxl")]
pub mod mxl_in;
#[cfg(feature = "mxl")]
pub mod mxl_out;
#[cfg(feature = "mxl")]
pub mod mxl_send;

pub use service::{check_source, set_sender_format, start, Service};

/// Every flow in the MXL domain (the flow browser).
pub fn mxl_flows() -> Result<serde_json::Value, String> {
    #[cfg(feature = "mxl")]
    return mxl_in::flows();
    #[cfg(not(feature = "mxl"))]
    Err("this build has no MXL support (--features mxl)".into())
}
