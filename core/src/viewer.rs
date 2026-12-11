//! Viewer: webrtcbin -> decodebin (hardware decode when available) -> native video window.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use gst::prelude::*;
use gst_video::prelude::VideoOverlayExtManual;
use tokio::sync::mpsc;

use crate::encoder;
use crate::ice::IceServer;
use crate::protocol::{Payload, Peer, ServerMsg};
use crate::signaling::SignalingHandle;
use crate::webrtc;

#[derive(Default, Clone)]
pub struct ViewConfig {
    /// Watch the streamer with this nickname; otherwise the first one streaming.
    pub target: Option<String>,
    /// Decode into fakesinks instead of opening a window (tests/CI).
    pub headless: bool,
    /// Stop after this long.
    pub duration: Option<Duration>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ViewStats {
    pub video_frames: u64,
    pub audio_buffers: u64,
    pub width: u32,
    pub height: u32,
    pub codec: Option<String>,
    pub pli_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewEnd {
    /// The streamer stopped or left.
    StreamEnded,
    /// We stopped (Ctrl-C, timeout, or the video window was closed).
    UserStopped,
}

/// Codecs this viewer can decode, ordered by preference.
/// Only advertises AV1 when a hardware AV1 decoder is usable (unless
/// `SCREENLIVE_ALLOW_SW_AV1=1` is set for tests) to avoid software-decode stalls.
pub fn supported_codecs() -> Vec<String> {
    const HW_AV1_DECODERS: &[&str] =
        &["d3d12av1dec", "d3d11av1dec", "nvav1dec", "qsvav1dec", "vaav1dec"];
    let usable = |f: &str| {
        gst::ElementFactory::find(f).is_some() && gst::ElementFactory::make(f).build().is_ok()
    };
    let has_hw_av1 = HW_AV1_DECODERS.iter().any(|f| usable(f));
    let allow_sw = std::env::var("SCREENLIVE_ALLOW_SW_AV1").is_ok_and(|v| v == "1") && usable("dav1ddec");
    let can_av1 = gst::ElementFactory::find("rtpav1depay").is_some()
        && gst::ElementFactory::find("av1parse").is_some()
        && (has_hw_av1 || allow_sw);
    if can_av1 {
        vec!["av1".into(), "h264".into()]
    } else {
        vec!["h264".into()]
    }
}

fn is_target(p: &Peer, cfg: &ViewConfig) -> bool {
    p.streaming && cfg.target.as_ref().is_none_or(|t| t.eq_ignore_ascii_case(&p.name))
}

/// Waits until a matching streamer is in the room and returns it.
pub async fn find_streamer(
    peers: &[Peer],
    events: &mut mpsc::UnboundedReceiver<ServerMsg>,
    cfg: &ViewConfig,
) -> Result<Peer> {
    if let Some(p) = peers.iter().find(|p| is_target(p, cfg)) {
        return Ok(p.clone());
    }
    log::info!("waiting for someone to start streaming...");
    loop {
        match events.recv().await {
            Some(ServerMsg::PeerUpdated { peer } | ServerMsg::PeerJoined { peer }) if is_target(&peer, cfg) => {
                return Ok(peer)
            }
            Some(_) => {}
            None => bail!("lost connection to signaling server"),
        }
    }
}

struct StallTracker {
    last_frames: u64,
    last_progress: Instant,
    last_pli: Option<Instant>,
}

impl StallTracker {
    fn new(now: Instant) -> Self {
        Self { last_frames: 0, last_progress: now, last_pli: None }
    }

    /// Returns true if a stall >= 2s was detected and the 3s PLI cooldown elapsed.
    fn check(&mut self, frames: u64, now: Instant) -> bool {
        if frames == 0 {
            self.last_progress = now;
            return false;
        }
        if frames > self.last_frames {
            self.last_frames = frames;
            self.last_progress = now;
            return false;
        }
        let stalled = now.saturating_duration_since(self.last_progress) >= Duration::from_secs(2);
        let cooled = self
            .last_pli
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(3));
        if stalled && cooled {
            self.last_pli = Some(now);
            true
        } else {
            false
        }
    }
}

pub struct Viewer {
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    streamer: Peer,
    sig: SignalingHandle,
    headless: bool,
    window_handle: Option<usize>,
    video_frames: Arc<AtomicU64>,
    audio_buffers: Arc<AtomicU64>,
    video_width: Arc<AtomicU32>,
    video_height: Arc<AtomicU32>,
    video_codec: Arc<Mutex<Option<String>>>,
    video_pad: Arc<Mutex<Option<gst::Pad>>>,
    pli_count: Arc<AtomicU64>,
    stall_tracker: Mutex<StallTracker>,
    volume: Arc<Mutex<f64>>,
    muted: Arc<AtomicBool>,
    volume_elem: Arc<Mutex<Option<gst::Element>>>,
    stopped: AtomicBool,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Viewer {
    pub fn new(streamer: Peer, sig: SignalingHandle, ice: &[IceServer], headless: bool) -> Result<Self> {
        Self::new_with_window(streamer, sig, ice, headless, None)
    }

    pub fn new_with_window(
        streamer: Peer,
        sig: SignalingHandle,
        ice: &[IceServer],
        headless: bool,
        window_handle: Option<usize>,
    ) -> Result<Self> {
        let pipeline = gst::Pipeline::with_name("viewer");
        let webrtc = webrtc::new_webrtcbin("recv", ice, &sig, &streamer.id)?;
        // Jitter buffer: 180ms gives NACK/RTX enough headroom to recover lost packets cleanly.
        webrtc.set_property("latency", 180u32);
        webrtc.connect("on-new-transceiver", false, |values| {
            if let Ok(t) = values[1].get::<gst_webrtc::WebRTCRTPTransceiver>() {
                webrtc::enable_nack(&t);
            }
            None
        });
        pipeline.add(&webrtc)?;

        let effective_hwnd = if headless { None } else { window_handle };
        if effective_hwnd.is_some() {
            install_sync_handler(&pipeline, effective_hwnd, None);
        }

        {
            let pipe_weak = pipeline.downgrade();
            webrtc.connect_notify(Some("connection-state"), move |w, _| {
                use gst_webrtc::WebRTCPeerConnectionState as S;
                if matches!(w.property::<S>("connection-state"), S::Failed) {
                    if let Some(pipeline) = pipe_weak.upgrade() {
                        let _ = pipeline.post_message(gst::message::Application::new(
                            gst::Structure::new_empty("connection-failed"),
                        ));
                    }
                }
            });
            let pipe_weak = pipeline.downgrade();
            webrtc.connect_notify(Some("ice-connection-state"), move |w, _| {
                use gst_webrtc::WebRTCICEConnectionState as S;
                if matches!(w.property::<S>("ice-connection-state"), S::Failed) {
                    if let Some(pipeline) = pipe_weak.upgrade() {
                        let _ = pipeline.post_message(gst::message::Application::new(
                            gst::Structure::new_empty("connection-failed"),
                        ));
                    }
                }
            });
        }

        let video_frames = Arc::new(AtomicU64::new(0));
        let audio_buffers = Arc::new(AtomicU64::new(0));
        let video_width = Arc::new(AtomicU32::new(0));
        let video_height = Arc::new(AtomicU32::new(0));
        let video_codec: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let video_pad: Arc<Mutex<Option<gst::Pad>>> = Arc::new(Mutex::new(None));
        let pli_count = Arc::new(AtomicU64::new(0));
        let volume = Arc::new(Mutex::new(1.0f64));
        let muted = Arc::new(AtomicBool::new(false));
        let volume_elem: Arc<Mutex<Option<gst::Element>>> = Arc::new(Mutex::new(None));
        let (vf, ab, vw, vh, vc, vp, vol_val, mute_val, vol_el) = (
            video_frames.clone(),
            audio_buffers.clone(),
            video_width.clone(),
            video_height.clone(),
            video_codec.clone(),
            video_pad.clone(),
            volume.clone(),
            muted.clone(),
            volume_elem.clone(),
        );
        let pipe_weak = pipeline.downgrade();
        webrtc.connect_pad_added(move |_, pad| {
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            let Some(pipeline) = pipe_weak.upgrade() else { return };
            if let Err(e) = on_incoming_stream(
                &pipeline,
                pad,
                headless,
                effective_hwnd,
                vf.clone(),
                ab.clone(),
                vw.clone(),
                vh.clone(),
                vc.clone(),
                vp.clone(),
                vol_val.clone(),
                mute_val.clone(),
                vol_el.clone(),
            ) {
                log::error!("could not play incoming stream: {e:#}");
            }
        });

        Ok(Self {
            pipeline,
            webrtc,
            streamer,
            sig,
            headless,
            window_handle: effective_hwnd,
            video_frames,
            audio_buffers,
            video_width,
            video_height,
            video_codec,
            video_pad,
            pli_count,
            stall_tracker: Mutex::new(StallTracker::new(Instant::now())),
            volume,
            muted,
            volume_elem,
            stopped: AtomicBool::new(false),
        })
    }

    pub fn set_volume(&self, volume: f64, muted: bool) {
        let clamped = volume.clamp(0.0, 2.0);
        *self.volume.lock().unwrap() = clamped;
        self.muted.store(muted, Ordering::Relaxed);
        if let Some(el) = self.volume_elem.lock().unwrap().as_ref() {
            el.set_property("volume", clamped);
            el.set_property("mute", muted);
        }
    }

    pub fn link_stats(&self) -> webrtc::LinkStats {
        webrtc::stats(&self.webrtc).map(|s| webrtc::link_stats(&s)).unwrap_or_default()
    }

    pub fn stats(&self) -> ViewStats {
        ViewStats {
            video_frames: self.video_frames.load(Ordering::Relaxed),
            audio_buffers: self.audio_buffers.load(Ordering::Relaxed),
            width: self.video_width.load(Ordering::Relaxed),
            height: self.video_height.load(Ordering::Relaxed),
            codec: self.video_codec.lock().unwrap().clone(),
            pli_count: self.pli_count.load(Ordering::Relaxed),
        }
    }

    /// Total RTP bytes received across all incoming streams.
    pub fn bytes_received(&self) -> u64 {
        webrtc::stats(&self.webrtc).map(|s| webrtc::bytes_received(&s)).unwrap_or(0)
    }

    /// Sends an upstream force-keyunit event on the incoming webrtcbin video pad,
    /// triggering an RTCP PLI to the streamer.
    pub fn request_keyframe(&self) -> bool {
        let Some(pad) = self.video_pad.lock().unwrap().clone() else {
            return false;
        };
        let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
        pad.send_event(event)
    }

    /// Checks whether video frame delivery has stalled for >= 2s and sends a
    /// throttled PLI request (3s cooldown) to recover cleanly.
    pub fn check_stall_and_recover(&self) -> bool {
        let frames = self.video_frames.load(Ordering::Relaxed);
        let should_pli = self.stall_tracker.lock().unwrap().check(frames, Instant::now());
        if should_pli {
            log::warn!("viewer stall detected, requesting keyframe (PLI)");
            if self.request_keyframe() {
                self.pli_count.fetch_add(1, Ordering::Relaxed);
                return true;
            }
        }
        false
    }

    /// Returns an async stream of pipeline bus messages while preserving any
    /// `VideoOverlay` window-handle binding (unlike `gst::Bus::stream()`, which
    /// overwrites the bus sync handler).
    pub fn bus_messages(&self) -> mpsc::UnboundedReceiver<gst::Message> {
        let (tx, rx) = mpsc::unbounded_channel();
        let hwnd = if self.headless { None } else { self.window_handle };
        install_sync_handler(&self.pipeline, hwnd, Some(tx));
        rx
    }

    /// Whether this connection goes through a TURN relay (None while connecting).
    pub fn is_relayed(&self) -> Option<bool> {
        webrtc::is_relayed(&webrtc::stats(&self.webrtc)?)
    }

    pub fn streamer(&self) -> &Peer {
        &self.streamer
    }

    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }

