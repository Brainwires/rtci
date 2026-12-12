// Browser <-> rtci interop beyond plain media and data: Cryptex, loss recovery with a
// browser sender, TURN relay, ICE-TCP, the browser as the answerer, transceiver stop and m-line
// reuse, direction changes, rollback and glare, large messages, a wrong fingerprint either way,
// simulcast with RTX, the browser's getStats() against the Rust side's counters, a
// transport per section when the browser's offer is not bundled, and max-bundle with audio,
// video and a data channel from either side.
//
// Every skip goes through na.mjs with its kind and citation (gate.mjs fails an uncited one).
import { test, expect } from "@playwright/test";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { naBrowser, naEnv } from "./na.mjs";
import {
  WS, TURN, RTCI_TURN_UDP, RTCI_TURN_TCP, setupPage, rustUdpPort, impair, netemDrops,
  impairJitter, netemJitterDrops, impairFromRust, netemDropsFromRust, unlessOffFormat, impairToOpenBPort,
} from "./common.mjs";

setupPage();

// ---- Cryptex (RFC 9335) ----

test("cryptex: header extensions encrypted both ways", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    // webrtc-extensions: RTCConfiguration.rtpHeaderEncryptionPolicy. A browser that does not
    // know the member ignores it, and its offer then carries no a=cryptex.
    const s = await Interop.open(
      ws,
      { media: "reflect", video: "VP8", cryptex: "require" },
      { rtc: { rtpHeaderEncryptionPolicy: "negotiate" } },
    );
    const tr = s.pc.addTransceiver(Interop.canvasStream().getVideoTracks()[0], { direction: "sendrecv" });
    Interop.prefer(tr, "video", "video/VP8");
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    await s.makeOffer();
    const offered = /^a=cryptex\r?$/m.test(s.pc.localDescription.sdp);
    if (!offered) {
      s.close();
      return { offered };
    }
    await s.sendOffer();
    await s.connected();
    const rtp = await Interop.until(async () => {
      const r = await Interop.inbound(s.pc, "video");
      return r && r.framesDecoded > 15 && r;
    }, 25000, "15 decoded frames").catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "video") }));
    const report = await s.report();
    const answered = /^a=cryptex\r?$/m.test(s.pc.remoteDescription.sdp);
    s.close();
    return { offered, answered, rtp, cryptex: report.cryptex, errors: report.errors };
  }, WS);
  naBrowser(
    !r.offered,
    "this browser does not offer Cryptex",
    "its own offer, made with rtpHeaderEncryptionPolicy \"negotiate\", has no a=cryptex (RFC 9335 section 4)",
  );
  expect(r.answered, "the Rust answer must carry a=cryptex when the offer did").toBe(true);
  expect(r.cryptex, JSON.stringify(r)).toBe(true);
  expect(r.rtp.error, JSON.stringify(r)).toBeUndefined();
  expect(r.errors).toEqual([]);
});

// ---- loss recovery with a browser sender (NACK + RTX, RFC 4585 / RFC 4588) ----

// One attempt of the cell below: the call, 12 s under netem, and what both sides counted.
// The video's payload types are sampled with the other figures (Interop.codecView), and
// `offPt` is what Rust received on a payload type the browser's offer does not have, and
// `notInAnswer` on one the answer does not have either (common.mjs unlessOffFormat).
async function lossRecoveryAttempt(page) {
  await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "reflect", video: "VP8" });
    window.S = s;
    const tr = s.pc.addTransceiver(Interop.canvasStream(640, 480).getVideoTracks()[0], { direction: "sendrecv" });
    Interop.prefer(tr, "video", "video/VP8");
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    await s.negotiate();
    await s.connected();
  }, WS);
  const answer = await page.evaluate(() => S.pc.remoteDescription.sdp);
  const dropsBefore = netemDrops();
  const dropsToBrowserBefore = netemDropsFromRust();
  const restore = impair(rustUdpPort(answer));
  // Both legs lose: the browser's video to Rust (the browser repairs it) and what Rust sends
  // back (Rust repairs it). Only a packet Rust sent and the path lost is one Rust necessarily
  // holds when the browser asks for it again.
  const restoreToBrowser = impairFromRust(rustUdpPort(answer));
  let r;
  try {
    r = await page.evaluate(async () => {
      // The browser's receive side of Rust's video (webrtc-stats inbound-rtp), read when the
      // loss starts, half-way and at the end: Rust sends back what it receives, in arrival
      // order, so every packet netem took from the browser's video is a hole in what the
      // browser receives until Rust's repair of it arrives and is sent back.
      const pick = (x) =>
        x && {
          packetsReceived: x.packetsReceived,
          packetsLost: x.packetsLost,
          nackCount: x.nackCount,
          retransmittedPacketsReceived: x.retransmittedPacketsReceived,
          retransmittedBytesReceived: x.retransmittedBytesReceived,
          pliCount: x.pliCount,
          firCount: x.firCount,
          framesDecoded: x.framesDecoded,
          keyFramesDecoded: x.keyFramesDecoded,
          framesDropped: x.framesDropped,
          freezeCount: x.freezeCount,
          totalFreezesDuration: x.totalFreezesDuration,
        };
      // The browser's own send side (webrtc-stats), read with the receive side, so a short
      // span says where the browser's video stopped: its source (media-source `frames`), its
      // encoder and packetizer (outbound-rtp), or its transport (the selected candidate pair:
      // STUN checks and consent answered, the bandwidth it estimates; the ICE and connection
      // states).
      const sendSide = async () => {
        const stats = await S.pc.getStats();
        let source = null;
        let enc = null;
        let transport = null;
        stats.forEach((x) => {
          if (x.type === "media-source" && x.kind === "video") source = x;
          if (x.type === "outbound-rtp" && x.kind === "video") enc = x;
          if (x.type === "transport" && !transport) transport = x;
        });
        const pair = transport?.selectedCandidatePairId && stats.get(transport.selectedCandidatePairId);
        return {
          t: Math.round(performance.now()),
          ice: S.pc.iceConnectionState,
          connection: S.pc.connectionState,
          sourceFrames: source?.frames,
          sourceFramesPerSecond: source?.framesPerSecond,
          framesEncoded: enc?.framesEncoded,
          framesPerSecond: enc?.framesPerSecond,
          packetsSent: enc?.packetsSent,
          retransmittedPacketsSent: enc?.retransmittedPacketsSent,
          targetBitrate: enc?.targetBitrate,
          qualityLimitationReason: enc?.qualityLimitationReason,
          totalPacketSendDelay: enc?.totalPacketSendDelay,
          active: enc?.active,
          pairChanges: transport?.selectedCandidatePairChanges,
          pair: pair && {
            state: pair.state,
            packetsSent: pair.packetsSent,
            packetsReceived: pair.packetsReceived,
            requestsSent: pair.requestsSent,
            responsesReceived: pair.responsesReceived,
            consentRequestsSent: pair.consentRequestsSent,
            availableOutgoingBitrate: pair.availableOutgoingBitrate,
            currentRoundTripTime: pair.currentRoundTripTime,
          },
        };
      };
      const inbound = [pick(await Interop.inbound(S.pc, "video"))];
      const sending = [await sendSide()];
      const views = [await Interop.codecView(S.pc)];
      await Interop.sleep(6000);
      inbound.push(pick(await Interop.inbound(S.pc, "video")));
      sending.push(await sendSide());
      views.push(await Interop.codecView(S.pc));
      await Interop.sleep(6000);
      inbound.push(pick(await Interop.inbound(S.pc, "video")));
      sending.push(await sendSide());
      views.push(await Interop.codecView(S.pc));
      let out = null;
      (await S.pc.getStats()).forEach((x) => {
        if (x.type === "outbound-rtp" && x.kind === "video") out = x;
      });
      const report = await S.report();
      const offPt = Interop.receivedOutside(report, S.pc.localDescription.sdp);
      const notInAnswer = Interop.receivedOutside(report, S.pc.remoteDescription.sdp);
      const defaults = offPt.length ? await Interop.defaultCodecLines("video") : null;
      return {
        out, inbound, sending, report, views, offPt, notInAnswer, defaults, descriptions: S.descriptions,
        rtx: Interop.mlines(S.pc.remoteDescription.sdp)[0].rtx,
      };
    });
  } finally {
    restore();
    restoreToBrowser();
  }
  const drops = netemDrops() - dropsBefore;
  const dropsToBrowser = netemDropsFromRust() - dropsToBrowserBefore;
  await page.evaluate(() => S.close());
  return { r, drops, dropsToBrowser };
}

test("loss recovery: NACK and RTX repair a browser's video under netem", async ({ page }) => {
  // Room for the second attempt of a WebKit payload type switch.
  test.setTimeout(120_000);
  const { r, drops, dropsToBrowser } = await unlessOffFormat(page, await lossRecoveryAttempt(page), lossRecoveryAttempt);
  expect(drops, "netem dropped nothing: the filter did not apply").toBeGreaterThan(0);
  expect(dropsToBrowser, "netem dropped nothing on the way to the browser: the filter did not apply").toBeGreaterThan(0);
  expect(r.rtx, "the Rust answer negotiates no RTX for the video").toBe(true);
  const video = r.report.coverage.filter((c) => c.key.startsWith("video:"));
  expect(video.length, JSON.stringify(r.report.coverage)).toBeGreaterThan(0);
  const v = video.reduce((a, b) => (b.span > a.span ? b : a));
  // Enough packets that 5% loss drops several: Chromium and WebKit send 30+ a second from the
  // canvas, Firefox about 20 (250 in the run, a 200-packet span once the newest 50 are left out).
  // A short span comes with the browser's own count of what it encoded and sent (webrtc-stats
  // outbound-rtp), so a failure says whether its encoder stalled or its packets went missing.
  const sent = r.out && {
    packetsSent: r.out.packetsSent,
    framesEncoded: r.out.framesEncoded,
    framesSent: r.out.framesSent,
    keyFramesEncoded: r.out.keyFramesEncoded,
    targetBitrate: r.out.targetBitrate,
    qualityLimitationReason: r.out.qualityLimitationReason,
    pliCount: r.out.pliCount,
    firCount: r.out.firCount,
    nackCount: r.out.nackCount,
  };
  // With it, the browser's send side at the start, middle and end of the window, and what
  // crossed Rust's socket each second of the session (`wireTimeline`, its age at the report
  // `wireTimelineNow`; the window is its last 12 s): in WebKit run 46889437754 the source
  // gave 4, 167 and 330 frames while the encoder stopped at 25 frames and 48 packets before
  // the middle, its target 1 Mbit/s and quality "none"; this says whether the transport and
  // Rust's RTCP went on meanwhile.
  expect(
    v.span,
    JSON.stringify({
      ...v,
      browser: sent,
      sending: r.sending,
      wireTimelineNow: r.report.wireTimelineNow,
      wireTimeline: r.report.wireTimeline,
    }),
  ).toBeGreaterThan(150);
  // After repair nothing older than the newest 50 packets may still be missing.
  expect(v.missing / v.span, `still missing after NACK/RTX: ${JSON.stringify(v)}`).toBeLessThan(0.005);
  // The browser saw our NACKs and answered them (webrtc-stats: nackCount,
  // retransmittedPacketsSent; checked where the browser reports them).
  if (r.out?.nackCount !== undefined) expect(r.out.nackCount, JSON.stringify(r.out)).toBeGreaterThan(0);
  if (r.out?.retransmittedPacketsSent !== undefined) {
    expect(r.out.retransmittedPacketsSent, JSON.stringify(r.out)).toBeGreaterThan(0);
  }
  // The other way: the browser asked Rust for the packets missing from what Rust sent back,
  // Rust's NACK responder repaired them (RFC 4588; an ordinary loss, a round trip old, is
  // never declined as useless), and the browser kept decoding.
  //
  // The repairs are the ones of Rust's own losses (netem on the Rust host, `impairFromRust`):
  // Rust holds each such packet when the browser asks for it. A gap that is only relayed (the
  // browser's packet lost on its way to Rust) is no such test: the browser's NACK for it and
  // the browser's own RTX of it (asked for by Rust) cross the same 20 ms of netem, and when the
  // NACK arrives first Rust does not hold the packet yet; the packet then reaches the browser
  // as a late original, which no browser counts as a retransmission. On the 0.2.0 release head
  // and before nack-11 alike, about 93% of the browser's NACKs in that form named packets Rust
  // did not hold yet, 2337 of the 2338 NACKed packets it did hold were answered (the three
  // browsers, 40 runs each), and in 1 run in 40 Firefox counted no retransmission at all.
  //
  // Asserted on both sides: Rust's outbound-rtp (its NACK responder sent RTX), and the
  // browser's inbound-rtp where the browser fills each figure (the line below says which it
  // filled). retransmittedPacketsReceived also counts the padding-only RTX packets of a
  // bandwidth probe (it is above zero before any NACK), so the browser's side is asserted on
  // retransmittedBytesReceived where the browser fills it.
  const [first, mid, last] = r.inbound;
  const rustOut = (r.report.stats?.outbound || []).find((o) => o.kind === "video")?.w3c || {};
  console.log(
    `[${test.info().project.name}] loss recovery, the browser's receive side: ${JSON.stringify({ first, mid, last })}; ` +
      `its send side: ${JSON.stringify(r.sending)}; ` +
      `dropped toward the browser ${dropsToBrowser}; Rust's outbound-rtp: ${JSON.stringify({ nackCount: rustOut.nackCount, retransmittedPacketsSent: rustOut.retransmittedPacketsSent, retransmittedBytesSent: rustOut.retransmittedBytesSent, pliCount: rustOut.pliCount })}; key-frame requests passed to the browser ${r.report.plisForwarded}`,
  );
  expect(rustOut.nackCount || 0, `Rust saw no NACK from the browser: ${JSON.stringify(rustOut)}`).toBeGreaterThan(0);
  expect(rustOut.retransmittedPacketsSent || 0, `Rust's NACK responder retransmitted nothing: ${JSON.stringify(rustOut)}`).toBeGreaterThan(0);
  expect(last, "the browser reports no inbound-rtp for Rust's video").toBeTruthy();
  if (last.nackCount !== undefined) {
    expect(last.nackCount - (first?.nackCount ?? 0), JSON.stringify(r.inbound)).toBeGreaterThan(0);
  }
  const repaired = last.retransmittedBytesReceived !== undefined ? "retransmittedBytesReceived" : "retransmittedPacketsReceived";
  if (last[repaired] !== undefined) {
    expect(
      last[repaired] - (first?.[repaired] ?? 0),
      `the browser received no retransmission from Rust (${repaired}): ${JSON.stringify(r.inbound)}`,
    ).toBeGreaterThan(0);
  }
  if (last.framesDecoded !== undefined) {
    expect(mid.framesDecoded - (first?.framesDecoded ?? 0), JSON.stringify(r.inbound)).toBeGreaterThan(30);
    expect(last.framesDecoded - mid.framesDecoded, JSON.stringify(r.inbound)).toBeGreaterThan(30);
  }
});

// ---- ULPFEC in RED for video (RFC 2198, RFC 5109 section 14.2) ----
//
// Rust is built with `?video_red_ulpfec=1` (`DefaultInterceptorOptions::video_red_ulpfec`, the
// `Chrome` profile's value): video `red` + `ulpfec` are answered and offered, ULPFEC in RED is
// sent and recovered. libwebrtc protects video with ULPFEC when NACK is off (or the round trip
// is long), so the offer Rust receives has no plain `nack` feedback: nobody retransmits, and only FEC brings back what netem drops (run.sh: 20 ms, 5% loss). The engine's
// counts are its report's `fec` (`RTCPeerConnection::fec_stats`) and its W3C stats.

