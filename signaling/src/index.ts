/**
 * Crimson ScreenLive — signaling server.
 *
 * Routes:
 *   GET /health                         -> "ok"
 *   POST /rooms                         -> { code } (random room code)
 *   GET /ice                            -> { iceServers } (public STUN only; TURN comes in "welcome")
 *   GET /usage                          -> { month, usedGb, capGb, turnCapped } (estimated TURN usage)
 *   GET /rooms/:code/ws?name=<nick>     -> WebSocket upgrade into the room
 *
 * POST /rooms and the WebSocket require the app key in the "x-screenlive-key"
 * header (its SHA-256 must be in APP_KEY_SHA256) unless REQUIRE_APP_KEY="false".
 * TURN credentials are only handed to authenticated room members.
 *
 * Room protocol (JSON text frames):
 *   server -> client
 *     { type: "welcome", id, peers: Peer[], iceServers, turnCapped }
 *     { type: "peer-joined", peer: Peer }
 *     { type: "peer-left", id }
 *     { type: "peer-updated", peer: Peer }
 *     { type: "signal", from, payload }
 *     { type: "error", message }
 *     { type: "pong" }
 *   client -> server
 *     { type: "signal", to, payload }      // SDP / ICE, relayed as-is
 *     { type: "stream", streaming: bool }  // announce start/stop of a stream
 *     { type: "turn-usage", bytes: number } // bytes the client sent through TURN (for the cap)
 *     { type: "ping" }
 */

export interface Env {
  ROOMS: DurableObjectNamespace;
  USAGE: DurableObjectNamespace;
  /** Comma-separated SHA-256 hex digests of accepted app keys. */
  APP_KEY_SHA256?: string;
  REQUIRE_APP_KEY?: string;
  /** Lifetime of issued TURN credentials; must outlast a streaming session. */
  TURN_TTL_SECONDS?: string;
  /** Stop handing out TURN credentials past this many GB per month (UTC). */
  TURN_MONTHLY_CAP_GB?: string;
  TURN_KEY_ID?: string;
  TURN_KEY_API_TOKEN?: string;
}

export interface Peer {
  id: string;
  name: string;
  streaming: boolean;
}

const MAX_PEERS = 10;
const MAX_MESSAGE_BYTES = 64 * 1024;
const CODE_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"; // no 0/O/1/I
const CODE_RE = /^[A-HJ-NP-Z2-9]{6}$/;
/** Client-reported RTP bytes exclude UDP/SRTP/TURN headers; pad the estimate. */
const OVERHEAD = 1.1;
/** One report covers ~15 s of up to 9 viewers at >=20 Mbps; cap per-report delta. */
const MAX_REPORT_BYTES = 600_000_000;
const MIN_REPORT_INTERVAL_MS = 2000;
const STALE_PEER_MS = 65_000;
const GB = 1024 ** 3;

export function limits() {
  return { MAX_PEERS, MAX_REPORT_BYTES, MIN_REPORT_INTERVAL_MS, STALE_PEER_MS };
}
const PUBLIC_STUN = [{ urls: ["stun:stun.cloudflare.com:3478", "stun:stun.l.google.com:19302"] }];

const CORS = {
  "access-control-allow-origin": "*",
  "access-control-allow-methods": "GET, POST, OPTIONS",
  "access-control-allow-headers": "content-type, x-screenlive-key",
};

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...CORS },
  });
}

function randomString(len: number): string {
  const bytes = crypto.getRandomValues(new Uint8Array(len));
  let out = "";
  for (const b of bytes) out += CODE_ALPHABET[b % CODE_ALPHABET.length];
  return out;
}

/** Normalizes user-typed codes like "kx7-p2q" -> "KX7P2Q". */
export function normalizeCode(raw: string): string | null {
  let decoded: string;
  try {
    decoded = decodeURIComponent(raw);
  } catch {
    return null;
  }
  const code = decoded.toUpperCase().replace(/[\s-]/g, "");
  return CODE_RE.test(code) ? code : null;
}

function cleanName(raw: string | null): string | null {
  const name = (raw ?? "").trim().replace(/\s+/g, " ").slice(0, 32);
  return name.length > 0 ? name : null;
}

