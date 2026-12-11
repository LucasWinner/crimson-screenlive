import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { relaunch } from "@tauri-apps/plugin-process";
import { check, type Update } from "@tauri-apps/plugin-updater";

// ---- types mirrored from src-tauri/src/room.rs and settings.rs
interface Peer { id: string; name: string; streaming: boolean }
interface RoomView { code: string; me: string; name: string; peers: Peer[] }
interface Monitor { id: number; name: string; width: number; height: number; primary: boolean }
interface WindowItem { hwnd: number; title: string; exe: string }
interface SystemInfo {
  monitors: Monitor[];
  windows: WindowItem[];
  encoder: string | null;
  hardware: boolean;
  av1Encoder: string | null;
  h264Encoder: string | null;
  h264Hardware: boolean;
}
interface ViewerDetail {
  id: string;
  name: string;
  codec: string;
  tier: string;
  relayed: boolean | null;
  reducedQuality: boolean;
  sendKbps: number;
  bytesSent: number;
  rttMs: number | null;
  jitterMs: number | null;
  lossPct: number | null;
  overrunsTotal: number;
  nackCount: number | null;
  waitingKeyframe: boolean;
  degraded: boolean;
}
interface StreamStatus {
  active: boolean;
  encoder: string | null;
  viewers: number;
  av1Viewers: number;
  h264Viewers: number;
  relayed: number;
  bitrateKbps: number;
  targetBitrateKbps: number;
  compensatedViewers: number;
  width: number;
  height: number;
  targetFps: number;
  encodedFps: number;
  uptimeSecs: number;
  totalUploadKbps: number;
  totalBytesSent: number;
  totalRelayBytes: number;
  totalOverruns: number;
  activeTiers: string[];
  autoCompensate: boolean;
  viewerDetails: ViewerDetail[];
  rttMs: number | null;
  lossPct: number | null;
  discordStartedLate: boolean;
  discordExcludedLive: boolean;
  error: string | null;
}
interface WatchStatus {
  active: boolean;
  streamerId: string | null;
  streamerName: string | null;
  fps: number;
  width: number;
  height: number;
  codec: string | null;
  relayed: boolean;
  rttMs: number | null;
  lossPct: number | null;
  downloadKbps: number;
  jitterMs: number | null;
  videoFrames: number;
  audioBuffers: number;
  pliCount: number;
  bytesReceived: number;
  ended: string | null;
}
interface Settings {
  nickname: string; serverUrl: string; serverKey: string; monitorId: number | null; quality: string;
  audioMode: "all-except" | "app" | "all" | "none"; audioExclude: string; audioApp: string;
  codec: "auto" | "av1" | "h264"; bitrateKbps: number | null;
  watchVolume: number; watchMuted: boolean;
  shortcutMute: string; shortcutStop: string;
  skipVersion: string | null;
  autoCompensate: boolean;
}
interface AppInfo { pid: number; exe: string; title: string }
interface TurnUsageInfo { month: string; usedGb: number; capGb: number; turnCapped: boolean }
interface AudioSources { supported: boolean; discordRunning: boolean; apps: AppInfo[] }

const $ = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;

const ui = {
  welcome: $("welcome"),
  room: $("room"),
  roomReconnecting: $("room-reconnecting"),
  roomReconnectingText: $("room-reconnecting-text"),
  serverSetup: $("server-setup"),
  inviteInput: $<HTMLInputElement>("invite-input"),
  applyInvite: $<HTMLButtonElement>("apply-invite"),
  setupManual: $("setup-manual"),
  nickname: $<HTMLInputElement>("nickname"),
  roomCode: $<HTMLInputElement>("room-code"),
  createRoom: $<HTMLButtonElement>("create-room"),
  joinForm: $<HTMLFormElement>("join-form"),
  codeText: $("code-text"),
  copyCode: $("copy-code"),
  leave: $("leave"),
  people: $("people"),
  monitor: $<HTMLSelectElement>("monitor"),
  refreshSources: $("refresh-sources"),
  resolution: $<HTMLSelectElement>("resolution"),
  fps: $<HTMLSelectElement>("fps"),
  bitrate: $<HTMLSelectElement>("bitrate"),
  qualityHint: $("quality-hint"),
  watchRelay: $("watch-relay"),
  watchMute: $<HTMLButtonElement>("watch-mute"),
  watchVolume: $<HTMLInputElement>("watch-volume"),
  watchVolumeLabel: $("watch-volume-label"),
  streamRelay: $("stream-relay"),
  streamRelayText: $("stream-relay-text"),
  streamDiscordWarn: $("stream-discord-warn"),
  streamDiscordOk: $("stream-discord-ok"),
  audioSummary: $("audio-summary"),
  changeAudio: $("change-audio"),
  audioExclude: $<HTMLSelectElement>("audio-exclude"),
  audioApp: $<HTMLSelectElement>("audio-app"),
  audioHelp: $("audio-help"),
  codecHelp: $("codec-help"),
  refreshApps: $("refresh-apps"),
  streamForm: $("stream-form"),
  streamLive: $("stream-live"),
  streamStats: $("stream-stats"),
  openStreamStats: $<HTMLButtonElement>("open-stream-stats"),
  toggleStream: $<HTMLButtonElement>("toggle-stream"),
  encoderInfo: $("encoder-info"),
  watching: $("watching"),
  watchName: $("watch-name"),
  watchStats: $("watch-stats"),
  openWatchStats: $<HTMLButtonElement>("open-watch-stats"),
  stopWatch: $("stop-watch"),
  statsDialog: $<HTMLDialogElement>("stats-dialog"),
  statsModeBadge: $("stats-mode-badge"),
  copyStats: $<HTMLButtonElement>("copy-stats"),
  closeStats: $<HTMLButtonElement>("close-stats"),
  statsStreamSection: $("stats-stream-section"),
  statsWatchSection: $("stats-watch-section"),
  stVideo: $("st-video"),
  stFpsSub: $("st-fps-sub"),
  stEncoderRate: $("st-encoder-rate"),
  stEncoderSub: $("st-encoder-sub"),
  stUpload: $("st-upload"),
  stUploadSub: $("st-upload-sub"),
  stUptime: $("st-uptime"),
  stHealthSub: $("st-health-sub"),
  stTiers: $("st-tiers"),
  stStreamSpark: document.getElementById("st-stream-spark") as unknown as SVGSVGElement,
  stStreamSparkMeta: $("st-stream-spark-meta"),
  stViewersBody: $("st-viewers-body"),
  wtVideo: $("wt-video"),
  wtFpsSub: $("wt-fps-sub"),
  wtDownload: $("wt-download"),
  wtDownloadSub: $("wt-download-sub"),
  wtNet: $("wt-net"),
  wtNetSub: $("wt-net-sub"),
  wtDecode: $("wt-decode"),
  wtDecodeSub: $("wt-decode-sub"),
  wtWatchSpark: document.getElementById("wt-watch-spark") as unknown as SVGSVGElement,
  wtWatchSparkMeta: $("wt-watch-spark-meta"),
  updateBanner: $("update-banner"),
  updateTitle: $("update-title"),
  updateSubtitle: $("update-subtitle"),
  installUpdate: $<HTMLButtonElement>("install-update"),
  checkUpdate: $<HTMLButtonElement>("check-update"),
  toggleRollback: $<HTMLButtonElement>("toggle-rollback"),
  rollbackBox: $("rollback-box"),
  rollbackVersion: $<HTMLSelectElement>("rollback-version"),
  installRollback: $<HTMLButtonElement>("install-rollback"),
  rollbackStatus: $("rollback-status"),
  appVersion: $("app-version"),
  settingsDialog: $<HTMLDialogElement>("settings"),
  settingsForm: document.querySelector<HTMLFormElement>("#settings form")!,
  settingsError: $("settings-error"),
  settingsOk: $("settings-ok"),
  openSettings: $("open-settings"),
  autoCompensate: $<HTMLInputElement>("auto-compensate"),
  serverUrl: $<HTMLInputElement>("server-url"),
  serverKey: $<HTMLInputElement>("server-key"),
  toggleKey: $("toggle-key"),
  pasteInvite: $("paste-invite"),
  copyInvite: $("copy-invite"),
  shortcutMute: $<HTMLInputElement>("shortcut-mute"),
  shortcutStop: $<HTMLInputElement>("shortcut-stop"),
  turnUsageBox: $("turn-usage-box"),
  turnUsageLabel: $("turn-usage-label"),
  turnUsageValue: $("turn-usage-value"),
  turnUsageBar: $("turn-usage-bar"),
  toast: $("toast"),
};