async function skipUnlessRedUlpfec(page) {
  const caps = await page.evaluate(() =>
    ["Sender", "Receiver"].map((side) =>
      (side === "Sender" ? RTCRtpSender : RTCRtpReceiver)
        .getCapabilities("video")
        .codecs.map((c) => c.mimeType.toLowerCase()),
    ),
  );
  const both = caps.every((list) => list.includes("video/red") && list.includes("video/ulpfec"));
  naBrowser(
    !both,
    "this browser has no video RED + ULPFEC",
    'RTCRtpSender / RTCRtpReceiver.getCapabilities("video") lists no video/red or no video/ulpfec',
  );
}

test("ULPFEC in RED from the browser: its FEC rebuilds video netem drops, without NACK, counted by Rust", async ({ page }) => {
  await skipUnlessRedUlpfec(page);
  await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "count" });
    window.S = s;
    s.pc.addTransceiver(Interop.canvasStream(640, 480).getVideoTracks()[0], { direction: "sendonly" });
    await s.negotiate((sdp) => sdp.replace(/^a=rtcp-fb:\d+ nack\r\n/gm, ""));
    await s.connected();
  }, `${WS}/?video_red_ulpfec=1`);
  const answer = await page.evaluate(() => S.pc.remoteDescription.sdp);
  const dropsBefore = netemDrops();
  const restore = impair(rustUdpPort(answer));
  let r;
  try {
    r = await page.evaluate(async () => {
      await Interop.sleep(15000);
      return { report: await S.report() };
    });
  } finally {
    restore();
  }
  const drops = netemDrops() - dropsBefore;
  await page.evaluate(() => S.close());
  expect(drops, "netem dropped nothing: the filter did not apply").toBeGreaterThan(0);
  expect(answer, "the Rust answer keeps red").toMatch(/^a=rtpmap:\d+ red\/90000\r?$/m);
  expect(answer, "the Rust answer keeps ulpfec").toMatch(/^a=rtpmap:\d+ ulpfec\/90000\r?$/m);
  expect(answer, "no NACK: only FEC repairs").not.toMatch(/^a=rtcp-fb:\d+ nack\r?$/m);
  const fec = r.report.fec.received;
  expect(fec.length, JSON.stringify(r.report.fec)).toBeGreaterThan(0);
  const f = fec.reduce((a, b) => (b.fecPacketsInRed > a.fecPacketsInRed ? b : a));
  // The browser sent FEC in RED; the engine took it apart and rebuilt lost packets from it.
  expect(f.fecPacketsInRed, JSON.stringify(f)).toBeGreaterThan(0);
  expect(f.packetsRecovered, `nothing rebuilt by FEC: ${JSON.stringify(f)}`).toBeGreaterThan(0);
  const inbound = r.report.stats.inbound.find((i) => i.ssrc === f.ssrc);
  expect(inbound?.w3c?.fecPacketsReceived, JSON.stringify(inbound)).toBe(f.fecPacketsReceived);
  expect(inbound?.w3c?.fecPacketsDiscarded, JSON.stringify(inbound)).toBe(f.fecPacketsDiscarded);
});

// Rust sends VP8 in RED with ULPFEC (libwebrtc's form: a RED packet of its own per FEC packet,
// in the media stream's sequence space) and the browser rebuilds what was lost. The loss is
// Rust's own (`?drop_video_every=10`): every tenth media packet is discarded at the wire after
// the FEC encoder protected it, so the same packets go every run and a lost frame can only come
// back through FEC. Random netem loss is no good here: with one FEC packet per one-packet frame,
// a frame whose media and FEC packets are both dropped (0.25% of frames at 5%) is gone, and VP8
// without NACK then waits for the next key frame (the fixture's come every 60 frames; a file
// cannot make one on PLI): 23 to 72 of 300 frames went that way from run to run (hosted runs
// 45428686212, 45432068740, 45433145829), against 102 with no FEC at all. NACK is stripped
// from every description either side applies, so nothing is retransmitted.
// Chromium has no FEC members on a video inbound-rtp fed by ULPFEC in RED (libwebrtc fills
// fecPacketsReceived for video from a FlexFEC stream only: media/engine/webrtc_video_engine.cc
// at a222406d, GetVideoReceiverInfo), so the proof is the frames: every frame decoded although
// one packet in ten never arrived (packetsLost says they did not).
test("ULPFEC in RED to the browser: the browser rebuilds the media packets Rust's sender lost, without NACK", async ({ page }) => {
  await skipUnlessRedUlpfec(page);
  await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "send", video: "VP8" });
    window.S = s;
    // No NACK in anything either side applies, renegotiations included: only FEC repairs.
    const withoutNack = (sdp) => sdp.replace(/^a=rtcp-fb:\d+ nack\r\n/gm, "");
    s.mungeAnswer = withoutNack;
    s.mungeRemoteOffer = withoutNack;
    // The browser offers VP8 with red and ulpfec only. An offerer prepares to receive every
    // codec it offered, answered or not, with the feedback it offered for it: Firefox then
    // receives VP9 and AV1 too, from its own codec defaults (plain NACK, whatever the munged
    // text says), and its receive stream takes NACK on if any receive codec has it (Firefox
    // JsepTrack::NegotiateCodecs "addAllCodecs", WebrtcVideoConduit "simply union the
    // (boolean) settings"; its log: `nack: {rtp_history_ms: 1000}`, decoders VP8, VP9, AV1).
    const tr = s.pc.addTransceiver("video", { direction: "recvonly" });
    const keep = ["video/vp8", "video/red", "video/ulpfec"];
    tr.setCodecPreferences(
      RTCRtpReceiver.getCapabilities("video").codecs.filter((c) => keep.includes(c.mimeType.toLowerCase())),
    );
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    // libwebrtc configures its receive stream's NACK from its own description: the offer it
    // applies has none either.
    const offer = await s.pc.createOffer();
    await s.pc.setLocalDescription({ type: "offer", sdp: withoutNack(offer.sdp) });
    await s.sendOffer();
    await s.connected();
  }, `${WS}/?video_red_ulpfec=1&drop_video_every=10`);
  const answer = await page.evaluate(() => S.pc.remoteDescription.sdp);
  const r = await page.evaluate(async () => {
    // The fixture is 300 frames at 30 per second; the rest is margin for the last ones.
    await Interop.sleep(14000);
    let inbound = null;
    (await S.pc.getStats()).forEach((x) => {
      if (x.type === "inbound-rtp" && x.kind === "video") inbound = x;
    });
    return { inbound, report: await S.report() };
  });
  await page.evaluate(() => S.close());
  console.log(`[ulpfec to the browser] inbound-rtp: ${JSON.stringify(r.inbound)}; dropped by Rust: ${r.report.videoDropped}; Rust sent: ${JSON.stringify(r.report.fec?.sent)}; wire: ${JSON.stringify(r.report.wireRtp?.sent)}`);
  expect(answer, "the Rust answer keeps red").toMatch(/^a=rtpmap:\d+ red\/90000\r?$/m);
  expect(answer, "the Rust answer keeps ulpfec").toMatch(/^a=rtpmap:\d+ ulpfec\/90000\r?$/m);
  expect(answer, "no NACK: only FEC repairs").not.toMatch(/^a=rtcp-fb:\d+ nack\r?$/m);
  const frames = r.report.sent.find((o) => /vp8/i.test(o.mime))?.frames ?? 0;
  expect(frames, JSON.stringify(r.report.sent)).toBeGreaterThanOrEqual(300);
  const dropped = r.report.videoDropped;
  expect(dropped, "Rust dropped no media packet").toBeGreaterThanOrEqual(25);
  // Rust saw the loss in the browser's reports and kept sending FEC (FecRate follows it).
  const sent = r.report.fec.sent;
  expect(sent[0]?.fecPacketsSent ?? 0, JSON.stringify(r.report.fec)).toBeGreaterThan(0);
  const i = r.inbound;
  expect(i, "the browser received the video").toBeTruthy();
  expect(i.nackCount ?? 0, `the browser sent NACKs: ${JSON.stringify(i)}`).toBe(0);
  expect(i.retransmittedPacketsReceived ?? 0, `repaired by retransmission: ${JSON.stringify(i)}`).toBe(0);
  // The dropped packets never arrived as such: the browser counts them lost (RFC 3550 6.4.1;
  // libwebrtc does not count a packet rebuilt by FEC as received).
  expect(i.packetsLost, JSON.stringify(i)).toBeGreaterThanOrEqual(dropped);
  // Firefox never decodes the fixture's first group of pictures in this cell, loss or not, FEC
  // or not: with no packet dropped, and with no FEC negotiated at all, it decodes 240 of 300
  // frames, 4 of 5 key frames, discards ~118 packets (the first group's) and logs "No decodable
  // frame ... last decoded frame RTP timestamp <not set>" until the second key frame (hosted
  // runs 45469699452, 45470448769, 45471215562; Chromium decodes 300 in the same runs). That
  // group is left out for Firefox; every frame from its second key frame on must decode.
  const GOP = 60; // the fixture's keyframe-max-dist (entry.sh, hosted-cell.sh)
  const firefox = /^firefox/.test(test.info().project.name);
  const notAtStart = firefox ? GOP : 0;
  if (firefox) expect(i.keyFramesDecoded, JSON.stringify(i)).toBeGreaterThanOrEqual(frames / GOP - 1);
  // Yet every frame was decoded: each lost packet was rebuilt from Rust's FEC. Without that,
  // the first loss of each 60-frame group of pictures stops VP8 until the next key frame.
  expect(i.framesDecoded, `decoded of ${frames} sent: ${JSON.stringify(i)}`).toBeGreaterThanOrEqual(frames - notAtStart - 2);
  expect(i.framesDropped ?? 0, JSON.stringify(i)).toBeLessThanOrEqual(notAtStart + 2);
});

// ---- TURN: relay-only through coturn ----

test("relay only: the browser reaches Rust through coturn", async ({ page }) => {
  const r = await page.evaluate(
    async ([ws, turn]) => {
      const s = await Interop.open(ws, {}, { rtc: { iceServers: [turn], iceTransportPolicy: "relay" } });
      const dc = s.pc.createDataChannel("relay");
      await s.negotiate();
      await s.connected();
      const e = await Interop.echo(dc, 30);
      await e.wait(30, 15000);
      const sel = await Interop.selectedPair(s.pc);
      s.close();
      return { echoed: e.got.length, local: sel?.local, candidates: s.localCandidates };
    },
    [WS, TURN],
  );
  expect(r.candidates.every((c) => / typ relay/.test(c)), JSON.stringify(r.candidates)).toBe(true);
  expect(r.echoed).toBe(30);
  expect(r.local?.candidateType, JSON.stringify(r.local)).toBe("relay");
});

// ---- TURN: relay-only through rtci-turn (examples/turn-server) ----

test("relay only: the browser reaches Rust through rtci-turn", async ({ page }) => {
  const r = await page.evaluate(
    async ([ws, turn]) => {
      const s = await Interop.open(
        ws,
        { media: "reflect", audio: true },
        { rtc: { iceServers: [turn], iceTransportPolicy: "relay" } },
      );
      const dc = s.pc.createDataChannel("relay-rtci");
      s.pc.addTransceiver(Interop.audioStream().getAudioTracks()[0], { direction: "sendrecv" });
      s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
      await s.negotiate();
      await s.connected();
      const e = await Interop.echo(dc, 30);
      await e.wait(30, 15000);
      const audio = await Interop.until(async () => {
        const a = await Interop.inbound(s.pc, "audio");
        return a && a.packetsReceived > 50 && a;
      }, 20000, "50 relayed audio packets").catch(async (err) => ({
        error: String(err),
        last: await Interop.inbound(s.pc, "audio"),
      }));
      const sel = await Interop.selectedPair(s.pc);
      s.close();
      return { echoed: e.got.length, audio, local: sel?.local, candidates: s.localCandidates };
    },
    [WS, RTCI_TURN_UDP],
  );
  expect(r.candidates.length, "at least one relay candidate gathered").toBeGreaterThan(0);
  expect(r.candidates.every((c) => / typ relay/.test(c)), JSON.stringify(r.candidates)).toBe(true);
  expect(r.echoed).toBe(30);
  expect(r.audio.error, JSON.stringify(r.audio)).toBeUndefined();
  expect(r.audio?.packetsReceived || 0, JSON.stringify(r.audio)).toBeGreaterThan(50);
  expect(r.local?.candidateType, JSON.stringify(r.local)).toBe("relay");
});

test("relay only (TCP): the browser reaches Rust through rtci-turn", async ({ page }) => {
  const r = await page.evaluate(
    async ([ws, turn]) => {
      const s = await Interop.open(
        ws,
        {},
        { rtc: { iceServers: [turn], iceTransportPolicy: "relay" } },
      );
      const dc = s.pc.createDataChannel("relay-rtci-tcp");
      await s.negotiate();
      await Interop.until(
        () => s.localCandidates.length > 0 || s.pc.iceGatheringState === "complete",
        10000,
        "relay gathering over TCP",
      ).catch(() => {});
      if (s.localCandidates.length === 0) {
        s.close();
        return { noRelay: true, candidates: s.localCandidates };
      }
      await s.connected();
      const e = await Interop.echo(dc, 30);
      await e.wait(30, 15000);
      const sel = await Interop.selectedPair(s.pc);
      s.close();
      return { echoed: e.got.length, local: sel?.local, candidates: s.localCandidates };
    },
    [WS, RTCI_TURN_TCP],
  );
  naBrowser(
    r.noRelay,
    "this browser gathered no relay candidate over TURN-TCP",
    `iceServers=[${RTCI_TURN_TCP.urls}], iceTransportPolicy="relay" yielded no relay candidates`,
  );
  expect(r.candidates.every((c) => / typ relay/.test(c)), JSON.stringify(r.candidates)).toBe(true);
  expect(r.echoed).toBe(30);
  expect(r.local?.candidateType, JSON.stringify(r.local)).toBe("relay");
});

// ---- ICE-TCP (RFC 6544) ----

test("ICE-TCP: the browser's active candidate reaches Rust's passive one", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    // The Rust side offers only a passive TCP candidate: no UDP path exists.
    const s = await Interop.open(ws, { ice_tcp: true, udp: false });
    const dc = s.pc.createDataChannel("tcp");
    await s.negotiate();
    const tcpCandidates = () => s.localCandidates.filter((c) => / tcp /i.test(c));
    await Interop.until(() => tcpCandidates().length > 0 || s.pc.iceGatheringState === "complete", 10000, "gathering")
      .catch(() => {});
    if (tcpCandidates().length === 0) {
      s.close();
      return { noTcp: true, candidates: s.localCandidates };
    }
    await s.connected();
    const e = await Interop.echo(dc, 30, 32768);
    await e.wait(30, 20000);
    const sel = await Interop.selectedPair(s.pc);
    s.close();
    return { echoed: e.got.length, local: sel?.local, remote: sel?.remote };
  }, WS);
  naBrowser(
    r.noTcp,
    "this browser gathered no TCP candidate",
    `its icecandidate events: ${JSON.stringify(r.candidates)}`,
  );
  expect(r.echoed).toBe(30);
  expect((r.local?.protocol || "").toLowerCase(), JSON.stringify(r)).toBe("tcp");
});

test("ICE-TCP: built into the engine with UDP blocked, the browser reaches an engine-gathered TCP candidate", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    // The Rust side adds only a UDP host candidate and drops all ICE UDP; its engine gathers
    // passive, simultaneous-open and active TCP candidates, trickles them, and drives the
    // connections through the stream interface and the tokio reference driver.
    const s = await Interop.open(ws, { engine_tcp: true, udp_blocked: true });
    const dc = s.pc.createDataChannel("engine-tcp");
    await s.negotiate();
    const tcpCandidates = () => s.localCandidates.filter((c) => / tcp /i.test(c));
    await Interop.until(() => tcpCandidates().length > 0 || s.pc.iceGatheringState === "complete", 10000, "gathering")
      .catch(() => {});
    if (tcpCandidates().length === 0) {
      s.close();
      return { noTcp: true, candidates: s.localCandidates };
    }
    await s.connected();
    const e = await Interop.echo(dc, 30, 32768);
    await e.wait(30, 20000);
    const sel = await Interop.selectedPair(s.pc);
    s.close();
    return { echoed: e.got.length, local: sel?.local, remote: sel?.remote };
  }, WS);
  naBrowser(
    r.noTcp,
    "this browser gathered no TCP candidate",
    `its icecandidate events: ${JSON.stringify(r.candidates)}`,
  );
  expect(r.echoed).toBe(30);
  expect((r.local?.protocol || "").toLowerCase(), JSON.stringify(r)).toBe("tcp");
  expect((r.remote?.protocol || "").toLowerCase(), JSON.stringify(r)).toBe("tcp");
});

