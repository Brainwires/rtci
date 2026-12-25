# Migrating from Go `Pion WebRTC` to `rtci` / `rtci-c`

Teams running Go services on `pion/webrtc` typically migrate to `rtci` to eliminate Go garbage
collector tail-latency spikes under high fan-out media load, cut per-connection memory (`27.1 KiB`
idle RSS per peer at 5,000 concurrent pairs), gain **DTLS 1.3 + post-quantum `X25519MLKEM768`**,
and reach multi-gigabit DataChannel/RTP throughput (`4.78 Gbit/s`).

You have two clean migration paths:

1. **Full Rust rewrite** on `rtci` + `rtci-stream-driver` (best for SFUs, edge gateways, and media
   servers).
2. **Incremental Go adoption via `rtci-c` + `cgo`**: keep your Go control plane, signaling, and
   business logic while offloading WebRTC ICE/DTLS/SRTP/SCTP to `librtci_c` through the stable
   `RTCI_ABI_VERSION 1` C11 header ([`rtci-c/include/rtci.h`](../../rtci-c/include/rtci.h)).

## API Mapping: `pion/webrtc` -> `rtci` / `rtci-c`

| Go `pion/webrtc` | Rust `rtci` 1.4+ | C11 `rtci-c` (`rtci.h`) |
|---|---|---|
| `webrtc.NewPeerConnection(cfg)` | `RTCPeerConnectionBuilder::new().with_configuration(cfg).build(now)?` | `rtci_pc_new(cfg, now_us)` |
| `cfg.ICEServers` | `RTCConfigurationBuilder::new().with_ice_servers(...)` | `rtci_config_add_ice_server(cfg, urls_csv, user, pass)` |
| `pc.AddTrack(track)` | `pc.add_track(track)?` | `rtci_pc_add_track(pc, RTCI_MEDIA_VIDEO, "video/VP8", 90000, 0, ssrc, tid, sid, &sender_id)` |
| `track.WriteRTP(pkt)` | `pc.rtp_sender(id).unwrap().write_rtp(now, pkt)?` | `rtci_pc_write_rtp(pc, sender_id, raw_rtp, len)` |
| `pc.WriteRTCP([]rtcp.Packet{&rtcp.PictureLossIndication{MediaSSRC: ssrc}})` | `pc.rtp_receiver(rid).unwrap().write_rtcp(now, vec![Box::new(PictureLossIndication { ... })])?` | `rtci_pc_send_pli(pc, media_ssrc)` |
| `pc.CreateDataChannel("chat", opts)` | `pc.create_data_channel("chat", Some(init))?` | `rtci_pc_create_data_channel(pc, "chat", true, -1, &dc_id)` |
| `pc.RestartIce()` | `pc.restart_ice()` | `rtci_pc_restart_ice(pc)` |
| `pc.GetStats()` | `pc.get_stats(now, StatsSelector::None)` | `rtci_pc_get_stats_json(pc, buf, cap, &len)` |
| `pc.OnTrack` / `track.ReadRTP()` | `RTCPeerConnectionEvent::OnTrack` + `RTCMessage::RtpPacket` | `RTCI_EVENT_TRACK_OPEN` + `RTCI_EVENT_RTP_PACKET` via `rtci_pc_poll_event` |
| `pc.Close()` | `pc.close()?` | `rtci_pc_close(pc); rtci_pc_free(pc);` |

## Go `cgo` Integration Example (`rtci-c`)

Build and install `rtci-c` once (producing `librtci_c.a` / `librtci_c.so` and `rtci.pc`):

```sh
cargo build -p rtci-c --release
cmake -S rtci-c -B build-rtci-c -DRTCI_LIB_DIR="$(pwd)/target/release"
cmake --install build-rtci-c --prefix /usr/local
```

Then drive `RtciPeerConnection` from Go over your own `net.UDPConn` with zero goroutine-per-transport
overhead:

```go
package main

/*
#cgo pkg-config: rtci
#include <rtci.h>
#include <stdlib.h>
*/
import "C"
import (
	"fmt"
	"time"
	"unsafe"
)

func main() {
	cfg := C.rtci_config_new()
	defer C.rtci_config_free(cfg)

	urls := C.CString("stun:turn-us.reachmy.dev:3478,turn:turn.example.org:3478?transport=udp")
	user := C.CString("1893456000:alice")
	cred := C.CString("hmac-token")
	defer C.free(unsafe.Pointer(urls))
	defer C.free(unsafe.Pointer(user))
	defer C.free(unsafe.Pointer(cred))
	C.rtci_config_add_ice_server(cfg, urls, user, cred)

	nowUs := C.uint64_t(time.Now().UnixMicro())
	pc := C.rtci_pc_new(cfg, nowUs)
	defer C.rtci_pc_free(pc)

	// Add a VP8 video track
	mime := C.CString("video/VP8")
	tid := C.CString("cam-0")
	sid := C.CString("stream-0")
	defer C.free(unsafe.Pointer(mime))
	defer C.free(unsafe.Pointer(tid))
	defer C.free(unsafe.Pointer(sid))

	var senderID C.uint64_t
	if st := C.rtci_pc_add_track(pc, C.RTCI_MEDIA_VIDEO, mime, 90000, 0, 0x11223344, tid, sid, &senderID); st != C.RTCI_OK {
		panic(C.GoString(C.rtci_last_error()))
	}
	fmt.Printf("rtci-c %s (ABI v%d), sender=%d\n", C.GoString(C.rtci_version()), C.rtci_abi_version(), senderID)
}
```

## Replacing `pion/turn`

If your Go stack also embeds `pion/turn`, you can replace it with standalone `rtci-turn`
([from-coturn.md](from-coturn.md)) or embed `rtci_turn::server::Server` directly in Rust.
`rtci-turn` supports the same RFC 8656 / RFC 6062 relaying and `use-auth-secret` HMAC-SHA1 REST
credentials out of the box.
