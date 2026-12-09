//! External mezz recorders.
//!
//! ST 2110 channels record DNxHD / ProRes outside the channel graph: the
//! receive path (roc-st2110) hands every frame and audio chunk with its PTP
//! time to its own recorder (exact timeline, PTP timecode, 16 mono tracks).
//! That crate registers its starter here at boot; the capture graph calls it
//! instead of attaching a GStreamer mezz branch, and the recording keeps
//! running when the channel graph relaunches.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;

use crate::signal_format::InputFormat;

/// What to record.
#[derive(Debug, Clone)]
pub struct MezzRequest {
    pub channel_id: u32,
    /// ST 2110 receiver number (`ST 2110 (N)`).
    pub device: u32,
    pub path: String,
    pub video_codec: String,
    /// Codec class / profile (`sq` / `hq` / `hqx`, `proxy` / `lt` / `standard` / `hq`).
    pub video_preset: String,
    pub label: String,
    pub video_bitrate: String,
    /// Input format as the channel sees it (`None` = not known yet).
    pub format: Option<InputFormat>,
    /// Start on the first frame at or after this PTP (TAI, ns since 1970)
    /// time; `None` = the next frame. Ganged recordings share one value.
    pub start_at_tai_ns: Option<u128>,
}

/// A running external recording.
pub trait MezzRecording: Send + Sync {
    /// End on the frame boundary at or after `at_tai_ns` (`None` = now).
    fn stop(&self, at_tai_ns: Option<u128>);
    /// After `stop`: wait until the file is closed.
    fn wait(&self, timeout: Duration) -> Result<()>;
    /// Counters for status (JSON object text).
    fn status_json(&self) -> String;
}

pub type MezzStarter = fn(MezzRequest) -> Result<Box<dyn MezzRecording>>;

static STARTER: OnceLock<MezzStarter> = OnceLock::new();

/// At boot (roc-st2110 present): who records ST 2110 mezz.
pub fn set_st2110_mezz_recorder(f: MezzStarter) {
    let _ = STARTER.set(f);
}

pub fn st2110_mezz_recorder() -> Option<MezzStarter> {
    STARTER.get().copied()
}
