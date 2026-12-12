/*
 * C11 HTTP-signaled WebRTC DataChannel echo peer for browser interop (rtci-c / rtci.h).
 *
 * Usage:
 *   c_browser_peer [--listen <ip>:<port>] [--ice-ip <ip>]
 *
 * Signaling protocol (CORS-enabled HTTP/1.1):
 *   GET  /health  -> 200 OK ("ok\n")
 *   POST /offer   -> request body: raw SDP offer (with gathered host candidates)
 *                    response body: raw SDP answer (with local host candidate)
 *
 * Every DataChannel message received from a browser (text or binary) is echoed back
 * verbatim on the same channel. Supports up to 32 concurrent sessions.
 */

#define _POSIX_C_SOURCE 200809L

#include "rtci.h"

#include <arpa/inet.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define MAX_SESSIONS 32
#define MAX_HTTP_REQ (256 * 1024)
#define SESSION_IDLE_US (60ULL * 1000000ULL)

typedef struct PeerSession {
    bool active;
    int udp_fd;
    uint16_t local_port;
    RtciPeerConnection *pc;
    uint64_t last_activity_us;
} PeerSession;

static uint64_t monotonic_us(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static bool set_nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) {
        return false;
    }
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0;
}

static int bind_udp(const char *ip, uint16_t *out_port) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        return -1;
    }
    if (!set_nonblocking(fd)) {
        close(fd);
        return -1;
    }

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(0);
    if (inet_pton(AF_INET, ip, &addr.sin_addr) != 1) {
        close(fd);
        return -1;
    }
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return -1;
    }
    socklen_t len = sizeof(addr);
    if (getsockname(fd, (struct sockaddr *)&addr, &len) != 0) {
        close(fd);
        return -1;
    }
    *out_port = ntohs(addr.sin_port);
    return fd;
}

static int bind_tcp_listener(const char *ip, uint16_t port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return -1;
    }
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    if (!set_nonblocking(fd)) {
        perror("fcntl");
        close(fd);
        return -1;
    }

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    if (inet_pton(AF_INET, ip, &addr.sin_addr) != 1) {
        fprintf(stderr, "invalid listen IP: %s\n", ip);
        close(fd);
        return -1;
    }
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("bind");
        close(fd);
        return -1;
    }
    if (listen(fd, 32) != 0) {
        perror("listen");
        close(fd);
        return -1;
    }
    return fd;
}

static void close_session(PeerSession *s) {
    if (!s->active) {
        return;
    }
    if (s->pc) {
        rtci_pc_close(s->pc);
        rtci_pc_free(s->pc);
        s->pc = NULL;
    }
    if (s->udp_fd >= 0) {
        close(s->udp_fd);
        s->udp_fd = -1;
    }
    s->active = false;
}

static void drain_session_writes(PeerSession *s) {
    uint8_t pkt[65536];
    char dst_ip[64];
    for (;;) {
        size_t pkt_len = 0;
        uint16_t dst_port = 0;
        RtciStatus st = rtci_pc_poll_write(
            s->pc, pkt, sizeof(pkt), &pkt_len, dst_ip, sizeof(dst_ip), &dst_port);
        if (st == RTCI_ERR_NO_TRANSMIT) {
            break;
        }
        if (st != RTCI_OK) {
            fprintf(stderr, "poll_write error: %s\n", rtci_last_error());
            break;
        }
        struct sockaddr_in dst;
        memset(&dst, 0, sizeof(dst));
        dst.sin_family = AF_INET;
        dst.sin_port = htons(dst_port);
        if (inet_pton(AF_INET, dst_ip, &dst.sin_addr) != 1) {
            continue;
        }
        (void)sendto(s->udp_fd, pkt, pkt_len, 0, (struct sockaddr *)&dst, sizeof(dst));
    }
}

static void drain_session_events(PeerSession *s, uint64_t now_us) {
    RtciEvent ev;
    while (rtci_pc_poll_event(s->pc, &ev) == RTCI_OK) {
        if (ev.kind == RTCI_EVENT_DATA_CHANNEL_MESSAGE) {
            s->last_activity_us = now_us;
            if (rtci_pc_send_data(s->pc, ev.channel_id, ev.data, ev.len, ev.is_string) != RTCI_OK) {
                fprintf(stderr, "echo send_data failed: %s\n", rtci_last_error());
            }
        } else if (ev.kind == RTCI_EVENT_CONNECTION_STATE) {
            s->last_activity_us = now_us;
            if (ev.connection_state == RTCI_CONN_STATE_CLOSED ||
                ev.connection_state == RTCI_CONN_STATE_FAILED) {
                rtci_event_free_payload(&ev);
                close_session(s);
                return;
            }
        }
        rtci_event_free_payload(&ev);
    }
}

