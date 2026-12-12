// Real-network head-to-head RFC 8867 congestion control evaluation harness:
// Chromium (libwebrtc GoogCC) vs rtci (BehaviourProfile::Rfc / Draft &
// BehaviourProfile::Chrome / LossBasedBweV2 + Trendline) over Linux netns + tc htb/netem.
//
// Runs inside `open-a` (203.0.113.50) with `examples/interop-peer` listening in `open-b`
// (203.0.113.51:8080). Shapes `open-a` eth0 (Chromium -> rtci) and `open-b` eth0
// (rtci -> Chromium) using `tc htb` + `netem`, exempting TCP port 8080 WebSocket signaling.
import { chromium } from "@playwright/test";
import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";

const WS_BASE = process.env.RTC_INTEROP_WS || "ws://203.0.113.51:8080";
const ARTIFACTS = process.env.CC_EVAL_ARTIFACTS || "/artifacts";
const OPEN_A_IP = "203.0.113.50";
const OPEN_B_IP = "203.0.113.51";
const TCP_PORT = 5201;
const SCALE = Math.max(0.2, Number(process.env.CC_EVAL_SCALE || "1.0"));
const SELECTED_CASES = (process.env.CC_EVAL_CASES || "5.1,5.2,5.3,5.6,5.7,5.8")
  .split(",")
  .map((s) => s.trim())
  .filter(Boolean);
const SELECTED_LEGS = (process.env.CC_EVAL_PROFILES || "chromium,rfc,chrome")
  .split(",")
  .map((s) => s.trim().toLowerCase())
  .filter(Boolean);

const PEER_JS = readFileSync(new URL("./peer.js", import.meta.url), "utf8");

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const scaledSec = (s) => Math.max(3, Math.round(s * SCALE));

// ---------------------------------------------------------------------------
// Linux tc (htb + netem) shaping helpers on open-a / open-b
// ---------------------------------------------------------------------------

function tcExec(ns, args, allowFail = false) {
  try {
    return execFileSync("ip", ["netns", "exec", ns, "tc", ...args], {
      stdio: ["ignore", "pipe", "pipe"],
    }).toString();
  } catch (err) {
    if (allowFail) return "";
    const stderr = err.stderr ? err.stderr.toString() : String(err);
    throw new Error(`tc (${ns}) ${args.join(" ")} failed: ${stderr}`);
  }
}

function clearTc(ns) {
  tcExec(ns, ["qdisc", "del", "dev", "eth0", "root"], true);
}

/**
 * Configure a shaped egress link on `ns` eth0 using `htb` + `netem`, while keeping
 * WebSocket signaling on TCP port 8080 unshaped in class 1:10.
 */
