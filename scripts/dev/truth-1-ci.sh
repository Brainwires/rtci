#!/usr/bin/env bash
# conf/truth-1-ice-turn: the mutation bundles, one group per CI run (agent-test.yml).
#
#   scripts/dev/truth-1-ci.sh <g1..g13|g3r|g5r|g6r|g3s|g5s|glite>
#
# Each group runs its tests at the commits the group's mutations were made on (expected: pass)
# and at each mutation commit (expected: fail), through scripts/dev/run-at-commits.sh, then
# prints the VERDICT lines and, for every commit, the names of the tests that failed.
set -uo pipefail

root=$(git rev-parse --show-toplevel) || exit 2
out=${RUN_AT_OUT:-$root/target/run-at-commits-out}
export RUN_AT_OUT=$out

t() { printf -- '--test %s ' "$@"; }
case "${1:-}" in
g1) # priorities, STUN DSCP, srflx keepalive, TURN refusals and the deleting Refresh
    cmd="cargo test -p rtci $(t srflx_gathering turn_udp priority_dscp_rtc2rtc turn_resolution)"
    commits="59e293006906847135eba7a75689d998bbad347f 77b0e3abe9ade94ef7efc4468155fde827b7df83
8e5d20f738865050dee0e1033abcb7eddc20edf7 cdcff1d2d6f678521971db21693393049045a087
097a91556b6a4dd7370319e89a053b80af98fb24 41ab14f2ee3e23c1d34e94442b500304a49e21ce
228c433c5336b89ce672e67a3d0fa73fc2d323af d057e8bb8631c53c5c92cb0278b41b9f7aaf9257
17d7b11c4ec2a92d08365dd1f91566ed8f2a1de6" ;;
g2) # TURN permissions and inbound ChannelData; ALTERNATE-DOMAIN; TLS verification
    cmd="cargo test -p rtci $(t turn_udp turn_dtls) && cargo test -p rtci --lib turn_tls"
    commits="c04b5c033cfdc5fe73c72c6ad64f16a272bd492f 341ad5aee7bf096cc03ffc1cacc6a73337430e77
24ddeee204b97938b4e0da10a06e1ec5d69486f3 5003aaddb2a0563c7df9ee581d38fcd37b626c49
4aa05c904f3b888e0f6ca81368501c2e3e325bfe 43dc1afcb40a4fa360b731197bab43a916c775ba
c0f5ff6b2e8018c253693c244eed57b4fe962e5a" ;;
g3) # rows whose behaviour existed (base 0c3719aa), first half
    cmd="cargo test -p rtci $(t turn_udp turn_dtls srv_discovery turn_streams_race) && cargo test -p rtci-stun test_message_cookie"
    commits="0c3719aa3055c483d47f7590716859846442a48c d9640dd257b244521f8150229bb022a9d1691490
50d531c05b2fbaff7b293ab97e125c268d8416aa 678ba0dfec38b250be7c230e86a137a1a1b8b8f0
424e08874456f2e44f365b978fed76c96543ac7f bf2c4626c53d624cb0f5a75b472946ffef26a80e
abfa9cab43bad673dd858670d7ea5ebd894caf31 7843cd5d9e5042517f83f6fbfa08bf6279dcc611" ;;
g4) # rows whose behaviour existed, second half; RFC8839-5.4-2
    cmd="cargo test -p rtci $(t multi_transport_rtc2rtc jsep_default_candidate)"
    commits="0c3719aa3055c483d47f7590716859846442a48c 5a4577183d40000c4edb08fff5bd0911ac82438b
50006bbcd48123ad16f7ad4ab0f71d114441b141 1766f3c0356fcedd13b5af88b250e765b7c5d5d4
83a40258981ba6ab5ba1dbfbdb4c1414bac25f06 fdde928fa0dd564058ce8ee029d457eca69e91c5" ;;
g5) # a=connection, S-O reuse, answer a=setup, conclusion grace
    cmd="cargo test -p rtci $(t jsep_default_candidate ice_tcp_streams_rtc2rtc dtls_answer_setup_role turn_tcp_relay)"
    commits="4c226c0fade2eb7ba30f92d082b7cdd9994df7c0 62abb2215935f8a5e41816eaae6bc1b578115063