// ---- the browser as the answerer for media ----

test("Rust offers media, the browser answers and decodes it", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    s.pc.createDataChannel("first");
    await s.negotiate();
    await s.connected();
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    s.send({ type: "request-offer", tracks: ["VP8", "OPUS"] });
    await Interop.until(() => s.remoteOffers > 0 && s.pc.signalingState === "stable", 15000, "Rust's offer");
    await Interop.sleep(500);
    const video = await Interop.until(async () => {
      const v = await Interop.inbound(s.pc, "video");
      return v && v.framesDecoded > 30 && v;
    }, 25000, "30 decoded frames").catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "video") }));
    // Opus is 50 packets a second: 30 decoded video frames take about a second, so the audio
    // has its own wait for 100 packets (the check below).
    const audio = await Interop.until(async () => {
      const a = await Interop.inbound(s.pc, "audio");
      return a && a.packetsReceived > 100 && a;
    }, 15000, "100 audio packets").catch(() => Interop.inbound(s.pc, "audio"));
    const kinds = Interop.mlines(s.pc.remoteDescription.sdp).map((m) => m.kind);
    s.close();
    return { video, audio, kinds, errors: s.errors };
  }, WS);
  expect(r.errors).toEqual([]);
  expect(r.kinds).toEqual(expect.arrayContaining(["video", "audio"]));
  expect(r.video.error, JSON.stringify(r)).toBeUndefined();
  expect(r.video.mimeType.toLowerCase()).toBe("video/vp8");
  expect(r.audio?.packetsReceived || 0, JSON.stringify(r.audio)).toBeGreaterThan(100);
});

// ---- media that overtakes its answer (RFC 3264 5.1, RFC 9429 4.1.11 / 5.9) ----

test("early media: the browser sends before Rust has its answer, and nothing is lost", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    s.pc.createDataChannel("first");
    await s.negotiate();
    await s.connected();
    // The track the browser sends in the section Rust offers to receive: a remote offer's
    // section takes a transceiver addTrack() made (RFC 9429 5.10).
    const stream = Interop.canvasStream();
    s.pc.addTrack(stream.getVideoTracks()[0], stream);
    const sentVideo = async () => {
      let sent = 0;
      (await s.pc.getStats()).forEach((x) => {
        if (x.type === "outbound-rtp" && x.kind === "video") sent += x.packetsSent || 0;
      });
      return sent;
    };
    // The browser sends from the moment it has applied its answer; the answer itself is held
    // back until at least ten packets have left and have had time to arrive.
    let sentBeforeAnswer = 0;
    s.beforeAnswer = async () => {
      await Interop.until(async () => (await sentVideo()) >= 10, 15000, "ten video packets sent before the answer");
      await Interop.sleep(500);
      sentBeforeAnswer = await sentVideo();
    };
    s.send({ type: "request-offer", receive: ["video"] });
    await Interop.until(() => s.answersSent > 0, 30000, "the held answer");
    const video = (report) => (report.coverage || []).filter((c) => (c.key || "").startsWith("video:"));
    let report;
    await Interop.until(async () => {
      report = await s.report();
      return video(report).reduce((n, c) => n + c.received, 0) >= sentBeforeAnswer + 30;
    }, 20000, "the video sent before and after the answer, at Rust").catch(() => {});
    const offer = s.descriptions.filter(([dir, type]) => dir === "received" && type === "offer").pop();
    s.close();
    return {
      sentBeforeAnswer,
      rtpBeforeAnswer: report?.rtpBeforeAnswer,
      discardedRtp: report?.discardedRtp,
      coverage: video(report || {}),
      rtp: report?.rtp,
      offered: offer ? Interop.mlines(offer[2]) : [],
      errors: s.errors,
      rustErrors: report?.errors,
    };
  }, WS);
  const diag = JSON.stringify(r);
  expect(r.errors, diag).toEqual([]);
  expect(r.offered.filter((m) => m.kind === "video").map((m) => m.dir), diag).toEqual(["recvonly"]);
  expect(r.sentBeforeAnswer, diag).toBeGreaterThanOrEqual(10);
  // Delivered while Rust's offer was still pending.
  expect(r.rtpBeforeAnswer, diag).toBeGreaterThan(0);
  // Every packet the browser had sent when it released the answer reached Rust's track, and
  // the stream has no hole (the newest 50 sequence numbers are left out: still in flight).
  expect(r.coverage.reduce((n, c) => n + c.received, 0), diag).toBeGreaterThanOrEqual(r.sentBeforeAnswer);
  for (const c of r.coverage) expect(c.missing, diag).toBe(0);
});

// ---- transceiver stop() and m-line reuse (RFC 9429 5.2.2, W3C 5.4) ----

// Stop the only transceiver (the answer rejects every m= section and closes the transport),
// then add one: the next exchange sets up a new transport. Under the default its DTLS
// association runs on a new 3-tuple (RFC 8842 section 5.1): Rust drops the previous candidates,
// refuses their addresses, and the interop peer gathers on a new port when the engine says so
// (`OnLocalCandidatesNeeded`) and trickles the candidate. `?previous_addresses=1` builds the
// Rust side with `with_dtls_new_association_on_previous_addresses(true)`: it keeps its
// candidates and their addresses, and its answer lists them again.
async function stopThenAdd(page, url) {
  return page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "reflect", video: "VP8", audio: true });
    const t1 = s.pc.addTransceiver(Interop.canvasStream().getVideoTracks()[0], { direction: "sendrecv" });
    Interop.prefer(t1, "video", "video/VP8");
    await s.negotiate();
    await s.connected();
    const firstAnswer = s.pc.remoteDescription.sdp;
    t1.stop();
    await s.negotiate();
    const afterStop = { offer: Interop.mlines(s.pc.localDescription.sdp), answer: Interop.mlines(s.pc.remoteDescription.sdp) };
    s.pc.addTransceiver(Interop.audioStream().getAudioTracks()[0], { direction: "sendrecv" });
    await s.negotiate();
    const afterAdd = { offer: Interop.mlines(s.pc.localDescription.sdp), answer: Interop.mlines(s.pc.remoteDescription.sdp) };
    const addAnswer = s.pc.remoteDescription.sdp;
    let report;
    await Interop.until(async () => {
      report = await s.report();
      return Object.keys(report.rtp).some((k) => k.startsWith("audio:") && report.rtp[k] > 50);
    }, 15000, "50 audio packets at Rust").catch(() => {});
    // What a failure needs to be read: both descriptions, both sides' states, what the browser
    // says it sent.
    const diag = {
      offer: s.pc.localDescription.sdp,
      answer: s.pc.remoteDescription.sdp,
      browser: { connection: s.pc.connectionState, ice: s.pc.iceConnectionState },
      rust: { state: report?.state, stats: report?.stats, errors: report?.errors },
      sent: [],
    };
    (await s.pc.getStats()).forEach((x) => {
      if (x.type === "outbound-rtp") diag.sent.push({ kind: x.kind, ssrc: x.ssrc, mid: x.mid, packetsSent: x.packetsSent });
    });
    s.close();
    // The UDP host candidates (address port) an answer of Rust lists.
    const hosts = (sdp) => sdp.split(/\r?\n/)
      .filter((l) => l.startsWith("a=candidate:") && / udp /i.test(l) && / typ host/.test(l))
      .map((l) => l.split(" ").slice(4, 6).join(" "));
    return {
      afterStop,
      afterAdd,
      firstHosts: hosts(firstAnswer),
      addHosts: hosts(addAnswer),
      rtp: report?.rtp,
      errors: s.errors,
      rustErrors: report?.errors,
      diag,
    };
  }, url);
}

function expectStopThenAdd(r) {
  expect(r.errors).toEqual([]);
  // The interop peer's own gathering on OnLocalCandidatesNeeded did not fail.
  expect((r.rustErrors || []).filter((e) => e.startsWith("gathering anew")), JSON.stringify(r.rustErrors)).toEqual([]);
  for (const step of [r.afterStop, r.afterAdd]) {
    // An answer has the offer's m-lines, in order and of the same kinds (RFC 9429 5.3.1), and a
    // section the offer rejected (port 0) stays rejected.
    expect(step.answer.map((m) => m.kind), JSON.stringify(step)).toEqual(step.offer.map((m) => m.kind));
    step.offer.forEach((m, i) => {
      if (m.port === 0) expect(step.answer[i].port, JSON.stringify(step)).toBe(0);
    });
  }
  expect(r.afterStop.offer[0].port, "the stopped transceiver's m-line is rejected").toBe(0);
  expect(
    Object.keys(r.rtp || {}).some((k) => k.startsWith("audio:") && r.rtp[k] > 50),
    `${JSON.stringify(r.rtp)} ${JSON.stringify(r.diag)}`,
  ).toBe(true);
}

test("transceiver stop, then a new transceiver reuses or keeps the m-line", async ({ page }) => {
  const r = await stopThenAdd(page, WS);
  expectStopThenAdd(r);
  // The new transport's answer lists none of the previous candidates: Rust gathered on a new
  // port and trickled it.
  for (const host of r.firstHosts) expect(r.addHosts, JSON.stringify(r)).not.toContain(host);
});

test("transceiver stop, then a new transceiver, Rust on its previous addresses (with_dtls_new_association_on_previous_addresses(true))", async ({ page }) => {
  const r = await stopThenAdd(page, `${WS}/?previous_addresses=1`);
  expectStopThenAdd(r);
  // The new transport kept the candidates: the answer lists them again.
  expect(r.firstHosts.length, JSON.stringify(r)).toBeGreaterThan(0);
  for (const host of r.firstHosts) expect(r.addHosts, JSON.stringify(r)).toContain(host);
});

// ---- direction changes (RFC 9429 5.3.1, RFC 3264 6.1) ----

test("direction changes are answered with the complementary direction", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "reflect", video: "VP8" });
    const tr = s.pc.addTransceiver(Interop.canvasStream().getVideoTracks()[0], { direction: "sendrecv" });
    Interop.prefer(tr, "video", "video/VP8");
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    await s.negotiate();
    await s.connected();
    const steps = [];
    for (const dir of ["sendonly", "recvonly", "inactive", "sendrecv"]) {
      tr.direction = dir;
      await s.negotiate();
      steps.push({ dir, answered: Interop.mlines(s.pc.remoteDescription.sdp)[0].dir, current: tr.currentDirection });
    }
    const before = (await Interop.inbound(s.pc, "video"))?.framesDecoded || 0;
    await Interop.sleep(4000);
    const after = (await Interop.inbound(s.pc, "video"))?.framesDecoded || 0;
    s.close();
    return { steps, resumed: after - before, errors: s.errors };
  }, WS);
  expect(r.errors).toEqual([]);
  const complement = { sendonly: "recvonly", recvonly: "sendonly", inactive: "inactive", sendrecv: "sendrecv" };
  for (const st of r.steps) {
    expect(st.answered, JSON.stringify(r.steps)).toBe(complement[st.dir]);
    expect(st.current, JSON.stringify(r.steps)).toBe(st.dir);
  }
  expect(r.resumed, "reflected video did not resume after going back to sendrecv").toBeGreaterThan(10);
});

// ---- rollback and glare (RFC 9429 4.1.8.2, 5.7) ----

test("rollback: an abandoned local offer leaves the session usable", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    const a = s.pc.createDataChannel("first");
    await s.negotiate();
    await s.connected();
    s.pc.addTransceiver("audio", { direction: "recvonly" });
    await s.makeOffer();
    await s.pc.setLocalDescription({ type: "rollback" });
    const afterRollback = s.pc.signalingState;
    await s.negotiate();
    const e = await Interop.echo(a, 10);
    await e.wait(10, 10000);
    const kinds = Interop.mlines(s.pc.remoteDescription.sdp).map((m) => m.kind);
    s.close();
    return { afterRollback, echoed: e.got.length, kinds, errors: s.errors };
  }, WS);
  expect(r.afterRollback).toBe("stable");
  expect(r.errors).toEqual([]);
  expect(r.kinds).toEqual(["application", "audio"]);
  expect(r.echoed).toBe(10);
});

test("glare: Rust rolls its offer back, answers, and offers again", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    s.pc.createDataChannel("first");
    await s.negotiate();
    await s.connected();
    s.impolite = true;
    const hello = new Promise((res) => {
      s.pc.ondatachannel = (e) => {
        e.channel.onmessage = (m) => res([e.channel.label, m.data]);
      };
    });
    // Our offer is applied first; then Rust is asked to offer, and gets ours right after its
    // own went out: both sides have an offer outstanding.
    s.pc.addTransceiver("audio", { direction: "recvonly" });
    await s.makeOffer();
    s.send({ type: "request-offer" });
    await s.sendOffer();
    const result = await Promise.race([hello, Interop.sleep(20000).then(() => "timeout")]);
    const report = await s.report();
    s.close();
    return { result, ignored: s.ignoredOffers, offers: s.remoteOffers, rollbacks: report.rollbacks, errors: s.errors };
  }, WS);
  expect(r.errors).toEqual([]);
  expect(r.ignored, "the browser (impolite) must have ignored Rust's colliding offer").toBeGreaterThan(0);
  expect(r.rollbacks, "Rust (polite) must have rolled its offer back").toBeGreaterThan(0);
  expect(r.offers).toBeGreaterThan(1);
  expect(r.result).toEqual(["from-rust", "hello-from-rust"]);
});

// ---- a 256 KiB message and max-message-size (RFC 8841 6.1, W3C 6.1 / 6.2) ----

test("data channel 256 KiB message within both sides' max-message-size", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    const dc = s.pc.createDataChannel("big", { ordered: true });
    await s.negotiate();
    await s.connected();
    const mms = (sdp) => {
      const m = sdp.match(/^a=max-message-size:(\d+)/m);
      return m ? Number(m[1]) : 65536; // RFC 8841 6: absent means 64 KiB
    };
    const offered = mms(s.pc.localDescription.sdp);
    const answered = mms(s.pc.remoteDescription.sdp);
    const effective = s.pc.sctp?.maxMessageSize;
    if (dc.readyState !== "open") await new Promise((res) => (dc.onopen = res));
    const size = 256 * 1024;
    let threw = null;
    let echoed = null;
    if (effective !== undefined && effective >= size) {
      const e = await Interop.echo(dc, 1, size);
      await e.wait(1, 20000).catch(() => {});
      echoed = e.got[0] ? { length: e.got[0].length, first: new DataView(e.got[0].buffer).getUint32(0), fill: e.got[0][size - 1] } : null;
    } else {
      try {
        dc.send(new Uint8Array(size));
      } catch (e) {
        threw = e.name;
      }
    }
    s.close();
    return { offered, answered, effective, echoed, threw };
  }, WS);
  naBrowser(
    r.offered < 256 * 1024,
    `this browser states a max-message-size of ${r.offered}`,
    "its own offer's a=max-message-size (RFC 8841 section 6)",
  );
  // The browser's view of the limit is the smaller of the two statements (W3C 6.1.1).
  if (r.effective !== undefined) expect(r.effective).toBe(Math.min(r.offered, r.answered));
  expect(r.answered, "the Rust side states less than 256 KiB").toBeGreaterThanOrEqual(256 * 1024);
  expect(r.echoed, JSON.stringify(r)).toEqual({ length: 256 * 1024, first: 0, fill: 0 });
});

// ---- several transports (RFC 9429 4.1.1, 5.3.1; RFC 9143 7; RFC 8835 4.2) ----

