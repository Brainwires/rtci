/*
 * C++17 RAII wrapper + two-peer UDP loopback DataChannel echo example using rtci-c (rtci.h).
 */

#include "rtci.h"

#include <arpa/inet.h>
#include <cerrno>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <fcntl.h>
#include <iostream>
#include <memory>
#include <netinet/in.h>
#include <optional>
#include <poll.h>
#include <stdexcept>
#include <string>
#include <sys/socket.h>
#include <unistd.h>
#include <vector>

namespace rtci_cpp {

inline uint64_t monotonic_us() {
    auto now = std::chrono::steady_clock::now().time_since_epoch();
    return static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::microseconds>(now).count());
}

inline void check(RtciStatus status, const char *op) {
    if (status != RTCI_OK) {
        throw std::runtime_error(std::string(op) + " failed: " + rtci_last_error());
    }
}

struct EventGuard {
    RtciEvent raw{};
    EventGuard() = default;
    ~EventGuard() { rtci_event_free_payload(&raw); }
    EventGuard(const EventGuard &) = delete;
    EventGuard &operator=(const EventGuard &) = delete;
};

class Config {
public:
    Config() : ptr_(rtci_config_new(), &rtci_config_free) {
        if (!ptr_) {
            throw std::runtime_error("rtci_config_new returned null");
        }
    }

    const RtciConfig *raw() const noexcept { return ptr_.get(); }

private:
    std::unique_ptr<RtciConfig, decltype(&rtci_config_free)> ptr_;
};

class PeerConnection {
public:
    PeerConnection(const Config &cfg, uint64_t now_us)
        : ptr_(rtci_pc_new(cfg.raw(), now_us), &rtci_pc_free) {
        if (!ptr_) {
            throw std::runtime_error(std::string("rtci_pc_new failed: ") + rtci_last_error());
        }
    }

    uint64_t create_data_channel(const std::string &label, bool ordered = true,
                                 int32_t max_retransmits = -1) {
        uint64_t id = 0;
        check(rtci_pc_create_data_channel(ptr_.get(), label.c_str(), ordered, max_retransmits, &id),
              "rtci_pc_create_data_channel");
        return id;
    }

    void add_local_host_candidate(const std::string &ip, uint16_t port) {
        check(rtci_pc_add_local_host_candidate(ptr_.get(), ip.c_str(), port),
              "rtci_pc_add_local_host_candidate");
    }

    void end_local_candidates() {
        check(rtci_pc_add_local_candidate(ptr_.get(), nullptr, nullptr, -1),
              "rtci_pc_add_local_candidate");
    }

    std::string create_offer() {
        size_t len = 0;
        RtciStatus st = rtci_pc_create_offer(ptr_.get(), nullptr, 0, &len);
        if (st != RTCI_ERR_BUFFER_TOO_SMALL) {
            check(st, "rtci_pc_create_offer(probe)");
        }
        std::string sdp(len, '\0');
        check(rtci_pc_create_offer(ptr_.get(), sdp.data(), len + 1, &len), "rtci_pc_create_offer");
        sdp.resize(len);
        return sdp;
    }

    std::string create_answer() {
        size_t len = 0;
        RtciStatus st = rtci_pc_create_answer(ptr_.get(), nullptr, 0, &len);
        if (st != RTCI_ERR_BUFFER_TOO_SMALL) {
            check(st, "rtci_pc_create_answer(probe)");
        }
        std::string sdp(len, '\0');
        check(rtci_pc_create_answer(ptr_.get(), sdp.data(), len + 1, &len),
              "rtci_pc_create_answer");
        sdp.resize(len);
        return sdp;
    }

    void set_local_description(RtciSdpType type, const std::string &sdp) {
        check(rtci_pc_set_local_description(ptr_.get(), type, sdp.c_str()),
              "rtci_pc_set_local_description");
    }

    void set_remote_description(RtciSdpType type, const std::string &sdp) {
        check(rtci_pc_set_remote_description(ptr_.get(), type, sdp.c_str()),
              "rtci_pc_set_remote_description");
    }

    void send_text(uint64_t dc_id, const std::string &text) {
        check(rtci_pc_send_data(ptr_.get(), dc_id,
                                reinterpret_cast<const uint8_t *>(text.data()), text.size(), true),
              "rtci_pc_send_data(text)");
    }

    void send_bytes(uint64_t dc_id, const uint8_t *data, size_t len, bool is_string) {
        check(rtci_pc_send_data(ptr_.get(), dc_id, data, len, is_string), "rtci_pc_send_data");
    }

    void handle_read(uint64_t now_us, const uint8_t *data, size_t len, const char *src_ip,
                     uint16_t src_port, const char *dst_ip, uint16_t dst_port) {
        check(rtci_pc_handle_read(ptr_.get(), now_us, data, len, src_ip, src_port, dst_ip,
                                  dst_port),
              "rtci_pc_handle_read");
    }