    /// Starts the pipeline and asks the streamer for its stream.
    pub fn start(&self) -> Result<()> {
        self.pipeline.set_state(gst::State::Playing).context("could not start viewer pipeline")?;
        self.sig.signal(&self.streamer.id, Payload::Watch { codecs: supported_codecs() });
        log::info!("watching {}", self.streamer.name);
        Ok(())
    }

    /// Feeds a room message to the viewer. Returns `Some` when watching should end.
    pub fn handle(&self, msg: &ServerMsg) -> Result<Option<ViewEnd>> {
        let sid = &self.streamer.id;
        match msg {
            ServerMsg::Signal { from, payload } if from == sid => match payload {
                Payload::Offer { sdp } => {
                    let (sig, to) = (self.sig.clone(), sid.clone());
                    webrtc::accept_offer(&self.webrtc, sdp, move |sdp| sig.signal(&to, Payload::Answer { sdp }))?;
                }
                Payload::Ice { candidate, mline } => webrtc::add_ice(&self.webrtc, *mline, candidate),
                Payload::Bye => return Ok(Some(ViewEnd::StreamEnded)),
                _ => {}
            },
            ServerMsg::PeerLeft { id } if id == sid => return Ok(Some(ViewEnd::StreamEnded)),
            ServerMsg::PeerUpdated { peer } if &peer.id == sid && !peer.streaming => {
                return Ok(Some(ViewEnd::StreamEnded))
            }
            _ => {}
        }
        Ok(None)
    }

