//! Streamer: capture -> raw tee -> encoder tier(s) -> tee -> one webrtcbin per viewer.
//!
//! Every viewer gets the full-quality tier. With `relay_saver` on, viewers whose connection goes
//! through a TURN relay (paid bandwidth) are moved to a lazily-created 720p
//! low-bitrate tier, so direct viewers keep full quality. Each viewer has its
//! own RTP payloader, so switching tiers keeps its RTP stream continuous.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use gst::prelude::*;
use tokio::sync::mpsc;

use crate::capture::{self, AudioSource, VideoFormat, VideoSource};
use crate::encoder::{self, Codec, EncoderSettings, EncoderSpec, VideoCodec};
use crate::ice::IceServer;
use crate::protocol::{ClientMsg, Payload, ServerMsg};
use crate::signaling::SignalingHandle;
use crate::webrtc;

pub struct StreamConfig {
    pub video: VideoSource,
    pub audio: AudioSource,
    pub format: VideoFormat,
    pub bitrate_kbps: u32,
    /// Automatically lower bitrate temporarily if a viewer experiences packet loss.
    pub auto_bitrate: bool,
    pub codec: Codec,
    pub encoder: Option<String>,
    /// Move TURN-relayed viewers to a cheaper 720p stream (off by default:
    /// users preferred full quality; the monthly TURN cap still applies).
    pub relay_saver: bool,
    /// Individually downgrade struggling viewers (720p ~4.5 Mbps) instead of
    /// reducing quality for healthy viewers.
    pub per_viewer_compensation: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            video: VideoSource::MonitorIndex(0),
            audio: AudioSource::System,
            format: VideoFormat { width: 1920, height: 1080, fps: 60 },
            bitrate_kbps: 7000,
            auto_bitrate: true,
            codec: Codec::Auto,
            encoder: None,
            relay_saver: false,
            per_viewer_compensation: true,
        }
    }
}

/// Low tier used for relayed viewers and per-viewer compensation.
pub const RELAY_FORMAT: (u32, u32) = (1280, 720);
pub const RELAY_KBPS: u32 = 3500;
pub const COMP_FORMAT: (u32, u32) = (1280, 720);
pub const COMP_KBPS: u32 = 4500;
pub const MAX_VIEWERS: usize = 8;

const KEYFRAME_SECS: u32 = 3;

fn comp_bitrate_kbps(target_kbps: u32) -> u32 {
    COMP_KBPS.min(target_kbps.saturating_mul(55) / 100).max(2000).min(target_kbps)
}

const PARSE_H264: &str = "h264parse config-interval=-1";
const PEER_VIDEO_H264: &str = "queue name=vq leaky=downstream max-size-buffers=0 max-size-bytes=0 max-size-time=300000000 \
    ! rtph264pay config-interval=-1 aggregate-mode=zero-latency pt=96 mtu=1200 \
    ! capsfilter caps=\"application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000\"";
const PARSE_AV1: &str = "av1parse";
const PEER_VIDEO_AV1: &str = "queue name=vq leaky=downstream max-size-buffers=0 max-size-bytes=0 max-size-time=300000000 \
    ! rtpav1pay pt=96 mtu=1200 \
    ! capsfilter caps=\"application/x-rtp,media=video,encoding-name=AV1,payload=96,clock-rate=90000\"";
const AUDIO_RTP: &str = "rtpopuspay pt=111 \
    ! capsfilter caps=\"application/x-rtp,media=audio,encoding-name=OPUS,payload=111,clock-rate=48000\"";
/// Per-viewer queue: drop old data instead of building latency on a slow link.
const PEER_QUEUE: &str = "queue leaky=downstream max-size-buffers=0 max-size-bytes=0 max-size-time=300000000";

fn parse_desc(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => PARSE_H264,
        VideoCodec::Av1 => PARSE_AV1,
    }
}

fn peer_video_desc(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => PEER_VIDEO_H264,
        VideoCodec::Av1 => PEER_VIDEO_AV1,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    High,
    CompatH264,
    LowAv1,
    LowH264,
}

impl Tier {
    fn is_low(self) -> bool {
        matches!(self, Self::LowAv1 | Self::LowH264)
    }

    fn low_for(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::Av1 => Self::LowAv1,
            VideoCodec::H264 => Self::LowH264,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::CompatH264 => "compat_h264",
            Self::LowAv1 => "low_av1",
            Self::LowH264 => "low_h264",
        }
    }
}

struct VideoTier {
    spec: EncoderSpec,
    encoder: gst::Element,
    tee: gst::Element,
    raw_pad: gst::Pad,
    chain: Vec<gst::Element>,
}

/// A per-viewer branch hanging off a tee.
struct Branch {
    tee_pad: gst::Pad,
    elem: gst::Element,
}

struct PeerConn {
    webrtc: gst::Element,
    video: Branch,
    audio: Option<Branch>,
    tier: Tier,
    preferred_tier: Tier,
    codec: VideoCodec,
    relayed: Option<bool>,
    last_bytes: u64,
    last_stats_at: Instant,
    send_kbps: u32,
    bad_streak: u32,
    good_streak: u32,
    rtt_baseline_ms: Option<f64>,
    connected_at: Instant,
    last_tier_change: Option<Instant>,
    wait_keyframe: Arc<AtomicBool>,
    wait_kf_since: Arc<Mutex<Option<Instant>>>,
    overruns: Arc<AtomicU32>,
    total_overruns: u64,
    current_encoder: Arc<Mutex<gst::Element>>,
}