function configureLink(ns, cfg) {
  clearTc(ns);
  const rateKbps = Math.max(16, Math.round(cfg.rateKbps));
  const delayMs = Math.max(0, Math.round(cfg.delayMs || 0));
  const jitterMs = Math.max(0, Math.round(cfg.jitterMs || 0));
  const lossPct = Number(cfg.lossPct || 0);
  const lossCorrPct = Number(cfg.lossCorrPct || 0);
  const queueMs = Math.max(50, Math.round(cfg.queueMs || 300));
  // netem limit covers both packets delayed by propagation and packets queued behind htb.
  const limitPkts = Math.max(
    32,
    Math.ceil(((rateKbps * 1000) / 8) * ((queueMs + delayMs) / 1000) / 1200),
  );
  const burstKb = Math.max(4, Math.min(32, Math.ceil(rateKbps / 250)));

  tcExec(ns, ["qdisc", "add", "dev", "eth0", "root", "handle", "1:", "htb", "default", "20"]);
  tcExec(ns, [
    "class", "add", "dev", "eth0", "parent", "1:", "classid", "1:10",
    "htb", "rate", "1000mbit", "ceil", "1000mbit",
  ]);
  tcExec(ns, [
    "class", "add", "dev", "eth0", "parent", "1:", "classid", "1:20",
    "htb", "rate", `${rateKbps}kbit`, "ceil", `${rateKbps}kbit`, "burst", `${burstKb}k`,
  ]);

  const netem = ["qdisc", "add", "dev", "eth0", "parent", "1:20", "handle", "20:", "netem"];
  if (delayMs > 0) {
    netem.push("delay", `${delayMs}ms`);
    if (jitterMs > 0) {
      netem.push(`${jitterMs}ms`, "distribution", "normal");
    }
  }
  if (lossPct > 0) {
    netem.push("loss", `${lossPct}%`);
    if (lossCorrPct > 0) {
      netem.push(`${lossCorrPct}%`);
    }
  }
  netem.push("limit", String(limitPkts));
  tcExec(ns, netem);

  // Exempt WebSocket signaling (TCP sport/dport 8080) from the shaped bottleneck.
  tcExec(ns, [
    "filter", "add", "dev", "eth0", "parent", "1:", "protocol", "ip", "prio", "1",
    "u32", "match", "ip", "protocol", "6", "0xff", "match", "ip", "dport", "8080", "0xffff",
    "flowid", "1:10",
  ]);
  tcExec(ns, [
    "filter", "add", "dev", "eth0", "parent", "1:", "protocol", "ip", "prio", "2",
    "u32", "match", "ip", "protocol", "6", "0xff", "match", "ip", "sport", "8080", "0xffff",
    "flowid", "1:10",
  ]);
}

function updateLinkRate(ns, rateKbps, delayMs = 25, queueMs = 300) {
  const rate = Math.max(16, Math.round(rateKbps));
  const burstKb = Math.max(4, Math.min(32, Math.ceil(rate / 250)));
  tcExec(ns, [
    "class", "change", "dev", "eth0", "parent", "1:", "classid", "1:20",
    "htb", "rate", `${rate}kbit`, "ceil", `${rate}kbit`, "burst", `${burstKb}k`,
  ]);
  const limitPkts = Math.max(
    32,
    Math.ceil(((rate * 1000) / 8) * ((queueMs + delayMs) / 1000) / 1200),
  );
  tcExec(
    ns,
    ["qdisc", "change", "dev", "eth0", "parent", "1:20", "handle", "20:", "netem", "delay", `${delayMs}ms`, "limit", String(limitPkts)],
    true,
  );
}

// ---------------------------------------------------------------------------
// Built-in Node.js TCP bulk generator for RFC 8867 §5.6 (no iperf3 required)
// ---------------------------------------------------------------------------

