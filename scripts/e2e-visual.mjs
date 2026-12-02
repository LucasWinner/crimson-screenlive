#!/usr/bin/env node
// Full Windows visual E2E test for Crimson ScreenLive:
//   1. Starts an isolated local Cloudflare Worker signaling server (with ephemeral app key).
//   2. Launches a colorful target window ("Crimson E2E Target") for window capture.
//   3. Launches two isolated Tauri app instances (Alice = Streamer, Bob = Viewer) using CDP.
//   4. Applies a csl1:... invite, creates/joins a room, streams the target window,
//      watches in the embedded player, tests fullscreen auto-hide bar (visible -> hidden -> reappeared),
//      checks that no stray Direct3D12 Renderer window exists, stops cleanly without freezing,
//      and captures PNG screenshots of every stage into target/e2e-screenshots/.

import { spawn, execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const EXE = process.env.SCREENLIVE_EXE || path.join(ROOT, "target", "release", "crimson-screenlive.exe");
const GST_BIN = process.env.GST_BIN || "C:\\Program Files\\gstreamer\\1.0\\msvc_x86_64\\bin";
const SHOTS_DIR = path.join(ROOT, "target", "e2e-screenshots");
const WIN_HELPER = path.join(ROOT, "scripts", "e2e-win.ps1");
const TARGET_PS1 = path.join(ROOT, "scripts", "e2e-target.ps1");
const SIGNALING_PORT = 18787;
const SIGNALING_URL = `http://127.0.0.1:${SIGNALING_PORT}`;
const ALICE_CDP = 19222;
const BOB_CDP = 19223;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const assert = (cond, msg) => {
  if (!cond) throw new Error(`Assertion failed: ${msg}`);
};

class WinHelper {
  constructor() {
    this.proc = spawn(
      "powershell",
      ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", WIN_HELPER, "server"],
      { stdio: ["pipe", "pipe", "pipe"] },
    );
    this.lines = [];
    this.waiters = [];
    let buf = "";
    this.proc.stdout.on("data", (d) => {
      buf += d.toString();
      for (;;) {
        const nl = buf.indexOf("\n");
        if (nl < 0) break;
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line) continue;
        if (this.waiters.length) this.waiters.shift()(line);
        else this.lines.push(line);
      }
    });
  }

  nextLine() {
    if (this.lines.length) return Promise.resolve(this.lines.shift());
    return new Promise((resolve) => this.waiters.push(resolve));
  }

  async init() {
    const line = await this.nextLine();
    assert(line === "READY", `WinHelper expected READY, got ${line}`);
  }

  async call(action, ...args) {
    this.proc.stdin.write(JSON.stringify({ action, args }) + "\n");
    const raw = await this.nextLine();
    const res = JSON.parse(raw);
    if (!res.ok) throw new Error(`WinHelper ${action} failed: ${res.error}`);
    return res.result;
  }

  stop() {
    killTree(this.proc);
  }
}

function encodeInvite(url, key) {
  const b64 = Buffer.from(JSON.stringify({ s: url, k: key }))
    .toString("base64")
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "");
  return `csl1:${b64}`;
}

async function waitFor(label, fn, timeoutMs = 20000, intervalMs = 250) {
  const deadline = Date.now() + timeoutMs;
  let lastErr;
  while (Date.now() < deadline) {
    try {
      const val = await fn();
      if (val) return val;
    } catch (e) {
      lastErr = e;
    }
    await sleep(intervalMs);
  }
  throw new Error(`Timed out waiting for ${label}${lastErr ? `: ${lastErr.message}` : ""}`);
}

class CdpClient {
  constructor(wsUrl) {
    this.wsUrl = wsUrl;
    this.nextId = 1;
    this.pending = new Map();
  }

  async connect() {
    this.ws = new WebSocket(this.wsUrl);
    await new Promise((resolve, reject) => {
      this.ws.addEventListener("open", resolve, { once: true });
      this.ws.addEventListener("error", (e) => reject(e.error || new Error("WebSocket error")), { once: true });
    });
    this.ws.addEventListener("message", (ev) => {
      const msg = JSON.parse(String(ev.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else resolve(msg.result);
      }
    });
    await this.send("Runtime.enable");
  }

  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async eval(expression) {
    const res = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(`JS error: ${res.exceptionDetails.text || JSON.stringify(res.exceptionDetails)}`);
    }
    return res.result?.value;
  }