ff8c5773e35623cc67c41e9fd23d5551b6d3801f 91455f69aa7e205bea3dd9659ce2f909e598c5c3
0ac4b461cf817ad505a13370f2df7fcaf0c01f5f fb1b520d3926d0febe690f813205e4c23a672606" ;;
g6) # USERHASH requirement, a TURN allocation per base, data held for the channel
    cmd="cargo test -p rtci $(t turn_udp) && cargo test -p rtci-turn test_a_name_that_may_not_go_in_the_clear"
    commits="63c6a46be8797ecd103bfbe7040d2e7c96536585 dae8e2605eb6c6835c6bcb304b9bbbee4de7fd4a
8841d9d2e0d154e50b8ede463f94f65e0904956f b1af7ebdfb5ad7c16bd4264e5b3641ca1caef24e
3ede81a86ff75f176efc483be1f2f313e53f2942 33e483875bf2f372d3c980beb2d34d6de34265c1" ;;
g7) # 12.3 ChannelBind 400 restart, dual-family allocation, address history (head) and the
    # history-across-interfaces mutation
    cmd="{ cargo test -p rtci $(t srflx_gathering turn_udp); a=\$?; cargo test -p rtci-shared happy_eyeballs; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits="90b472c901b338767baeecfce03b2ab65f91cd50 a1bbc7278ef8103e3e61d947011f148cd3bd540b" ;;
g3r) # g3 re-cut on 90b472c9 (its base failed its own tests at 0c3719aa); every step runs
    cmd="{ cargo test -p rtci $(t turn_udp turn_dtls srv_discovery turn_streams_race); a=\$?; cargo test -p rtci-stun test_message_cookie; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits="90b472c901b338767baeecfce03b2ab65f91cd50
11408d5cae94fa9505df9c1d422537b620f72ee1 d297ece5095166765b0a51338eb46c3e7b93c032
192c9b05e8bed130f8d0e58cc11b6db7a610acb3 29672780a49bfaef8d545289cc83522f43b9562b
c2d76236ba85f1cb531d2b13321e51a5f9606915 0216167eee61280941c0751d6a28e94dfa135ecd" ;;
g5r) # g5 re-cut on 90b472c9; the two-lite-agent tests are skipped (bisected in glite)
    cmd="cargo test -p rtci $(t jsep_default_candidate ice_tcp_streams_rtc2rtc dtls_answer_setup_role turn_tcp_relay) -- --skip two_lite_agents"
    commits="90b472c901b338767baeecfce03b2ab65f91cd50
8618944874e411e1bd236461fb9ea210d3723635 b88864a786f31e63da98a726537e42b7f4a29e24
2a057e8721eb9684602c5de8641a5ff53f4b4903 6cd58cc5ed3875814afae8eeb3e33ce08a437423" ;;
g6r) # g6 re-cut on 90b472c9; every step runs
    cmd="{ cargo test -p rtci $(t turn_udp); a=\$?; cargo test -p rtci-turn test_a_name_that_may_not_go_in_the_clear; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits="90b472c901b338767baeecfce03b2ab65f91cd50
80306fb8b2ac3b8ee05775199b0852bb3a583f71 230d06d27d3ad37e95323a4c5582fe6956198c71
abe252039de326d96cf515cb0dff1836fc069661" ;;
glite) # diagnosis, not a mutation run: which commit since train/38 first fails the
    # two-lite-agent tests of ice_tcp_streams_rtc2rtc (failing from 4c226c0f on)
    cmd="cargo test -p rtci --test ice_tcp_streams_rtc2rtc two_lite_agents"
    commits="d329ca96b9065722b458c51e328b70c6f0430da3 59e293006906847135eba7a75689d998bbad347f
83a40258981ba6ab5ba1dbfbdb4c1414bac25f06 4c226c0fade2eb7ba30f92d082b7cdd9994df7c0
90b472c901b338767baeecfce03b2ab65f91cd50" ;;
g8) # RFC8489-9.1.3-9: the ICE agent's error responses to failed checks
    cmd="cargo test -p rtci-ice test_unauthenticated_requests_are_answered_400_or_401"
    commits="4155bb1970b16bc6763ee4661617c2c28e4166f1 2728034712adadb0172c0193479fa74733c36e16" ;;
