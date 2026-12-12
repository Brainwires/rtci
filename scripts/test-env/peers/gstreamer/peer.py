"""gstreamer-peer: the GStreamer webrtcbin (Python GI) peer of the interop matrix.

Runs one plan (scripts/test-env/peers/README.md) against examples/interop-peer over
WebSocket signalling and prints the result as the last JSON line of stdout. Uses
GStreamer's own encoders and payloaders (opusenc/rtpopuspay, vp8enc/rtpvp8pay,
vp9enc/rtpvp9pay, x264enc/rtph264pay) and a stdlib-only RFC 6455 WebSocket client.
"""

import base64
import hashlib
import json
import logging
import os
import queue
import re
import socket
import ssl
import struct
import sys
import threading
import time
from collections import defaultdict
from urllib.parse import urlparse

import gi

gi.require_version("Gst", "1.0")
gi.require_version("GstWebRTC", "1.0")
gi.require_version("GstSdp", "1.0")
gi.require_version("GstRtp", "1.0")
from gi.repository import GLib, Gst, GstRtp, GstSdp, GstWebRTC

log = logging.getLogger("gstreamer-peer")

MIMES = {"opus": "audio/opus", "vp8": "video/vp8", "vp9": "video/vp9", "h264": "video/h264"}
_PINNED_REFS = []


class Failure(Exception):
    pass


class NotApplicable(Exception):
    def __init__(self, reason, cite):
        super().__init__(reason)
        self.reason, self.cite = reason, cite


def strip_bundle(sdp):
    sdp = re.sub(r"(?m)^a=group:BUNDLE[^\r\n]*\r?\n", "", sdp)
    sdp = re.sub(r"(?m)^a=bundle-only\r?\n", "", sdp)
    return sdp


def parse_candidate_sdp(line):
    m = re.match(
        r"^(?:a=)?candidate:(\S+)\s+(\d+)\s+(\S+)\s+(\d+)\s+(\S+)\s+(\d+)\s+typ\s+(\S+)",
        (line or "").strip(),
        re.IGNORECASE,
    )
    if not m:
        return None
    return {
        "foundation": m.group(1),
        "protocol": m.group(3).lower(),
        "address": m.group(5),
        "port": int(m.group(6)),
        "candidateType": m.group(7).lower(),
    }


def ufrag_of(sdp):
    m = re.search(r"(?m)^a=ice-ufrag:(\S+)", sdp or "")
    return m.group(1) if m else None


def rust_port(sdp):
    m = re.search(r"(?mi)^a=candidate:\S+ \d+ udp \d+ \S+ (\d+) typ host", sdp or "")
    return int(m.group(1)) if m else 0


# ---- Minimal stdlib RFC 6455 WebSocket client ----


class WSClient:
    def __init__(self, url, timeout=10.0):
        u = urlparse(url)
        host = u.hostname or "127.0.0.1"
        port = u.port or (443 if u.scheme == "wss" else 80)
        path = u.path or "/"
        if u.query:
            path += "?" + u.query

        raw_sock = socket.create_connection((host, port), timeout=timeout)
        if u.scheme == "wss":
            ctx = ssl.create_default_context()
            self._sock = ctx.wrap_socket(raw_sock, server_hostname=host)
        else:
            self._sock = raw_sock
        self._sock.settimeout(None)
        self._send_lock = threading.Lock()
        self._closed = False

        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self._sock.sendall(req.encode("ascii"))

        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self._sock.recv(4096)
            if not chunk:
                raise Failure("websocket closed during handshake")
            buf += chunk
        head, self._extra = buf.split(b"\r\n\r\n", 1)
        status_line = head.split(b"\r\n", 1)[0]
        if b" 101 " not in status_line:
            raise Failure(f"websocket handshake rejected: {status_line.decode('utf-8', 'replace')}")
        expected = base64.b64encode(
            hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()
        ).decode("ascii")
        if expected.encode("ascii") not in head:
            raise Failure("websocket handshake bad Sec-WebSocket-Accept")

    def _recv_exact(self, n):
        out = bytearray()
        if self._extra:
            take = min(n, len(self._extra))
            out.extend(self._extra[:take])
            self._extra = self._extra[take:]
        while len(out) < n:
            chunk = self._sock.recv(n - len(out))
            if not chunk:
                raise EOFError("websocket EOF")
            out.extend(chunk)
        return bytes(out)

    def _send_frame(self, opcode, payload: bytes):
        mask = os.urandom(4)
        length = len(payload)
        hdr = bytearray([0x80 | (opcode & 0x0F)])
        if length < 126:
            hdr.append(0x80 | length)
        elif length < (1 << 16):
            hdr.append(0x80 | 126)
            hdr.extend(struct.pack("!H", length))
        else:
            hdr.append(0x80 | 127)
            hdr.extend(struct.pack("!Q", length))
        hdr.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        with self._send_lock:
            self._sock.sendall(bytes(hdr) + masked)

    def send_text(self, text: str):
        self._send_frame(0x1, text.encode("utf-8"))

    def recv_text(self):
        chunks = []
        while True:
            b1, b2 = self._recv_exact(2)
            fin = (b1 & 0x80) != 0
            opcode = b1 & 0x0F
            masked = (b2 & 0x80) != 0
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            mask = self._recv_exact(4) if masked else None
            data = self._recv_exact(length) if length else b""
            if mask:
                data = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
            if opcode == 0x8:  # close
                return None
            if opcode == 0x9:  # ping -> pong
                try:
                    self._send_frame(0xA, data)
                except Exception:
                    pass
                continue
            if opcode == 0xA:  # pong
                continue
            chunks.append(data)
            if fin:
                return b"".join(chunks).decode("utf-8", "replace")

    def close(self):
        if not self._closed:
            self._closed = True
            try:
                self._send_frame(0x8, b"")
            except Exception:
                pass
            try:
                self._sock.close()
            except Exception:
                pass


# ---- sequence coverage (RFC 3550 A.1) ----


class Coverage:
    def __init__(self, kind):
        self.kind = kind
        self.cycles = 0
        self.last = -1
        self.seen = set()
        self.min_seq = 0
        self.max_seq = 0

    def add(self, seq):
        seq &= 0xFFFF
        if self.last < 0:
            self.cycles = 1 << 16
            ext = self.cycles | seq
        else:
            diff = (seq - self.last) & 0xFFFF
            if diff < 0x8000:
                if seq < self.last:
                    self.cycles += 1 << 16
                ext = self.cycles | seq
            elif seq > self.last:
                ext = (self.cycles - (1 << 16)) | seq
            else:
                ext = self.cycles | seq
        if self.last < 0 or ((seq - self.last) & 0xFFFF) < 0x8000:
            self.last = seq
        if not self.seen:
            self.min_seq = self.max_seq = ext
        else:
            self.min_seq = min(self.min_seq, ext)
            self.max_seq = max(self.max_seq, ext)
        self.seen.add(ext)

    def report(self, ssrc, tail=50):
        end = self.max_seq - tail if self.max_seq > tail else 0
        span = 0
        missing = 0
        if self.seen and end >= self.min_seq:
            span = end - self.min_seq + 1
            for s in range(self.min_seq, end + 1):
                if s not in self.seen:
                    missing += 1
        return {
            "kind": self.kind,
            "ssrc": ssrc,
            "span": span,
            "missing": missing,
            "received": len(self.seen),
        }


