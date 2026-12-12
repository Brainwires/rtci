// libdatachannel-peer: the libdatachannel (C++17) peer of the interop matrix.
// Runs one plan (scripts/test-env/peers/README.md) against examples/interop-peer over
// WebSocket signalling and writes the result as the last JSON line on stdout.

#include <nlohmann/json.hpp>
#include <rtc/rtc.hpp>

#include <arpa/inet.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <deque>
#include <fstream>
#include <iostream>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <regex>
#include <set>
#include <sstream>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

using json = nlohmann::json;
using Clock = std::chrono::steady_clock;

namespace {

// ---- errors ----

struct Failure : std::runtime_error {
	using std::runtime_error::runtime_error;
};

struct NotApplicable : std::runtime_error {
	std::string reason;
	std::string cite;
	NotApplicable(std::string r, std::string c)
	    : std::runtime_error(r), reason(std::move(r)), cite(std::move(c)) {}
};

// ---- helpers ----

std::string toLower(std::string s) {
	std::transform(s.begin(), s.end(), s.begin(),
	               [](unsigned char c) { return static_cast<char>(std::tolower(c)); });
	return s;
}

std::string mimeForCodec(const std::string &codec) {
	auto c = toLower(codec);
	if (c == "opus")
		return "audio/opus";
	if (c == "vp8")
		return "video/vp8";
	if (c == "vp9")
		return "video/vp9";
	if (c == "h264")
		return "video/h264";
	return c;
}

std::string stripBundle(const std::string &sdp) {
	static const std::regex re(R"((^|\r?\n)a=group:BUNDLE[^\r\n]*(\r?\n|$))");
	std::string out;
	std::istringstream iss(sdp);
	std::string line;
	while (std::getline(iss, line)) {
		if (!line.empty() && line.back() == '\r')
			line.pop_back();
		if (line.rfind("a=group:BUNDLE", 0) == 0)
			continue;
		out += line + "\r\n";
	}
	return out;
}

std::string ufragOf(const std::string &sdp) {
	std::istringstream iss(sdp);
	std::string line;
	while (std::getline(iss, line)) {
		if (!line.empty() && line.back() == '\r')
			line.pop_back();
		if (line.rfind("a=ice-ufrag:", 0) == 0)
			return line.substr(12);
	}
	return "";
}

int rustUdpHostPort(const std::string &sdp) {
	static const std::regex re(
	    R"(^a=candidate:\S+\s+\d+\s+[uU][dD][pP]\s+\d+\s+\S+\s+(\d+)\s+typ\s+host)");
	std::istringstream iss(sdp);
	std::string line;
	while (std::getline(iss, line)) {
		if (!line.empty() && line.back() == '\r')
			line.pop_back();
		std::smatch m;
		if (std::regex_search(line, m, re)) {
			return std::stoi(m[1].str());
		}
	}
	return 0;
}

std::string normalizeCandidateLine(std::string s) {
	if (s.rfind("a=", 0) == 0)
		s = s.substr(2);
	return s;
}

std::string stateToString(rtc::PeerConnection::State s) {
	std::ostringstream oss;
	oss << s;
	return oss.str();
}

std::string signalingStateToString(rtc::PeerConnection::SignalingState s) {
	std::ostringstream oss;
	oss << s;
	return oss.str();
}

std::string candidateTypeToString(rtc::Candidate::Type t) {
	switch (t) {
	case rtc::Candidate::Type::Host:
		return "host";
	case rtc::Candidate::Type::ServerReflexive:
		return "srflx";
	case rtc::Candidate::Type::PeerReflexive:
		return "prflx";
	case rtc::Candidate::Type::Relayed:
		return "relay";
	default:
		return "unknown";
	}
}

std::string transportToProtocol(rtc::Candidate::TransportType t) {
	switch (t) {
	case rtc::Candidate::TransportType::Udp:
		return "udp";
	case rtc::Candidate::TransportType::TcpActive:
	case rtc::Candidate::TransportType::TcpPassive:
	case rtc::Candidate::TransportType::TcpSo:
	case rtc::Candidate::TransportType::TcpUnknown:
		return "tcp";
	default:
		return "udp";
	}
}

// ---- sequence coverage (RFC 3550 A.1) ----

struct Coverage {
	std::string kind;
	uint64_t cycles = 0;
	int last = -1;
	std::set<uint64_t> seen;
	uint64_t minSeq = 0;
	uint64_t maxSeq = 0;

	void add(uint16_t seq) {
		uint64_t s = seq;
		uint64_t ext = 0;
		if (last < 0) {
			cycles = uint64_t(1) << 16;
			ext = cycles | s;
		} else {
			uint16_t diff = static_cast<uint16_t>(seq - static_cast<uint16_t>(last));
			if (diff < 0x8000) {
				if (seq < static_cast<uint16_t>(last))
					cycles += uint64_t(1) << 16;
				ext = cycles | s;
			} else if (seq > static_cast<uint16_t>(last)) {
				ext = (cycles - (uint64_t(1) << 16)) | s;
			} else {
				ext = cycles | s;
			}
		}
		if (last < 0 || static_cast<uint16_t>(seq - static_cast<uint16_t>(last)) < 0x8000)
			last = seq;
		if (seen.empty()) {
			minSeq = maxSeq = ext;
		} else {
			minSeq = std::min(minSeq, ext);
			maxSeq = std::max(maxSeq, ext);
		}
		seen.insert(ext);
	}

	json report(uint32_t ssrc, uint64_t tail) const {
		uint64_t end = maxSeq > tail ? maxSeq - tail : 0;
		uint64_t span = 0;
		uint64_t missing = 0;
		if (!seen.empty() && end >= minSeq) {
			span = end - minSeq + 1;
			for (uint64_t s = minSeq; s <= end; ++s) {
				if (seen.find(s) == seen.end())
					++missing;
			}
		}
		return json{{"kind", kind},
		            {"ssrc", ssrc},
		            {"span", span},
		            {"missing", missing},
		            {"received", seen.size()}};
	}
};

// ---- fixture loaders ----

std::vector<rtc::binary> loadIvfFrames(const std::string &path) {
	std::ifstream f(path, std::ios::binary);
	if (!f)
		throw Failure("failed to open IVF fixture: " + path);
	char hdr[32];
	if (!f.read(hdr, 32) || std::memcmp(hdr, "DKIF", 4) != 0)
		throw Failure("invalid IVF header: " + path);

	std::vector<rtc::binary> frames;
	while (true) {
		uint8_t fhdr[12];
		if (!f.read(reinterpret_cast<char *>(fhdr), 12))
			break;
		uint32_t sz = uint32_t(fhdr[0]) | (uint32_t(fhdr[1]) << 8) | (uint32_t(fhdr[2]) << 16) |
		              (uint32_t(fhdr[3]) << 24);
		rtc::binary frame(sz);
		if (!f.read(reinterpret_cast<char *>(frame.data()), sz))
			break;
		frames.push_back(std::move(frame));
	}
	if (frames.empty())
		throw Failure("IVF fixture has no frames: " + path);
	return frames;
}

std::vector<rtc::binary> loadOggOpusPackets(const std::string &path) {
	std::ifstream f(path, std::ios::binary);
	if (!f)
		throw Failure("failed to open Ogg fixture: " + path);

	std::vector<rtc::binary> packets;
	rtc::binary current;
	int seenPackets = 0;

	while (true) {
		uint8_t pageHdr[27];
		if (!f.read(reinterpret_cast<char *>(pageHdr), 27))
			break;
		if (std::memcmp(pageHdr, "OggS", 4) != 0)
			break;
		uint8_t numSegs = pageHdr[26];
		std::vector<uint8_t> segTable(numSegs);
		if (numSegs > 0 && !f.read(reinterpret_cast<char *>(segTable.data()), numSegs))
			break;

		for (uint8_t segLen : segTable) {
			size_t oldSize = current.size();
			current.resize(oldSize + segLen);
			if (segLen > 0 && !f.read(reinterpret_cast<char *>(current.data() + oldSize), segLen))
				break;
			if (segLen < 255) {
				if (seenPackets >= 2 && !current.empty()) {
					packets.push_back(std::move(current));
				}
				current.clear();
				++seenPackets;
			}
		}
	}
	if (packets.empty())
		throw Failure("Ogg Opus fixture has no audio packets: " + path);
	return packets;
}

std::vector<rtc::binary> loadH264AccessUnits(const std::string &path) {
	std::ifstream f(path, std::ios::binary);
	if (!f)
		throw Failure("failed to open H.264 fixture: " + path);
	std::vector<uint8_t> data((std::istreambuf_iterator<char>(f)),
	                          std::istreambuf_iterator<char>());
	if (data.empty())
		throw Failure("empty H.264 fixture: " + path);

	// Locate all Annex-B start codes (00 00 01 or 00 00 00 01).
	struct NaluSpan {
		size_t start;
		size_t len;
		uint8_t type;
	};
	std::vector<NaluSpan> nalus;
	auto findStartCode = [&](size_t pos) -> std::pair<size_t, size_t> {
		while (pos + 3 <= data.size()) {
			if (data[pos] == 0 && data[pos + 1] == 0) {
				if (data[pos + 2] == 1)
					return {pos, 3};
				if (pos + 4 <= data.size() && data[pos + 2] == 0 && data[pos + 3] == 1)
					return {pos, 4};
			}
			++pos;
		}
		return {data.size(), 0};
	};

	auto [pos, scLen] = findStartCode(0);
	while (scLen > 0) {
		size_t naluStart = pos + scLen;
		auto [nextPos, nextScLen] = findStartCode(naluStart);
		if (naluStart < nextPos) {
			uint8_t naluType = data[naluStart] & 0x1F;
			nalus.push_back({naluStart, nextPos - naluStart, naluType});
		}
		pos = nextPos;
		scLen = nextScLen;
	}

	// Group SPS/PPS/SEI with the following VCL slice as one Annex-B access unit (4-byte start codes).
	std::vector<rtc::binary> units;
	rtc::binary cur;
	auto appendNalu = [&](const NaluSpan &n) {
		const uint8_t sc[4] = {0, 0, 0, 1};
		size_t off = cur.size();
		cur.resize(off + 4 + n.len);
		std::memcpy(cur.data() + off, sc, 4);
		std::memcpy(cur.data() + off + 4, data.data() + n.start, n.len);
	};

	for (const auto &n : nalus) {
		if (n.type == 1 || n.type == 5) {
			appendNalu(n);
			units.push_back(std::move(cur));
			cur.clear();
		} else {
			appendNalu(n);
		}
	}
	if (!cur.empty())
		units.push_back(std::move(cur));
	if (units.empty())
		throw Failure("H.264 fixture has no access units: " + path);
	return units;
}

// ---- RTCP observation & feedback handlers ----

struct RtcpCounters {
	std::mutex mu;
	std::map<std::string, int> in;
	int reportBlocks = 0;
};

// Installed on PeerConnection::setMediaHandler so every incoming compound RTCP datagram
// is counted exactly once, before dispatchMedia fans it out across tracks.
class GlobalRtcpObserver : public rtc::MediaHandler {
public:
	explicit GlobalRtcpObserver(std::shared_ptr<RtcpCounters> counters)
	    : mCounters(std::move(counters)) {}

