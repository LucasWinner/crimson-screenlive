//! Developer CLI for testing streams before the Tauri app exists.
//!
//!   screenlive-cli encoders
//!   screenlive-cli stream [--room CODE] --name Alice
//!   screenlive-cli watch  --room CODE  --name Bob

use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use screenlive_core::capture::{AudioSource, VideoFormat, VideoSource};
use screenlive_core::signaling::Server;
use screenlive_core::streamer::{StreamConfig, Streamer};
use screenlive_core::viewer::{self, ViewConfig, ViewEnd, Viewer};
use screenlive_core::encoder::{self, Codec};

#[derive(Parser)]
#[command(about = "Crimson ScreenLive developer CLI")]
struct Cli {
    /// Signaling server base URL.
    #[arg(long, global = true, env = "SCREENLIVE_SERVER", default_value = "http://127.0.0.1:8787")]
    server: String,
    /// Server access key (x-screenlive-key). Falls back to compiled `.app-key` if omitted.
    #[arg(long, global = true, env = "SCREENLIVE_APP_KEY")]
    key: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Source {
    Screen,
    Window,
    Test,
}

#[derive(Clone, Copy, ValueEnum)]
enum Audio {
    /// Whole PC except Discord (default).
    NoDiscord,
    /// Whole PC, including Discord.
    System,
    /// Only the program given by --audio-app.
    App,
    Test,
    None,
}

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    Auto,
    Av1,
    H264,
}

