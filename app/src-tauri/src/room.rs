//! Room session: one signaling connection per room feeding the peer list (UI),
//! our own stream (if any) and the stream we're watching (if any).
//!
//! Events emitted to the UI:
//!   "room-updated"  RoomView      peers changed
//!   "room-closed"   { reason }    connection lost
//!   "stream-status" StreamStatus  our stream started/stopped/stats
//!   "watch-status"  WatchStatus   watching started/stopped/stats

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use gst::prelude::*;
use screenlive_core::capture::{self, MonitorInfo, VideoFormat, VideoSource};
use screenlive_core::encoder;
use screenlive_core::ice::IceServer;
use screenlive_core::protocol::{Peer, ServerMsg};
use screenlive_core::signaling::{normalize_code, Server, SignalingHandle, TurnUsageInfo};
use screenlive_core::streamer::{StreamConfig, Streamer};
use screenlive_core::viewer::{ViewEnd, Viewer};
use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::player_win::PlayerSurface;
use crate::settings;

type Shared = Arc<Mutex<Option<Room>>>;
type CmdResult<T> = Result<T, String>;

#[derive(Default)]
pub struct AppState {
    room: Shared,
}

impl AppState {
    pub fn shutdown(&self) {
        if let Some(room) = self.room.lock().unwrap().take() {
            shutdown(room);
        }
    }

    pub fn is_media_active(&self) -> bool {
        self.room
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| r.streamer.is_some() || r.viewer.is_some())
    }

    pub fn toggle_watch_mute(&self, app: &AppHandle) {
        let viewer = self
            .room
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|r| Some(r.viewer.as_ref()?.obj.clone()));
        let Some(viewer) = viewer else { return };
        let mut s = settings::load(app);
        s.watch_muted = !s.watch_muted;
        viewer.set_volume(s.watch_volume, s.watch_muted);
        let _ = settings::save_json(app, &s);
        let _ = app.emit(
            "watch-volume-changed",
            serde_json::json!({ "volume": s.watch_volume, "muted": s.watch_muted }),
        );
    }

    pub fn stop_active_stream(&self, app: &AppHandle) {
        let gen = self.room.lock().unwrap().as_ref().map(|r| r.generation);
        if let Some(gen) = gen {
            end_stream(app, &self.room, gen, None);
        }
    }

    pub fn stop_active_watch(&self, app: &AppHandle) {
        let current = self
            .room
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|r| Some((r.generation, r.viewer.as_ref()?.obj.clone())));
        if let Some((gen, v)) = current {
            end_watch(app, &self.room, gen, &v, "closed".into());
        }
    }
}

fn hide_player_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("player") {
        let _ = win.set_fullscreen(false);
        let _ = win.hide();
    }
    if let Some(surf) = app.try_state::<Mutex<Option<PlayerSurface>>>() {
        if let Some(p) = surf.lock().unwrap().as_ref() {
            p.set_fullscreen(false);
        }
    }
}

/// A running pipeline plus the task watching its bus.
struct Active<T> {
    obj: Arc<T>,
    bus_task: JoinHandle<()>,
}

trait Stoppable: Send + Sync + 'static {
    fn stop_pipeline(&self);
}

impl Stoppable for Streamer {
    fn stop_pipeline(&self) {
        self.stop();
    }
}

impl Stoppable for Viewer {
    fn stop_pipeline(&self) {
        self.stop();
    }
}

static STOPPING_STREAMER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static STOPPING_VIEWER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// Tears down a GStreamer pipeline off the Win32/Tauri UI thread so
/// `set_state(Null)` and DXGI/WASAPI teardown never freeze the window.
fn stop_active_in_background<T: Stoppable>(
    active: Active<T>,
    slot: &'static Mutex<Option<std::thread::JoinHandle<()>>>,
) {
    active.bus_task.abort();
    let prev = slot.lock().unwrap().take();
    let handle = std::thread::spawn(move || {
        if let Some(p) = prev {
            let _ = p.join();
        }
        active.obj.stop_pipeline();
    });
    *slot.lock().unwrap() = Some(handle);
}

fn wait_pending_stop(slot: &'static Mutex<Option<std::thread::JoinHandle<()>>>) {
    let handle = slot.lock().unwrap().take();
    if let Some(h) = handle {
        let _ = h.join();
    }
}