	void incoming(rtc::message_vector &messages,
	              [[maybe_unused]] const rtc::message_callback &send) override {
		for (const auto &msg : messages) {
			if (!msg || msg->type != rtc::Message::Control)
				continue;
			size_t offset = 0;
			std::lock_guard lock(mCounters->mu);
			while (offset + sizeof(rtc::RtcpHeader) <= msg->size()) {
				auto *hdr = reinterpret_cast<const rtc::RtcpHeader *>(msg->data() + offset);
				size_t len = hdr->lengthInBytes();
				if (len < sizeof(rtc::RtcpHeader) || offset + len > msg->size())
					break;
				uint8_t pt = hdr->payloadType();
				uint8_t rc = hdr->reportCount();
				switch (pt) {
				case 200:
					mCounters->in["sr"]++;
					mCounters->reportBlocks += rc;
					break;
				case 201:
					mCounters->in["rr"]++;
					mCounters->reportBlocks += rc;
					break;
				case 202:
					mCounters->in["sdes"]++;
					break;
				case 203:
					mCounters->in["bye"]++;
					break;
				case 205:
					if (rc == 1)
						mCounters->in["nack"]++;
					else if (rc == 15)
						mCounters->in["twcc"]++;
					else
						mCounters->in["rtpfb/" + std::to_string(rc)]++;
					break;
				case 206:
					if (rc == 1)
						mCounters->in["pli"]++;
					else if (rc == 4)
						mCounters->in["fir"]++;
					else if (rc == 15)
						mCounters->in["remb"]++;
					else
						mCounters->in["psfb/" + std::to_string(rc)]++;
					break;
				case 207:
					mCounters->in["xr"]++;
					break;
				default:
					mCounters->in["pt/" + std::to_string(pt)]++;
					break;
				}
				offset += len;
			}
		}
	}

private:
	std::shared_ptr<RtcpCounters> mCounters;
};

// Wraps RtcpReceivingSession to rewrite outgoing RR sender_ssrc to our local SSRC.
// libdatachannel v0.25.0 RtcpReceivingSession::pushRR (src/rtcpreceivingsession.cpp:259)
// passes the remote sender's SSRC as the RR packet sender SSRC, which triggers RFC 3550
// 8.2 SSRC collision detection and BYE+SSRC rotation on compliant peers.
class SafeRtcpReceivingSession : public rtc::RtcpReceivingSession {
public:
	explicit SafeRtcpReceivingSession(uint32_t localSsrc) : mLocalSsrc(localSsrc) {}

	void incoming(rtc::message_vector &messages, const rtc::message_callback &send) override {
		auto safeSend = [this, &send](rtc::message_ptr msg) {
			if (msg && msg->type == rtc::Message::Control &&
			    msg->size() >= rtc::RtcpRr::SizeWithReportBlocks(0)) {
				auto *hdr = reinterpret_cast<rtc::RtcpHeader *>(msg->data());
				if (hdr->payloadType() == 201 && mLocalSsrc != 0) {
					auto *rr = reinterpret_cast<rtc::RtcpRr *>(msg->data());
					rr->setSenderSSRC(mLocalSsrc);
				}
			}
			send(std::move(msg));
		};
		rtc::RtcpReceivingSession::incoming(messages, safeSend);
	}

private:
	uint32_t mLocalSsrc;
};

// Sits on a Track's media handler chain to send explicit PLI (retransmit=false)
// or FIR (retransmit=true) feedback packets via Track::requestKeyframe().
class FeedbackSender : public rtc::MediaHandler {
public:
	explicit FeedbackSender(uint32_t localSsrc) : mLocalSsrc(localSsrc) {}

	bool requestKeyframe(const std::vector<rtc::SSRC> &targetSSRCs, bool retransmit,
	                     const rtc::message_callback &send) override {
		if (targetSSRCs.empty())
			return false;
		if (!retransmit) {
			// Send PLI for each target SSRC.
			for (auto ssrc : targetSSRCs) {
				auto msg = rtc::make_message(rtc::RtcpPli::Size(), rtc::Message::Control);
				auto *pli = reinterpret_cast<rtc::RtcpPli *>(msg->data());
				pli->preparePacket(ssrc);
				if (mLocalSsrc != 0)
					pli->header.setPacketSenderSSRC(mLocalSsrc);
				send(msg);
			}
		} else {
			// Send FIR (RFC 5104 4.3.1) for each target SSRC.
			std::vector<rtc::RtcpFirFci> fcis;
			for (auto ssrc : targetSSRCs) {
				uint8_t seq = ++mFirSeq[ssrc];
				rtc::RtcpFirFci fci{};
				fci.preparePacket(ssrc, seq);
				fcis.push_back(fci);
			}
			auto msg = rtc::make_message(rtc::RtcpFir::SizeWithFcis(int(fcis.size())),
			                             rtc::Message::Control);
			auto *fir = reinterpret_cast<rtc::RtcpFir *>(msg->data());
			fir->preparePacket(mLocalSsrc != 0 ? mLocalSsrc : targetSSRCs[0], fcis);
			send(msg);
		}
		return true;
	}

private:
	uint32_t mLocalSsrc;
	std::map<rtc::SSRC, uint8_t> mFirSeq;
};

// ---- pending track / active track ----

struct PendingTrack {
	std::string kind;
	std::string codec;
	std::vector<std::string> simulcast;
	bool ridExtensions = true;
};

struct PendingTransceiver {
	std::string kind;
	std::string direction;
};

struct ActiveTrack {
	std::string kind;
	std::string codec;
	std::string mid;
	std::shared_ptr<rtc::Track> track;
	std::shared_ptr<rtc::RtpPacketizationConfig> rtpConfig;
	std::atomic<bool> stop{false};
	std::thread senderThread;
	bool simulcast = false;
	bool ridExtensions = true;
	std::vector<std::string> rids;
	std::vector<std::shared_ptr<rtc::RtpPacketizationConfig>> simConfigs;
};

// ---- Peer ----

class Peer {
public:
	explicit Peer(json plan) : mPlan(std::move(plan)) {
		mCfg = mPlan.value("config", json::object());
		mMediaDir = mPlan.value("media", std::string("/run/rtc-env/media"));
		int timeoutMs = mPlan.value("timeout_ms", 60000);
		mDeadline = Clock::now() + std::chrono::milliseconds(timeoutMs);
		mRtcpCounters = std::make_shared<RtcpCounters>();

		mRes = json{
		    {"ok", false},
		    {"error", nullptr},
		    {"na", nullptr},
		    {"version", std::string("libdatachannel ") + RTC_VERSION},
		    {"connectionState", nullptr},
		    {"steps", json::array()},
		    {"datachannels", json::object()},
		    {"remoteChannels", json::object()},
		    {"rtp", json::object()},
		    {"rtpSent", json::object()},
		    {"coverage", json::array()},
		    {"rtcp", json::object()},
		    {"rtcpSent", json::object()},
		    {"reportBlocks", 0},
		    {"twccSent", false},
		    {"selectedPair", nullptr},
		    {"dtls", nullptr},
		    {"sctp", nullptr},
		    {"localCandidates", json::array()},
		    {"trickled", 0},
		    {"descriptions", json::array()},
		    {"remoteOffers", 0},
		    {"ignoredOffers", 0},
		    {"rust", nullptr},
		    {"rustErrors", json::array()},
		};
	}

