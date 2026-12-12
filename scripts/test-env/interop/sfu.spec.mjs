// SFU simulcast layer switching, WHIP/WHEP ingest & playback, rtci 3-layer simulcast sending,
// and rtci VP9 L3T3 SVC sending browser interop cells (issues #103 & #107).
//
// Every skip goes through na.mjs with its kind and citation (gate.mjs fails an uncited one).
import { test, expect } from "@playwright/test";
import { naBrowser, naEnv, skipUnlessCodec } from "./na.mjs";
import {
  WS,
  MEDIA,
  setupPage,
  fixtureExists,
  spawnSfu,
  spawnWhipClient,
  capToBrowserPort,
} from "./common.mjs";

setupPage();

async function whipOrWhepExchange(endpointUrl, offerSdp, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const res = await fetch(endpointUrl, {
      method: "POST",
      headers: { "Content-Type": "application/sdp" },
      body: offerSdp,
    });
    if (res.status === 409) {
      const retry = Number(res.headers.get("retry-after") || "1");
      await new Promise((r) => setTimeout(r, Math.min(1000, Math.max(200, retry * 500))));
      continue;
    }
    const text = await res.text();
    if (res.status !== 201) {
      throw new Error(`POST ${endpointUrl} failed with ${res.status}: ${text}`);
    }
    const location = res.headers.get("location");
    if (!location) throw new Error(`POST ${endpointUrl} 201 missing Location header`);
    const sessionUrl = new URL(location, endpointUrl).toString();
    return {
      status: res.status,
      sessionUrl,
      sessionId: sessionUrl.split("/").pop(),
      etag: res.headers.get("etag"),
      answerSdp: text,
    };
  }
  throw new Error(`POST ${endpointUrl} stayed 409 (not live) past ${timeoutMs}ms`);
}

function parseLayers(text) {
  const layers = {};
  const subscribers = {};
  for (const line of text.split(/\r?\n/)) {
    let m = line.match(/^layer "([^"]*)": (\d+) kbit\/s/);
    if (m) {
      layers[m[1]] = Number(m[2]);
      continue;
    }
    m = line.match(/^(\S+): forwarding (Some\("([^"]*)"\)|None), target (Some\("([^"]*)"\)|None)/);
    if (m) {
      subscribers[m[1]] = {
        current: m[3] ?? null,
        target: m[5] ?? null,
      };
    }
  }
  return { layers, subscribers };
}

async function waitForLayers(sfuUrl, predicate, timeoutMs = 15_000, what = "SFU layers") {
  const deadline = Date.now() + timeoutMs;
  let lastText = "";
  while (Date.now() < deadline) {
    const res = await fetch(`${sfuUrl}/layers`);
    if (res.ok) {
      lastText = await res.text();
      const parsed = parseLayers(lastText);
      if (predicate(parsed)) return parsed;
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`timed out waiting for ${what}; last /layers:\n${lastText}`);
}

async function openWhepSubscriber(page, sfuUrl, key, { video = true, audio = false } = {}) {
  const offerSdp = await page.evaluate(
    async ([key, video, audio]) => {
      window.__sfuPeers = window.__sfuPeers || {};
      const pc = new RTCPeerConnection();
      if (video) {
        const tr = pc.addTransceiver("video", { direction: "recvonly" });
        Interop.prefer(tr, "video", "video/VP8");
      }
      if (audio) {
        pc.addTransceiver("audio", { direction: "recvonly" });
      }
      const stream = new MediaStream();
      const el = document.createElement(video ? "video" : "audio");
      el.muted = true;
      el.autoplay = true;
      el.playsInline = true;
      el.srcObject = stream;
      document.body.appendChild(el);
      const state = { pc, el, lastFrameAt: null, maxGapMs: 0, frameCount: 0 };
      if (video && typeof el.requestVideoFrameCallback === "function") {
        const onFrame = (now) => {
          if (state.lastFrameAt !== null) {
            state.maxGapMs = Math.max(state.maxGapMs, now - state.lastFrameAt);
          }
          state.lastFrameAt = now;
          state.frameCount++;
          el.requestVideoFrameCallback(onFrame);
        };
        el.requestVideoFrameCallback(onFrame);
      }
      pc.ontrack = (e) => {
        stream.addTrack(e.track);
        el.play().catch(() => {});
      };
      await pc.setLocalDescription(await pc.createOffer());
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
      window.__sfuPeers[key] = state;
      return pc.localDescription.sdp;
    },
    [key, video, audio],
  );

  const session = await whipOrWhepExchange(`${sfuUrl}/whep`, offerSdp);

  const localUdpPort = await page.evaluate(
    async ([key, answerSdp]) => {
      const { pc } = window.__sfuPeers[key];
      await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });
      await Interop.until(
        () => pc.connectionState === "connected" || (pc.connectionState === "failed" && "failed"),
        20_000,
        `WHEP ${key} connected`,
      ).then((v) => {
        if (v === "failed") throw new Error(`WHEP ${key} failed`);
      });
      const sel = await Interop.selectedPair(pc);
      return sel?.local?.port ?? null;
    },
    [key, session.answerSdp],
  );

  return { ...session, key, localUdpPort };
}