// The browser offers under "max-compat" (a transport per m= section) and Rust receives the
// offer without its BUNDLE group, as from a peer that does not bundle: Rust answers each
// section on a transport of its own (its own ICE credentials, candidates and DTLS), and video
// and data each travel over theirs.
test("unbundled: max-compat without a BUNDLE group, a transport per section", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "reflect", video: "VP8" }, { rtc: { bundlePolicy: "max-compat" } });
    const tr = s.pc.addTransceiver(Interop.canvasStream().getVideoTracks()[0], { direction: "sendrecv" });
    Interop.prefer(tr, "video", "video/VP8");
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    const dc = s.pc.createDataChannel("unbundled", { ordered: true });
    await s.negotiate((sdp) => sdp.replace(/^a=group:BUNDLE[^\r\n]*\r?\n/m, ""));
    await s.connected();
    if (dc.readyState !== "open") await new Promise((res) => (dc.onopen = res));
    const e = await Interop.echo(dc, 1, 1024);
    await e.wait(1, 20000).catch(() => {});
    const rtp = await Interop.until(async () => {
      const v = await Interop.inbound(s.pc, "video");
      return v && v.framesDecoded > 15 && v;
    }, 25000, "15 decoded frames").catch(async (err) => ({ error: String(err), last: await Interop.inbound(s.pc, "video") }));
    const answer = s.pc.remoteDescription.sdp;
    const ufrags = new Set([...answer.matchAll(/^a=ice-ufrag:(\S+)/gm)].map((m) => m[1]));
    const stats = await s.pc.getStats();
    const transportStats = [...stats.values()].filter((x) => x.type === "transport");
    const transports = transportStats.filter((x) => x.dtlsState === "connected").length;
    const sameTransport = tr.sender.transport === s.pc.sctp?.transport;
    const report = await s.report();
    s.close();
    return {
      grouped: /^a=group:BUNDLE/m.test(answer),
      ufrags: ufrags.size,
      transports,
      transportStats: transportStats.length,
      sameTransport,
      echoed: e.got.length,
      rtp,
      rust: { transportsConnected: report.transportsConnected, stats: report.stats },
      errors: report.errors,
    };
  }, WS);
  expect(r.grouped, "Rust answers an offer without a BUNDLE group without one").toBe(false);
  // Rust's transports share one set of ICE credentials by default, as the browsers' do
  // (SettingEngineBuilder::with_unique_transport_credentials); they are two transports still.
  expect(r.ufrags, JSON.stringify(r)).toBe(1);
  expect(r.sameTransport, "video and data are on two transports").toBe(false);
  // A browser that reports no RTCTransportStats is checked by its sender's and SCTP's
  // transport objects only.
  if (r.transportStats > 0) expect(r.transports, JSON.stringify(r)).toBe(2);
  // Rust's side: each transport fired its own DTLS "connected" (OnTransportEvent) and has a
  // transport stats object of its own with a selected candidate pair.
  expect(r.rust.transportsConnected, JSON.stringify(r.rust)).toBe(2);
  const rustTransports = r.rust.stats.transports.filter((t) => t.dtlsState === "connected");
  expect(rustTransports.length, JSON.stringify(r.rust.stats.transports)).toBe(2);
  expect(rustTransports.every((t) => t.selectedCandidatePairId !== ""), JSON.stringify(rustTransports)).toBe(true);
  expect(r.echoed, JSON.stringify(r)).toBe(1);
  expect(r.rtp.error, JSON.stringify(r)).toBeUndefined();
  expect(r.errors).toEqual([]);
});

// ---- bundlePolicy "balanced" (RFC 9429 4.1.1, 5.2.1; W3C webrtc-pc 4.2.4) ----

// Rust's initial offer under the default policy gives the first section of each media type a
// transport of its own (its own candidates; by default the session's one set of ICE
// credentials, as the browsers write them). The browser gets the offer
// without its BUNDLE group, as a peer that does not bundle would, and answers each section on
// its own transport: audio and video each travel over theirs.
test("balanced: Rust's offer has a transport per media type, answered without BUNDLE", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    s.mungeRemoteOffer = (sdp) => sdp.replace(/^a=group:BUNDLE[^\r\n]*\r?\n/m, "");
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    s.send({ type: "request-offer", tracks: ["VP8", "OPUS"] });
    await Interop.until(() => s.remoteOffers > 0 && s.pc.signalingState === "stable", 15000, "Rust's offer");
    await s.connected();
    const video = await Interop.until(async () => {
      const v = await Interop.inbound(s.pc, "video");
      return v && v.framesDecoded > 15 && v;
    }, 25000, "15 decoded frames").catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "video") }));
    const audio = await Interop.until(async () => {
      const a = await Interop.inbound(s.pc, "audio");
      return a && a.packetsReceived > 50 && a;
    }, 15000, "50 audio packets").catch(() => Interop.inbound(s.pc, "audio"));
    const offer = s.pc.remoteDescription.sdp;
    const ufrags = new Set([...offer.matchAll(/^a=ice-ufrag:(\S+)/gm)].map((m) => m[1]));
    const stats = await s.pc.getStats();
    const transportStats = [...stats.values()].filter((x) => x.type === "transport");
    const transports = transportStats.filter((x) => x.dtlsState === "connected").length;
    const report = await s.report();
    s.close();
    return {
      ufrags: ufrags.size,
      transports,
      transportStats: transportStats.length,
      video,
      audio,
      rust: { transportsConnected: report.transportsConnected },
      errors: report.errors.concat(s.errors),
    };
  }, WS);
  expect(r.ufrags, "audio and video share the session's ICE credentials").toBe(1);
  if (r.transportStats > 0) expect(r.transports, JSON.stringify(r)).toBe(2);
  expect(r.rust.transportsConnected, JSON.stringify(r.rust)).toBe(2);
  expect(r.video.error, JSON.stringify(r)).toBeUndefined();
  expect(r.audio?.packetsReceived || 0, JSON.stringify(r.audio)).toBeGreaterThan(50);
  expect(r.errors).toEqual([]);
});

// ---- bundlePolicy "balanced" against unbundled answers, with a rollback in each ----

// Rust's default offer (a transport per media type) reaches the browser with `unbundle`
// applied: no BUNDLE group at all (a peer that does not bundle), or a group without the video
// section (a peer that answers only some sections unbundled), so audio and video run on two
// transports. Then both sides offer at once, the browser being impolite: Rust rolls its offer
// back (RFC 9429 5.7), answers the browser's, and offers again, and the browser applies that
// offer. The rollback is checked where it happens, on the Rust side: its transports right
// after the rollback are the ones it had when it made the offer, all still connected. The
// browser's offer is sent as the browser wrote it: after an unbundled exchange, Chromium and
// WebKit offer to bundle every section again, with the tagged section's ICE credentials on
// the others (RFC 9143 7.5.1), which Rust accepts (RFC 9143 7.3); the same offer with its
// group edited out is no description a peer could have made, and answering it breaks ICE
// (train 8 round 7: the audio section's credentials changed, a restart to Rust), or
// libwebrtc refuses the answer ("cannot remove m= section ... from already-established
// BUNDLE group") when the edit takes the browser's tagged section out. Media keeps flowing
// through all of it.
async function balancedUnbundledWithRollback(page, unbundle) {
  return page.evaluate(async ([ws, unbundleSrc]) => {
    // eslint-disable-next-line no-new-func
    const munge = new Function("sdp", "Interop", unbundleSrc);
    const s = await Interop.open(ws, {});
    // Rust's first offer only: the set-up of two transports.
    s.mungeRemoteOffer = (sdp) => {
      s.mungeRemoteOffer = null;
      return munge(sdp, Interop);
    };
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    s.send({ type: "request-offer", tracks: ["VP8", "OPUS"] });
    await Interop.until(() => s.remoteOffers > 0 && s.pc.signalingState === "stable", 15000, "Rust's offer");
    await s.connected();
    const media = async (frames, packets) => {
      const video = await Interop.until(async () => {
        const v = await Interop.inbound(s.pc, "video");
        return v && v.framesDecoded > frames && v;
      }, 25000, `${frames} decoded frames`).catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "video") }));
      const audio = await Interop.until(async () => {
        const a = await Interop.inbound(s.pc, "audio");
        return a && a.packetsReceived > packets && a;
      }, 15000, `${packets} audio packets`).catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "audio") }));
      return { video, audio };
    };
    const before = await media(15, 50);
    const transportsOf = async () => {
      const stats = await s.pc.getStats();
      const all = [...stats.values()].filter((x) => x.type === "transport");
      const connected = all.filter((x) => x.dtlsState === "connected").map((x) => x.id);
      return { reported: all.length, connected: connected.length, ids: connected };
    };
    const transportsBefore = await transportsOf();
    // Glare: the browser's offer is applied first, Rust is asked to offer right after.
    s.impolite = true;
    s.pc.addTransceiver("audio", { direction: "recvonly" });
    await s.makeOffer();
    s.send({ type: "request-offer" });
    await s.sendOffer();
    // Rust's offer after its rollback: the third, applied (only the colliding second one is
    // ignored).
    await Interop.until(() => s.pc.signalingState === "stable" && s.remoteOffers - s.ignoredOffers > 1, 20000, "Rust's offer after its rollback").catch(() => {});
    const after = await media((before.video.framesDecoded || 15) + 30, (before.audio.packetsReceived || 50) + 100);
    const transportsAfter = await transportsOf();
    const report = await s.report();
    s.close();
    return {
      before, after, transportsBefore, transportsAfter,
      offers: s.remoteOffers, ignored: s.ignoredOffers,
      rollbacks: report.rollbacks,
      rust: {
        transportsConnected: report.transportsConnected,
        atRolledBackOffer: report.transportsAtRolledBackOffer,
        afterRollback: report.transportsAfterRollback,
        transports: report.stats.transports,
      },
      errors: report.errors.concat(s.errors),
      descriptions: Interop.transportLines(s.descriptions),
    };
  }, [WS, unbundle]);
}

function expectBalancedUnbundled(r) {
  // Every message carries the descriptions exchanged and both sides' transports.
  const ctx = JSON.stringify({ descriptions: r.descriptions, rust: r.rust, transportsBefore: r.transportsBefore, transportsAfter: r.transportsAfter, ignored: r.ignored, offers: r.offers, before: r.before, after: r.after });
  expect(r.before.video.error, ctx).toBeUndefined();
  expect(r.before.audio.error, ctx).toBeUndefined();
  if (r.transportsBefore.reported > 0) expect(r.transportsBefore.connected, ctx).toBe(2);
  expect(r.rust.transportsConnected, ctx).toBeGreaterThanOrEqual(2);
  expect(r.rollbacks, "Rust (polite) must have rolled its offer back").toBeGreaterThan(0);
  expect(r.ignored, "the browser ignores only Rust's colliding offer").toBe(1);
  expect(r.offers, "Rust offered again after its rollback").toBeGreaterThanOrEqual(3);
  // The rollback keeps both transports: right after it Rust has the transports it had when it
  // made the offer, each still connected.
  expect(r.rust.atRolledBackOffer.length, ctx).toBeGreaterThanOrEqual(2);
  expect(r.rust.afterRollback, ctx).toEqual(r.rust.atRolledBackOffer);
  expect(r.rust.afterRollback.every(([, state]) => state === "connected"), ctx).toBe(true);
  // Media flows through the browser's offer and Rust's re-offer.
  expect(r.after.video.error, ctx).toBeUndefined();
  expect(r.after.audio.error, ctx).toBeUndefined();
  if (r.transportsAfter.reported > 0) expect(r.transportsAfter.connected, ctx).toBeGreaterThanOrEqual(1);
  expect(r.errors).toEqual([]);
}

test("balanced, answered without BUNDLE: a rollback of Rust's offer keeps both transports", async ({ page }) => {
  const r = await balancedUnbundledWithRollback(page, `return sdp.replace(/^a=group:BUNDLE[^\\r\\n]*\\r?\\n/m, "");`);
  expectBalancedUnbundled(r);
});

test("balanced, video answered outside the group: a rollback of Rust's offer keeps both transports", async ({ page }) => {
  const r = await balancedUnbundledWithRollback(
    page,
    `const video = Interop.mlines(sdp).filter((m) => m.kind === "video").map((m) => m.mid);
     return sdp.replace(/^a=group:BUNDLE ([^\\r\\n]*)/m, (l, list) =>
       "a=group:BUNDLE " + list.split(" ").filter((t) => !video.includes(t)).join(" "));`,
  );
  expectBalancedUnbundled(r);
});

// ---- bundlePolicy "max-bundle" with audio, video and a data channel (RFC 9429 4.1.1, 5.2.1, 5.3.1; RFC 9143 7.2, 13; W3C webrtc-pc 4.2.5) ----

// Under max-bundle (RFC 9429 4.1.1 must-bundle) an initial offer gives every m= section but the
// first port zero and `a=bundle-only` (5.2.1). Such a section is bundled, not rejected (RFC 9143
// 7.2, 13): the answer accepts it with a port and no `a=bundle-only` (RFC 9429 5.3.1). 0.1.0 and
// 0.2.0 took a bundle-only data section for a rejected one and closed the channel, and missed
// Cryptex when every RTP section was bundle-only (the data section first); nothing caught it,
// since browsers default to balanced and no cell asked them for max-bundle. Each cell asserts the channel opens and carries messages both ways, the SCTP
// association is connected on both sides, and audio and video flow. What the browser wrote
// (section order, ports, bundle-only) is the `max-bundle-offer` / `max-bundle-answer`
// annotation, not asserted: browsers differ in where they place the data section.