struct Inner {
    pipeline: gst::Pipeline,
    raw_tee: gst::Element,
    high: VideoTier,
    first_frame_encoded: Arc<AtomicBool>,
    encoded_frames: Arc<AtomicU64>,
    started_at: Mutex<Option<Instant>>,
    last_tick_at: Mutex<Instant>,
    last_encoded_frames: AtomicU64,
    encoded_fps: Mutex<f64>,
    compat_h264: Mutex<Option<VideoTier>>,
    low_av1: Mutex<Option<VideoTier>>,
    low_h264: Mutex<Option<VideoTier>>,
    atee: Option<gst::Element>,
    audio_rtp: Option<gst::Bin>,
    audio_bin: Mutex<Option<gst::Bin>>,
    tier_lock: Mutex<()>,
    peers: Mutex<HashMap<String, PeerConn>>,
    sig: Mutex<SignalingHandle>,
    ice: Mutex<Vec<IceServer>>,
    source: VideoSource,
    spec: EncoderSpec,
    width: u32,
    height: u32,
    fps: u32,
    relay_saver: AtomicBool,
    per_viewer_compensation: bool,
    relay_bytes: AtomicU64,
    total_bytes_sent: AtomicU64,
    total_relay_bytes: AtomicU64,
    total_overruns: AtomicU64,
    total_upload_kbps: AtomicU32,
    next_peer_seq: AtomicU64,
    target_bitrate_kbps: u32,
    current_bitrate_kbps: AtomicU32,
    auto_bitrate: bool,
    low_loss_streak: AtomicU32,
    high_loss_streak: AtomicU32,
    _capture_guard: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl Inner {
    fn send_sig(&self, msg: ClientMsg) {
        self.sig.lock().unwrap().send(msg);
    }

    fn signal(&self, to: &str, payload: Payload) {
        self.sig.lock().unwrap().signal(to, payload);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ViewerInfo {
    pub id: String,
    /// None while still connecting.
    pub relayed: Option<bool>,
    pub reduced_quality: bool,
    pub codec: VideoCodec,
    pub rtt_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub tier: String,
    pub jitter_ms: Option<f64>,
    pub send_kbps: u32,
    pub bytes_sent: u64,
    pub overruns_total: u64,
    pub nack_count: Option<u64>,
    pub waiting_keyframe: bool,
    pub degraded: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamTelemetry {
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    pub encoded_fps: f64,
    pub uptime_secs: u64,
    pub total_upload_kbps: u32,
    pub total_bytes_sent: u64,
    pub total_relay_bytes: u64,
    pub total_overruns: u64,
    pub active_tiers: Vec<String>,
    pub auto_compensate: bool,
}

pub struct Streamer {
    inner: Arc<Inner>,
    pub encoder: EncoderSpec,
}

fn make(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory).build().with_context(|| format!("missing element {factory}"))
}

/// Never let serialized ALLOCATION queries block an upstream tee inside a
/// downstream queue when starting/stopping dynamic branches.
fn drop_allocation_queries(pad: &gst::Pad) {
    pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_, info| {
        if let Some(gst::PadProbeData::Query(q)) = &info.data {
            if matches!(q.view(), gst::QueryView::Allocation(_)) {
                return gst::PadProbeReturn::Drop;
            }
        }
        gst::PadProbeReturn::Ok
    });
}

/// raw_tee -> queue -> [scale] -> encoder -> parser -> tee. Syncs state so
/// it can be added to a running pipeline.
fn build_tier(
    pipeline: &gst::Pipeline,
    raw_tee: &gst::Element,
    spec: &EncoderSpec,
    scale: Option<String>,
    settings: &EncoderSettings,
    is_primary: bool,
) -> Result<VideoTier> {
    let queue_desc = if is_primary {
        "queue max-size-buffers=2 leaky=downstream"
    } else {
        "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream"
    };
    let queue = gst::parse::launch(queue_desc)?;
    if !is_primary {
        if let Some(qsink) = queue.static_pad("sink") {
            drop_allocation_queries(&qsink);
        }
    }
    let scaler = scale.map(|s| gst::parse::bin_from_description(&s, true)).transpose()?;
    let enc = encoder::build(spec, settings)?;
    let parse = gst::parse::launch(parse_desc(spec.codec))?;
    let tee = make("tee")?;
    tee.set_property("allow-not-linked", true);

    let mut chain: Vec<gst::Element> = vec![queue];
    if let Some(s) = scaler {
        chain.push(s.upcast());
    }
    chain.extend([enc.clone(), parse, tee.clone()]);
    pipeline.add_many(&chain)?;
    let cleanup = |chain: &[gst::Element], raw_pad: Option<&gst::Pad>| {
        if let Some(pad) = raw_pad {
            if let Some(peer) = pad.peer() {
                let _ = pad.unlink(&peer);
            }
            if let Some(t) = pad.parent_element() {
                t.release_request_pad(pad);
            }
        }
        for e in chain.iter().rev() {
            let _ = e.set_state(gst::State::Null);
            let _ = pipeline.remove(e);
        }
    };
    if let Err(e) = gst::Element::link_many(&chain) {
        cleanup(&chain, None);
        return Err(e.into());
    }
    for e in chain.iter().rev() {
        if let Err(e) = e.sync_state_with_parent() {
            cleanup(&chain, None);
            return Err(e.into());
        }
    }
    let src = match raw_tee.request_pad_simple("src_%u") {
        Some(p) => p,
        None => {
            cleanup(&chain, None);
            anyhow::bail!("raw tee pad");
        }
    };
    if let Err(e) = src.link(&chain[0].static_pad("sink").unwrap()) {
        cleanup(&chain, Some(&src));
        return Err(e.into());
    }
    Ok(VideoTier { spec: *spec, encoder: enc, tee, raw_pad: src, chain })
}

fn teardown_tier(pipeline: &gst::Pipeline, tier: VideoTier) {
    let raw_pad = tier.raw_pad;
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let probe_id = raw_pad.add_probe(gst::PadProbeType::IDLE, move |pad, _| {
        if let Some(peer) = pad.peer() {
            let _ = pad.unlink(&peer);
        }
        let _ = tx.send(());
        gst::PadProbeReturn::Remove
    });
    if rx.recv_timeout(std::time::Duration::from_secs(1)).is_err() {
        if let Some(id) = probe_id {
            raw_pad.remove_probe(id);
        }
        if let Some(peer) = raw_pad.peer() {
            let _ = raw_pad.unlink(&peer);
        }
    }
    if let Some(tee) = raw_pad.parent_element() {
        tee.release_request_pad(&raw_pad);
    }
    if let Some(head_sink) = tier.chain.first().and_then(|e| e.static_pad("sink")) {
        head_sink.send_event(gst::event::FlushStart::new());
    }
    for e in tier.chain.into_iter().rev() {
        let _ = e.set_state(gst::State::Null);
        let _ = pipeline.remove(&e);
    }
}

impl Streamer {
    pub fn new(cfg: &StreamConfig, sig: SignalingHandle, ice: Vec<IceServer>) -> Result<Self> {
        let spec = encoder::pick_for_codec(cfg.encoder.as_deref(), cfg.codec)?;
        let pipeline = gst::Pipeline::with_name("streamer");

        let prepared = capture::prepare_video(&cfg.video, &spec, &cfg.format)?;
        let vsrc = gst::parse::bin_from_description(&prepared.fragment, true).context("building video source")?;
        let raw_tee = make("tee")?;
        raw_tee.set_property("allow-not-linked", true);
        pipeline.add_many([vsrc.upcast_ref(), &raw_tee])?;
        vsrc.link(&raw_tee)?;
        let high = build_tier(
            &pipeline,
            &raw_tee,
            &spec,
            None,
            &EncoderSettings {
                bitrate_kbps: cfg.bitrate_kbps,
                fps: cfg.format.fps,
                keyframe_secs: KEYFRAME_SECS,
            },
            true,
        )?;

        let (atee, audio_rtp, audio_bin) = match capture::audio_fragment(cfg.audio) {
            Some(frag) => {
                let abin = gst::parse::bin_from_description(&frag, true)
                    .context("building audio source")?;
                let artp = gst::parse::bin_from_description(AUDIO_RTP, true)
                    .context("building audio RTP payloader")?;
                let atee = make("tee")?;
                atee.set_property("allow-not-linked", true);
                pipeline.add_many([abin.upcast_ref(), artp.upcast_ref(), &atee])?;
                gst::Element::link_many([abin.upcast_ref(), artp.upcast_ref(), &atee])?;
                (Some(atee), Some(artp), Some(abin))
            }
            None => (None, None, None),
        };

        let first_frame_encoded = Arc::new(AtomicBool::new(false));
        let encoded_frames = Arc::new(AtomicU64::new(0));
        if let Some(enc_src) = high.encoder.static_pad("src") {
            let flag = first_frame_encoded.clone();
            let frames = encoded_frames.clone();
            enc_src.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                flag.store(true, Ordering::Release);
                frames.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        }

        // Relayed viewers only save bandwidth if the main stream is above 720p.
        let relay_saver = cfg.relay_saver && cfg.format.height > RELAY_FORMAT.1;
        Ok(Self {
            inner: Arc::new(Inner {
                pipeline,
                raw_tee,
                high,
                first_frame_encoded,
                encoded_frames,
                started_at: Mutex::new(None),
                last_tick_at: Mutex::new(Instant::now()),
                last_encoded_frames: AtomicU64::new(0),
                encoded_fps: Mutex::new(0.0),
                compat_h264: Mutex::default(),
                low_av1: Mutex::default(),
                low_h264: Mutex::default(),
                atee,
                audio_rtp,
                audio_bin: Mutex::new(audio_bin),
                tier_lock: Mutex::default(),
                peers: Mutex::default(),
                sig: Mutex::new(sig),
                ice: Mutex::new(ice),
                source: cfg.video.clone(),
                spec,
                width: cfg.format.width,
                height: cfg.format.height,
                fps: cfg.format.fps,
                relay_saver: AtomicBool::new(relay_saver),
                per_viewer_compensation: cfg.per_viewer_compensation,
                relay_bytes: AtomicU64::new(0),
                total_bytes_sent: AtomicU64::new(0),
                total_relay_bytes: AtomicU64::new(0),
                total_overruns: AtomicU64::new(0),
                total_upload_kbps: AtomicU32::new(0),
                next_peer_seq: AtomicU64::new(1),
                target_bitrate_kbps: cfg.bitrate_kbps,
                current_bitrate_kbps: AtomicU32::new(cfg.bitrate_kbps),
                auto_bitrate: cfg.auto_bitrate,
                low_loss_streak: AtomicU32::new(0),
                high_loss_streak: AtomicU32::new(0),
                _capture_guard: prepared.guard,
            }),
            encoder: spec,
        })
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.inner.current_bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn target_bitrate_kbps(&self) -> u32 {
        self.inner.target_bitrate_kbps
    }

    /// Hot-swaps the audio capture source (for example to exclude Discord once
    /// it starts) without interrupting video, changing RTP SSRC/seqnums, or
    /// disconnecting viewers.
    pub fn set_audio_source(&self, src: AudioSource) -> Result<()> {
        let Some(audio_rtp) = &self.inner.audio_rtp else { return Ok(()) };
        let Some(frag) = capture::audio_fragment(src) else { return Ok(()) };
        let new_bin = gst::parse::bin_from_description(&frag, true)
            .context("building replacement audio source")?;
        let mut guard = self.inner.audio_bin.lock().unwrap();
        let Some(old_bin) = guard.as_ref() else { return Ok(()) };

        self.inner.pipeline.add(&new_bin)?;
        let old_src = old_bin.static_pad("src").context("old audio src pad")?;
        let new_src = new_bin.static_pad("src").context("new audio src pad")?;
        let rtp_sink = audio_rtp.static_pad("sink").context("audio_rtp sink pad")?;

        // Hold buffers on new_src while starting new_bin so unlinked pushes
        // don't stop its task before the swap, and keep old_bin intact on error.
        let block_id = new_src.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| gst::PadProbeReturn::Ok);
        if let Err(e) = new_bin.sync_state_with_parent() {
            if let Some(id) = block_id {
                new_src.remove_probe(id);
            }
            let _ = new_bin.set_state(gst::State::Null);
            let _ = self.inner.pipeline.remove(&new_bin);
            return Err(anyhow::Error::new(e).context("starting replacement audio source"));
        }

        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let old_src_c = old_src.clone();
        let new_src_c = new_src.clone();
        let rtp_sink_c = rtp_sink.clone();
        let idle_id = old_src.add_probe(gst::PadProbeType::IDLE, move |_, _| {
            let _ = old_src_c.unlink(&rtp_sink_c);
            let res = new_src_c.link(&rtp_sink_c).map(|_| ()).map_err(|e| format!("{e:?}"));
            let _ = tx.send(res);
            gst::PadProbeReturn::Remove
        });
        let link_res = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(res) => res,
            Err(_) => {
                if let Some(id) = idle_id {
                    old_src.remove_probe(id);
                }
                let _ = old_src.unlink(&rtp_sink);
                new_src.link(&rtp_sink).map(|_| ()).map_err(|e| format!("{e:?}"))
            }
        };
        if let Some(id) = block_id {
            new_src.remove_probe(id);
        }
        if let Err(e) = link_res {
            let _ = old_src.link(&rtp_sink);
            let _ = new_bin.set_state(gst::State::Null);
            let _ = self.inner.pipeline.remove(&new_bin);
            anyhow::bail!("relinking audio source failed: {e}");
        }

        let old_bin = guard.replace(new_bin).expect("old audio bin present");
        drop(guard);

        let pipeline = self.inner.pipeline.clone();
        std::thread::spawn(move || {
            let _ = old_bin.set_state(gst::State::Null);
            let _ = pipeline.remove(&old_bin);
        });
        log::info!("audio source swapped seamlessly");
        Ok(())
    }

    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.inner.pipeline
    }