    /// Interprets a pipeline bus message. Returns `Some` when watching should end.
    pub fn handle_bus(&self, msg: &gst::Message) -> Result<Option<ViewEnd>> {
        match msg.view() {
            gst::MessageView::Error(e) => {
                // The native video window was closed by the user.
                let err = e.error();
                let text = err.message();
                let from_videosink = e
                    .src()
                    .is_some_and(|s| s.type_().name().to_ascii_lowercase().contains("videosink"));
                if text.contains("Output window was closed")
                    || text.contains("Window was closed")
                    || (from_videosink && text.contains("closed"))
                {
                    return Ok(Some(ViewEnd::UserStopped));
                }
            }
            gst::MessageView::Application(app)
                if app.structure().is_some_and(|s| s.name() == "connection-failed") =>
            {
                return Err(anyhow!("P2P connection failed (network/NAT blocked the connection)"));
            }
            gst::MessageView::Application(app)
                if app.structure().is_some_and(|s| s.name() == "stream-error") =>
            {
                let msg = app
                    .structure()
                    .and_then(|s| s.get::<String>("message").ok())
                    .unwrap_or_else(|| "could not play incoming stream".into());
                return Err(anyhow!("{msg}"));
            }
            _ => {}
        }
        match webrtc::check_bus_message(msg)? {
            true => Ok(None),
            false => Ok(Some(ViewEnd::StreamEnded)),
        }
    }