// The browser offers under max-bundle: audio, video (VP8) and a channel, the channel created
// first when `dataFirst`; Rust reflects the media (`cryptex`: both sides negotiate Cryptex,
// RFC 9335). With `renegotiate` the browser then offers again and Rust offers a new channel.
async function maxBundleBrowserOffers(page, { dataFirst = false, cryptex = false, renegotiate = false } = {}) {
  return page.evaluate(async ([ws, dataFirst, cryptex, renegotiate]) => {
    const s = await Interop.open(
      ws,
      { media: "reflect", video: "VP8", audio: true, ...(cryptex ? { cryptex: "negotiate" } : {}) },
      { rtc: { bundlePolicy: "max-bundle", ...(cryptex ? { rtpHeaderEncryptionPolicy: "negotiate" } : {}) } },
    );
    // Rust's descriptions as Rust wrote them (the browser's remoteDescription is its own
    // serialisation: libwebrtc writes the fingerprint and a=rtcp-mux per section whatever it got).
    const received = (type) => {
      const d = [...s.descriptions].reverse().find(([dir, t]) => dir === "received" && t === type);
      return d ? d[2] : "";
    };
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    const closed = [];
    const channel = () => {
      const c = s.pc.createDataChannel("max-bundle", { ordered: true });
      c.addEventListener("close", () => closed.push("close"));
      c.addEventListener("error", (e) => closed.push(`error ${e.error?.message || ""}`));
      return c;
    };
    const tracks = () => {
      s.pc.addTransceiver(Interop.audioStream().getAudioTracks()[0], { direction: "sendrecv" });
      const video = s.pc.addTransceiver(Interop.canvasStream().getVideoTracks()[0], { direction: "sendrecv" });
      Interop.prefer(video, "video", "video/VP8");
    };
    let dc;
    if (dataFirst) {
      dc = channel();
      tracks();
    } else {
      tracks();
      dc = channel();
    }
    await s.negotiate();
    const offer = Interop.bundleLayout(s.pc.localDescription.sdp);
    const answer = Interop.bundleLayout(received("answer"));
    await s.connected();
    const opened = await Interop.until(() => dc.readyState === "open" || closed.length > 0, 15000, "the channel to open")
      .then(() => dc.readyState === "open")
      .catch(() => false);
    // Messages both ways: the browser's, and Rust's echo of each.
    const exchange = async (n) => {
      if (dc.readyState !== "open") return 0;
      const e = await Interop.echo(dc, n);
      await e.wait(n, 10000).catch(() => {});
      return e.got.length;
    };
    const media = async (frames, packets) => {
      const video = await Interop.until(async () => {
        const v = await Interop.inbound(s.pc, "video");
        return v && v.framesDecoded > frames && v;
      }, 25000, `${frames} decoded frames`).catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "video") }));
      const audio = await Interop.until(async () => {
        const a = await Interop.inbound(s.pc, "audio");
        return a && a.packetsReceived > packets && a;
      }, 15000, `${packets} audio packets`).catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "audio") }));
      return {
        video: video.error ? video : { framesDecoded: video.framesDecoded, mimeType: video.mimeType },
        audio: audio.error ? audio : { packetsReceived: audio.packetsReceived },
      };
    };
    const echoed = await exchange(5);
    const first = await media(15, 50);
    let later = null;
    if (renegotiate) {
      // A subsequent offer from the browser (no section is bundle-only now, RFC 9143 7.5.1).
      await s.negotiate();
      const reoffer = Interop.bundleLayout(s.pc.localDescription.sdp);
      const reanswer = Interop.bundleLayout(received("answer"));
      // Rust offers: its new channel `from-rust` on the same association.
      const fromRust = new Promise((res) => {
        s.pc.ondatachannel = (e) => {
          e.channel.onmessage = (m) => res([e.channel.label, m.data]);
        };
      });
      const offers = s.remoteOffers;
      s.send({ type: "request-offer" });
      await Interop.until(() => s.remoteOffers > offers && s.pc.signalingState === "stable", 15000, "Rust's offer").catch(() => {});
      const rustOffer = Interop.bundleLayout(received("offer"));
      const hello = await Promise.race([fromRust, Interop.sleep(15000).then(() => "timeout")]);
      later = {
        reoffer,
        reanswer,
        rustOffer,
        hello,
        open: dc.readyState === "open",
        echoed: await exchange(5),
        media: await media((first.video.framesDecoded || 15) + 15, (first.audio.packetsReceived || 50) + 50),
      };
    }
    const report = await s.report();
    const sctp = s.pc.sctp ? s.pc.sctp.state : undefined;
    const closedBefore = [...closed];
    const ports = (dirs) => [...new Set(s.descriptions.filter(([d]) => dirs.includes(d))
      .flatMap(([, , sdp]) => Interop.bundleLayout(sdp).sections.map((m) => m.sctpPort).filter(Boolean)))];
    s.close();
    return {
      offer, answer, opened, echoed, closed: closedBefore, first, later, sctp,
      sctpPorts: { browser: ports(["sent", "local"]), rust: ports(["received"]) },
      rust: { sctp: report.sctp, cryptex: report.cryptex, rtp: report.rtp, dcReceived: report.dcReceived },
      errors: report.errors.concat(s.errors),
      descriptions: Interop.transportLines(s.descriptions),
    };
  }, [WS, dataFirst, cryptex, renegotiate]);
}

// Rust offers under max-bundle (`?bundle_policy=max-bundle`): audio, video and its channel
// `from-rust`, created before the tracks (`dataChannel` "before") or after them ("after"); it
// streams the fixtures and the browser answers. With `renegotiate` the browser then offers and
// Rust offers a second channel. `profile` is the interop peer's behaviour profile (`?profile=`):
// "chrome" writes the bundle-only sections in the form browsers accept
// (`with_bundle_only_sections_in_browser_form`: a=rtcp-mux, the group's ICE credentials, a
// session-level fingerprint), null the default, the
// RFC 9143 form, which Chromium, WebKit and Firefox refuse (test-env run 45900172027).
async function maxBundleRustOffers(page, { dataChannel, renegotiate = false, profile = "chrome" }) {
  return page.evaluate(async ([ws, dataChannel, renegotiate]) => {
    const s = await Interop.open(ws, {});
    // Rust's descriptions as Rust wrote them (the browser's remoteDescription is its own
    // serialisation: libwebrtc writes the fingerprint and a=rtcp-mux per section whatever it got).
    const received = (type) => {
      const d = [...s.descriptions].reverse().find(([dir, t]) => dir === "received" && t === type);
      return d ? d[2] : "";
    };
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    // Every channel Rust opens, with its first message (`hello-from-rust`) and its close events.
    const channels = [];
    s.pc.ondatachannel = (e) => {
      const c = { channel: e.channel, closed: [] };
      c.hello = new Promise((res) => e.channel.addEventListener("message", (m) => res(m.data), { once: true }));
      e.channel.addEventListener("close", () => c.closed.push("close"));
      e.channel.addEventListener("error", (ev) => c.closed.push(`error ${ev.error?.message || ""}`));
      channels.push(c);
    };
    const helloOf = async (i) => {
      await Interop.until(() => channels.length > i, 15000, `Rust's channel ${i + 1}`).catch(() => {});
      return channels[i] ? Promise.race([channels[i].hello, Interop.sleep(15000).then(() => "timeout")]) : "no channel";
    };
    // The browser's messages on Rust's first channel, counted by Rust (`dcReceived`).
    const toRust = async (n) => {
      const c = channels[0];
      if (!c || c.channel.readyState !== "open") return 0;
      const before = (await s.report()).dcReceived;
      for (let i = 0; i < n; i++) c.channel.send(`to-rust-${i}`);
      return Interop.until(async () => {
        const got = (await s.report()).dcReceived - before;
        return got >= n && got;
      }, 10000, `${n} messages at Rust`).catch(async () => (await s.report()).dcReceived - before);
    };
    const media = async (frames, packets) => {
      const video = await Interop.until(async () => {
        const v = await Interop.inbound(s.pc, "video");
        return v && v.framesDecoded > frames && v;
      }, 25000, `${frames} decoded frames`).catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "video") }));
      const audio = await Interop.until(async () => {
        const a = await Interop.inbound(s.pc, "audio");
        return a && a.packetsReceived > packets && a;
      }, 15000, `${packets} audio packets`).catch(async (e) => ({ error: String(e), last: await Interop.inbound(s.pc, "audio") }));
      return {
        video: video.error ? video : { framesDecoded: video.framesDecoded, mimeType: video.mimeType },
        audio: audio.error ? audio : { packetsReceived: audio.packetsReceived },
      };
    };
    s.send({ type: "request-offer", tracks: ["OPUS", "VP8"], data_channel: dataChannel });
    await Interop.until(() => s.remoteOffers > 0 && (s.pc.signalingState === "stable" || s.errors.length > 0), 15000, "Rust's offer")
      .catch(() => {});
    // The browser did not take Rust's offer (or Rust made none): what it said, and the offer.
    if (s.errors.length > 0 || !s.pc.remoteDescription || s.pc.signalingState !== "stable") {
      const received = s.descriptions.find(([d, t]) => d === "received" && t === "offer");
      const refused = {
        errors: s.errors,
        signalingState: s.pc.signalingState,
        remoteOffers: s.remoteOffers,
        layout: received ? Interop.bundleLayout(received[2]) : null,
        offer: received ? received[2] : null,
      };
      s.close();
      return { refused };
    }
    const offer = Interop.bundleLayout(received("offer"));
    const answer = Interop.bundleLayout(s.pc.localDescription.sdp);
    await s.connected();
    const hello = await helloOf(0);
    const sent = await toRust(5);
    const first = await media(15, 50);
    let later = null;
    if (renegotiate) {
      await s.negotiate();
      const reoffer = Interop.bundleLayout(s.pc.localDescription.sdp);
      const reanswer = Interop.bundleLayout(received("answer"));
      const offers = s.remoteOffers;
      s.send({ type: "request-offer" });
      await Interop.until(() => s.remoteOffers > offers && s.pc.signalingState === "stable", 15000, "Rust's second offer").catch(() => {});
      const rustOffer = Interop.bundleLayout(received("offer"));
      later = {
        reoffer,
        reanswer,
        rustOffer,
        hello: await helloOf(1),
        open: channels[0]?.channel.readyState === "open",
        sent: await toRust(5),
        media: await media((first.video.framesDecoded || 15) + 15, (first.audio.packetsReceived || 50) + 50),
      };
    }
    const report = await s.report();
    const sctp = s.pc.sctp ? s.pc.sctp.state : undefined;
    const closedBefore = channels[0] ? [...channels[0].closed] : ["no channel"];
    const ports = (dirs) => [...new Set(s.descriptions.filter(([d]) => dirs.includes(d))
      .flatMap(([, , sdp]) => Interop.bundleLayout(sdp).sections.map((m) => m.sctpPort).filter(Boolean)))];
    s.close();
    return {
      offer, answer, hello, sent, first, later, sctp,
      closed: closedBefore,
      sctpPorts: { browser: ports(["sent", "local"]), rust: ports(["received"]) },
      rust: { sctp: report.sctp, rtp: report.rtp, dcReceived: report.dcReceived },
      errors: report.errors.concat(s.errors),
      descriptions: Interop.transportLines(s.descriptions),
    };
  }, [`${WS}/?bundle_policy=max-bundle${profile ? `&profile=${profile}` : ""}`, dataChannel, renegotiate]);
}

// An answer accepts every section of the offer: in order and of the same kinds, each with a
// port and none `a=bundle-only` (RFC 9429 5.3.1, RFC 9143 7.3.3), one BUNDLE group naming every
// mid (RFC 9143 7.3), the data section with its `a=sctp-port` (RFC 8841 5.1).
function expectAcceptsEverySection(offer, answer, ctx) {
  expect(answer.sections.map((m) => m.kind), ctx).toEqual(offer.sections.map((m) => m.kind));
  for (const m of answer.sections) {
    expect(m.port, `${m.kind} ${m.mid} answered with port zero: ${ctx}`).not.toBe(0);
    expect(m.bundleOnly, `${m.kind} ${m.mid} answered a=bundle-only: ${ctx}`).toBe(false);
  }
  expect(answer.groups.length, ctx).toBe(1);
  expect([...answer.groups[0]].sort(), ctx).toEqual(answer.sections.map((m) => m.mid).sort());
  const data = answer.sections.find((m) => m.kind === "application");
  expect(data?.sctpPort, ctx).toBeTruthy();
}

// What both directions share: the channel never closed, the association is connected on both
// sides, each side's a=sctp-port is the same in all its descriptions (RFC 8841 5.1, 10.4), audio
// and video flow, and no side reported an error.
function expectMaxBundleSession(r, ctx) {
  expect(r.closed, ctx).toEqual([]);
  expect(r.rust.sctp?.state, ctx).toBe("connected");
  if (r.sctp !== undefined) expect(r.sctp, ctx).toBe("connected");
  expect(r.sctpPorts.browser.length, ctx).toBe(1);
  expect(r.sctpPorts.rust.length, ctx).toBe(1);
  expect(r.first.video.error, ctx).toBeUndefined();
  expect(r.first.video.mimeType.toLowerCase()).toBe("video/vp8");
  expect(r.first.audio.error, ctx).toBeUndefined();
  if (r.later) {
    expectAcceptsEverySection(r.later.reoffer, r.later.reanswer, ctx);
    // Rust's later offer disables no section: each has a port or is bundle-only (RFC 9143 7.2).
    for (const m of r.later.rustOffer.sections) {
      expect(m.port !== 0 || m.bundleOnly, `Rust's later offer disables ${m.kind} ${m.mid}: ${ctx}`).toBe(true);
    }
    expect(r.later.open, `the channel is open after the renegotiation: ${ctx}`).toBe(true);
    expect(r.later.media.video.error, ctx).toBeUndefined();
    expect(r.later.media.audio.error, ctx).toBeUndefined();
  }
  expect(r.errors, ctx).toEqual([]);
}

function expectMaxBundleBrowserOffer(r) {
  test.info().annotations.push({ type: "max-bundle-offer", description: JSON.stringify(r.offer) });
  const ctx = JSON.stringify({ offer: r.offer, answer: r.answer, closed: r.closed, rust: r.rust, sctp: r.sctp, sctpPorts: r.sctpPorts, later: r.later, descriptions: r.descriptions });
  expect(r.offer.sections.filter((m) => m.kind === "application").length, ctx).toBe(1);
  expectAcceptsEverySection(r.offer, r.answer, ctx);
  expect(r.opened, `the channel opened: ${ctx}`).toBe(true);
  expect(r.echoed, `5 messages each way: ${ctx}`).toBe(5);
  // Cryptex offered for RTP sections that are all bundle-only when the data section is first
  // (RFC 9335 4 with RFC 9143 7.2) is answered and negotiated.
  if (r.offer.cryptex) {
    expect(r.answer.cryptex, `the offer has a=cryptex, the answer must: ${ctx}`).toBe(true);
    expect(r.rust.cryptex, ctx).toBe(true);
  }
  expectMaxBundleSession(r, ctx);
  if (r.later) {
    expect(r.later.hello, ctx).toEqual(["from-rust", "hello-from-rust"]);
    expect(r.later.echoed, `5 messages each way after the renegotiation: ${ctx}`).toBe(5);
  }
}

function expectMaxBundleRustOffer(r, { browserForm = true } = {}) {
  if (r.refused) {
    test.info().annotations.push({ type: "max-bundle-refused-offer", description: r.refused.offer || "no offer" });
    throw new Error(
      `the browser did not apply Rust's max-bundle offer: errors ${JSON.stringify(r.refused.errors)}; ` +
        `signalingState ${r.refused.signalingState}, offers ${r.refused.remoteOffers}; ` +
        `layout ${JSON.stringify(r.refused.layout)}\n${r.refused.offer}`,
    );
  }
  test.info().annotations.push({ type: "max-bundle-answer", description: JSON.stringify(r.answer) });
  const ctx = JSON.stringify({ offer: r.offer, answer: r.answer, hello: r.hello, sent: r.sent, closed: r.closed, rust: r.rust, sctp: r.sctp, sctpPorts: r.sctpPorts, later: r.later, descriptions: r.descriptions });
  // Rust's initial offer under max-bundle (must-bundle by default, RFC 9429 4.1.1): the first
  // section has a port, every other is port zero and bundle-only (5.2.1), the data section is
  // last ("Lastly", 5.2.1) and names its sctp-port, one group names every mid.
  expect(r.offer.sections.map((m) => m.kind).sort(), ctx).toEqual(["application", "audio", "video"]);
  expect(r.offer.sections[0].port, ctx).not.toBe(0);
  expect(r.offer.sections[0].bundleOnly, ctx).toBe(false);
  for (const m of r.offer.sections.slice(1)) {
    expect([m.port, m.bundleOnly], `${m.kind} ${m.mid}: ${ctx}`).toEqual([0, true]);
  }
  expect(r.offer.sections.at(-1).kind, ctx).toBe("application");
  expect(r.offer.sections.at(-1).sctpPort, ctx).toBeTruthy();
  expect(r.offer.groups.length, ctx).toBe(1);
  expect([...r.offer.groups[0]].sort(), ctx).toEqual(r.offer.sections.map((m) => m.mid).sort());
  // The browser form (Chrome profile): a=rtcp-mux in the bundle-only RTP sections, the tagged
  // section's ICE credentials in every bundle-only section, the fingerprint at session level
  // too; the RFC 9143 7.1.3 form: none of them.
  for (const m of r.offer.sections.slice(1)) {
    expect(m.rtcpMux, `${m.kind} ${m.mid} a=rtcp-mux: ${ctx}`).toBe(browserForm && m.kind !== "application");
    expect(m.iceUfrag, `${m.kind} ${m.mid} a=ice-ufrag: ${ctx}`).toBe(browserForm ? r.offer.sections[0].iceUfrag : null);
  }
  expect(r.offer.sessionFingerprint, `session-level a=fingerprint: ${ctx}`).toBe(browserForm);
  expectAcceptsEverySection(r.offer, r.answer, ctx);
  expect(r.hello, `Rust's message on its channel: ${ctx}`).toBe("hello-from-rust");
  expect(r.sent, `5 messages from the browser reached Rust: ${ctx}`).toBe(5);
  expectMaxBundleSession(r, ctx);
  if (r.later) {
    expect(r.later.hello, ctx).toBe("hello-from-rust");
    expect(r.later.sent, `5 messages from the browser after the renegotiation: ${ctx}`).toBe(5);
  }
}

