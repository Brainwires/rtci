// bench-pion: the Pion driver of the comparison harness (benchmarks/compare/README.md).
//
// Pion's API as its examples use it: one API per connection with the default media engine
// and the default interceptors (RegisterDefaultInterceptors), loopback UDP4 host candidates
// only (no mDNS), descriptions exchanged once gathering is complete
// (GatheringCompletePromise). Throughput follows data-channels-flow-control: send while
// BufferedAmount is under the high watermark, wait for OnBufferedAmountLow. Media is a
// TrackLocalStaticRTP written with WriteRTP (Pion sets SSRC and payload type), read with
// TrackRemote.Read; the forwarder passes each packet read to every subscriber's track with
// Write, as Pion's broadcast example does.
//
// Command line, JSON and metrics: the same as the Rust drivers (benchmarks/compare/common).
package main

import (
	"encoding/binary"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"math"
	"net"
	"os"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/pion/ice/v4"
	"github.com/pion/interceptor"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

const (
	stack       = "pion"
	version     = "v4.2.29"
	highWater   = 1024 * 1024
	lowWater    = 512 * 1024
	pacingTick  = 10 * time.Millisecond
	rttWarmup   = 100
	concurrency = 50
)

type args struct {
	Scenario    string
	Size        int
	Conns       int
	Unordered   bool
	Seconds     float64
	Warmup      float64
	Count       int
	Pps         int
	Receivers   int
	Timeout     float64
	CountAllocs bool
}

var started = time.Now()

func parseArgs() (*args, error) {
	if len(os.Args) < 2 {
		return nil, errors.New("usage: bench-pion throughput|rtt|media|forward|setup|idle [options]")
	}
	a := &args{Scenario: os.Args[1]}
	switch a.Scenario {
	case "throughput", "rtt", "media", "forward", "setup", "idle":
	default:
		return nil, fmt.Errorf("unknown scenario %q", a.Scenario)
	}
	fs := flag.NewFlagSet("bench-pion", flag.ContinueOnError)
	fs.IntVar(&a.Size, "size", 1024, "message or RTP payload size")
	fs.IntVar(&a.Conns, "conns", 1, "pairs")
	fs.BoolVar(&a.Unordered, "unordered", false, "unordered data channels")
	fs.Float64Var(&a.Seconds, "seconds", 10, "window, seconds")
	fs.Float64Var(&a.Warmup, "warmup", 2, "warm-up, seconds")
	defCount := 1000
	if a.Scenario == "setup" {
		defCount = 20
	}
	fs.IntVar(&a.Count, "count", defCount, "round trips or setups")
	fs.IntVar(&a.Pps, "pps", 1000, "packets a second per sender")
	fs.IntVar(&a.Receivers, "receivers", 1, "forwarder subscribers")
	fs.Float64Var(&a.Timeout, "timeout", 60, "connect timeout, seconds")
	fs.BoolVar(&a.CountAllocs, "count-allocs", false, "count allocations in the window")
	if err := fs.Parse(os.Args[2:]); err != nil {
		return nil, err
	}
	if a.Size < 8 {
		return nil, errors.New("--size must be at least 8 (the sequence number)")
	}
	if a.Conns < 1 || a.Receivers < 1 || a.Count < 1 || a.Pps < 1 {
		return nil, errors.New("--conns, --receivers, --count and --pps must be positive")
	}
	return a, nil
}

func (a *args) params() map[string]any {
	p := map[string]any{"count_allocs": a.CountAllocs}
	switch a.Scenario {
	case "throughput":
		p["size"], p["conns"], p["ordered"], p["seconds"] = a.Size, a.Conns, !a.Unordered, a.Seconds
	case "rtt":
		p["size"], p["count"] = a.Size, a.Count
	case "media":
		p["size"], p["conns"], p["pps"], p["seconds"] = a.Size, a.Conns, a.Pps, a.Seconds
	case "forward":
		p["size"], p["receivers"], p["pps"], p["seconds"] = a.Size, a.Receivers, a.Pps, a.Seconds
	case "setup":
		p["count"] = a.Count
	case "idle":
		p["conns"], p["seconds"] = a.Conns, a.Seconds
	}
	return p
}

func dur(s float64) time.Duration { return time.Duration(s * float64(time.Second)) }

// ---- process figures ----

func cpuSeconds() float64 {
	var ru syscall.Rusage
	if err := syscall.Getrusage(syscall.RUSAGE_SELF, &ru); err != nil {
		return 0
	}
	tv := func(t syscall.Timeval) float64 { return float64(t.Sec) + float64(t.Usec)/1e6 }
	return tv(ru.Utime) + tv(ru.Stime)
}

func statusField(file, field string) any {
	b, err := os.ReadFile(file)
	if err != nil {
		return nil
	}
	for _, line := range strings.Split(string(b), "\n") {
		if strings.HasPrefix(line, field) {
			f := strings.Fields(line)
			if len(f) >= 2 {
				if v, err := strconv.ParseUint(f[1], 10, 64); err == nil {
					return v
				}
			}
		}
	}
	return nil
}

func rssKiB() any { return statusField("/proc/self/status", "VmRSS:") }
func pssKiB() any { return statusField("/proc/self/smaps_rollup", "Pss:") }

func round(x float64, d int) float64 {
	f := math.Pow(10, float64(d))
	return math.Round(x*f) / f
}

func emit(a *args, metrics map[string]any, status, reason string) {
	var r any
	if reason != "" {
		r = reason
	}
	var m any
	if metrics != nil {
		m = metrics
	}
	scenario, params := "", map[string]any{}
	if a != nil {
		scenario, params = a.Scenario, a.params()
	}
	out := map[string]any{
		"stack": stack, "version": version, "scenario": scenario, "params": params,
		"status": status, "reason": r, "metrics": m,
		"process": map[string]any{
			"wall_s":       round(time.Since(started).Seconds(), 3),
			"cpu_s":        round(cpuSeconds(), 3),
			"rss_kib":      rssKiB(),
			"pss_kib":      pssKiB(),
			"peak_rss_kib": statusField("/proc/self/status", "VmHWM:"),
			"threads":      statusField("/proc/self/status", "Threads:"),
			"goroutines":   runtime.NumGoroutine(),
		},
	}
	b, _ := json.Marshal(out)
	fmt.Println(string(b))
	switch status {
	case "ok":
		os.Exit(0)
	case "na":
		os.Exit(3)
	default:
		os.Exit(1)
	}
}

// ---- windows and metrics (as bench-common) ----

type counters struct{ bytes, msgs atomic.Uint64 }

func (c *counters) add(n int) {
	c.bytes.Add(uint64(n))
	c.msgs.Add(1)
}

type snapshot struct {
	at                 time.Time
	cpu                float64
	bytes, msgs        uint64
	allocs, allocBytes uint64
	countedAllocations bool
}

func take(c *counters, countAllocs bool) snapshot {
	s := snapshot{at: time.Now(), cpu: cpuSeconds(), bytes: c.bytes.Load(), msgs: c.msgs.Load()}
	if countAllocs {
		var ms runtime.MemStats
		runtime.ReadMemStats(&ms)
		s.allocs, s.allocBytes, s.countedAllocations = ms.Mallocs, ms.TotalAlloc, true
	}
	return s
}

func windowMetrics(a, b snapshot, units uint64, per string) map[string]any {
	wall := b.at.Sub(a.at).Seconds()
	cpu := b.cpu - a.cpu
	m := map[string]any{
		"window_s": round(wall, 3), "cpu_s": round(cpu, 3), "cpu_cores": round(cpu/wall, 3),
	}
	if a.countedAllocations && units > 0 {
		m["allocs_per_"+per] = round(float64(b.allocs-a.allocs)/float64(units), 2)
		m["alloc_bytes_per_"+per] = round(float64(b.allocBytes-a.allocBytes)/float64(units), 1)
	}
	return m
}

func throughputMetrics(a, b snapshot) map[string]any {
	msgs, bytes := b.msgs-a.msgs, b.bytes-a.bytes
	m := windowMetrics(a, b, msgs, "msg")
	wall := b.at.Sub(a.at).Seconds()
	cpu := b.cpu - a.cpu
	mbit := float64(bytes) * 8 / 1e6
	m["bytes"], m["msgs"] = bytes, msgs
	m["mbit_s"] = round(mbit/wall, 2)
	m["msgs_per_s"] = round(float64(msgs)/wall, 1)
	if mbit > 0 {
		m["cpu_s_per_gbit"] = round(cpu/mbit*1000, 4)
	}
	return m
}

func packetMetrics(a, b snapshot, expected uint64) map[string]any {
	packets := b.msgs - a.msgs
	m := windowMetrics(a, b, packets, "packet")
	wall := b.at.Sub(a.at).Seconds()
	cpu := b.cpu - a.cpu
	m["packets"], m["expected"] = packets, expected
	m["pps"] = round(float64(packets)/wall, 1)
	if expected > 0 {
		m["delivered"] = round(float64(packets)/float64(expected), 4)
	}
	if packets > 0 {
		m["cpu_us_per_packet"] = round(cpu/float64(packets)*1e6, 3)
	}
	if cpu > 0 {
		m["packets_per_cpu_s"] = round(float64(packets)/cpu, 1)
	}
	return m
}

func latencyMetrics(samples []time.Duration, unit string) map[string]any {
	sort.Slice(samples, func(i, j int) bool { return samples[i] < samples[j] })
	m := map[string]any{"samples": len(samples)}
	if len(samples) == 0 {
		return m
	}
	scale := 1e6
	if unit == "ms" {
		scale = 1e3
	}
	at := func(q float64) float64 {
		rank := int(math.Ceil(q * float64(len(samples))))
		rank = max(1, min(rank, len(samples)))
		return round(samples[rank-1].Seconds()*scale, 2)
	}
	var sum float64
	for _, s := range samples {
		sum += s.Seconds()
	}
	m["p50_"+unit], m["p90_"+unit], m["p99_"+unit] = at(0.50), at(0.90), at(0.99)
	m["min_"+unit], m["max_"+unit] = at(0), at(1)
	m["mean_"+unit] = round(sum/float64(len(samples))*scale, 2)
	return m
}

func payload(size int, seq uint64) []byte {
	b := make([]byte, size)
	for i := range b {
		b[i] = byte(i) * 31
	}
	binary.BigEndian.PutUint64(b, seq)
	return b
}

// ---- peer connections ----

func newPC() (*webrtc.PeerConnection, error) {
	m := &webrtc.MediaEngine{}
	if err := m.RegisterDefaultCodecs(); err != nil {
		return nil, err
	}
	ir := &interceptor.Registry{}
	if err := webrtc.RegisterDefaultInterceptors(m, ir); err != nil {
		return nil, err
	}
	se := webrtc.SettingEngine{}
	se.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	se.SetIncludeLoopbackCandidate(true)
	se.SetIPFilter(func(ip net.IP) bool { return ip.IsLoopback() })
	se.SetICEMulticastDNSMode(ice.MulticastDNSModeDisabled)
	api := webrtc.NewAPI(webrtc.WithMediaEngine(m), webrtc.WithInterceptorRegistry(ir), webrtc.WithSettingEngine(se))
	return api.NewPeerConnection(webrtc.Configuration{})
}

type pair struct {
	a, b  *webrtc.PeerConnection
	dc    *webrtc.DataChannel
	track *webrtc.TrackLocalStaticRTP
	openA chan struct{}
	openB chan struct{}
	upA   chan error
	upB   chan error
	onceA sync.Once
	onceB sync.Once
}

type pairSpec struct {
	channel, ordered, video bool
}

// Callbacks of the answering side.
type answerer struct {
	onMessage func(dc *webrtc.DataChannel, msg webrtc.DataChannelMessage)
	onTrack   func(t *webrtc.TrackRemote)
}

func watchState(pc *webrtc.PeerConnection, up chan error) {
	var once sync.Once
	pc.OnConnectionStateChange(func(s webrtc.PeerConnectionState) {
		switch s {
		case webrtc.PeerConnectionStateConnected:
			once.Do(func() { up <- nil })
		case webrtc.PeerConnectionStateFailed:
			once.Do(func() { up <- errors.New("connection failed") })
		}
	})
}

func connectPair(spec pairSpec, onOpenA func(dc *webrtc.DataChannel), onMessageA func(msg webrtc.DataChannelMessage), ans answerer, timeout time.Duration) (*pair, error) {
	a, err := newPC()
	if err != nil {
		return nil, err
	}
	b, err := newPC()
	if err != nil {
		return nil, err
	}
	p := &pair{a: a, b: b, openA: make(chan struct{}), openB: make(chan struct{}), upA: make(chan error, 1), upB: make(chan error, 1)}
	watchState(a, p.upA)
	watchState(b, p.upB)
	b.OnDataChannel(func(dc *webrtc.DataChannel) {
		p.onceB.Do(func() { close(p.openB) })
		if ans.onMessage != nil {
			dc.OnMessage(func(msg webrtc.DataChannelMessage) { ans.onMessage(dc, msg) })
		}
	})
	b.OnTrack(func(t *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
		if ans.onTrack != nil {
			go ans.onTrack(t)
		}
	})
	if spec.video {
		track, err := webrtc.NewTrackLocalStaticRTP(webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeVP8}, "video", "bench")
		if err != nil {
			return nil, err
		}
		sender, err := a.AddTrack(track)
		if err != nil {
			return nil, err
		}
		// Pion's interceptors see RTCP only when the application reads it.
		go func() {
			buf := make([]byte, 1500)
			for {
				if _, _, err := sender.Read(buf); err != nil {
					return
				}
			}
		}()
		p.track = track
	}
	if spec.channel {
		ordered := spec.ordered
		dc, err := a.CreateDataChannel("bench", &webrtc.DataChannelInit{Ordered: &ordered})
		if err != nil {
			return nil, err
		}
		dc.OnOpen(func() {
			p.onceA.Do(func() { close(p.openA) })
			if onOpenA != nil {
				onOpenA(dc)
			}
		})
		if onMessageA != nil {
			dc.OnMessage(onMessageA)
		}
		p.dc = dc
	}
	offer, err := a.CreateOffer(nil)
	if err != nil {
		return nil, err
	}
	gathered := webrtc.GatheringCompletePromise(a)
	if err := a.SetLocalDescription(offer); err != nil {
		return nil, err
	}
	<-gathered
	if err := b.SetRemoteDescription(*a.LocalDescription()); err != nil {
		return nil, err
	}
	answer, err := b.CreateAnswer(nil)
	if err != nil {
		return nil, err
	}
	gathered = webrtc.GatheringCompletePromise(b)
	if err := b.SetLocalDescription(answer); err != nil {
		return nil, err
	}
	<-gathered
	if err := a.SetRemoteDescription(*b.LocalDescription()); err != nil {
		return nil, err
	}
	deadline := time.After(timeout)
	for _, up := range []chan error{p.upA, p.upB} {
		select {
		case err := <-up:
			if err != nil {
				return nil, err
			}
		case <-deadline:
			return nil, errors.New("timed out connecting")
		}
	}
	if spec.channel {
		for _, open := range []chan struct{}{p.openA, p.openB} {
			select {
			case <-open:
			case <-deadline:
				return nil, errors.New("timed out opening the data channel")
			}
		}
	}
	return p, nil
}