struct Room {
    generation: u64,
    server: Server,
    code: String,
    me: String,
    name: String,
    peers: Vec<Peer>,
    sig: SignalingHandle,
    ice: Vec<IceServer>,
    streamer: Option<Active<Streamer>>,
    viewer: Option<Active<Viewer>>,
    loop_task: Option<JoinHandle<()>>,
    watch_discord_audio: bool,
    excluded_discord_pid: Option<u32>,
    discord_missing_at_stream_start: bool,
    discord_started_late: bool,
    discord_excluded_live: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RoomView {
    code: String,
    me: String,
    name: String,
    peers: Vec<Peer>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ViewerDetail {
    id: String,
    name: String,
    codec: String,
    tier: String,
    relayed: Option<bool>,
    reduced_quality: bool,
    send_kbps: u32,
    bytes_sent: u64,
    rtt_ms: Option<f64>,
    jitter_ms: Option<f64>,
    loss_pct: Option<f64>,
    overruns_total: u64,
    nack_count: Option<u64>,
    waiting_keyframe: bool,
    degraded: bool,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct StreamStatus {
    active: bool,
    encoder: Option<String>,
    viewers: usize,
    av1_viewers: usize,
    h264_viewers: usize,
    /// How many viewers go through the TURN relay.
    relayed: usize,
    bitrate_kbps: u32,
    target_bitrate_kbps: u32,
    compensated_viewers: usize,
    width: u32,
    height: u32,
    target_fps: u32,
    encoded_fps: f64,
    uptime_secs: u64,
    total_upload_kbps: u32,
    total_bytes_sent: u64,
    total_relay_bytes: u64,
    total_overruns: u64,
    active_tiers: Vec<String>,
    auto_compensate: bool,
    viewer_details: Vec<ViewerDetail>,
    rtt_ms: Option<f64>,
    loss_pct: Option<f64>,
    discord_started_late: bool,
    discord_excluded_live: bool,
    error: Option<String>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct WatchStatus {
    active: bool,
    streamer_id: Option<String>,
    streamer_name: Option<String>,
    fps: f64,
    width: u32,
    height: u32,
    codec: Option<String>,
    /// Our connection to the streamer goes through the TURN relay.
    relayed: bool,
    rtt_ms: Option<f64>,
    loss_pct: Option<f64>,
    download_kbps: u32,
    jitter_ms: Option<f64>,
    video_frames: u64,
    audio_buffers: u64,
    pli_count: u64,
    bytes_received: u64,
    /// Why watching ended: "ended" (streamer stopped), "closed" (window closed), or an error.
    ended: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    monitors: Vec<MonitorInfo>,
    windows: Vec<screenlive_core::procs::WindowInfo>,
    encoder: Option<String>,
    hardware: bool,
    av1_encoder: Option<String>,
    h264_encoder: Option<String>,
    h264_hardware: bool,
}

impl Room {
    fn view(&self) -> RoomView {
        RoomView { code: self.code.clone(), me: self.me.clone(), name: self.name.clone(), peers: self.peers.clone() }
    }
}

static GENERATION: AtomicU64 = AtomicU64::new(1);

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// "<720|1080|1440>p<30|60>" -> format and video bitrate (kbps). 30 fps needs
/// roughly 2/3 of the bits of 60 fps for the same sharpness.
/// For AV1, 720p/1080p save a bit of bandwidth (~15%) while 1440p keeps full bitrate for maximum sharpness.
fn quality(preset: &str, codec: encoder::VideoCodec, bitrate_override: Option<u32>) -> (VideoFormat, u32) {
    let (res, fps) = preset.split_once('p').unwrap_or(("1080", "60"));
    let fps: u32 = if fps == "30" { 30 } else { 60 };
    let (width, height, kbps60) = match (res, codec) {
        ("720", encoder::VideoCodec::Av1) => (1280, 720, 3800),
        ("720", encoder::VideoCodec::H264) => (1280, 720, 4500),
        ("1440", _) => (2560, 1440, 12000),
        (_, encoder::VideoCodec::Av1) => (1920, 1080, 6000),
        (_, encoder::VideoCodec::H264) => (1920, 1080, 7000),
    };
    let auto_kbps = if fps == 30 { kbps60 * 2 / 3 } else { kbps60 };
    let kbps = bitrate_override.map(|b| b.clamp(1000, 30_000)).unwrap_or(auto_kbps);
    (VideoFormat { width, height, fps }, kbps)
}

#[cfg(test)]
mod tests {
    use screenlive_core::encoder::VideoCodec;

    #[test]
    fn quality_presets() {
        let (f, k) = super::quality("1440p30", VideoCodec::H264, None);
        assert_eq!((f.width, f.height, f.fps, k), (2560, 1440, 30, 8000));
        let (f, k) = super::quality("1440p60", VideoCodec::Av1, None);
        assert_eq!((f.width, f.height, f.fps, k), (2560, 1440, 60, 12000));
        let (f, k) = super::quality("1080p60", VideoCodec::Av1, None);
        assert_eq!((f.width, f.height, f.fps, k), (1920, 1080, 60, 6000));
        let (f, k) = super::quality("720p60", VideoCodec::H264, None);
        assert_eq!((f.width, f.height, f.fps, k), (1280, 720, 60, 4500));
        let (f, k) = super::quality("1080p60", VideoCodec::Av1, Some(9000));
        assert_eq!((f.width, f.height, f.fps, k), (1920, 1080, 60, 9000));
        let (f, _) = super::quality("garbage", VideoCodec::H264, None);
        assert_eq!((f.height, f.fps), (1080, 60));
    }
}

// ---------------------------------------------------------------- commands

#[tauri::command]
pub fn system_info() -> SystemInfo {
    let best = encoder::pick_for_codec(None, encoder::Codec::Auto).ok();
    let av1 = encoder::pick_for_codec(None, encoder::Codec::Av1).ok();
    let h264 = encoder::pick_for_codec(None, encoder::Codec::H264).ok();
    SystemInfo {
        monitors: capture::list_monitors(),
        windows: screenlive_core::procs::list_windows(),
        encoder: best.map(|e| e.label.to_string()),
        hardware: best.is_some_and(|e| e.hardware),
        av1_encoder: av1.map(|e| e.label.to_string()),
        h264_encoder: h264.map(|e| e.label.to_string()),
        h264_hardware: h264.is_some_and(|e| e.hardware),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSources {
    /// Per-app capture available (Windows 10 build 20348+ / Windows 11).
    supported: bool,
    discord_running: bool,
    apps: Vec<screenlive_core::procs::AppInfo>,
}

#[tauri::command]
pub fn audio_sources() -> AudioSources {
    use screenlive_core::procs;
    AudioSources {
        supported: procs::per_app_audio_supported(),
        discord_running: procs::discord_root_pid().is_some(),
        apps: procs::list_apps(),
    }
}

fn configured_server(app: &AppHandle) -> CmdResult<Server> {
    let s = settings::load(app);
    if s.server_url.trim().is_empty() {
        return Err("configure um servidor ou cole o convite do servidor antes de entrar".into());
    }
    Server::with_key(&s.server_url, (!s.server_key.trim().is_empty()).then_some(s.server_key.as_str())).map_err(err)
}

fn friendly_server_error(e: anyhow::Error) -> String {
    let msg = format!("{e:#}");
    if msg.contains("invalid app key") {
        "chave de acesso inválida ou ausente para este servidor. Cole um convite válido (csl1:...)".to_string()
    } else if msg.contains("did not answer") {
        "o servidor não respondeu".to_string()
    } else {
        msg
    }
}

#[tauri::command]
pub async fn turn_usage(app: AppHandle) -> CmdResult<TurnUsageInfo> {
    configured_server(&app)?.usage().await.map_err(friendly_server_error)
}

#[tauri::command]
pub async fn create_room(app: AppHandle, state: State<'_, AppState>, name: String) -> CmdResult<RoomView> {
    let server = configured_server(&app)?;
    let code = server.create_room().await.map_err(friendly_server_error)?;
    join(app, state.room.clone(), server, code, name).await
}

#[tauri::command]
pub async fn join_room(app: AppHandle, state: State<'_, AppState>, code: String, name: String) -> CmdResult<RoomView> {
    let server = configured_server(&app)?;
    join(app, state.room.clone(), server, code, name).await
}

#[tauri::command]
pub fn leave_room(app: AppHandle, state: State<'_, AppState>) {
    state.shutdown();
    hide_player_window(&app);
}

#[tauri::command]
pub async fn start_stream(
    app: AppHandle,
    state: State<'_, AppState>,
    monitor_id: Option<u64>,
    window_hwnd: Option<u64>,
    quality_preset: String,
    bitrate_kbps: Option<u32>,
) -> CmdResult<StreamStatus> {
    // Resolve the audio choice (PIDs) and codec before locking: it enumerates processes.
    let saved = settings::load(&app);
    let choice = saved.audio_choice();
    let codec = saved.codec_choice();
    let bitrate_override = bitrate_kbps.or(saved.bitrate_kbps);
    let watch_discord = matches!(choice, screenlive_core::procs::AudioChoice::AllButDiscord);
    let excluded_discord_pid = if watch_discord {
        screenlive_core::procs::discord_root_pid()
    } else {
        None
    };
    let discord_missing = watch_discord && excluded_discord_pid.is_none();
    let audio = screenlive_core::procs::resolve_audio(&choice).map_err(|e| {
        let msg = e.to_string();
        match msg.strip_suffix(" is not running") {
            Some(exe) => format!("o programa {exe} não está aberto. Abra ele ou mude o áudio em ⚙️ Configurações"),
            None => msg,
        }
    })?;
    let candidates = encoder::candidates_for_codec(codec);
    if candidates.is_empty() {
        return Err(if codec == encoder::Codec::Av1 {
            "sua placa de vídeo não tem codificador AV1 por hardware. Mude o codec para Automático ou H.264 em ⚙️ Configurações.".into()
        } else {
            "nenhum codificador de vídeo encontrado (verifique os plugins do GStreamer)".into()
        });
    }
    let shared = state.room.clone();
    let (gen, sig, ice) = {
        let guard = shared.lock().unwrap();
        let room = guard.as_ref().ok_or("você não está em uma sala")?;
        if room.streamer.is_some() {
            return Err("você já está transmitindo".into());
        }
        (room.generation, room.sig.clone(), room.ice.clone())
    };

    let video = if let Some(hwnd) = window_hwnd {
        VideoSource::Window(hwnd)
    } else {
        let monitors = capture::list_monitors();
        let monitor = monitor_id
            .filter(|id| monitors.iter().any(|m| m.id == *id))
            .or_else(|| monitors.first().map(|m| m.id));
        match monitor {
            Some(id) => VideoSource::Monitor(id),
            None => VideoSource::MonitorIndex(0),
        }
    };

    // Run on blocking pool so interactive OS capture pickers (e.g. Linux portal) don't block the UI thread.
    let (streamer, target_kbps) = tauri::async_runtime::spawn_blocking(move || {
        wait_pending_stop(&STOPPING_STREAMER);
        let mut last_err = None;
        for spec in candidates {
            let (format, target_kbps) = quality(&quality_preset, spec.codec, bitrate_override);
            let cfg = StreamConfig {
                video: video.clone(),
                audio,
                format,
                bitrate_kbps: target_kbps,
                auto_bitrate: saved.auto_compensate,
                per_viewer_compensation: saved.auto_compensate,
                codec,
                encoder: Some(spec.factory.to_string()),
                relay_saver: false,
            };
            match Streamer::new(&cfg, sig.clone(), ice.clone()) {
                Ok(s) => match s.start_and_verify(Duration::from_millis(1500)) {
                    Ok(()) => {
                        s.announce();
                        return Ok((Arc::new(s), target_kbps));
                    }
                    Err(e) => {
                        log::warn!("encoder {} failed to start: {e:#}; trying next fallback", spec.factory);
                        s.abort_unannounced();
                        last_err = Some(format!("{e:#}"));
                    }
                },
                Err(e) => {
                    log::warn!("encoder {} failed to build: {e:#}; trying next fallback", spec.factory);
                    last_err = Some(format!("{e:#}"));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| "nenhum codificador de vídeo funcionou".into()))
    })
    .await
    .map_err(|e| format!("falha ao iniciar captura: {e}"))??;

    let telem = streamer.telemetry();
    let status = StreamStatus {
        active: true,
        encoder: Some(streamer.encoder.label.to_string()),
        viewers: 0,
        av1_viewers: 0,
        h264_viewers: 0,
        relayed: 0,
        bitrate_kbps: target_kbps,
        target_bitrate_kbps: target_kbps,
        compensated_viewers: 0,
        width: telem.width,
        height: telem.height,
        target_fps: telem.target_fps,
        encoded_fps: telem.encoded_fps,
        uptime_secs: telem.uptime_secs,
        total_upload_kbps: telem.total_upload_kbps,
        total_bytes_sent: telem.total_bytes_sent,
        total_relay_bytes: telem.total_relay_bytes,
        total_overruns: telem.total_overruns,
        active_tiers: telem.active_tiers,
        auto_compensate: telem.auto_compensate,
        viewer_details: Vec::new(),
        rtt_ms: None,
        loss_pct: None,
        discord_started_late: false,
        discord_excluded_live: false,
        error: None,
    };

    {
        let mut guard = shared.lock().unwrap();
        let Some(room) = guard.as_mut().filter(|r| r.generation == gen) else {
            drop(guard);
            streamer.stop();
            return Err("você saiu da sala".into());
        };
        if room.streamer.is_some() {
            drop(guard);
            streamer.stop();
            return Err("você já está transmitindo".into());
        }
        let bus_task = {
            let (app, shared) = (app.clone(), shared.clone());
            let bus = streamer.pipeline().bus().expect("bus");
            let s = streamer.clone();
            tauri::async_runtime::spawn(async move {
                let mut msgs = bus.stream();
                while let Some(msg) = msgs.next().await {
                    match s.handle_bus(&msg) {
                        Ok(true) => {}
                        Ok(false) => {
                            log::info!("stream pipeline ended (EOS)");
                            end_stream(&app, &shared, gen, None);
                            return;
                        }
                        Err(e) => {
                            log::error!("stream pipeline: {e:#}");
                            end_stream(&app, &shared, gen, Some(format!("{e:#}")));
                            return;
                        }
                    }
                }
            })
        };
        room.watch_discord_audio = watch_discord;
        room.excluded_discord_pid = excluded_discord_pid;
        room.discord_missing_at_stream_start = discord_missing;
        room.discord_started_late = false;
        room.discord_excluded_live = false;
        room.streamer = Some(Active { obj: streamer, bus_task });
    }

    let _ = app.emit("stream-status", status.clone());
    Ok(status)
}

#[tauri::command]
pub fn stop_stream(app: AppHandle, state: State<'_, AppState>) {
    let gen = state.room.lock().unwrap().as_ref().map(|r| r.generation);
    if let Some(gen) = gen {
        end_stream(&app, &state.room, gen, None);
    }
}

#[tauri::command]
pub async fn watch(app: AppHandle, state: State<'_, AppState>, peer_id: String) -> CmdResult<WatchStatus> {
    let shared = state.room.clone();
    let (gen, peer, sig, ice, old) = {
        let mut guard = shared.lock().unwrap();
        let room = guard.as_mut().ok_or("você não está em uma sala")?;
        let peer = room.peers.iter().find(|p| p.id == peer_id).cloned().ok_or("essa pessoa saiu da sala")?;
        if !peer.streaming {
            return Err(format!("{} não está transmitindo", peer.name));
        }
        (room.generation, peer, room.sig.clone(), room.ice.clone(), room.viewer.take())
    };
    if let Some(old) = old {
        stop_active_in_background(old, &STOPPING_VIEWER);
    }
    start_watching_peer(&app, &shared, gen, peer, sig, ice).await
}

async fn start_watching_peer(
    app: &AppHandle,
    shared: &Shared,
    gen: u64,
    peer: Peer,
    sig: SignalingHandle,
    ice: Vec<IceServer>,
) -> CmdResult<WatchStatus> {
    let saved = settings::load(app);
    let surface_hwnd = app
        .try_state::<Mutex<Option<PlayerSurface>>>()
        .and_then(|s| s.lock().unwrap().as_ref().map(|p| p.hwnd()));
    let peer_for_task = peer.clone();
    let viewer = tauri::async_runtime::spawn_blocking(move || {
        wait_pending_stop(&STOPPING_VIEWER);
        let viewer = Arc::new(
            Viewer::new_with_window(peer_for_task, sig, &ice, false, surface_hwnd)
                .map_err(|e| format!("{e:#}"))?,
        );
        viewer.set_volume(saved.watch_volume, saved.watch_muted);
        viewer.start().map_err(|e| format!("{e:#}"))?;
        Ok::<Arc<Viewer>, String>(viewer)
    })
    .await
    .map_err(|e| format!("falha ao iniciar player: {e}"))??;

    let status = WatchStatus {
        active: true,
        streamer_id: Some(peer.id.clone()),
        streamer_name: Some(peer.name.clone()),
        ..Default::default()
    };

    let displaced = {
        let mut guard = shared.lock().unwrap();
        let Some(room) = guard.as_mut().filter(|r| r.generation == gen) else {
            drop(guard);
            std::thread::spawn(move || viewer.stop());
            return Err("você saiu da sala".into());
        };
        let bus_task = {
            let (app, shared) = (app.clone(), shared.clone());
            let v = viewer.clone();
            tauri::async_runtime::spawn(async move {
                let mut msgs = v.bus_messages();
                while let Some(msg) = msgs.recv().await {
                    let end = match v.handle_bus(&msg) {
                        Ok(None) => continue,
                        Ok(Some(ViewEnd::UserStopped)) => "closed".to_string(),
                        Ok(Some(ViewEnd::StreamEnded)) => "ended".to_string(),
                        Err(e) => format!("{e:#}"),
                    };
                    end_watch(&app, &shared, gen, &v, end);
                    return;
                }
            })
        };
        room.viewer.replace(Active { obj: viewer, bus_task })
    };
    if let Some(old) = displaced {
        stop_active_in_background(old, &STOPPING_VIEWER);
    }

    if surface_hwnd.is_some() {
        if let Some(win) = app.get_webview_window("player") {
            let _ = win.set_title(&format!("Crimson ScreenLive — Assistindo {}", peer.name));
            let _ = win.show();
            let _ = win.set_focus();
            if let (Ok(size), Ok(scale)) = (win.inner_size(), win.scale_factor()) {
                let fs = win.is_fullscreen().unwrap_or(false);
                if let Some(surf) = app.try_state::<Mutex<Option<PlayerSurface>>>() {
                    if let Some(p) = surf.lock().unwrap().as_ref() {
                        p.sync(fs, size.width, size.height, scale);
                    }
                }
            }
        }
    }

    let _ = app.emit("watch-status", status.clone());
    Ok(status)
}

#[tauri::command]
pub fn stop_watch(app: AppHandle, state: State<'_, AppState>) {
    state.stop_active_watch(&app);
}

#[tauri::command]
pub fn get_watch_state(state: State<'_, AppState>) -> WatchStatus {
    let guard = state.room.lock().unwrap();
    let Some(v) = guard.as_ref().and_then(|r| r.viewer.as_ref()).map(|v| v.obj.clone()) else {
        return WatchStatus::default();
    };
    let stats = v.stats();
    WatchStatus {
        active: true,
        streamer_id: Some(v.streamer().id.clone()),
        streamer_name: Some(v.streamer().name.clone()),
        width: stats.width,
        height: stats.height,
        codec: stats.codec,
        video_frames: stats.video_frames,
        audio_buffers: stats.audio_buffers,
        pli_count: stats.pli_count,
        ..Default::default()
    }
}

#[tauri::command]
pub fn get_watch_volume(app: AppHandle) -> serde_json::Value {
    let s = settings::load(&app);
    serde_json::json!({ "volume": s.watch_volume, "muted": s.watch_muted })
}

#[tauri::command]
pub fn toggle_fullscreen(app: AppHandle, state: State<'_, AppState>) -> CmdResult<bool> {
    let viewer = state.room.lock().unwrap().as_ref().and_then(|r| Some(r.viewer.as_ref()?.obj.clone()));
    let viewer = viewer.ok_or("você não está assistindo nada")?;
    let has_surface = app
        .try_state::<Mutex<Option<PlayerSurface>>>()
        .is_some_and(|s| s.lock().unwrap().is_some());
    if has_surface {
        if let Some(win) = app.get_webview_window("player") {
            let next = !win.is_fullscreen().unwrap_or(false);
            let _ = win.set_fullscreen(next);
            if let Some(surf) = app.try_state::<Mutex<Option<PlayerSurface>>>() {
                if let Some(p) = surf.lock().unwrap().as_ref() {
                    if let (Ok(size), Ok(scale)) = (win.inner_size(), win.scale_factor()) {
                        p.sync(next, size.width, size.height, scale);
                    } else {
                        p.set_fullscreen(next);
                    }
                }
            }
            return Ok(next);
        }
    }
    viewer.toggle_fullscreen().ok_or_else(|| "a janela de vídeo ainda não abriu".into())
}

#[tauri::command]
pub fn exit_fullscreen(app: AppHandle) {
    if let Some(win) = app.get_webview_window("player") {
        let _ = win.set_fullscreen(false);
        if let Some(surf) = app.try_state::<Mutex<Option<PlayerSurface>>>() {
            if let Some(p) = surf.lock().unwrap().as_ref() {
                if let (Ok(size), Ok(scale)) = (win.inner_size(), win.scale_factor()) {
                    p.sync(false, size.width, size.height, scale);
                } else {
                    p.set_fullscreen(false);
                }
            }
        }
    }
}

#[tauri::command]
pub fn set_watch_volume(app: AppHandle, state: State<'_, AppState>, volume: f64, muted: bool) -> CmdResult<()> {
    let v = if volume.is_finite() { volume.clamp(0.0, 2.0) } else { 1.0 };
    let viewer = state.room.lock().unwrap().as_ref().and_then(|r| Some(r.viewer.as_ref()?.obj.clone()));
    if let Some(viewer) = viewer {
        viewer.set_volume(v, muted);
    }
    let mut s = settings::load(&app);
    s.watch_volume = v;
    s.watch_muted = muted;
    settings::save_json(&app, &s)
}

// ---------------------------------------------------------------- internals

async fn join(app: AppHandle, shared: Shared, server: Server, code: String, name: String) -> CmdResult<RoomView> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("escolha um apelido primeiro".into());
    }
    let code = normalize_code(&code).ok_or("código inválido: use 6 letras/números (sem 0, O, 1 ou I)")?;

    if let Some(old) = shared.lock().unwrap().take() {
        shutdown(old);
    }

    let joined = server.enter(&code, &name).await.map_err(friendly_server_error)?;
    let (sig, events, me, peers, ice) = (joined.sig, joined.events, joined.me, joined.peers, joined.ice);

    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    let room = Room {
        generation,
        server,
        code,
        me,
        name,
        peers,
        sig,
        ice,
        streamer: None,
        viewer: None,
        loop_task: None,
        watch_discord_audio: false,
        excluded_discord_pid: None,
        discord_missing_at_stream_start: false,
        discord_started_late: false,
        discord_excluded_live: false,
    };
    let view = room.view();
    let previous = shared.lock().unwrap().replace(room);
    if let Some(old) = previous {
        shutdown(old);
    }

    let task = tauri::async_runtime::spawn(room_loop(app, shared.clone(), generation, events));
    let mut guard = shared.lock().unwrap();
    if let Some(r) = guard.as_mut().filter(|r| r.generation == generation) {
        r.loop_task = Some(task);
    } else {
        task.abort();
    }
    Ok(view)
}

fn shutdown(mut room: Room) {
    if let Some(s) = room.streamer.take() {
        stop_active_in_background(s, &STOPPING_STREAMER);
    }
    if let Some(v) = room.viewer.take() {
        stop_active_in_background(v, &STOPPING_VIEWER);
    }
    room.sig.close();
    if let Some(t) = room.loop_task.take() {
        t.abort();
    }
}

enum DiscordSync {
    Unchanged,
    Excluded(u32),
    Cleared,
}

async fn room_loop(app: AppHandle, shared: Shared, gen: u64, mut events: tokio::sync::mpsc::UnboundedReceiver<ServerMsg>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (mut last_frames, mut last_bytes, mut last_at) = (0u64, 0u64, Instant::now());
    let mut ticks = 0u64;
    loop {
        tokio::select! {
            msg = events.recv() => match msg {
                Some(msg) => on_message(&app, &shared, gen, msg),
                None => {
                    let params = {
                        let guard = shared.lock().unwrap();
                        guard.as_ref().filter(|r| r.generation == gen).map(|r| {
                            (
                                r.server.clone(),
                                r.code.clone(),
                                r.name.clone(),
                                r.viewer.as_ref().map(|v| v.obj.streamer().name.clone()),
                            )
                        })
                    };
                    let Some((server, code, name, watched_name)) = params else { return };
                    let delays = [1u64, 2, 4, 8];
                    let max_attempts = delays.len();
                    let mut reconnected = None;
                    for (idx, delay) in delays.iter().enumerate() {
                        let attempt = idx + 1;
                        let _ = app.emit(
                            "room-reconnecting",
                            serde_json::json!({ "attempt": attempt, "maxAttempts": max_attempts }),
                        );
                        tokio::time::sleep(Duration::from_secs(*delay)).await;
                        if shared.lock().unwrap().as_ref().is_none_or(|r| r.generation != gen) {
                            return;
                        }
                        match server.enter(&code, &name).await {
                            Ok(joined) => {
                                reconnected = Some(joined);
                                break;
                            }
                            Err(e) => {
                                let msg = format!("{e:#}");
                                log::warn!("reconnect attempt {attempt}/{max_attempts} failed: {msg}");
                                if msg.contains("invalid app key") || msg.contains("409") || msg.contains("full") {
                                    break;
                                }
                            }
                        }
                    }

                    if let Some(joined) = reconnected {
                        let (sig, new_events, me, peers, ice) =
                            (joined.sig, joined.events, joined.me, joined.peers, joined.ice);
                        let (view, streamer, old_viewer) = {
                            let mut guard = shared.lock().unwrap();
                            let Some(room) = guard.as_mut().filter(|r| r.generation == gen) else { return };
                            room.me = me;
                            room.peers = peers.clone();
                            room.sig = sig.clone();
                            room.ice = ice.clone();
                            (
                                room.view(),
                                room.streamer.as_ref().map(|s| s.obj.clone()),
                                room.viewer.take(),
                            )
                        };
                        events = new_events;
                        if let Some(old) = old_viewer {
                            stop_active_in_background(old, &STOPPING_VIEWER);
                        }
                        if let Some(s) = streamer {
                            let (sig_s, ice_s) = (sig.clone(), ice.clone());
                            let _ = tauri::async_runtime::spawn_blocking(move || s.reconnected(sig_s, ice_s)).await;
                        }
                        let _ = app.emit("room-updated", view);
                        let _ = app.emit("room-reconnected", serde_json::json!({}));
                        if let Some(target_name) = watched_name {
                            if let Some(target) =
                                peers.into_iter().find(|p| p.streaming && p.name.eq_ignore_ascii_case(&target_name))
                            {
                                if let Err(e) = start_watching_peer(&app, &shared, gen, target, sig, ice).await {
                                    hide_player_window(&app);
                                    let _ = app.emit(
                                        "watch-status",
                                        WatchStatus { ended: Some(e), ..Default::default() },
                                    );
                                }
                            } else {
                                hide_player_window(&app);
                                let _ = app.emit(
                                    "watch-status",
                                    WatchStatus { ended: Some("ended".into()), ..Default::default() },
                                );
                            }
                        }
                        continue;
                    }

                    let mut guard = shared.lock().unwrap();
                    if guard.as_ref().is_some_and(|r| r.generation == gen) {
                        let mut room = guard.take().unwrap();
                        room.loop_task = None; // don't abort ourselves mid-cleanup
                        drop(guard);
                        shutdown(room);
                        hide_player_window(&app);
                        let _ = app.emit("stream-status", StreamStatus::default());
                        let _ = app.emit("watch-status", WatchStatus::default());
                        let _ = app.emit("room-closed", serde_json::json!({ "reason": "conexão com o servidor perdida" }));
                    }
                    return;
                }
            },
            _ = tick.tick() => {
                let (streamer, viewer, watch_discord, excluded_pid) = {
                    let guard = shared.lock().unwrap();
                    let Some(room) = guard.as_ref().filter(|r| r.generation == gen) else { return };
                    (
                        room.streamer.as_ref().map(|s| s.obj.clone()),
                        room.viewer.as_ref().map(|v| v.obj.clone()),
                        room.watch_discord_audio && !room.discord_started_late,
                        room.excluded_discord_pid,
                    )
                };
                ticks += 1;
                if let Some(s) = streamer {
                    if watch_discord && ticks.is_multiple_of(5) {
                        let s_swap = s.clone();
                        let outcome = tauri::async_runtime::spawn_blocking(move || {
                            match screenlive_core::procs::discord_root_pid() {
                                Some(pid) if Some(pid) != excluded_pid => {
                                    s_swap.set_audio_source(screenlive_core::capture::AudioSource::SystemExcept(pid))?;
                                    Ok::<DiscordSync, anyhow::Error>(DiscordSync::Excluded(pid))
                                }
                                None if excluded_pid.is_some() => Ok(DiscordSync::Cleared),
                                _ => Ok(DiscordSync::Unchanged),
                            }
                        })
                        .await;
                        let mut guard = shared.lock().unwrap();
                        if let Some(room) = guard.as_mut().filter(|r| r.generation == gen) {
                            match outcome {
                                Ok(Ok(DiscordSync::Excluded(pid))) => {
                                    room.excluded_discord_pid = Some(pid);
                                    room.discord_missing_at_stream_start = false;
                                    room.discord_started_late = false;
                                    room.discord_excluded_live = true;
                                }
                                Ok(Ok(DiscordSync::Cleared)) => {
                                    room.excluded_discord_pid = None;
                                }
                                Ok(Ok(DiscordSync::Unchanged)) => {}
                                Ok(Err(e)) => {
                                    log::warn!("live Discord audio exclusion failed: {e:#}");
                                    room.discord_missing_at_stream_start = false;
                                    room.discord_started_late = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    let (discord_started_late, discord_excluded_live, peer_names) = shared
                        .lock()
                        .unwrap()
                        .as_ref()
                        .filter(|r| r.generation == gen)
                        .map(|r| {
                            let names: std::collections::HashMap<String, String> =
                                r.peers.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
                            (r.discord_started_late, r.discord_excluded_live, names)
                        })
                        .unwrap_or_default();

                    let s_tick = s.clone();
                    if let Ok((viewers, telem)) =
                        tauri::async_runtime::spawn_blocking(move || (s_tick.tick(), s_tick.telemetry())).await
                    {
                        if ticks.is_multiple_of(15) {
                            s.report_relay_usage();
                        }
                        let rtt_ms = viewers.iter().filter_map(|v| v.rtt_ms).reduce(f64::max);
                        let loss_pct = viewers.iter().filter_map(|v| v.loss_pct).reduce(f64::max);
                        let av1_viewers =
                            viewers.iter().filter(|v| v.codec == encoder::VideoCodec::Av1).count();
                        let h264_viewers =
                            viewers.iter().filter(|v| v.codec == encoder::VideoCodec::H264).count();
                        let relayed = viewers.iter().filter(|v| v.relayed == Some(true)).count();
                        let compensated_viewers = viewers.iter().filter(|v| v.reduced_quality).count();
                        let viewer_details = viewers
                            .iter()
                            .map(|v| ViewerDetail {
                                id: v.id.clone(),
                                name: peer_names.get(&v.id).cloned().unwrap_or_else(|| v.id.clone()),
                                codec: match v.codec {
                                    encoder::VideoCodec::Av1 => "AV1".into(),
                                    encoder::VideoCodec::H264 => "H.264".into(),
                                },
                                tier: v.tier.clone(),
                                relayed: v.relayed,
                                reduced_quality: v.reduced_quality,
                                send_kbps: v.send_kbps,
                                bytes_sent: v.bytes_sent,
                                rtt_ms: v.rtt_ms,
                                jitter_ms: v.jitter_ms,
                                loss_pct: v.loss_pct,
                                overruns_total: v.overruns_total,
                                nack_count: v.nack_count,
                                waiting_keyframe: v.waiting_keyframe,
                                degraded: v.degraded,
                            })
                            .collect();
                        let _ = app.emit("stream-status", StreamStatus {
                            active: true,
                            encoder: Some(s.encoder.label.to_string()),
                            viewers: viewers.len(),
                            av1_viewers,
                            h264_viewers,
                            relayed,
                            bitrate_kbps: s.current_bitrate_kbps(),
                            target_bitrate_kbps: s.target_bitrate_kbps(),
                            compensated_viewers,
                            width: telem.width,
                            height: telem.height,
                            target_fps: telem.target_fps,
                            encoded_fps: telem.encoded_fps,
                            uptime_secs: telem.uptime_secs,
                            total_upload_kbps: telem.total_upload_kbps,
                            total_bytes_sent: telem.total_bytes_sent,
                            total_relay_bytes: telem.total_relay_bytes,
                            total_overruns: telem.total_overruns,
                            active_tiers: telem.active_tiers,
                            auto_compensate: telem.auto_compensate,
                            viewer_details,
                            rtt_ms,
                            loss_pct,
                            discord_started_late,
                            discord_excluded_live,
                            error: None,
                        });
                    }
                }
                match viewer {
                    Some(v) => {
                        v.check_stall_and_recover();
                        let stats = v.stats();
                        let frames = stats.video_frames;
                        let elapsed = last_at.elapsed().as_secs_f64();
                        let fps = if elapsed >= 0.05 {
                            frames.saturating_sub(last_frames) as f64 / elapsed
                        } else {
                            0.0
                        };
                        let v_stats = v.clone();
                        let (relayed, link, bytes_received) = tauri::async_runtime::spawn_blocking(move || {
                            (v_stats.is_relayed() == Some(true), v_stats.link_stats(), v_stats.bytes_received())
                        })
                        .await
                        .unwrap_or((false, Default::default(), 0));
                        let download_kbps = if elapsed >= 0.05 && bytes_received >= last_bytes && last_bytes > 0 {
                            (((bytes_received - last_bytes) as f64 * 8.0) / elapsed / 1000.0).round() as u32
                        } else {
                            0
                        };
                        (last_frames, last_bytes, last_at) = (frames, bytes_received, Instant::now());
                        let _ = app.emit("watch-status", WatchStatus {
                            active: true,
                            streamer_id: Some(v.streamer().id.clone()),
                            streamer_name: Some(v.streamer().name.clone()),
                            fps: fps.round(),
                            width: stats.width,
                            height: stats.height,
                            codec: stats.codec,
                            relayed,
                            rtt_ms: link.rtt_ms,
                            loss_pct: link.loss_pct,
                            download_kbps,
                            jitter_ms: link.jitter_ms,
                            video_frames: stats.video_frames,
                            audio_buffers: stats.audio_buffers,
                            pli_count: stats.pli_count,
                            bytes_received,
                            ended: None,
                        });
                    }
                    None => (last_frames, last_bytes, last_at) = (0, 0, Instant::now()),
                }
            }
        }
    }
}

fn on_message(app: &AppHandle, shared: &Shared, gen: u64, msg: ServerMsg) {
    let (streamer, viewer, changed) = {
        let mut guard = shared.lock().unwrap();
        let Some(room) = guard.as_mut().filter(|r| r.generation == gen) else { return };
        let changed = match &msg {
            ServerMsg::PeerJoined { peer } => {
                if let Some(existing) = room.peers.iter_mut().find(|p| p.id == peer.id) {
                    *existing = peer.clone();
                } else {
                    room.peers.push(peer.clone());
                }
                true
            }
            ServerMsg::PeerLeft { id } => {
                room.peers.retain(|p| &p.id != id);
                true
            }
            ServerMsg::PeerUpdated { peer } => {
                if let Some(p) = room.peers.iter_mut().find(|p| p.id == peer.id) {
                    *p = peer.clone();
                }
                true
            }
            ServerMsg::Error { message } => {
                log::warn!("server: {message}");
                false
            }
            _ => false,
        };
        (
            room.streamer.as_ref().map(|s| s.obj.clone()),
            room.viewer.as_ref().map(|v| v.obj.clone()),
            changed.then(|| room.view()),
        )
    };

    if let Some(view) = changed {
        let _ = app.emit("room-updated", view);
    }
    if let Some(v) = viewer {
        match v.handle(&msg) {
            Ok(None) => {}
            Ok(Some(ViewEnd::StreamEnded)) => end_watch(app, shared, gen, &v, "ended".into()),
            Ok(Some(ViewEnd::UserStopped)) => end_watch(app, shared, gen, &v, "closed".into()),
            Err(e) => end_watch(app, shared, gen, &v, format!("{e:#}")),
        }
    }
    if let Some(s) = streamer {
        s.handle(msg);
    }
}

fn end_stream(app: &AppHandle, shared: &Shared, gen: u64, error: Option<String>) {
    let active = {
        let mut guard = shared.lock().unwrap();
        guard.as_mut().filter(|r| r.generation == gen).and_then(|r| {
            r.watch_discord_audio = false;
            r.excluded_discord_pid = None;
            r.discord_missing_at_stream_start = false;
            r.discord_started_late = false;
            r.discord_excluded_live = false;
            r.streamer.take()
        })
    };
    let had_stream = active.is_some();
    if let Some(s) = active {
        stop_active_in_background(s, &STOPPING_STREAMER);
    }
    if had_stream || error.is_some() {
        let _ = app.emit("stream-status", StreamStatus { error, ..Default::default() });
    }
}

/// Stops watching `which` (ignored if we've since switched to another stream).
fn end_watch(app: &AppHandle, shared: &Shared, gen: u64, which: &Arc<Viewer>, reason: String) {
    let active = {
        let mut guard = shared.lock().unwrap();
        let room = guard.as_mut().filter(|r| r.generation == gen);
        match room {
            Some(r) if r.viewer.as_ref().is_some_and(|v| Arc::ptr_eq(&v.obj, which)) => r.viewer.take(),
            _ => None,
        }
    };
    if let Some(v) = active {
        hide_player_window(app);
        let _ = app.emit("watch-status", WatchStatus { ended: Some(reason), ..Default::default() });
        stop_active_in_background(v, &STOPPING_VIEWER);
    }
}