    pub fn viewer_count(&self) -> usize {
        self.inner.peers.lock().unwrap().len()
    }

    pub fn start(&self) -> Result<()> {
        self.inner.pipeline.set_state(gst::State::Playing).context("could not start capture pipeline")?;
        *self.inner.started_at.lock().unwrap() = Some(Instant::now());
        self.inner.send_sig(ClientMsg::Stream { streaming: true });
        Ok(())
    }

    /// Starts the pipeline and waits briefly for either the first encoded frame
    /// or an immediate bus error (e.g. NVENC `Failed to open session` on hybrid GPUs).
    pub fn start_and_verify(&self, timeout: std::time::Duration) -> Result<()> {
        self.inner.pipeline.set_state(gst::State::Playing).context("could not start capture pipeline")?;
        *self.inner.started_at.lock().unwrap() = Some(Instant::now());
        let bus = self.inner.pipeline.bus().context("missing pipeline bus")?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.inner.first_frame_encoded.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(msg) = bus.timed_pop_filtered(
                Some(gst::ClockTime::from_mseconds(25)),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        anyhow::bail!("{} ({})", e.error(), e.debug().unwrap_or_default());
                    }
                    gst::MessageView::Eos(_) => anyhow::bail!("capture pipeline ended unexpectedly"),
                    _ => {}
                }
            }
            if std::time::Instant::now() >= deadline {
                return Ok(());
            }
        }
    }

    pub fn announce(&self) {
        self.inner.send_sig(ClientMsg::Stream { streaming: true });
    }

    pub fn abort_unannounced(&self) {
        let _ = self.inner.pipeline.set_state(gst::State::Null);
    }

    /// Replaces the signaling handle after an automatic room reconnect while
    /// keeping the capture and encoder pipeline running uninterrupted.
    pub fn reconnected(&self, sig: SignalingHandle, ice: Vec<IceServer>) {
        let stale_ids: Vec<String> = self.inner.peers.lock().unwrap().keys().cloned().collect();
        for id in stale_ids {
            remove_peer(&self.inner, &id);
        }
        *self.inner.sig.lock().unwrap() = sig;
        *self.inner.ice.lock().unwrap() = ice;
        self.inner.send_sig(ClientMsg::Stream { streaming: true });
    }

    pub fn stop(&self) {
        let peers: Vec<(String, PeerConn)> = self.inner.peers.lock().unwrap().drain().collect();
        for (id, _) in &peers {
            self.inner.signal(id, Payload::Bye);
        }
        self.report_relay_usage();
        self.inner.send_sig(ClientMsg::Stream { streaming: false });
        let _ = self.inner.pipeline.set_state(gst::State::Null);
        for (_, peer) in peers {
            for b in std::iter::once(peer.video).chain(peer.audio) {
                if let Some(tee) = b.tee_pad.parent_element() {
                    tee.release_request_pad(&b.tee_pad);
                }
                let _ = self.inner.pipeline.remove(&b.elem);
            }
            let _ = self.inner.pipeline.remove(&peer.webrtc);
        }
        let _tier_guard = self.inner.tier_lock.lock().unwrap();
        for tier in [
            self.inner.compat_h264.lock().unwrap().take(),
            self.inner.low_av1.lock().unwrap().take(),
            self.inner.low_h264.lock().unwrap().take(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(tee) = tier.raw_pad.parent_element() {
                tee.release_request_pad(&tier.raw_pad);
            }
            for e in tier.chain.into_iter().rev() {
                let _ = self.inner.pipeline.remove(&e);
            }
        }
    }

    pub fn handle(&self, msg: ServerMsg) {
        match msg {
            ServerMsg::Signal { from, payload } => self.handle_payload(&from, payload),
            ServerMsg::PeerLeft { id } => remove_peer(&self.inner, &id),
            ServerMsg::Error { message } => log::warn!("server: {message}"),
            _ => {}
        }
    }

    fn handle_payload(&self, from: &str, payload: Payload) {
        let webrtc = || self.inner.peers.lock().unwrap().get(from).map(|p| p.webrtc.clone());
        let res = match payload {
            Payload::Watch { codecs } => add_peer(&self.inner, from, &codecs),
            Payload::Answer { sdp } => match webrtc() {
                Some(w) => webrtc::accept_answer(&w, &sdp),
                None => Ok(()),
            },
            Payload::Ice { candidate, mline } => {
                if let Some(w) = webrtc() {
                    webrtc::add_ice(&w, mline, &candidate);
                }
                Ok(())
            }
            Payload::Bye => {
                remove_peer(&self.inner, from);
                Ok(())
            }
            Payload::Offer { .. } => Ok(()), // streamers only send offers
        };
        if let Err(e) = res {
            log::error!("viewer {from}: {e:#}");
        }
    }

    /// Call about once a second: checks each viewer's network path, applies
    /// per-viewer compensation / relay-saver tiering, adapts global bitrate on
    /// widespread congestion, and accumulates relayed bytes.
    pub fn tick(&self) -> Vec<ViewerInfo> {
        let snapshot: Vec<(String, gst::Element)> =
            self.inner.peers.lock().unwrap().iter().map(|(id, p)| (id.clone(), p.webrtc.clone())).collect();
        let now = Instant::now();
        {
            let mut last_at = self.inner.last_tick_at.lock().unwrap();
            let dt = now.saturating_duration_since(*last_at).as_secs_f64();
            if dt >= 0.2 {
                let total_enc = self.inner.encoded_frames.load(Ordering::Relaxed);
                let prev_enc = self.inner.last_encoded_frames.swap(total_enc, Ordering::Relaxed);
                *self.inner.encoded_fps.lock().unwrap() = total_enc.saturating_sub(prev_enc) as f64 / dt;
                *last_at = now;
            }
        }
        let mut out = Vec::new();
        let mut losses = Vec::new();
        let mut evals: Vec<(String, webrtc::LinkStats, bool)> = Vec::with_capacity(snapshot.len());
        let mut degraded_count = 0usize;
        let mut total_overruns = 0u32;
        let mut sum_send_kbps = 0u32;

        for (id, w) in snapshot {
            let stats = webrtc::stats(&w);
            let relayed = stats.as_ref().and_then(webrtc::is_relayed);
            let bytes = stats.as_ref().map(webrtc::bytes_sent).unwrap_or(0);
            let link = stats.as_ref().map(webrtc::link_stats).unwrap_or_default();
            if let Some(loss) = link.loss_pct {
                losses.push(loss);
            }

            let (overruns, connected_at, relay_switch_to) = {
                let mut peers = self.inner.peers.lock().unwrap();
                let Some(p) = peers.get_mut(&id) else { continue };
                if p.relayed != relayed {
                    log::info!("viewer {id}: {}", if relayed == Some(true) { "via TURN relay" } else { "direct" });
                }
                p.relayed = relayed;
                let delta_bytes = bytes.saturating_sub(p.last_bytes);
                let dt_peer = now.saturating_duration_since(p.last_stats_at).as_secs_f64();
                p.send_kbps = if dt_peer > 0.05 {
                    ((delta_bytes as f64 * 8.0) / (dt_peer * 1000.0)).round() as u32
                } else {
                    0
                };
                p.last_stats_at = now;
                p.last_bytes = bytes;
                sum_send_kbps = sum_send_kbps.saturating_add(p.send_kbps);
                self.inner.total_bytes_sent.fetch_add(delta_bytes, Ordering::Relaxed);
                if relayed == Some(true) {
                    self.inner.relay_bytes.fetch_add(delta_bytes, Ordering::Relaxed);
                    self.inner.total_relay_bytes.fetch_add(delta_bytes, Ordering::Relaxed);
                }
                let ov = p.overruns.swap(0, Ordering::Relaxed);
                p.total_overruns = p.total_overruns.saturating_add(ov as u64);
                self.inner.total_overruns.fetch_add(ov as u64, Ordering::Relaxed);
                let relay_to = (self.inner.relay_saver.load(Ordering::Relaxed)
                    && relayed == Some(true)
                    && !p.tier.is_low())
                .then(|| Tier::low_for(p.codec));
                (ov, p.connected_at, relay_to)
            };

            if let Some(low_tier) = relay_switch_to {
                if let Err(e) = switch_tier(&self.inner, &id, low_tier) {
                    // Don't retry every tick; relayed viewers just keep full quality.
                    log::warn!("could not create the relay quality tier, disabling it: {e:#}");
                    self.inner.relay_saver.store(false, Ordering::Relaxed);
                }
            }

            let in_grace = now.saturating_duration_since(connected_at) < Duration::from_secs(5);
            let input = PeerEvalInput { loss_pct: link.loss_pct, rtt_ms: link.rtt_ms, overruns };
            let (degraded, _) = {
                let mut peers = self.inner.peers.lock().unwrap();
                let Some(p) = peers.get_mut(&id) else { continue };
                if in_grace {
                    p.bad_streak = 0;
                    p.good_streak = 0;
                    (false, false)
                } else {
                    let mut st = PeerCompState {
                        bad_streak: p.bad_streak,
                        good_streak: p.good_streak,
                        rtt_baseline_ms: p.rtt_baseline_ms,
                        last_tier_change: p.last_tier_change,
                    };
                    let res = update_peer_health(&mut st, input);
                    p.bad_streak = st.bad_streak;
                    p.good_streak = st.good_streak;
                    p.rtt_baseline_ms = st.rtt_baseline_ms;
                    res
                }
            };
            if degraded {
                degraded_count += 1;
            }
            total_overruns = total_overruns.saturating_add(overruns);
            evals.push((id, link, degraded));
        }
        self.inner.total_upload_kbps.store(sum_send_kbps, Ordering::Relaxed);

        let total_peers = evals.len();
        let (widespread, global_healthy, metric_loss) =
            global_upload_decision(degraded_count, total_overruns, &losses, total_peers);
        let target = self.inner.target_bitrate_kbps;
        let floor = (target * 45 / 100).max(2500).min(target);

        if self.inner.auto_bitrate && total_peers > 0 {
            let cur = self.inner.current_bitrate_kbps.load(Ordering::Relaxed);
            let update_encoders = |kbps: u32| {
                encoder::set_bitrate(&self.inner.high.encoder, &self.inner.spec, kbps);
                if let Some(compat) = self.inner.compat_h264.lock().unwrap().as_ref() {
                    encoder::set_bitrate(&compat.encoder, &compat.spec, kbps);
                }
            };
            if widespread {
                self.inner.low_loss_streak.store(0, Ordering::Relaxed);
                let drop_streak = self.inner.high_loss_streak.fetch_add(1, Ordering::Relaxed) + 1;
                if drop_streak >= 3 {
                    self.inner.high_loss_streak.store(0, Ordering::Relaxed);
                    let next = ((cur as f64 * 0.85).round() as u32).max(floor);
                    if next < cur {
                        log::info!(
                            "widespread congestion (loss {metric_loss:.1}%): stepping bitrate {cur} -> {next} kbps"
                        );
                        self.inner.current_bitrate_kbps.store(next, Ordering::Relaxed);
                        update_encoders(next);
                    }
                }
            } else if global_healthy && cur < target {
                self.inner.high_loss_streak.store(0, Ordering::Relaxed);
                let streak = self.inner.low_loss_streak.fetch_add(1, Ordering::Relaxed) + 1;
                if streak >= 5 {
                    self.inner.low_loss_streak.store(0, Ordering::Relaxed);
                    let next = ((cur as f64 * 1.10).round() as u32).max(cur + 250).min(target);
                    if next > cur {
                        log::info!("network healthy: recovering bitrate {cur} -> {next} kbps");
                        self.inner.current_bitrate_kbps.store(next, Ordering::Relaxed);
                        update_encoders(next);
                    }
                }
            } else {
                self.inner.high_loss_streak.store(0, Ordering::Relaxed);
                self.inner.low_loss_streak.store(0, Ordering::Relaxed);
            }
        }

        let mut tier_changed = false;
        if self.inner.per_viewer_compensation {
            let at_floor = !self.inner.auto_bitrate || self.inner.current_bitrate_kbps.load(Ordering::Relaxed) <= floor;
            let allow_downgrade = !widespread || at_floor;
            let relay_saver = self.inner.relay_saver.load(Ordering::Relaxed);
            for (id, _, _) in &evals {
                let target_switch = {
                    let mut peers = self.inner.peers.lock().unwrap();
                    let Some(p) = peers.get_mut(id) else { continue };
                    let mut st = PeerCompState {
                        bad_streak: p.bad_streak,
                        good_streak: p.good_streak,
                        rtt_baseline_ms: p.rtt_baseline_ms,
                        last_tier_change: p.last_tier_change,
                    };
                    let relay_pinned = relay_saver && p.relayed == Some(true);
                    let action = decide_peer_tier_action(&mut st, p.tier.is_low(), relay_pinned, allow_downgrade, now);
                    p.bad_streak = st.bad_streak;
                    p.good_streak = st.good_streak;
                    p.last_tier_change = st.last_tier_change;
                    match action {
                        CompAction::Downgrade => Some(Tier::low_for(p.codec)),
                        CompAction::Promote => Some(p.preferred_tier),
                        CompAction::None => None,
                    }
                };
                if let Some(to) = target_switch {
                    match switch_tier(&self.inner, id, to) {
                        Ok(()) => tier_changed = true,
                        Err(e) => {
                            log::warn!("viewer {id}: compensation tier switch to {to:?} skipped: {e:#}");
                        }
                    }
                }
            }
        }
        if tier_changed {
            cleanup_idle_tiers(&self.inner, false);
        }

        for (id, link, degraded) in evals {
            let peers = self.inner.peers.lock().unwrap();
            if let Some(p) = peers.get(&id) {
                out.push(ViewerInfo {
                    id,
                    relayed: p.relayed,
                    reduced_quality: p.tier.is_low(),
                    codec: p.codec,
                    rtt_ms: link.rtt_ms,
                    loss_pct: link.loss_pct,
                    tier: p.tier.as_str().to_string(),
                    jitter_ms: link.jitter_ms,
                    send_kbps: p.send_kbps,
                    bytes_sent: p.last_bytes,
                    overruns_total: p.total_overruns,
                    nack_count: link.nack_count,
                    waiting_keyframe: p.wait_keyframe.load(Ordering::Relaxed),
                    degraded,
                });
            }
        }
        out
    }

    /// Snapshot of encoder, upload and compensation telemetry for the stream.
    pub fn telemetry(&self) -> StreamTelemetry {
        let mut active_tiers = vec![format!("Principal ({})", self.inner.high.spec.label)];
        if let Some(compat) = self.inner.compat_h264.lock().unwrap().as_ref() {
            active_tiers.push(format!("Compat H.264 ({})", compat.spec.label));
        }
        if self.inner.low_av1.lock().unwrap().is_some() {
            active_tiers.push("Compensação AV1 720p".to_string());
        }
        if self.inner.low_h264.lock().unwrap().is_some() {
            active_tiers.push("Compensação H.264 720p".to_string());
        }
        StreamTelemetry {
            width: self.inner.width,
            height: self.inner.height,
            target_fps: self.inner.fps,
            encoded_fps: *self.inner.encoded_fps.lock().unwrap(),
            uptime_secs: self.inner.started_at.lock().unwrap().map_or(0, |t| t.elapsed().as_secs()),
            total_upload_kbps: self.inner.total_upload_kbps.load(Ordering::Relaxed),
            total_bytes_sent: self.inner.total_bytes_sent.load(Ordering::Relaxed),
            total_relay_bytes: self.inner.total_relay_bytes.load(Ordering::Relaxed),
            total_overruns: self.inner.total_overruns.load(Ordering::Relaxed),
            active_tiers,
            auto_compensate: self.inner.auto_bitrate || self.inner.per_viewer_compensation,
        }
    }

    /// Bytes pushed through TURN since the last call.
    pub fn take_relay_bytes(&self) -> u64 {
        self.inner.relay_bytes.swap(0, Ordering::Relaxed)
    }

    /// Reports accumulated relay usage to the server (for the monthly TURN cap).
    pub fn report_relay_usage(&self) {
        let bytes = self.take_relay_bytes();
        if bytes > 0 {
            self.inner.send_sig(ClientMsg::TurnUsage { bytes });
        }
    }

    /// Interprets a pipeline bus message: Ok(false) on EOS, Err on pipeline error.
    pub fn handle_bus(&self, msg: &gst::Message) -> Result<bool> {
        webrtc::check_bus_message(msg)
    }

    /// Runs until Ctrl-C, a pipeline error, or the signaling connection drops.
    pub async fn run(&self, mut events: mpsc::UnboundedReceiver<ServerMsg>) -> Result<()> {
        let bus = self.inner.pipeline.bus().expect("pipeline bus");
        let mut bus_stream = bus.stream();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        let mut ticks = 0u64;
        let result = loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Some(msg) => self.handle(msg),
                    None => break Err(anyhow::anyhow!("lost connection to signaling server")),
                },
                Some(msg) = bus_stream.next() => match webrtc::check_bus_message(&msg) {
                    Ok(true) => {}
                    Ok(false) => break Ok(()),
                    Err(e) => break Err(e),
                },
                _ = tick.tick() => {
                    self.tick();
                    ticks += 1;
                    if ticks.is_multiple_of(15) {
                        self.report_relay_usage();
                    }
                }
                _ = tokio::signal::ctrl_c() => break Ok(()),
            }
        };
        self.stop();
        result
    }
}