async function sha256Hex(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

/** True if the request carries an accepted app key (or keys aren't required). */
async function authorized(request: Request, env: Env): Promise<boolean> {
  if (env.REQUIRE_APP_KEY === "false") return true;
  const key = request.headers.get("x-screenlive-key");
  const accepted = (env.APP_KEY_SHA256 ?? "").split(",").map((h) => h.trim().toLowerCase()).filter(Boolean);
  if (!key || accepted.length === 0) return false;
  return accepted.includes(await sha256Hex(key.trim()));
}

function ttlSeconds(env: Env): number {
  const n = Number(env.TURN_TTL_SECONDS ?? "21600");
  return Number.isFinite(n) && n >= 300 ? Math.floor(n) : 21600;
}

/** ICE config for a room member: STUN, plus TURN while under the monthly cap. */
async function memberIce(env: Env): Promise<{ iceServers: unknown[]; turnCapped: boolean }> {
  const { bytes } = await usage(env);
  const turnCapped = (bytes * OVERHEAD) / GB >= capGb(env);
  if (turnCapped) console.warn("monthly TURN cap reached; handing out STUN only");
  return { iceServers: turnCapped ? PUBLIC_STUN : await iceServers(env), turnCapped };
}

function capGb(env: Env): number {
  const n = Number(env.TURN_MONTHLY_CAP_GB ?? "800");
  return Number.isFinite(n) && n > 0 ? n : 800;
}

function usageStub(env: Env): DurableObjectStub {
  return env.USAGE.get(env.USAGE.idFromName("global"));
}

async function usage(env: Env): Promise<{ month: string; bytes: number }> {
  const res = await usageStub(env).fetch("https://usage/current");
  return res.json();
}

async function iceServers(env: Env): Promise<unknown[]> {
  if (!env.TURN_KEY_ID || !env.TURN_KEY_API_TOKEN) return PUBLIC_STUN;
  const base = `https://rtc.live.cloudflare.com/v1/turn/keys/${env.TURN_KEY_ID.trim()}/credentials`;
  try {
    // Newer endpoint first, then the original one.
    for (const path of ["generate-ice-servers", "generate"]) {
      const res = await fetch(`${base}/${path}`, {
        method: "POST",
        headers: {
          authorization: `Bearer ${env.TURN_KEY_API_TOKEN.trim()}`,
          "content-type": "application/json",
        },
        body: JSON.stringify({ ttl: ttlSeconds(env) }),
      });
      if (!res.ok) {
        console.error(`TURN API ${path}: HTTP ${res.status}`);
        continue;
      }
      const data = (await res.json()) as { iceServers: unknown };
      const servers = Array.isArray(data.iceServers) ? data.iceServers : [data.iceServers];
      return [...PUBLIC_STUN, ...servers];
    }
    // Shape only (never the values) to diagnose swapped/mistyped secrets.
    const shape = (s: string) => `${s.trim().length} chars, ${/^[0-9a-f]+$/i.test(s.trim()) ? "hex" : "non-hex"}`;
    console.error(`TURN secrets: KEY_ID ${shape(env.TURN_KEY_ID)}; API_TOKEN ${shape(env.TURN_KEY_API_TOKEN)}`);
    throw new Error("all TURN endpoints failed");
  } catch (err) {
    console.error("TURN credentials failed, falling back to STUN:", err);
    return PUBLIC_STUN;
  }
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const parts = url.pathname.split("/").filter(Boolean);

    if (request.method === "OPTIONS") return new Response(null, { headers: CORS });

    if (url.pathname === "/health") return new Response("ok", { headers: CORS });

    if (url.pathname === "/rooms" && request.method === "POST") {
      if (!(await authorized(request, env))) return json({ error: "invalid app key" }, 401);
      return json({ code: randomString(6) });
    }

    if (url.pathname === "/ice" && request.method === "GET") {
      return json({ iceServers: PUBLIC_STUN });
    }

    if (url.pathname === "/usage" && request.method === "GET") {
      if (!(await authorized(request, env))) return json({ error: "invalid app key" }, 401);
      const { month, bytes } = await usage(env);
      const exactGb = (bytes * OVERHEAD) / GB;
      return json({
        month,
        bytes: Math.round(bytes * OVERHEAD),
        usedGb: Math.round(exactGb * 1000) / 1000,
        capGb: capGb(env),
        turnCapped: exactGb >= capGb(env),
      });
    }

    if (parts.length === 3 && parts[0] === "rooms" && parts[2] === "ws") {
      if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
        return json({ error: "expected websocket upgrade" }, 426);
      }
      const code = normalizeCode(parts[1]);
      if (!code) return json({ error: "invalid room code" }, 400);
      if (!cleanName(url.searchParams.get("name"))) return json({ error: "missing name" }, 400);
      if (!(await authorized(request, env))) return json({ error: "invalid app key" }, 401);
      const stub = env.ROOMS.get(env.ROOMS.idFromName(code));
      return stub.fetch(request);
    }

    return json({ error: "not found" }, 404);
  },
};

