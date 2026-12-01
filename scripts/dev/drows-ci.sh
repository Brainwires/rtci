#!/usr/bin/env bash
# conf/driver-rows + conf/driver-2-class-a: the driver rows' tests and mutations, one group per
# CI run (agent-test.yml).
#
#   scripts/dev/drows-ci.sh <group>
#
# Each mutation group runs its tests at the commit the mutation was cut from (expected: pass)
# and at each mutation (expected: fail). `new` runs every test these branches added, at the
# checked-out HEAD (expected: pass). Prints the VERDICT lines of run-at-commits.sh, then the
# failing tests per commit.
#   mdns-route  RFC6762-6.2-1      dns       RFC6762-21-1, RFC6762-22.1-1
#   aaaa        RFC8305-3-1        discard   STATS-8.20-packets/bytesDiscardedOnSend
#   latency     WEBRTC-EXT-16-1    arrival   RFC8888-3-3
#   ecn         RFC6679-7.2.1-7    df        RFC9260-6.9-7 (driver part)
#   mdns-port   RFC6762-5.2-9      symmetric RFC8834-4.7-1
#   alternate   RFC8489-10-2       defend    RFC6762-14-1
#   new         every added test, at HEAD
set -uo pipefail

root=$(git rev-parse --show-toplevel) || exit 2
out=${RUN_AT_OUT:-$root/target/run-at-commits-out}
export RUN_AT_OUT=$out

sd="cargo test -p rtci-stream-driver --all-features"
case "${1:-}" in
mdns-route)
    cmd="$sd --test mdns_virtual_time a_multi_homed_driver_answers_for_each_name_on_the_interface_of_its_address"
    commits="8aa0045f242ae2fd800cd10264b3c6d375c32557 02378d92077014ba8ce65d99a2cc0f92baf18028" ;;
dns)
    cmd="$sd --lib rfc6762_2"
    commits="c1616da99e9ae8d9b6f3f2f8df52947f3584b169 83aae140af418299f6d08f8d1fc86e1754fbe8f9
49144d616008c3fb93bd848a52999e0dac6316f8" ;;
aaaa)
    cmd="$sd --test virtual_time aaaa_and_a_are_asked_together"
    commits="9c88df91dba68543195107782bb5e526fdea3a76 5ab272427be6c62b1491302cd4b27e911c60e965" ;;
discard)
    cmd="$sd --test virtual_time sends_the_socket_refuses_are_counted"
    commits="ec250b38f5b3c81583f4978ca0e7e98855b8f84c c51f60ac464b34b7b6fe67fff9b723c1324d9aee" ;;
latency)
    cmd="cargo test -p rtci --lib webrtc_ext_16_1"
    commits="446a51b1a6fbee19baabbda98a9835b1d20d4c71 0eab46d0a64050a4cfb9374906bea839262cdc5a" ;;
arrival)
    cmd="$sd --test virtual_time a_datagram_is_stamped_when"
    commits="de63245f91f47c99b52a11b5c88700a66b91634e 149673f49ca598f604650fb4233f3b1c790b6667" ;;
ecn)
    # driver-3: re-cut on 69c9a8b9, whose socket test waits for writability (the first pair, on
    # de63245f, failed the head with WouldBlock at the send).
    cmd="{ $sd --lib the_reader_stamps; a=\$?; $sd --test sockets a_received_datagram_reports_the_ecn; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits="69c9a8b96f95c8731ee145db855dea31d96975a6 dc47ab687c4cf0207f4b76710e2ac5571bc2757a
84b6d4c76a3822fdbd564967263009f6971f21ee" ;;
defend)
    cmd="$sd --test mdns_virtual_time a_multi_homed_driver_defends_each_name_on_the_link_of_its_address"
    commits="69c9a8b96f95c8731ee145db855dea31d96975a6 f41517dbd407e1d82dd1f8cddd51f837677a0820
1013b77675bb6444194185a3b516ae86082743a2" ;;
df)
    cmd="$sd --test virtual_time each_datagram_leaves_with_the_dont_fragment"
    commits="378af83dc045bb952964ce58c790bf711a5e617b 65b659ccbf839ac257b927c44bd81d62d557122b" ;;
mdns-port)
    cmd="$sd --test mdns_virtual_time every_mdns_datagram_to_the_group_leaves_from_port_5353"
    commits="d9f6178481c7c667874b3c683b9099a9f53757e6 c85545dd53451e5cc770d45c01fdc4ba62db3e2d" ;;
symmetric)
    cmd="$sd --test virtual_time the_driver_sends_each_datagram_from_the_socket"
    commits="45df115966c112caa31a1f9f8c4b10c794a2fef5 412885540697e959ad883dddcec7d97185a6c71f" ;;
alternate)
    cmd="{ cargo test -p rtci --test turn_dtls an_alternate_servers_certificate; a=\$?; cargo test -p rtci --test turn_resolution a_redirection_back; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits="d9f6178481c7c667874b3c683b9099a9f53757e6 c81335a442f978abd755f0493b7b7ed01acd4526" ;;
new)
    cmd="{ $sd; a=\$?; cargo test -p rtci --lib webrtc_ext_16_1; b=\$?; [ \$a -eq 0 ] && [ \$b -eq 0 ]; }"
    commits=$(git rev-parse HEAD) ;;
*)
    sed -n '2,17p' "$0" >&2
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