#[derive(Debug, Clone, Copy)]
struct PeerEvalInput {
    loss_pct: Option<f64>,
    rtt_ms: Option<f64>,
    overruns: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct PeerCompState {
    bad_streak: u32,
    good_streak: u32,
    rtt_baseline_ms: Option<f64>,
    last_tier_change: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompAction {
    None,
    Downgrade,
    Promote,
}

fn update_peer_health(st: &mut PeerCompState, input: PeerEvalInput) -> (bool, bool) {
    let loss = input.loss_pct.unwrap_or(0.0);
    let rtt = input.rtt_ms.unwrap_or(0.0);
    if let Some(rtt_val) = input.rtt_ms {
        if loss < 1.0 {
            st.rtt_baseline_ms = Some(match st.rtt_baseline_ms {
                Some(b) => 0.9 * b + 0.1 * rtt_val,
                None => rtt_val,
            });
        }
    }
    let degraded = loss > 4.0
        || input.overruns >= 3
        || (rtt > 220.0 && loss > 1.5)
        || (st.rtt_baseline_ms.is_some_and(|b| rtt > b + 120.0) && loss > 1.5);
    let has_stats = input.loss_pct.is_some() || input.rtt_ms.is_some();
    let healthy = has_stats && input.overruns == 0 && loss < 1.0 && input.rtt_ms.is_none_or(|r| r < 180.0);

    if degraded {
        st.bad_streak += 1;
        st.good_streak = 0;
    } else if healthy {
        st.good_streak += 1;
        st.bad_streak = 0;
    } else {
        st.bad_streak = 0;
        st.good_streak = 0;
    }
    (degraded, healthy)
}

fn decide_peer_tier_action(
    st: &mut PeerCompState,
    is_low: bool,
    relay_pinned: bool,
    allow_downgrade: bool,
    now: Instant,
) -> CompAction {
    if !is_low {
        let cooled = st
            .last_tier_change
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(15));
        if allow_downgrade && st.bad_streak >= 4 && cooled {
            st.bad_streak = 0;
            st.good_streak = 0;
            st.last_tier_change = Some(now);
            return CompAction::Downgrade;
        }
    } else {
        let cooled = st
            .last_tier_change
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(20));
        if !relay_pinned && st.good_streak >= 15 && cooled {
            st.good_streak = 0;
            st.bad_streak = 0;
            st.last_tier_change = Some(now);
            return CompAction::Promote;
        }
    }
    CompAction::None
}

