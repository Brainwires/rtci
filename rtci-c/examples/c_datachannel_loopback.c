/*
 * C11 two-peer UDP loopback DataChannel echo example using rtci-c (rtci.h).
 *
 * Demonstrates:
 *  - Creating two RtciPeerConnection instances anchored on CLOCK_MONOTONIC
 *  - Binding concrete 127.0.0.1 UDP sockets and registering host candidates
 *  - SDP offer/answer negotiation
 *  - Driving the sans-I/O event loop (poll_write / handle_read / poll_timeout /
 *    handle_timeout / poll_event) over real POSIX sockets with poll(2)
 *  - Sending and echoing both UTF-8 text and binary DataChannel messages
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
        fprintf(stderr, "inet_pton failed\n");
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
        fprintf(stderr, "out of memory\n");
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
        fprintf(stderr, "out of memory\n");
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

int main(void) {
    printf("rtci-c version: %s\n", rtci_version());

    uint16_t port_a = 0;
    uint16_t port_b = 0;
    int sock_a = bind_loopback_udp(&port_a);
    int sock_b = bind_loopback_udp(&port_b);
    if (sock_a < 0 || sock_b < 0) {
        return 1;
    }

    uint64_t start_us = monotonic_us();
    RtciConfig *cfg = rtci_config_new();
    RtciPeerConnection *pc_a = rtci_pc_new(cfg, start_us);
    RtciPeerConnection *pc_b = rtci_pc_new(cfg, start_us);
    rtci_config_free(cfg);

    if (!pc_a || !pc_b) {
        fprintf(stderr, "rtci_pc_new failed: %s\n", rtci_last_error());
        return 1;
    }

    uint64_t dc_a_id = 0;
    if (rtci_pc_create_data_channel(pc_a, "c11-echo", true, -1, &dc_a_id) != RTCI_OK) {
        fprintf(stderr, "create_data_channel failed: %s\n", rtci_last_error());
        return 1;
    }

    if (rtci_pc_add_local_host_candidate(pc_a, "127.0.0.1", port_a) != RTCI_OK ||
        rtci_pc_add_local_candidate(pc_a, NULL, NULL, -1) != RTCI_OK) {
        fprintf(stderr, "add local candidate A failed: %s\n", rtci_last_error());
        return 1;
    }

    char *offer_sdp = create_sdp_offer(pc_a);
    if (rtci_pc_set_local_description(pc_a, RTCI_SDP_OFFER, offer_sdp) != RTCI_OK ||
        rtci_pc_set_remote_description(pc_b, RTCI_SDP_OFFER, offer_sdp) != RTCI_OK) {
        fprintf(stderr, "apply offer failed: %s\n", rtci_last_error());
        free(offer_sdp);
        return 1;
    }
    free(offer_sdp);

    if (rtci_pc_add_local_host_candidate(pc_b, "127.0.0.1", port_b) != RTCI_OK ||
        rtci_pc_add_local_candidate(pc_b, NULL, NULL, -1) != RTCI_OK) {
        fprintf(stderr, "add local candidate B failed: %s\n", rtci_last_error());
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

    const char *text_msg = "hello from C11!";
    const uint8_t bin_msg[8] = {0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef};

    bool dc_open = false;
    bool sent = false;
    bool got_text = false;
    bool got_bin = false;

    uint64_t deadline_us = start_us + 10000000ULL; /* 10 s safety timeout */

    while (!(got_text && got_bin)) {
        uint64_t now_us = monotonic_us();
        if (now_us > deadline_us) {
            fprintf(stderr, "timed out waiting for DataChannel echo\n");
            return 1;
        }

        drain_writes(pc_a, sock_a);
        drain_writes(pc_b, sock_b);

        RtciEvent ev;
        while (rtci_pc_poll_event(pc_a, &ev) == RTCI_OK) {
            if (ev.kind == RTCI_EVENT_DATA_CHANNEL_OPEN) {
                dc_open = true;
            } else if (ev.kind == RTCI_EVENT_DATA_CHANNEL_MESSAGE) {
                if (ev.is_string && ev.len == strlen(text_msg) &&
                    memcmp(ev.data, text_msg, ev.len) == 0) {
                    printf("A received echoed text: %s\n", (const char *)ev.data);
                    got_text = true;
                } else if (!ev.is_string && ev.len == sizeof(bin_msg) &&
                           memcmp(ev.data, bin_msg, ev.len) == 0) {
                    printf("A received echoed binary (%zu bytes)\n", ev.len);
                    got_bin = true;
                }
            }
            rtci_event_free_payload(&ev);
        }

        while (rtci_pc_poll_event(pc_b, &ev) == RTCI_OK) {
            if (ev.kind == RTCI_EVENT_DATA_CHANNEL_MESSAGE) {
                if (rtci_pc_send_data(pc_b, ev.channel_id, ev.data, ev.len, ev.is_string) !=
                    RTCI_OK) {
                    fprintf(stderr, "B echo send failed: %s\n", rtci_last_error());
                    rtci_event_free_payload(&ev);
                    return 1;
                }
            }
            rtci_event_free_payload(&ev);
        }

        if (dc_open && !sent) {
            if (rtci_pc_send_data(
                    pc_a, dc_a_id, (const uint8_t *)text_msg, strlen(text_msg), true) != RTCI_OK ||
                rtci_pc_send_data(pc_a, dc_a_id, bin_msg, sizeof(bin_msg), false) != RTCI_OK) {
                fprintf(stderr, "A send failed: %s\n", rtci_last_error());
                return 1;
            }
            sent = true;
            continue;
        }

        if (got_text && got_bin) {
            break;
        }

        drain_writes(pc_a, sock_a);
        drain_writes(pc_b, sock_b);

        uint64_t next_timeout_us = now_us + 20000ULL;
        uint64_t t_a = 0;
        uint64_t t_b = 0;
        if (rtci_pc_poll_timeout(pc_a, &t_a) == RTCI_OK && t_a < next_timeout_us) {
            next_timeout_us = t_a;
        }
        if (rtci_pc_poll_timeout(pc_b, &t_b) == RTCI_OK && t_b < next_timeout_us) {
            next_timeout_us = t_b;
        }

        int wait_ms = 0;
        if (next_timeout_us > now_us) {
            uint64_t delta_ms = (next_timeout_us - now_us + 999ULL) / 1000ULL;
            wait_ms = delta_ms > 50ULL ? 50 : (int)delta_ms;
        }

        struct pollfd fds[2];
        fds[0].fd = sock_a;
        fds[0].events = POLLIN;
        fds[0].revents = 0;
        fds[1].fd = sock_b;
        fds[1].events = POLLIN;
        fds[1].revents = 0;

        int ready = poll(fds, 2, wait_ms);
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
            fprintf(stderr, "handle_timeout failed: %s\n", rtci_last_error());
            return 1;
        }
    }

    rtci_pc_close(pc_a);
    rtci_pc_close(pc_b);
    rtci_pc_free(pc_a);
    rtci_pc_free(pc_b);
    close(sock_a);
    close(sock_b);

    printf("C11 loopback DataChannel echo passed!\n");
    return 0;
}