function startTcpBulkFlow(senderNs, receiverNs, receiverIp, port = TCP_PORT) {
  const serverCode = `
    const net = require("node:net");
    let total = 0;
    const srv = net.createServer((sock) => {
      sock.on("data", (chunk) => { total += chunk.length; });
      sock.on("error", () => {});
    });
    const timer = setInterval(() => {
      process.stdout.write("TCP_BYTES=" + total + "\\n");
    }, 500);
    process.on("SIGTERM", () => {
      clearInterval(timer);
      process.stdout.write("TCP_BYTES=" + total + "\\n");
      srv.close(() => process.exit(0));
      setTimeout(() => process.exit(0), 200);
    });
    srv.listen(${port}, ${JSON.stringify(receiverIp)}, () => {
      process.stdout.write("TCP_READY\\n");
    });
  `;
  const clientCode = `
    const net = require("node:net");
    const buf = Buffer.alloc(65536, 0x42);
    const sock = net.createConnection({ host: ${JSON.stringify(receiverIp)}, port: ${port} }, () => {
      function pump() {
        while (!sock.destroyed && sock.write(buf)) {}
      }
      sock.on("drain", pump);
      pump();
    });
    sock.on("error", () => {});
    process.on("SIGTERM", () => { sock.destroy(); process.exit(0); });
  `;

  let bytesHistory = [];
  const server = spawn("ip", ["netns", "exec", receiverNs, "node", "-e", serverCode], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  let client = null;
  let readyResolve;
  const ready = new Promise((res) => {
    readyResolve = res;
  });

  server.stdout.on("data", (chunk) => {
    for (const line of chunk.toString().split("\n")) {
      if (line.trim() === "TCP_READY") readyResolve();
      const m = line.match(/^TCP_BYTES=(\d+)/);
      if (m) bytesHistory.push({ t: Date.now(), bytes: Number(m[1]) });
    }
  });

  return {
    async start() {
      await Promise.race([ready, sleep(2000)]);
      client = spawn("ip", ["netns", "exec", senderNs, "node", "-e", clientCode], {
        stdio: ["ignore", "ignore", "pipe"],
      });
    },
    bytesAt(tsMs) {
      if (!bytesHistory.length) return 0;
      let best = bytesHistory[0];
      for (const h of bytesHistory) {
        if (h.t <= tsMs) best = h;
      }
      return best.bytes;
    },
    latestBytes() {
      return bytesHistory.length ? bytesHistory[bytesHistory.length - 1].bytes : 0;
    },
    async stop() {
      if (client) {
        client.kill("SIGTERM");
        client = null;
      }
      server.kill("SIGTERM");
      await sleep(300);
    },
  };
}

// ---------------------------------------------------------------------------
// In-page Chromium helpers (high-entropy video source + stats polling)
// ---------------------------------------------------------------------------

const CC_PAGE_HELPERS = `
(() => {
  // High-entropy animated noise canvas (640x360 @ 30 fps) so Chromium's VP8 encoder
  // produces full-bitrate video up to 4+ Mbps instead of being application-limited.
  window.highEntropyVideoTrack = (width = 640, height = 360) => {
    const c = document.createElement("canvas");
    c.width = width;
    c.height = height;
    document.body.appendChild(c);
    const ctx = c.getContext("2d");
    const img = ctx.createImageData(width, height);
    const u32 = new Uint32Array(img.data.buffer);
    let seed = 0x12345678;
    const block = 4;
    const draw = () => {
      for (let y = 0; y < height; y += block) {
        for (let x = 0; x < width; x += block) {
          seed ^= seed << 13;
          seed ^= seed >>> 17;
          seed ^= seed << 5;
          const color = (0xff000000 | (seed & 0x00ffffff)) >>> 0;
          for (let dy = 0; dy < block; dy++) {
            const row = (y + dy) * width + x;
            for (let dx = 0; dx < block; dx++) {
              u32[row + dx] = color;
            }
          }
        }
      }
      ctx.putImageData(img, 0, 0);
    };
    draw();
    const timer = setInterval(draw, 33);
    const stream = c.captureStream(30);
    const track = stream.getVideoTracks()[0];
    if ("contentHint" in track) track.contentHint = "motion";
    track.__stopTimer = () => clearInterval(timer);
    return track;
  };

  window.ccSessions = [];

  window.startCcFlow = async ({ wsUrl, leg, maxBitrateBps }) => {
    const scenario =
      leg === "chromium"
        ? { media: "count" }
        : {
            media: "cc-send",
            video: "VP8",
            profile: leg,
            fps: 30,
            initial_kbps: 300,
            min_kbps: 50,
            max_kbps: Math.round((maxBitrateBps || 4000000) / 1000),
          };
    const s = await Interop.open(wsUrl, scenario);
    let track = null;
    let sender = null;
    if (leg === "chromium") {
      track = window.highEntropyVideoTrack(640, 360);
      const tr = s.pc.addTransceiver(track, { direction: "sendonly" });
      Interop.prefer(tr, "video", "video/VP8");
      sender = tr.sender;
    } else {
      const tr = s.pc.addTransceiver("video", { direction: "recvonly" });
      Interop.prefer(tr, "video", "video/VP8");
      s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    }
    await s.negotiate();
    await s.connected();
    if (sender && maxBitrateBps) {
      try {
        const p = sender.getParameters();
        if (!p.encodings || !p.encodings.length) p.encodings = [{}];
        p.encodings[0].maxBitrate = maxBitrateBps;
        await sender.setParameters(p);
      } catch {}
    }
    const idx = window.ccSessions.length;
    window.ccSessions.push({ s, leg, track, sender });
    return idx;
  };

  window.setCcFlowPaused = async (idx, paused) => {
    const entry = window.ccSessions[idx];
    if (!entry) return;
    if (entry.leg === "chromium" && entry.sender) {
      const p = entry.sender.getParameters();
      if (p.encodings && p.encodings.length) {
        p.encodings[0].active = !paused;
        await entry.sender.setParameters(p);
      }
    } else {
      entry.s.send({ type: "cc-pause", paused });
    }
  };

  window.sampleCcFlows = async () => {
    const out = [];
    for (const entry of window.ccSessions) {
      const stats = await entry.s.pc.getStats();
      let inbound = null;
      let outbound = null;
      let pairRttMs = null;
      let availOutBps = null;
      stats.forEach((r) => {
        if (r.type === "inbound-rtp" && r.kind === "video") {
          inbound = {
            bytesReceived: r.bytesReceived || 0,
            packetsReceived: r.packetsReceived || 0,
            packetsLost: r.packetsLost || 0,
            jitterMs: (r.jitter || 0) * 1000,
          };
        }
        if (r.type === "outbound-rtp" && r.kind === "video") {
          outbound = {
            bytesSent: r.bytesSent || 0,
            packetsSent: r.packetsSent || 0,
            targetBitrate: r.targetBitrate || null,
          };
        }
        if (r.type === "candidate-pair" && (r.selected || (r.nominated && r.state === "succeeded"))) {
          if (typeof r.currentRoundTripTime === "number") pairRttMs = r.currentRoundTripTime * 1000;
          if (typeof r.availableOutgoingBitrate === "number") availOutBps = r.availableOutgoingBitrate;
        }
      });
      const report = await entry.s.report();
      out.push({
        t: Date.now(),
        leg: entry.leg,
        browserInbound: inbound,
        browserOutbound: outbound,
        pairRttMs,
        availOutBps,
        rustCc: report.cc || null,
        rustCoverage: report.coverage || [],
        errors: [...entry.s.errors, ...(report.errors || [])],
      });
    }
    return out;
  };

  window.closeCcFlows = () => {
    for (const entry of window.ccSessions) {
      try {
        if (entry.track && entry.track.__stopTimer) entry.track.__stopTimer();
        if (entry.track) entry.track.stop();
        entry.s.close();
      } catch {}
    }
    window.ccSessions = [];
  };
})();
`;

// ---------------------------------------------------------------------------
// Metric helpers
// ---------------------------------------------------------------------------

function percentile(values, p) {
  if (!values.length) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length * p) / 100));
  return sorted[idx];
}