fn global_upload_decision(
    degraded_count: usize,
    total_overruns: u32,
    losses: &[f64],
    total_peers: usize,
) -> (bool, bool, f64) {
    if total_peers == 0 {
        return (false, false, 0.0);
    }
    let widespread = (total_peers == 1 && degraded_count == 1)
        || (total_peers >= 2 && degraded_count >= 2 && degraded_count * 2 >= total_peers);
    let median_loss = if losses.is_empty() {
        0.0
    } else {
        let mut sorted = losses.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        if n % 2 == 1 { sorted[n / 2] } else { (sorted[n / 2 - 1] + sorted[n / 2]) * 0.5 }
    };
    let global_healthy = !losses.is_empty()
        && median_loss < 1.0
        && degraded_count * 2 < total_peers
        && total_overruns == 0;
    (widespread, global_healthy, median_loss)
}

/// Drop-until-keyframe filter for a peer's `vq` src pad: prevents visual corruption
/// after queue overrun or tier switch by dropping delta frames until an IDR arrives
/// (with a 3s failsafe so video never stalls indefinitely).
fn should_drop_until_keyframe(
    wait_kf: &AtomicBool,
    wait_since: &Mutex<Option<Instant>>,
    is_delta: bool,
    now: Instant,
) -> bool {
    if !wait_kf.load(Ordering::Acquire) {
        return false;
    }
    if !is_delta {
        wait_kf.store(false, Ordering::Release);
        *wait_since.lock().unwrap() = None;
        return false;
    }
    let expired = wait_since
        .lock()
        .unwrap()
        .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(3));
    if expired {
        wait_kf.store(false, Ordering::Release);
        *wait_since.lock().unwrap() = None;
        return false;
    }
    true
}

fn cleanup_idle_tiers(inner: &Inner, check_compat: bool) {
    let _tier_guard = inner.tier_lock.lock().unwrap();
    let (has_compat, has_low_av1, has_low_h264) = {
        let peers = inner.peers.lock().unwrap();
        (
            peers.values().any(|p| p.tier == Tier::CompatH264),
            peers.values().any(|p| p.tier == Tier::LowAv1),
            peers.values().any(|p| p.tier == Tier::LowH264),
        )
    };
    if check_compat && !has_compat {
        if let Some(t) = inner.compat_h264.lock().unwrap().take() {
            teardown_tier(&inner.pipeline, t);
            log::info!("stopped parallel H.264 tier (no H.264-only viewers left)");
        }
    }
    if !has_low_av1 {
        if let Some(t) = inner.low_av1.lock().unwrap().take() {
            teardown_tier(&inner.pipeline, t);
            log::info!("stopped idle LowAv1 compensation tier");
        }
    }
    if !has_low_h264 {
        if let Some(t) = inner.low_h264.lock().unwrap().take() {
            teardown_tier(&inner.pipeline, t);
            log::info!("stopped idle LowH264 compensation tier");
        }
    }
}