/**
 * One Durable Object per room. Uses the WebSocket Hibernation API so an idle
 * room costs nothing; per-socket state lives in the socket attachment.
 */
interface SocketState extends Peer {
  lastTurnReportAt?: number;
  lastSeenAt?: number;
  clientIp?: string;
}

function publicPeer(p: SocketState): Peer {
  return { id: p.id, name: p.name, streaming: p.streaming };
}

export class Room {
  private readonly ctx: DurableObjectState;
  private readonly env: Env;

  constructor(ctx: DurableObjectState, env: Env) {
    this.ctx = ctx;
    this.env = env;
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const name = cleanName(url.searchParams.get("name"));
    if (!name) return json({ error: "missing name" }, 400);

    const clientIp = request.headers.get("cf-connecting-ip")?.trim() || undefined;
    const reconnect = { nameLower: name.toLowerCase(), clientIp };
    this.pruneSockets(Date.now(), reconnect);

    if (this.activeSockets().length >= MAX_PEERS) return json({ error: "room is full" }, 409);

    // Fetch ICE/TURN credentials before accepting the WebSocket so no room
    // broadcasts can interleave ahead of "welcome".
    const ice = await memberIce(this.env);
    const now = Date.now();
    this.pruneSockets(now, reconnect);
    const sockets = this.activeSockets();
    if (sockets.length >= MAX_PEERS) return json({ error: "room is full" }, 409);

    const pair = new WebSocketPair();
    const [client, server] = [pair[0], pair[1]];
    const state: SocketState = { id: randomString(10), name, streaming: false, lastSeenAt: now, clientIp };
    const peer = publicPeer(state);
    const others = sockets
      .map((ws) => ws.deserializeAttachment() as SocketState | null)
      .filter((p): p is SocketState => p !== null)
      .map(publicPeer);

    this.ctx.acceptWebSocket(server);
    server.serializeAttachment(state);

    if (!this.sendJson(server, { type: "welcome", id: peer.id, peers: others, ...ice })) {
      this.leave(server);
      this.closeSilently(server, 1011, "send failed");
      return new Response(null, { status: 101, webSocket: client });
    }
    this.broadcast({ type: "peer-joined", peer }, peer.id);

    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, raw: string | ArrayBuffer): Promise<void> {
    const me = ws.deserializeAttachment() as SocketState | null;
    if (!me) return;
    const size = typeof raw === "string" ? raw.length : raw.byteLength;
    if (typeof raw !== "string" || size > MAX_MESSAGE_BYTES) {
      return this.sendError(ws, "message must be JSON text under 64KB");
    }

    let msg: { type?: string; to?: string; payload?: unknown; streaming?: unknown; bytes?: unknown };
    try {
      msg = JSON.parse(raw);
    } catch {
      return this.sendError(ws, "invalid JSON");
    }

    const now = Date.now();
    if (!me.lastSeenAt || now - me.lastSeenAt >= 5000) {
      me.lastSeenAt = now;
      ws.serializeAttachment(me);
    }

    switch (msg.type) {
      case "signal": {
        if (!msg.payload || typeof msg.payload !== "object" || Array.isArray(msg.payload)) {
          return this.sendError(ws, "invalid signal payload");
        }
        if (msg.to === me.id) {
          return this.sendError(ws, "cannot signal self");
        }
        const target = this.findSocket(msg.to);
        if (!target) return this.sendError(ws, `peer ${msg.to} not in room`);
        if (!this.sendJson(target, { type: "signal", from: me.id, payload: msg.payload })) {
          this.leave(target);
          this.closeSilently(target, 1011, "send failed");
          return this.sendError(ws, `peer ${msg.to} not in room`);
        }
        return;
      }
      case "stream": {
        me.streaming = msg.streaming === true;
        ws.serializeAttachment(me);
        this.broadcast({ type: "peer-updated", peer: publicPeer(me) }, me.id);
        return;
      }
      case "turn-usage": {
        const bytes = Number(msg.bytes);
        if (!Number.isFinite(bytes) || bytes <= 0 || bytes > MAX_REPORT_BYTES) {
          return this.sendError(ws, "invalid turn-usage");
        }
        if (me.lastTurnReportAt && now - me.lastTurnReportAt < MIN_REPORT_INTERVAL_MS) {
          return this.sendError(ws, "turn-usage reported too frequently");
        }
        me.lastTurnReportAt = now;
        ws.serializeAttachment(me);
        await usageStub(this.env).fetch("https://usage/add", { method: "POST", body: JSON.stringify({ bytes }) });
        return;
      }
      case "ping":
        this.sendJson(ws, { type: "pong" });
        return;
      default:
        return this.sendError(ws, `unknown message type: ${msg.type}`);
    }
  }

