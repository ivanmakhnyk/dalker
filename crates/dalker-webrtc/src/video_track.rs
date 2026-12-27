//! The session's H.264 track. Like webrtc-rs's `TrackLocalStaticSample`, but it reports the
//! RTP timestamp each picture went out with: the viewer matches it with the picture on its
//! screen to know which monitor it is looking at.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use webrtc::rtp::codecs::h264::H264Payloader;
use webrtc::rtp::packetizer::{new_packetizer, Packetizer};
use webrtc::rtp::sequence::new_random_sequencer;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::TrackLocalWriter;

/// H.264's RTP clock.
pub(crate) const CLOCK_RATE: u32 = 90_000;
/// Largest RTP packet, as in webrtc-rs.
const MTU: usize = 1200;

pub(crate) struct VideoTrack {
    rtp: Arc<TrackLocalStaticRTP>,
    packetizer: Box<dyn Packetizer + Send + Sync>,
}

impl VideoTrack {
    pub(crate) fn new(rtp: Arc<TrackLocalStaticRTP>) -> Self {
        Self {
            rtp,
            // The payload type and SSRC are filled in by the track when it writes.
            packetizer: Box::new(new_packetizer(
                MTU,
                0,
                0,
                Box::<H264Payloader>::default(),
                Box::new(new_random_sequencer()),
                CLOCK_RATE,
            )),
        }
    }

    /// Sends one encoded picture; `duration` is the time since the one before it. Returns its
    /// RTP timestamp, or `None` when there was nobody to send it to. An error means the
    /// viewer may have only a part of it, or nothing.
    pub(crate) async fn write(
        &mut self,
        data: Bytes,
        duration: Duration,
    ) -> webrtc::error::Result<Option<u32>> {
        // Also true before the track is bound. Sequence numbers must not advance meanwhile.
        if self.rtp.all_binding_paused().await {
            return Ok(None);
        }
        let samples = (duration.as_secs_f64() * f64::from(CLOCK_RATE)) as u32;
        let packets = self.packetizer.packetize(&data, samples)?;
        let timestamp = packets.first().map(|p| p.header.timestamp);
        let mut sent = true;
        let mut failed = None;
        for p in &packets {
            match self.rtp.write_rtp(p).await {
                Ok(n) => sent &= n > 0,
                Err(e) => failed = Some(e),
            }
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(timestamp.filter(|_| sent)),
        }
    }
}