async function subscriberStats(page, key) {
  return page.evaluate(async (key) => {
    const st = window.__sfuPeers[key];
    const video = await Interop.inbound(st.pc, "video");
    const audio = await Interop.inbound(st.pc, "audio");
    return {
      video: video && {
        framesDecoded: video.framesDecoded ?? 0,
        keyFramesDecoded: video.keyFramesDecoded ?? 0,
        frameWidth: video.frameWidth ?? 0,
        frameHeight: video.frameHeight ?? 0,
        freezeCount: video.freezeCount ?? 0,
        totalFreezesDuration: video.totalFreezesDuration ?? 0,
        packetsReceived: video.packetsReceived ?? 0,
      },
      audio: audio && {
        packetsReceived: audio.packetsReceived ?? 0,
        mimeType: audio.mimeType ?? null,
      },
      maxGapMs: st.maxGapMs,
      frameCount: st.frameCount,
    };
  }, key);
}

async function resetGapTracker(page, key) {
  await page.evaluate((key) => {
    const st = window.__sfuPeers[key];
    if (st) {
      st.lastFrameAt = null;
      st.maxGapMs = 0;
    }
  }, key);
}

async function closeAllSfuPeers(page) {
  await page.evaluate(() => {
    for (const st of Object.values(window.__sfuPeers || {})) {
      try {
        st.pc.getSenders().forEach((s) => s.track && s.track.stop());
        st.pc.close();
      } catch {}
    }
    window.__sfuPeers = {};
  });
}