function jainsFairness(rates) {
  if (rates.length <= 1) return null;
  const sum = rates.reduce((a, b) => a + b, 0);
  const sumSq = rates.reduce((a, b) => a + b * b, 0);
  if (sumSq <= 0) return 0;
  return (sum * sum) / (rates.length * sumSq);
}

// ---------------------------------------------------------------------------
// RFC 8867 test case definitions (real-network symmetric legs)
// ---------------------------------------------------------------------------

function buildCases() {
  return [
    {
      id: "5.1",
      name: "§5.1 Variable capacity (single flow)",
      flows: 1,
      baseRttMs: 50,
      maxBitrateBps: 3_500_000,
      warmupSec: scaledSec(6),
      durationSec: scaledSec(60),
      // 1 Mbps -> 2.5 Mbps -> 600 kbps -> 1 Mbps
      phases: [
        { atSec: 0, rateKbps: 1000, delayMs: 25, queueMs: 300 },
        { atSec: scaledSec(18), rateKbps: 2500, delayMs: 25, queueMs: 300 },
        { atSec: scaledSec(33), rateKbps: 600, delayMs: 25, queueMs: 300 },
        { atSec: scaledSec(48), rateKbps: 1000, delayMs: 25, queueMs: 300 },
      ],
      reverse: { rateKbps: 10_000, delayMs: 25, queueMs: 300 },
    },
    {
      id: "5.2",
      name: "§5.2 Variable capacity (2 flows)",
      flows: 2,
      baseRttMs: 50,
      maxBitrateBps: 3_500_000,
      warmupSec: scaledSec(8),
      durationSec: scaledSec(54),
      // 3.5 Mbps -> 1.5 Mbps -> 3.5 Mbps
      phases: [
        { atSec: 0, rateKbps: 3500, delayMs: 25, queueMs: 300 },
        { atSec: scaledSec(18), rateKbps: 1500, delayMs: 25, queueMs: 300 },
        { atSec: scaledSec(36), rateKbps: 3500, delayMs: 25, queueMs: 300 },
      ],
      reverse: { rateKbps: 10_000, delayMs: 25, queueMs: 300 },
    },
    {
      id: "5.3",
      name: "§5.3 Congested feedback link",
      flows: 1,
      baseRttMs: 125,
      maxBitrateBps: 3_000_000,
      warmupSec: scaledSec(8),
      durationSec: scaledSec(40),
      phases: [{ atSec: 0, rateKbps: 2000, delayMs: 25, queueMs: 300 }],
      // Narrow congested reverse path delaying RTCP/TWCC feedback
      reverse: { rateKbps: 32, delayMs: 100, jitterMs: 30, lossPct: 5, queueMs: 400 },
    },
    {
      id: "5.6",
      name: "§5.6 Media vs long-lived TCP",
      flows: 1,
      baseRttMs: 50,
      maxBitrateBps: 3_000_000,
      warmupSec: scaledSec(10),
      durationSec: scaledSec(45),
      phases: [{ atSec: 0, rateKbps: 2000, delayMs: 25, queueMs: 300 }],
      reverse: { rateKbps: 10_000, delayMs: 25, queueMs: 300 },
      tcpStartSec: scaledSec(5),
    },
    {
      id: "5.7",
      name: "§5.7 Media pause & resume",
      flows: 2,
      baseRttMs: 50,
      maxBitrateBps: 3_000_000,
      warmupSec: scaledSec(34), // measure post-resume convergence window
      durationSec: scaledSec(52),
      phases: [{ atSec: 0, rateKbps: 2500, delayMs: 25, queueMs: 300 }],
      reverse: { rateKbps: 10_000, delayMs: 25, queueMs: 300 },
      pauseFlow0: { fromSec: scaledSec(16), untilSec: scaledSec(26) },
    },
    {
      id: "5.8",
      name: "§5.8 Wireless jitter + 3% burst loss",
      flows: 1,
      baseRttMs: 50,
      maxBitrateBps: 3_000_000,
      warmupSec: scaledSec(8),
      durationSec: scaledSec(40),
      phases: [
        {
          atSec: 0,
          rateKbps: 2000,
          delayMs: 25,
          jitterMs: 15,
          lossPct: 3,
          lossCorrPct: 25,
          queueMs: 300,
        },
      ],
      reverse: { rateKbps: 10_000, delayMs: 25, queueMs: 300 },
    },
  ];
}