fn build_h264_tier(
    inner: &Inner,
    kbps: u32,
    downscale_to: Option<(u32, u32)>,
    label: &str,
) -> Result<VideoTier> {
    let candidates = encoder::h264_candidates_for(&inner.high.spec);
    if candidates.is_empty() {
        anyhow::bail!("no compatible H.264 encoder found");
    }
    let settings = EncoderSettings { bitrate_kbps: kbps, fps: inner.fps, keyframe_secs: KEYFRAME_SECS };
    let mut last_err = None;
    for spec in candidates {
        let conv = match downscale_to {
            Some((w, h)) if inner.height > h => {
                Some(capture::downscale_from_fragment(&inner.source, &inner.high.spec, &spec, w, h))
            }
            _ => capture::raw_conversion_fragment(&inner.source, &inner.high.spec, &spec),
        };
        log::info!("starting {label} {} tier ({kbps} kbps)", spec.label);
        match build_tier(&inner.pipeline, &inner.raw_tee, &spec, conv, &settings, false) {
            Ok(t) => return Ok(t),
            Err(e) => {
                log::warn!("{label} candidate {} failed: {e:#}; trying next", spec.factory);
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("all H.264 encoders failed for {label}")))
}

fn tier_tee(inner: &Inner, tier: Tier) -> Result<(gst::Element, gst::Element, VideoCodec)> {
    match tier {
        Tier::High => Ok((inner.high.tee.clone(), inner.high.encoder.clone(), inner.high.spec.codec)),
        Tier::CompatH264 => {
            let _tier_guard = inner.tier_lock.lock().unwrap();
            if let Some(t) = inner.compat_h264.lock().unwrap().as_ref() {
                return Ok((t.tee.clone(), t.encoder.clone(), t.spec.codec));
            }
            let kbps = inner.current_bitrate_kbps.load(Ordering::Relaxed);
            let t = build_h264_tier(inner, kbps, None, "parallel CompatH264")?;
            let res = (t.tee.clone(), t.encoder.clone(), t.spec.codec);
            *inner.compat_h264.lock().unwrap() = Some(t);
            Ok(res)
        }
        Tier::LowAv1 => {
            let _tier_guard = inner.tier_lock.lock().unwrap();
            let mut low = inner.low_av1.lock().unwrap();
            if low.is_none() {
                let (w, h) = COMP_FORMAT;
                let kbps = comp_bitrate_kbps(inner.target_bitrate_kbps);
                let scale = (inner.height > h)
                    .then(|| capture::downscale_fragment(&inner.source, &inner.spec, w, h));
                log::info!("starting LowAv1 tier ({w}x{h} @ {kbps} kbps)");
                *low = Some(build_tier(
                    &inner.pipeline,
                    &inner.raw_tee,
                    &inner.spec,
                    scale,
                    &EncoderSettings { bitrate_kbps: kbps, fps: inner.fps, keyframe_secs: KEYFRAME_SECS },
                    false,
                )?);
            }
            let t = low.as_ref().unwrap();
            Ok((t.tee.clone(), t.encoder.clone(), t.spec.codec))
        }
        Tier::LowH264 => {
            let _tier_guard = inner.tier_lock.lock().unwrap();
            if let Some(t) = inner.low_h264.lock().unwrap().as_ref() {
                return Ok((t.tee.clone(), t.encoder.clone(), t.spec.codec));
            }
            let kbps = comp_bitrate_kbps(inner.target_bitrate_kbps);
            let t = build_h264_tier(inner, kbps, Some(COMP_FORMAT), "LowH264")?;
            let res = (t.tee.clone(), t.encoder.clone(), t.spec.codec);
            *inner.low_h264.lock().unwrap() = Some(t);
            Ok(res)
        }
    }
}

/// Moves a viewer's video branch to another tier's tee without a gap in its RTP stream.
fn switch_tier(inner: &Inner, id: &str, to: Tier) -> Result<()> {
    let (tee, enc, _) = tier_tee(inner, to)?;
    let (old_pad, sink, wait_kf, wait_since) = {
        let peers = inner.peers.lock().unwrap();
        let p = peers.get(id).context("viewer left")?;
        if p.tier == to {
            return Ok(());
        }
        (
            p.video.tee_pad.clone(),
            p.video.elem.static_pad("sink").unwrap(),
            p.wait_keyframe.clone(),
            p.wait_kf_since.clone(),
        )
    };
    let new_pad = tee.request_pad_simple("src_%u").context("tee pad")?;
    {
        let mut peers = inner.peers.lock().unwrap();
        let Some(p) = peers.get_mut(id) else {
            tee.release_request_pad(&new_pad);
            anyhow::bail!("viewer left");
        };
        p.video.tee_pad = new_pad.clone();
        p.tier = to;
        p.last_tier_change = Some(Instant::now());
        *p.current_encoder.lock().unwrap() = enc.clone();
    }

    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let sink_c = sink.clone();
    let new_pad_c = new_pad.clone();
    let enc_c = enc.clone();
    let wait_kf_c = wait_kf.clone();
    let wait_since_c = wait_since.clone();
    let probe_id = old_pad.add_probe(gst::PadProbeType::IDLE, move |pad, _| {
        let _ = pad.unlink(&sink_c);
        *wait_since_c.lock().unwrap() = Some(Instant::now());
        wait_kf_c.store(true, Ordering::Release);
        let attached = sink_c.parent_element().is_some_and(|e| e.parent().is_some());
        if attached {
            if let Err(e) = new_pad_c.link(&sink_c) {
                log::error!("relinking viewer branch failed: {e:?}");
            } else {
                encoder::request_keyframe(&enc_c);
            }
        } else if let Some(t) = new_pad_c.parent_element() {
            t.release_request_pad(&new_pad_c);
        }
        let _ = tx.send(());
        gst::PadProbeReturn::Remove
    });
    if rx.recv_timeout(Duration::from_secs(1)).is_err() {
        if let Some(id) = probe_id {
            old_pad.remove_probe(id);
        }
        let _ = old_pad.unlink(&sink);
        *wait_since.lock().unwrap() = Some(Instant::now());
        wait_kf.store(true, Ordering::Release);
        let attached = sink.parent_element().is_some_and(|e| e.parent().is_some());
        if attached {
            if let Err(e) = new_pad.link(&sink) {
                log::error!("relinking viewer branch failed on timeout: {e:?}");
            } else {
                encoder::request_keyframe(&enc);
            }
        } else if let Some(t) = new_pad.parent_element() {
            t.release_request_pad(&new_pad);
        }
    }
    if let Some(t) = old_pad.parent_element() {
        t.release_request_pad(&old_pad);
    }
    log::info!("viewer {id}: switched to {to:?} quality");
    Ok(())
}

fn add_peer(inner: &Arc<Inner>, id: &str, codecs: &[String]) -> Result<()> {
    if inner.peers.lock().unwrap().contains_key(id) {
        remove_peer(inner, id); // viewer reconnecting: start fresh
    }
    if inner.peers.lock().unwrap().len() >= MAX_VIEWERS {
        log::warn!("refusing viewer {id}: limit of {MAX_VIEWERS} reached");
        inner.signal(id, Payload::Bye);
        return Ok(());
    }

    let wants_av1 = codecs.iter().any(|c| c.eq_ignore_ascii_case("av1"));
    let target_tier = if inner.high.spec.codec == VideoCodec::Av1 && !wants_av1 {
        Tier::CompatH264
    } else {
        Tier::High
    };
    let (video_tee, tier_enc, codec) = tier_tee(inner, target_tier)?;

    let sig = inner.sig.lock().unwrap().clone();
    let ice = inner.ice.lock().unwrap().clone();
    let seq = inner.next_peer_seq.fetch_add(1, Ordering::Relaxed);
    let webrtc = webrtc::new_webrtcbin(&format!("peer-{id}-{seq}"), &ice, &sig, id)?;
    {
        let remote = id.to_owned();
        webrtc.connect("on-negotiation-needed", false, move |values| {
            let w = values[0].get::<gst::Element>().expect("webrtcbin");
            let (sig, remote) = (sig.clone(), remote.clone());
            webrtc::create_offer(&w, move |sdp| sig.signal(&remote, Payload::Offer { sdp }));
            None
        });
    }
    {
        let weak: Weak<Inner> = Arc::downgrade(inner);
        let remote = id.to_owned();
        webrtc.connect_notify(Some("connection-state"), move |w, _| {
            use gst_webrtc::WebRTCPeerConnectionState as S;
            if matches!(w.property::<S>("connection-state"), S::Failed) {
                let (weak, remote) = (weak.clone(), remote.clone());
                // Tear down off the webrtcbin thread to avoid deadlocking it.
                std::thread::spawn(move || {
                    if let Some(inner) = weak.upgrade() {
                        log::warn!("viewer {remote}: connection failed");
                        remove_peer(&inner, &remote);
                    }
                });
            }
        });
    }
    inner.pipeline.add(&webrtc)?;

    // Build and link elems -> webrtcbin, sync webrtcbin + elems to Playing BEFORE
    // linking onto the live tees so buffers never hit a Null element/webrtcbin
    // and on-negotiation-needed fires once with both video & audio transceivers.
    let wait_keyframe = Arc::new(AtomicBool::new(true));
    let wait_kf_since: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(Some(Instant::now())));
    let overruns = Arc::new(AtomicU32::new(0));
    let current_encoder = Arc::new(Mutex::new(tier_enc.clone()));

    let wire_to_webrtc = |elem: gst::Element, is_video: bool| -> Result<gst::Element> {
        inner.pipeline.add(&elem)?;
        if let Err(e) = (|| -> Result<()> {
            let sink = webrtc.request_pad_simple("sink_%u").context("webrtcbin sink pad")?;
            elem.static_pad("src").unwrap().link(&sink)?;
            let transceiver = sink.property::<gst_webrtc::WebRTCRTPTransceiver>("transceiver");
            transceiver.set_property("direction", gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly);
            if is_video {
                webrtc::enable_nack(&transceiver);
            }
            Ok(())
        })() {
            let _ = elem.set_state(gst::State::Null);
            let _ = inner.pipeline.remove(&elem);
            return Err(e);
        }
        Ok(elem)
    };
    let setup = (|| -> Result<(Branch, Option<Branch>)> {
        let video_bin = gst::parse::bin_from_description(peer_video_desc(codec), true)?;
        if let Some(vq) = video_bin.by_name("vq") {
            let ov_c = overruns.clone();
            let wf_c = wait_keyframe.clone();
            let ws_c = wait_kf_since.clone();
            let enc_c = current_encoder.clone();
            let last_pli = Arc::new(Mutex::new(None::<Instant>));
            vq.connect("overrun", false, move |_| {
                ov_c.fetch_add(1, Ordering::Relaxed);
                let now = Instant::now();
                let was_waiting = wf_c.swap(true, Ordering::AcqRel);
                if !was_waiting {
                    *ws_c.lock().unwrap() = Some(now);
                }
                let mut lp = last_pli.lock().unwrap();
                let should_req = !was_waiting
                    || lp.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(1000));
                if should_req {
                    *lp = Some(now);
                    drop(lp);
                    let enc = enc_c.lock().unwrap().clone();
                    std::thread::spawn(move || encoder::request_keyframe(&enc));
                }
                None
            });
            if let Some(vq_src) = vq.static_pad("src") {
                let wf_c = wait_keyframe.clone();
                let ws_c = wait_kf_since.clone();
                vq_src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(gst::PadProbeData::Buffer(buf)) = &info.data {
                        let is_delta = buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                        if should_drop_until_keyframe(&wf_c, &ws_c, is_delta, Instant::now()) {
                            return gst::PadProbeReturn::Drop;
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
        }
        let video_elem = wire_to_webrtc(video_bin.upcast(), true)?;
        // Never let serialized ALLOCATION queries block the shared encoder tee
        // inside a per-viewer queue (RTP payloader + webrtcbin don't share pools).
        if let Some(vsink) = video_elem.static_pad("sink") {
            drop_allocation_queries(&vsink);
        }
        let audio_elem = match &inner.atee {
            Some(_) => match wire_to_webrtc(gst::parse::launch(PEER_QUEUE)?, false) {
                Ok(a) => Some(a),
                Err(e) => {
                    let _ = video_elem.set_state(gst::State::Null);
                    let _ = inner.pipeline.remove(&video_elem);
                    return Err(e);
                }
            },
            None => None,
        };

        let cleanup_elems = |v: &gst::Element, a: Option<&gst::Element>| {
            if let Some(ae) = a {
                let _ = ae.set_state(gst::State::Null);
                let _ = inner.pipeline.remove(ae);
            }
            let _ = v.set_state(gst::State::Null);
            let _ = inner.pipeline.remove(v);
        };

        if let Err(e) = webrtc.sync_state_with_parent() {
            cleanup_elems(&video_elem, audio_elem.as_ref());
            return Err(e.into());
        }
        if let Err(e) = video_elem.sync_state_with_parent() {
            cleanup_elems(&video_elem, audio_elem.as_ref());
            return Err(e.into());
        }
        if let Some(ae) = &audio_elem {
            if let Err(e) = ae.sync_state_with_parent() {
                cleanup_elems(&video_elem, audio_elem.as_ref());
                return Err(e.into());
            }
        }

        let video_pad = video_tee.request_pad_simple("src_%u").context("video tee pad")?;
        if let Err(e) = video_pad.link(&video_elem.static_pad("sink").unwrap()) {
            video_tee.release_request_pad(&video_pad);
            cleanup_elems(&video_elem, audio_elem.as_ref());
            return Err(e.into());
        }
        let video = Branch { tee_pad: video_pad, elem: video_elem };

        let audio = match (&inner.atee, audio_elem) {
            (Some(atee), Some(ae)) => {
                let apad = match atee.request_pad_simple("src_%u") {
                    Some(p) => p,
                    None => {
                        if let Some(peer_pad) = video.tee_pad.peer() {
                            let _ = video.tee_pad.unlink(&peer_pad);
                        }
                        video_tee.release_request_pad(&video.tee_pad);
                        cleanup_elems(&video.elem, Some(&ae));
                        anyhow::bail!("audio tee pad");
                    }
                };
                if let Err(e) = apad.link(&ae.static_pad("sink").unwrap()) {
                    atee.release_request_pad(&apad);
                    if let Some(peer_pad) = video.tee_pad.peer() {
                        let _ = video.tee_pad.unlink(&peer_pad);
                    }
                    video_tee.release_request_pad(&video.tee_pad);
                    cleanup_elems(&video.elem, Some(&ae));
                    return Err(e.into());
                }
                Some(Branch { tee_pad: apad, elem: ae })
            }
            _ => None,
        };
        Ok((video, audio))
    })();
    let (video, audio) = match setup {
        Ok(pair) => pair,
        Err(e) => {
            let _ = webrtc.set_state(gst::State::Null);
            let _ = inner.pipeline.remove(&webrtc);
            return Err(e);
        }
    };

    let now = Instant::now();
    inner.peers.lock().unwrap().insert(
        id.to_owned(),
        PeerConn {
            webrtc,
            video,
            audio,
            tier: target_tier,
            preferred_tier: target_tier,
            codec,
            relayed: None,
            last_bytes: 0,
            last_stats_at: now,
            send_kbps: 0,
            bad_streak: 0,
            good_streak: 0,
            rtt_baseline_ms: None,
            connected_at: now,
            last_tier_change: None,
            wait_keyframe,
            wait_kf_since,
            overruns,
            total_overruns: 0,
            current_encoder,
        },
    );
    encoder::request_keyframe(&tier_enc);
    log::info!(
        "viewer {id} connecting ({codec:?}, {} total)",
        inner.peers.lock().unwrap().len()
    );
    Ok(())
}

fn remove_peer(inner: &Arc<Inner>, id: &str) {
    let peer = {
        let mut peers = inner.peers.lock().unwrap();
        let Some(peer) = peers.remove(id) else { return };
        peer
    };
    log::info!("viewer {id} left");
    let had_compat = peer.tier == Tier::CompatH264;
    let had_low = peer.tier.is_low();
    let branches: Vec<Branch> = std::iter::once(peer.video).chain(peer.audio).collect();

    // Unlink each branch from its tee while the tee pad is idle, so we never
    // cut a buffer in half mid-push.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let mut probe_ids = Vec::with_capacity(branches.len());
    for b in &branches {
        let tx = tx.clone();
        let pid = b.tee_pad.add_probe(gst::PadProbeType::IDLE, move |pad, _| {
            if let Some(peer_pad) = pad.peer() {
                let _ = pad.unlink(&peer_pad);
            }
            let _ = tx.send(());
            gst::PadProbeReturn::Remove
        });
        probe_ids.push(pid);
    }
    drop(tx);

    let inner_c = inner.clone();
    let webrtc = peer.webrtc;
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        for _ in 0..branches.len() {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            if rx.recv_timeout(rem).is_err() {
                break;
            }
        }
        for (b, pid) in branches.iter().zip(probe_ids) {
            if let Some(id) = pid {
                b.tee_pad.remove_probe(id);
            }
            if let Some(peer_pad) = b.tee_pad.peer() {
                let _ = b.tee_pad.unlink(&peer_pad);
            }
            if let Some(tee) = b.tee_pad.parent_element() {
                tee.release_request_pad(&b.tee_pad);
            }
            let _ = b.elem.set_state(gst::State::Null);
            let _ = inner_c.pipeline.remove(&b.elem);
        }
        let _ = webrtc.set_state(gst::State::Null);
        let _ = inner_c.pipeline.remove(&webrtc);
        if had_compat || had_low {
            cleanup_idle_tiers(&inner_c, had_compat);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtp_fragments_parse() {
        gst::init().unwrap();
        gst::parse::launch(PARSE_H264).unwrap();
        gst::parse::bin_from_description(PEER_VIDEO_H264, true).unwrap();
        gst::parse::launch(PARSE_AV1).unwrap();
        gst::parse::bin_from_description(PEER_VIDEO_AV1, true).unwrap();
        gst::parse::bin_from_description(&format!("opusenc ! {AUDIO_RTP}"), true).unwrap();
        gst::parse::launch(PEER_QUEUE).unwrap();
    }

    #[test]
    fn audio_hot_swap_works() {
        gst::init().unwrap();
        let sig = SignalingHandle::dummy();
        let cfg = StreamConfig {
            video: VideoSource::Test,
            audio: AudioSource::Test,
            format: VideoFormat { width: 320, height: 240, fps: 30 },
            bitrate_kbps: 1500,
            auto_bitrate: true,
            codec: Codec::H264,
            encoder: None,
            relay_saver: false,
            per_viewer_compensation: true,
        };
        let s = Streamer::new(&cfg, sig, Vec::new()).unwrap();
        s.start().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150));
        s.set_audio_source(AudioSource::Test).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(150));
        s.stop();
    }

    #[test]
    fn dual_codec_compat_tier_works() {
        gst::init().unwrap();
        if encoder::pick_for_codec(None, Codec::Av1).is_err() {
            return;
        }
        let sig = SignalingHandle::dummy();
        let cfg = StreamConfig {
            video: VideoSource::Test,
            audio: AudioSource::Test,
            format: VideoFormat { width: 640, height: 360, fps: 30 },
            bitrate_kbps: 3000,
            auto_bitrate: true,
            codec: Codec::Av1,
            encoder: None,
            relay_saver: false,
            per_viewer_compensation: true,
        };
        let s = Streamer::new(&cfg, sig, Vec::new()).unwrap();
        s.start().unwrap();
        s.handle(ServerMsg::Signal {
            from: "v_av1".into(),
            payload: Payload::Watch { codecs: vec!["av1".into(), "h264".into()] },
        });
        s.handle(ServerMsg::Signal {
            from: "v_h264".into(),
            payload: Payload::Watch { codecs: vec!["h264".into()] },
        });
        let info = s.tick();
        assert_eq!(info.len(), 2);
        assert!(info.iter().any(|v| v.id == "v_av1" && v.codec == VideoCodec::Av1));
        assert!(info.iter().any(|v| v.id == "v_h264" && v.codec == VideoCodec::H264));
        assert!(s.inner.compat_h264.lock().unwrap().is_some());
        s.stop();
    }

    #[test]
    fn global_upload_guard_ignores_single_outlier() {
        assert_eq!(global_upload_decision(0, 0, &[], 0), (false, false, 0.0));
        // 1 viewer: single degraded viewer triggers widespread drop.
        assert_eq!(global_upload_decision(1, 0, &[8.0], 1), (true, false, 8.0));
        assert_eq!(global_upload_decision(0, 0, &[0.2], 1), (false, true, 0.2));

        // 1 outlier out of 6 viewers must NOT trigger global bitrate drop and allows recovery.
        let (widespread, healthy, _) =
            global_upload_decision(1, 0, &[0.0, 0.1, 0.2, 0.0, 0.3, 18.0], 6);
        assert!(!widespread);
        assert!(healthy);

        // 2 viewers: 1 bad isn't widespread.
        let (w2, h2, _) = global_upload_decision(1, 0, &[0.0, 12.0], 2);
        assert!(!w2);
        assert!(!h2);

        // Majority (>= 3 of 5) triggers widespread drop.
        let (w3, h3, med) = global_upload_decision(3, 0, &[0.1, 0.2, 7.0, 9.0, 12.0], 5);
        assert!(w3);
        assert!(!h3);
        assert_eq!(med, 7.0);
    }

    #[test]
    fn drop_until_keyframe_filters_delta_until_idr_or_failsafe() {
        let wait_kf = AtomicBool::new(true);
        let t0 = Instant::now();
        let wait_since = Mutex::new(Some(t0));

        // Delta frames are dropped while waiting.
        assert!(should_drop_until_keyframe(&wait_kf, &wait_since, true, t0 + Duration::from_millis(200)));
        assert!(wait_kf.load(Ordering::Acquire));

        // Keyframe (not DELTA_UNIT) passes and clears the gate.
        assert!(!should_drop_until_keyframe(&wait_kf, &wait_since, false, t0 + Duration::from_millis(400)));
        assert!(!wait_kf.load(Ordering::Acquire));
        assert!(!should_drop_until_keyframe(&wait_kf, &wait_since, true, t0 + Duration::from_millis(500)));

        // Failsafe opens after 3s even if only delta frames arrived.
        *wait_since.lock().unwrap() = Some(t0);
        wait_kf.store(true, Ordering::Release);
        assert!(should_drop_until_keyframe(&wait_kf, &wait_since, true, t0 + Duration::from_millis(2900)));
        assert!(wait_kf.load(Ordering::Acquire));
        assert!(!should_drop_until_keyframe(&wait_kf, &wait_since, true, t0 + Duration::from_secs(3)));
        assert!(!wait_kf.load(Ordering::Acquire));
    }

    #[test]
    fn per_viewer_compensation_state_machine() {
        let mut outlier = PeerCompState::default();
        let mut healthy_peer = PeerCompState::default();
        let t0 = Instant::now();

        // 3 bad ticks: not downgraded yet; healthy peer stays healthy.
        for s in 1..=3 {
            let (deg, _) = update_peer_health(&mut outlier, PeerEvalInput { loss_pct: Some(6.0), rtt_ms: Some(40.0), overruns: 0 });
            assert!(deg);
            assert_eq!(decide_peer_tier_action(&mut outlier, false, false, true, t0 + Duration::from_secs(s)), CompAction::None);

            let (deg_h, ok_h) = update_peer_health(&mut healthy_peer, PeerEvalInput { loss_pct: Some(0.0), rtt_ms: Some(25.0), overruns: 0 });
            assert!(!deg_h && ok_h);
            assert_eq!(decide_peer_tier_action(&mut healthy_peer, false, false, true, t0 + Duration::from_secs(s)), CompAction::None);
        }

        // 4th bad tick: outlier downgrades to Low*, healthy stays High.
        update_peer_health(&mut outlier, PeerEvalInput { loss_pct: Some(6.0), rtt_ms: Some(40.0), overruns: 0 });
        assert_eq!(decide_peer_tier_action(&mut outlier, false, false, true, t0 + Duration::from_secs(4)), CompAction::Downgrade);
        assert_eq!(decide_peer_tier_action(&mut healthy_peer, false, false, true, t0 + Duration::from_secs(4)), CompAction::None);

        // Recovering: 15 good ticks promote back ONLY once 20s cooldown from t0+4s has passed.
        for s in 5..=19 {
            update_peer_health(&mut outlier, PeerEvalInput { loss_pct: Some(0.0), rtt_ms: Some(25.0), overruns: 0 });
            // At s=19 (15s since downgrade at t0+4s), 20s cooldown hasn't elapsed yet.
            assert_eq!(decide_peer_tier_action(&mut outlier, true, false, true, t0 + Duration::from_secs(s)), CompAction::None);
        }
        // At t0+24s (20s cooldown elapsed), promotes back to preferred_tier.
        update_peer_health(&mut outlier, PeerEvalInput { loss_pct: Some(0.0), rtt_ms: Some(25.0), overruns: 0 });
        assert_eq!(decide_peer_tier_action(&mut outlier, true, false, true, t0 + Duration::from_secs(24)), CompAction::Promote);

        // Overrun hysteresis: 2 isolated overruns do NOT degrade; 3+ do.
        let mut ov_peer = PeerCompState::default();
        let (deg2, _) = update_peer_health(&mut ov_peer, PeerEvalInput { loss_pct: Some(0.0), rtt_ms: Some(20.0), overruns: 2 });
        assert!(!deg2);
        let (deg3, _) = update_peer_health(&mut ov_peer, PeerEvalInput { loss_pct: Some(0.0), rtt_ms: Some(20.0), overruns: 3 });
        assert!(deg3);
    }

    #[test]
    fn av1parse_keyframe_lacks_delta_unit_flag() {
        gst::init().unwrap();
        let Ok(spec) = encoder::pick_for_codec(None, Codec::Av1) else {
            return;
        };
        let pipe = gst::Pipeline::new();
        let src = gst::parse::bin_from_description(
            "videotestsrc is-live=true num-buffers=15 ! capsfilter caps=\"video/x-raw,format=NV12,width=320,height=240,framerate=30/1\"",
            true,
        )
        .unwrap();
        let enc = encoder::build(&spec, &EncoderSettings { bitrate_kbps: 1500, fps: 30, keyframe_secs: 3 }).unwrap();
        let parse = gst::parse::launch(PARSE_AV1).unwrap();
        let sink = gst::ElementFactory::make("fakesink").property("sync", false).build().unwrap();
        pipe.add_many([src.upcast_ref(), &enc, &parse, &sink]).unwrap();
        gst::Element::link_many([src.upcast_ref(), &enc, &parse, &sink]).unwrap();

        let total = Arc::new(AtomicU32::new(0));
        let keyframes = Arc::new(AtomicU32::new(0));
        let first_is_delta = Arc::new(AtomicBool::new(true));
        let (t_c, k_c, f_c) = (total.clone(), keyframes.clone(), first_is_delta.clone());
        parse.static_pad("src").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(gst::PadProbeData::Buffer(buf)) = &info.data {
                let n = t_c.fetch_add(1, Ordering::Relaxed);
                let delta = buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                if n == 0 {
                    f_c.store(delta, Ordering::Release);
                }
                if !delta {
                    k_c.fetch_add(1, Ordering::Relaxed);
                }
            }
            gst::PadProbeReturn::Ok
        });

        pipe.set_state(gst::State::Playing).unwrap();
        let bus = pipe.bus().unwrap();
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(5)) {
            match msg.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(e) => panic!("av1parse test error: {} ({:?})", e.error(), e.debug()),
                _ => {}
            }
        }
        pipe.set_state(gst::State::Null).unwrap();
        assert!(total.load(Ordering::Relaxed) > 0, "expected buffers from av1parse");
        assert!(!first_is_delta.load(Ordering::Acquire), "first av1parse frame must not have DELTA_UNIT");
        assert!(keyframes.load(Ordering::Relaxed) >= 1, "expected at least 1 keyframe without DELTA_UNIT");
    }

    #[test]
    fn real_pipeline_switch_tier_high_low_high() {
        gst::init().unwrap();
        let sig = SignalingHandle::dummy();
        let cfg = StreamConfig {
            video: VideoSource::Test,
            audio: AudioSource::Test,
            format: VideoFormat { width: 1280, height: 720, fps: 30 },
            bitrate_kbps: 5000,
            auto_bitrate: true,
            codec: Codec::H264,
            encoder: None,
            relay_saver: false,
            per_viewer_compensation: true,
        };
        let s = Streamer::new(&cfg, sig, Vec::new()).unwrap();
        s.start().unwrap();
        s.handle(ServerMsg::Signal {
            from: "v1".into(),
            payload: Payload::Watch { codecs: vec!["h264".into()] },
        });
        std::thread::sleep(Duration::from_millis(120));
        switch_tier(&s.inner, "v1", Tier::LowH264).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        let info = s.tick();
        assert_eq!(info.len(), 1);
        assert!(info[0].reduced_quality);
        switch_tier(&s.inner, "v1", Tier::High).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        cleanup_idle_tiers(&s.inner, false);
        assert!(s.inner.low_h264.lock().unwrap().is_none());
        let info2 = s.tick();
        assert!(!info2[0].reduced_quality);
        s.stop();
    }

    #[test]
    fn accepts_six_mixed_viewers() {
        gst::init().unwrap();
        let sig = SignalingHandle::dummy();
        let cfg = StreamConfig {
            video: VideoSource::Test,
            audio: AudioSource::Test,
            format: VideoFormat { width: 640, height: 360, fps: 30 },
            bitrate_kbps: 3000,
            auto_bitrate: true,
            codec: Codec::Auto,
            encoder: None,
            relay_saver: false,
            per_viewer_compensation: true,
        };
        let s = Streamer::new(&cfg, sig, Vec::new()).unwrap();
        s.start().unwrap();
        for i in 1..=4 {
            s.handle(ServerMsg::Signal {
                from: format!("av1-{i}"),
                payload: Payload::Watch { codecs: vec!["av1".into(), "h264".into()] },
            });
        }
        for i in 1..=2 {
            s.handle(ServerMsg::Signal {
                from: format!("h264-{i}"),
                payload: Payload::Watch { codecs: vec!["h264".into()] },
            });
        }
        let info = s.tick();
        assert_eq!(info.len(), 6);
        let tel = s.telemetry();
        assert_eq!((tel.width, tel.height, tel.target_fps), (640, 360, 30));
        assert!(!tel.active_tiers.is_empty());
        assert!(tel.auto_compensate);
        s.stop();
    }
}