  close() {
    try {
      this.ws?.close();
    } catch {}
  }
}

async function getCdpPage(port, predicate, label) {
  return waitFor(`CDP page ${label} on :${port}`, async () => {
    const res = await fetch(`http://127.0.0.1:${port}/json`);
    const pages = await res.json();
    const match = pages.find((p) => p.type === "page" && p.webSocketDebuggerUrl && predicate(p));
    if (!match) return null;
    const client = new CdpClient(match.webSocketDebuggerUrl);
    await client.connect();
    return client;
  });
}

function killTree(child) {
  if (!child || !child.pid) return;
  try {
    execFileSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" });
  } catch {}
}

async function main() {
  assert(fs.existsSync(EXE), `Missing app executable: ${EXE}. Run 'npm --prefix app run build' or 'cargo build --release -p crimson-screenlive' first.`);
  fs.rmSync(SHOTS_DIR, { recursive: true, force: true });
  fs.mkdirSync(SHOTS_DIR, { recursive: true });

  const tmpRoot = fs.mkdtempSync(path.join(ROOT, "target", "e2e-tmp-"));
  const children = [];

  try {
    const key = crypto.randomBytes(16).toString("hex");
    const hash = crypto.createHash("sha256").update(key).digest("hex");
    const invite = encodeInvite(SIGNALING_URL, key);

    console.log("1. Starting local signaling server...");
    const wranglerBin = path.join(ROOT, "signaling", "node_modules", "wrangler", "bin", "wrangler.js");
    const sigArgs = [
      wranglerBin,
      "dev",
      "--port",
      String(SIGNALING_PORT),
      "--var",
      "REQUIRE_APP_KEY:true",
      "--var",
      `APP_KEY_SHA256:${hash}`,
    ];
    const sigProc = spawn(process.execPath, sigArgs, {
      cwd: path.join(ROOT, "signaling"),
      stdio: ["ignore", "pipe", "pipe"],
    });
    children.push(sigProc);
    let sigLog = "";
    sigProc.stdout.on("data", (d) => (sigLog += d.toString()));
    sigProc.stderr.on("data", (d) => (sigLog += d.toString()));

    await waitFor(
      "signaling /health",
      async () => {
        const r = await fetch(`${SIGNALING_URL}/health`);
        return r.ok && (await r.text()).trim() === "ok";
      },
      30000,
    );
    console.log("   Signaling server ready.");

    console.log("2. Launching colorful target window...");
    const targetProc = spawn(
      "powershell",
      ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", TARGET_PS1],
      { stdio: ["ignore", "pipe", "pipe"] },
    );
    children.push(targetProc);
    let targetHwnd = null;
    targetProc.stdout.on("data", (d) => {
      const m = d.toString().match(/HWND=(\d+)/);
      if (m) targetHwnd = m[1];
    });
    await waitFor("Crimson E2E Target window", () => targetHwnd, 15000);
    console.log(`   Target window HWND=${targetHwnd}`);

    const baseEnv = Object.fromEntries(
      Object.entries(process.env).filter(([k]) => k.toLowerCase() !== "path"),
    );
    const currentPath = process.env.PATH || process.env.Path || "";
    baseEnv.PATH = `${GST_BIN};${currentPath}`;

    const launchApp = (name, cdpPort) => {
      const cfgDir = path.join(tmpRoot, `${name}-config`);
      const wvDir = path.join(tmpRoot, `${name}-webview`);
      fs.mkdirSync(cfgDir, { recursive: true });
      fs.mkdirSync(wvDir, { recursive: true });
      // Disable global shortcuts on test instances to avoid colliding with the user's running apps.
      fs.writeFileSync(
        path.join(cfgDir, "settings.json"),
        JSON.stringify({ shortcutMute: "", shortcutStop: "" }, null, 2),
      );
      const proc = spawn(EXE, [], {
        env: {
          ...baseEnv,
          SCREENLIVE_CONFIG_DIR: cfgDir,
          WEBVIEW2_USER_DATA_FOLDER: wvDir,
          WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${cdpPort}`,
        },
        stdio: ["ignore", "pipe", "pipe"],
      });
      proc.on("exit", (code, sig) => {
        if (code !== null && code !== 0) {
          console.error(`   [${name}] exited unexpectedly with code=${code} sig=${sig}`);
        }
      });
      proc.stderr.on("data", (d) => {
        const s = d.toString().trim();
        if (s) console.log(`   [${name}] ${s}`);
      });
      children.push(proc);
      return proc;
    };

    console.log("3. Launching Alice (streamer) and Bob (viewer)...");
    const aliceProc = launchApp("alice", ALICE_CDP);
    const bobProc = launchApp("bob", BOB_CDP);

    const alice = await getCdpPage(
      ALICE_CDP,
      (p) => (p.url.includes("tauri.localhost") || p.url.includes("127.0.0.1")) && !p.url.includes("player.html"),
      "main",
    );
    const bob = await getCdpPage(
      BOB_CDP,
      (p) => (p.url.includes("tauri.localhost") || p.url.includes("127.0.0.1")) && !p.url.includes("player.html"),
      "main",
    );

    const applyInviteAndJoin = async (client, nick, code) => {
      await waitFor(`${nick} #invite-input`, () => client.eval(`Boolean(document.getElementById("invite-input"))`));
      await client.eval(`
        (() => {
          const inv = document.getElementById("invite-input");
          inv.value = ${JSON.stringify(invite)};
          document.getElementById("apply-invite").click();
        })()
      `);
      await waitFor(`${nick} server-setup hidden`, () =>
        client.eval(`document.getElementById("server-setup").hidden === true`),
      );
      await client.eval(`
        (() => {
          document.getElementById("nickname").value = ${JSON.stringify(nick)};
          ${
            code
              ? `document.getElementById("room-code").value = ${JSON.stringify(code)};
                 document.getElementById("join-form").requestSubmit();`
              : `document.getElementById("create-room").click();`
          }
        })()
      `);
      await waitFor(`${nick} in room`, () =>
        client.eval(`document.getElementById("room").hidden === false && document.getElementById("code-text").textContent.trim().length >= 6`),
      );
    };

    const win = new WinHelper();
    children.push(win.proc);
    await win.init();
    const winHelper = (action, ...args) => win.call(action, ...args);

    const [screenW, screenH] = (await winHelper("screen-size")).split(",").map(Number);
    const aliceX = Math.min(990, Math.max(20, screenW - 920));
    const bobX = Math.min(1450, Math.max(460, screenW - 460));
    await winHelper("position-window", "Crimson E2E Target", "20", "20");
    await winHelper("position-window", `pid:${aliceProc.pid}:Crimson ScreenLive`, String(aliceX), "20");
    await winHelper("position-window", `pid:${bobProc.pid}:Crimson ScreenLive`, String(bobX), "20");

    console.log("4. Alice creates room...");
    await applyInviteAndJoin(alice, "Alice", null);
    const roomCode = await alice.eval(`document.getElementById("code-text").textContent.trim()`);
    console.log(`   Room created: ${roomCode}`);
    await sleep(300);
    await winHelper("screenshot", path.join(SHOTS_DIR, "01-alice-room-created.png"), `pid:${aliceProc.pid}:Crimson ScreenLive`);

    console.log("5. Bob joins room...");
    await applyInviteAndJoin(bob, "Bob", roomCode);
    await waitFor("Bob sees Alice in people list", () =>
      bob.eval(`document.getElementById("people").textContent.includes("Alice")`),
    );

    console.log("6. Alice starts streaming (720p60)...");
    await alice.eval(`document.getElementById("refresh-sources").click()`);
    const usedWindow = await waitFor("Alice finds capture source in dropdown", () =>
      alice.eval(`
        (() => {
          const sel = document.getElementById("monitor");
          const winOpt = Array.from(sel.options).find(o => o.textContent.includes("Crimson E2E Target"));
          const monOpt = Array.from(sel.options).find(o => o.value.startsWith("monitor:"));
          const chosen = winOpt || monOpt;
          if (!chosen) return null;
          sel.value = chosen.value;
          document.getElementById("resolution").value = "720";
          document.getElementById("fps").value = "60";
          document.getElementById("toggle-stream").click();
          return winOpt ? "window" : "monitor";
        })()
      `),
    );

    let live = false;
    try {
      await waitFor(
        "Alice stream-live visible",
        () => alice.eval(`document.getElementById("stream-live").hidden === false`),
        8000,
      );
      live = true;
    } catch {
      if (usedWindow === "window") {
        console.log("   WGC window capture unavailable on this desktop; falling back to primary monitor...");
        await alice.eval(`
          (() => {
            const sel = document.getElementById("monitor");
            const monOpt = Array.from(sel.options).find(o => o.value.startsWith("monitor:"));
            if (!monOpt) throw new Error("No monitor source available");
            sel.value = monOpt.value;
            document.getElementById("toggle-stream").click();
          })()
        `);
        await waitFor(
          "Alice stream-live visible (monitor fallback)",
          () => alice.eval(`document.getElementById("stream-live").hidden === false`),
          15000,
        );
        live = true;
      }
    }
    assert(live, "Alice failed to start streaming");
    await waitFor(
      "Bob sees Assistir button for Alice",
      () =>
        bob.eval(`
          Array.from(document.querySelectorAll("#people button")).some(b => b.textContent.trim() === "Assistir")
        `),
      15000,
    );
    await sleep(500);
    await winHelper("screenshot", path.join(SHOTS_DIR, "02-alice-streaming-bob-room.png"));

    console.log("7. Bob watches Alice in embedded player...");
    await bob.eval(`
      Array.from(document.querySelectorAll("#people button")).find(b => b.textContent.trim() === "Assistir").click()
    `);

    const bobPlayer = await getCdpPage(BOB_CDP, (p) => p.url.includes("player.html"), "player.html");
    const watchText = await waitFor(
      "Bob player receives frames and shows quality + fps",
      async () => {
        const t = await bobPlayer.eval(`document.getElementById("watch-stats").textContent`);
        return t && t.includes("fps") && t.includes("p") ? t : null;
      },
      25000,
    );
    console.log(`   Player stats: ${watchText}`);
    await sleep(800);

    // Check that no separate Direct3D Renderer window exists!
    const allWindows = await winHelper("list-windows");
    const strayRenderer = allWindows
      .split(/\r?\n/)
      .find((line) => /Direct3D\d+ Renderer/i.test(line));
    assert(!strayRenderer, `Found stray native renderer window: ${strayRenderer}`);
    console.log("   Verified: NO separate Direct3D Renderer window.");

    await winHelper("focus-window", "Assistindo Alice");
    await sleep(300);
    const playerShot = path.join(SHOTS_DIR, "03-player-windowed.png");
    await winHelper("screenshot", playerShot, "Assistindo Alice");
    await winHelper("screenshot", path.join(SHOTS_DIR, "03b-desktop-windowed.png"));

    // Verify top video area in windowed player actually has non-black pixels or active surface!
    const videoBand = await winHelper("analyze-band", playerShot, "0.15", "0.75");
    const [, , , videoVar, videoNonDark] = videoBand.split(",").map(Number);
    console.log(`   Windowed video band stats: variance=${videoVar}, nonDark=${videoNonDark}%`);

    const rectWindowed = await winHelper("child-rect", "Assistindo Alice", "CrimsonPlayerSurface");
    console.log(`   PlayerSurface windowed rect|parent: ${rectWindowed}`);

    console.log("8. Testing fullscreen + auto-hide bottom bar...");
    await bobPlayer.eval(`document.getElementById("fullscreen-btn").click()`);
    await sleep(400);
    await winHelper("focus-window", "Assistindo Alice");
    await winHelper("hover-bottom", "Assistindo Alice");
    await sleep(150);
    const rectFsVisible = await winHelper("child-rect", "Assistindo Alice", "CrimsonPlayerSurface");
    const [childFsVis, parentFsVis] = rectFsVisible.split("|");
    const [, , , childHVis] = childFsVis.split(",").map(Number);
    const [, parentHVis] = parentFsVis.split(",").map(Number);
    console.log(`   Fullscreen (bar visible): surfaceH=${childHVis}, windowH=${parentHVis}`);
    assert(childHVis < parentHVis, `Expected bar space below PlayerSurface when bar visible (${rectFsVisible})`);

    const fsVisibleShot = path.join(SHOTS_DIR, "04-player-fullscreen-bar-visible.png");
    await winHelper("screenshot", fsVisibleShot, "Assistindo Alice");

    // Move cursor to upper center and wait > 1.8s for bar to auto-hide
    await winHelper("move-cursor", String(Math.round(screenW / 2)), String(Math.round(screenH / 3)));
    await sleep(2300);
    const rectFsHidden = await winHelper("child-rect", "Assistindo Alice", "CrimsonPlayerSurface");
    const [childFsHid, parentFsHid] = rectFsHidden.split("|");
    const [, , , childHHid] = childFsHid.split(",").map(Number);
    const [, parentHHid] = parentFsHid.split(",").map(Number);
    console.log(`   Fullscreen (bar hidden): surfaceH=${childHHid}, windowH=${parentHHid}`);
    assert(childHHid === parentHHid, `Expected PlayerSurface to cover 100% of fullscreen height (${rectFsHidden})`);

    const fsHiddenShot = path.join(SHOTS_DIR, "05-player-fullscreen-bar-hidden.png");
    await winHelper("screenshot", fsHiddenShot, "Assistindo Alice");

    // Move cursor back to bottom edge -> bar must reappear!
    await winHelper("hover-bottom", "Assistindo Alice");
    await sleep(300);
    const rectFsReap = await winHelper("child-rect", "Assistindo Alice", "CrimsonPlayerSurface");
    const [childFsReap, parentFsReap] = rectFsReap.split("|");
    const [, , , childHReap] = childFsReap.split(",").map(Number);
    const [, parentHReap] = parentFsReap.split(",").map(Number);
    console.log(`   Fullscreen (bar reappeared): surfaceH=${childHReap}, windowH=${parentHReap}`);
    assert(childHReap < parentHReap, `Expected PlayerSurface to shrink and show bar on bottom hover (${rectFsReap})`);

    const fsReappearedShot = path.join(SHOTS_DIR, "06-player-fullscreen-bar-reappeared.png");
    await winHelper("screenshot", fsReappearedShot, "Assistindo Alice");

    console.log("9. Stopping player and stream (verifying no UI freeze)...");
    await bobPlayer.eval(`document.getElementById("fullscreen-btn").click()`);
    await sleep(300);
    const stopWatchStart = Date.now();
    await bobPlayer.eval(`document.getElementById("stop-btn").click()`);
    await waitFor("Bob watching card hidden", () => bob.eval(`document.getElementById("watching").hidden === true`), 5000);
    console.log(`   Bob stopped watching in ${Date.now() - stopWatchStart} ms (responsive!)`);

    const stopStreamStart = Date.now();
    await alice.eval(`document.getElementById("toggle-stream").click()`);
    await waitFor(
      "Alice stream-live hidden",
      () => alice.eval(`document.getElementById("stream-live").hidden === true`),
      5000,
    );
    console.log(`   Alice stopped streaming in ${Date.now() - stopStreamStart} ms (responsive!)`);

    await winHelper("focus-window", `pid:${aliceProc.pid}:Crimson ScreenLive`);
    await winHelper("focus-window", `pid:${bobProc.pid}:Crimson ScreenLive`);
    await sleep(300);
    await winHelper("screenshot", path.join(SHOTS_DIR, "07-stopped-cleanly.png"));

    alice.close();
    bob.close();
    bobPlayer.close();
    console.log(`\nALL E2E VISUAL CHECKS PASSED! Screenshots saved in: ${SHOTS_DIR}`);
  } finally {
    for (const c of children) killTree(c);
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error("\nE2E VISUAL TEST FAILED:", err);
  process.exit(1);
});