    std::optional<uint64_t> poll_timeout() {
        uint64_t ts = 0;
        RtciStatus st = rtci_pc_poll_timeout(ptr_.get(), &ts);
        if (st == RTCI_ERR_NO_EVENT) {
            return std::nullopt;
        }
        check(st, "rtci_pc_poll_timeout");
        return ts;
    }

    void handle_timeout(uint64_t now_us) {
        check(rtci_pc_handle_timeout(ptr_.get(), now_us), "rtci_pc_handle_timeout");
    }

    bool poll_event(EventGuard &out) {
        rtci_event_free_payload(&out.raw);
        RtciStatus st = rtci_pc_poll_event(ptr_.get(), &out.raw);
        if (st == RTCI_ERR_NO_EVENT) {
            return false;
        }
        check(st, "rtci_pc_poll_event");
        return true;
    }

    void close() { check(rtci_pc_close(ptr_.get()), "rtci_pc_close"); }

    RtciPeerConnection *raw() noexcept { return ptr_.get(); }

private:
    std::unique_ptr<RtciPeerConnection, decltype(&rtci_pc_free)> ptr_;
};

class LoopbackUdpSocket {
public:
    LoopbackUdpSocket() {
        fd_ = ::socket(AF_INET, SOCK_DGRAM, 0);
        if (fd_ < 0) {
            throw std::runtime_error("socket() failed");
        }
        int flags = ::fcntl(fd_, F_GETFL, 0);
        if (flags < 0 || ::fcntl(fd_, F_SETFL, flags | O_NONBLOCK) < 0) {
            ::close(fd_);
            throw std::runtime_error("fcntl(O_NONBLOCK) failed");
        }
        sockaddr_in addr{};
        addr.sin_family = AF_INET;
        addr.sin_port = htons(0);
        if (::inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr) != 1) {
            ::close(fd_);
            throw std::runtime_error("inet_pton failed");
        }
        if (::bind(fd_, reinterpret_cast<sockaddr *>(&addr), sizeof(addr)) != 0) {
            ::close(fd_);
            throw std::runtime_error("bind() failed");
        }
        socklen_t len = sizeof(addr);
        if (::getsockname(fd_, reinterpret_cast<sockaddr *>(&addr), &len) != 0) {
            ::close(fd_);
            throw std::runtime_error("getsockname() failed");
        }
        port_ = ntohs(addr.sin_port);
    }

    ~LoopbackUdpSocket() {
        if (fd_ >= 0) {
            ::close(fd_);
        }
    }

    LoopbackUdpSocket(const LoopbackUdpSocket &) = delete;
    LoopbackUdpSocket &operator=(const LoopbackUdpSocket &) = delete;

    int fd() const noexcept { return fd_; }
    uint16_t port() const noexcept { return port_; }

    void drain_writes(PeerConnection &pc) {
        std::vector<uint8_t> pkt(65536);
        char dst_ip[64];
        for (;;) {
            size_t pkt_len = 0;
            uint16_t dst_port = 0;
            RtciStatus st = rtci_pc_poll_write(pc.raw(), pkt.data(), pkt.size(), &pkt_len, dst_ip,
                                               sizeof(dst_ip), &dst_port);
            if (st == RTCI_ERR_NO_TRANSMIT) {
                break;
            }
            check(st, "rtci_pc_poll_write");

            sockaddr_in dst{};
            dst.sin_family = AF_INET;
            dst.sin_port = htons(dst_port);
            if (::inet_pton(AF_INET, dst_ip, &dst.sin_addr) != 1) {
                throw std::runtime_error(std::string("invalid dst_ip: ") + dst_ip);
            }
            ssize_t n = ::sendto(fd_, pkt.data(), pkt_len, 0,
                                 reinterpret_cast<sockaddr *>(&dst), sizeof(dst));
            if (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK) {
                throw std::runtime_error("sendto() failed");
            }
        }
    }

    void drain_reads(PeerConnection &pc, uint64_t now_us) {
        std::vector<uint8_t> pkt(65536);
        for (;;) {
            sockaddr_in src{};
            socklen_t srclen = sizeof(src);
            ssize_t n = ::recvfrom(fd_, pkt.data(), pkt.size(), 0,
                                   reinterpret_cast<sockaddr *>(&src), &srclen);
            if (n < 0) {
                if (errno == EAGAIN || errno == EWOULDBLOCK) {
                    break;
                }
                throw std::runtime_error("recvfrom() failed");
            }
            char src_ip[INET_ADDRSTRLEN];
            if (!::inet_ntop(AF_INET, &src.sin_addr, src_ip, sizeof(src_ip))) {
                throw std::runtime_error("inet_ntop() failed");
            }
            pc.handle_read(now_us, pkt.data(), static_cast<size_t>(n), src_ip, ntohs(src.sin_port),
                           "127.0.0.1", port_);
        }
    }