	~Peer() { stopAllSenders(); }

	void stopAllSenders() {
		std::vector<std::shared_ptr<ActiveTrack>> tracks;
		{
			std::lock_guard lock(mMu);
			tracks = mActiveTracks;
		}
		for (auto &t : tracks) {
			t->stop.store(true);
		}
		for (auto &t : tracks) {
			if (t->senderThread.joinable())
				t->senderThread.join();
		}
	}

	void run() {
		setup();
		const auto &steps = mPlan.at("steps");
		for (size_t i = 0; i < steps.size(); ++i) {
			const auto &st = steps[i];
			std::string op = st.at("op").get<std::string>();
			auto t0 = Clock::now();
			json entry = {{"op", op}, {"ok", true}};
			try {
				json extra = executeStep(st);
				if (extra.is_object()) {
					for (auto &[k, v] : extra.items())
						entry[k] = v;
				}
				entry["ms"] = std::chrono::duration_cast<std::chrono::milliseconds>(
				                  Clock::now() - t0)
				                  .count();
				mRes["steps"].push_back(entry);
			} catch (const NotApplicable &) {
				entry["ok"] = false;
				entry["ms"] = std::chrono::duration_cast<std::chrono::milliseconds>(
				                  Clock::now() - t0)
				                  .count();
				mRes["steps"].push_back(entry);
				throw;
			} catch (const std::exception &e) {
				entry["ok"] = false;
				entry["error"] = e.what();
				entry["ms"] = std::chrono::duration_cast<std::chrono::milliseconds>(
				                  Clock::now() - t0)
				                  .count();
				mRes["steps"].push_back(entry);
				throw Failure("step " + std::to_string(i) + " (" + op + "): " + e.what());
			}
		}
		mRes["ok"] = true;
	}

	void finish(const std::string *errMsg, const NotApplicable *na) {
		if (na) {
			mRes["ok"] = false;
			mRes["na"] = json{{"reason", na->reason}, {"cite", na->cite}};
		} else if (errMsg) {
			mRes["ok"] = false;
			mRes["error"] = *errMsg;
		}
		collect();
		stopAllSenders();
		if (mPc) {
			try {
				mPc->close();
			} catch (...) {
			}
		}
		if (mWs) {
			try {
				mWs->close();
			} catch (...) {
			}
		}
		std::cout << json{{"result", mRes}}.dump() << std::endl;
	}

private:
	// ---- setup ----

	void setup() {
		rtc::InitLogger(mCfg.value("tcp", false) ? rtc::LogLevel::Info : rtc::LogLevel::Warning,
		                [](rtc::LogLevel level, std::string message) {
			                std::cerr << "[ldc " << int(level) << "] " << message << "\n";
		                });

		if (mCfg.value("dtls13", false)) {
			throw NotApplicable(
			    "libdatachannel uses OpenSSL DTLS_method(), DTLS 1.2 at most",
			    "libdatachannel v0.25.0 src/impl/dtlstransport.cpp SSL_CTX_new(DTLS_method())");
		}
		if (mCfg.value("mdns", false)) {
			throw NotApplicable(
			    "libdatachannel / libjuice does not hide host candidates behind mDNS names",
			    "libdatachannel v0.25.0 deps/libjuice/src/agent.c");
		}

		rtc::Configuration cfg;
		cfg.disableAutoNegotiation = true;
		cfg.forceMediaTransport = true;
		cfg.maxMessageSize = 262144;
		cfg.enableIceTcp = mCfg.value("tcp", false);

		if (mCfg.value("iceTransportPolicy", std::string("all")) == "relay") {
			cfg.iceTransportPolicy = rtc::TransportPolicy::Relay;
		}

		if (mCfg.contains("iceServers") && mCfg["iceServers"].is_array()) {
			for (const auto &srv : mCfg["iceServers"]) {
				std::string user = srv.value("username", std::string(""));
				std::string pass = srv.value("credential", std::string(""));
				auto urls = srv.at("urls");
				if (urls.is_string())
					urls = json::array({urls});
				for (const auto &u : urls) {
					std::string url = u.get<std::string>();
					rtc::IceServer iceSrv(url);
					if (!user.empty())
						iceSrv.username = user;
					if (!pass.empty())
						iceSrv.password = pass;
					if (iceSrv.type == rtc::IceServer::Type::Turn &&
					    iceSrv.relayType != rtc::IceServer::RelayType::TurnUdp) {
						throw NotApplicable(
						    "libjuice supports TURN over UDP only",
						    "libdatachannel v0.25.0 src/impl/icetransport.cpp IceTransport::addIceServer");
					}
					cfg.iceServers.push_back(std::move(iceSrv));
				}
			}
		}

		mTrickle = mCfg.value("trickle", true);

		mPc = std::make_shared<rtc::PeerConnection>(cfg);
		mPc->setMediaHandler(std::make_shared<GlobalRtcpObserver>(mRtcpCounters));

		mPc->onStateChange([this](rtc::PeerConnection::State s) {
			std::cerr << "[peer] connection state: " << s << "\n";
			std::lock_guard lock(mMu);
			mConnState = s;
			mWakeSeq++;
			mCv.notify_all();
		});

		mPc->onGatheringStateChange([this](rtc::PeerConnection::GatheringState s) {
			std::cerr << "[peer] gathering state: " << s << "\n";
			std::lock_guard lock(mMu);
			mGatherState = s;
			mWakeSeq++;
			mCv.notify_all();
		});

		mPc->onSignalingStateChange([this](rtc::PeerConnection::SignalingState s) {
			std::cerr << "[peer] signaling state: " << s << "\n";
			std::lock_guard lock(mMu);
			mSigState = s;
			mWakeSeq++;
			mCv.notify_all();
		});

		mPc->onLocalCandidate([this](rtc::Candidate cand) {
			std::string line = normalizeCandidateLine(cand.candidate());
			std::string mid = cand.mid();
			std::lock_guard lock(mMu);
			mLocalCandidates.push_back(line);
			mHeldCands.push_back({line, mid});
			mWakeSeq++;
			mCv.notify_all();
		});

		mPc->onDataChannel([this](std::shared_ptr<rtc::DataChannel> dc) {
			std::string label = dc->label();
			std::cerr << "[peer] remote datachannel: " << label << "\n";
			{
				std::lock_guard lock(mMu);
				if (mDcs.find(label) == mDcs.end())
					mDcs[label] = dc;
				mWakeSeq++;
			}
			watchDataChannel(dc, true);
			mCv.notify_all();
		});

		mPc->onTrack([this](std::shared_ptr<rtc::Track> track) { onRemoteTrack(track); });

		// Connect WebSocket signalling.
		rtc::WebSocket::Configuration wsCfg;
		wsCfg.maxMessageSize = 64 << 20;
		mWs = std::make_shared<rtc::WebSocket>(wsCfg);

		mWs->onOpen([this]() {
			std::lock_guard lock(mMu);
			mWsOpen = true;
			mCv.notify_all();
		});
		mWs->onClosed([this]() {
			std::lock_guard lock(mMu);
			mWsClosed = true;
			mCv.notify_all();
		});
		mWs->onError([this](std::string err) {
			std::cerr << "[ws] error: " << err << "\n";
			std::lock_guard lock(mMu);
			mWsError = err;
			mWsClosed = true;
			mCv.notify_all();
		});
		mWs->onMessage([this](rtc::message_variant data) {
			if (auto *s = std::get_if<std::string>(&data)) {
				try {
					auto j = json::parse(*s);
					std::lock_guard lock(mMu);
					mInbox.push_back(std::move(j));
					mCv.notify_all();
				} catch (const std::exception &e) {
					std::cerr << "[ws] invalid json: " << e.what() << "\n";
				}
			}
		});

		std::string wsUrl = mPlan.at("ws").get<std::string>();
		mWs->open(wsUrl);

		auto until = std::min(Clock::now() + std::chrono::seconds(10), mDeadline);
		std::unique_lock lock(mMu);
		if (!mCv.wait_until(lock, until, [&]() { return mWsOpen || mWsClosed; })) {
			throw Failure("timed out connecting to websocket " + wsUrl);
		}
		if (!mWsOpen) {
			throw Failure("websocket failed to open: " + mWsError);
		}
	}

	// ---- DataChannels ----