func (p *pair) close() {
	_ = p.a.Close()
	_ = p.b.Close()
}

// The bulk sender: fill to the high watermark on open and whenever the buffer is low again.
func bulkSender(message []byte) func(dc *webrtc.DataChannel) {
	return func(dc *webrtc.DataChannel) {
		more := make(chan struct{}, 1)
		dc.SetBufferedAmountLowThreshold(lowWater)
		dc.OnBufferedAmountLow(func() {
			select {
			case more <- struct{}{}:
			default:
			}
		})
		go func() {
			for {
				for dc.BufferedAmount() < highWater {
					if err := dc.Send(message); err != nil {
						return
					}
				}
				<-more
			}
		}()
	}
}

func sink(c *counters) answerer {
	return answerer{
		onMessage: func(_ *webrtc.DataChannel, msg webrtc.DataChannelMessage) { c.add(len(msg.Data)) },
		onTrack: func(t *webrtc.TrackRemote) {
			buf := make([]byte, 1500)
			for {
				n, _, err := t.Read(buf)
				if err != nil {
					return
				}
				c.add(n)
			}
		},
	}
}

func paceMedia(track *webrtc.TrackLocalStaticRTP, pps, size int, sent *atomic.Uint64) {
	body := payload(size, 0)
	start := time.Now()
	var done uint64
	var seq uint16
	ticker := time.NewTicker(pacingTick)
	defer ticker.Stop()
	for now := range ticker.C {
		owed := uint64(now.Sub(start).Seconds() * float64(pps))
		for ; done < owed; done++ {
			seq++
			err := track.WriteRTP(&rtp.Packet{
				Header:  rtp.Header{Version: 2, Marker: true, SequenceNumber: seq, Timestamp: uint32(seq) * 3000},
				Payload: body,
			})
			if err != nil {
				return
			}
			sent.Add(1)
		}
	}
}