function meanCapacityKbps(testCase, fromSec, untilSec) {
  let total = 0;
  let cur = fromSec;
  while (cur < untilSec) {
    let active = testCase.phases[0];
    for (const p of testCase.phases) {
      if (p.atSec <= cur) active = p;
    }
    const next = testCase.phases.find((p) => p.atSec > cur && p.atSec < untilSec);
    const end = next ? next.atSec : untilSec;
    total += active.rateKbps * (end - cur);
    cur = end;
  }
  return total / Math.max(1, untilSec - fromSec);
}

// ---------------------------------------------------------------------------
// Single case x leg runner
// ---------------------------------------------------------------------------

async function runCaseLeg(browser, testCase, leg) {
  const forwardNs = leg === "chromium" ? "open-a" : "open-b";
  const reverseNs = leg === "chromium" ? "open-b" : "open-a";
  const receiverIp = leg === "chromium" ? OPEN_B_IP : OPEN_A_IP;
  const wsUrl = leg === "chromium" ? `${WS_BASE}/?profile=chrome` : `${WS_BASE}/?profile=${leg}`;

  configureLink(forwardNs, testCase.phases[0]);
  configureLink(reverseNs, testCase.reverse);

  const context = await browser.newContext();
  const page = await context.newPage();
  await page.route("http://localhost/**", (route) =>
    route.fulfill({ contentType: "text/html", body: "<!doctype html><title>cc-eval</title><body></body>" }),
  );
  await page.goto("http://localhost/index.html");
  await page.addScriptTag({ content: PEER_JS });
  await page.addScriptTag({ content: CC_PAGE_HELPERS });

  let tcp = null;
  const samples = [];
  const t0 = Date.now();
  let tcpStartBytes = 0;
  let tcpEndBytes = 0;
  let tcpStartTs = null;

  try {
    for (let i = 0; i < testCase.flows; i++) {
      await page.evaluate(
        (opts) => window.startCcFlow(opts),
        { wsUrl, leg, maxBitrateBps: testCase.maxBitrateBps },
      );
      if (i + 1 < testCase.flows) await sleep(200);
    }

    let nextPhaseIdx = 1;
    let paused = false;
    let resumed = false;

    for (let sec = 0; sec <= testCase.durationSec; sec++) {
      const targetMs = t0 + sec * 1000;
      const waitMs = targetMs - Date.now();
      if (waitMs > 0) await sleep(waitMs);

      while (nextPhaseIdx < testCase.phases.length && sec >= testCase.phases[nextPhaseIdx].atSec) {
        const p = testCase.phases[nextPhaseIdx++];
        updateLinkRate(forwardNs, p.rateKbps, p.delayMs, p.queueMs);
      }

      if (testCase.tcpStartSec !== undefined && !tcp && sec >= testCase.tcpStartSec) {
        tcp = startTcpBulkFlow(forwardNs, reverseNs, receiverIp, TCP_PORT);
        await tcp.start();
      }

      if (testCase.pauseFlow0) {
        if (!paused && sec >= testCase.pauseFlow0.fromSec) {
          paused = true;
          await page.evaluate(() => window.setCcFlowPaused(0, true));
        }
        if (paused && !resumed && sec >= testCase.pauseFlow0.untilSec) {
          resumed = true;
          await page.evaluate(() => window.setCcFlowPaused(0, false));
        }
      }

      const snap = await page.evaluate(() => window.sampleCcFlows());
      samples.push({ sec, flows: snap });

      if (tcp && sec === testCase.warmupSec) {
        tcpStartBytes = tcp.latestBytes();
        tcpStartTs = Date.now();
      }
      if (tcp && sec === testCase.durationSec) {
        tcpEndBytes = tcp.latestBytes();
      }
    }

    if (tcp) {
      if (tcpEndBytes === 0) tcpEndBytes = tcp.latestBytes();
      await tcp.stop();
      tcp = null;
    }

    const startSnap = samples.find((s) => s.sec >= testCase.warmupSec) || samples[0];
    const endSnap = samples[samples.length - 1];
    const dtSec = Math.max(1, (endSnap.flows[0].t - startSnap.flows[0].t) / 1000);

    const perFlowKbps = [];
    const delaySamplesMs = [];
    let totalRxPkts = 0;
    let totalLostPkts = 0;
    let rustRxQueueP95Ms = null;

    for (let f = 0; f < testCase.flows; f++) {
      const a = startSnap.flows[f];
      const b = endSnap.flows[f];
      if (leg === "chromium") {
        // Receiver is rtci (interop-peer)
        const dBytes = Math.max(0, (b.rustCc?.rxBytes || 0) - (a.rustCc?.rxBytes || 0));
        perFlowKbps.push((dBytes * 8) / dtSec / 1000);
        const covA = (a.rustCoverage || []).reduce((acc, c) => ({ r: acc.r + c.received, m: acc.m + c.missing }), { r: 0, m: 0 });
        const covB = (b.rustCoverage || []).reduce((acc, c) => ({ r: acc.r + c.received, m: acc.m + c.missing }), { r: 0, m: 0 });
        totalRxPkts += Math.max(0, covB.r - covA.r);
        totalLostPkts += Math.max(0, covB.m - covA.m);
        if (typeof b.rustCc?.rxQueueDelayP95Ms === "number") {
          rustRxQueueP95Ms =
            rustRxQueueP95Ms === null
              ? b.rustCc.rxQueueDelayP95Ms
              : Math.max(rustRxQueueP95Ms, b.rustCc.rxQueueDelayP95Ms);
        }
      } else {
        // Receiver is Chromium
        const dBytes = Math.max(0, (b.browserInbound?.bytesReceived || 0) - (a.browserInbound?.bytesReceived || 0));
        perFlowKbps.push((dBytes * 8) / dtSec / 1000);
        const dRx = Math.max(0, (b.browserInbound?.packetsReceived || 0) - (a.browserInbound?.packetsReceived || 0));
        const dLost = Math.max(0, (b.browserInbound?.packetsLost || 0) - (a.browserInbound?.packetsLost || 0));
        totalRxPkts += dRx;
        totalLostPkts += dLost;
      }

      for (const s of samples) {
        if (s.sec < testCase.warmupSec) continue;
        const fl = s.flows[f];
        const rtt =
          leg === "chromium"
            ? fl.pairRttMs
            : typeof fl.rustCc?.rttMs === "number"
              ? fl.rustCc.rttMs
              : fl.pairRttMs;
        if (typeof rtt === "number" && Number.isFinite(rtt)) {
          delaySamplesMs.push(Math.max(0, rtt - testCase.baseRttMs));
        }
      }
    }

    const mediaGoodputKbps = perFlowKbps.reduce((a, b) => a + b, 0);
    const tcpGoodputKbps =
      tcpStartTs && tcpEndBytes >= tcpStartBytes
        ? ((tcpEndBytes - tcpStartBytes) * 8) / dtSec / 1000
        : 0;
    const capKbps = meanCapacityKbps(testCase, testCase.warmupSec, testCase.durationSec);
    const totalGoodputKbps = mediaGoodputKbps + tcpGoodputKbps;
    const utilizationPct = (100 * totalGoodputKbps) / Math.max(1, capKbps);
    const lossPct =
      totalRxPkts + totalLostPkts > 0 ? (100 * totalLostPkts) / (totalRxPkts + totalLostPkts) : 0;
    const p95DelayMs =
      rustRxQueueP95Ms !== null && leg === "chromium"
        ? rustRxQueueP95Ms
        : percentile(delaySamplesMs, 95);
    const fairnessInputs =
      testCase.tcpStartSec !== undefined ? [...perFlowKbps, tcpGoodputKbps] : perFlowKbps;
    const jains = jainsFairness(fairnessInputs);

    const legLabel =
      leg === "chromium"
        ? "Chromium (libwebrtc GoogCC)"
        : leg === "rfc"
          ? "rtci Draft (Rfc)"
          : "rtci LossBasedBweV2+Trendline (Chrome)";

    return {
      caseId: testCase.id,
      caseName: testCase.name,
      leg,
      legLabel,
      goodputKbps: Number(mediaGoodputKbps.toFixed(1)),
      tcpGoodputKbps: testCase.tcpStartSec !== undefined ? Number(tcpGoodputKbps.toFixed(1)) : null,
      capacityKbps: Number(capKbps.toFixed(1)),
      utilizationPct: Number(utilizationPct.toFixed(1)),
      p95DelayMs: Number(p95DelayMs.toFixed(1)),
      lossPct: Number(lossPct.toFixed(2)),
      jains: jains === null ? null : Number(jains.toFixed(3)),
      perFlowKbps: perFlowKbps.map((v) => Number(v.toFixed(1))),
      errors: endSnap.flows.flatMap((f) => f.errors || []),
    };
  } finally {
    if (tcp) await tcp.stop().catch(() => {});
    await page.evaluate(() => window.closeCcFlows()).catch(() => {});
    await context.close().catch(() => {});
    clearTc("open-a");
    clearTc("open-b");
  }
}