test("max-bundle: the browser offers audio, video and a data channel, Rust answers", async ({ page }) => {
  expectMaxBundleBrowserOffer(await maxBundleBrowserOffers(page));
});

// The channel created before the tracks. Cryptex is negotiated too (when the browser offers it:
// none in the image does, rtpHeaderEncryptionPolicy unsupported). No browser puts the data
// section first even so (recorded offers, test-env 45898141031): Chromium and WebKit write
// audio, video, application, all ported; Firefox audio first, video and data bundle-only.
test("max-bundle: the browser offers a data channel created before audio and video, Rust answers", async ({ page }) => {
  expectMaxBundleBrowserOffer(await maxBundleBrowserOffers(page, { dataFirst: true, cryptex: true }));
});

test("max-bundle: Rust offers audio, video and a data channel (Chrome profile), the browser answers", async ({ page }) => {
  expectMaxBundleRustOffer(await maxBundleRustOffers(page, { dataChannel: "after" }));
});

test("max-bundle: Rust offers a data channel created before audio and video (Chrome profile), the browser answers", async ({ page }) => {
  expectMaxBundleRustOffer(await maxBundleRustOffers(page, { dataChannel: "before" }));
});

test("max-bundle: after the browser's offer, a renegotiation from each side keeps the data channel open", async ({ page }) => {
  expectMaxBundleBrowserOffer(await maxBundleBrowserOffers(page, { renegotiate: true }));
});

test("max-bundle: after Rust's offer (Chrome profile), a renegotiation from each side keeps the data channel open", async ({ page }) => {
  expectMaxBundleRustOffer(await maxBundleRustOffers(page, { dataChannel: "after", renegotiate: true }));
});

// Rust's default profile writes the bundle-only sections in the RFC 9143 7.1.3 / 9.3.1.1 form
// (no a=rtcp-mux, no BUNDLE attribute at all). Every browser in the matrix refuses it
// (test-env 45900172027): the cell records that refusal as na-browser, with the browser's own
// error text, and passes in full if a browser ever takes the offer. A refusal for any other
// reason fails the cell.
const RTCP_MUX_REFUSAL = /rtcp-mux must be enabled when BUNDLE is enabled|missing a=rtcp-mux, which is required by rtcpMuxPolicy/;
test("max-bundle: Rust offers audio, video and a data channel in the RFC 9143 form (default profile), the browser answers or refuses", async ({ page }) => {
  const r = await maxBundleRustOffers(page, { dataChannel: "after", profile: null });
  if (r.refused) {
    test.info().annotations.push({ type: "max-bundle-refused-offer", description: r.refused.offer || "no offer" });
    const said = r.refused.errors.join(" ");
    expect(said, `refused for another reason: ${JSON.stringify(r.refused)}`).toMatch(RTCP_MUX_REFUSAL);
    naBrowser(
      true,
      `this browser refuses an initial offer whose bundle-only RTP section has no a=rtcp-mux (the RFC form): ${said}`,
      "RFC 9143 7.1.3 (no IDENTICAL / TRANSPORT attribute in a bundle-only m= section) and 9.3.1.1 (a=rtcp-mux \"excluding any bundle-only m= sections\"); observed at run time, first in test-env 45900172027; SettingEngineBuilder::with_bundle_only_sections_in_browser_form (Chrome profile) is the form browsers take",
    );
  }
  expectMaxBundleRustOffer(r, { browserForm: false });
});

// ---- a wrong DTLS fingerprint (RFC 5763 5, RFC 8122 5) ----

test("wrong fingerprint in Rust's answer: the browser fails the connection", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    s.pc.createDataChannel("fp");
    s.mungeAnswer = Interop.wrongFingerprint;
    await s.negotiate();
    const state = await Interop.until(
      () => (["failed", "connected"].includes(s.pc.connectionState) ? s.pc.connectionState : null),
      30000,
      "failed",
    ).catch(() => s.pc.connectionState);
    s.close();
    return { state };
  }, WS);
  expect(r.state).toBe("failed");
});

test("wrong fingerprint in the browser's offer: Rust fails the connection", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, {});
    s.pc.createDataChannel("fp");
    await s.negotiate(Interop.wrongFingerprint);
    let report;
    await Interop.until(async () => {
      report = await s.report();
      return report.state === "failed" || report.state === "connected";
    }, 30000, "Rust's state").catch(() => {});
    s.close();
    return { rust: report?.state, browser: s.pc.connectionState };
  }, WS);
  expect(r.rust, "Rust must end as failed (W3C 5.5.1), never connected").toBe("failed");
});

// ---- simulcast with RTX (RFC 8852 repaired-rtp-stream-id) ----

test("simulcast with RTX: every layer is repaired under netem", async ({ page }) => {
  await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "count" });
    window.S = s;
    const track = Interop.canvasStream(1280, 720).getVideoTracks()[0];
    const tr = s.pc.addTransceiver(track, {
      direction: "sendonly",
      sendEncodings: [
        { rid: "q", scaleResolutionDownBy: 4.0, maxBitrate: 100000 },
        { rid: "h", scaleResolutionDownBy: 2.0, maxBitrate: 200000 },
        { rid: "f", maxBitrate: 400000 },
      ],
    });
    window.TR = tr;
    Interop.prefer(tr, "video", "video/VP8");
    const params = tr.sender.getParameters();
    try {
      params.degradationPreference = "maintain-resolution";
      await tr.sender.setParameters(params);
    } catch {}
    await s.negotiate();
    await s.connected();
  }, WS);
  const answer = await page.evaluate(() => S.pc.remoteDescription.sdp);
  const restore = impair(rustUdpPort(answer));
  let r;
  try {
    r = await page.evaluate(async () => {
      await Interop.sleep(15000);
      const sent = {};
      (await S.pc.getStats()).forEach((x) => {
        if (x.type === "outbound-rtp" && x.kind === "video" && x.rid) {
          sent[x.rid] = {
            packets: x.packetsSent || 0,
            width: x.frameWidth,
            retransmitted: x.retransmittedPacketsSent,
            nacks: x.nackCount,
            limit: x.qualityLimitationReason,
          };
        }
      });
      const report = await S.report();
      return {
        sent,
        report,
        accepted: (TR.sender.getParameters().encodings || []).map((e) => e.rid).filter(Boolean),
        offeredRids: [...S.pc.localDescription.sdp.matchAll(/^a=rid:(\S+) send/gm)].map((m) => m[1]),
        rrid: /urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id/.test(S.pc.remoteDescription.sdp),
        rtx: Interop.mlines(S.pc.remoteDescription.sdp)[0].rtx,
      };
    });
  } finally {
    restore();
  }
  await page.evaluate(() => S.close());
  naBrowser(
    r.accepted.length < 3 || r.offeredRids.length < 3,
    "this browser does not send three simulcast encodings",
    `getParameters().encodings ${JSON.stringify(r.accepted)}, offer a=rid ${JSON.stringify(r.offeredRids)}`,
  );
  naBrowser(
    r.sent.q?.width > 1280 / 2,
    `the browser encodes layer q at ${r.sent.q?.width} px wide, not a quarter of the 1280 px input: ` +
      "its encoder does not do simulcast (one stream from the full frame, on the first encoding)",
    `outbound-rtp.frameWidth of rid "q" against its scaleResolutionDownBy 4 (webrtc-pc 5.2; ` +
      `W3C webrtc-stats 7.3): ${JSON.stringify(r.sent)}`,
  );
  const quiet = ["q", "h", "f"].filter((x) => (r.sent[x]?.packets || 0) <= 20);
  naEnv(
    quiet.length > 0 && Object.values(r.sent).some((v) => v.limit === "cpu"),
    `the browser held back layer(s) ${quiet.join(",")} for lack of CPU in the test container`,
    `outbound-rtp.qualityLimitationReason = "cpu" (W3C webrtc-stats 7.3): ${JSON.stringify(r.sent)}`,
  );
  expect(quiet, JSON.stringify(r.sent)).toEqual([]);
  expect(r.rtx, "the Rust answer negotiates no RTX").toBe(true);
  expect(r.rrid, "the Rust answer has no repaired-rtp-stream-id extension").toBe(true);
  for (const rid of ["q", "h", "f"]) {
    const cov = r.report.coverage.filter((c) => c.key.startsWith(`video:${rid}:`));
    expect(cov.length, `no packets on ${rid}: ${JSON.stringify(r.report.coverage)}`).toBeGreaterThan(0);
    const c = cov.reduce((a, b) => (b.span > a.span ? b : a));
    expect(c.missing / Math.max(c.span, 1), `layer ${rid} still missing after RTX: ${JSON.stringify(c)}`).toBeLessThan(0.01);
    const s = r.sent[rid];
    if (s?.retransmitted !== undefined) expect(s.retransmitted, `layer ${rid}: ${JSON.stringify(s)}`).toBeGreaterThan(0);
  }
});

// ---- getStats() against the Rust side's counters (W3C webrtc-stats 7.3, 7.4) ----

test("getStats: RTP counters agree with the Rust side's", async ({ page }) => {
  const r = await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "reflect", audio: true });
    s.pc.addTransceiver(Interop.audioStream().getAudioTracks()[0], { direction: "sendrecv" });
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    await s.negotiate();
    await s.connected();
    await Interop.sleep(6000);
    const browser = { outbound: [], inbound: [] };
    (await s.pc.getStats()).forEach((x) => {
      if (x.kind !== "audio") return;
      if (x.type === "outbound-rtp") browser.outbound.push({ ssrc: x.ssrc, packetsSent: x.packetsSent });
      if (x.type === "inbound-rtp") browser.inbound.push({ ssrc: x.ssrc, packetsReceived: x.packetsReceived });
    });
    const report = await s.report();
    s.close();
    return { browser, rust: report.stats };
  }, WS);
  const close = (a, b) => Math.abs(a - b) <= Math.max(25, 0.03 * Math.max(a, b));
  const bo = r.browser.outbound[0];
  const ri = r.rust.inbound.find((x) => x.ssrc === bo?.ssrc);
  expect(ri, `Rust has no inbound-rtp for the browser's SSRC ${bo?.ssrc}: ${JSON.stringify(r)}`).toBeTruthy();
  expect(bo.packetsSent).toBeGreaterThan(100);
  expect(close(bo.packetsSent, ri.packetsReceived), `browser sent ${bo.packetsSent}, Rust received ${ri.packetsReceived}`).toBe(true);
  const bi = r.browser.inbound[0];
  const ro = r.rust.outbound.find((x) => x.ssrc === bi?.ssrc);
  expect(ro, `Rust has no outbound-rtp for the SSRC the browser receives: ${JSON.stringify(r)}`).toBeTruthy();
  expect(close(ro.packetsSent, bi.packetsReceived), `Rust sent ${ro.packetsSent}, browser received ${bi.packetsReceived}`).toBe(true);
});

// ---- a codec of another clock rate mid-stream (RFC 7160 4.1, RFC 8834 4.3) ----

// Rust sends an Opus track and streams the fixture; then it goes on with a 440 Hz tone in PCMU
// (8 kHz) on the payload type the negotiation gave PCMU, then in PCMA (the same clock rate),
// and then back to Opus. By default the stream stays on one SSRC. With `?ssrc_per_clock_rate=1`
// (`with_ssrc_per_clock_rate(true)`, RFC 7160 section 4.1: "MUST use a different SSRC for each
// different clock rate") the switch to 8 kHz moves the stream to a new SSRC, PCMA stays on it,
// and the return to 48 kHz takes yet another one after a BYE. Either way the browser's receiver
// must keep receiving and playing: what it counts on its track's inbound-rtp and which SSRCs
// its getSynchronizationSources() saw (webrtc-pc 5.3).
//
// The one-SSRC form is the default because libwebrtc's receivers (Chromium, WebKit) do not
// follow the new SSRC: in train 9 round 4 their track stayed on the signalled SSRC and counted
// no packet from the switch on, in both offer directions, while Firefox followed. The RFC-form
// cells are n/a there, on that observation, and a real check on Firefox.
//
// The section has to carry Opus, PCMU and PCMA: the scenario's `audio_codecs` sets them as
// the Rust track's codec preferences (its encoding names Opus, which alone narrows the
// section to Opus). With `rustOffers` Rust offers and the browser answers; otherwise the
// browser offers (a recvonly audio transceiver) and Rust answers. Both descriptions' audio
// formats are in every result, so a failure shows what was negotiated.
const SWITCH_CODECS = ["OPUS", "PCMU", "PCMA"];