func measurePackets(a *args, c *counters, sent *atomic.Uint64, receivers uint64) map[string]any {
	time.Sleep(dur(a.Warmup))
	s0, x := sent.Load(), take(c, a.CountAllocs)
	time.Sleep(dur(a.Seconds))
	s1, y := sent.Load(), take(c, a.CountAllocs)
	return packetMetrics(x, y, (s1-s0)*receivers)
}

// ---- scenarios ----

func throughput(a *args) (map[string]any, error) {
	c := &counters{}
	message := payload(a.Size, 0)
	var pairs []*pair
	for i := 0; i < a.Conns; i++ {
		p, err := connectPair(pairSpec{channel: true, ordered: !a.Unordered}, bulkSender(message), nil, sink(c), dur(a.Timeout))
		if err != nil {
			return nil, err
		}
		pairs = append(pairs, p)
	}
	time.Sleep(dur(a.Warmup))
	x := take(c, a.CountAllocs)
	time.Sleep(dur(a.Seconds))
	y := take(c, a.CountAllocs)
	runtime.KeepAlive(pairs)
	return throughputMetrics(x, y), nil
}

func rtt(a *args) (map[string]any, error) {
	type echo struct {
		seq uint64
		at  time.Time
	}
	echoes := make(chan echo, 16)
	p, err := connectPair(pairSpec{channel: true, ordered: true}, nil,
		func(msg webrtc.DataChannelMessage) {
			if len(msg.Data) >= 8 {
				echoes <- echo{binary.BigEndian.Uint64(msg.Data), time.Now()}
			}
		},
		answerer{onMessage: func(dc *webrtc.DataChannel, msg webrtc.DataChannelMessage) { _ = dc.Send(msg.Data) }},
		dur(a.Timeout))
	if err != nil {
		return nil, err
	}
	samples := make([]time.Duration, 0, a.Count)
	for seq := uint64(0); seq < uint64(rttWarmup+a.Count); seq++ {
		start := time.Now()
		if err := p.dc.Send(payload(a.Size, seq)); err != nil {
			return nil, err
		}
		select {
		case e := <-echoes:
			if e.seq != seq {
				return nil, fmt.Errorf("echo %d for message %d", e.seq, seq)
			}
			if seq >= rttWarmup {
				samples = append(samples, e.at.Sub(start))
			}
		case <-time.After(5 * time.Second):
			return nil, fmt.Errorf("no echo of message %d", seq)
		}
	}
	return latencyMetrics(samples, "us"), nil
}