// ---------------------------------------------------------------------------
// Main driver
// ---------------------------------------------------------------------------

function formatMarkdown(results) {
  const lines = [
    "# RFC 8867 Real-Network Congestion Control Evaluation: Chromium vs rtci",
    "",
    `Run timestamp: ${new Date().toISOString()} (duration scale: ${SCALE}x)`,
    "",
    "| RFC 8867 Case | Sender | Media Goodput (kbps) | Utilization | p95 Delay (ms) | Loss | Jain's Fairness | Notes |",
    "|---|---|---:|---:|---:|---:|---:|---|",
  ];
  for (const r of results) {
    const jains = r.jains === null ? "-" : r.jains.toFixed(3);
    const notes = [];
    if (r.tcpGoodputKbps !== null) notes.push(`TCP ${r.tcpGoodputKbps.toFixed(0)} kbps`);
    if (r.perFlowKbps.length > 1) notes.push(`flows ${r.perFlowKbps.map((v) => v.toFixed(0)).join("/")}`);
    if (r.errors.length) notes.push(`errors: ${r.errors.length}`);
    lines.push(
      `| ${r.caseName} | ${r.legLabel} | ${r.goodputKbps.toFixed(0)} | ${r.utilizationPct.toFixed(1)}% | ${r.p95DelayMs.toFixed(1)} | ${r.lossPct.toFixed(2)}% | ${jains} | ${notes.join("; ")} |`,
    );
  }
  lines.push("");
  return lines.join("\n");
}