test.describe.serial("SFU, WHIP/WHEP, simulcast and SVC", () => {
  test("SFU simulcast: two subscribers on differently capped links receive different layers and switch without >1s freeze", async ({ page }) => {
    const project = test.info().project.name;
    naBrowser(
      project !== "chromium",
      "SFU 3-layer simulcast bandwidth-capped layer-switching cell requires Chromium's VP8 simulcast + video-layers-allocation00 + TWCC stack",
      "WebKit encodes a single full-resolution stream instead of 3 simulcast layers (webrtc.spec.mjs), and Firefox omits video-layers-allocation00 and CPU-throttles 720p 3-layer simulcast in the headless container",
    );
    test.setTimeout(90_000);
    const slot = test.info().parallelIndex;
    const sfu = await spawnSfu(18100 + slot * 20 + 1, 25100 + slot * 20 + 1);
    let restoreCap = null;
    let pubSession = null;
    let subA = null;
    let subB = null;
    try {
      // Browser publishes 3-layer VP8 simulcast via WHIP.
      const pubOffer = await page.evaluate(async () => {
        window.__sfuPeers = window.__sfuPeers || {};
        const pc = new RTCPeerConnection();
        const track = Interop.canvasStream(1280, 720).getVideoTracks()[0];
        const tr = pc.addTransceiver(track, {
          direction: "sendonly",
          sendEncodings: [
            { rid: "q", scaleResolutionDownBy: 4.0, maxBitrate: 100_000 },
            { rid: "h", scaleResolutionDownBy: 2.0, maxBitrate: 350_000 },
            { rid: "f", maxBitrate: 1_000_000 },
          ],
        });
        Interop.prefer(tr, "video", "video/VP8");
        try {
          const p = tr.sender.getParameters();
          p.degradationPreference = "maintain-resolution";
          await tr.sender.setParameters(p);
        } catch {}
        await pc.setLocalDescription(await pc.createOffer());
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
        window.__sfuPeers.pub = { pc };
        return pc.localDescription.sdp;
      });

      pubSession = await whipOrWhepExchange(`${sfu.url}/whip`, pubOffer);
      await page.evaluate(async (answerSdp) => {
        const { pc } = window.__sfuPeers.pub;
        await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });
        await Interop.until(() => pc.connectionState === "connected", 20_000, "WHIP publisher connected");
      }, pubSession.answerSdp);

      const liveLayers = await waitForLayers(
        sfu.url,
        (p) => "q" in p.layers && ("h" in p.layers || "f" in p.layers),
        20_000,
        "simulcast layers q + (h or f) on SFU",
      );
      const highRid = "f" in liveLayers.layers ? "f" : "h";

      // Subscriber A (uncapped) and Subscriber B (capped at 180 kbit/s on open-b eth0 band 1:5).
      subA = await openWhepSubscriber(page, sfu.url, "subA", { video: true, audio: false });
      subB = await openWhepSubscriber(page, sfu.url, "subB", { video: true, audio: false });
      expect(subB.localUdpPort, "subB local UDP port").toBeGreaterThan(0);
      restoreCap = capToBrowserPort(subB.localUdpPort, "1:5", 0);

      // Wait for SFU GCC + up_hold (2s) to place Sub A on a higher layer than capped Sub B.
      const diverged = await waitForLayers(
        sfu.url,
        (p) => {
          const a = p.subscribers[subA.sessionId]?.current;
          const b = p.subscribers[subB.sessionId]?.current;
          return b === "q" && (a === "h" || a === "f");
        },
        25_000,
        "Sub A on h/f and capped Sub B on q",
      );

      // Verify decoded resolutions differ as expected.
      let statsA = null;
      let statsB = null;
      const resDeadline = Date.now() + 10_000;
      while (Date.now() < resDeadline) {
        statsA = await subscriberStats(page, "subA");
        statsB = await subscriberStats(page, "subB");
        if (
          (statsA.video?.framesDecoded ?? 0) >= 15 &&
          (statsB.video?.framesDecoded ?? 0) >= 15 &&
          (statsA.video?.frameWidth ?? 0) > (statsB.video?.frameWidth ?? 0)
        ) {
          break;
        }
        await new Promise((r) => setTimeout(r, 250));
      }
      expect(statsA.video.frameWidth, JSON.stringify({ diverged, statsA, statsB })).toBeGreaterThan(
        statsB.video.frameWidth,
      );

      // Now switch Sub A down to q and back up to highRid, verifying no freeze > 1s.
      const freezesBefore = statsA.video.totalFreezesDuration;
      await resetGapTracker(page, "subA");

      const downRes = await fetch(`${sfu.url}/layer/${subA.sessionId}?rid=q`, { method: "POST" });
      expect(downRes.status).toBe(204);
      const afterDownBase = (await subscriberStats(page, "subA")).video.framesDecoded;
      const downDeadline = Date.now() + 10_000;
      let afterDown = null;
      while (Date.now() < downDeadline) {
        afterDown = await subscriberStats(page, "subA");
        if (afterDown.video.frameWidth <= 360 && afterDown.video.framesDecoded >= afterDownBase + 10) {
          break;
        }
        await new Promise((r) => setTimeout(r, 150));
      }
      expect(afterDown.video.frameWidth, JSON.stringify(afterDown)).toBeLessThanOrEqual(360);

      const upRes = await fetch(`${sfu.url}/layer/${subA.sessionId}?rid=${highRid}`, { method: "POST" });
      expect(upRes.status).toBe(204);
      const afterUpBase = afterDown.video.framesDecoded;
      const upDeadline = Date.now() + 10_000;
      let afterUp = null;
      while (Date.now() < upDeadline) {
        afterUp = await subscriberStats(page, "subA");
        if (afterUp.video.frameWidth > 360 && afterUp.video.framesDecoded >= afterUpBase + 10) {
          break;
        }
        await new Promise((r) => setTimeout(r, 150));
      }
      expect(afterUp.video.frameWidth, JSON.stringify(afterUp)).toBeGreaterThan(360);
      const freezeDeltaSec = afterUp.video.totalFreezesDuration - freezesBefore;
      console.log(
        `[${project}] SFU simulcast switch: diverged=${JSON.stringify(diverged.subscribers)}, ` +
          `downW=${afterDown.video.frameWidth}, upW=${afterUp.video.frameWidth}, ` +
          `maxGapMs=${Math.round(afterUp.maxGapMs)}, freezeDeltaSec=${freezeDeltaSec.toFixed(3)}`,
      );
      expect(afterUp.maxGapMs, `freeze > 1s during SFU layer switch: ${JSON.stringify(afterUp)}`).toBeLessThan(1000);
      expect(freezeDeltaSec, `totalFreezesDuration delta > 1s`).toBeLessThanOrEqual(1.0);
    } finally {
      if (restoreCap) restoreCap();
      for (const s of [subA, subB, pubSession]) {
        if (s?.sessionUrl) await fetch(s.sessionUrl, { method: "DELETE" }).catch(() => {});
      }
      await closeAllSfuPeers(page);
      await sfu.stop();
    }
  });

  test("WHIP ingest and WHEP playback", async ({ page }) => {
    await skipUnlessCodec(page, "video", "video/VP8", "receiver");
    await skipUnlessCodec(page, "audio", "audio/opus", "receiver");
    naEnv(
      !fixtureExists("vp8.ivf") || !fixtureExists("opus.ogg"),
      "the test image is missing vp8.ivf or opus.ogg",
      "entry.sh generates vp8.ivf and opus.ogg into RTC_TESTENV_MEDIA",
    );
    test.setTimeout(60_000);
    const slot = test.info().parallelIndex;
    const sfu = await spawnSfu(18100 + slot * 20 + 2, 25100 + slot * 20 + 2);
    const whip = spawnWhipClient([
      "--url", `${sfu.url}/whip`,
      "--ip", "203.0.113.50",
      "--video", `${MEDIA}/vp8.ivf`,
      "--audio", `${MEDIA}/opus.ogg`,
    ]);
    let sub = null;
    try {
      await waitForLayers(sfu.url, (p) => Object.keys(p.layers).length > 0, 15_000, "WHIP ingest live");
      sub = await openWhepSubscriber(page, sfu.url, "whep", { video: true, audio: true });
      const deadline = Date.now() + 20_000;
      let stats = null;
      while (Date.now() < deadline) {
        stats = await subscriberStats(page, "whep");
        if ((stats.video?.framesDecoded ?? 0) > 30 && (stats.audio?.packetsReceived ?? 0) > 100) {
          break;
        }
        await new Promise((r) => setTimeout(r, 250));
      }
      expect(
        stats?.video?.framesDecoded ?? 0,
        `WHEP video frames decoded (whip logs: ${whip.logs()})`,
      ).toBeGreaterThan(30);
      expect(
        stats?.audio?.packetsReceived ?? 0,
        `WHEP audio packets received (whip logs: ${whip.logs()})`,
      ).toBeGreaterThan(100);

      const delRes = await fetch(sub.sessionUrl, { method: "DELETE" });
      expect(delRes.status).toBe(200);
      sub = null;

      await whip.stop();
      expect(whip.logs(), "whip-client should tear down with DELETE").toMatch(/DELETE: 200/);
    } finally {
      if (sub?.sessionUrl) await fetch(sub.sessionUrl, { method: "DELETE" }).catch(() => {});
      await whip.stop();
      await closeAllSfuPeers(page);
      await sfu.stop();
    }
  });

  test("rtci sends 3-layer simulcast that browser decodes and switches between", async ({ page }) => {
    const project = test.info().project.name;
    naBrowser(
      project !== "chromium",
      "3-layer simulcast resolution-switching verification with requestVideoFrameCallback targets Chromium",
      "Chromium exposes requestVideoFrameCallback and per-layer frameWidth/freezeCount metrics across mid-stream VP8 resolution changes",
    );
    await skipUnlessCodec(page, "video", "video/VP8", "receiver");
    naEnv(
      !fixtureExists("vp8-q.ivf") || !fixtureExists("vp8-h.ivf") || !fixtureExists("vp8-f.ivf"),
      "the test image is missing aligned VP8 simulcast fixtures (vp8-q.ivf, vp8-h.ivf, vp8-f.ivf)",
      "entry.sh generates vp8-q.ivf (320x180), vp8-h.ivf (640x360), vp8-f.ivf (1280x720)",
    );
    test.setTimeout(90_000);
    const slot = test.info().parallelIndex;
    const sfu = await spawnSfu(18100 + slot * 20 + 3, 25100 + slot * 20 + 3);
    const whip = spawnWhipClient([
      "--url", `${sfu.url}/whip`,
      "--ip", "203.0.113.50",
      "--simulcast", `q:${MEDIA}/vp8-q.ivf,h:${MEDIA}/vp8-h.ivf,f:${MEDIA}/vp8-f.ivf`,
    ]);
    let sub = null;
    try {
      await waitForLayers(
        sfu.url,
        (p) => ["q", "h", "f"].every((rid) => rid in p.layers),
        15_000,
        "all 3 simulcast layers q, h, f from whip-client",
      );
      sub = await openWhepSubscriber(page, sfu.url, "simSub", { video: true, audio: false });

      // Wait for initial decoded frames before timing switches.
      const initDeadline = Date.now() + 15_000;
      let initStats = null;
      while (Date.now() < initDeadline) {
        initStats = await subscriberStats(page, "simSub");
        if ((initStats.video?.framesDecoded ?? 0) >= 15) break;
        await new Promise((r) => setTimeout(r, 150));
      }
      expect(initStats?.video?.framesDecoded ?? 0).toBeGreaterThanOrEqual(15);

      const freezesBefore = initStats.video.totalFreezesDuration;
      await resetGapTracker(page, "simSub");

      const expectedWidths = { q: 320, h: 640, f: 1280 };
      const observedWidths = [];
      let prevDecoded = initStats.video.framesDecoded;
      for (const rid of ["q", "h", "f", "q"]) {
        const res = await fetch(`${sfu.url}/layer/${sub.sessionId}?rid=${rid}`, { method: "POST" });
        expect(res.status).toBe(204);
        const wantW = expectedWidths[rid];
        const stepDeadline = Date.now() + 12_000;
        let st = null;
        while (Date.now() < stepDeadline) {
          st = await subscriberStats(page, "simSub");
          if (st.video.frameWidth === wantW && st.video.framesDecoded >= prevDecoded + 15) {
            break;
          }
          await new Promise((r) => setTimeout(r, 150));
        }
        expect(st.video.frameWidth, `layer ${rid}: ${JSON.stringify(st)}`).toBe(wantW);
        observedWidths.push(st.video.frameWidth);
        prevDecoded = st.video.framesDecoded;
      }

      const finalStats = await subscriberStats(page, "simSub");
      const freezeDeltaSec = finalStats.video.totalFreezesDuration - freezesBefore;
      console.log(
        `[${project}] rtci 3-layer simulcast switch: widths=${JSON.stringify(observedWidths)}, ` +
          `maxGapMs=${Math.round(finalStats.maxGapMs)}, freezeDeltaSec=${freezeDeltaSec.toFixed(3)}`,
      );
      expect(observedWidths).toEqual([320, 640, 1280, 320]);
      expect(finalStats.maxGapMs, JSON.stringify(finalStats)).toBeLessThan(1000);
      expect(freezeDeltaSec, JSON.stringify(finalStats)).toBeLessThanOrEqual(1.0);
    } finally {
      if (sub?.sessionUrl) await fetch(sub.sessionUrl, { method: "DELETE" }).catch(() => {});
      await whip.stop();
      await closeAllSfuPeers(page);
      await sfu.stop();
    }
  });

  test("rtci sends L3T3 SVC VP9 that browser decodes and switches between", async ({ page }) => {
    const project = test.info().project.name;
    naBrowser(
      project !== "chromium",
      "VP9 L3T3 SVC + AOM Dependency Descriptor verification targets Chromium",
      "Chromium negotiates AOM Dependency Descriptor and decodes flexible-mode VP9 L3T3 spatial/temporal switching; Firefox does not negotiate Dependency Descriptor",
    );
    await skipUnlessCodec(page, "video", "video/VP9", "receiver");
    test.setTimeout(90_000);

    const r = await page.evaluate(async (ws) => {
      const s = await Interop.open(ws, { media: "send-svc", video: "VP9" });
      const tr = s.pc.addTransceiver("video", { direction: "recvonly" });
      Interop.prefer(tr, "video", "video/VP9");
      s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
      await s.negotiate();
      await s.connected();

      const firstReport = await s.report();
      if ((firstReport.errors || []).some((e) => /libvpx|pipeline/i.test(e))) {
        s.close();
        return { envError: firstReport.errors.join("; "), report: firstReport };
      }

      const waitStep = async (wantWidth, minDeltaFrames, label) => {
        const before = (await Interop.inbound(s.pc, "video"))?.framesDecoded || 0;
        return Interop.until(async () => {
          const v = await Interop.inbound(s.pc, "video");
          return v && v.frameWidth === wantWidth && v.framesDecoded >= before + minDeltaFrames && v;
        }, 20_000, `${label} (${wantWidth}px, +${minDeltaFrames} frames)`).catch(async (e) => ({
          error: String(e),
          last: await Interop.inbound(s.pc, "video"),
        }));
      };

      const steps = [];
      steps.push({ target: [2, 2], result: await waitStep(1280, 15, "L3T3 (2,2)") });

      s.send({ type: "svc-target", spatial: 1, temporal: 2 });
      steps.push({ target: [1, 2], result: await waitStep(640, 15, "L3T3 (1,2)") });

      s.send({ type: "svc-target", spatial: 0, temporal: 0 });
      steps.push({ target: [0, 0], result: await waitStep(320, 8, "L3T3 (0,0)") });

      s.send({ type: "svc-target", spatial: 2, temporal: 2 });
      steps.push({ target: [2, 2], result: await waitStep(1280, 15, "L3T3 (2,2) back") });

      const report = await s.report();
      s.close();
      return { steps, report, errors: s.errors };
    }, WS);

    naEnv(
      !!r.envError,
      `VP9 L3T3 SVC encoder unavailable in test environment: ${r.envError}`,
      "rtci-video libvpx backend requires libvpx.so.9..12 at runtime",
    );
    expect(r.errors, JSON.stringify(r)).toEqual([]);
    expect(r.report.errors, JSON.stringify(r)).toEqual([]);
    expect(r.report.svc?.pictures ?? 0, JSON.stringify(r.report.svc)).toBeGreaterThan(0);
    for (const step of r.steps) {
      expect(step.result.error, JSON.stringify(step)).toBeUndefined();
    }
    expect(r.steps.map((s) => s.result.frameWidth)).toEqual([1280, 640, 320, 1280]);
  });
});