func media(a *args) (map[string]any, error) {
	c := &counters{}
	var sent atomic.Uint64
	var pairs []*pair
	for i := 0; i < a.Conns; i++ {
		p, err := connectPair(pairSpec{video: true}, nil, nil, sink(c), dur(a.Timeout))
		if err != nil {
			return nil, err
		}
		pairs = append(pairs, p)
	}
	for _, p := range pairs {
		go paceMedia(p.track, a.Pps, a.Size, &sent)
	}
	return measurePackets(a, c, &sent, 1), nil
}

func forward(a *args) (map[string]any, error) {
	c := &counters{}
	var sent atomic.Uint64
	var outs []*webrtc.TrackLocalStaticRTP
	var subs []*pair
	for i := 0; i < a.Receivers; i++ {
		p, err := connectPair(pairSpec{video: true}, nil, nil, sink(c), dur(a.Timeout))
		if err != nil {
			return nil, err
		}
		outs = append(outs, p.track)
		subs = append(subs, p)
	}
	forwarder := answerer{onTrack: func(t *webrtc.TrackRemote) {
		buf := make([]byte, 1500)
		for {
			n, _, err := t.Read(buf)
			if err != nil {
				return
			}
			for _, out := range outs {
				_, _ = out.Write(buf[:n])
			}
		}
	}}
	pub, err := connectPair(pairSpec{video: true}, nil, nil, forwarder, dur(a.Timeout))
	if err != nil {
		return nil, err
	}
	go paceMedia(pub.track, a.Pps, a.Size, &sent)
	m := measurePackets(a, c, &sent, uint64(a.Receivers))
	m["receivers"] = a.Receivers
	runtime.KeepAlive(subs)
	return m, nil
}

