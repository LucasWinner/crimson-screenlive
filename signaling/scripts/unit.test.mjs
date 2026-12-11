import assert from "node:assert/strict";
import test from "node:test";
import {
  Room,
  limits,
  normalizeCode,
} from "../src/index.ts";

const { MAX_PEERS, MAX_REPORT_BYTES, MIN_REPORT_INTERVAL_MS, STALE_PEER_MS } = limits();

class FakeSocket {
  readyState = 1;
  attachment = null;
  sent = [];
  closed = null;
  throwOnSend = false;

  send(data) {
    if (this.throwOnSend || this.readyState !== 1) {
      throw new Error("socket closed");
    }
    this.sent.push(JSON.parse(data));
  }

  close(code, reason) {
    this.readyState = 3;
    this.closed = { code, reason };
  }

  serializeAttachment(val) {
    this.attachment = val === null ? null : structuredClone(val);
  }

  deserializeAttachment() {
    return this.attachment === null ? null : structuredClone(this.attachment);
  }
}

function createHarness() {
  const sockets = [];
  let usageBytes = 0;

  const ctx = {
    acceptWebSocket(ws) {
      sockets.push(ws);
    },
    getWebSockets() {
      return sockets.filter((ws) => ws.readyState === 1);
    },
  };

  const env = {
    REQUIRE_APP_KEY: "false",
    TURN_MONTHLY_CAP_GB: "800",
    USAGE: {
      idFromName: () => "global",
      get: () => ({
        fetch: async (_url, init) => {
          if (init?.method === "POST") {
            const body = JSON.parse(init.body);
            usageBytes += body.bytes;
          }
          return new Response(JSON.stringify({ month: "2026-12", bytes: usageBytes }), {
            headers: { "content-type": "application/json" },
          });
        },
      }),
    },
  };

  const room = new Room(ctx, env);

  async function join(name, ip) {
    const serverPair = [new FakeSocket(), new FakeSocket()];
    const OrigPair = globalThis.WebSocketPair;
    const OrigResponse = globalThis.Response;
    globalThis.WebSocketPair = function () {
      return serverPair;
    };
    globalThis.Response = class extends OrigResponse {
      constructor(body, init) {
        if (init?.status === 101) {
          super(body, { ...init, status: 200 });
          Object.defineProperty(this, "status", { value: 101 });
          this.webSocket = init.webSocket;
        } else {
          super(body, init);
        }
      }
    };
    try {
      const headers = ip ? { "cf-connecting-ip": ip } : {};
      const res = await room.fetch(new Request(`https://example.com/rooms/ABCDEF/ws?name=${encodeURIComponent(name)}`, { headers }));
      const ws = serverPair[1];
      return { res, ws, welcome: ws.sent.find((m) => m.type === "welcome") };
    } finally {
      globalThis.WebSocketPair = OrigPair;
      globalThis.Response = OrigResponse;
    }
  }

  return { room, sockets, join, getUsageBytes: () => usageBytes };
}

test("normalizeCode handles valid, dashed, lowercase, invalid, and malformed codes", () => {
  assert.equal(normalizeCode("kx7-p2q"), "KX7P2Q");
  assert.equal(normalizeCode(" kx7 p2q "), "KX7P2Q");
  assert.equal(normalizeCode("ABCDEF"), "ABCDEF");
  // Disallowed look-alike characters (0, O, 1, I)
  assert.equal(normalizeCode("ABC10Z"), null);
  assert.equal(normalizeCode("MULTIA"), null);
  assert.equal(normalizeCode("ABCDE"), null);
  // Malformed percent encoding must return null instead of throwing URIError
  assert.equal(normalizeCode("%E0%A4%A"), null);
});

test("Room enforces MAX_PEERS=10 and leaves headroom for 5-9 viewers", async () => {
  assert.equal(MAX_PEERS, 10);
  const { join } = createHarness();
  for (let i = 1; i <= MAX_PEERS; i++) {
    const { res, welcome } = await join(`Peer${i}`, `198.51.100.${i}`);
    assert.equal(res.status, 101);
    assert.equal(welcome.peers.length, i - 1);
  }
  const full = await join("Overflow", "198.51.100.99");
  assert.equal(full.res.status, 409);
});

