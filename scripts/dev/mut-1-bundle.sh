#!/usr/bin/env bash
# The mutation bundle of the test audit's package 2 (conf/mut-1-weak-tests-and-mutation-gate),
# in one CI run: for each group, scripts/dev/run-at-commits.sh runs scripts/dev/mut-1-run.sh
# <group> at the unmutated base and at every commit of the group's mutation branch (each
# commit's tree is the base plus one mutation). The run is green only when the base passes
# (exit 0: every named test ran and passed) and every mutation is caught (exit 1: every named
# test ran and one failed); a hollow run (3), a build failure (4) or a surviving mutation (0)
# turns it red.
#
#   bash scripts/dev/mut-1-bundle.sh [group ...]     (default: all nine groups)
#
# Dispatch with agent-test.yml, expect: pass. The commits are pinned here.
set -uo pipefail

BASE=339a0b40476b40d6615c155698e1ef3a0268f8db

# group: the commits of mut/mut-1-<n>, oldest first, each "<sha>:<mutation id>"
commits_of() {
    case "$1" in
        stun) echo "05812dd776d81996710919678dfe2c6487998d35:M1 a2ef52ba6c1b31fe9a2dd47c26f37d308d14b6ac:M10" ;;
        rtp) echo "043f8b6665b27b37e769c5e51502d14a80210f43:M2 c5000d4e1e45627c9523a45157e03559620c1d1b:M11" ;;
        srtp) echo "c3567d67af2870166b591f18f4dc9bd5d693651e:M3" ;;
        dtls) echo "8d5926a8f6f715768099e502cac9a3b809bb9c33:M4 72f90a7c05ed590e5590eed16f1e86c1dd7e98d6:M5a a310e080c29b1942682dd2157f4bc0c3f6e4ecbf:M5b 30adde760fa27ab62e504ccbe56b1c5cc8bf7f29:M5c 481948bc039e6cb5d2cb65878cc53de507444a74:M5d 5989c15f54ab85af06b460189dad48cf894990ff:M5e 8263c7e4ffca87d0a68308d57993612a7ed6b5ce:M6" ;;
        sctp) echo "231ba2bfca7f38607a441824432a4a998011ae66:M7" ;;
        ice) echo "90cd4070161e2a7367ca32d4b7573700a2365307:M8 7e27176bc4c3bb6c2f6cb71cdaf734aafc073403:M9" ;;
        rtcp) echo "31adaaa87abc27b5473efa80dd93c22ef1472646:M12 c4221310349bd343f3543a33fa7aed811a3374ff:M13" ;;
        interceptor) echo "c900fa6a5cc05962a421aca96862cd7065fa8a1c:M14 0b76e16fe3a43a2a705f758d05475b18268b20eb:M15" ;;
        root) echo "5be9328ab3b30acd59f5ae44e150a33fd7c404e3:M16 225a706a21aae086f875bde6e4a39df24e9a4274:M17 f894af43d1849b97e1d3ca3fdd70d4ce99668802:M18 1022aaaa956c4d55853d148a74fe692a23c1e192:M19" ;;
        *) return 1 ;;
    esac
}

groups=("$@")
[ ${#groups[@]} -gt 0 ] || groups=(stun rtp srtp dtls sctp ice rtcp interceptor root)
here=$(cd "$(dirname "$0")" && pwd)
results=()
bad=0
for group in "${groups[@]}"; do
    list=$(commits_of "$group") || { echo "unknown group $group" >&2; exit 2; }
    shas=()
    for entry in $list; do shas+=("${entry%%:*}"); done
    out=$(bash "$here/run-at-commits.sh" "bash scripts/dev/mut-1-run.sh $group" "$BASE" "${shas[@]}" 2>&1)
    echo "$out"
    verdict_of() { echo "$out" | awk -v sha="$1" '$1 == "VERDICT" && $2 == sha { print $4 }' | tail -1; }
    status=$(verdict_of "$BASE")
    if [ "$status" = exit=0 ]; then
        results+=("MUT-1 $group base ${BASE:0:12}: passes (ok)")
    else
        results+=("MUT-1 $group base ${BASE:0:12}: ${status:-not run} (WRONG: the strengthened tests must pass unmutated)")
        bad=1
    fi
    for entry in $list; do
        sha=${entry%%:*}
        status=$(verdict_of "$sha")
        if [ "$status" = exit=1 ]; then
            results+=("MUT-1 $group ${entry##*:} ${sha:0:12}: caught (ok)")
        else
            results+=("MUT-1 $group ${entry##*:} ${sha:0:12}: ${status:-not run} (WRONG: 0 survived, 3 hollow, 4 build)")
            bad=1
        fi
    done
done
echo
printf '%s\n' "${results[@]}"
exit "$bad"