let settings: Settings = {
  nickname: "",
  serverUrl: "",
  serverKey: "",
  monitorId: null,
  quality: "1080p60",
  audioMode: "all-except",
  audioExclude: "Discord.exe",
  audioApp: "",
  codec: "auto",
  bitrateKbps: null,
  watchVolume: 1.0,
  watchMuted: false,
  shortcutMute: "Ctrl+Shift+M",
  shortcutStop: "Ctrl+Shift+S",
  skipVersion: null,
  autoCompensate: true,
};
let sysInfo: SystemInfo | null = null;
let pendingUpdate: Update | null = null;
let room: RoomView | null = null;
let streaming = false;
let watchingId: string | null = null;
let busy = false;
let lastStreamStatus: StreamStatus | null = null;
let lastWatchStatus: WatchStatus | null = null;
const streamHistory: { uploadMbps: number; fps: number }[] = [];
const watchHistory: { fps: number; downloadMbps: number }[] = [];
const MAX_HISTORY = 60;

// ---- helpers

let toastTimer: number | undefined;
function toast(msg: string, ok = false, durationMs = 4500) {
  ui.toast.textContent = msg;
  ui.toast.classList.toggle("ok", ok);
  ui.toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => (ui.toast.hidden = true), durationMs);
}

/** Turns backend errors into something a friend can understand. */
function friendly(e: unknown): string {
  const s = String(e);
  if (/could not (reach|join)|timed out|error sending request|Connection refused|os error 10061|dns/i.test(s))
    return "Não foi possível conectar ao servidor. Verifique sua internet ou o endereço nas configurações.";
  if (/P2P connection failed/i.test(s))
    return "Não foi possível estabelecer conexão de vídeo com quem transmite (rede ou firewall bloqueou).";
  if (/could not play incoming stream|not-negotiated|no decoder|av1dec|h264dec|decodebin/i.test(s))
    return "Seu PC não conseguiu decodificar o vídeo recebido (codec ou driver de vídeo incompatível).";
  if (/invalid app key|chave de acesso/i.test(s))
    return "Chave de acesso inválida ou ausente para este servidor. Cole o convite csl1:... abaixo.";
  if (/room is full|409/i.test(s)) return "A sala está cheia.";
  if (/no H\.264 encoder/i.test(s)) return "Nenhum codificador de vídeo encontrado neste PC.";
  return s.replace(/^Error: /, "");
}

function formatCode(code: string) {
  return code.length === 6 ? `${code.slice(0, 3)}-${code.slice(3)}` : code;
}

async function persist() {
  try {
    await invoke("save_settings", { settings });
  } catch (e) {
    console.warn("could not save settings", e);
  }
}

async function run<T>(btn: HTMLButtonElement | null, fn: () => Promise<T>): Promise<T | undefined> {
  if (busy) return;
  busy = true;
  if (btn) btn.disabled = true;
  try {
    return await fn();
  } catch (e) {
    toast(friendly(e));
  } finally {
    busy = false;
    if (btn) btn.disabled = false;
  }
}

// ---- rendering

function showRoom(view: RoomView | null) {
  room = view;
  ui.welcome.hidden = !!view;
  ui.room.hidden = !view;
  ui.roomReconnecting.hidden = true;
  if (!view) {
    streaming = false;
    watchingId = null;
    renderStream({
      active: false,
      encoder: null,
      viewers: 0,
      av1Viewers: 0,
      h264Viewers: 0,
      relayed: 0,
      bitrateKbps: 0,
      targetBitrateKbps: 0,
      compensatedViewers: 0,
      width: 0,
      height: 0,
      targetFps: 0,
      encodedFps: 0,
      uptimeSecs: 0,
      totalUploadKbps: 0,
      totalBytesSent: 0,
      totalRelayBytes: 0,
      totalOverruns: 0,
      activeTiers: [],
      autoCompensate: settings.autoCompensate,
      viewerDetails: [],
      rttMs: null,
      lossPct: null,
      discordStartedLate: false,
      discordExcludedLive: false,
      error: null,
    });
    lastWatchStatus = null;
    watchHistory.length = 0;
    if (ui.statsDialog.open) ui.statsDialog.close();
    ui.watching.hidden = true;
    return;
  }
  ui.codeText.textContent = formatCode(view.code);
  renderPeople();
}

function renderPeople() {
  if (!room) return;
  const me = room.me;
  const everyone: Peer[] = [{ id: me, name: room.name, streaming }, ...room.peers];
  ui.people.replaceChildren(
    ...everyone.map((p) => {
      const li = document.createElement("li");
      li.className = "person" + (p.streaming ? " live" : "");

      const avatar = document.createElement("div");
      avatar.className = "avatar";
      avatar.textContent = (p.name.trim()[0] ?? "?").toUpperCase();

      const info = document.createElement("div");
      info.className = "grow";
      const name = document.createElement("div");
      name.className = "name";
      name.textContent = p.name;
      if (p.id === me) {
        const you = document.createElement("span");
        you.className = "you";
        you.textContent = " (você)";
        name.append(you);
      }
      info.append(name);
      li.append(avatar, info);

      if (p.streaming) {
        const badge = document.createElement("span");
        badge.className = "badge live";
        badge.textContent = "AO VIVO";
        li.append(badge);
      }
      if (p.streaming && p.id !== me) {
        const btn = document.createElement("button");
        const isWatching = watchingId === p.id;
        btn.className = "btn small " + (isWatching ? "ghost" : "primary");
        btn.textContent = isWatching ? "Assistindo" : "Assistir";
        btn.disabled = isWatching;
        btn.onclick = () => startWatching(p, btn);
        li.append(btn);
      }
      return li;
    }),
  );
  if (room.peers.length === 0) {
    const li = document.createElement("li");
    li.className = "empty";
    li.textContent = "Ninguém mais por aqui ainda. Mande o código para seus amigos!";
    ui.people.append(li);
  }
  renderQualityHint();
}

function formatHealth(rttMs: number | null, lossPct: number | null): string {
  const parts: string[] = [];
  if (rttMs !== null && rttMs > 0) parts.push(`${Math.round(rttMs)} ms`);
  if (lossPct !== null && lossPct >= 1) parts.push(`${lossPct.toFixed(0)}% perda`);
  return parts.join(" · ");
}

function fmtMbpsVal(kbps: number): string {
  return (kbps / 1000).toFixed(1).replace(".", ",");
}