g3s) # g3 re-cut on 630715c9 (the race test's Ta hold and the TCP relay harness fixed)
    cmd="{ cargo test -p rtci $(t turn_udp turn_dtls srv_discovery turn_streams_race); a=\$?; cargo test -p rtci-stun test_message_cookie; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits="630715c9f6bd15f2d3d780a2e863221525eac840
264da6b30687ec3d7b1a9114c2a72b697f39722f 62da87d6c0e5c0a92e252699b90151cc50bf573b
1f1aa80f949e53962a045938db572a925efa5835 e6a2b6dd44f5df8a693f50360698b865c2111d0f
f3439c9a384e2c49a0a89e3f90e449182ecd2c71 eb04f3915eea24baf8aebee51b62861efd117f7d" ;;
g5s) # g5 re-cut on 630715c9, the two-lite-agent tests back in; the lite TCP priority mutation
    cmd="{ cargo test -p rtci $(t jsep_default_candidate ice_tcp_streams_rtc2rtc dtls_answer_setup_role turn_tcp_relay); a=\$?; cargo test -p rtci-ice test_dual_stack_lite_agent; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits="630715c9f6bd15f2d3d780a2e863221525eac840
f2002a04d51d986a966216e1039eaa36a7c8d19d 5235bd3421280d684bb3b2ab984c327a64fcf983
01737170170252fdd38e3807d86a63ceed14f02b 6d6be5b4b632c4a9cddf58e91660684a139983e7
6a2171bdaa6bc4880887c5595da223dc5eff01f3" ;;
g9) # RFC8445-5.2-8: an IPv4-only lite agent keeps 65535 (dual stack from its candidates)
    cmd="cargo test -p rtci-ice lite && cargo test -p rtci --test ice_tcp_streams_rtc2rtc two_lite_agents"
    commits="4e57e4d2b1d236c4ea47eb7c0e78efca3071bd5c 252fb3f7fc9a4a718e3f4bcd80e6faf8f15d19b1" ;;
g10) # RFC6544-9.2-3: the S-O reuse test now runs the restarted generation (-r3 survived)
    cmd="cargo test -p rtci --test ice_tcp_streams_rtc2rtc"
    commits="884aa737e55bf2287aed69665433f2b038e5cd01 923ee95dd7a178b69abdc1fbe7414454441bbcd0" ;;
# g11..g13: named tests that cargo never reached at their mutant (an earlier test binary
# failed first), each run alone at the mutation's own base and at the mutation.
g11) # RFC8489-8.1-3: the race test at happy-eyeballs-failed-r3
    cmd="cargo test -p rtci --test turn_streams_race"
    commits="630715c9f6bd15f2d3d780a2e863221525eac840 e6a2b6dd44f5df8a693f50360698b865c2111d0f" ;;
g12) # RFC8839-5.4-2: the multi-transport test at media-section-no-credentials
    cmd="cargo test -p rtci --test multi_transport_rtc2rtc unbundled_sections_run_on_transports_of_their_own"
    commits="83a40258981ba6ab5ba1dbfbdb4c1414bac25f06 fdde928fa0dd564058ce8ee029d457eca69e91c5" ;;
g13) # RFC8445-5.1.2.2-3 (and the TURN half of -5.1.2-1 / -5.1.2.1-5): engine-priority
    cmd="cargo test -p rtci --test turn_udp relayed_candidates_from_two_turn_servers_have_unique_priorities"
    commits="59e293006906847135eba7a75689d998bbad347f 77b0e3abe9ade94ef7efc4468155fde827b7df83" ;;
*)
    sed -n '2,8p' "$0" >&2
    exit 2 ;;
esac

# shellcheck disable=SC2086
"$root/scripts/dev/run-at-commits.sh" "$cmd" $commits | tee "$out.verdicts"
status=${PIPESTATUS[0]}
echo "--- failing tests per commit"
for c in $commits; do
    failed=$(grep -hE '^test .* \.\.\. FAILED$|^---- .* stdout ----$' "$out/$c.log" 2>/dev/null \
        | sed -E 's/^test (.*) \.\.\. FAILED$/\1/; s/^---- (.*) stdout ----$/\1/' | sort -u | tr '\n' ' ')
    echo "FAILED-AT $c: ${failed:-none}"
done
exit "$status"
