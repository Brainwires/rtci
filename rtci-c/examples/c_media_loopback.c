/*
 * C11 two-peer UDP loopback Media RTP + PLI + getStats() JSON + RFC 9266 DTLS
 * channel binding + ICE restart integration test using rtci-c (rtci.h).
 */

#define _POSIX_C_SOURCE 200809L

#include "rtci.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static uint64_t monotonic_us(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static int bind_loopback_udp(uint16_t *out_port) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        perror("socket");
        return -1;
    }

    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) {
        perror("fcntl");
        close(fd);
        return -1;
    }

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(0);
    if (inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr) != 1) {
        close(fd);
        return -1;
    }

    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("bind");
        close(fd);
        return -1;
    }

    socklen_t len = sizeof(addr);
    if (getsockname(fd, (struct sockaddr *)&addr, &len) != 0) {
        perror("getsockname");
        close(fd);
        return -1;
    }

    *out_port = ntohs(addr.sin_port);
    return fd;
}

static void drain_writes(RtciPeerConnection *pc, int sock) {
    uint8_t pkt[65536];
    char dst_ip[64];
    for (;;) {
        size_t pkt_len = 0;
        uint16_t dst_port = 0;
        RtciStatus st = rtci_pc_poll_write(
            pc, pkt, sizeof(pkt), &pkt_len, dst_ip, sizeof(dst_ip), &dst_port);
        if (st == RTCI_ERR_NO_TRANSMIT) {
            break;
        }
        if (st != RTCI_OK) {
            fprintf(stderr, "rtci_pc_poll_write failed (%d): %s\n", (int)st, rtci_last_error());
            exit(1);
        }

        struct sockaddr_in dst;
        memset(&dst, 0, sizeof(dst));
        dst.sin_family = AF_INET;
        dst.sin_port = htons(dst_port);
        if (inet_pton(AF_INET, dst_ip, &dst.sin_addr) != 1) {
            fprintf(stderr, "invalid dst_ip: %s\n", dst_ip);
            exit(1);
        }

        ssize_t n = sendto(sock, pkt, pkt_len, 0, (struct sockaddr *)&dst, sizeof(dst));
        if (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK) {
            perror("sendto");
            exit(1);
        }
    }
}

static void drain_reads(RtciPeerConnection *pc, int sock, uint16_t local_port, uint64_t now_us) {
    uint8_t pkt[65536];
    for (;;) {
        struct sockaddr_in src;
        socklen_t srclen = sizeof(src);
        ssize_t n = recvfrom(sock, pkt, sizeof(pkt), 0, (struct sockaddr *)&src, &srclen);
        if (n < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                break;
            }
            perror("recvfrom");
            exit(1);
        }
        char src_ip[INET_ADDRSTRLEN];
        if (!inet_ntop(AF_INET, &src.sin_addr, src_ip, sizeof(src_ip))) {
            perror("inet_ntop");
            exit(1);
        }
        RtciStatus st = rtci_pc_handle_read(
            pc, now_us, pkt, (size_t)n, src_ip, ntohs(src.sin_port), "127.0.0.1", local_port);
        if (st != RTCI_OK) {
            fprintf(stderr, "rtci_pc_handle_read failed (%d): %s\n", (int)st, rtci_last_error());
            exit(1);
        }
    }
}

static char *create_sdp_offer(RtciPeerConnection *pc) {
    size_t len = 0;
    RtciStatus st = rtci_pc_create_offer(pc, NULL, 0, &len);
    if (st != RTCI_ERR_BUFFER_TOO_SMALL) {
        fprintf(stderr, "create_offer size probe failed: %s\n", rtci_last_error());
        exit(1);
    }
    char *buf = (char *)malloc(len + 1);
    if (!buf) {
        exit(1);
    }
    st = rtci_pc_create_offer(pc, buf, len + 1, &len);
    if (st != RTCI_OK) {
        fprintf(stderr, "create_offer failed: %s\n", rtci_last_error());
        free(buf);
        exit(1);
    }
    return buf;
}

static char *create_sdp_answer(RtciPeerConnection *pc) {
    size_t len = 0;
    RtciStatus st = rtci_pc_create_answer(pc, NULL, 0, &len);
    if (st != RTCI_ERR_BUFFER_TOO_SMALL) {
        fprintf(stderr, "create_answer size probe failed: %s\n", rtci_last_error());
        exit(1);
    }
    char *buf = (char *)malloc(len + 1);
    if (!buf) {
        exit(1);
    }
    st = rtci_pc_create_answer(pc, buf, len + 1, &len);
    if (st != RTCI_OK) {
        fprintf(stderr, "create_answer failed: %s\n", rtci_last_error());
        free(buf);
        exit(1);
    }
    return buf;
}

static bool extract_ice_ufrag(const char *sdp, char *out, size_t cap) {
    const char *needle = "a=ice-ufrag:";
    const char *p = strstr(sdp, needle);
    if (!p) {
        return false;
    }
    p += strlen(needle);
    size_t i = 0;
    while (p[i] != '\0' && p[i] != '\r' && p[i] != '\n' && i + 1 < cap) {
        out[i] = p[i];
        i++;
    }
    out[i] = '\0';
    return i > 0;
}