    /// Toggles fullscreen on the native video window. Returns the new state,
    /// or None if no video sink with fullscreen support exists yet.
    pub fn toggle_fullscreen(&self) -> Option<bool> {
        let sink = self
            .pipeline
            .iterate_recurse()
            .into_iter()
            .flatten()
            .find(|e| e.find_property("fullscreen").is_some())?;
        configure_video_sink(&sink, None);
        let on = !sink.property::<bool>("fullscreen");
        sink.set_property("fullscreen", on);
        Some(on)
    }

    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.sig.signal(&self.streamer.id, Payload::Bye);
        }
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// Standalone loop (CLI): runs until the stream ends, Ctrl-C, or `duration`.
    pub async fn run(
        &self,
        mut events: mpsc::UnboundedReceiver<ServerMsg>,
        duration: Option<Duration>,
    ) -> Result<ViewEnd> {
        self.start()?;
        let mut bus_rx = self.bus_messages();
        let deadline = duration.map(|d| Instant::now() + d);
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let (mut last_frames, mut last_at) = (0u64, Instant::now());

        let result = loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Some(ServerMsg::Error { message }) => log::warn!("server: {message}"),
                    Some(msg) => match self.handle(&msg) {
                        Ok(Some(end)) => break Ok(end),
                        Ok(None) => {}
                        Err(e) => break Err(e),
                    },
                    None => break Err(anyhow::anyhow!("lost connection to signaling server")),
                },
                Some(msg) = bus_rx.recv() => match self.handle_bus(&msg) {
                    Ok(Some(end)) => break Ok(end),
                    Ok(None) => {}
                    Err(e) => break Err(e),
                },
                _ = tick.tick() => {
                    let frames = self.video_frames.load(Ordering::Relaxed);
                    let secs = last_at.elapsed().as_secs_f64();
                    if frames > 0 {
                        log::info!("receiving {:.0} fps", (frames - last_frames) as f64 / secs);
                    }
                    (last_frames, last_at) = (frames, Instant::now());
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        break Ok(ViewEnd::UserStopped);
                    }
                }
                _ = tokio::signal::ctrl_c() => break Ok(ViewEnd::UserStopped),
            }
        };

        self.stop();
        result
    }
}