static void send_all(int fd, const char *buf, size_t len) {
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, buf + sent, len - sent, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                struct pollfd pfd;
                pfd.fd = fd;
                pfd.events = POLLOUT;
                pfd.revents = 0;
                if (poll(&pfd, 1, 1000) <= 0) {
                    return;
                }
                continue;
            }
            return;
        }
        sent += (size_t)n;
    }
}

static void send_http_response(int fd, int status_code, const char *reason, const char *body,
                               size_t body_len) {
    char header[512];
    int n = snprintf(header, sizeof(header),
                     "HTTP/1.1 %d %s\r\n"
                     "Access-Control-Allow-Origin: *\r\n"
                     "Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n"
                     "Access-Control-Allow-Headers: Content-Type\r\n"
                     "Content-Type: text/plain\r\n"
                     "Content-Length: %zu\r\n"
                     "Connection: close\r\n\r\n",
                     status_code, reason, body_len);
    if (n > 0) {
        send_all(fd, header, (size_t)n);
    }
    if (body && body_len > 0) {
        send_all(fd, body, body_len);
    }
}

static bool parse_content_length(const char *headers, size_t header_len, size_t *out_len) {
    const char *p = headers;
    const char *end = headers + header_len;
    while (p < end) {
        const char *line_end = strstr(p, "\r\n");
        if (!line_end || line_end > end) {
            line_end = end;
        }
        size_t line_len = (size_t)(line_end - p);
        const char *prefix = "content-length:";
        size_t prefix_len = strlen(prefix);
        if (line_len >= prefix_len) {
            bool match = true;
            for (size_t i = 0; i < prefix_len; i++) {
                if (tolower((unsigned char)p[i]) != prefix[i]) {
                    match = false;
                    break;
                }
            }
            if (match) {
                const char *val = p + prefix_len;
                while (val < line_end && (*val == ' ' || *val == '\t')) {
                    val++;
                }
                unsigned long parsed = strtoul(val, NULL, 10);
                *out_len = (size_t)parsed;
                return true;
            }
        }
        p = (line_end + 2 <= end) ? line_end + 2 : end;
    }
    return false;
}