	void watchDataChannel(const std::shared_ptr<rtc::DataChannel> &dc, bool remote) {
		std::string label = dc->label();
		dc->onOpen([this, label]() {
			std::cerr << "[dc] open: " << label << "\n";
			{
				std::lock_guard lock(mMu);
				mWakeSeq++;
			}
			mCv.notify_all();
		});
		dc->onMessage([this, label, remote](rtc::message_variant data) {
			std::lock_guard lock(mMu);
			if (remote && mLocalLabels.find(label) == mLocalLabels.end() &&
			    mRemoteChannels.find(label) == mRemoteChannels.end()) {
				if (auto *s = std::get_if<std::string>(&data)) {
					mRemoteChannels[label] = *s;
				} else if (auto *b = std::get_if<rtc::binary>(&data)) {
					mRemoteChannels[label] =
					    std::string(reinterpret_cast<const char *>(b->data()), b->size());
				}
			}
			auto &e = mDcEcho[label];
			if (!e.is_object())
				e = json{{"got", json::array()}, {"sizes", json::array()}};
			if (auto *s = std::get_if<std::string>(&data)) {
				e["got"].push_back(*s);
				e["sizes"].push_back(s->size());
			} else if (auto *b = std::get_if<rtc::binary>(&data)) {
				if (b->size() >= 4) {
					uint32_t seq = 0;
					std::memcpy(&seq, b->data(), 4);
					e["got"].push_back(ntohl(seq));
				} else {
					e["got"].push_back(-1);
				}
				e["sizes"].push_back(b->size());
			}
			mWakeSeq++;
			mCv.notify_all();
		});
	}

	// ---- Media & Tracks ----

	int defaultPtForCodec(const std::string &codec) const {
		auto c = toLower(codec);
		if (c == "opus")
			return 111;
		if (c == "vp8")
			return 96;
		if (c == "vp9")
			return 98;
		if (c == "h264")
			return 102;
		return 96;
	}

	uint32_t nextSsrc() {
		mSsrcCounter += 101;
		return mSsrcCounter;
	}

	std::shared_ptr<rtc::RtpPacketizer> makePacketizer(
	    const std::string &codec, std::shared_ptr<rtc::RtpPacketizationConfig> cfg) {
		auto c = toLower(codec);
		if (c == "opus")
			return std::make_shared<rtc::RtpPacketizer>(cfg);
		if (c == "vp8")
			return std::make_shared<rtc::VP8RtpPacketizer>(cfg);
		if (c == "vp9")
			return std::make_shared<rtc::VP9RtpPacketizer>(cfg);
		if (c == "h264")
			return std::make_shared<rtc::H264RtpPacketizer>(
			    rtc::NalUnit::Separator::LongStartSequence, cfg);
		throw Failure("unsupported codec: " + codec);
	}

	void attachIncomingRtpCounter(const std::shared_ptr<ActiveTrack> &at) {
		std::weak_ptr<ActiveTrack> weakAt = at;
		at->track->onMessage(
		    [this, weakAt](rtc::binary data) {
			    auto active = weakAt.lock();
			    if (!active || data.size() < sizeof(rtc::RtpHeader))
				    return;
			    auto *rtp = reinterpret_cast<const rtc::RtpHeader *>(data.data());
			    if (rtp->version() != 2)
				    return;
			    uint8_t pt = rtp->payloadType();
			    if (pt == 200 || pt == 201)
				    return;
			    // Skip RTX payload type if any packet was not unwrapped.
			    auto desc = active->track->description();
			    if (auto *rm = desc.rtpMap(pt)) {
				    if (toLower(rm->format) == "rtx")
					    return;
			    }
			    size_t hdrSize = rtp->getSize(data.size());
			    size_t payloadLen = data.size() > hdrSize ? data.size() - hdrSize : 0;
			    uint32_t ssrc = rtp->ssrc();
			    uint16_t seq = rtp->seqNumber();
			    std::string codecMime = mimeForCodec(active->codec);
			    if (auto *rm = desc.rtpMap(pt)) {
				    codecMime = toLower(active->kind + "/" + rm->format);
			    }
			    std::lock_guard lock(mMu);
			    auto &cnt = mRtpIn[active->kind];
			    cnt.packets++;
			    cnt.bytes += payloadLen;
			    cnt.codec = codecMime;
			    if (active->kind == "video") {
				    if (std::find(mRemoteVideoSsrcs.begin(), mRemoteVideoSsrcs.end(), ssrc) ==
				        mRemoteVideoSsrcs.end()) {
					    mRemoteVideoSsrcs.push_back(ssrc);
				    }
			    }
			    auto &cov = mCoverage[ssrc];
			    if (cov.kind.empty())
				    cov.kind = active->kind;
			    cov.add(seq);
			    mWakeSeq++;
			    mCv.notify_all();
		    },
		    nullptr);
	}

	void startSenderThread(const std::shared_ptr<ActiveTrack> &at) {
		at->senderThread = std::thread([this, at]() {
			try {
				if (at->simulcast) {
					runSimulcastSender(at);
					return;
				}
				std::string c = toLower(at->codec);
				std::vector<rtc::binary> frames;
				std::chrono::milliseconds interval(33);
				uint32_t tsStep = 3000;
				if (c == "opus") {
					frames = loadOggOpusPackets(mMediaDir + "/opus.ogg");
					interval = std::chrono::milliseconds(20);
					tsStep = 960;
				} else if (c == "vp8") {
					frames = loadIvfFrames(mMediaDir + "/vp8.ivf");
				} else if (c == "vp9") {
					frames = loadIvfFrames(mMediaDir + "/vp9.ivf");
				} else if (c == "h264") {
					frames = loadH264AccessUnits(mMediaDir + "/h264.h264");
				} else {
					return;
				}

				size_t idx = 0;
				uint32_t ts = at->rtpConfig->startTimestamp;
				while (!at->stop.load()) {
					if (!at->track->isOpen()) {
						std::this_thread::sleep_for(std::chrono::milliseconds(10));
						continue;
					}
					const auto &frame = frames[idx];
					idx = (idx + 1) % frames.size();
					try {
						at->track->sendFrame(frame, rtc::FrameInfo(ts));
						std::lock_guard lock(mMu);
						mRtpSent[at->kind].packets++;
						mRtpSent[at->kind].bytes += frame.size();
					} catch (const std::exception &e) {
						if (at->stop.load() || at->track->isClosed())
							break;
						std::cerr << "[sender " << at->kind << "] " << e.what() << "\n";
					}
					ts += tsStep;
					std::this_thread::sleep_for(interval);
				}
			} catch (const std::exception &e) {
				std::cerr << "[sender " << at->kind << "] fatal: " << e.what() << "\n";
			}
		});
	}

	void runSimulcastSender(const std::shared_ptr<ActiveTrack> &at) {
		std::vector<std::vector<rtc::binary>> layerFrames;
		std::vector<std::shared_ptr<rtc::VP8RtpPacketizer>> packetizers;
		for (size_t i = 0; i < at->rids.size(); ++i) {
			std::string path = mMediaDir + "/vp8-" + at->rids[i] + ".ivf";
			std::ifstream test(path);
			if (!test.good())
				path = mMediaDir + "/vp8.ivf";
			layerFrames.push_back(loadIvfFrames(path));
			packetizers.push_back(std::make_shared<rtc::VP8RtpPacketizer>(at->simConfigs[i]));
		}

		// Wait for the track to open (after remote answer is applied).
		while (!at->stop.load() && !at->track->isOpen()) {
			std::this_thread::sleep_for(std::chrono::milliseconds(10));
		}
		if (at->stop.load())
			return;

		// Read negotiated MID / RID extmap IDs from the remote answer if ridExtensions is true.
		if (at->ridExtensions) {
			uint8_t midId = 1, ridId = 2;
			if (auto rd = mPc->remoteDescription()) {
				for (int i = 0; i < rd->mediaCount(); ++i) {
					auto entry = rd->media(i);
					if (auto **m = std::get_if<rtc::Description::Media *>(&entry)) {
						if ((*m)->mid() == at->mid) {
							for (int id : (*m)->extIds()) {
								if (auto *em = (*m)->extMap(id)) {
									if (em->uri == "urn:ietf:params:rtp-hdrext:sdes:mid")
										midId = static_cast<uint8_t>(id);
									else if (em->uri ==
									         "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id")
										ridId = static_cast<uint8_t>(id);
								}
							}
						}
					}
				}
			}
			for (size_t i = 0; i < at->simConfigs.size(); ++i) {
				at->simConfigs[i]->midId = midId;
				at->simConfigs[i]->mid = at->mid;
				at->simConfigs[i]->ridId = ridId;
				at->simConfigs[i]->rid = at->rids[i];
			}
		}

		std::vector<size_t> idxs(at->rids.size(), 0);
		std::vector<uint32_t> tss(at->rids.size(), 90000);
		auto noopSend = [](rtc::message_ptr) {};

		while (!at->stop.load()) {
			if (!at->track->isOpen()) {
				std::this_thread::sleep_for(std::chrono::milliseconds(10));
				continue;
			}
			for (size_t i = 0; i < at->rids.size(); ++i) {
				const auto &frame = layerFrames[i][idxs[i]];
				idxs[i] = (idxs[i] + 1) % layerFrames[i].size();
				auto msg = rtc::make_message(frame.begin(), frame.end(),
				                             std::make_shared<rtc::FrameInfo>(tss[i]));
				rtc::message_vector msgs{msg};
				packetizers[i]->outgoing(msgs, noopSend);
				for (const auto &pkt : msgs) {
					try {
						at->track->send(pkt->data(), pkt->size());
						std::lock_guard lock(mMu);
						mRtpSent[at->kind].packets++;
						mRtpSent[at->kind].bytes += pkt->size();
					} catch (const std::exception &) {
						if (at->stop.load() || at->track->isClosed())
							return;
					}
				}
				tss[i] += 3000;
			}
			std::this_thread::sleep_for(std::chrono::milliseconds(33));
		}
	}