  async webSocketClose(ws: WebSocket, code: number): Promise<void> {
    this.leave(ws);
    this.closeSilently(ws, code === 1005 ? 1000 : code, "bye");
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    this.leave(ws);
  }

  private activeSockets(): WebSocket[] {
    return this.ctx.getWebSockets().filter((ws) => {
      const readyState = (ws as { readyState?: number }).readyState;
      if (typeof readyState === "number" && readyState !== 1) return false;
      return ws.deserializeAttachment() !== null;
    });
  }

  private pruneSockets(now: number, reconnect?: { nameLower: string; clientIp?: string }): void {
    for (const ws of this.ctx.getWebSockets()) {
      const state = ws.deserializeAttachment() as SocketState | null;
      if (!state) {
        this.closeSilently(ws, 1000, "gone");
        continue;
      }
      const readyState = (ws as { readyState?: number }).readyState;
      const closed = typeof readyState === "number" && readyState !== 1;
      const stale = typeof state.lastSeenAt === "number" && now - state.lastSeenAt > STALE_PEER_MS;
      const samePeerReconnect =
        reconnect !== undefined &&
        state.name.toLowerCase() === reconnect.nameLower &&
        ((reconnect.clientIp !== undefined && state.clientIp === reconnect.clientIp) ||
          (typeof state.lastSeenAt === "number" && now - state.lastSeenAt > 25_000));
      if (closed || stale || samePeerReconnect) {
        this.leave(ws);
        this.closeSilently(ws, 1001, samePeerReconnect ? "replaced" : "stale");
      }
    }
  }

  private leave(ws: WebSocket): void {
    const me = ws.deserializeAttachment() as Peer | null;
    if (!me) return;
    try {
      ws.serializeAttachment(null);
    } catch {
      /* socket already closed */
    }
    this.broadcast({ type: "peer-left", id: me.id }, me.id);
  }

  private findSocket(id: unknown): WebSocket | undefined {
    if (typeof id !== "string") return undefined;
    return this.activeSockets().find((ws) => (ws.deserializeAttachment() as SocketState | null)?.id === id);
  }

  private broadcast(msg: unknown, exceptId: string): void {
    const data = JSON.stringify(msg);
    const dead: WebSocket[] = [];
    for (const ws of this.activeSockets()) {
      const peer = ws.deserializeAttachment() as SocketState | null;
      if (!peer || peer.id === exceptId) continue;
      try {
        ws.send(data);
      } catch {
        dead.push(ws);
      }
    }
    for (const ws of dead) {
      this.leave(ws);
      this.closeSilently(ws, 1011, "send failed");
    }
  }

  private sendJson(ws: WebSocket, msg: unknown): boolean {
    try {
      ws.send(JSON.stringify(msg));
      return true;
    } catch {
      return false;
    }
  }

  private closeSilently(ws: WebSocket, code: number, reason: string): void {
    try {
      ws.close(code, reason);
    } catch {
      /* already closed */
    }
  }

  private sendError(ws: WebSocket, message: string): void {
    this.sendJson(ws, { type: "error", message });
  }
}

/** Single global counter of estimated TURN bytes, bucketed by UTC month. */
export class Usage {
  private readonly ctx: DurableObjectState;

  constructor(ctx: DurableObjectState, _env: Env) {
    this.ctx = ctx;
  }

  private static month(): string {
    return new Date().toISOString().slice(0, 7); // YYYY-MM
  }

  async fetch(request: Request): Promise<Response> {
    const month = Usage.month();
    const key = `bytes:${month}`;
    if (request.method === "POST") {
      let bytes: number;
      try {
        const body = (await request.json()) as { bytes?: unknown };
        bytes = Number(body.bytes);
      } catch {
        return json({ error: "invalid JSON" }, 400);
      }
      if (!Number.isFinite(bytes) || bytes <= 0 || bytes > MAX_REPORT_BYTES) {
        return json({ error: "invalid bytes" }, 400);
      }
      const next = await this.ctx.storage.transaction(async (txn) => {
        const current = (await txn.get<number>(key)) ?? 0;
        const updated = current + bytes;
        await txn.put(key, updated);
        return updated;
      });
      return json({ month, bytes: next });
    }
    const current = (await this.ctx.storage.get<number>(key)) ?? 0;
    return json({ month, bytes: current });
  }
}