func setup(a *args) (map[string]any, error) {
	samples := make([]time.Duration, 0, a.Count)
	failures := 0
	for i := 0; i < a.Count; i++ {
		start := time.Now()
		p, err := connectPair(pairSpec{channel: true, ordered: true}, nil, nil, answerer{}, dur(a.Timeout))
		if err != nil {
			failures++
			continue
		}
		samples = append(samples, time.Since(start))
		p.close()
	}
	m := latencyMetrics(samples, "ms")
	m["failures"] = failures
	return m, nil
}

func idle(a *args) (map[string]any, error) {
	c := &counters{}
	rssBefore, pssBefore := rssKiB(), pssKiB()
	start := time.Now()
	var mu sync.Mutex
	var pairs []*pair
	var wg sync.WaitGroup
	slots := make(chan struct{}, concurrency)
	for i := 0; i < a.Conns; i++ {
		wg.Add(1)
		slots <- struct{}{}
		go func() {
			defer wg.Done()
			defer func() { <-slots }()
			p, err := connectPair(pairSpec{channel: true, ordered: true}, nil, nil, answerer{}, dur(a.Timeout))
			if err == nil {
				mu.Lock()
				pairs = append(pairs, p)
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	connectS := time.Since(start).Seconds()
	time.Sleep(dur(a.Warmup))
	x := take(c, false)
	time.Sleep(dur(a.Seconds))
	y := take(c, false)
	m := windowMetrics(x, y, 0, "pc")
	pcs := float64(2 * len(pairs))
	rss, pss := rssKiB(), pssKiB()
	m["pairs"], m["connected_pairs"], m["connect_s"] = a.Conns, len(pairs), round(connectS, 3)
	m["rss_before_kib"], m["rss_after_kib"] = rssBefore, rss
	m["pss_before_kib"], m["pss_after_kib"] = pssBefore, pss
	if pcs > 0 {
		if b, ok := rssBefore.(uint64); ok {
			if af, ok := rss.(uint64); ok {
				m["rss_bytes_per_pc"] = round((float64(af)-float64(b))*1024/pcs, 0)
			}
		}
		if b, ok := pssBefore.(uint64); ok {
			if af, ok := pss.(uint64); ok {
				m["pss_bytes_per_pc"] = round((float64(af)-float64(b))*1024/pcs, 0)
			}
		}
		wall := y.at.Sub(x.at).Seconds()
		m["cpu_us_per_pc_s"] = round((y.cpu-x.cpu)/wall/pcs*1e6, 3)
	}
	runtime.KeepAlive(pairs)
	return m, nil
}

func main() {
	a, err := parseArgs()
	if err != nil {
		emit(a, nil, "error", err.Error())
	}
	var m map[string]any
	switch a.Scenario {
	case "throughput":
		m, err = throughput(a)
	case "rtt":
		m, err = rtt(a)
	case "media":
		m, err = media(a)
	case "forward":
		m, err = forward(a)
	case "setup":
		m, err = setup(a)
	case "idle":
		m, err = idle(a)
	}
	if err != nil {
		emit(a, nil, "error", err.Error())
	}
	emit(a, m, "ok", "")
}