	void materializePendingForOffer() {
		std::vector<PendingTrack> pts;
		std::vector<PendingTransceiver> ptrs;
		{
			std::lock_guard lock(mMu);
			pts.swap(mPendingTracks);
			ptrs.swap(mPendingTransceivers);
		}

		for (const auto &pt : pts) {
			std::string mid = "m" + std::to_string(mNextMid++);
			int payloadType = defaultPtForCodec(pt.codec);
			uint32_t clockRate = (pt.kind == "audio") ? 48000 : 90000;

			std::shared_ptr<rtc::Track> track;
			auto at = std::make_shared<ActiveTrack>();
			at->kind = pt.kind;
			at->codec = toLower(pt.codec);
			at->mid = mid;

			if (pt.kind == "audio") {
				rtc::Description::Audio media(mid, rtc::Description::Direction::SendRecv);
				media.addOpusCodec(payloadType);
				uint32_t ssrc = nextSsrc();
				media.addSSRC(ssrc, "ldc-audio");
				track = mPc->addTrack(media);

				auto rtpCfg = std::make_shared<rtc::RtpPacketizationConfig>(
				    ssrc, "ldc-audio", static_cast<uint8_t>(payloadType), clockRate);
				at->rtpConfig = rtpCfg;
				at->track = track;

				auto pktz = makePacketizer(pt.codec, rtpCfg);
				auto sr = std::make_shared<rtc::RtcpSrReporter>(rtpCfg);
				auto fb = std::make_shared<FeedbackSender>(ssrc);
				auto recvSess = std::make_shared<SafeRtcpReceivingSession>(ssrc);
				auto nack = std::make_shared<rtc::RtcpNackResponder>();
				pktz->addToChain(sr);
				pktz->addToChain(fb);
				pktz->addToChain(recvSess);
				pktz->addToChain(nack);
				track->setMediaHandler(pktz);
				pktz->mediaChain(track->description());
			} else if (!pt.simulcast.empty()) {
				rtc::Description::Video media(mid, rtc::Description::Direction::SendOnly);
				media.addVP8Codec(payloadType);
				media.addRtxCodec(payloadType + 1, payloadType, 90000);
				if (auto *rm = media.rtpMap(payloadType)) {
					rm->addFeedback("nack");
					rm->addFeedback("nack pli");
					rm->addFeedback("ccm fir");
				}
				if (pt.ridExtensions) {
					media.addAttribute("msid:ldc-stream ldc-video");
					media.addExtMap(rtc::Description::Entry::ExtMap(
					    1, "urn:ietf:params:rtp-hdrext:sdes:mid"));
					media.addExtMap(rtc::Description::Entry::ExtMap(
					    2, "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id"));
				}
				at->simulcast = true;
				at->ridExtensions = pt.ridExtensions;
				at->rids = pt.simulcast;
				for (const auto &rid : pt.simulcast) {
					uint32_t ssrc = nextSsrc();
					media.addRid(rid);
					if (!pt.ridExtensions) {
						uint32_t rtxSsrc = nextSsrc();
						media.addSSRC(ssrc, "ldc-sim-" + rid);
						media.addRtxSSRC(ssrc, rtxSsrc, "ldc-sim-" + rid);
					}
					auto cfg = std::make_shared<rtc::RtpPacketizationConfig>(
					    ssrc, "ldc-sim-" + rid, static_cast<uint8_t>(payloadType), 90000);
					at->simConfigs.push_back(cfg);
				}
				track = mPc->addTrack(media);
				at->track = track;
			} else {
				rtc::Description::Video media(mid, rtc::Description::Direction::SendRecv);
				auto c = toLower(pt.codec);
				if (c == "vp8")
					media.addVP8Codec(payloadType);
				else if (c == "vp9")
					media.addVP9Codec(payloadType, "profile-id=0");
				else if (c == "h264")
					media.addH264Codec(payloadType);
				else
					throw Failure("unsupported video codec: " + pt.codec);

				media.addRtxCodec(payloadType + 1, payloadType, 90000);
				if (auto *rm = media.rtpMap(payloadType)) {
					rm->addFeedback("nack");
					rm->addFeedback("nack pli");
					rm->addFeedback("ccm fir");
				}
				uint32_t ssrc = nextSsrc();
				uint32_t rtxSsrc = nextSsrc();
				media.addSSRC(ssrc, "ldc-video");
				media.addRtxSSRC(ssrc, rtxSsrc, "ldc-video");
				track = mPc->addTrack(media);

				auto rtpCfg = std::make_shared<rtc::RtpPacketizationConfig>(
				    ssrc, "ldc-video", static_cast<uint8_t>(payloadType), clockRate);
				at->rtpConfig = rtpCfg;
				at->track = track;

				auto pktz = makePacketizer(pt.codec, rtpCfg);
				auto sr = std::make_shared<rtc::RtcpSrReporter>(rtpCfg);
				auto fb = std::make_shared<FeedbackSender>(ssrc);
				auto recvSess = std::make_shared<SafeRtcpReceivingSession>(ssrc);
				auto nack = std::make_shared<rtc::RtcpNackResponder>(1024);
				pktz->addToChain(sr);
				pktz->addToChain(fb);
				pktz->addToChain(recvSess);
				pktz->addToChain(nack);
				track->setMediaHandler(pktz);
				pktz->mediaChain(track->description());
			}

			attachIncomingRtpCounter(at);
			{
				std::lock_guard lock(mMu);
				mActiveTracks.push_back(at);
			}
			startSenderThread(at);
		}

		for (const auto &tr : ptrs) {
			std::string mid = "m" + std::to_string(mNextMid++);
			auto dir = rtc::Description::Direction::RecvOnly;
			if (tr.direction == "sendonly")
				dir = rtc::Description::Direction::SendOnly;
			else if (tr.direction == "sendrecv")
				dir = rtc::Description::Direction::SendRecv;
			else if (tr.direction == "inactive")
				dir = rtc::Description::Direction::Inactive;

			if (tr.kind == "audio") {
				rtc::Description::Audio media(mid, dir);
				media.addOpusCodec(111);
				auto track = mPc->addTrack(media);
				auto at = std::make_shared<ActiveTrack>();
				at->kind = "audio";
				at->codec = "opus";
				at->mid = mid;
				at->track = track;
				auto recvSess = std::make_shared<SafeRtcpReceivingSession>(nextSsrc());
				track->setMediaHandler(recvSess);
				attachIncomingRtpCounter(at);
				std::lock_guard lock(mMu);
				mActiveTracks.push_back(at);
			} else {
				rtc::Description::Video media(mid, dir);
				media.addVP8Codec(96);
				auto track = mPc->addTrack(media);
				auto at = std::make_shared<ActiveTrack>();
				at->kind = "video";
				at->codec = "vp8";
				at->mid = mid;
				at->track = track;
				auto recvSess = std::make_shared<SafeRtcpReceivingSession>(nextSsrc());
				track->setMediaHandler(recvSess);
				attachIncomingRtpCounter(at);
				std::lock_guard lock(mMu);
				mActiveTracks.push_back(at);
			}
		}
	}