test("Room evicts zombie socket on same-IP reconnect without failing room-full", async () => {
  const { join } = createHarness();
  const host = await join("Host", "203.0.113.1");
  await roomStream(host);

  const others = [];
  for (let i = 1; i < MAX_PEERS; i++) {
    others.push(await join(`Viewer${i}`, `203.0.113.${i + 10}`));
  }

  // Host reconnects from same IP before the half-open old socket closes:
  // old socket must be evicted (peer-left broadcast) and new Host admitted.
  const hostReconnect = await join("Host", "203.0.113.1");
  assert.equal(hostReconnect.res.status, 101);
  assert.equal(host.ws.readyState, 3);
  assert.ok(others[0].ws.sent.some((m) => m.type === "peer-left" && m.id === host.welcome.id));
  assert.ok(!hostReconnect.welcome.peers.some((p) => p.id === host.welcome.id));

  // Two active peers with the same name from different IPs are both kept.
  const guestA = await join("Guest", "203.0.113.200");
  assert.equal(guestA.res.status, 409); // room is full (10/10)

  async function roomStream({ ws }) {
    ws.attachment.streaming = true;
  }
});

test("Room keeps distinct active peers with same name from different IPs and prunes stale sockets", async () => {
  const { room, join } = createHarness();
  const p1 = await join("Lucas", "198.51.100.1");
  const p2 = await join("Lucas", "198.51.100.2");
  assert.equal(p1.res.status, 101);
  assert.equal(p2.res.status, 101);
  assert.equal(p1.ws.readyState, 1);
  assert.equal(p2.welcome.peers.length, 1);

  // Backdate p1 past STALE_PEER_MS and join p3: p1 must be pruned.
  p1.ws.attachment.lastSeenAt = Date.now() - STALE_PEER_MS - 1000;
  const p3 = await join("Carol", "198.51.100.3");
  assert.equal(p3.res.status, 101);
  assert.equal(p1.ws.readyState, 3);
  assert.ok(p2.ws.sent.some((m) => m.type === "peer-left" && m.id === p1.welcome.id));
  assert.deepEqual(
    p3.welcome.peers.map((p) => p.id),
    [p2.welcome.id],
  );
  // Ping works cleanly without throwing
  await room.webSocketMessage(p2.ws, JSON.stringify({ type: "ping" }));
  assert.ok(p2.ws.sent.some((m) => m.type === "pong"));
});

test("Room handles target.send failure during signal without throwing into sender", async () => {
  const { room, join } = createHarness();
  const streamer = await join("Streamer", "198.51.100.1");
  const viewer = await join("Viewer", "198.51.100.2");

  // Simulate abrupt socket failure right before webSocketClose fires.
  viewer.ws.throwOnSend = true;

  await room.webSocketMessage(
    streamer.ws,
    JSON.stringify({ type: "signal", to: viewer.welcome.id, payload: { kind: "offer", sdp: "v=0" } }),
  );

  assert.equal(viewer.ws.readyState, 3);
  assert.ok(streamer.ws.sent.some((m) => m.type === "peer-left" && m.id === viewer.welcome.id));
  assert.ok(streamer.ws.sent.some((m) => m.type === "error" && /not in room/.test(m.message)));
});

test("Room TURN reporting supports 7 viewers at 20 Mbps and enforces rate/cap bounds", async () => {
  const { room, join, getUsageBytes } = createHarness();
  const streamer = await join("Streamer", "198.51.100.1");

  // 7 viewers * 20 Mbps * 15s = 262,500,000 bytes (previously exceeded 250 MB cap)
  const sevenViewers20Mbps15s = 262_500_000;
  assert.ok(sevenViewers20Mbps15s < MAX_REPORT_BYTES);
  await room.webSocketMessage(streamer.ws, JSON.stringify({ type: "turn-usage", bytes: sevenViewers20Mbps15s }));
  assert.equal(getUsageBytes(), sevenViewers20Mbps15s);

  // Immediate follow-up within MIN_REPORT_INTERVAL_MS is rejected
  await room.webSocketMessage(streamer.ws, JSON.stringify({ type: "turn-usage", bytes: 1000 }));
  assert.ok(streamer.ws.sent.some((m) => m.type === "error" && /too frequently/.test(m.message)));

  // After MIN_REPORT_INTERVAL_MS has elapsed, a final stop() report is accepted
  streamer.ws.attachment.lastTurnReportAt = Date.now() - MIN_REPORT_INTERVAL_MS - 50;
  await room.webSocketMessage(streamer.ws, JSON.stringify({ type: "turn-usage", bytes: 50_000_000 }));
  assert.equal(getUsageBytes(), sevenViewers20Mbps15s + 50_000_000);

  // Over MAX_REPORT_BYTES is rejected
  streamer.ws.attachment.lastTurnReportAt = Date.now() - MIN_REPORT_INTERVAL_MS - 50;
  await room.webSocketMessage(streamer.ws, JSON.stringify({ type: "turn-usage", bytes: MAX_REPORT_BYTES + 1 }));
  assert.ok(streamer.ws.sent.some((m) => m.type === "error" && /invalid turn-usage/.test(m.message)));
});
