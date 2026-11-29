#!/usr/bin/env bash
# Run the published-vector tests (docs/conformance/vectors.tsv) under one crypto provider, and
# fail when any invocation ran no test (a filter or a cfg that matches nothing proves nothing).
#
#   scripts/dev/run-vector-tests.sh ring | aws-lc-rs | both | openssl | provider-free
#
# ring / aws-lc-rs: the provider-dependent vector tests with that provider alone (the unit tests
# of the protocol crates use the default provider, which is the one built). both: rtci-crypto's
# integration tests with both providers in one build (each test loops over both). openssl:
# rtci-srtp's keystream and KDF vectors with the `openssl` feature (the AES-CM keystream from
# OpenSSL; needs the system libssl). provider-free: the vector tests that use no provider
# (AV1 RTP fmtp and dependency descriptor examples).
set -uo pipefail

mode=${1:-}
case $mode in
    ring) features=crypto-ring ;;
    aws-lc-rs) features=crypto-aws-lc-rs ;;
    both) features=crypto-ring,crypto-aws-lc-rs ;;
    openssl) features=crypto-ring,openssl ;;
    provider-free) features= ;;
    *) sed -n '2,12p' "$0" >&2; exit 2 ;;
esac

status=0
log=$(mktemp)
run() {
    echo "+ $*"
    "$@" 2>&1 | tee "$log"
    local code=${PIPESTATUS[0]}
    if [ "$code" -ne 0 ]; then
        echo "FAILED ($code): $*"
        status=1
    elif ! grep -Eq "test result: ok\. [1-9][0-9]* passed" "$log"; then
        echo "NO TEST RAN: $*"
        status=1
    fi
}

crypto_tests() {
    for target in wycheproof hmac_sha2_vectors hmac_sha1_vectors key_share_wire_form; do
        run cargo test -p rtci-crypto --no-default-features --features "$features" --test "$target"
    done
}

case $mode in
    both) crypto_tests ;;
    ring | aws-lc-rs)
        crypto_tests
        nd=(--no-default-features --features "$features")
        for filter in cavp_srtp_kdf_test rfc_vectors_test rfc7714_test cryptex_test; do
            run cargo test -p rtci-srtp "${nd[@]}" --lib -- "$filter"
        done
        for filter in prf::cavp_tls_kdf_test dtls13::key_schedule_test the_binder_of_rfc_8448; do
            run cargo test -p rtci-dtls "${nd[@]}" --lib -- "$filter"
        done
        for filter in kdf_test header_test aead_test context_test::rfc9605 context_test::aes_256_ctr; do
            run cargo test -p rtci-sframe "${nd[@]}" --lib -- "$filter"
        done
        for filter in test_rfc5769 test_rfc8489_appendix_b1; do
            run cargo test -p rtci-stun "${nd[@]}" --lib -- "$filter"
        done
        ;;
    openssl)
        for filter in rfc_vectors_test rfc7714_test cavp_srtp_kdf_test; do
            run cargo test -p rtci-srtp --features "$features" --lib -- "$filter"
        done
        ;;
    provider-free)
        run cargo test -p rtci-rtp --lib -- dependency_descriptor_test av1_layers_test
        run cargo test -p rtci --lib -- fmtp::av1
        ;;
esac
rm -f "$log"
exit $status
