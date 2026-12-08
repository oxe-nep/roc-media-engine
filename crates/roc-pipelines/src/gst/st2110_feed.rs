//! Live `appsrc` inputs of ST 2110 channel graphs, for the receive path.
//!
//! A channel with `device: ST 2110 (N)` builds its graph with
//! `appsrc name=dlsrc` (video) and `appsrc name=st2110_audio` (audio) and
//! registers them here once PLAYING. roc-st2110 pushes frames and audio chunks
//! into them with timestamps derived from their RTP (PTP) time, so A/V sync in
//! the channel equals sync on the wire, independent of how long each essence
//! took to arrive and be assembled.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use gstreamer::prelude::*;
use gstreamer_app::AppSrc;
use parking_lot::Mutex;

#[derive(Clone, Default)]
struct Feeds {
    video: Option<AppSrc>,
    audio: Option<AppSrc>,
}

fn feeds() -> &'static Mutex<BTreeMap<u32, Feeds>> {
    static F: OnceLock<Mutex<BTreeMap<u32, Feeds>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Register the inputs of a freshly launched ST 2110 channel graph.
pub fn register_st2110_feeds(n: u32, pipeline: &gstreamer::Pipeline) {
    let get = |name: &str| pipeline.by_name(name).and_then(|e| e.downcast::<AppSrc>().ok());
    let f = Feeds { video: get("dlsrc"), audio: get("st2110_audio") };
    if f.video.is_none() {
        tracing::warn!(receiver = n, "ST 2110 channel graph has no video appsrc");
    }
    feeds().lock().insert(n, f);
}

/// The graph is going away (stop / re-probe); the receive path stops feeding it.
pub fn unregister_st2110_feeds(n: u32) {
    feeds().lock().remove(&n);
}

pub fn st2110_video_feed(n: u32) -> Option<AppSrc> {
    feeds().lock().get(&n).and_then(|f| f.video.clone())
}

pub fn st2110_audio_feed(n: u32) -> Option<AppSrc> {
    feeds().lock().get(&n).and_then(|f| f.audio.clone())
}
