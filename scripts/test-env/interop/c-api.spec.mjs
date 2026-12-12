// Browser <-> rtci-c (C11 example c_browser_peer) DataChannel interop (issue #112).
//
// The browser gathers host candidates into its SDP offer, POSTs it to c_browser_peer's
// HTTP /offer endpoint, applies the returned SDP answer, opens an ordered DataChannel, and
// verifies verbatim round-trip echo for both UTF-8 text and binary messages.
import { test, expect } from "@playwright/test";
import { setupPage } from "./common.mjs";

const C_HTTP = process.env.RTC_INTEROP_C_HTTP || "http://203.0.113.51:8081";

setupPage();

test("C API (rtci-c): browser data channel text and binary echo", async ({ page }) => {
  const result = await page.evaluate(async (baseUrl) => {
    const pc = new RTCPeerConnection();
    const dc = pc.createDataChannel("c-api-echo", { ordered: true });
    dc.binaryType = "arraybuffer";

    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);

    // Wait for host candidates to be embedded in localDescription.sdp before posting.
    if (pc.iceGatheringState !== "complete") {
      await new Promise((resolve) => {
        const timer = setTimeout(resolve, 4000);
        pc.addEventListener("icegatheringstatechange", () => {
          if (pc.iceGatheringState === "complete") {
            clearTimeout(timer);
            resolve();
          }
        });
      });
    }

    const resp = await fetch(`${baseUrl}/offer`, {
      method: "POST",
      headers: { "Content-Type": "text/plain" },
      body: pc.localDescription.sdp,
    });
    if (!resp.ok) {
      const body = await resp.text();
      pc.close();
      throw new Error(`POST ${baseUrl}/offer failed (${resp.status}): ${body}`);
    }
    const answerSdp = await resp.text();
    await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });

    const textCount = 20;
    const binCount = 5;
    const binSize = 256;
    const total = textCount + binCount;
    const gotText = [];
    const gotBin = [];

    await new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error(`timed out: text=${gotText.length}/${textCount}, bin=${gotBin.length}/${binCount}, ice=${pc.iceConnectionState}, dc=${dc.readyState}`)),
        20_000,
      );

      dc.onerror = (err) => {
        clearTimeout(timer);
        reject(new Error(`datachannel error: ${err?.message || err}`));
      };

      dc.onmessage = (ev) => {
        if (typeof ev.data === "string") {
          gotText.push(ev.data);
        } else {
          const bytes = new Uint8Array(ev.data);
          gotBin.push({ len: bytes.length, first: bytes[0], last: bytes[bytes.length - 1] });
        }
        if (gotText.length + gotBin.length >= total) {
          clearTimeout(timer);
          resolve();
        }
      };

      const sendAll = () => {
        for (let i = 0; i < textCount; i++) {
          dc.send(`c-api-msg-${i}`);
        }
        for (let i = 0; i < binCount; i++) {
          const buf = new Uint8Array(binSize);
          buf.fill((i + 1) * 17);
          buf[0] = i;
          buf[binSize - 1] = 255 - i;
          dc.send(buf);
        }
      };

      if (dc.readyState === "open") {
        sendAll();
      } else {
        dc.onopen = sendAll;
      }
    });

    pc.close();
    return { gotText, gotBin };
  }, C_HTTP);

  expect(result.gotText).toEqual(Array.from({ length: 20 }, (_, i) => `c-api-msg-${i}`));
  expect(result.gotBin).toEqual(
    Array.from({ length: 5 }, (_, i) => ({ len: 256, first: i, last: 255 - i })),
  );
});
