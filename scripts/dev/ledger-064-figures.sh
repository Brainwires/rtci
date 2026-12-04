#!/usr/bin/env bash
# The figures the four docs/performance.md rows still `queued` after rtci 0.6.2 wait for
# (rtcp-max-feedback-delay, srtp-server-preference, ice-data-before-selection,
# dtls-cookie-over-ice), from one CI run:
#
#   bash scripts/dev/ledger-064-figures.sh
#
# Runs, for each row, the tests its evidence column names (the whole target where the row's own
# agent-test command runs the whole target) with --nocapture and one test thread, so each
# printed figure follows its test's name, and greps the lines the tests print into one block per
# row at the end of the output. srtp-server-preference's tests print nothing (they assert the
# negotiated profile); its missing figures are the AWS-LC rows of the SRTP packet-path benchmark,
# so its block also runs that benchmark once (ring and AWS-LC, the two profiles the row compares,
# protect and unprotect, 1200 octets) and keeps the criterion `bencher` lines. Building with
# `crypto-aws-lc-rs` needs what the bench job's AWS-LC shard needs (a C compiler and cmake).
#
# Every step runs even when one fails; exits 1 when any failed. Full output in
# ${CARGO_TARGET_DIR:-target}/ledger-064-figures/.
set -uo pipefail
out=${CARGO_TARGET_DIR:-target}/ledger-064-figures
mkdir -p "$out"
status=0
sha=$(git rev-parse HEAD 2>/dev/null || echo unknown)

# run <row> <pattern> <cargo args...>: runs one cargo command into $out/<row>.log (appended),
# and appends the lines matching <pattern> to $out/<row>.figures.
run() {
    local row=$1 pattern=$2
    shift 2
    echo "=== [$row] cargo $*"
    cargo "$@" >"$out/one.log" 2>&1
    local rc=$?
    cat "$out/one.log" >>"$out/$row.log"
    grep -E '^test .* FAILED|^failures:|test result|panicked' "$out/one.log" || tail -n 20 "$out/one.log"
    {
        echo "--- cargo $* (exit $rc)"
        grep -E "$pattern" "$out/one.log"
    } >>"$out/$row.figures"
    [ "$rc" -eq 0 ] || status=1
}

rows=(rtcp-max-feedback-delay srtp-server-preference ice-data-before-selection dtls-cookie-over-ice)
for row in "${rows[@]}"; do
    : >"$out/$row.log"
    : >"$out/$row.figures"
done

# rtcp-max-feedback-delay: the test prints, per bound (None, Some(100ms)), "T_max_fb_delay
# <bound>: <n> of 150 sequence numbers asked for, <d> datagrams with a NACK, <r> RTCP datagrams,
# longest wait <t>". The two other tests of the row print nothing; they run for the record.
run rtcp-max-feedback-delay 'T_max_fb_delay|^test |test result' \
    test -p rtci-interceptor --test rtcp_session_feedback -- \
    t_max_fb_delay_counts_the_nacks_it_saves_on_a_lossy_stream \
    feedback_that_would_reach_the_sender_after_t_max_fb_delay_is_discarded \
    a_multiparty_dither_beyond_t_max_fb_delay_sends_no_feedback \
    --nocapture --test-threads=1

# srtp-server-preference: the two tests (assert AES-GCM is negotiated; print nothing), then the
# packet-path benchmark under both providers.
run srtp-server-preference '^test |test result' \
    test -p rtci-dtls --lib -- \
    a_server_answers_use_srtp_with_its_own_most_preferred_profile --nocapture --test-threads=1
run srtp-server-preference '^test |test result' \
    test -p rtci --test dtls_use_srtp -- \
    as_the_dtls_server_the_engine_takes_aes_gcm_from_a_client_that_lists_aes_cm_first \
    --nocapture --test-threads=1
run srtp-server-preference '^test SRTP/' \
    bench -p rtci-srtp --bench bench --features crypto-aws-lc-rs -- \
    --output-format bencher --warm-up-time 2 --measurement-time 5 --noplot \
    '^SRTP/(Encrypt|Decrypt)/RTP/(AES-CM-HMAC-SHA1-80|AEAD-AES-256-GCM)/'

# ice-data-before-selection: the row's agent-test command runs the whole target. Each setup
# prints "<name> (<Nat|Lan>), from the offer: Setup { client_selected, server_selected,
# first_client_hello, ice_connected, dtls_connected, channels_open, connected_without_a_pair }",
# and the two comparisons "Nat: saved <a> to the open data channel, <b> to the first
# ClientHello" and "Lan: saved <a> to the open data channel".
run ice-data-before-selection 'from the offer|saved |test result' \
    test -p rtci --test ice_data_before_selection_rtc2rtc -- --nocapture --test-threads=1

# dtls-cookie-over-ice: the row's agent-test command runs the whole target. Each handshake
# prints "<name>: from the offer: selected ...; first ClientHello ...; dtls connected ...;
# channel open .... ClientHellos [..], HelloVerifyRequests n, HelloRetryRequests n", and each
# comparison "DTLS 1.x: saved <a> from the ClientHello to connected, <b> from the offer to the
# open data channel".
run dtls-cookie-over-ice 'from the offer|saved |test result' \
    test -p rtci --test dtls_cookie_exchange_rtc2rtc -- --nocapture --test-threads=1

echo
echo "################ ledger figures, rtci $sha"
for row in "${rows[@]}"; do
    echo "### $row"
    cat "$out/$row.figures"
    echo
done
echo "ledger-064-figures: status $status"
exit $status
