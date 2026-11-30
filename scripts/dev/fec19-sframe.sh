#!/usr/bin/env bash
# DIAGNOSTIC (exp/fec-19-sframe, not for merge): encoded_transform_sframe_rtc2rtc's loss test
# with what the receiver read, packet by packet against what was sent, under the default and
# with FlexFEC probe fill off / FlexFEC retransmission (R=1) off.
set -uo pipefail
for v in default RTC_DIAG_NO_PROBE_FILL RTC_DIAG_NO_R1; do
    echo "######## $v"
    if [ "$v" = default ]; then e=(); else e=("$v=1"); fi
    env "${e[@]}" cargo test -p rtci --test encoded_transform_sframe_rtc2rtc sframe_encrypted_frames_survive_loss_through_nack_and_rtx -- --nocapture 2>&1 \
        | grep -E 'SFDIAG|^test |panicked|^Error|left|right' | sed "s/^/$v /"
done