function fmtBytes(bytes: number): string {
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2).replace(".", ",")} GB`;
  return `${(bytes / (1024 * 1024)).toFixed(1).replace(".", ",")} MB`;
}

function fmtDuration(secs: number): string {
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  return [h, m, s].map((n) => String(n).padStart(2, "0")).join(":");
}

function tierLabel(tier: string): string {
  if (tier === "high") return "Principal";
  if (tier === "compat_h264") return "Compat H.264";
  if (tier === "low_av1") return "Comp. AV1 720p";
  if (tier === "low_h264") return "Comp. H.264 720p";
  return tier;
}

function renderSparkline(
  svg: SVGSVGElement,
  seriesA: number[],
  seriesB: number[],
  maxAFloor: number,
  maxBFloor: number,
) {
  const W = 600;
  const H = 96;
  const pad = 6;
  const nodes: SVGElement[] = [];
  const ns = "http://www.w3.org/2000/svg";

  for (const frac of [0.25, 0.5, 0.75]) {
    const line = document.createElementNS(ns, "line");
    const y = (pad + (H - pad * 2) * frac).toFixed(1);
    line.setAttribute("x1", "0");
    line.setAttribute("x2", String(W));
    line.setAttribute("y1", y);
    line.setAttribute("y2", y);
    line.setAttribute("stroke", "rgba(255,255,255,0.06)");
    line.setAttribute("stroke-width", "1");
    nodes.push(line);
  }

  const plot = (vals: number[], floor: number, stroke: string) => {
    if (vals.length < 2) return;
    const maxVal = Math.max(floor, ...vals, 0.001);
    const pts = vals.map((v, i) => {
      const x = (i / Math.max(1, MAX_HISTORY - 1)) * (W - pad * 2) + pad + ((MAX_HISTORY - vals.length) / Math.max(1, MAX_HISTORY - 1)) * (W - pad * 2);
      const y = H - pad - Math.min(1, Math.max(0, v / maxVal)) * (H - pad * 2);
      return `${x.toFixed(1)},${y.toFixed(1)}`;
    });
    const poly = document.createElementNS(ns, "polyline");
    poly.setAttribute("fill", "none");
    poly.setAttribute("stroke", stroke);
    poly.setAttribute("stroke-width", "2");
    poly.setAttribute("stroke-linejoin", "round");
    poly.setAttribute("stroke-linecap", "round");
    poly.setAttribute("points", pts.join(" "));
    nodes.push(poly);
  };

  plot(seriesB, maxBFloor, "#3ecf8e");
  plot(seriesA, maxAFloor, "#e8384f");
  svg.replaceChildren(...nodes);
}

function summarizeSeries(vals: number[], unit: string, decimals = 1): string {
  if (!vals.length) return `0 ${unit}`;
  const min = Math.min(...vals);
  const avg = vals.reduce((a, b) => a + b, 0) / vals.length;
  const cur = vals[vals.length - 1];
  const f = (n: number) => n.toFixed(decimals).replace(".", ",");
  return `mín ${f(min)} / méd ${f(avg)} / atual ${f(cur)} ${unit}`;
}

function cell(text: string, cls?: string): HTMLTableCellElement {
  const td = document.createElement("td");
  if (cls) td.className = cls;
  td.textContent = text;
  return td;
}

function badgeCell(text: string, pillCls: string): HTMLTableCellElement {
  const td = document.createElement("td");
  const span = document.createElement("span");
  span.className = `pill ${pillCls}`;
  span.textContent = text;
  td.append(span);
  return td;
}

function renderStatsDialog() {
  if (!ui.statsDialog.open) return;
  const s = lastStreamStatus?.active ? lastStreamStatus : null;
  const w = lastWatchStatus?.active ? lastWatchStatus : null;
  ui.statsStreamSection.hidden = !s;
  ui.statsWatchSection.hidden = !w;
  if (!s && !w) {
    ui.statsDialog.close();
    return;
  }
  ui.statsModeBadge.textContent = s && w ? "AO VIVO + ASSISTINDO" : s ? "AO VIVO" : "ASSISTINDO";

  if (s) {
    const res = s.width > 0 && s.height > 0 ? `${s.width}×${s.height}` : "—";
    const fpsNow = Math.round(s.encodedFps);
    const ratio = s.targetFps > 0 ? fpsNow / s.targetFps : 1;
    ui.stVideo.textContent = `${res} · ${fpsNow} / ${s.targetFps || "—"} fps`;
    ui.stVideo.className = "kpi-val " + (ratio >= 0.92 ? "q-ok" : ratio >= 0.7 ? "q-warn" : "q-bad");
    ui.stFpsSub.textContent = s.encoder ?? "Encoder ativo";

    if (s.targetBitrateKbps > 0 && s.bitrateKbps > 0 && s.bitrateKbps < s.targetBitrateKbps) {
      ui.stEncoderRate.textContent = `${fmtMbpsVal(s.bitrateKbps)} / ${fmtMbpsVal(s.targetBitrateKbps)} Mbps`;
      ui.stEncoderRate.className = "kpi-val q-warn";
      ui.stEncoderSub.textContent = "Balanceando";
    } else {
      ui.stEncoderRate.textContent = s.bitrateKbps > 0 ? `${fmtMbpsVal(s.bitrateKbps)} Mbps` : "—";
      ui.stEncoderRate.className = "kpi-val";
      ui.stEncoderSub.textContent = s.targetBitrateKbps > 0 ? `Alvo: ${fmtMbpsVal(s.targetBitrateKbps)} Mbps` : "Automático";
    }

    ui.stUpload.textContent = `${fmtMbpsVal(s.totalUploadKbps)} Mbps`;
    ui.stUploadSub.textContent = `${fmtBytes(s.totalBytesSent)} enviados (${fmtBytes(s.totalRelayBytes)} via TURN)`;

    ui.stUptime.textContent = fmtDuration(s.uptimeSecs);
    ui.stHealthSub.textContent = `Overruns: ${s.totalOverruns} · Compensação: ${s.autoCompensate ? "Ativa" : "Off"}`;

    const tiers = s.activeTiers.length ? s.activeTiers : s.encoder ? [s.encoder] : [];
    ui.stTiers.replaceChildren(
      ...tiers.map((t) => {
        const pill = document.createElement("span");
        pill.className = "tier-pill";
        pill.textContent = t;
        return pill;
      }),
    );

    const upSeries = streamHistory.map((h) => h.uploadMbps);
    const fpsSeries = streamHistory.map((h) => h.fps);
    renderSparkline(ui.stStreamSpark, upSeries, fpsSeries, Math.max(5, (s.targetBitrateKbps || 15000) / 1000), s.targetFps || 60);
    ui.stStreamSparkMeta.textContent = `${summarizeSeries(upSeries, "Mbps")} · ${summarizeSeries(fpsSeries, "fps", 0)}`;

    if (!s.viewerDetails.length) {
      const tr = document.createElement("tr");
      const td = cell("Nenhum espectador conectado ainda.", "muted");
      td.colSpan = 9;
      tr.append(td);
      ui.stViewersBody.replaceChildren(tr);
    } else {
      ui.stViewersBody.replaceChildren(
        ...s.viewerDetails.map((v) => {
          const tr = document.createElement("tr");
          const lossCls = v.lossPct === null ? undefined : v.lossPct < 1 ? "q-ok" : v.lossPct <= 4 ? "q-warn" : "q-bad";
          const routeCell =
            v.relayed === null
              ? badgeCell("Conectando", "pill-kf")
              : v.relayed
                ? badgeCell("TURN", "pill-turn")
                : badgeCell("Direta", "pill-direct");
          const stateCell = v.waitingKeyframe
            ? badgeCell("Aguard. KF", "pill-kf")
            : v.reducedQuality
              ? badgeCell("720p Comp.", "pill-comp")
              : v.degraded
                ? badgeCell("Oscilando", "pill-warn")
                : badgeCell("Saudável", "pill-ok");
          tr.append(
            cell(v.name),
            cell(`${v.codec} · ${tierLabel(v.tier)}`),
            routeCell,
            cell(`${fmtMbpsVal(v.sendKbps)} Mbps`),
            cell(v.rttMs !== null ? `${Math.round(v.rttMs)} ms` : "—"),
            cell(v.jitterMs !== null ? `${v.jitterMs.toFixed(1).replace(".", ",")} ms` : "—"),
            cell(v.lossPct !== null ? `${v.lossPct.toFixed(1).replace(".", ",")}%` : "—", lossCls),
            cell(`${v.overrunsTotal} / ${v.nackCount ?? 0}`),
            stateCell,
          );
          return tr;
        }),
      );
    }
  }

  if (w) {
    const res = w.width > 0 && w.height > 0 ? `${w.width}×${w.height}` : "—";
    ui.wtVideo.textContent = `${res} · ${w.fps > 0 ? `${w.fps} fps` : "Conectando…"}`;
    ui.wtFpsSub.textContent = `${w.codec ?? "—"} · ${w.streamerName ?? ""}`;

    ui.wtDownload.textContent = `${fmtMbpsVal(w.downloadKbps)} Mbps`;
    ui.wtDownloadSub.textContent = `${fmtBytes(w.bytesReceived)} recebidos`;

    const rttText = w.rttMs !== null ? `${Math.round(w.rttMs)} ms` : "—";
    const jitText = w.jitterMs !== null ? `${w.jitterMs.toFixed(1).replace(".", ",")} ms` : "—";
    const lossText = w.lossPct !== null ? `${w.lossPct.toFixed(1).replace(".", ",")}%` : "0%";
    ui.wtNet.textContent = w.relayed ? "TURN (servidor)" : "Direta (P2P)";
    ui.wtNetSub.textContent = `RTT ${rttText} · Jitter ${jitText} · Perda ${lossText}`;

    ui.wtDecode.textContent = `${w.videoFrames} frames`;
    ui.wtDecodeSub.textContent = `Áudio: ${w.audioBuffers} bufs · PLI: ${w.pliCount}`;

    const fpsSeries = watchHistory.map((h) => h.fps);
    const dlSeries = watchHistory.map((h) => h.downloadMbps);
    renderSparkline(ui.wtWatchSpark, dlSeries, fpsSeries, 10, 60);
    ui.wtWatchSparkMeta.textContent = `${summarizeSeries(fpsSeries, "fps", 0)} · ${summarizeSeries(dlSeries, "Mbps")}`;
  }
}

function renderStream(s: StreamStatus) {
  const was = streaming;
  streaming = s.active;
  if (!s.active) {
    lastStreamStatus = null;
    streamHistory.length = 0;
  } else {
    if (!was) streamHistory.length = 0;
    lastStreamStatus = s;
    streamHistory.push({ uploadMbps: s.totalUploadKbps / 1000, fps: s.encodedFps });
    if (streamHistory.length > MAX_HISTORY) streamHistory.shift();
  }
  ui.streamForm.hidden = s.active;
  ui.streamLive.hidden = !s.active;
  ui.streamRelay.hidden = !(s.active && s.relayed > 0);
  ui.streamDiscordWarn.hidden = !(s.active && s.discordStartedLate);
  ui.streamDiscordOk.hidden = !(s.active && s.discordExcludedLive);
  ui.toggleStream.textContent = s.active ? "Parar transmissão" : "Transmitir";
  ui.toggleStream.classList.toggle("primary", !s.active);
  ui.toggleStream.classList.toggle("danger", s.active);
  if (s.active) {
    const v = s.viewers === 1 ? "1 espectador" : `${s.viewers} espectadores`;
    const codecs = s.av1Viewers > 0 && s.h264Viewers > 0 ? ` (${s.av1Viewers} AV1 + ${s.h264Viewers} H.264)` : "";
    const mbps =
      s.bitrateKbps > 0
        ? s.targetBitrateKbps > 0 && s.bitrateKbps < s.targetBitrateKbps
          ? ` · ${fmtMbpsVal(s.bitrateKbps)} / ${fmtMbpsVal(s.targetBitrateKbps)} Mbps (balanceando)`
          : ` · ${fmtMbpsVal(s.bitrateKbps)} Mbps`
        : "";
    const comp =
      s.compensatedViewers > 0
        ? ` · ${s.compensatedViewers} compensado${s.compensatedViewers > 1 ? "s" : ""} (720p)`
        : "";
    const health = s.viewers > 0 ? formatHealth(s.rttMs, s.lossPct) : "";
    ui.streamStats.textContent = `${v}${codecs} · ${s.encoder ?? ""}${mbps}${comp}${health ? ` · ${health}` : ""}`;
    ui.streamRelayText.textContent =
      s.relayed === 1 ? "1 espectador está recebendo pelo servidor (usa a cota do TURN)."
      : `${s.relayed} espectadores estão recebendo pelo servidor (usa a cota do TURN).`;
  }
  if (s.error) toast(`A transmissão parou: ${friendly(s.error)}`, false, 12000);
  if (was !== streaming) renderPeople();
  renderStatsDialog();
}

function renderWatch(w: WatchStatus) {
  const before = watchingId;
  watchingId = w.active ? w.streamerId : null;
  if (!w.active) {
    lastWatchStatus = null;
    watchHistory.length = 0;
  } else {
    if (before !== watchingId) watchHistory.length = 0;
    lastWatchStatus = w;
    if (w.fps > 0 || w.downloadKbps > 0) {
      watchHistory.push({ fps: w.fps, downloadMbps: w.downloadKbps / 1000 });
      if (watchHistory.length > MAX_HISTORY) watchHistory.shift();
    }
  }
  ui.watching.hidden = !w.active;
  ui.watchRelay.hidden = !(w.active && w.relayed);
  if (w.active) {
    ui.watchName.textContent = w.streamerName ?? "";
    if (w.fps > 0) {
      const parts: string[] = [];
      if (w.height > 0) parts.push(`${w.height}p`);
      parts.push(`${w.fps} fps`);
      if (w.codec) parts.push(w.codec);
      const health = formatHealth(w.rttMs, w.lossPct);
      if (health) parts.push(health);
      if (!w.relayed) parts.push("conexão direta");
      ui.watchStats.textContent = parts.join(" · ");
    } else {
      ui.watchStats.textContent = "Conectando…";
    }
  }
  if (w.ended && w.ended !== "closed") {
    if (w.ended === "ended") {
      toast("A transmissão terminou.");
    } else {
      toast(`Erro ao assistir: ${friendly(w.ended)}`, false, 12000);
    }
  }
  if (before !== watchingId) renderPeople();
  renderStatsDialog();
}

// ---- actions

function encodeInvite(url: string, key: string): string {
  const payload = key ? { s: url, k: key } : { s: url };
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return "csl1:" + btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function parseInvite(raw: string): { serverUrl: string; serverKey: string } | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (/^https?:\/\/.+/i.test(trimmed)) {
    return { serverUrl: trimmed.replace(/\/+$/, ""), serverKey: "" };
  }
  const body = trimmed.startsWith("csl1:") ? trimmed.slice(5) : trimmed;
  try {
    const b64 = body.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((body.length + 3) % 4);
    const bin = atob(b64);
    const bytes = Uint8Array.from(bin, (c) => c.charCodeAt(0));
    const parsed = JSON.parse(new TextDecoder().decode(bytes)) as { s?: unknown; k?: unknown };
    if (typeof parsed.s !== "string" || !/^https?:\/\/.+/.test(parsed.s.trim())) return null;
    return {
      serverUrl: parsed.s.trim().replace(/\/+$/, ""),
      serverKey: typeof parsed.k === "string" ? parsed.k.trim() : "",
    };
  } catch {
    return null;
  }
}

function renderServerSetup() {
  ui.serverSetup.hidden = Boolean(settings.serverUrl);
}

async function enterRoom(action: "create" | "join") {
  await ready;
  if (!settings.serverUrl) {
    renderServerSetup();
    ui.inviteInput.focus();
    toast("Cole o convite do servidor ou configure em ⚙️ Configurações.");
    return;
  }
  const name = ui.nickname.value.trim();
  if (!name) {
    ui.nickname.focus();
    toast("Escolha um apelido primeiro.");
    return;
  }
  settings.nickname = name;
  await persist();
  const btn = action === "create" ? ui.createRoom : (ui.joinForm.querySelector("button") as HTMLButtonElement);
  if (busy) return;
  busy = true;
  btn.disabled = true;
  try {
    const view = await (action === "create"
      ? invoke<RoomView>("create_room", { name })
      : invoke<RoomView>("join_room", { code: ui.roomCode.value, name }));
    showRoom(view);
  } catch (e) {
    const msg = String(e);
    if (/invalid app key|chave de acesso/i.test(msg)) {
      ui.serverSetup.hidden = false;
      ui.inviteInput.focus();
    }
    toast(friendly(e));
  } finally {
    busy = false;
    btn.disabled = false;
  }
}

async function startWatching(p: Peer, btn: HTMLButtonElement) {
  const w = await run(btn, () => invoke<WatchStatus>("watch", { peerId: p.id }));
  if (w) renderWatch(w);
}

async function toggleStream() {
  if (streaming) {
    await run(ui.toggleStream, () => invoke("stop_stream"));
    return;
  }
  const selected = ui.monitor.value;
  let monitorId: number | null = null;
  let windowHwnd: number | null = null;
  if (selected.startsWith("window:")) {
    windowHwnd = Number(selected.slice("window:".length));
  } else if (selected.startsWith("monitor:")) {
    monitorId = Number(selected.slice("monitor:".length));
  }
  if (monitorId !== null) settings.monitorId = monitorId;
  settings.quality = `${ui.resolution.value}p${ui.fps.value}`;
  settings.bitrateKbps = ui.bitrate.value === "auto" ? null : Number(ui.bitrate.value);
  await persist(); // the backend reads the audio and codec choice from saved settings
  const s = await run(ui.toggleStream, () =>
    invoke<StreamStatus>("start_stream", {
      monitorId,
      windowHwnd,
      qualityPreset: settings.quality,
      bitrateKbps: settings.bitrateKbps,
    }),
  );
  if (s) renderStream(s);
}

// ---- quality

function activeCodec(): "av1" | "h264" {
  if (settings.codec === "h264") return "h264";
  if (settings.codec === "av1") return "av1";
  return sysInfo?.av1Encoder ? "av1" : "h264";
}

/** Mirrors quality() in src-tauri/src/room.rs. */
function videoKbps(res: string, fps: string, codec: "av1" | "h264") {
  if (ui.bitrate.value !== "auto") return Number(ui.bitrate.value);
  const at60 =
    res === "720" ? (codec === "av1" ? 3800 : 4500)
    : res === "1440" ? 12000
    : codec === "av1" ? 6000 : 7000;
  return fps === "30" ? Math.round((at60 * 2) / 3) : at60;
}

function renderQualityHint() {
  const codec = activeCodec();
  const perViewerMbps = (videoKbps(ui.resolution.value, ui.fps.value, codec) + 128) / 1000;
  const tip = ui.fps.value === "30" ? "bom para vídeos e filmes" : "melhor para jogos";
  const peers = room?.peers.length ?? 0;
  if (peers >= 2) {
    const totalMbps = perViewerMbps * peers;
    const totalText = totalMbps >= 45
      ? `⚠ ~${totalMbps.toFixed(0)} Mbps de upload total (${peers} na sala)`
      : `~${totalMbps.toFixed(0)} Mbps total (${peers} na sala)`;
    ui.qualityHint.textContent = `~${perViewerMbps.toFixed(1).replace(".", ",")} Mbps/espectador · ${codec.toUpperCase()} · ${totalText}`;
  } else {
    ui.qualityHint.textContent = `~${perViewerMbps.toFixed(1).replace(".", ",")} Mbps de upload por espectador · ${codec.toUpperCase()} · ${tip}`;
  }
}
function renderEncoderInfo() {
  if (!sysInfo) return;
  const codec = activeCodec();
  const enc = codec === "av1" ? sysInfo.av1Encoder : sysInfo.h264Encoder;
  const hw = codec === "av1" ? Boolean(sysInfo.av1Encoder) : sysInfo.h264Hardware;
  ui.encoderInfo.textContent = enc
    ? `Codificação: ${enc}${hw ? " (placa de vídeo, não pesa no jogo)" : " (processador)"}`
    : "Nenhum codificador de vídeo encontrado.";
}
ui.resolution.onchange = renderQualityHint;
ui.fps.onchange = renderQualityHint;
ui.bitrate.onchange = renderQualityHint;

// ---- audio source settings

let audioInfo: AudioSources | null = null;

function exeLabel(exe: string) {
  const app = audioInfo?.apps.find((a) => a.exe.toLowerCase() === exe.toLowerCase());
  if (/^discord/i.test(exe)) return "Discord (vozes da call)";
  return app ? app.title : exe.replace(/\.exe$/i, "");
}

function renderAudioSummary() {
  const m = settings.audioMode;
  ui.audioSummary.textContent =
    m === "none" ? "desligado"
    : m === "all" ? "PC inteiro"
    : m === "app" ? `só ${exeLabel(settings.audioApp)}`
    : `PC inteiro, menos ${/^discord/i.test(settings.audioExclude) ? "o Discord" : exeLabel(settings.audioExclude)}`;
}

function option(value: string, text: string) {
  const o = document.createElement("option");
  o.value = value;
  o.textContent = text;
  return o;
}

function selectMode(mode: Settings["audioMode"]) {
  const r = document.querySelector<HTMLInputElement>(`input[name="audio-mode"][value="${mode}"]`);
  if (r) r.checked = true;
  syncAudioInputs();
}

function syncAudioInputs() {
  const mode = document.querySelector<HTMLInputElement>('input[name="audio-mode"]:checked')?.value;
  ui.audioExclude.disabled = mode !== "all-except";
  ui.audioApp.disabled = mode !== "app";
}

async function loadAudioSources() {
  try {
    audioInfo = await invoke<AudioSources>("audio_sources");
  } catch (e) {
    toast(friendly(e));
    return;
  }
  const apps = audioInfo.apps.map((a) => option(a.exe, `${a.title}  (${a.exe})`));
  // "Exclude" always offers Discord first, even when it is closed right now.
  ui.audioExclude.replaceChildren(option("Discord.exe", "Discord (vozes da call)"), ...apps.map((o) => o.cloneNode(true) as HTMLOptionElement));
  ui.audioApp.replaceChildren(...apps);
  // Keep saved picks selectable even if that program is closed right now.
  for (const [sel, exe] of [[ui.audioExclude, settings.audioExclude], [ui.audioApp, settings.audioApp]] as const) {
    if (exe && ![...sel.options].some((o) => o.value.toLowerCase() === exe.toLowerCase())) {
      sel.append(option(exe, `${exe.replace(/\.exe$/i, "")} (fechado agora)`));
    }
    const match = [...sel.options].find((o) => o.value.toLowerCase() === exe.toLowerCase());
    if (match) sel.value = match.value;
  }
  if (!ui.audioApp.options.length) ui.audioApp.append(option("", "nenhum programa aberto"));
  const perApp = document.querySelectorAll<HTMLInputElement>('input[name="audio-mode"][value="all-except"], input[name="audio-mode"][value="app"]');
  perApp.forEach((r) => (r.disabled = !audioInfo!.supported));
  ui.audioHelp.textContent = audioInfo.supported
    ? "Tirar o Discord evita que seus amigos ouçam a própria voz de volta. Para jogos, \"Só um programa\" deixa só o som do jogo."
    : "Seu Windows não permite escolher programas (precisa do Windows 11 ou Windows 10 atualizado). Será transmitido o PC inteiro.";
  syncAudioInputs();
}

// ---- wiring

ui.createRoom.onclick = () => enterRoom("create");
ui.joinForm.onsubmit = (e) => {
  e.preventDefault();
  enterRoom("join");
};
ui.roomCode.oninput = () => {
  const raw = ui.roomCode.value.toUpperCase().replace(/[^A-Z0-9]/g, "").slice(0, 6);
  ui.roomCode.value = raw.length > 3 ? `${raw.slice(0, 3)}-${raw.slice(3)}` : raw;
};
ui.copyCode.onclick = async () => {
  if (!room) return;
  try {
    await navigator.clipboard.writeText(formatCode(room.code));
    toast("Código copiado! Cole no Discord para seus amigos.", true);
  } catch {
    toast(`Código: ${formatCode(room.code)}`);
  }
};
function renderWatchVolume() {
  const pct = Math.round(settings.watchVolume * 100);
  ui.watchVolume.value = String(pct);
  ui.watchVolumeLabel.textContent = settings.watchMuted ? "Mudo" : `${pct}%`;
  ui.watchMute.textContent = settings.watchMuted ? "Ativar som" : "Mudo";
}

let volTimer: number | undefined;
function pushWatchVolume(immediate = false) {
  renderWatchVolume();
  clearTimeout(volTimer);
  const send = () =>
    void invoke("set_watch_volume", { volume: settings.watchVolume, muted: settings.watchMuted }).catch((e) =>
      console.warn("set_watch_volume failed", e),
    );
  if (immediate) send();
  else volTimer = window.setTimeout(send, 120);
}

ui.watchVolume.oninput = () => {
  settings.watchVolume = Number(ui.watchVolume.value) / 100;
  if (settings.watchVolume > 0 && settings.watchMuted) settings.watchMuted = false;
  pushWatchVolume(false);
};
ui.watchVolume.onchange = () => pushWatchVolume(true);
ui.watchMute.onclick = () => {
  settings.watchMuted = !settings.watchMuted;
  pushWatchVolume(true);
};

async function refreshCaptureSources() {
  sysInfo = await invoke<SystemInfo>("system_info");
  const prev = ui.monitor.value;
  const groups: HTMLOptGroupElement[] = [];

  const monGroup = document.createElement("optgroup");
  monGroup.label = "Telas inteiras";
  for (const [i, m] of sysInfo.monitors.entries()) {
    monGroup.append(
      option(`monitor:${m.id}`, `Tela ${i + 1}: ${m.name} (${m.width}×${m.height})${m.primary ? " · principal" : ""}`),
    );
  }
  groups.push(monGroup);

  if (sysInfo.windows.length > 0) {
    const winGroup = document.createElement("optgroup");
    winGroup.label = "Janelas";
    for (const w of sysInfo.windows) {
      const label = w.title.length > 48 ? `${w.title.slice(0, 47)}…` : w.title;
      winGroup.append(option(`window:${w.hwnd}`, `${label} (${w.exe.replace(/\.exe$/i, "")})`));
    }
    groups.push(winGroup);
  }

  ui.monitor.replaceChildren(...groups);
  if (prev && [...ui.monitor.options].some((o) => o.value === prev)) {
    ui.monitor.value = prev;
  } else if (settings.monitorId && sysInfo.monitors.some((m) => m.id === settings.monitorId)) {
    ui.monitor.value = `monitor:${settings.monitorId}`;
  }
  renderEncoderInfo();
  renderQualityHint();
}

async function checkForUpdate(manual = false) {
  try {
    const update = await check({ timeout: 10000 });
    if (!update) {
      if (manual) toast("Você já está na versão mais recente.", true);
      return;
    }
    if (!manual && settings.skipVersion && update.version === settings.skipVersion) {
      return;
    }
    pendingUpdate = update;
    ui.updateTitle.textContent = `Nova versão v${update.version} disponível`;
    ui.updateSubtitle.textContent = update.body?.split("\n")[0]?.trim() || "Clique para baixar e atualizar automaticamente.";
    ui.updateBanner.hidden = false;
    if (manual && ui.settingsDialog.open) ui.settingsDialog.close("cancel");
  } catch (e) {
    if (manual) toast(`Não foi possível verificar atualizações: ${friendly(e)}`);
  }
}

ui.installUpdate.onclick = async () => {
  if (!pendingUpdate) return;
  ui.installUpdate.disabled = true;
  let downloaded = 0;
  let total = 0;
  try {
    if (settings.skipVersion) {
      settings.skipVersion = null;
      await persist();
    }
    await pendingUpdate.downloadAndInstall((ev) => {
      if (ev.event === "Started") {
        total = ev.data.contentLength ?? 0;
        ui.updateSubtitle.textContent = "Baixando atualização…";
      } else if (ev.event === "Progress") {
        downloaded += ev.data.chunkLength;
        if (total > 0) {
          const pct = Math.min(100, Math.round((downloaded / total) * 100));
          ui.updateSubtitle.textContent = `Baixando… ${pct}%`;
        }
      } else if (ev.event === "Finished") {
        ui.updateSubtitle.textContent = "Instalando… o app será reiniciado.";
      }
    });
    await invoke("leave_room").catch(() => {});
    await relaunch();
  } catch (e) {
    ui.installUpdate.disabled = false;
    toast(`Falha ao atualizar: ${friendly(e)}`);
  }
};

ui.applyInvite.onclick = async () => {
  await ready;
  const parsed = parseInvite(ui.inviteInput.value);
  if (!parsed) {
    ui.inviteInput.focus();
    toast("Convite inválido. Cole o código csl1:... ou um endereço http(s)://");
    return;
  }
  settings.serverUrl = parsed.serverUrl;
  settings.serverKey = parsed.serverKey;
  ui.inviteInput.value = "";
  renderServerSetup();
  await persist();
  toast("Servidor configurado!", true);
  (settings.nickname ? ui.roomCode : ui.nickname).focus();
};
ui.setupManual.onclick = () => void openSettings();

ui.refreshSources.onclick = () => void refreshCaptureSources().catch((e) => toast(friendly(e)));
ui.checkUpdate.onclick = () => void checkForUpdate(true);

interface ReleaseOption {
  tag: string;
  version: string;
  publishedAt: string;
}

ui.toggleRollback.onclick = async () => {
  const opening = ui.rollbackBox.hidden;
  ui.rollbackBox.hidden = !opening;
  if (!opening) return;
  ui.rollbackVersion.disabled = false;
  ui.rollbackVersion.replaceChildren(option("", "Carregando versões…"));
  ui.installRollback.disabled = true;
  ui.rollbackStatus.textContent = "Consultando versões anteriores no GitHub…";
  try {
    const releases = await invoke<ReleaseOption[]>("list_previous_releases");
    if (!releases.length) {
      ui.rollbackVersion.replaceChildren(option("", "Nenhuma versão anterior encontrada"));
      ui.rollbackStatus.textContent = "Nenhuma versão anterior compatível disponível.";
      return;
    }
    ui.rollbackVersion.replaceChildren(...releases.map((r) => option(r.tag, `v${r.version}`)));
    ui.installRollback.disabled = false;
    ui.rollbackStatus.textContent = "Baixa e valida a assinatura oficial do GitHub antes de instalar.";
  } catch (e) {
    ui.rollbackVersion.replaceChildren(option("", "Erro ao carregar"));
    ui.rollbackStatus.textContent = friendly(e);
  }
};

ui.installRollback.onclick = async () => {
  const tag = ui.rollbackVersion.value;
  if (!tag) return;
  ui.installRollback.disabled = true;
  ui.rollbackVersion.disabled = true;
  ui.rollbackStatus.textContent = `Baixando ${tag}…`;
  try {
    await invoke("install_release", { tag });
  } catch (e) {
    ui.installRollback.disabled = false;
    ui.rollbackVersion.disabled = false;
    ui.rollbackStatus.textContent = friendly(e);
  }
};

void listen<{ stage: string; pct: number | null }>("rollback-progress", (e) => {
  if (e.payload.stage === "installing") {
    ui.rollbackStatus.textContent = "Instalando versão anterior… o app será reiniciado.";
  } else if (e.payload.pct !== null) {
    ui.rollbackStatus.textContent = `Baixando versão anterior… ${e.payload.pct}%`;
  }
});

ui.leave.onclick = async () => {
  await invoke("leave_room").catch((e) => toast(friendly(e)));
  showRoom(null);
};
ui.toggleStream.onclick = toggleStream;
ui.stopWatch.onclick = () => invoke("stop_watch").catch((e) => toast(friendly(e)));
$("fullscreen").onclick = () => invoke("toggle_fullscreen").catch((e) => toast(friendly(e)));
function openStatsDialog() {
  if (!lastStreamStatus?.active && !lastWatchStatus?.active) return;
  if (!ui.statsDialog.open) ui.statsDialog.showModal();
  renderStatsDialog();
}
ui.openStreamStats.onclick = openStatsDialog;
ui.openWatchStats.onclick = openStatsDialog;
ui.closeStats.onclick = () => ui.statsDialog.close();
ui.copyStats.onclick = async () => {
  const lines: string[] = [`Crimson ScreenLive — Diagnóstico`];
  const s = lastStreamStatus?.active ? lastStreamStatus : null;
  const w = lastWatchStatus?.active ? lastWatchStatus : null;
  if (s) {
    lines.push(
      `[Transmissão] ${s.width}x${s.height} @ ${Math.round(s.encodedFps)}/${s.targetFps} fps · ${s.encoder ?? "-"}`,
      `Bitrate: ${fmtMbpsVal(s.bitrateKbps)} / ${fmtMbpsVal(s.targetBitrateKbps)} Mbps · Upload real: ${fmtMbpsVal(s.totalUploadKbps)} Mbps`,
      `Enviado: ${fmtBytes(s.totalBytesSent)} (TURN: ${fmtBytes(s.totalRelayBytes)}) · Uptime: ${fmtDuration(s.uptimeSecs)} · Overruns: ${s.totalOverruns} · Compensação: ${s.autoCompensate ? "Ativa" : "Off"}`,
      `Tiers: ${s.activeTiers.join(", ") || "-"}`,
      `Espectadores (${s.viewers}):`,
      ...s.viewerDetails.map(
        (v) =>
          `  - ${v.name}: ${v.codec}/${tierLabel(v.tier)} · ${v.relayed ? "TURN" : v.relayed === false ? "Direta" : "Conectando"} · ${fmtMbpsVal(v.sendKbps)} Mbps · RTT ${v.rttMs !== null ? Math.round(v.rttMs) + "ms" : "-"} · Jitter ${v.jitterMs !== null ? v.jitterMs.toFixed(1) + "ms" : "-"} · Perda ${v.lossPct !== null ? v.lossPct.toFixed(1) + "%" : "-"} · Overruns ${v.overrunsTotal} · NACK ${v.nackCount ?? 0}${v.reducedQuality ? " [720p Comp.]" : v.degraded ? " [Oscilando]" : ""}`,
      ),
    );
  }
  if (w) {
    lines.push(
      `[Assistindo] ${w.streamerName ?? "-"} · ${w.width}x${w.height} @ ${w.fps} fps · ${w.codec ?? "-"} · ${w.relayed ? "TURN" : "Direta"}`,
      `Download: ${fmtMbpsVal(w.downloadKbps)} Mbps (${fmtBytes(w.bytesReceived)}) · RTT ${w.rttMs !== null ? Math.round(w.rttMs) + "ms" : "-"} · Jitter ${w.jitterMs !== null ? w.jitterMs.toFixed(1) + "ms" : "-"} · Perda ${w.lossPct !== null ? w.lossPct.toFixed(1) + "%" : "0%"} · Frames ${w.videoFrames} · Áudio ${w.audioBuffers} · PLI ${w.pliCount}`,
    );
  }
  try {
    await navigator.clipboard.writeText(lines.join("\n"));
    toast("Diagnóstico copiado!", true);
  } catch {
    toast("Não foi possível copiar o diagnóstico.");
  }
};
async function openSettings() {
  await ready;
  ui.settingsError.hidden = true;
  ui.settingsOk.hidden = true;
  ui.rollbackBox.hidden = true;
  ui.installRollback.disabled = false;
  ui.rollbackVersion.disabled = false;
  ui.rollbackVersion.replaceChildren();
  ui.rollbackStatus.textContent = "Baixa e valida a assinatura oficial do GitHub antes de instalar.";
  ui.autoCompensate.checked = settings.autoCompensate;
  ui.serverUrl.value = settings.serverUrl;
  ui.serverKey.value = settings.serverKey;
  ui.shortcutMute.value = settings.shortcutMute;
  ui.shortcutStop.value = settings.shortcutStop;
  ui.serverKey.type = "password";
  ui.toggleKey.textContent = "mostrar";
  const radio = document.querySelector<HTMLInputElement>(`input[name="audio-mode"][value="${settings.audioMode}"]`);
  if (radio) radio.checked = true;
  const av1Radio = document.querySelector<HTMLInputElement>('input[name="video-codec"][value="av1"]');
  if (av1Radio) av1Radio.disabled = !sysInfo?.av1Encoder;
  const codec = settings.codec === "av1" && !sysInfo?.av1Encoder ? "auto" : settings.codec;
  const codecRadio = document.querySelector<HTMLInputElement>(`input[name="video-codec"][value="${codec}"]`);
  if (codecRadio) codecRadio.checked = true;
  ui.codecHelp.textContent = sysInfo?.av1Encoder
    ? `Neste PC: ${sysInfo.av1Encoder} disponível. No modo Automático, espectadores sem AV1 recebem H.264 automaticamente.`
    : "Neste PC não há codificador AV1 por hardware; o modo Automático usará H.264.";
  void loadAudioSources();
  void loadTurnUsage();
  ui.settingsDialog.showModal();
}

async function loadTurnUsage() {
  if (!settings.serverUrl) {
    ui.turnUsageBox.hidden = true;
    return;
  }
  try {
    const u = await invoke<TurnUsageInfo>("turn_usage");
    const pct = u.capGb > 0 ? Math.min(100, Math.round((u.usedGb / u.capGb) * 100)) : 0;
    ui.turnUsageLabel.textContent = `Cota TURN (${u.month})`;
    ui.turnUsageValue.textContent = u.turnCapped
      ? `${u.usedGb.toFixed(1).replace(".", ",")} / ${u.capGb} GB (teto atingido)`
      : `${u.usedGb.toFixed(1).replace(".", ",")} / ${u.capGb} GB (${pct}%)`;
    ui.turnUsageBar.style.width = `${pct}%`;
    ui.turnUsageBar.classList.toggle("warn", pct >= 70 && !u.turnCapped);
    ui.turnUsageBar.classList.toggle("full", u.turnCapped);
    ui.turnUsageBox.hidden = false;
  } catch {
    ui.turnUsageBox.hidden = true;
  }
}
ui.openSettings.onclick = () => void openSettings();
ui.changeAudio.onclick = () => void openSettings();
ui.refreshApps.onclick = () => void loadAudioSources();
ui.toggleKey.onclick = () => {
  const show = ui.serverKey.type === "password";
  ui.serverKey.type = show ? "text" : "password";
  ui.toggleKey.textContent = show ? "ocultar" : "mostrar";
};
ui.pasteInvite.onclick = async () => {
  ui.settingsError.hidden = true;
  ui.settingsOk.hidden = true;
  try {
    const text = await navigator.clipboard.readText();
    const parsed = parseInvite(text);
    if (!parsed) {
      ui.settingsError.textContent = "A área de transferência não contém um convite válido (csl1:...).";
      ui.settingsError.hidden = false;
      return;
    }
    ui.serverUrl.value = parsed.serverUrl;
    if (parsed.serverKey) {
      ui.serverKey.value = parsed.serverKey;
      ui.settingsOk.textContent = "Convite aplicado (servidor + chave). Clique em Salvar para confirmar.";
      ui.settingsOk.hidden = false;
    } else {
      ui.settingsError.textContent = "Você colou apenas a URL (sem chave de acesso). Se o servidor exigir chave, copie o código csl1:... completo.";
      ui.settingsError.hidden = false;
    }
  } catch {
    ui.settingsError.textContent = "Não foi possível ler a área de transferência.";
    ui.settingsError.hidden = false;
  }
};
ui.copyInvite.onclick = async () => {
  const url = ui.serverUrl.value.trim().replace(/\/+$/, "");
  if (!/^https?:\/\/.+/.test(url)) {
    ui.settingsError.textContent = "Preencha um endereço de servidor válido antes de copiar o convite.";
    ui.settingsError.hidden = false;
    return;
  }
  ui.settingsError.hidden = true;
  const token = encodeInvite(url, ui.serverKey.value.trim());
  try {
    await navigator.clipboard.writeText(token);
    toast("Convite copiado! Mande no privado para seus amigos.", true);
  } catch {
    ui.settingsError.textContent = `Convite: ${token}`;
    ui.settingsError.hidden = false;
  }
};
document.querySelectorAll<HTMLInputElement>('input[name="audio-mode"]').forEach((r) => (r.onchange = syncAudioInputs));
ui.audioApp.onchange = () => selectMode("app");
ui.audioExclude.onchange = () => selectMode("all-except");
ui.settingsForm.addEventListener("submit", (e) => {
  const submitter = e.submitter as HTMLButtonElement | null;
  if (submitter && submitter.value !== "save") return;
  const url = ui.serverUrl.value.trim().replace(/\/+$/, "");
  if (url && !/^https?:\/\/.+/.test(url)) {
    e.preventDefault();
    ui.settingsError.textContent = "O endereço do servidor precisa começar com http:// ou https://";
    ui.settingsError.hidden = false;
    return;
  }
  const mode = (document.querySelector<HTMLInputElement>('input[name="audio-mode"]:checked')?.value ??
    settings.audioMode) as Settings["audioMode"];
  if (mode === "app" && !ui.audioApp.value) {
    e.preventDefault();
    ui.settingsError.textContent = "Escolha um programa para usar \"Só um programa\".";
    ui.settingsError.hidden = false;
    return;
  }
  const codec = (document.querySelector<HTMLInputElement>('input[name="video-codec"]:checked')?.value ??
    settings.codec) as Settings["codec"];
  e.preventDefault();
  ui.settingsError.hidden = true;
  const next: Settings = {
    ...settings,
    autoCompensate: ui.autoCompensate.checked,
    serverUrl: url,
    serverKey: ui.serverKey.value.trim(),
    shortcutMute: ui.shortcutMute.value.trim(),
    shortcutStop: ui.shortcutStop.value.trim(),
    audioMode: mode,
    codec,
    audioExclude: ui.audioExclude.value || settings.audioExclude,
    audioApp: ui.audioApp.value || settings.audioApp,
  };
  void invoke("save_settings", { settings: next })
    .then(() => {
      settings = next;
      renderServerSetup();
      renderAudioSummary();
      renderEncoderInfo();
      renderQualityHint();
      ui.settingsDialog.close("save");
      toast("Configurações salvas.", true);
    })
    .catch((err) => {
      ui.settingsError.textContent = friendly(err);
      ui.settingsError.hidden = false;
    });
});

void listen<RoomView>("room-updated", (e) => {
  if (room) {
    room = e.payload;
    renderPeople();
  }
});
void listen<{ attempt: number; maxAttempts: number }>("room-reconnecting", (e) => {
  ui.roomReconnectingText.textContent = `Conexão oscilou — reconectando à sala (${e.payload.attempt}/${e.payload.maxAttempts})…`;
  ui.roomReconnecting.hidden = false;
});
void listen("room-reconnected", () => {
  ui.roomReconnecting.hidden = true;
  toast("Reconectado à sala!", true);
});
void listen<{ reason: string }>("room-closed", (e) => {
  showRoom(null);
  toast(`Você saiu da sala: ${e.payload.reason}`);
});
void listen<StreamStatus>("stream-status", (e) => renderStream(e.payload));
void listen<WatchStatus>("watch-status", (e) => renderWatch(e.payload));
void listen<{ volume: number; muted: boolean }>("watch-volume-changed", (e) => {
  settings.watchVolume = e.payload.volume;
  settings.watchMuted = e.payload.muted;
  renderWatchVolume();
});

async function init() {
  settings = await invoke<Settings>("get_settings");
  ui.nickname.value = settings.nickname;
  const [res, fps] = (settings.quality || "1080p60").split("p");
  ui.resolution.value = ["720", "1080", "1440"].includes(res) ? res : "1080";
  ui.fps.value = fps === "30" ? "30" : "60";
  if (settings.bitrateKbps && [...ui.bitrate.options].some((o) => Number(o.value) === settings.bitrateKbps)) {
    ui.bitrate.value = String(settings.bitrateKbps);
  } else {
    ui.bitrate.value = "auto";
  }
  renderServerSetup();
  renderQualityHint();
  renderAudioSummary();
  renderWatchVolume();
  ui.appVersion.textContent = `v${await getVersion()}`;

  await refreshCaptureSources();

  (!settings.serverUrl ? ui.inviteInput : settings.nickname ? ui.roomCode : ui.nickname).focus();
  void checkForUpdate(false);
}

const ready = init().catch((e) => toast(friendly(e)));