	// Called synchronously inside setRemoteDescription when Rust offers a new media m-line.
	void onRemoteTrack(std::shared_ptr<rtc::Track> track) {
		auto desc = track->description();
		std::string kind = toLower(desc.type());
		std::cerr << "[peer] onRemoteTrack kind=" << kind << " mid=" << desc.mid() << "\n";

		std::optional<PendingTrack> matched;
		{
			std::lock_guard lock(mMu);
			for (auto it = mPendingTracks.begin(); it != mPendingTracks.end(); ++it) {
				if (it->kind == kind) {
					matched = *it;
					mPendingTracks.erase(it);
					break;
				}
			}
		}

		auto at = std::make_shared<ActiveTrack>();
		at->kind = kind;
		at->mid = desc.mid();
		at->track = track;

		if (matched) {
			std::string wantCodec = toLower(matched->codec);
			at->codec = wantCodec;
			// Find the payload type offered by Rust for wantCodec.
			int chosenPt = -1;
			for (int pt : desc.payloadTypes()) {
				if (auto *rm = desc.rtpMap(pt)) {
					if (toLower(rm->format) == wantCodec) {
						chosenPt = pt;
						break;
					}
				}
			}
			if (chosenPt < 0 && !desc.payloadTypes().empty())
				chosenPt = desc.payloadTypes().front();

			// Keep only the chosen codec + its RTX (if offered) so the negotiated codec is unambiguous.
			auto rtxPt = desc.getRtxPayloadType(chosenPt);
			std::vector<int> toRemove;
			for (int pt : desc.payloadTypes()) {
				if (pt != chosenPt && (!rtxPt || pt != *rtxPt))
					toRemove.push_back(pt);
			}
			for (int pt : toRemove)
				desc.removeRtpMap(pt);

			desc.setDirection(rtc::Description::Direction::SendRecv);
			uint32_t ssrc = nextSsrc();
			desc.clearSSRCs();
			desc.addSSRC(ssrc, "ldc-" + kind);
			if (rtxPt) {
				uint32_t rtxSsrc = nextSsrc();
				desc.addRtxSSRC(ssrc, rtxSsrc, "ldc-" + kind);
			}
			track->setDescription(desc);

			uint32_t clockRate = (kind == "audio") ? 48000 : 90000;
			auto rtpCfg = std::make_shared<rtc::RtpPacketizationConfig>(
			    ssrc, "ldc-" + kind, static_cast<uint8_t>(chosenPt), clockRate);
			at->rtpConfig = rtpCfg;

			auto pktz = makePacketizer(wantCodec, rtpCfg);
			auto sr = std::make_shared<rtc::RtcpSrReporter>(rtpCfg);
			auto fb = std::make_shared<FeedbackSender>(ssrc);
			auto recvSess = std::make_shared<SafeRtcpReceivingSession>(ssrc);
			auto nack = std::make_shared<rtc::RtcpNackResponder>(1024);
			pktz->addToChain(sr);
			pktz->addToChain(fb);
			pktz->addToChain(recvSess);
			pktz->addToChain(nack);
			track->setMediaHandler(pktz);
			pktz->mediaChain(track->description());

			attachIncomingRtpCounter(at);
			{
				std::lock_guard lock(mMu);
				mActiveTracks.push_back(at);
			}
			startSenderThread(at);
		} else {
			// Receive-only track.
			if (!desc.payloadTypes().empty()) {
				if (auto *rm = desc.rtpMap(desc.payloadTypes().front()))
					at->codec = toLower(rm->format);
			}
			uint32_t localSsrc = nextSsrc();
			auto fb = std::make_shared<FeedbackSender>(localSsrc);
			auto recvSess = std::make_shared<SafeRtcpReceivingSession>(localSsrc);
			fb->addToChain(recvSess);
			track->setMediaHandler(fb);
			fb->mediaChain(track->description());
			attachIncomingRtpCounter(at);
			std::lock_guard lock(mMu);
			mActiveTracks.push_back(at);
		}
	}

	// ---- Signalling ----

	void wsSend(json m) {
		std::string typ = m.value("type", std::string(""));
		if ((typ == "offer" || typ == "request-offer") && !mScenarioSent) {
			m["scenario"] = mPlan.value("scenario", json::object());
			mScenarioSent = true;
		}
		mWs->send(m.dump());
	}

	void recordDesc(const std::string &dir, const std::string &typ, const std::string &sdp) {
		std::lock_guard lock(mMu);
		mRes["descriptions"].push_back(json::array({dir, typ, sdp}));
	}

	void flushCandidates() {
		if (!mTrickle) {
			std::lock_guard lock(mMu);
			mHeldCands.clear();
			return;
		}
		std::vector<std::pair<std::string, std::string>> toSend;
		std::string ufrag;
		{
			std::lock_guard lock(mMu);
			if (mLastSentSdp.empty())
				return;
			ufrag = ufragOf(mLastSentSdp);
			toSend.swap(mHeldCands);
		}
		for (const auto &[line, mid] : toSend) {
			json c = {{"candidate", line}, {"sdpMid", mid}, {"sdpMLineIndex", 0}};
			if (!ufrag.empty())
				c["usernameFragment"] = ufrag;
			wsSend(json{{"type", "candidate"}, {"candidate", c}});
			std::lock_guard lock(mMu);
			mTrickled++;
		}
	}

	void sendDescription(const std::string &typ, const std::string &sdp) {
		recordDesc("sent", typ, sdp);
		wsSend(json{{"type", typ}, {"sdp", sdp}});
		{
			std::lock_guard lock(mMu);
			mLastSentSdp = sdp;
			if (typ == "answer")
				mAnswersSent++;
		}
		flushCandidates();
	}

	void handleMessage(const json &m) {
		std::string t = m.value("type", std::string(""));
		if (t == "answer") {
			std::string sdp = m.at("sdp").get<std::string>();
			recordDesc("received", "answer", sdp);
			mPc->setRemoteDescription(rtc::Description(sdp, rtc::Description::Type::Answer));
			std::lock_guard lock(mMu);
			mAnswersGot++;
			mLastRemoteSdp = sdp;
		} else if (t == "offer") {
			std::string sdp = m.at("sdp").get<std::string>();
			{
				std::lock_guard lock(mMu);
				mRemoteOffers++;
			}
			if (mImpolite && mPc->signalingState() != rtc::PeerConnection::SignalingState::Stable) {
				{
					std::lock_guard lock(mMu);
					mIgnoredOffers++;
				}
				recordDesc("ignored", "offer", sdp);
				return;
			}
			if (mMungeRemote == "strip-bundle")
				sdp = stripBundle(sdp);
			mMungeRemote.clear();
			recordDesc("received", "offer", sdp);
			mPc->setRemoteDescription(rtc::Description(sdp, rtc::Description::Type::Offer));
			{
				std::lock_guard lock(mMu);
				mLastRemoteSdp = sdp;
			}
			mPc->setLocalDescription(rtc::Description::Type::Answer);
			if (!mTrickle) {
				waitGatheringComplete();
			}
			auto ld = mPc->localDescription();
			if (!ld)
				throw Failure("no local description after setLocalDescription(Answer)");
			std::string answerSdp = ld->generateSdp();
			recordDesc("local", "answer", answerSdp);
			sendDescription("answer", answerSdp);
		} else if (t == "candidate") {
			if (m.contains("candidate") && m["candidate"].is_object()) {
				const auto &c = m["candidate"];
				std::string line = (c.contains("candidate") && c["candidate"].is_string())
				                       ? c["candidate"].get<std::string>()
				                       : "";
				std::string mid = (c.contains("sdpMid") && c["sdpMid"].is_string())
				                      ? c["sdpMid"].get<std::string>()
				                      : "";
				if (!line.empty()) {
					try {
						mPc->addRemoteCandidate(rtc::Candidate(line, mid));
					} catch (const std::exception &e) {
						std::cerr << "[peer] addRemoteCandidate warning: " << e.what() << "\n";
					}
				}
			}
		} else if (t == "report") {
			std::lock_guard lock(mMu);
			mRes["rust"] = m;
			mReports++;
		} else if (t == "error") {
			std::lock_guard lock(mMu);
			mRes["rustErrors"].push_back(m.value("error", std::string("unknown")));
		}
	}

	template <typename Pred>
	void pump(Clock::time_point until, const std::string &what, Pred cond) {
		until = std::min(until, mDeadline);
		while (true) {
			flushCandidates();
			uint64_t seqBefore;
			{
				std::lock_guard lock(mMu);
				seqBefore = mWakeSeq;
			}
			if (cond())
				return;
			if (Clock::now() >= until)
				throw Failure("timed out waiting for " + what);

			json msg;
			bool hasMsg = false;
			bool closed = false;
			{
				std::unique_lock lock(mMu);
				mCv.wait_for(lock, std::chrono::milliseconds(50), [&]() {
					return !mInbox.empty() || !mHeldCands.empty() || mWsClosed ||
					       mWakeSeq != seqBefore;
				});
				if (!mInbox.empty()) {
					msg = std::move(mInbox.front());
					mInbox.pop_front();
					hasMsg = true;
				} else if (mWsClosed) {
					closed = true;
				}
			}
			if (hasMsg) {
				handleMessage(msg);
			} else if (closed) {
				if (cond())
					return;
				throw Failure("signalling connection closed while waiting for " + what);
			}
		}
	}

	void waitMs(int ms) {
		auto until = Clock::now() + std::chrono::milliseconds(ms);
		try {
			pump(until, "wait", []() { return false; });
		} catch (const Failure &e) {
			if (std::string(e.what()).rfind("timed out", 0) != 0)
				throw;
		}
	}

	void waitGatheringComplete() {
		pump(Clock::now() + std::chrono::seconds(15), "ICE gathering complete", [this]() {
			return mPc->gatheringState() == rtc::PeerConnection::GatheringState::Complete;
		});
	}

	void requestReport() {
		int n0;
		{
			std::lock_guard lock(mMu);
			n0 = mReports;
		}
		wsSend(json{{"type", "report"}});
		pump(Clock::now() + std::chrono::seconds(5), "Rust's report", [this, n0]() {
			std::lock_guard lock(mMu);
			return mReports > n0;
		});
	}

	int rustRtpCount(const std::string &kind) {
		std::lock_guard lock(mMu);
		if (!mRes["rust"].is_object() || !mRes["rust"].contains("rtp") ||
		    !mRes["rust"]["rtp"].is_object())
			return 0;
		int total = 0;
		std::string prefix = kind + ":";
		for (const auto &[k, v] : mRes["rust"]["rtp"].items()) {
			if (k.rfind(prefix, 0) == 0 && v.is_number())
				total += v.get<int>();
		}
		return total;
	}