#[derive(Subcommand)]
enum Cmd {
    /// List video encoders usable on this machine (best first).
    Encoders,
    /// List monitors that can be captured.
    Monitors,
    /// List windows that can be captured.
    Windows,
    /// List programs whose audio can be captured alone, and Discord's PID.
    Apps,
    /// Share your screen in a room (creates one if --room is omitted).
    Stream {
        #[arg(long)]
        room: Option<String>,
        #[arg(long)]
        name: String,
        #[arg(long, value_enum, default_value = "screen")]
        source: Source,
        #[arg(long, default_value_t = 0)]
        monitor: u32,
        /// Window handle (HWND) for --source window (see `windows`).
        #[arg(long)]
        window: Option<u64>,
        #[arg(long, value_enum, default_value = "no-discord")]
        audio: Audio,
        /// Exe name for --audio app, e.g. game.exe (see `apps`).
        #[arg(long)]
        audio_app: Option<String>,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Video bitrate in kbps (default 7000; disables auto-bitrate reduction when set).
        #[arg(long)]
        bitrate: Option<u32>,
        /// Disable automatic bitrate reduction on packet loss.
        #[arg(long)]
        no_auto_bitrate: bool,
        /// Video codec preference (auto picks hardware AV1 when available).
        #[arg(long, value_enum, default_value = "auto")]
        codec: CodecArg,
        /// Force an encoder (see `encoders`).
        #[arg(long)]
        encoder: Option<String>,
        /// Send 720p to viewers connected through the TURN relay.
        #[arg(long)]
        relay_saver: bool,
        /// Disable automatic per-viewer 720p compensation for struggling viewers.
        #[arg(long)]
        no_compensation: bool,
    },
    /// Watch a stream in a room.
    Watch {
        #[arg(long)]
        room: String,
        #[arg(long)]
        name: String,
        /// Nickname of the streamer to watch (default: whoever is streaming).
        #[arg(long)]
        target: Option<String>,
        /// No window/sound; just count frames (for testing).
        #[arg(long)]
        headless: bool,
        /// Stop after N seconds; exits with an error if no video arrived.
        #[arg(long)]
        seconds: Option<u64>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,screenlive_core=info")).init();
    screenlive_core::init()?;
    let cli = Cli::parse();

    match cli.cmd {
        Cmd::Monitors => {
            for m in screenlive_core::capture::list_monitors() {
                let p = if m.primary { "  [primary]" } else { "" };
                println!("{:<12} {}x{}  {}{p}", m.id, m.width, m.height, m.name);
            }
            Ok(())
        }
        Cmd::Windows => {
            for w in screenlive_core::procs::list_windows() {
                println!("{:<12} {:<28} {}", w.hwnd, w.exe, w.title);
            }
            Ok(())
        }
        Cmd::Apps => {
            use screenlive_core::procs;
            println!("per-app audio supported: {}", procs::per_app_audio_supported());
            println!("discord root pid: {:?}", procs::discord_root_pid());
            for a in procs::list_apps() {
                println!("{:<8} {:<28} {}", a.pid, a.exe, a.title);
            }
            Ok(())
        }
        Cmd::Encoders => {
            for e in encoder::available() {
                println!("{:<16} {}{}", e.factory, e.label, if e.hardware { "" } else { "  [software]" });
            }
            Ok(())
        }
        Cmd::Stream {
            room,
            name,
            source,
            monitor,
            window,
            audio,
            audio_app,
            width,
            height,
            fps,
            bitrate,
            no_auto_bitrate,
            codec,
            encoder,
            relay_saver,
            no_compensation,
        } => {
            use screenlive_core::procs::{resolve_audio, AudioChoice};
            let server = Server::with_key(&cli.server, cli.key.as_deref())?;
            let room = match room {
                Some(r) => r,
                None => server.create_room().await?,
            };
            let codec = match codec {
                CodecArg::Auto => Codec::Auto,
                CodecArg::Av1 => Codec::Av1,
                CodecArg::H264 => Codec::H264,
            };
            let video = match source {
                Source::Screen => VideoSource::MonitorIndex(monitor),
                Source::Window => {
                    let hwnd = window.ok_or_else(|| anyhow::anyhow!("--source window needs --window <HWND>"))?;
                    VideoSource::Window(hwnd)
                }
                Source::Test => VideoSource::Test,
            };
            let audio = match audio {
                Audio::NoDiscord => resolve_audio(&AudioChoice::AllButDiscord)?,
                Audio::App => {
                    let exe = audio_app.ok_or_else(|| anyhow::anyhow!("--audio app needs --audio-app <exe>"))?;
                    resolve_audio(&AudioChoice::App(exe))?
                }
                Audio::System => AudioSource::System,
                Audio::Test => AudioSource::Test,
                Audio::None => AudioSource::None,
            };
            let bitrate_kbps = bitrate.unwrap_or(7000);
            let auto_bitrate = bitrate.is_none() && !no_auto_bitrate;
            let joined = server.enter(&room, &name).await?;
            let (sig, events, ice) = (joined.sig, joined.events, joined.ice);
            let factories: Vec<String> = match encoder {
                Some(name) => vec![name],
                None => {
                    let list = encoder::candidates_for_codec(codec);
                    if list.is_empty() {
                        bail!("no video encoder found for {codec:?}");
                    }
                    list.into_iter().map(|s| s.factory.to_string()).collect()
                }
            };
            let mut last_err = None;
            let mut started = None;
            for factory in factories {
                let cfg = StreamConfig {
                    video: video.clone(),
                    audio,
                    format: VideoFormat { width, height, fps },
                    bitrate_kbps,
                    auto_bitrate,
                    codec,
                    encoder: Some(factory.clone()),
                    relay_saver,
                    per_viewer_compensation: !no_compensation,
                };
                match Streamer::new(&cfg, sig.clone(), ice.clone()) {
                    Ok(s) => match s.start_and_verify(Duration::from_millis(1500)) {
                        Ok(()) => {
                            s.announce();
                            started = Some(s);
                            break;
                        }
                        Err(e) => {
                            log::warn!("encoder {factory} failed to start: {e:#}; trying next fallback");
                            s.abort_unannounced();
                            last_err = Some(e);
                        }
                    },
                    Err(e) => {
                        log::warn!("encoder {factory} failed to build: {e:#}; trying next fallback");
                        last_err = Some(e);
                    }
                }
            }
            let streamer = started.ok_or_else(|| {
                last_err.unwrap_or_else(|| anyhow::anyhow!("no video encoder succeeded"))
            })?;
            log::info!("encoder: {} ({})", streamer.encoder.label, streamer.encoder.factory);
            println!("Streaming in room {room}. Share this code with your friends. Ctrl+C to stop.");
            streamer.run(events).await
        }
        Cmd::Watch { room, name, target, headless, seconds } => {
            let server = Server::with_key(&cli.server, cli.key.as_deref())?;
            let cfg = ViewConfig { target, headless, duration: seconds.map(Duration::from_secs) };
            let joined = server.enter(&room, &name).await?;
            let (sig, mut events, ice) = (joined.sig, joined.events, joined.ice);
            let find = viewer::find_streamer(&joined.peers, &mut events, &cfg);
            let streamer = match cfg.duration {
                Some(d) => tokio::time::timeout(d, find).await.map_err(|_| anyhow::anyhow!("nobody is streaming"))??,
                None => find.await?,
            };
            let v = Viewer::new(streamer, sig, &ice, cfg.headless)?;
            let end = v.run(events, cfg.duration).await?;
            let stats = v.stats();
            println!("video frames: {}, audio buffers: {}", stats.video_frames, stats.audio_buffers);
            if let ViewEnd::StreamEnded = end {
                println!("{} stopped streaming.", v.streamer().name);
            }
            if seconds.is_some() && stats.video_frames == 0 {
                bail!("no video received");
            }
            Ok(())
        }
    }
}