int main(void) {
    if (rtci_abi_version() != RTCI_ABI_VERSION) {
        fprintf(stderr, "ABI version mismatch\n");
        return 1;
    }

    uint16_t port_a = 0;
    uint16_t port_b = 0;
    int sock_a = bind_loopback_udp(&port_a);
    int sock_b = bind_loopback_udp(&port_b);
    if (sock_a < 0 || sock_b < 0) {
        return 1;
    }

    uint64_t start_us = monotonic_us();
    RtciConfig *cfg = rtci_config_new();
    if (!cfg) {
        return 1;
    }
    RtciPeerConnection *pc_a = rtci_pc_new(cfg, start_us);
    RtciPeerConnection *pc_b = rtci_pc_new(cfg, start_us);
    rtci_config_free(cfg);
    if (!pc_a || !pc_b) {
        fprintf(stderr, "rtci_pc_new failed: %s\n", rtci_last_error());
        return 1;
    }

    const uint32_t video_ssrc = 0x22334455U;
    uint64_t sender_id = 0;
    if (rtci_pc_add_track(
            pc_a, RTCI_MEDIA_VIDEO, "video/VP8", 90000, 0, video_ssrc, "c11-video", "c11-stream",
            &sender_id) != RTCI_OK) {
        fprintf(stderr, "rtci_pc_add_track failed: %s\n", rtci_last_error());
        return 1;
    }

    if (rtci_pc_add_local_host_candidate(pc_a, "127.0.0.1", port_a) != RTCI_OK ||
        rtci_pc_add_local_candidate(pc_a, NULL, NULL, -1) != RTCI_OK) {
        return 1;
    }

    char *offer_sdp = create_sdp_offer(pc_a);
    char initial_ufrag[128];
    if (!extract_ice_ufrag(offer_sdp, initial_ufrag, sizeof(initial_ufrag))) {
        fprintf(stderr, "missing ice-ufrag in initial offer\n");
        free(offer_sdp);
        return 1;
    }

    if (rtci_pc_set_local_description(pc_a, RTCI_SDP_OFFER, offer_sdp) != RTCI_OK ||
        rtci_pc_set_remote_description(pc_b, RTCI_SDP_OFFER, offer_sdp) != RTCI_OK) {
        fprintf(stderr, "apply offer failed: %s\n", rtci_last_error());
        free(offer_sdp);
        return 1;
    }
    free(offer_sdp);

    if (rtci_pc_add_local_host_candidate(pc_b, "127.0.0.1", port_b) != RTCI_OK ||
        rtci_pc_add_local_candidate(pc_b, NULL, NULL, -1) != RTCI_OK) {
        return 1;
    }

    char *answer_sdp = create_sdp_answer(pc_b);
    if (rtci_pc_set_local_description(pc_b, RTCI_SDP_ANSWER, answer_sdp) != RTCI_OK ||
        rtci_pc_set_remote_description(pc_a, RTCI_SDP_ANSWER, answer_sdp) != RTCI_OK) {
        fprintf(stderr, "apply answer failed: %s\n", rtci_last_error());
        free(answer_sdp);
        return 1;
    }
    free(answer_sdp);

    /* Minimal valid RFC 3550 VP8 RTP packet (12-byte header + 4-byte payload). */
    const uint8_t rtp_pkt[16] = {
        0x80, 0xe0,       /* V=2, M=1, PT=96 */
        0x00, 0x07,       /* seq = 7 */
        0x00, 0x01, 0x5f, 0x90, /* ts = 90000 */
        0x22, 0x33, 0x44, 0x55, /* SSRC = 0x22334455 */
        0x10, 0xaa, 0xbb, 0xcc  /* VP8 payload bytes */
    };

    bool a_connected = false;
    bool b_connected = false;
    bool sent_rtp = false;
    bool got_rtp = false;
    bool sent_pli = false;
    bool got_kfr = false;

    uint64_t deadline_us = start_us + 10000000ULL;

    while (!(got_rtp && got_kfr)) {
        uint64_t now_us = monotonic_us();
        if (now_us > deadline_us) {
            fprintf(stderr, "timed out waiting for RTP + PLI loopback\n");
            return 1;
        }

        drain_writes(pc_a, sock_a);
        drain_writes(pc_b, sock_b);

        RtciEvent ev;
        while (rtci_pc_poll_event(pc_a, &ev) == RTCI_OK) {
            if (ev.kind == RTCI_EVENT_CONNECTION_STATE &&
                ev.connection_state == RTCI_CONN_STATE_CONNECTED) {
                a_connected = true;
            }
            rtci_event_free_payload(&ev);
        }

        uint64_t kfr_sender = 0;
        while (rtci_pc_poll_key_frame_request(pc_a, &kfr_sender) == RTCI_OK) {
            if (kfr_sender == sender_id) {
                got_kfr = true;
            }
        }

        while (rtci_pc_poll_event(pc_b, &ev) == RTCI_OK) {
            if (ev.kind == RTCI_EVENT_CONNECTION_STATE &&
                ev.connection_state == RTCI_CONN_STATE_CONNECTED) {
                b_connected = true;
            }
            rtci_event_free_payload(&ev);
        }

        uint8_t rx_rtp[2048];
        uint32_t rx_ssrc = 0;
        size_t rx_len = 0;
        while (rtci_pc_poll_rtp(pc_b, &rx_ssrc, rx_rtp, sizeof(rx_rtp), &rx_len) == RTCI_OK) {
            if (rx_ssrc == video_ssrc && rx_len >= 16 &&
                rx_rtp[rx_len - 3] == 0xaa && rx_rtp[rx_len - 2] == 0xbb &&
                rx_rtp[rx_len - 1] == 0xcc) {
                got_rtp = true;
            }
        }

        if (a_connected && b_connected && !sent_rtp) {
            if (rtci_pc_write_rtp(pc_a, sender_id, rtp_pkt, sizeof(rtp_pkt)) != RTCI_OK) {
                fprintf(stderr, "rtci_pc_write_rtp failed: %s\n", rtci_last_error());
                return 1;
            }
            sent_rtp = true;
            continue;
        }

        if (got_rtp && !sent_pli) {
            if (rtci_pc_send_pli(pc_b, video_ssrc) != RTCI_OK) {
                fprintf(stderr, "rtci_pc_send_pli failed: %s\n", rtci_last_error());
                return 1;
            }
            sent_pli = true;
            continue;
        }

        if (got_rtp && got_kfr) {
            break;
        }

        drain_writes(pc_a, sock_a);
        drain_writes(pc_b, sock_b);

        struct pollfd fds[2];
        fds[0].fd = sock_a;
        fds[0].events = POLLIN;
        fds[0].revents = 0;
        fds[1].fd = sock_b;
        fds[1].events = POLLIN;
        fds[1].revents = 0;

        int ready = poll(fds, 2, 10);
        if (ready < 0 && errno != EINTR) {
            perror("poll");
            return 1;
        }

        now_us = monotonic_us();
        if (ready > 0) {
            if (fds[0].revents & POLLIN) {
                drain_reads(pc_a, sock_a, port_a, now_us);
            }
            if (fds[1].revents & POLLIN) {
                drain_reads(pc_b, sock_b, port_b, now_us);
            }
        }

        if (rtci_pc_handle_timeout(pc_a, now_us) != RTCI_OK ||
            rtci_pc_handle_timeout(pc_b, now_us) != RTCI_OK) {
            return 1;
        }
    }

    /* Verify RFC 9266 DTLS tls-exporter channel binding matches across peers. */
    uint8_t binding_a[32];
    uint8_t binding_b[32];
    if (rtci_pc_channel_binding(pc_a, binding_a) != RTCI_OK ||
        rtci_pc_channel_binding(pc_b, binding_b) != RTCI_OK ||
        memcmp(binding_a, binding_b, 32) != 0) {
        fprintf(stderr, "channel_binding verification failed\n");
        return 1;
    }

    /* Verify W3C getStats() JSON export. */
    size_t stats_len = 0;
    if (rtci_pc_get_stats_json(pc_a, NULL, 0, &stats_len) != RTCI_ERR_BUFFER_TOO_SMALL ||
        stats_len < 16) {
        fprintf(stderr, "get_stats_json size probe failed\n");
        return 1;
    }
    char *stats_json = (char *)malloc(stats_len + 1);
    if (!stats_json) {
        return 1;
    }
    if (rtci_pc_get_stats_json(pc_a, stats_json, stats_len + 1, &stats_len) != RTCI_OK ||
        strstr(stats_json, "\"outbound-rtp\"") == NULL ||
        strstr(stats_json, "\"transport\"") == NULL) {
        fprintf(stderr, "get_stats_json content check failed: %s\n", stats_json);
        free(stats_json);
        return 1;
    }
    free(stats_json);

    /* Verify ICE restart rotates a=ice-ufrag in renegotiated offer. */
    if (rtci_pc_restart_ice(pc_a) != RTCI_OK) {
        fprintf(stderr, "rtci_pc_restart_ice failed: %s\n", rtci_last_error());
        return 1;
    }
    char *restart_offer = create_sdp_offer(pc_a);
    char restarted_ufrag[128];
    if (!extract_ice_ufrag(restart_offer, restarted_ufrag, sizeof(restarted_ufrag)) ||
        strcmp(initial_ufrag, restarted_ufrag) == 0) {
        fprintf(stderr, "ICE restart did not rotate ice-ufrag\n");
        free(restart_offer);
        return 1;
    }
    free(restart_offer);

    rtci_pc_close(pc_a);
    rtci_pc_close(pc_b);
    rtci_pc_free(pc_a);
    rtci_pc_free(pc_b);
    close(sock_a);
    close(sock_b);

    printf("C11 media RTP + PLI + getStats() JSON + channel_binding + restart_ice passed!\n");
    return 0;
}
