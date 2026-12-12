// Headless Playwright Chromium receiver helper run in `open-b` for apples-to-apples
// Chromium-to-Chromium vs Chromium-to-rtci-video comparisons over the same netem trace.
//
// Usage:
//   ip netns exec open-b node /opt/interop/chrome-receiver.mjs --listen 203.0.113.51:18900
import http from "node:http";
import { chromium } from "@playwright/test";

function parseArgs(argv) {
  let listen = "127.0.0.1:18900";
  for (let i = 2; i < argv.length; i++) {
    if (argv[i] === "--listen" && argv[i + 1]) {
      listen = argv[++i];
    }
  }
  const idx = listen.lastIndexOf(":");
  if (idx < 0) throw new Error(`bad --listen address: ${listen}`);
  return { host: listen.slice(0, idx), port: Number(listen.slice(idx + 1)) };
}

function readJson(req) {
  return new Promise((resolve, reject) => {
    let body = "";
    req.on("data", (chunk) => { body += chunk; });
    req.on("end", () => {
      try {
        resolve(body ? JSON.parse(body) : {});
      } catch (e) {
        reject(e);
      }
    });
    req.on("error", reject);
  });
}

function sendJson(res, status, obj) {
  const payload = JSON.stringify(obj);
  res.writeHead(status, {
    "Content-Type": "application/json",
    "Access-Control-Allow-Origin": "*",
  });
  res.end(payload);
}

async function main() {
  const { host, port } = parseArgs(process.argv);
  const browser = await chromium.launch({
    headless: true,
    args: [
      "--disable-features=WebRtcHideLocalIpsWithMdns",
      "--autoplay-policy=no-user-gesture-required",
      "--use-fake-ui-for-media-stream",
    ],
  });
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.route("http://localhost/**", (route) =>
    route.fulfill({ contentType: "text/html", body: "<!doctype html><title>rx</title><body></body>" }),
  );
  await page.goto("http://localhost/receiver.html");
  await page.evaluate(() => {
    const pc = new RTCPeerConnection();
    window.__rxPc = pc;
    pc.ontrack = (e) => {
      const v = document.createElement("video");
      v.muted = true;
      v.autoplay = true;
      v.playsInline = true;
      v.srcObject = new MediaStream([e.track]);
      document.body.appendChild(v);
      v.play().catch(() => {});
    };
  });

  let closing = false;
  const shutdown = async () => {
    if (closing) return;
    closing = true;
    try {
      await page.evaluate(() => window.__rxPc?.close());
    } catch {}
    try {
      await browser.close();
    } catch {}
    server.close();
    process.exit(0);
  };
  process.on("SIGTERM", shutdown);
  process.on("SIGINT", shutdown);

  const server = http.createServer(async (req, res) => {
    try {
      if (req.method === "GET" && req.url === "/health") {
        sendJson(res, 200, { ok: true });
        return;
      }
      if (req.method === "POST" && req.url === "/offer") {
        const { sdp } = await readJson(req);
        const answerSdp = await page.evaluate(async (offerSdp) => {
          const pc = window.__rxPc;
          await pc.setRemoteDescription({ type: "offer", sdp: offerSdp });
          const ans = await pc.createAnswer();
          await pc.setLocalDescription(ans);
          await new Promise((resolve) => {
            if (pc.iceGatheringState === "complete") return resolve();
            const check = () => {
              if (
                pc.iceGatheringState === "complete" ||
                /^a=candidate:\S+ \d+ udp \d+ \S+ \d+ typ host/im.test(pc.localDescription?.sdp || "")
              ) {
                pc.removeEventListener("icegatheringstatechange", check);
                pc.removeEventListener("icecandidate", check);
                resolve();
              }
            };
            pc.addEventListener("icegatheringstatechange", check);
            pc.addEventListener("icecandidate", check);
            setTimeout(resolve, 3000);
          });
          return pc.localDescription.sdp;
        }, sdp);
        sendJson(res, 200, { sdp: answerSdp });
        return;
      }
      if (req.method === "POST" && req.url === "/candidate") {
        const { candidate } = await readJson(req);
        if (candidate && candidate.candidate) {
          await page.evaluate(async (c) => {
            try {
              await window.__rxPc.addIceCandidate(c);
            } catch {}
          }, candidate);
        }
        sendJson(res, 200, { ok: true });
        return;
      }
      if (req.method === "GET" && req.url === "/stats") {
        const data = await page.evaluate(async () => {
          const pc = window.__rxPc;
          const stats = await pc.getStats();
          let inbound = null;
          let pairId = null;
          const all = new Map();
          stats.forEach((r) => {
            all.set(r.id, r);
            if (r.type === "transport" && r.selectedCandidatePairId) pairId = r.selectedCandidatePairId;
            if (r.type === "inbound-rtp" && r.kind === "video") {
              if (!inbound || (r.packetsReceived || 0) > (inbound.packetsReceived || 0)) inbound = r;
            }
          });
          const pair = pairId ? all.get(pairId) : null;
          const local = pair ? all.get(pair.localCandidateId) : null;
          return {
            connectionState: pc.connectionState,
            selectedLocalPort: local?.port ?? null,
            inbound: inbound && {
              packetsReceived: inbound.packetsReceived ?? 0,
              framesReceived: inbound.framesReceived ?? 0,
              framesDecoded: inbound.framesDecoded ?? 0,
              keyFramesDecoded: inbound.keyFramesDecoded ?? 0,
              framesDropped: inbound.framesDropped ?? 0,
              freezeCount: inbound.freezeCount ?? 0,
              totalFreezesDuration: inbound.totalFreezesDuration ?? 0,
              jitterBufferDelay: inbound.jitterBufferDelay ?? 0,
              jitterBufferEmittedCount: inbound.jitterBufferEmittedCount ?? 0,
              jitterBufferTargetDelay: inbound.jitterBufferTargetDelay ?? 0,
              jitterBufferMinimumDelay: inbound.jitterBufferMinimumDelay ?? 0,
              frameWidth: inbound.frameWidth ?? 0,
              frameHeight: inbound.frameHeight ?? 0,
            },
          };
        });
        sendJson(res, 200, data);
        return;
      }
      if (req.method === "POST" && req.url === "/close") {
        sendJson(res, 200, { ok: true });
        setTimeout(shutdown, 20);
        return;
      }
      sendJson(res, 404, { error: "not found" });
    } catch (e) {
      sendJson(res, 500, { error: String(e) });
    }
  });

  server.listen(port, host, () => {
    console.log(`chrome-receiver listening on http://${host}:${port}`);
  });
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