	int rtpInCount(const std::string &kind) {
		std::lock_guard lock(mMu);
		auto it = mRtpIn.find(kind);
		return it != mRtpIn.end() ? it->second.packets : 0;
	}

	json sendControlEvent(const json &ev) {
		std::cout << ev.dump() << std::endl;
		std::string line;
		if (!std::getline(std::cin, line))
			throw Failure("EOF waiting for runner control reply");
		auto reply = json::parse(line);
		if (!reply.value("ok", false))
			throw Failure("runner refused " + ev.value("event", std::string("")) + ": " +
			              reply.value("error", std::string("")));
		return reply;
	}

	// ---- step execution ----

	json executeStep(const json &st) {
		std::string op = st.at("op").get<std::string>();
		json extra = json::object();

		if (op == "dc") {
			std::string label = st.at("label").get<std::string>();
			rtc::DataChannelInit init;
			init.reliability.unordered = !st.value("ordered", true);
			if (st.contains("maxRetransmits") && !st["maxRetransmits"].is_null())
				init.reliability.maxRetransmits = st["maxRetransmits"].get<unsigned int>();
			if (st.contains("maxPacketLifeTime") && !st["maxPacketLifeTime"].is_null())
				init.reliability.maxPacketLifeTime =
				    std::chrono::milliseconds(st["maxPacketLifeTime"].get<int>());
			if (st.contains("negotiated") && !st["negotiated"].is_null()) {
				init.negotiated = true;
				init.id = st["negotiated"].get<uint16_t>();
			}
			auto dc = mPc->createDataChannel(label, init);
			{
				std::lock_guard lock(mMu);
				mDcs[label] = dc;
				mLocalLabels.insert(label);
			}
			watchDataChannel(dc, false);
		} else if (op == "track") {
			PendingTrack pt;
			pt.kind = st.at("kind").get<std::string>();
			pt.codec = toLower(st.at("codec").get<std::string>());
			if (st.contains("simulcast") && st["simulcast"].is_array()) {
				for (const auto &r : st["simulcast"])
					pt.simulcast.push_back(r.get<std::string>());
			}
			pt.ridExtensions = st.value("ridExtensions", true);
			std::lock_guard lock(mMu);
			mPendingTracks.push_back(std::move(pt));
		} else if (op == "transceiver") {
			PendingTransceiver tr;
			tr.kind = st.at("kind").get<std::string>();
			tr.direction = st.value("direction", std::string("recvonly"));
			std::lock_guard lock(mMu);
			mPendingTransceivers.push_back(std::move(tr));
		} else if (op == "remove-track") {
			std::string kind = st.at("kind").get<std::string>();
			std::shared_ptr<ActiveTrack> target;
			{
				std::lock_guard lock(mMu);
				for (auto &t : mActiveTracks) {
					if (t->kind == kind && !t->stop.load()) {
						target = t;
						break;
					}
				}
			}
			if (target) {
				target->stop.store(true);
				if (target->senderThread.joinable())
					target->senderThread.join();
				auto desc = target->track->description();
				desc.setDirection(rtc::Description::Direction::RecvOnly);
				target->track->setDescription(desc);
			}
		} else if (op == "offer") {
			if (st.value("iceRestart", false)) {
				throw NotApplicable(
				    "libdatachannel's ICE agent (libjuice) does not support ICE restart",
				    "libdatachannel v0.25.0 deps/libjuice/src/agent.c agent_set_remote_description");
			}
			materializePendingForOffer();
			mPc->setLocalDescription(rtc::Description::Type::Offer);
			if (!mTrickle) {
				waitGatheringComplete();
			}
			auto ld = mPc->localDescription();
			if (!ld)
				throw Failure("no local description after setLocalDescription(Offer)");
			std::string localSdp = ld->generateSdp();
			recordDesc("local", "offer", localSdp);
			std::string wireSdp =
			    st.value("munge", std::string("")) == "strip-bundle" ? stripBundle(localSdp)
			                                                         : localSdp;
			int gotBefore;
			{
				std::lock_guard lock(mMu);
				gotBefore = mAnswersGot;
			}
			sendDescription("offer", wireSdp);
			int ms = st.value("ms", 15000);
			pump(Clock::now() + std::chrono::milliseconds(ms), "the answer", [this, gotBefore]() {
				std::lock_guard lock(mMu);
				return mAnswersGot > gotBefore &&
				       mPc->signalingState() == rtc::PeerConnection::SignalingState::Stable;
			});
		} else if (op == "request-offer") {
			if (st.value("iceRestart", false)) {
				throw NotApplicable(
				    "libdatachannel's ICE agent (libjuice) does not support ICE restart",
				    "libdatachannel v0.25.0 deps/libjuice/src/agent.c agent_set_remote_description");
			}
			json m = {{"type", "request-offer"}};
			if (st.contains("tracks") && st["tracks"].is_array())
				m["tracks"] = st["tracks"];
			mMungeRemote = st.value("munge", std::string(""));
			int before;
			{
				std::lock_guard lock(mMu);
				before = mAnswersSent;
			}
			wsSend(m);
			int ms = st.value("ms", 15000);
			pump(Clock::now() + std::chrono::milliseconds(ms), "Rust's offer, answered",
			     [this, before]() {
				     std::lock_guard lock(mMu);
				     return mAnswersSent > before &&
				            mPc->signalingState() == rtc::PeerConnection::SignalingState::Stable;
			     });
		} else if (op == "connected") {
			int ms = st.value("ms", 30000);
			pump(Clock::now() + std::chrono::milliseconds(ms), "the connection", [this]() {
				auto s = mPc->state();
				if (s == rtc::PeerConnection::State::Failed)
					throw Failure("connection failed");
				return s == rtc::PeerConnection::State::Connected;
			});
		} else if (op == "echo") {
			std::string label = st.at("label").get<std::string>();
			int count = st.value("count", 1);
			int size = st.value("size", 0);
			int ms = st.value("ms", 20000);
			auto until = Clock::now() + std::chrono::milliseconds(ms);

			std::shared_ptr<rtc::DataChannel> dc;
			pump(until, "channel " + label + " to open", [&]() {
				std::lock_guard lock(mMu);
				auto it = mDcs.find(label);
				if (it != mDcs.end() && it->second && it->second->isOpen()) {
					dc = it->second;
					return true;
				}
				return false;
			});

			size_t base = 0;
			{
				std::lock_guard lock(mMu);
				if (mDcEcho.count(label))
					base = mDcEcho[label]["got"].size();
			}

			bool tcpMode = mCfg.value("tcp", false);
			for (int i = 0; i < count; ++i) {
				if (size > 0) {
					rtc::binary buf(size, static_cast<std::byte>(i % 251));
					uint32_t be = htonl(static_cast<uint32_t>(i));
					std::memcpy(buf.data(), &be, 4);
					dc->send(std::move(buf));
				} else {
					dc->send("msg-" + std::to_string(i));
				}
				size_t limit = tcpMode ? 0u : (64u << 10);
				while (dc->bufferedAmount() > limit) {
					waitMs(5);
				}
				if (tcpMode && size > 0) {
					// Pace large messages over libjuice ICE-TCP so its single-slot pending
					// TCP write context (deps/libjuice/src/conn_poll.c:625) drains cleanly.
					pump(until, "echo " + std::to_string(i) + " on " + label, [&]() {
						std::lock_guard lock(mMu);
						return mDcEcho.count(label) &&
						       mDcEcho[label]["got"].size() - base > static_cast<size_t>(i);
					});
				}
			}

			pump(until, std::to_string(count) + " echoed messages on " + label, [&]() {
				std::lock_guard lock(mMu);
				if (!mDcEcho.count(label))
					return false;
				return mDcEcho[label]["got"].size() - base >= static_cast<size_t>(count);
			});
		} else if (op == "await-channel") {
			std::string label = st.at("label").get<std::string>();
			int ms = st.value("ms", 15000);
			pump(Clock::now() + std::chrono::milliseconds(ms),
			     "channel " + label + " and its first message", [this, &label]() {
				     std::lock_guard lock(mMu);
				     return mRemoteChannels.count(label) > 0;
			     });
		} else if (op == "await-rtp") {
			std::string kind = st.at("kind").get<std::string>();
			int want = st.value("packets", 0);
			if (st.contains("more") && !st["more"].is_null())
				want = rtpInCount(kind) + st["more"].get<int>();
			int ms = st.value("ms", 20000);
			auto until = Clock::now() + std::chrono::milliseconds(ms);
			while (rtpInCount(kind) < want) {
				if (Clock::now() >= until) {
					throw Failure(std::to_string(rtpInCount(kind)) + " of " +
					              std::to_string(want) + " " + kind + " packets from Rust");
				}
				waitMs(150);
			}
		} else if (op == "await-rust-rtp") {
			std::string kind = st.at("kind").get<std::string>();
			int want = st.value("packets", 0);
			int ms = st.value("ms", 20000);
			auto until = Clock::now() + std::chrono::milliseconds(ms);
			while (rustRtpCount(kind) < want) {
				if (Clock::now() >= until) {
					throw Failure("Rust has " + std::to_string(rustRtpCount(kind)) + " of " +
					              std::to_string(want) + " " + kind + " packets");
				}
				requestReport();
				waitMs(250);
			}
		} else if (op == "rtcp") {
			std::vector<rtc::SSRC> ssrcs;
			std::shared_ptr<rtc::Track> videoTrack;
			{
				std::lock_guard lock(mMu);
				ssrcs = mRemoteVideoSsrcs;
				for (const auto &t : mActiveTracks) {
					if (t->kind == "video") {
						videoTrack = t->track;
						break;
					}
				}
			}
			if (ssrcs.empty() || !videoTrack)
				throw Failure("no video from Rust to send feedback about");

			auto types = st.value("types", std::vector<std::string>{});
			for (int round = 0; round < 3; ++round) {
				for (const auto &typ : types) {
					if (typ == "pli") {
						if (videoTrack->requestKeyframe(ssrcs, false)) {
							std::lock_guard lock(mMu);
							mRtcpSent["pli"] += int(ssrcs.size());
						}
					} else if (typ == "fir") {
						if (videoTrack->requestKeyframe(ssrcs, true)) {
							std::lock_guard lock(mMu);
							mRtcpSent["fir"] += int(ssrcs.size());
						}
					}
				}
				waitMs(200);
			}
		} else if (op == "impair") {
			std::string remoteSdp;
			{
				std::lock_guard lock(mMu);
				remoteSdp = mLastRemoteSdp;
			}
			int port = rustUdpHostPort(remoteSdp);
			sendControlEvent(json{{"event", "impair"},
			                      {"direction", st.value("direction", std::string(""))},
			                      {"rustPort", port}});
			try {
				waitMs(st.value("ms", 10000));
			} catch (...) {
				try {
					sendControlEvent(json{{"event", "unimpair"}});
				} catch (...) {
				}
				throw;
			}
			sendControlEvent(json{{"event", "unimpair"}});
		} else if (op == "rollback") {
			materializePendingForOffer();
			mPc->setLocalDescription(rtc::Description::Type::Offer);
			if (auto ld = mPc->localDescription())
				recordDesc("local", "offer", ld->generateSdp());
			mPc->setLocalDescription(rtc::Description::Type::Rollback);
			extra["signalingState"] = signalingStateToString(mPc->signalingState());
		} else if (op == "glare") {
			mImpolite = true;
			materializePendingForOffer();
			mPc->setLocalDescription(rtc::Description::Type::Offer);
			if (!mTrickle)
				waitGatheringComplete();
			auto ld = mPc->localDescription();
			if (!ld)
				throw Failure("no local description during glare");
			std::string localSdp = ld->generateSdp();
			recordDesc("local", "offer", localSdp);
			wsSend(json{{"type", "request-offer"}});
			int gotBefore;
			{
				std::lock_guard lock(mMu);
				gotBefore = mAnswersGot;
			}
			sendDescription("offer", localSdp);
			int ms = st.value("ms", 20000);
			pump(Clock::now() + std::chrono::milliseconds(ms), "the answer to our colliding offer",
			     [this, gotBefore]() {
				     std::lock_guard lock(mMu);
				     return mAnswersGot > gotBefore &&
				            mPc->signalingState() == rtc::PeerConnection::SignalingState::Stable;
			     });
		} else if (op == "wait") {
			waitMs(st.value("ms", 1000));
		} else if (op == "report") {
			requestReport();
		} else {
			throw Failure("unknown step: " + op);
		}
		return extra;
	}