async function main() {
  mkdirSync(ARTIFACTS, { recursive: true });
  const cases = buildCases().filter((c) => SELECTED_CASES.includes(c.id));
  if (!cases.length) {
    throw new Error(`No matching RFC 8867 cases in CC_EVAL_CASES=${SELECTED_CASES.join(",")}`);
  }
  const browser = await chromium.launch({
    headless: true,
    args: [
      "--disable-features=WebRtcHideLocalIpsWithMdns",
      "--autoplay-policy=no-user-gesture-required",
      "--use-fake-ui-for-media-stream",
    ],
  });
  const results = [];
  try {
    for (const tc of cases) {
      for (const leg of SELECTED_LEGS) {
        console.log(`== running ${tc.name} [${leg}] ...`);
        const res = await runCaseLeg(browser, tc, leg);
        results.push(res);
        console.log(
          `   goodput=${res.goodputKbps} kbps util=${res.utilizationPct}% p95_delay=${res.p95DelayMs} ms loss=${res.lossPct}% jains=${res.jains ?? "-"}`,
        );
      }
    }
  } finally {
    await browser.close();
    clearTc("open-a");
    clearTc("open-b");
  }

  const md = formatMarkdown(results);
  writeFileSync(`${ARTIFACTS}/results.json`, JSON.stringify({ generatedAt: new Date().toISOString(), scale: SCALE, results }, null, 2));
  writeFileSync(`${ARTIFACTS}/results.md`, md);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