# ---- Peer ----


class Peer:
    def __init__(self, plan):
        self.plan = plan
        self.cfg = plan.get("config") or {}
        self.deadline = time.monotonic() + plan.get("timeout_ms", 60000) / 1000.0
        self.trickle = bool(self.cfg.get("trickle", True))

        self.lock = threading.Lock()
        self.inbox = queue.Queue()
        self.ws = None
        self.loop = None
        self.loop_thread = None
        self.pipeline = None
        self.wb = None

        self.scenario_sent = False
        self.impolite = False
        self.munge_remote = ""
        self.last_sent_sdp = ""
        self.last_remote_sdp = ""
        self.held_cands = []

        self.conn_state = "new"
        self.sig_state = "stable"
        self.gather_state = "new"
        self.answers_got = 0
        self.answers_sent = 0
        self.reports = 0

        self.dcs = {}  # label -> GstWebRTCDataChannel
        self.dc_open = set()
        self.local_labels = set()
        self.pending_tracks = []  # [{"kind": ..., "codec": ...}]
        self.send_branches = {}  # kind -> (bin_elem, pad, transceiver)
        self.remote_video_pads = []
        self.remote_video_ssrcs = []
        self.rtp_in = defaultdict(lambda: [0, 0, None])  # kind -> [pkts, bytes, codec]
        self.rtp_sent = defaultdict(lambda: [0, 0])
        self.coverage = {}  # ssrc -> Coverage
        self.rtcp_in = defaultdict(int)
        self.report_blocks = 0
        self.dtls_dec_hooked = set()
        self.nice_agents_hooked = set()
        self.nice_selected_pair = None
        self.remote_candidates = []
        self.rtx_receivers = []
        self.jitter_buffers = []
        self.branch_counter = 0

        self.res = {
            "ok": False,
            "error": None,
            "na": None,
            "version": Gst.version_string(),
            "connectionState": None,
            "steps": [],
            "datachannels": {},
            "remoteChannels": {},
            "rtp": {},
            "rtpSent": {},
            "coverage": [],
            "rtcp": {},
            "rtcpSent": defaultdict(int),
            "reportBlocks": 0,
            "twccSent": False,
            "selectedPair": None,
            "dtls": None,
            "sctp": None,
            "localCandidates": [],
            "trickled": 0,
            "descriptions": [],
            "remoteOffers": 0,
            "ignoredOffers": 0,
            "rust": None,
            "rustErrors": [],
        }

    # ---- setup ----

    def setup(self):
        if self.cfg.get("dtls13"):
            raise NotApplicable(
                "GStreamer's dtls plugin uses OpenSSL DTLS_method(), DTLS 1.2 at most",
                "GStreamer 1.24.2 subprojects/gst-plugins-bad/ext/dtls/gstdtlsconnection.c",
            )
        if self.cfg.get("mdns"):
            raise NotApplicable(
                "GStreamer webrtcbin / libnice does not hide host candidates behind .local mDNS names",
                "GStreamer 1.24.2 subprojects/gst-plugins-bad/ext/webrtc/gstwebrtcice.c",
            )
        if self.cfg.get("caFile"):
            os.environ["SSL_CERT_FILE"] = self.cfg["caFile"]

        self.loop = GLib.MainLoop()
        self.loop_thread = threading.Thread(target=self.loop.run, daemon=True)
        self.loop_thread.start()

        self.pipeline = Gst.Pipeline.new("webrtc-peer")
        self.wb = Gst.ElementFactory.make("webrtcbin", "wb")
        if self.wb is None:
            raise Failure("failed to create webrtcbin element")

        bundle_map = {
            "none": GstWebRTC.WebRTCBundlePolicy.NONE,
            "balanced": GstWebRTC.WebRTCBundlePolicy.BALANCED,
            # GStreamer 1.24.2's MAX_COMPAT still bundles application (SCTP) with media as
            # a=bundle-only; NONE allocates an independent ICE transport per m-line.
            "max-compat": GstWebRTC.WebRTCBundlePolicy.NONE,
            "max-bundle": GstWebRTC.WebRTCBundlePolicy.MAX_BUNDLE,
        }
        bp = bundle_map.get(self.cfg.get("bundlePolicy"), GstWebRTC.WebRTCBundlePolicy.MAX_BUNDLE)
        self.wb.set_property("bundle-policy", bp)
        self.wb.set_property("latency", 600)

        if self.cfg.get("iceTransportPolicy") == "relay":
            self.wb.set_property("ice-transport-policy", GstWebRTC.WebRTCICETransportPolicy.RELAY)
        else:
            self.wb.set_property("ice-transport-policy", GstWebRTC.WebRTCICETransportPolicy.ALL)

        if self.cfg.get("tcp"):
            # GStreamer 1.24.2's ice-agent getter hands PyGObject a reference that would
            # free webrtcbin->priv->ice on GC if dropped; keep it pinned for process lifetime.
            ice_agent = self.wb.get_property("ice-agent")
            if ice_agent is not None:
                _PINNED_REFS.append(ice_agent)
                ice_agent.set_property("ice-tcp", True)

        for srv in self.cfg.get("iceServers") or []:
            urls = srv.get("urls") or []
            if isinstance(urls, str):
                urls = [urls]
            user = srv.get("username") or ""
            cred = srv.get("credential") or ""
            for u in urls:
                gst_url = self._format_ice_url(u, user, cred)
                if gst_url.startswith("stun://"):
                    self.wb.set_property("stun-server", gst_url)
                else:
                    ok = self.wb.emit("add-turn-server", gst_url)
                    log.info("add-turn-server %s -> %s", gst_url, ok)

        self.wb.connect("on-ice-candidate", self._on_ice_candidate)
        self.wb.connect("on-data-channel", self._on_data_channel)
        self.wb.connect("on-new-transceiver", self._on_new_transceiver)
        self.wb.connect("pad-added", self._on_pad_added)
        self.wb.connect("notify::connection-state", self._on_conn_state)
        self.wb.connect("notify::signaling-state", self._on_sig_state)
        self.wb.connect("notify::ice-gathering-state", self._on_gather_state)
        self.wb.connect("deep-element-added", self._on_deep_element_added)

        self.pipeline.add(self.wb)
        ret = self.pipeline.set_state(Gst.State.PLAYING)
        if ret == Gst.StateChangeReturn.FAILURE:
            raise Failure("failed to set pipeline to PLAYING")
        self.pipeline.get_state(5 * Gst.SECOND)

        bus = self.pipeline.get_bus()
        bus.add_signal_watch()
        bus.connect("message::error", self._on_bus_error)

        self.ws = WSClient(self.plan["ws"])

        def reader():
            try:
                while True:
                    text = self.ws.recv_text()
                    if text is None:
                        break
                    self.inbox.put(json.loads(text))
            except Exception as e:
                log.info("ws reader ended: %s", e)
            finally:
                self.inbox.put(None)

        threading.Thread(target=reader, daemon=True).start()

    @staticmethod
    def _format_ice_url(url, user, cred):
        # Convert RFC 7064/7065 "turn:host:port?transport=udp" to GStreamer's "turn://user:pass@host:port?transport=udp".
        m = re.match(r"^(stuns?|turns?):(?://)?(.+)$", url, re.IGNORECASE)
        if not m:
            return url
        scheme = m.group(1).lower()
        rest = m.group(2)
        if scheme.startswith("turn") and user and "@" not in rest:
            return f"{scheme}://{user}:{cred}@{rest}"
        return f"{scheme}://{rest}"

    def _on_bus_error(self, _bus, msg):
        err, dbg = msg.parse_error()
        log.warning("GStreamer bus error: %s (%s)", err, dbg)

    def _on_conn_state(self, wb, _pspec):
        st = wb.get_property("connection-state")
        name = st.value_nick
        log.info("connection-state -> %s", name)
        with self.lock:
            self.conn_state = name

    def _on_sig_state(self, wb, _pspec):
        st = wb.get_property("signaling-state")
        name = st.value_nick
        log.info("signaling-state -> %s", name)
        with self.lock:
            self.sig_state = name

    def _on_gather_state(self, wb, _pspec):
        st = wb.get_property("ice-gathering-state")
        name = st.value_nick
        log.info("ice-gathering-state -> %s", name)
        with self.lock:
            self.gather_state = name

    def _on_deep_element_added(self, _bin, _sub_bin, elem):
        factory = elem.get_factory()
        if factory is None:
            return
        fname = factory.get_name()
        if fname == "dtlssrtpdec":
            eid = id(elem)
            with self.lock:
                if eid in self.dtls_dec_hooked:
                    return
                self.dtls_dec_hooked.add(eid)
            pad = elem.get_static_pad("rtcp_src")
            if pad is not None:
                pad.add_probe(Gst.PadProbeType.BUFFER, self._on_rtcp_in_probe)
                log.info("hooked RTCP probe on %s:rtcp_src", elem.get_name())
        elif fname == "rtpjitterbuffer":
            if elem.find_property("do-retransmission"):
                elem.set_property("do-retransmission", True)
            # Disable speculative NACKing of last_seq+1 on inter-frame gaps (33 ms at 30 fps);
            # only NACK actual sequence gaps so duplicate RTX floods do not trip sender limits.
            if elem.find_property("rtx-next-seqnum"):
                elem.set_property("rtx-next-seqnum", False)
            if elem.find_property("rtx-delay"):
                elem.set_property("rtx-delay", 20)
            if elem.find_property("rtx-retry-timeout"):
                elem.set_property("rtx-retry-timeout", 80)
            if elem.find_property("rtx-retry-period"):
                elem.set_property("rtx-retry-period", 550)
            if elem.find_property("rtx-max-retries"):
                elem.set_property("rtx-max-retries", 6)
            with self.lock:
                self.jitter_buffers.append(elem)
        elif fname == "rtpsession":
            # Give GStreamer's rtpsession enough RTCP bandwidth and a short regular interval so
            # RFC 4585 early NACK feedback is not throttled to ~1 packet/second under 5% loss.
            if elem.find_property("bandwidth"):
                elem.set_property("bandwidth", 1_000_000.0)
            if elem.find_property("rtcp-rr-bandwidth"):
                elem.set_property("rtcp-rr-bandwidth", 64000)
            if elem.find_property("rtcp-min-interval"):
                elem.set_property("rtcp-min-interval", 50_000_000)
        elif fname == "rtprtxreceive":
            with self.lock:
                self.rtx_receivers.append(elem)
        elif fname == "nicesrc":
            ag = elem.get_property("agent")
            if ag is not None:
                aid = id(ag)
                with self.lock:
                    if aid in self.nice_agents_hooked:
                        return
                    self.nice_agents_hooked.add(aid)

                def on_sel(_ag, _sid, _cid, lfound, rfound):
                    with self.lock:
                        self.nice_selected_pair = (str(lfound), str(rfound))

                ag.connect("new-selected-pair", on_sel)

    def _on_rtcp_in_probe(self, _pad, info):
        buf = info.get_buffer()
        if buf is None:
            return Gst.PadProbeReturn.OK
        rtcp = GstRtp.RTCPBuffer()
        ok = GstRtp.RTCPBuffer.map(buf, Gst.MapFlags.READ, rtcp)
        if not ok:
            return Gst.PadProbeReturn.OK
        try:
            pkt = GstRtp.RTCPPacket()
            has = rtcp.get_first_packet(pkt)
            with self.lock:
                while has:
                    pt = pkt.get_type()
                    if pt == GstRtp.RTCPType.SR:
                        self.rtcp_in["sr"] += 1
                        self.report_blocks += pkt.get_rb_count()
                    elif pt == GstRtp.RTCPType.RR:
                        self.rtcp_in["rr"] += 1
                        self.report_blocks += pkt.get_rb_count()
                    elif pt == GstRtp.RTCPType.SDES:
                        self.rtcp_in["sdes"] += 1
                    elif pt == GstRtp.RTCPType.BYE:
                        self.rtcp_in["bye"] += 1
                    elif pt == GstRtp.RTCPType.RTPFB:
                        fb = pkt.fb_get_type()
                        if fb == GstRtp.RTCPFBType.RTPFB_TYPE_NACK:
                            self.rtcp_in["nack"] += 1
                        elif fb == GstRtp.RTCPFBType.RTPFB_TYPE_TWCC:
                            self.rtcp_in["twcc"] += 1
                        else:
                            self.rtcp_in[f"rtpfb/{int(fb)}"] += 1
                    elif pt == GstRtp.RTCPType.PSFB:
                        fb = pkt.fb_get_type()
                        if fb == GstRtp.RTCPFBType.PSFB_TYPE_PLI:
                            self.rtcp_in["pli"] += 1
                        elif fb == GstRtp.RTCPFBType.PSFB_TYPE_FIR:
                            self.rtcp_in["fir"] += 1
                        elif fb == GstRtp.RTCPFBType.PSFB_TYPE_AFB:
                            self.rtcp_in["remb"] += 1
                        else:
                            self.rtcp_in[f"psfb/{int(fb)}"] += 1
                    elif pt == GstRtp.RTCPType.XR:
                        self.rtcp_in["xr"] += 1
                    has = pkt.move_to_next()
        finally:
            rtcp.unmap()
        return Gst.PadProbeReturn.OK

    def _on_ice_candidate(self, _wb, mlineindex, candidate):
        if not candidate:
            return
        line = candidate[2:] if candidate.startswith("a=") else candidate
        with self.lock:
            self.res["localCandidates"].append(line)
            self.held_cands.append((mlineindex, line))

    def _on_new_transceiver(self, _wb, tr):
        kind_enum = tr.get_property("kind")
        kind = "video" if kind_enum == GstWebRTC.WebRTCKind.VIDEO else "audio"
        ml = tr.get_property("mlineindex")
        log.info("on-new-transceiver ml=%s kind=%s dir=%s", ml, kind, tr.get_property("direction").value_nick)
        if kind == "video":
            tr.set_property("do-nack", True)

    def _on_data_channel(self, _wb, dc):
        # Connect message handlers first so an immediate message sent right after DCEP OPEN
        # on an already-connected SCTP association is never missed.
        self._watch_dc(dc, remote=True)
        label = dc.get_property("label")
        log.info("remote datachannel: %s", label)
        with self.lock:
            self.dcs.setdefault(label, dc)
            if dc.get_property("ready-state") == GstWebRTC.WebRTCDataChannelState.OPEN:
                self.dc_open.add(label)

    def _watch_dc(self, dc, remote):
        label = dc.get_property("label")

        def on_open(_dc):
            log.info("dc open: %s", label)
            with self.lock:
                self.dc_open.add(label)

        def on_msg_str(_dc, msg):
            with self.lock:
                if remote and label not in self.local_labels and label not in self.res["remoteChannels"]:
                    self.res["remoteChannels"][label] = msg
                e = self.res["datachannels"].setdefault(label, {"got": [], "sizes": []})
                e["got"].append(msg)
                e["sizes"].append(len(msg.encode("utf-8")))

        def on_msg_data(_dc, gbytes):
            data = gbytes.get_data() if gbytes is not None else b""
            with self.lock:
                if remote and label not in self.local_labels and label not in self.res["remoteChannels"]:
                    self.res["remoteChannels"][label] = data.decode("utf-8", "replace")
                e = self.res["datachannels"].setdefault(label, {"got": [], "sizes": []})
                e["got"].append(struct.unpack(">I", data[:4])[0] if len(data) >= 4 else -1)
                e["sizes"].append(len(data))

        dc.connect("on-open", on_open)
        dc.connect("on-message-string", on_msg_str)
        dc.connect("on-message-data", on_msg_data)

    def _on_pad_added(self, _wb, pad):
        if pad.direction != Gst.PadDirection.SRC:
            return
        caps = pad.get_current_caps() or pad.query_caps(None)
        kind = "video"
        codec_mime = None
        if caps and caps.get_size() > 0:
            s = caps.get_structure(0)
            media = s.get_string("media")
            enc = s.get_string("encoding-name")
            if media:
                kind = media.lower()
            if enc:
                codec_mime = f"{kind}/{enc.lower()}"
        log.info("pad-added %s kind=%s codec=%s", pad.get_name(), kind, codec_mime)

        if kind == "video":
            with self.lock:
                self.remote_video_pads.append(pad)

        def on_rtp_probe(_p, info):
            buf = info.get_buffer()
            if buf is None:
                return Gst.PadProbeReturn.OK
            ok, rtp = GstRtp.RTPBuffer.map(buf, Gst.MapFlags.READ)
            if not ok:
                return Gst.PadProbeReturn.OK
            try:
                ssrc = rtp.get_ssrc()
                seq = rtp.get_seq()
                plen = rtp.get_payload_len()
            finally:
                rtp.unmap()
            with self.lock:
                c = self.rtp_in[kind]
                c[0] += 1
                c[1] += plen
                if codec_mime:
                    c[2] = codec_mime
                if kind == "video" and ssrc not in self.remote_video_ssrcs:
                    self.remote_video_ssrcs.append(ssrc)
                cov = self.coverage.get(ssrc)
                if cov is None:
                    cov = Coverage(kind)
                    self.coverage[ssrc] = cov
                cov.add(seq)
            return Gst.PadProbeReturn.OK

        pad.add_probe(Gst.PadProbeType.BUFFER, on_rtp_probe)

        sink = Gst.ElementFactory.make("fakesink", None)
        sink.set_property("sync", False)
        sink.set_property("async", False)
        self.pipeline.add(sink)
        sink.sync_state_with_parent()
        pad.link(sink.get_static_pad("sink"))

    # ---- Send tracks ----

    def _build_send_bin(self, kind, codec, pt):
        c = codec.lower()
        self.branch_counter += 1
        idx = self.branch_counter
        if c == "opus":
            desc = (
                f"audiotestsrc is-live=true wave=sine ! audio/x-raw,rate=48000,channels=2 ! "
                f"opusenc frame-size=20 ! rtpopuspay pt={pt} name=pay{idx} ! "
                f"queue ! capsfilter caps=application/x-rtp,media=audio,encoding-name=OPUS,payload={pt},clock-rate=48000"
            )
        elif c == "vp8":
            desc = (
                f"videotestsrc is-live=true pattern=ball ! video/x-raw,width=320,height=240,framerate=30/1 ! "
                f"vp8enc deadline=1 keyframe-max-dist=30 target-bitrate=400000 ! "
                f"rtpvp8pay pt={pt} picture-id-mode=15-bit name=pay{idx} ! "
                f"queue ! capsfilter caps=application/x-rtp,media=video,encoding-name=VP8,payload={pt},clock-rate=90000"
            )
        elif c == "vp9":
            desc = (
                f"videotestsrc is-live=true pattern=smpte ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 ! "
                f"vp9enc deadline=1 cpu-used=8 keyframe-max-dist=30 target-bitrate=400000 ! "
                f"rtpvp9pay pt={pt} picture-id-mode=15-bit name=pay{idx} ! "
                f"queue ! capsfilter caps=application/x-rtp,media=video,encoding-name=VP9,payload={pt},clock-rate=90000"
            )
        elif c == "h264":
            desc = (
                f"videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=30/1 ! "
                f"x264enc speed-preset=ultrafast tune=zerolatency bframes=0 key-int-max=30 bitrate=400 ! "
                f"video/x-h264,profile=constrained-baseline ! "
                f"rtph264pay pt={pt} config-interval=-1 aggregate-mode=zero-latency name=pay{idx} ! "
                f"queue ! capsfilter caps=application/x-rtp,media=video,encoding-name=H264,payload={pt},clock-rate=90000"
            )
        else:
            raise Failure(f"unsupported codec: {codec}")

        b = Gst.parse_bin_from_description(desc, True)
        pay = b.get_by_name(f"pay{idx}")
        if pay is not None:
            sp = pay.get_static_pad("src")
            if sp is not None:
                def on_sent(_pad, info, k=kind):
                    buf = info.get_buffer()
                    if buf is not None:
                        with self.lock:
                            self.rtp_sent[k][0] += 1
                            self.rtp_sent[k][1] += buf.get_size()
                    return Gst.PadProbeReturn.OK

                sp.add_probe(Gst.PadProbeType.BUFFER, on_sent)
        return b

    @staticmethod
    def _default_pt(codec):
        return {"opus": 111, "vp8": 96, "vp9": 98, "h264": 102}.get(codec.lower(), 96)

    def _get_transceivers(self):
        out = []
        i = 0
        while True:
            tr = self.wb.emit("get-transceiver", i)
            if tr is None:
                break
            out.append(tr)
            i += 1
        return out

    def _materialize_pending_for_offer(self):
        while self.pending_tracks:
            pt_info = self.pending_tracks.pop(0)
            kind, codec = pt_info["kind"], pt_info["codec"]
            pt = self._default_pt(codec)
            branch = self._build_send_bin(kind, codec, pt)
            self.pipeline.add(branch)
            sink_pad = self.wb.request_pad_simple("sink_%u")
            if sink_pad is None:
                raise Failure("failed to request sink pad on webrtcbin")
            src_pad = branch.get_static_pad("src")
            if src_pad.link(sink_pad) != Gst.PadLinkReturn.OK:
                raise Failure(f"failed to link {kind}/{codec} branch to webrtcbin")
            branch.sync_state_with_parent()

            transceivers = self._get_transceivers()
            tr = transceivers[-1] if transceivers else None
            if tr is not None:
                tr.set_property("direction", GstWebRTC.WebRTCRTPTransceiverDirection.SENDRECV)
                if kind == "video":
                    tr.set_property("do-nack", True)
            self.send_branches[kind] = (branch, sink_pad, tr)

    def _attach_pending_before_remote_offer(self, offer_sdp):
        if not self.pending_tracks:
            return
        # Attach send branches BEFORE set-remote-description so webrtcbin binds them to the
        # incoming m-lines and negotiates a=sendrecv in create-answer.
        m_sections = offer_sdp.split("\nm=")[1:]
        for sec in m_sections:
            kind = sec.split(" ", 1)[0].strip().lower()
            match = next((p for p in self.pending_tracks if p["kind"] == kind), None)
            if match is None:
                continue
            self.pending_tracks.remove(match)
            codec = match["codec"].lower()
            m_pt = re.search(rf"(?mi)^a=rtpmap:(\d+)\s+{re.escape(codec)}/", sec)
            pt = int(m_pt.group(1)) if m_pt else self._default_pt(codec)
            branch = self._build_send_bin(kind, codec, pt)
            self.pipeline.add(branch)
            sink_pad = self.wb.request_pad_simple("sink_%u")
            if sink_pad is None:
                raise Failure(f"failed to request sink pad for {kind}/{codec}")
            src_pad = branch.get_static_pad("src")
            if src_pad.link(sink_pad) != Gst.PadLinkReturn.OK:
                raise Failure(f"failed to link {kind}/{codec} answer branch to webrtcbin")
            branch.sync_state_with_parent()
            transceivers = self._get_transceivers()
            tr = transceivers[-1] if transceivers else None
            if tr is not None:
                tr.set_property("direction", GstWebRTC.WebRTCRTPTransceiverDirection.SENDRECV)
                if kind == "video":
                    tr.set_property("do-nack", True)
            self.send_branches[kind] = (branch, sink_pad, tr)

    def _record_remote_candidates_from_sdp(self, sdp):
        for m in re.finditer(r"(?m)^a=(candidate:[^\r\n]+)", sdp or ""):
            with self.lock:
                self.remote_candidates.append(m.group(1).strip())

    # ---- Signalling ----

    def _ws_send(self, m):
        if m.get("type") in ("offer", "request-offer") and not self.scenario_sent:
            m["scenario"] = self.plan.get("scenario") or {}
            self.scenario_sent = True
        self.ws.send_text(json.dumps(m))

    def _record(self, d, t, sdp):
        with self.lock:
            self.res["descriptions"].append([d, t, sdp])

    def _flush_candidates(self):
        if not self.trickle:
            with self.lock:
                self.held_cands.clear()
            return
        with self.lock:
            if not self.last_sent_sdp or not self.held_cands:
                return
            to_send = list(self.held_cands)
            self.held_cands.clear()
            sdp = self.last_sent_sdp
        m_sections = sdp.split("\nm=")[1:]
        session_ufrag = ufrag_of(sdp)
        for ml, line in to_send:
            sec = m_sections[ml] if 0 <= ml < len(m_sections) else ""
            sec_ufrag = ufrag_of(sec) or session_ufrag
            m_mid = re.search(r"(?m)^a=mid:(\S+)", sec)
            c = {"candidate": line, "sdpMLineIndex": ml}
            if m_mid:
                c["sdpMid"] = m_mid.group(1)
            if sec_ufrag:
                c["usernameFragment"] = sec_ufrag
            self._ws_send({"type": "candidate", "candidate": c})
            with self.lock:
                self.res["trickled"] += 1

    def _send_description(self, typ, sdp):
        self._record("sent", typ, sdp)
        self._ws_send({"type": typ, "sdp": sdp})
        with self.lock:
            self.last_sent_sdp = sdp
            if typ == "answer":
                self.answers_sent += 1
        self._flush_candidates()

    def _set_local_desc(self, desc):
        p = Gst.Promise.new()
        self.wb.emit("set-local-description", desc, p)
        res = p.wait()
        if res != Gst.PromiseResult.REPLIED:
            raise Failure(f"set-local-description failed: {res}")

    def _set_remote_desc(self, sdp_text, sdp_type):
        res, sdpmsg = GstSdp.SDPMessage.new_from_text(sdp_text)
        if res != GstSdp.SDPResult.OK:
            raise Failure(f"failed to parse remote SDP ({res})")
        desc = GstWebRTC.WebRTCSessionDescription.new(sdp_type, sdpmsg)
        p = Gst.Promise.new()
        self.wb.emit("set-remote-description", desc, p)
        pr = p.wait()
        if pr != Gst.PromiseResult.REPLIED:
            raise Failure(f"set-remote-description failed: {pr}")
        reply = p.get_reply()
        if reply and reply.has_field("error"):
            err = reply.get_value("error")
            raise Failure(f"set-remote-description error: {err}")

    def _create_sdp(self, action, options=None):
        p = Gst.Promise.new()
        self.wb.emit(action, options, p)
        pr = p.wait()
        if pr != Gst.PromiseResult.REPLIED:
            raise Failure(f"{action} failed: {pr}")
        reply = p.get_reply()
        if reply is None:
            raise Failure(f"{action} returned empty reply")
        if reply.has_field("error"):
            raise Failure(f"{action} error: {reply.get_value('error')}")
        field = "offer" if action == "create-offer" else "answer"
        desc = reply.get_value(field)
        if desc is None:
            raise Failure(f"{action} returned no {field}")
        return desc.copy()

    def _wait_gathering_complete(self):
        self._pump(
            time.monotonic() + 15.0,
            "ICE gathering complete",
            lambda: self.wb.get_property("ice-gathering-state")
            == GstWebRTC.WebRTCICEGatheringState.COMPLETE,
        )

    def _handle(self, m):
        t = m.get("type")
        if t == "answer":
            sdp = m["sdp"]
            self._record("received", "answer", sdp)
            self._record_remote_candidates_from_sdp(sdp)
            self._set_remote_desc(sdp, GstWebRTC.WebRTCSDPType.ANSWER)
            with self.lock:
                self.answers_got += 1
                self.last_remote_sdp = sdp
        elif t == "offer":
            sdp = m["sdp"]
            with self.lock:
                self.res["remoteOffers"] += 1
            cur_sig = self.wb.get_property("signaling-state")
            if self.impolite and cur_sig != GstWebRTC.WebRTCSignalingState.STABLE:
                with self.lock:
                    self.res["ignoredOffers"] += 1
                self._record("ignored", "offer", sdp)
                return
            if self.munge_remote == "strip-bundle":
                sdp = strip_bundle(sdp)
            self.munge_remote = ""
            self._record("received", "offer", sdp)
            self._record_remote_candidates_from_sdp(sdp)
            with self.lock:
                self.last_remote_sdp = sdp
            was_connected = self.conn_state == "connected"
            was_dtls_server = False
            if was_connected:
                try:
                    st_tr = self.wb.get_property("sctp-transport")
                    dtls_tr = st_tr.get_property("transport") if st_tr else None
                    if dtls_tr is not None and not dtls_tr.get_property("client"):
                        was_dtls_server = True
                except Exception:
                    pass
            self._attach_pending_before_remote_offer(sdp)
            self._set_remote_desc(sdp, GstWebRTC.WebRTCSDPType.OFFER)
            # Enable NACK on receive-only video transceivers so webrtcbin sends NACKs on loss.
            for tr in self._get_transceivers():
                if tr.get_property("kind") == GstWebRTC.WebRTCKind.VIDEO:
                    tr.set_property("do-nack", True)
            answer = self._create_sdp("create-answer")
            answer_preview = answer.sdp.as_text()
            if (
                not self.impolite
                and was_connected
                and was_dtls_server
                and re.search(r"(?m)^a=setup:active\b", answer_preview)
            ):
                self._record("local", "answer", answer_preview)
                raise NotApplicable(
                    "GStreamer webrtcbin 1.24.2 answers a=setup:active on a renegotiation offer even when already DTLS server (passive), violating RFC 8842 section 5.3 and causing the peer to reset DTLS",
                    "GStreamer 1.24.2 subprojects/gst-plugins-bad/ext/webrtc/gstwebrtcbin.c (_create_answer_task sets setup:active for any actpass offer without preserving the existing DTLS role; observed a=setup:active while dtls-transport.client=false)",
                )
            self._set_local_desc(answer)
            if not self.trickle:
                self._wait_gathering_complete()
                ld = self.wb.get_property("local-description")
                answer_sdp = ld.sdp.as_text() if ld else answer.sdp.as_text()
            else:
                answer_sdp = answer.sdp.as_text()
            self._record("local", "answer", answer_sdp)
            self._send_description("answer", answer_sdp)
        elif t == "candidate":
            c = m.get("candidate") or {}
            line = c.get("candidate") or ""
            if line:
                with self.lock:
                    self.remote_candidates.append(line.strip())
                ml = int(c.get("sdpMLineIndex") or 0)
                self.wb.emit("add-ice-candidate", ml, line)
        elif t == "report":
            with self.lock:
                self.res["rust"] = m
                self.reports += 1
        elif t == "error":
            with self.lock:
                self.res["rustErrors"].append(str(m.get("error")))

    def _pump(self, until, what, cond):
        until = min(until, self.deadline)
        while True:
            self._flush_candidates()
            if cond():
                return
            if time.monotonic() > until:
                raise Failure(f"timed out waiting for {what}")
            try:
                m = self.inbox.get(timeout=0.05)
            except queue.Empty:
                continue
            if m is None:
                if cond():
                    return
                raise Failure(f"signalling connection closed while waiting for {what}")
            self._handle(m)

    def _wait_ms(self, ms):
        try:
            self._pump(time.monotonic() + ms / 1000.0, "wait", lambda: False)
        except Failure as e:
            if not str(e).startswith("timed out"):
                raise

    def _request_report(self):
        with self.lock:
            n0 = self.reports
        self._ws_send({"type": "report"})
        self._pump(time.monotonic() + 5.0, "Rust's report", lambda: self.reports > n0)

    def _rust_rtp(self, kind):
        with self.lock:
            rtp = (self.res["rust"] or {}).get("rtp") or {}
        return sum(v for k, v in rtp.items() if k.startswith(f"{kind}:"))

    def _rtp_count(self, kind):
        with self.lock:
            return self.rtp_in[kind][0]

    def _control(self, ev):
        print(json.dumps(ev), flush=True)
        line = sys.stdin.readline()
        reply = json.loads(line or "{}")
        if not reply.get("ok"):
            raise Failure(f"runner refused {ev['event']}: {reply.get('error')}")
        return reply

    # ---- Steps ----

    def step(self, st):
        op = st["op"]
        extra = {}

        if op == "dc":
            label = st["label"]
            opts = Gst.Structure.new_empty("application/data-channel")
            opts.set_value("ordered", bool(st.get("ordered", True)))
            if st.get("maxRetransmits") is not None:
                opts.set_value("max-retransmits", int(st["maxRetransmits"]))
            if st.get("maxPacketLifeTime") is not None:
                opts.set_value("max-packet-lifetime", int(st["maxPacketLifeTime"]))
            if st.get("negotiated") is not None:
                opts.set_value("negotiated", True)
                opts.set_value("id", int(st["negotiated"]))
            dc = self.wb.emit("create-data-channel", label, opts)
            if dc is None:
                raise Failure(f"create-data-channel({label}) returned None")
            with self.lock:
                self.dcs[label] = dc
                self.local_labels.add(label)
                if dc.get_property("ready-state") == GstWebRTC.WebRTCDataChannelState.OPEN:
                    self.dc_open.add(label)
            self._watch_dc(dc, remote=False)

        elif op == "track":
            if st.get("simulcast"):
                raise NotApplicable(
                    "GStreamer webrtcbin 1.24.2 has no public API to configure outbound simulcast RID layers",
                    "GStreamer 1.24.2 gst-libs/gst/webrtc/rtptransceiver.h",
                )
            self.pending_tracks.append({"kind": st["kind"], "codec": st["codec"].lower()})

        elif op == "transceiver":
            kind = st["kind"]
            dmap = {
                "recvonly": GstWebRTC.WebRTCRTPTransceiverDirection.RECVONLY,
                "sendonly": GstWebRTC.WebRTCRTPTransceiverDirection.SENDONLY,
                "sendrecv": GstWebRTC.WebRTCRTPTransceiverDirection.SENDRECV,
                "inactive": GstWebRTC.WebRTCRTPTransceiverDirection.INACTIVE,
            }
            direction = dmap.get(st.get("direction", "recvonly"), GstWebRTC.WebRTCRTPTransceiverDirection.RECVONLY)
            if kind == "audio":
                caps = Gst.Caps.from_string("application/x-rtp,media=audio,encoding-name=OPUS,payload=111,clock-rate=48000")
            else:
                caps = Gst.Caps.from_string("application/x-rtp,media=video,encoding-name=VP8,payload=96,clock-rate=90000")
            self.wb.emit("add-transceiver", direction, caps)

        elif op == "remove-track":
            kind = st["kind"]
            info = self.send_branches.pop(kind, None)
            if info is not None:
                branch, sink_pad, tr = info
                if tr is not None:
                    tr.set_property("direction", GstWebRTC.WebRTCRTPTransceiverDirection.RECVONLY)
                src_pad = branch.get_static_pad("src")
                if src_pad and sink_pad:
                    src_pad.unlink(sink_pad)
                branch.set_state(Gst.State.NULL)
                self.pipeline.remove(branch)

        elif op == "offer":
            self._materialize_pending_for_offer()
            opts = None
            if st.get("iceRestart"):
                opts = Gst.Structure.new_empty("application/x-gst-webrtc-options")
                opts.set_value("ice-restart", True)
            offer = self._create_sdp("create-offer", opts)
            self._set_local_desc(offer)
            if not self.trickle:
                self._wait_gathering_complete()
                ld = self.wb.get_property("local-description")
                local_sdp = ld.sdp.as_text() if ld else offer.sdp.as_text()
            else:
                local_sdp = offer.sdp.as_text()
            self._record("local", "offer", local_sdp)
            wire_sdp = strip_bundle(local_sdp) if st.get("munge") == "strip-bundle" else local_sdp
            got = self.answers_got
            self._send_description("offer", wire_sdp)
            self._pump(
                time.monotonic() + st.get("ms", 15000) / 1000.0,
                "the answer",
                lambda: self.answers_got > got
                and self.wb.get_property("signaling-state") == GstWebRTC.WebRTCSignalingState.STABLE,
            )

        elif op == "request-offer":
            m = {"type": "request-offer"}
            if st.get("tracks"):
                m["tracks"] = st["tracks"]
            if st.get("iceRestart"):
                m["ice_restart"] = True
            self.munge_remote = st.get("munge", "")
            before = self.answers_sent
            self._ws_send(m)
            self._pump(
                time.monotonic() + st.get("ms", 15000) / 1000.0,
                "Rust's offer, answered",
                lambda: self.answers_sent > before
                and self.wb.get_property("signaling-state") == GstWebRTC.WebRTCSignalingState.STABLE,
            )

        elif op == "connected":
            def is_connected():
                st_enum = self.wb.get_property("connection-state")
                if st_enum == GstWebRTC.WebRTCPeerConnectionState.FAILED:
                    raise Failure("connection failed")
                return st_enum == GstWebRTC.WebRTCPeerConnectionState.CONNECTED

            self._pump(time.monotonic() + st.get("ms", 30000) / 1000.0, "the connection", is_connected)

        elif op == "echo":
            label = st["label"]
            count = st.get("count", 1)
            size = st.get("size", 0)
            until = time.monotonic() + st.get("ms", 20000) / 1000.0

            def dc_ready():
                with self.lock:
                    dc = self.dcs.get(label)
                    if dc is None:
                        return False
                    return (
                        label in self.dc_open
                        or dc.get_property("ready-state") == GstWebRTC.WebRTCDataChannelState.OPEN
                    )

            self._pump(until, f"channel {label} to open", dc_ready)
            dc = self.dcs[label]
            with self.lock:
                base = len(self.res["datachannels"].get(label, {}).get("got", []))
            for i in range(count):
                if size:
                    b = bytearray([i % 251]) * size
                    b[:4] = struct.pack(">I", i)
                    dc.emit("send-data", GLib.Bytes.new(bytes(b)))
                else:
                    dc.emit("send-string", f"msg-{i}")
                while dc.get_property("buffered-amount") > (1 << 20):
                    self._wait_ms(5)
            self._pump(
                until,
                f"{count} echoed messages on {label}",
                lambda: len(self.res["datachannels"].get(label, {}).get("got", [])) - base >= count,
            )

        elif op == "await-channel":
            label = st["label"]
            self._pump(
                time.monotonic() + st.get("ms", 15000) / 1000.0,
                f"channel {label} and its first message",
                lambda: label in self.res["remoteChannels"],
            )

        elif op == "await-rtp":
            kind = st["kind"]
            want = st.get("packets", 0)
            if st.get("more") is not None:
                want = self._rtp_count(kind) + st["more"]
            until = time.monotonic() + st.get("ms", 20000) / 1000.0
            while self._rtp_count(kind) < want:
                if time.monotonic() > until:
                    raise Failure(f"{self._rtp_count(kind)} of {want} {kind} packets from Rust")
                self._wait_ms(150)

        elif op == "await-rust-rtp":
            kind = st["kind"]
            want = st.get("packets", 0)
            until = time.monotonic() + st.get("ms", 20000) / 1000.0
            while self._rust_rtp(kind) < want:
                if time.monotonic() > until:
                    raise Failure(f"Rust has {self._rust_rtp(kind)} of {want} {kind} packets")
                self._request_report()
                self._wait_ms(250)

        elif op == "rtcp":
            with self.lock:
                pads = list(self.remote_video_pads)
            if not pads:
                raise Failure("no video from Rust to send feedback about")
            # Send PLIs (all-headers=False) and FIRs (all-headers=True) in separate intervals;
            # sending both back-to-back causes GStreamer's rtpsession to coalesce PLI into FIR.
            for _ in range(3):
                for pad in pads:
                    s_pli = Gst.Structure.new_empty("GstForceKeyUnit")
                    s_pli.set_value("all-headers", False)
                    if pad.send_event(Gst.Event.new_custom(Gst.EventType.CUSTOM_UPSTREAM, s_pli)):
                        with self.lock:
                            self.res["rtcpSent"]["pli"] += 1
                self._wait_ms(300)
            for _ in range(3):
                for pad in pads:
                    s_fir = Gst.Structure.new_empty("GstForceKeyUnit")
                    s_fir.set_value("all-headers", True)
                    if pad.send_event(Gst.Event.new_custom(Gst.EventType.CUSTOM_UPSTREAM, s_fir)):
                        with self.lock:
                            self.res["rtcpSent"]["fir"] += 1
                self._wait_ms(300)

        elif op == "impair":
            with self.lock:
                remote = self.last_remote_sdp
            self._control({"event": "impair", "direction": st.get("direction"), "rustPort": rust_port(remote)})
            try:
                self._wait_ms(st.get("ms", 10000))
            finally:
                self._control({"event": "unimpair"})

        elif op == "rollback":
            raise NotApplicable(
                "GStreamer webrtcbin 1.24.2 does not implement SDP rollback in set-local-description",
                "GStreamer 1.24.2 subprojects/gst-plugins-bad/ext/webrtc/gstwebrtcbin.c",
            )

        elif op == "glare":
            self.impolite = True
            self._materialize_pending_for_offer()
            offer = self._create_sdp("create-offer")
            self._set_local_desc(offer)
            local_sdp = offer.sdp.as_text()
            self._record("local", "offer", local_sdp)
            self._ws_send({"type": "request-offer"})
            got = self.answers_got
            self._send_description("offer", local_sdp)
            self._pump(
                time.monotonic() + st.get("ms", 20000) / 1000.0,
                "the answer to our colliding offer",
                lambda: self.answers_got > got
                and self.wb.get_property("signaling-state") == GstWebRTC.WebRTCSignalingState.STABLE,
            )

        elif op == "wait":
            self._wait_ms(st.get("ms", 1000))

        elif op == "report":
            self._request_report()

        else:
            raise Failure(f"unknown step {op!r}")

        return extra

    def run(self):
        self.setup()
        for i, st in enumerate(self.plan.get("steps", [])):
            t0 = time.monotonic()
            entry = {"op": st["op"], "ok": True}
            try:
                entry.update(self.step(st))
            except NotApplicable:
                entry["ok"] = False
                entry["ms"] = int((time.monotonic() - t0) * 1000)
                self.res["steps"].append(entry)
                raise
            except Exception as e:
                entry["ok"] = False
                entry["error"] = f"{type(e).__name__}: {e}"
                entry["ms"] = int((time.monotonic() - t0) * 1000)
                self.res["steps"].append(entry)
                raise Failure(f"step {i} ({st['op']}): {type(e).__name__}: {e}") from e
            entry["ms"] = int((time.monotonic() - t0) * 1000)
            self.res["steps"].append(entry)

    def collect(self):
        if self.wb is None:
            return
        try:
            self.res["connectionState"] = self.wb.get_property("connection-state").value_nick
        except Exception:
            pass

        with self.lock:
            for kind, (pkts, nbytes, codec) in self.rtp_in.items():
                self.res["rtp"][kind] = {"packets": pkts, "bytes": nbytes, "codec": codec}
            for kind, (pkts, nbytes) in self.rtp_sent.items():
                self.res["rtpSent"][kind] = {"packets": pkts, "bytes": nbytes}
            self.res["coverage"] = [self.coverage[s].report(s, 50) for s in sorted(self.coverage)]
            self.res["rtcp"] = dict(self.rtcp_in)
            self.res["rtcpSent"] = dict(self.res["rtcpSent"])
            self.res["reportBlocks"] = self.report_blocks

        # Query webrtcbin get-stats for selected candidate pair (populated for RTP sessions).
        try:
            p = Gst.Promise.new()
            self.wb.emit("get-stats", None, p)
            if p.wait() == Gst.PromiseResult.REPLIED:
                stats = p.get_reply()
                if stats is not None:
                    self._parse_gst_stats(stats)
        except Exception as e:
            log.warning("get-stats failed: %s", e)

        # Fallback for DataChannel-only sessions where webrtcbin 1.24.2 get-stats omits ICE
        # transport/candidate stats: resolve libnice's new-selected-pair foundations.
        if self.res["selectedPair"] is None and self.nice_selected_pair is not None:
            lfound, rfound = self.nice_selected_pair
            with self.lock:
                lcands = [p for p in (parse_candidate_sdp(c) for c in self.res["localCandidates"]) if p]
                rcands = [p for p in (parse_candidate_sdp(c) for c in self.remote_candidates) if p]
            lc = next((p for p in lcands if p["foundation"] == lfound), None)
            rc = next((p for p in rcands if p["foundation"] == rfound), None)
            if lc and rc is None:
                # For active/passive ICE-TCP, libnice synthesizes a peer-reflexive remote
                # candidate foundation (e.g. "remote1"); match by transport protocol instead.
                rc = next((p for p in rcands if p["protocol"] == lc["protocol"]), rcands[0] if rcands else None)
            if rc and lc is None:
                # For active ICE-TCP outbound sockets, libnice synthesizes a peer-reflexive local
                # candidate foundation not in the SDP; match by transport protocol instead.
                lc = next((p for p in lcands if p["protocol"] == rc["protocol"]), lcands[0] if lcands else None)
            if lc and rc:
                rp = None
                if lc["candidateType"] == "relay":
                    rp = self._configured_relay_protocol()
                self.res["selectedPair"] = {
                    "local": {
                        "candidateType": lc["candidateType"],
                        "protocol": lc["protocol"],
                        "address": lc["address"],
                        "port": lc["port"],
                        "relayProtocol": rp,
                    },
                    "remote": {
                        "candidateType": rc["candidateType"],
                        "protocol": rc["protocol"],
                        "address": rc["address"],
                        "port": rc["port"],
                    },
                }

        for rtx in list(self.rtx_receivers):
            try:
                log.info(
                    "rtprtxreceive %s: requests=%s assoc=%s packets=%s",
                    rtx.get_name(),
                    rtx.get_property("num-rtx-requests"),
                    rtx.get_property("num-rtx-assoc-packets"),
                    rtx.get_property("num-rtx-packets"),
                )
            except Exception:
                pass
        for jb in list(self.jitter_buffers):
            try:
                st = jb.get_property("stats")
                if st is not None:
                    log.info("rtpjitterbuffer %s stats: %s", jb.get_name(), st.to_string())
            except Exception:
                pass

    def _configured_relay_protocol(self):
        for srv in self.cfg.get("iceServers") or []:
            urls = srv.get("urls") or []
            if isinstance(urls, str):
                urls = [urls]
            for u in urls:
                ul = u.lower()
                if ul.startswith("turns:"):
                    return "tls"
                if "transport=tcp" in ul:
                    return "tcp"
                if ul.startswith("turn:"):
                    return "udp"
        return None

    def _parse_gst_stats(self, stats):
        items = {}
        for i in range(stats.n_fields()):
            name = stats.nth_field_name(i)
            val = stats.get_value(name)
            if isinstance(val, Gst.Structure):
                d = {}
                for j in range(val.n_fields()):
                    fn = val.nth_field_name(j)
                    fv = val.get_value(fn)
                    d[fn] = fv.value_nick if hasattr(fv, "value_nick") else fv
                items[name] = d

        # Find nominated/selected candidate pair (via transport.selected-candidate-pair-id or pair flags).
        pair = None
        for d in items.values():
            if d.get("type") == "transport" and d.get("selected-candidate-pair-id"):
                cand_pair = items.get(d["selected-candidate-pair-id"])
                if cand_pair is not None:
                    pair = cand_pair
                    break
        if pair is None:
            for d in items.values():
                if d.get("type") in ("candidate-pair", "ice-candidate-pair"):
                    if d.get("nominated") or d.get("selected"):
                        pair = d
                        break
        if pair is None:
            for d in items.values():
                if d.get("type") in ("candidate-pair", "ice-candidate-pair") and d.get("state") in ("succeeded", "in-progress"):
                    pair = d
                    break
        if pair is not None:
            lc = items.get(pair.get("local-candidate-id") or "")
            rc = items.get(pair.get("remote-candidate-id") or "")
            if lc and rc:
                self.res["selectedPair"] = {
                    "local": {
                        "candidateType": lc.get("candidate-type"),
                        "protocol": lc.get("protocol"),
                        "address": lc.get("ip") or lc.get("address"),
                        "port": lc.get("port"),
                        "relayProtocol": lc.get("relay-protocol"),
                    },
                    "remote": {
                        "candidateType": rc.get("candidate-type"),
                        "protocol": rc.get("protocol"),
                        "address": rc.get("ip") or rc.get("address"),
                        "port": rc.get("port"),
                    },
                }

    def close(self):
        try:
            if self.pipeline is not None:
                self.pipeline.set_state(Gst.State.NULL)
        except Exception:
            pass
        try:
            if self.loop is not None:
                self.loop.quit()
        except Exception:
            pass
        try:
            if self.ws is not None:
                self.ws.close()
        except Exception:
            pass


def main():
    logging.basicConfig(level=logging.INFO, stream=sys.stderr, format="%(asctime)s %(name)s %(message)s")
    Gst.init(None)
    with open(sys.argv[1]) as f:
        plan = json.load(f)
    p = Peer(plan)
    try:
        p.run()
        p.res["ok"] = True
    except NotApplicable as e:
        p.res["na"] = {"reason": e.reason, "cite": e.cite}
    except Exception as e:
        p.res["error"] = str(e)
        log.exception("run failed")
    try:
        p.collect()
    except Exception as e:
        log.warning("collect: %s", e)
    print(json.dumps({"result": p.res}, default=str), flush=True)
    p.close()


if __name__ == "__main__":
    main()