static void handle_http_client(int client_fd, PeerSession *sessions, const char *ice_ip) {
    char *req = (char *)malloc(MAX_HTTP_REQ + 1);
    if (!req) {
        close(client_fd);
        return;
    }

    size_t used = 0;
    size_t header_end = 0;
    size_t content_len = 0;
    bool have_headers = false;
    uint64_t deadline = monotonic_us() + 5000000ULL;

    while (used < MAX_HTTP_REQ) {
        if (have_headers && used >= header_end + content_len) {
            break;
        }
        uint64_t now = monotonic_us();
        if (now >= deadline) {
            break;
        }
        struct pollfd pfd;
        pfd.fd = client_fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int r = poll(&pfd, 1, 200);
        if (r < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (r == 0) {
            continue;
        }
        ssize_t n = recv(client_fd, req + used, MAX_HTTP_REQ - used, 0);
        if (n <= 0) {
            break;
        }
        used += (size_t)n;
        req[used] = '\0';

        if (!have_headers) {
            char *sep = strstr(req, "\r\n\r\n");
            if (sep) {
                have_headers = true;
                header_end = (size_t)(sep - req) + 4;
                (void)parse_content_length(req, header_end, &content_len);
                if (header_end + content_len > MAX_HTTP_REQ) {
                    send_http_response(client_fd, 413, "Payload Too Large", "offer too large\n",
                                       16);
                    free(req);
                    close(client_fd);
                    return;
                }
            }
        }
    }

    if (!have_headers) {
        send_http_response(client_fd, 400, "Bad Request", "incomplete HTTP request\n", 24);
        free(req);
        close(client_fd);
        return;
    }

    if (strncmp(req, "OPTIONS ", 8) == 0) {
        send_http_response(client_fd, 204, "No Content", NULL, 0);
        free(req);
        close(client_fd);
        return;
    }

    if (strncmp(req, "GET /health", 11) == 0) {
        send_http_response(client_fd, 200, "OK", "ok\n", 3);
        free(req);
        close(client_fd);
        return;
    }

    if (strncmp(req, "POST /offer", 11) != 0) {
        send_http_response(client_fd, 404, "Not Found", "not found\n", 10);
        free(req);
        close(client_fd);
        return;
    }

    if (used < header_end + content_len || content_len == 0) {
        send_http_response(client_fd, 400, "Bad Request", "empty or truncated offer\n", 25);
        free(req);
        close(client_fd);
        return;
    }

    char *offer_sdp = req + header_end;
    offer_sdp[content_len] = '\0';

    PeerSession *slot = NULL;
    for (int i = 0; i < MAX_SESSIONS; i++) {
        if (!sessions[i].active) {
            slot = &sessions[i];
            break;
        }
    }
    if (!slot) {
        send_http_response(client_fd, 503, "Service Unavailable", "max sessions reached\n", 21);
        free(req);
        close(client_fd);
        return;
    }

    uint16_t local_port = 0;
    int udp_fd = bind_udp(ice_ip, &local_port);
    if (udp_fd < 0) {
        send_http_response(client_fd, 500, "Internal Server Error", "udp bind failed\n", 16);
        free(req);
        close(client_fd);
        return;
    }

    uint64_t now_us = monotonic_us();
    RtciPeerConnection *pc = rtci_pc_new(NULL, now_us);
    if (!pc) {
        const char *err = rtci_last_error();
        send_http_response(client_fd, 500, "Internal Server Error", err, strlen(err));
        close(udp_fd);
        free(req);
        close(client_fd);
        return;
    }

    if (rtci_pc_set_remote_description(pc, RTCI_SDP_OFFER, offer_sdp) != RTCI_OK ||
        rtci_pc_add_local_host_candidate(pc, ice_ip, local_port) != RTCI_OK ||
        rtci_pc_add_local_candidate(pc, NULL, NULL, -1) != RTCI_OK) {
        const char *err = rtci_last_error();
        send_http_response(client_fd, 400, "Bad Request", err, strlen(err));
        rtci_pc_free(pc);
        close(udp_fd);
        free(req);
        close(client_fd);
        return;
    }

    size_t answer_len = 0;
    RtciStatus st = rtci_pc_create_answer(pc, NULL, 0, &answer_len);
    if (st != RTCI_ERR_BUFFER_TOO_SMALL) {
        const char *err = rtci_last_error();
        send_http_response(client_fd, 500, "Internal Server Error", err, strlen(err));
        rtci_pc_free(pc);
        close(udp_fd);
        free(req);
        close(client_fd);
        return;
    }

    char *answer_buf = (char *)malloc(answer_len + 1);
    if (!answer_buf ||
        rtci_pc_create_answer(pc, answer_buf, answer_len + 1, &answer_len) != RTCI_OK ||
        rtci_pc_set_local_description(pc, RTCI_SDP_ANSWER, answer_buf) != RTCI_OK) {
        const char *err = rtci_last_error();
        send_http_response(client_fd, 500, "Internal Server Error", err, strlen(err));
        free(answer_buf);
        rtci_pc_free(pc);
        close(udp_fd);
        free(req);
        close(client_fd);
        return;
    }

    slot->active = true;
    slot->udp_fd = udp_fd;
    slot->local_port = local_port;
    slot->pc = pc;
    slot->last_activity_us = now_us;

    drain_session_writes(slot);
    drain_session_events(slot, now_us);

    send_http_response(client_fd, 200, "OK", answer_buf, answer_len);
    fprintf(stderr, "c_browser_peer: accepted offer, answering on %s:%u\n", ice_ip,
            (unsigned)local_port);

    free(answer_buf);
    free(req);
    close(client_fd);
}

static bool parse_host_port(const char *arg, char *ip_out, size_t ip_cap, uint16_t *port_out) {
    const char *colon = strrchr(arg, ':');
    if (!colon) {
        return false;
    }
    size_t ip_len = (size_t)(colon - arg);
    if (ip_len == 0 || ip_len >= ip_cap) {
        return false;
    }
    memcpy(ip_out, arg, ip_len);
    ip_out[ip_len] = '\0';
    unsigned long p = strtoul(colon + 1, NULL, 10);
    if (p == 0 || p > 65535UL) {
        return false;
    }
    *port_out = (uint16_t)p;
    return true;
}

int main(int argc, char **argv) {
    char listen_ip[64] = "127.0.0.1";
    uint16_t listen_port = 8081;
    char ice_ip[64] = "";

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--listen") == 0 && i + 1 < argc) {
            if (!parse_host_port(argv[++i], listen_ip, sizeof(listen_ip), &listen_port)) {
                fprintf(stderr, "invalid --listen value (want <ip>:<port>)\n");
                return 2;
            }
        } else if (strcmp(argv[i], "--ice-ip") == 0 && i + 1 < argc) {
            snprintf(ice_ip, sizeof(ice_ip), "%s", argv[++i]);
        } else {
            fprintf(stderr, "usage: %s [--listen <ip>:<port>] [--ice-ip <ip>]\n", argv[0]);
            return 2;
        }
    }

    if (ice_ip[0] == '\0') {
        snprintf(ice_ip, sizeof(ice_ip), "%s", listen_ip);
    }

    signal(SIGPIPE, SIG_IGN);

    int listen_fd = bind_tcp_listener(listen_ip, listen_port);
    if (listen_fd < 0) {
        return 1;
    }

    fprintf(stderr, "c_browser_peer (rtci-c %s) listening on http://%s:%u (ice-ip=%s)\n",
            rtci_version(), listen_ip, (unsigned)listen_port, ice_ip);

    PeerSession sessions[MAX_SESSIONS];
    memset(sessions, 0, sizeof(sessions));
    for (int i = 0; i < MAX_SESSIONS; i++) {
        sessions[i].udp_fd = -1;
    }

    for (;;) {
        uint64_t now_us = monotonic_us();
        uint64_t next_timeout_us = now_us + 50000ULL;

        struct pollfd fds[1 + MAX_SESSIONS];
        int slot_map[1 + MAX_SESSIONS];
        nfds_t nfds = 0;

        fds[nfds].fd = listen_fd;
        fds[nfds].events = POLLIN;
        fds[nfds].revents = 0;
        slot_map[nfds] = -1;
        nfds++;

        for (int i = 0; i < MAX_SESSIONS; i++) {
            if (!sessions[i].active) {
                continue;
            }
            if (now_us > sessions[i].last_activity_us + SESSION_IDLE_US) {
                close_session(&sessions[i]);
                continue;
            }
            drain_session_writes(&sessions[i]);
            drain_session_events(&sessions[i], now_us);
            if (!sessions[i].active) {
                continue;
            }
            drain_session_writes(&sessions[i]);

            uint64_t t = 0;
            if (rtci_pc_poll_timeout(sessions[i].pc, &t) == RTCI_OK && t < next_timeout_us) {
                next_timeout_us = t;
            }

            fds[nfds].fd = sessions[i].udp_fd;
            fds[nfds].events = POLLIN;
            fds[nfds].revents = 0;
            slot_map[nfds] = i;
            nfds++;
        }

        int wait_ms = 0;
        if (next_timeout_us > now_us) {
            uint64_t d = (next_timeout_us - now_us + 999ULL) / 1000ULL;
            wait_ms = d > 50ULL ? 50 : (int)d;
        }

        int ready = poll(fds, nfds, wait_ms);
        if (ready < 0) {
            if (errno == EINTR) {
                continue;
            }
            perror("poll");
            break;
        }

        now_us = monotonic_us();
        if (ready > 0) {
            if (fds[0].revents & POLLIN) {
                for (;;) {
                    int client_fd = accept(listen_fd, NULL, NULL);
                    if (client_fd < 0) {
                        break;
                    }
                    handle_http_client(client_fd, sessions, ice_ip);
                }
            }

            uint8_t pkt[65536];
            for (nfds_t k = 1; k < nfds; k++) {
                if (!(fds[k].revents & POLLIN)) {
                    continue;
                }
                PeerSession *s = &sessions[slot_map[k]];
                if (!s->active) {
                    continue;
                }
                for (;;) {
                    struct sockaddr_in src;
                    socklen_t srclen = sizeof(src);
                    ssize_t n = recvfrom(s->udp_fd, pkt, sizeof(pkt), 0, (struct sockaddr *)&src,
                                         &srclen);
                    if (n < 0) {
                        break;
                    }
                    char src_ip[INET_ADDRSTRLEN];
                    if (!inet_ntop(AF_INET, &src.sin_addr, src_ip, sizeof(src_ip))) {
                        continue;
                    }
                    s->last_activity_us = now_us;
                    (void)rtci_pc_handle_read(s->pc, now_us, pkt, (size_t)n, src_ip,
                                              ntohs(src.sin_port), ice_ip, s->local_port);
                }
            }
        }

        for (int i = 0; i < MAX_SESSIONS; i++) {
            if (!sessions[i].active) {
                continue;
            }
            (void)rtci_pc_handle_timeout(sessions[i].pc, now_us);
            drain_session_events(&sessions[i], now_us);
            if (sessions[i].active) {
                drain_session_writes(&sessions[i]);
            }
        }
    }

    for (int i = 0; i < MAX_SESSIONS; i++) {
        close_session(&sessions[i]);
    }
    close(listen_fd);
    return 0;
}