async function audioClockRateSwitch(page, url, rustOffers) {
  return page.evaluate(async ([ws, rustOffers, codecs]) => {
    const audioFormats = (sdp) => {
      const section = (sdp || "").split(/\r\n(?=m=)/).find((x) => x.startsWith("m=audio")) || "";
      return [...section.matchAll(/^a=rtpmap:\d+ ([^/\r\n]+)\/(\d+)/gm)].map((x) => `${x[1]}/${x[2]}`);
    };
    const caps = (RTCRtpReceiver.getCapabilities("audio")?.codecs || []).map((c) => `${c.mimeType}/${c.clockRate}`);
    const has = (mime) => caps.some((c) => c.toLowerCase().startsWith(`${mime.toLowerCase()}/`));
    const scenario = rustOffers
      ? { audio_codecs: codecs }
      : { media: "send", audio: true, audio_codecs: codecs };
    const s = await Interop.open(ws, scenario);
    let receiver = null;
    s.pc.ontrack = (e) => {
      receiver = e.receiver;
      Interop.sink(new MediaStream([e.track]));
    };
    if (rustOffers) {
      s.pc.createDataChannel("first");
      await s.negotiate();
      await s.connected();
      s.send({ type: "request-offer", tracks: ["OPUS"] });
      await Interop.until(() => s.remoteOffers > 0 && s.pc.signalingState === "stable" && receiver, 15000, "Rust's offer");
    } else {
      s.pc.addTransceiver("audio", { direction: "recvonly" });
      await s.negotiate();
      await s.connected();
      await Interop.until(() => receiver, 15000, "the browser's audio track");
    }
    const formats = {
      offer: audioFormats((rustOffers ? s.pc.remoteDescription : s.pc.localDescription)?.sdp),
      answer: audioFormats((rustOffers ? s.pc.localDescription : s.pc.remoteDescription)?.sdp),
    };
    const browser = { caps, pcmu: has("audio/PCMU"), pcma: has("audio/PCMA") };
    const negotiated = ["PCMU/8000", "PCMA/8000"].every((f) => formats.answer.some((a) => a.toUpperCase() === f));
    if (!browser.pcmu || !browser.pcma || !negotiated) {
      s.close();
      return { rustOffers, browser, formats, negotiated };
    }
    const snapshot = async () => {
      const stats = await receiver.getStats();
      const mimes = {};
      stats.forEach((x) => {
        if (x.type === "codec") mimes[x.id] = x.mimeType;
      });
      const out = { packets: 0, samples: undefined, concealed: undefined, inbound: [] };
      stats.forEach((x) => {
        if (x.type !== "inbound-rtp") return;
        out.packets += x.packetsReceived || 0;
        if (x.totalSamplesReceived !== undefined) out.samples = (out.samples || 0) + x.totalSamplesReceived;
        if (x.concealedSamples !== undefined) out.concealed = (out.concealed || 0) + x.concealedSamples;
        out.inbound.push({ ssrc: x.ssrc, packetsReceived: x.packetsReceived, mime: mimes[x.codecId] });
      });
      out.sources = receiver.getSynchronizationSources().map((x) => x.source);
      return out;
    };
    const wire = async () => {
      const report = await s.report();
      return { ssrc: report.sent.find((x) => /^audio\//i.test(x.mime))?.wireSsrc, errors: report.errors };
    };
    // Runs `ms` of one format: the packets and the played (not concealed) samples the
    // receiver counted over it, and the SSRC Rust sent it with.
    const phase = async (codec, ms) => {
      if (codec) s.send({ type: "switch-codec", codec });
      await Interop.sleep(700);
      const before = await snapshot();
      await Interop.sleep(ms);
      const after = await snapshot();
      const delta = (k) => (after[k] === undefined || before[k] === undefined ? undefined : after[k] - before[k]);
      const concealed = delta("concealed");
      const samples = delta("samples");
      const w = await wire();
      return {
        codec: codec || "OPUS",
        packets: after.packets - before.packets,
        played: samples === undefined ? undefined : samples - (concealed || 0),
        wire: w.ssrc,
        sources: after.sources,
        inbound: after.inbound,
        errors: w.errors,
      };
    };
    await Interop.until(async () => (await snapshot()).packets > 50, 15000, "50 Opus packets").catch(() => {});
    const opus = await phase(null, 3000);
    const pcmu = await phase("PCMU", 4000);
    const pcma = await phase("PCMA", 4000);
    const back = await phase("OPUS", 4000);
    s.close();
    return { rustOffers, browser, formats, negotiated, opus, pcmu, pcma, back, errors: back.errors.concat(s.errors) };
  }, [url, rustOffers, SWITCH_CODECS]);
}

function expectAudioFollowsTheSwitch(r) {
  // RFC 7874 section 4 has every WebRTC endpoint support PCMA and PCMU: only a browser whose
  // own capability API lacks one is n/a.
  naBrowser(
    !r.browser.pcmu || !r.browser.pcma,
    "this browser cannot receive PCMU and PCMA",
    `RTCRtpReceiver.getCapabilities("audio"): ${JSON.stringify(r.browser.caps)}`,
  );
  expect(r.negotiated, `the audio section did not negotiate PCMU and PCMA: ${JSON.stringify(r)}`).toBe(true);
  expect(r.errors, JSON.stringify(r)).toEqual([]);
  for (const p of [r.opus, r.pcmu, r.pcma, r.back]) {
    // 20 ms frames: about 50 packets a second, at least 100 in the four seconds measured.
    expect(p.packets, `${p.codec}: the browser's receiver stopped counting packets: ${JSON.stringify(r)}`)
      .toBeGreaterThan(p === r.opus ? 75 : 100);
    if (p.played !== undefined) {
      expect(p.played, `${p.codec}: the browser played only concealment: ${JSON.stringify(r)}`).toBeGreaterThan(0);
    }
    expect(p.sources, `${p.codec}: the receiver saw no packet of SSRC ${p.wire}: ${JSON.stringify(r)}`).toContain(p.wire);
    // The format the browser decoded the phase as: the payload type Rust put on its packets.
    // (Opus once went out on PCMU's number when Rust offered: the payload type was read from
    // the sender's parameters before the answer.)
    const mime = p.inbound.find((x) => x.ssrc === p.wire)?.mime;
    if (mime !== undefined) {
      expect(mime.toLowerCase(), `${p.codec}: the browser decoded it as ${mime}: ${JSON.stringify(r)}`).toBe(`audio/${p.codec.toLowerCase()}`);
    }
  }
}

function expectAnSsrcPerClockRate(r) {
  // libwebrtc keeps a single-stream receiver on the signalled SSRC: the phases Rust sent under
  // a new SSRC reach no track. n/a when that is what happened, so a libwebrtc that starts to
  // follow makes the cell a pass.
  const libwebrtc = /^(chromium|webkit)/.test(test.info().project.name);
  const moved = [r.pcmu, r.pcma, r.back].filter((p) => p && r.opus && p.wire !== r.opus.wire);
  const unfollowed = moved.filter((p) => p.packets <= 100);
  naBrowser(
    libwebrtc && r.opus?.packets > 75 && unfollowed.length > 0,
    "libwebrtc keeps the track on the signalled SSRC and stops counting when Rust moves to a new SSRC for another clock rate",
    `observed: Opus on SSRC ${r.opus?.wire} counted ${r.opus?.packets} packets; ` +
      unfollowed.map((p) => `${p.codec} on SSRC ${p.wire} counted ${p.packets}, the receiver saw sources ${JSON.stringify(p.sources)}`).join("; "),
  );
  expectAudioFollowsTheSwitch(r);
  expect(r.pcmu.wire, `8 kHz after 48 kHz is another SSRC (RFC 7160 4.1): ${JSON.stringify(r)}`).not.toBe(r.opus.wire);
  expect(r.pcma.wire, `PCMA after PCMU is the same clock rate, the same SSRC: ${JSON.stringify(r)}`).toBe(r.pcmu.wire);
  expect([r.opus.wire, r.pcmu.wire], `a return to 48 kHz takes a new SSRC (RFC 7160 4.1): ${JSON.stringify(r)}`).not.toContain(r.back.wire);
}

function expectOneSsrc(r) {
  expectAudioFollowsTheSwitch(r);
  expect(new Set([r.opus.wire, r.pcmu.wire, r.pcma.wire, r.back.wire]).size, JSON.stringify(r)).toBe(1);
}

test("a codec of another clock rate mid-stream: one SSRC, the default", async ({ page }) => {
  expectOneSsrc(await audioClockRateSwitch(page, WS, true));
});

test("a codec of another clock rate mid-stream, an SSRC per clock rate (with_ssrc_per_clock_rate(true)): the browser follows Rust to each new SSRC", async ({ page }) => {
  expectAnSsrcPerClockRate(await audioClockRateSwitch(page, `${WS}/?ssrc_per_clock_rate=1`, true));
});

test("a codec of another clock rate mid-stream, the browser offering: one SSRC, the default", async ({ page }) => {
  expectOneSsrc(await audioClockRateSwitch(page, WS, false));
});

test("a codec of another clock rate mid-stream, the browser offering, an SSRC per clock rate (with_ssrc_per_clock_rate(true)): it follows Rust to each new SSRC", async ({ page }) => {
  expectAnSsrcPerClockRate(await audioClockRateSwitch(page, `${WS}/?ssrc_per_clock_rate=1`, false));
});

// ---- the browser's SSRCs unsignalled: RTX found by its payload type (RFC 4588 5.3) ----

// The loss recovery above, with every a=ssrc and a=ssrc-group line removed from the offer Rust
// receives: Rust learns the browser's video SSRC from its first packet (MID), and its RTX SSRC
// only by the RTX payload type's apt in that single-stream section; RTX that arrives before
// any original (a browser's early padding probes) is dropped. NACK and RTX must still repair
// what netem drops.
// One attempt of the cell below (see lossRecoveryAttempt).
async function unsignalledLossRecoveryAttempt(page) {
  await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "reflect", video: "VP8" });
    window.S = s;
    const tr = s.pc.addTransceiver(Interop.canvasStream(640, 480).getVideoTracks()[0], { direction: "sendrecv" });
    Interop.prefer(tr, "video", "video/VP8");
    s.pc.ontrack = (e) => Interop.sink(new MediaStream([e.track]));
    await s.negotiate((sdp) => sdp.replace(/^a=ssrc(-group)?:[^\r\n]*\r?\n/gm, ""));
    await s.connected();
  }, WS);
  const answer = await page.evaluate(() => S.pc.remoteDescription.sdp);
  const dropsBefore = netemDrops();
  const restore = impair(rustUdpPort(answer));
  let r;
  try {
    r = await page.evaluate(async () => {
      const views = [await Interop.codecView(S.pc)];
      await Interop.sleep(6000);
      views.push(await Interop.codecView(S.pc));
      await Interop.sleep(6000);
      views.push(await Interop.codecView(S.pc));
      let out = null;
      (await S.pc.getStats()).forEach((x) => {
        if (x.type === "outbound-rtp" && x.kind === "video") out = x;
      });
      const report = await S.report();
      const frames = (await Interop.inbound(S.pc, "video"))?.framesDecoded || 0;
      const offPt = Interop.receivedOutside(report, S.pc.localDescription.sdp);
      const notInAnswer = Interop.receivedOutside(report, S.pc.remoteDescription.sdp);
      const defaults = offPt.length ? await Interop.defaultCodecLines("video") : null;
      return {
        out, report, frames, views, offPt, notInAnswer, defaults, descriptions: S.descriptions,
        rtx: Interop.mlines(S.pc.remoteDescription.sdp)[0].rtx,
      };
    });
  } finally {
    restore();
  }
  const drops = netemDrops() - dropsBefore;
  await page.evaluate(() => S.close());
  return { r, drops };
}

test("loss recovery with the browser's SSRCs unsignalled: RTX is associated by its payload type", async ({ page }) => {
  test.setTimeout(120_000);
  const { r, drops } = await unlessOffFormat(page, await unsignalledLossRecoveryAttempt(page), unsignalledLossRecoveryAttempt);
  expect(drops, "netem dropped nothing: the filter did not apply").toBeGreaterThan(0);
  expect(r.rtx, "the Rust answer negotiates no RTX for the video").toBe(true);
  expect(r.report.errors).toEqual([]);
  const video = r.report.coverage.filter((c) => c.key.startsWith("video:"));
  expect(video.length, JSON.stringify(r.report.coverage)).toBeGreaterThan(0);
  const v = video.reduce((a, b) => (b.span > a.span ? b : a));
  expect(v.span, JSON.stringify(v)).toBeGreaterThan(150);
  expect(v.missing / v.span, `still missing after NACK/RTX: ${JSON.stringify(v)}`).toBeLessThan(0.005);
  if (r.out?.retransmittedPacketsSent !== undefined) {
    expect(r.out.retransmittedPacketsSent, JSON.stringify(r.out)).toBeGreaterThan(0);
  }
  // The reflected video still decodes: no stream of Rust's receiver was taken over by RTX.
  // A picture the browser cannot complete in time makes its decoder ask Rust for a key frame;
  // the reflecting peer passes the request on to the browser's encoder, as a forwarder does
  // (examples/interop-peer `reflect`), so one late packet does not stop the count until the
  // encoder's own next key frame.
  const pli = r.report.rtcp?.pli || 0;
  console.log(`[${test.info().project.name}] unsignalled loss recovery: ${r.frames} frames decoded, ${pli} key-frame requests reached Rust, ${r.report.plisForwarded} passed to the browser`);
  if (pli > 0) expect(r.report.plisForwarded, "the reflecting peer passed no key-frame request on").toBeGreaterThan(0);
  expect(r.frames, JSON.stringify(r)).toBeGreaterThan(100);
});

// ---- SCTP: a gap filled through a closed receive window (RFC 9260 section 6.2) ----

// RFC 9260 6.2: "When the receiver's advertised window is 0, ... if the new incoming DATA
// chunk holds a TSN value less than the largest TSN received so far, then the receiver SHOULD
// drop the largest TSN held for reordering and accept the new incoming DATA chunk."
//
// The browser sends ZERO_WINDOW_COUNT messages on an ordered, reliable channel, each of a
// length of its own (900 + i bytes: one per DATA chunk), and Rust does not echo them. Rust's
// receive buffer is 8 KiB (`?sctp_receive_buffer=8192`), and it loses the fifth large datagram
// after the first message and the next one of the same size (`?drop_inbound_data=5`): a DATA
// chunk's first transmission and its first retransmission. The messages after it fill the
// buffer behind the gap, so Rust advertises a closed window (a_rwnd 0) with them in a Gap Ack
// Block; the next copy of the lost chunk (the browser's T3-rtx) fills the gap through the
// closed window.
//
// By default Rust takes it with nothing dropped (up to one message beyond the buffer). With
// `?zero_window_renege=1` (`with_sctp_zero_window_renege(true)`, the RFC form) it drops the
// largest TSN held, which a Gap Ack Block had acknowledged: a renege (6.2.1), and the browser
// must send that chunk again. libwebrtc's dcSCTP never sends again a chunk a Gap Ack Block
// acknowledged (net/dcsctp/tx/outstanding_data.cc: `NackItem` returns for `is_acked()`,
// `NackAll` skips them), so the channel stops at the dropped chunk. dcSCTP is the SCTP stack
// of all three browsers here: Chromium, WebKit (libwebrtc), and Firefox, which turned it on
// in Firefox 146 (Mozilla bug 1997590, `media.peerconnection.sctp.use_dcsctp` true) and
// removed usrsctp in bug 2072337 (the image's Firefox is 157, Playwright 1.64.1). Observed,
// that is the cell's na-browser, the evidence that keeps the RFC form out of the default; a
// browser that sends the chunk again makes the cell a pass.
//
// Whether the window is advertised closed when the gap filler arrives is the browser's sending
// pattern, not Rust's: the sender counts the lost chunk as outstanding against Rust's a_rwnd,
// so it can stop with Rust's window still advertised open, and then the gap is filled through
// an open window (no renege, everything delivered in under a second). WebKit did so in about
// two runs of three (test-env 46501450388, 46502439942, ...: reneged 0, 200 of 200 after 0.6 s,
// as the default cell), Chromium and Firefox not once. Rust reports how many gap fillers arrived
// through a window it last advertised as 0 (`closedWindowGapFills`,
// `AssociationStats::get_num_closed_window_gap_fills`), whatever the setting does with them;
// the scenario runs again, on a new association, until that happened, up to
// ZERO_WINDOW_ATTEMPTS times.
const ZERO_WINDOW_COUNT = 200;
const ZERO_WINDOW_ATTEMPTS = 12;

async function zeroWindowGapFill(page, query) {
  const misses = [];
  for (let attempt = 1; ; attempt++) {
    const r = await zeroWindowGapFillOnce(page, query);
    r.openWindowAttempts = misses;
    if ((r.sctpStats?.closedWindowGapFills || 0) > 0 || attempt >= ZERO_WINDOW_ATTEMPTS) return r;
    // Only a gap filled through an open window is run again; anything else is the cell's to judge.
    if (r.errors.length > 0 || r.dropped?.count !== 2 || (r.sctpStats?.reneged || 0) > 0) return r;
    misses.push({ received: r.received, seconds: r.seconds, datas: r.sctpStats?.datas });
  }
}

async function zeroWindowGapFillOnce(page, query) {
  return page.evaluate(async ([ws, count]) => {
    const s = await Interop.open(ws, { echo: false });
    const dc = s.pc.createDataChannel("zero-window", { ordered: true });
    await s.negotiate();
    await s.connected();
    if (dc.readyState !== "open") await new Promise((r) => (dc.onopen = r));
    for (let i = 0; i < count; i++) {
      const b = new Uint8Array(900 + i);
      new DataView(b.buffer).setUint32(0, i);
      dc.send(b);
    }
    let report = await s.report();
    const started = Date.now();
    while (report.dcReceived < count && Date.now() - started < 25000) {
      await Interop.sleep(500);
      report = await s.report();
    }
    const r = {
      received: report.dcReceived,
      count,
      seconds: (Date.now() - started) / 1000,
      sctpStats: report.sctpStats,
      dropped: report.inboundDropped,
      bufferedAmount: dc.bufferedAmount,
      state: report.state,
      errors: report.errors.concat(s.errors),
    };
    s.close();
    return r;
  }, [`${WS}/?sctp_receive_buffer=8192&drop_inbound_data=5${query}`, ZERO_WINDOW_COUNT]);
}

function expectGapFillScenario(r) {
  console.log(`[${test.info().project.name}] zero window gap fill: ${JSON.stringify(r)}`);
  expect(r.errors).toEqual([]);
  expect(r.dropped?.count, `precondition: a DATA chunk and its first retransmission lost: ${JSON.stringify(r)}`).toBe(2);
  expect(
    r.sctpStats?.closedWindowGapFills,
    `precondition: a gap filler reached Rust through a window it advertised closed (in ${ZERO_WINDOW_ATTEMPTS} associations): ${JSON.stringify(r)}`,
  ).toBeGreaterThan(0);
}