private:
    int fd_ = -1;
    uint16_t port_ = 0;
};

} // namespace rtci_cpp

int main() {
    try {
        std::cout << "rtci-c version: " << rtci_version() << "\n";

        rtci_cpp::LoopbackUdpSocket sock_a;
        rtci_cpp::LoopbackUdpSocket sock_b;

        uint64_t start_us = rtci_cpp::monotonic_us();
        rtci_cpp::Config cfg;
        rtci_cpp::PeerConnection pc_a(cfg, start_us);
        rtci_cpp::PeerConnection pc_b(cfg, start_us);

        uint64_t dc_a_id = pc_a.create_data_channel("cpp17-echo");
        pc_a.add_local_host_candidate("127.0.0.1", sock_a.port());
        pc_a.end_local_candidates();

        std::string offer = pc_a.create_offer();
        pc_a.set_local_description(RTCI_SDP_OFFER, offer);
        pc_b.set_remote_description(RTCI_SDP_OFFER, offer);

        pc_b.add_local_host_candidate("127.0.0.1", sock_b.port());
        pc_b.end_local_candidates();

        std::string answer = pc_b.create_answer();
        pc_b.set_local_description(RTCI_SDP_ANSWER, answer);
        pc_a.set_remote_description(RTCI_SDP_ANSWER, answer);

        const std::string expected = "hello from C++17 RAII!";
        bool open = false;
        bool sent = false;
        bool echoed = false;
        uint64_t deadline_us = start_us + 10000000ULL;

        while (!echoed) {
            uint64_t now_us = rtci_cpp::monotonic_us();
            if (now_us > deadline_us) {
                throw std::runtime_error("timed out waiting for C++17 DataChannel echo");
            }

            sock_a.drain_writes(pc_a);
            sock_b.drain_writes(pc_b);

            rtci_cpp::EventGuard ev;
            while (pc_a.poll_event(ev)) {
                if (ev.raw.kind == RTCI_EVENT_DATA_CHANNEL_OPEN) {
                    open = true;
                } else if (ev.raw.kind == RTCI_EVENT_DATA_CHANNEL_MESSAGE && ev.raw.is_string) {
                    std::string got(reinterpret_cast<const char *>(ev.raw.data), ev.raw.len);
                    if (got == expected) {
                        std::cout << "A received echoed message: " << got << "\n";
                        echoed = true;
                    }
                }
            }

            while (pc_b.poll_event(ev)) {
                if (ev.raw.kind == RTCI_EVENT_DATA_CHANNEL_MESSAGE) {
                    pc_b.send_bytes(ev.raw.channel_id, ev.raw.data, ev.raw.len, ev.raw.is_string);
                }
            }

            if (open && !sent) {
                pc_a.send_text(dc_a_id, expected);
                sent = true;
                continue;
            }
            if (echoed) {
                break;
            }

            sock_a.drain_writes(pc_a);
            sock_b.drain_writes(pc_b);

            uint64_t next_us = now_us + 20000ULL;
            if (auto t = pc_a.poll_timeout(); t && *t < next_us) {
                next_us = *t;
            }
            if (auto t = pc_b.poll_timeout(); t && *t < next_us) {
                next_us = *t;
            }
            int wait_ms = 0;
            if (next_us > now_us) {
                uint64_t d = (next_us - now_us + 999ULL) / 1000ULL;
                wait_ms = d > 50ULL ? 50 : static_cast<int>(d);
            }

            pollfd fds[2]{};
            fds[0].fd = sock_a.fd();
            fds[0].events = POLLIN;
            fds[1].fd = sock_b.fd();
            fds[1].events = POLLIN;

            int ready = ::poll(fds, 2, wait_ms);
            if (ready < 0 && errno != EINTR) {
                throw std::runtime_error("poll() failed");
            }

            now_us = rtci_cpp::monotonic_us();
            if (ready > 0) {
                if (fds[0].revents & POLLIN) {
                    sock_a.drain_reads(pc_a, now_us);
                }
                if (fds[1].revents & POLLIN) {
                    sock_b.drain_reads(pc_b, now_us);
                }
            }

            pc_a.handle_timeout(now_us);
            pc_b.handle_timeout(now_us);
        }

        pc_a.close();
        pc_b.close();
        std::cout << "C++17 loopback DataChannel echo passed!\n";
        return 0;
    } catch (const std::exception &ex) {
        std::cerr << "error: " << ex.what() << "\n";
        return 1;
    }
}