fn install_sync_handler(
    pipeline: &gst::Pipeline,
    window_handle: Option<usize>,
    tx: Option<mpsc::UnboundedSender<gst::Message>>,
) {
    let Some(bus) = pipeline.bus() else { return };
    bus.unset_sync_handler();
    bus.set_sync_handler(move |_, msg| {
        if let Some(hwnd) = window_handle {
            if gst_video::is_video_overlay_prepare_window_handle_message(msg) {
                if let Some(src) = msg.src() {
                    if let Some(overlay) = src.dynamic_cast_ref::<gst_video::VideoOverlay>() {
                        unsafe {
                            overlay.set_window_handle(hwnd);
                        }
                    }
                }
                if tx.is_some() {
                    return gst::BusSyncReply::Drop;
                }
            }
        }
        if let Some(tx) = &tx {
            let _ = tx.send(msg.clone());
            gst::BusSyncReply::Drop
        } else {
            gst::BusSyncReply::Pass
        }
    });
}

fn update_resolution(caps: &gst::CapsRef, w: &AtomicU32, h: &AtomicU32) {
    if let Some(s) = caps.structure(0) {
        if let (Ok(width), Ok(height)) = (s.get::<i32>("width"), s.get::<i32>("height")) {
            if width > 0 && height > 0 {
                w.store(width as u32, Ordering::Relaxed);
                h.store(height as u32, Ordering::Relaxed);
            }
        }
    }
}

fn configure_video_sink(elem: &gst::Element, window_handle: Option<usize>) {
    encoder::set_if(elem, "max-lateness", "50000000");
    if let Some(hwnd) = window_handle {
        encoder::set_if(elem, "error-on-closed", "false");
        encoder::set_if(elem, "fullscreen-on-alt-enter", "false");
        if let Some(overlay) = elem.dynamic_cast_ref::<gst_video::VideoOverlay>() {
            unsafe {
                overlay.set_window_handle(hwnd);
            }
        }
    } else {
        // d3d11videosink ignores `fullscreen` unless `fullscreen-toggle-mode`
        // includes `property`; enable Alt+Enter on d3d11/d3d12 as well.
        encoder::set_if(elem, "fullscreen-toggle-mode", "property+alt-enter");
        encoder::set_if(elem, "fullscreen-on-alt-enter", "true");
    }
}