	// ---- collect result ----

	void collect() {
		if (!mPc)
			return;
		mRes["connectionState"] = stateToString(mPc->state());

		rtc::Candidate localCand, remoteCand;
		if (mPc->getSelectedCandidatePair(&localCand, &remoteCand)) {
			auto lType = candidateTypeToString(localCand.type());
			auto lProto = transportToProtocol(localCand.transportType());
			json localJson = {
			    {"candidateType", lType},
			    {"protocol", lProto},
			    {"address", localCand.address().value_or("")},
			    {"port", localCand.port().value_or(0)},
			    {"relayProtocol", lType == "relay" ? json("udp") : json(nullptr)},
			};
			json remoteJson = {
			    {"candidateType", candidateTypeToString(remoteCand.type())},
			    {"protocol", transportToProtocol(remoteCand.transportType())},
			    {"address", remoteCand.address().value_or("")},
			    {"port", remoteCand.port().value_or(0)},
			};
			mRes["selectedPair"] = json{{"local", localJson}, {"remote", remoteJson}};
		}

		if (auto ld = mPc->localDescription(); ld && ld->hasApplication()) {
			mRes["sctp"] = json{{"maxMessageSize", mPc->remoteMaxMessageSize()}};
		}

		{
			std::lock_guard lock(mMu);
			mRes["datachannels"] = mDcEcho;
			mRes["remoteChannels"] = mRemoteChannels;
			for (const auto &[kind, cnt] : mRtpIn) {
				mRes["rtp"][kind] =
				    json{{"packets", cnt.packets}, {"bytes", cnt.bytes}, {"codec", cnt.codec}};
			}
			for (const auto &[kind, cnt] : mRtpSent) {
				mRes["rtpSent"][kind] = json{{"packets", cnt.packets}, {"bytes", cnt.bytes}};
			}
			json covArr = json::array();
			for (const auto &[ssrc, cov] : mCoverage)
				covArr.push_back(cov.report(ssrc, 50));
			mRes["coverage"] = covArr;
			mRes["rtcpSent"] = mRtcpSent;
			mRes["localCandidates"] = mLocalCandidates;
			mRes["trickled"] = mTrickled;
			mRes["remoteOffers"] = mRemoteOffers;
			mRes["ignoredOffers"] = mIgnoredOffers;
		}
		{
			std::lock_guard lock(mRtcpCounters->mu);
			mRes["rtcp"] = mRtcpCounters->in;
			mRes["reportBlocks"] = mRtcpCounters->reportBlocks;
		}
	}

	struct RtpCount {
		int packets = 0;
		size_t bytes = 0;
		std::string codec;
	};

	json mPlan;
	json mCfg;
	std::string mMediaDir;
	Clock::time_point mDeadline;
	json mRes;

	std::shared_ptr<rtc::PeerConnection> mPc;
	std::shared_ptr<rtc::WebSocket> mWs;
	std::shared_ptr<RtcpCounters> mRtcpCounters;

	std::mutex mMu;
	std::condition_variable mCv;
	uint64_t mWakeSeq = 0;
	bool mWsOpen = false;
	bool mWsClosed = false;
	std::string mWsError;
	std::deque<json> mInbox;

	bool mTrickle = true;
	bool mScenarioSent = false;
	bool mImpolite = false;
	std::string mMungeRemote;
	std::string mLastSentSdp;
	std::string mLastRemoteSdp;

	rtc::PeerConnection::State mConnState = rtc::PeerConnection::State::New;
	rtc::PeerConnection::GatheringState mGatherState = rtc::PeerConnection::GatheringState::New;
	rtc::PeerConnection::SignalingState mSigState = rtc::PeerConnection::SignalingState::Stable;

	std::vector<std::string> mLocalCandidates;
	std::vector<std::pair<std::string, std::string>> mHeldCands;
	int mTrickled = 0;
	int mAnswersGot = 0;
	int mAnswersSent = 0;
	int mReports = 0;
	int mRemoteOffers = 0;
	int mIgnoredOffers = 0;

	std::map<std::string, std::shared_ptr<rtc::DataChannel>> mDcs;
	std::set<std::string> mLocalLabels;
	std::map<std::string, json> mDcEcho;
	std::map<std::string, std::string> mRemoteChannels;

	std::vector<PendingTrack> mPendingTracks;
	std::vector<PendingTransceiver> mPendingTransceivers;
	std::vector<std::shared_ptr<ActiveTrack>> mActiveTracks;
	std::map<std::string, RtpCount> mRtpIn;
	std::map<std::string, RtpCount> mRtpSent;
	std::vector<rtc::SSRC> mRemoteVideoSsrcs;
	std::map<uint32_t, Coverage> mCoverage;
	std::map<std::string, int> mRtcpSent;
	int mNextMid = 0;
	uint32_t mSsrcCounter = 0x10203040;
};

} // namespace

int main(int argc, char **argv) {
	if (argc < 2) {
		std::cerr << "usage: libdatachannel-peer <plan.json>\n";
		return 2;
	}
	std::ifstream f(argv[1]);
	if (!f) {
		std::cerr << "failed to open plan file: " << argv[1] << "\n";
		return 2;
	}
	json plan;
	try {
		f >> plan;
	} catch (const std::exception &e) {
		std::cerr << "failed to parse plan JSON: " << e.what() << "\n";
		return 2;
	}

	Peer peer(std::move(plan));
	try {
		peer.run();
		peer.finish(nullptr, nullptr);
	} catch (const NotApplicable &na) {
		peer.finish(nullptr, &na);
	} catch (const std::exception &e) {
		std::string msg = e.what();
		std::cerr << "[peer] run failed: " << msg << "\n";
		peer.finish(&msg, nullptr);
	}
	return 0;
}