test("SCTP: a gap filled through a closed receive window, the default: taken with nothing dropped", async ({ page }) => {
  test.setTimeout(120_000);
  const r = await zeroWindowGapFill(page, "");
  expectGapFillScenario(r);
  expect(r.sctpStats?.reneged, JSON.stringify(r)).toBe(0);
  expect(r.received, `messages delivered: ${JSON.stringify(r)}`).toBe(r.count);
});
test("SCTP: a gap filled through a closed receive window, with_sctp_zero_window_renege(true): the browser sends the reneged chunk again", async ({ page }) => {
  test.setTimeout(120_000);
  const r = await zeroWindowGapFill(page, "&zero_window_renege=1");
  expectGapFillScenario(r);
  // Rust's own part: a gap filler through a closed window, so the setting must renege.
  expect(r.sctpStats?.reneged, `Rust reneged on the largest TSN held: ${JSON.stringify(r)}`).toBeGreaterThan(0);
  // dcSCTP in every browser of the matrix (Firefox since 146).
  const dcsctp = /^(chromium|webkit|firefox)/.test(test.info().project.name);
  naBrowser(
    dcsctp && r.received < r.count,
    "the browser's SCTP stack (dcSCTP: libwebrtc's, Firefox's since 146, Mozilla bug 1997590) never sends again a chunk a Gap Ack Block acknowledged, so a reliable channel stops at the chunk the receiver reneged on (RFC 9260 6.2.1)",
    `observed: Rust reneged on ${r.sctpStats?.reneged} TSN; ${r.received} of ${r.count} messages delivered after ${r.seconds} s, ` +
      `the browser's bufferedAmount ${r.bufferedAmount}; net/dcsctp/tx/outstanding_data.cc @ a222406d (NackItem, NackAll)`,
  );
  expect(r.received, `messages delivered: ${JSON.stringify(r)}`).toBe(r.count);
});

// ---- video receive pipeline vs Chromium-to-Chromium under netem (issue #103) ----

async function spawnChromeReceiver(port) {
  const script = fileURLToPath(new URL("./chrome-receiver.mjs", import.meta.url));
  let logs = "";
  const proc = spawn(
    "ip",
    ["netns", "exec", "open-b", "node", script, "--listen", `203.0.113.51:${port}`],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  proc.stdout.on("data", (d) => { logs += d.toString(); });
  proc.stderr.on("data", (d) => { logs += d.toString(); });
  const url = `http://203.0.113.51:${port}`;
  const deadline = Date.now() + 15_000;
  let ready = false;
  while (Date.now() < deadline) {
    if (proc.exitCode !== null) break;
    try {
      const r = await fetch(`${url}/health`);
      if (r.ok) {
        ready = true;
        break;
      }
    } catch {}
    await new Promise((r) => setTimeout(r, 150));
  }
  const stop = async () => {
    try {
      await fetch(`${url}/close`, { method: "POST" }).catch(() => {});
    } catch {}
    if (proc.exitCode === null && proc.signalCode === null) {
      const exited = new Promise((res) => proc.once("exit", res));
      try { proc.kill("SIGTERM"); } catch {}
      await Promise.race([exited, new Promise((r) => setTimeout(r, 3000))]);
      if (proc.exitCode === null && proc.signalCode === null) {
        try { proc.kill("SIGKILL"); } catch {}
      }
    }
  };
  if (!ready) {
    await stop();
    throw new Error(`chrome-receiver failed to listen on ${url}: ${logs}`);
  }
  return { url, logs: () => logs, stop };
}

test("video receive pipeline matches Chromium-to-Chromium freeze count and jitter-buffer delay within 10% under netem", async ({ page }) => {
  const project = test.info().project.name;
  naBrowser(
    project !== "chromium",
    "ReceiveConfig::chrome() parity cell compares rtci-video against Chromium-to-Chromium libwebrtc on the same netem trace",
    "ReceiveConfig::chrome() models Chromium/libwebrtc's jitter-buffer and freeze definitions; Firefox and WebKit use different jitter-buffer/freeze models",
  );
  test.setTimeout(90_000);

  // 1. Chromium (open-a) -> rtci-video ReceiveConfig::chrome() (open-b) under band 1:6 (netem delay 30ms 10ms).
  await page.evaluate(async (ws) => {
    const s = await Interop.open(ws, { media: "pipeline", video: "VP8", receiveConfig: "chrome" });
    window.S = s;
    const tr = s.pc.addTransceiver(Interop.canvasStream(320, 240).getVideoTracks()[0], { direction: "sendonly" });
    Interop.prefer(tr, "video", "video/VP8");
    await s.negotiate();
    await s.connected();
  }, WS);
  const rtciAnswer = await page.evaluate(() => S.pc.remoteDescription.sdp);
  const restoreRtci = impairToOpenBPort(rustUdpPort(rtciAnswer), "1:6", 0);
  let rtci1;
  let rtci2;
  try {
    await new Promise((r) => setTimeout(r, 2500));
    rtci1 = await page.evaluate(() => S.report());
    await new Promise((r) => setTimeout(r, 10_000));
    rtci2 = await page.evaluate(() => S.report());
  } finally {
    restoreRtci();
    await page.evaluate(() => {
      S.pc.getSenders().forEach((x) => x.track && x.track.stop());
      S.close();
    });
  }

  // 2. Chromium (open-a) -> Chromium receiver (open-b) under the identical band 1:6 netem trace.
  const rx = await spawnChromeReceiver(18900 + test.info().parallelIndex);
  let restoreChrome = null;
  let ch1;
  let ch2;
  try {
    const offerSdp = await page.evaluate(async () => {
      const pc = new RTCPeerConnection();
      window.__chTx = pc;
      const tr = pc.addTransceiver(Interop.canvasStream(320, 240).getVideoTracks()[0], { direction: "sendonly" });
      Interop.prefer(tr, "video", "video/VP8");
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
      return pc.localDescription.sdp;
    });
    const offerRes = await fetch(`${rx.url}/offer`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ sdp: offerSdp }),
    });
    expect(offerRes.ok, `chrome-receiver /offer failed: ${rx.logs()}`).toBe(true);
    const { sdp: answerSdp } = await offerRes.json();
    await page.evaluate(async (sdp) => {
      const pc = window.__chTx;
      await pc.setRemoteDescription({ type: "answer", sdp });
      await Interop.until(() => pc.connectionState === "connected", 20_000, "Chromium-to-Chromium connected");
    }, answerSdp);
    const rxInit = await (await fetch(`${rx.url}/stats`)).json();
    const rxPort = rxInit.selectedLocalPort || rustUdpPort(answerSdp);
    restoreChrome = impairToOpenBPort(rxPort, "1:6", 1);

    await new Promise((r) => setTimeout(r, 2500));
    ch1 = (await (await fetch(`${rx.url}/stats`)).json()).inbound;
    await new Promise((r) => setTimeout(r, 10_000));
    ch2 = (await (await fetch(`${rx.url}/stats`)).json()).inbound;
  } finally {
    if (restoreChrome) restoreChrome();
    await page.evaluate(() => {
      if (window.__chTx) {
        window.__chTx.getSenders().forEach((x) => x.track && x.track.stop());
        window.__chTx.close();
        window.__chTx = null;
      }
    });
    await rx.stop();
  }

  const rs1 = rtci1.pipeline?.streams?.[0];
  const rs2 = rtci2.pipeline?.streams?.[0];
  expect(rs1 && rs2, `rtci pipeline stats missing: ${JSON.stringify({ rtci1, rtci2 })}`).toBeTruthy();
  expect(ch1 && ch2, `chrome-receiver stats missing: ${JSON.stringify({ ch1, ch2 })}`).toBeTruthy();
  expect(rtci2.pipeline.decoderErrors).toBe(0);

  const rtciFrames = rs2.framesDecoded - rs1.framesDecoded;
  const chromeFrames = ch2.framesDecoded - ch1.framesDecoded;
  const rtciFreezes = rs2.freezeCount - rs1.freezeCount;
  const chromeFreezes = ch2.freezeCount - ch1.freezeCount;
  const rtciEmitted = Math.max(1, rs2.jitterBufferEmittedCount - rs1.jitterBufferEmittedCount);
  const chromeEmitted = Math.max(1, ch2.jitterBufferEmittedCount - ch1.jitterBufferEmittedCount);
  const rtciJbMs = ((rs2.jitterBufferDelay - rs1.jitterBufferDelay) / rtciEmitted) * 1000;
  const chromeJbMs = ((ch2.jitterBufferDelay - ch1.jitterBufferDelay) / chromeEmitted) * 1000;
  const rtciTargetMs = ((rs2.jitterBufferTargetDelay - rs1.jitterBufferTargetDelay) / rtciEmitted) * 1000;
  const chromeTargetMs = ((ch2.jitterBufferTargetDelay - ch1.jitterBufferTargetDelay) / chromeEmitted) * 1000;

  const summary = {
    rtciFrames,
    chromeFrames,
    rtciFreezes,
    chromeFreezes,
    rtciJbMs: Number(rtciJbMs.toFixed(2)),
    chromeJbMs: Number(chromeJbMs.toFixed(2)),
    rtciTargetMs: Number(rtciTargetMs.toFixed(2)),
    chromeTargetMs: Number(chromeTargetMs.toFixed(2)),
  };
  console.log(`[${project}] pipeline vs Chromium under netem (delay 30ms 10ms): ${JSON.stringify(summary)}`);
  test.info().annotations.push({ type: "video-pipeline-comparison", description: JSON.stringify(summary) });

  expect(rtciFrames, JSON.stringify(summary)).toBeGreaterThan(100);
  expect(chromeFrames, JSON.stringify(summary)).toBeGreaterThan(100);
  expect(
    Math.abs(rtciFreezes - chromeFreezes),
    `freeze count diverged: ${JSON.stringify(summary)}`,
  ).toBeLessThanOrEqual(Math.max(1, Math.ceil(chromeFreezes * 0.10)));
  expect(rtciJbMs, JSON.stringify(summary)).toBeGreaterThan(0);
  expect(chromeJbMs, JSON.stringify(summary)).toBeGreaterThan(0);
  expect(
    Math.abs(rtciJbMs - chromeJbMs),
    `jitterBufferDelay diverged: ${JSON.stringify(summary)}`,
  ).toBeLessThanOrEqual(Math.max(5.0, chromeJbMs * 0.10));
});

// ---- Audio NetEQ: browser Opus under 5% loss and 100 ms jitter ----
//
// Sends the browser's 440 Hz AudioContext Opus stream through open-a's netem band 1:5
// (run.sh: handle 50:, "delay 60ms 50ms loss 5%" = ~100 ms jitter spread + 5% packet loss)
// into interop-peer-video's `audio-neteq` scenario (`rtci_audio::neteq::NetEq<OpusNetEqDecoder>`).
// Verifies continuous decoded PCM output, bounded concealment ratio and jitter buffer delay,
// W3C `RTCInboundRtpStreamStats` population, and records the measured metrics as an annotation.
test("audio NetEQ: Opus at 5% loss and 100 ms jitter with concealment measured", async ({ page }) => {
  // In headless Linux containers without PulseAudio/ALSA, Firefox's AudioContext
  // MediaStreamAudioDestinationNode emits silence because cubeb has no output sink; Firefox's
  // built-in fake audio capture (`media.navigator.streams.fake` in playwright.config.mjs)
  // produces a real 1 kHz sine tone on Gecko's SystemClockDriver instead.
  const useFakeMic = test.info().project.name === "firefox";
  await page.evaluate(
    async ([ws, useFakeMic]) => {
      const s = await Interop.open(ws, { media: "audio-neteq" });
      window.S = s;
      const stream = useFakeMic && navigator.mediaDevices?.getUserMedia
        ? await navigator.mediaDevices.getUserMedia({ audio: true })
        : Interop.audioStream();
      const tr = s.pc.addTransceiver(stream.getAudioTracks()[0], { direction: "sendonly" });
      Interop.prefer(tr, "audio", "audio/opus");
      await s.negotiate();
      await s.connected();
    },
    [WS, useFakeMic],
  );
  const answer = await page.evaluate(() => S.pc.remoteDescription.sdp);
  const dropsBefore = netemJitterDrops();
  const restore = impairJitter(rustUdpPort(answer));
  let r;
  try {
    r = await page.evaluate(async () => {
      // Wait for at least one packet to arrive before measuring, then stream 10 s under netem.
      await Interop.until(async () => {
        const rep = await S.report();
        return rep.audioNetEq && rep.audioNetEq.packetsPushed > 5;
      }, 15000, "initial Opus packets into audio-neteq");
      await Interop.sleep(10000);
      return { report: await S.report() };
    });
  } finally {
    restore();
  }
  const drops = netemJitterDrops() - dropsBefore;
  await page.evaluate(() => {
    S.pc.getSenders().forEach((x) => x.track?.stop());
    S.close();
  });

  expect(r.report.errors).toEqual([]);
  expect(drops, "netem 1:5 (5% loss, 100 ms jitter) dropped nothing: the filter did not apply").toBeGreaterThan(0);

  const a = r.report.audioNetEq;
  expect(a, `missing audioNetEq report: ${JSON.stringify(r.report)}`).toBeTruthy();

  const meanDelayMs = a.jitterBufferEmittedCount > 0
    ? (a.jitterBufferDelay / a.jitterBufferEmittedCount) * 1000.0
    : 0;
  const concealmentRatio = a.totalSamplesReceived > 0
    ? a.concealedSamples / a.totalSamplesReceived
    : 1;

  const summary = {
    totalSamplesReceived: a.totalSamplesReceived,
    concealedSamples: a.concealedSamples,
    silentConcealedSamples: a.silentConcealedSamples,
    concealmentEvents: a.concealmentEvents,
    concealmentRatio: Number(concealmentRatio.toFixed(4)),
    meanJitterBufferDelayMs: Number(meanDelayMs.toFixed(1)),
    targetDelayMs: Number((a.targetDelayMs || 0).toFixed(1)),
    inBandFecPacketsReceived: a.inBandFecPacketsReceived,
    fecPacketsRecovered: a.fecPacketsRecovered,
    insertedSamplesForDeceleration: a.insertedSamplesForDeceleration,
    removedSamplesForAcceleration: a.removedSamplesForAcceleration,
    rms: Number((a.rms || 0).toFixed(4)),
    netemDrops: drops,
  };
  test.info().annotations.push({ type: "audio-neteq", description: JSON.stringify(summary) });
  console.log(`[${test.info().project.name}] audio-neteq: ${JSON.stringify(summary)}`);

  // 10 s at 48 kHz = ~480,000 samples; allow margin for headless scheduling.
  expect(a.totalSamplesReceived, JSON.stringify(summary)).toBeGreaterThan(240_000);
  expect(a.jitterBufferEmittedCount, JSON.stringify(summary)).toBeGreaterThan(200_000);
  expect(a.rms, `decoded PCM was silent: ${JSON.stringify(summary)}`).toBeGreaterThan(0.01);
  expect(concealmentRatio, `concealment ratio too high: ${JSON.stringify(summary)}`).toBeLessThan(0.25);
  expect(meanDelayMs, `jitter buffer delay not measured: ${JSON.stringify(summary)}`).toBeGreaterThan(0);
  expect(meanDelayMs, `jitter buffer delay exceeded bound: ${JSON.stringify(summary)}`).toBeLessThan(400);

  // Confirm NetEQ stats were pushed into rtci's W3C getStats() accumulator.
  const inbound = (r.report.stats?.inbound || []).find((i) => i.ssrc === a.ssrc)?.w3c;
  expect(inbound, `missing W3C inbound-rtp stats for ssrc ${a.ssrc}`).toBeTruthy();
  expect(inbound.totalSamplesReceived, JSON.stringify(inbound)).toBeGreaterThan(240_000);
  expect(inbound.jitterBufferEmittedCount, JSON.stringify(inbound)).toBeGreaterThan(200_000);
  expect(inbound.concealedSamples, JSON.stringify(inbound)).toBe(a.concealedSamples);
});