#[allow(clippy::too_many_arguments)]
fn on_incoming_stream(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    headless: bool,
    window_handle: Option<usize>,
    video_frames: Arc<AtomicU64>,
    audio_buffers: Arc<AtomicU64>,
    video_width: Arc<AtomicU32>,
    video_height: Arc<AtomicU32>,
    video_codec: Arc<Mutex<Option<String>>>,
    video_pad: Arc<Mutex<Option<gst::Pad>>>,
    volume: Arc<Mutex<f64>>,
    muted: Arc<AtomicBool>,
    volume_elem: Arc<Mutex<Option<gst::Element>>>,
) -> Result<()> {
    let caps_struct = pad.current_caps().and_then(|c| c.structure(0).map(|s| s.to_owned()));
    let is_video_rtp = caps_struct
        .as_ref()
        .and_then(|s| s.get::<String>("media").ok())
        .is_some_and(|m| m.eq_ignore_ascii_case("video"));
    if is_video_rtp {
        *video_pad.lock().unwrap() = Some(pad.clone());
    }
    let incoming_codec = caps_struct
        .as_ref()
        .and_then(|s| s.get::<String>("encoding-name").ok())
        .map(|s| match s.to_ascii_uppercase().as_str() {
            "H264" => "H.264".to_string(),
            other => other.to_string(),
        });
    let decodebin = gst::ElementFactory::make("decodebin").build()?;
    if let Ok(dbin) = decodebin.clone().downcast::<gst::Bin>() {
        dbin.connect_deep_element_added(|_, _, elem| {
            if elem.factory().is_some_and(|f| f.name() == "opusdec") {
                encoder::set_if(elem, "plc", "true");
                encoder::set_if(elem, "use-inband-fec", "true");
            }
        });
    }
    let pipe_weak = pipeline.downgrade();
    let webrtc_pad = pad.clone();
    let video_pad_c = video_pad.clone();
    decodebin.connect_pad_added(move |_, dpad| {
        let Some(pipeline) = pipe_weak.upgrade() else { return };
        let caps = dpad.current_caps().or_else(|| Some(dpad.query_caps(None)));
        let media = caps
            .as_ref()
            .and_then(|c| c.structure(0))
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let (desc, counter, is_video) = if media.starts_with("video/") {
            *video_pad_c.lock().unwrap() = Some(webrtc_pad.clone());
            if let Some(ref c) = incoming_codec {
                *video_codec.lock().unwrap() = Some(c.clone());
            }
            let sink = if headless { "fakesink sync=false" } else { "autovideosink" };
            (
                format!("queue max-size-buffers=4 max-size-bytes=0 max-size-time=0 leaky=downstream ! {sink}"),
                video_frames.clone(),
                true,
            )
        } else if media.starts_with("audio/") {
            let d = if headless {
                "queue ! audioconvert ! audioresample ! fakesink sync=false".to_owned()
            } else {
                "queue ! volume name=watch-vol ! audioconvert ! audioresample ! autoaudiosink".to_owned()
            };
            (d, audio_buffers.clone(), false)
        } else {
            log::warn!("ignoring unknown stream {media}");
            return;
        };
        let res: Result<()> = (|| {
            let bin = gst::parse::bin_from_description(&desc, true)?;
            if is_video && !headless {
                bin.connect_deep_element_added(move |_, _, elem| configure_video_sink(elem, window_handle));
            }
            if !is_video && !headless {
                if let Some(vol) = bin.by_name("watch-vol") {
                    vol.set_property("volume", *volume.lock().unwrap());
                    vol.set_property("mute", muted.load(Ordering::Relaxed));
                    *volume_elem.lock().unwrap() = Some(vol);
                }
            }
            pipeline.add(&bin)?;
            bin.sync_state_with_parent()?;
            let sink = bin.static_pad("sink").unwrap();
            sink.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
            if is_video {
                if let Some(c) = dpad.current_caps() {
                    update_resolution(&c, &video_width, &video_height);
                }
                let (vw, vh) = (video_width.clone(), video_height.clone());
                sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                    if let Some(gst::PadProbeData::Event(ev)) = &info.data {
                        if let gst::EventView::Caps(c) = ev.view() {
                            update_resolution(c.caps(), &vw, &vh);
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
            dpad.link(&sink)?;
            Ok(())
        })();
        match res {
            Ok(()) => log::info!("playing {media}"),
            Err(e) => {
                log::error!("could not link {media}: {e:#}");
                let _ = pipeline.post_message(gst::message::Application::new(
                    gst::Structure::builder("stream-error")
                        .field("message", format!("could not play {media}: {e:#}"))
                        .build(),
                ));
            }
        }
    });
    pipeline.add(&decodebin)?;
    decodebin.sync_state_with_parent()?;
    pad.link(&decodebin.static_pad("sink").unwrap())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_codecs_excludes_sw_av1_by_default() {
        gst::init().unwrap();
        let hw_usable = ["d3d12av1dec", "d3d11av1dec", "nvav1dec", "qsvav1dec", "vaav1dec"]
            .iter()
            .any(|f| gst::ElementFactory::find(f).is_some() && gst::ElementFactory::make(f).build().is_ok());
        let codecs = supported_codecs();
        assert!(codecs.contains(&"h264".to_string()));
        if !hw_usable && std::env::var("SCREENLIVE_ALLOW_SW_AV1").is_err() {
            assert_eq!(codecs, vec!["h264".to_string()]);
        }
    }

    #[test]
    fn stall_tracker_triggers_pli_after_2s_with_3s_cooldown() {
        let t0 = Instant::now();
        let mut st = StallTracker::new(t0);
        // No frames yet: never triggers stall.
        assert!(!st.check(0, t0 + Duration::from_secs(5)));
        // Frames advancing: updates progress.
        assert!(!st.check(10, t0 + Duration::from_secs(6)));
        assert!(!st.check(10, t0 + Duration::from_millis(7900)));
        // Stalled >= 2s -> triggers PLI.
        assert!(st.check(10, t0 + Duration::from_secs(8)));
        // Within 3s cooldown -> suppressed.
        assert!(!st.check(10, t0 + Duration::from_secs(10)));
        // After 3s cooldown -> triggers again.
        assert!(st.check(10, t0 + Duration::from_secs(11)));
        // Resumes advancing -> resets stall timer.
        assert!(!st.check(11, t0 + Duration::from_secs(12)));
        assert!(!st.check(11, t0 + Duration::from_secs(13)));
    }
}
