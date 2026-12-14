# Fails (exit 1) when Kani's output shows an unsatisfied `kani::cover!`.
#
# Kani 0.68 reports `VERIFICATION:- SUCCESSFUL` even when a cover cannot be
# satisfied, and a harness whose assumptions contradict each other makes every
# cover unreachable. A satisfied cover is the evidence that a harness reaches
# the case it describes, so every cover must be satisfied. With
# `unfiltered=0` (no harness filter) at least one cover summary is required,
# so a change in Kani's output format cannot silently disable the check.
#
# Input: Kani terse output, whose summaries read
#   ** S of T cover properties satisfied[ (U unreachable)]
/cover properties satisfied/ {
    summaries++
    if (!match($0, /[0-9]+ of [0-9]+ cover properties satisfied/)) {
        bad = 1
        print "kani-covers: unparsed cover summary: " $0 > "/dev/stderr"
        next
    }
    split(substr($0, RSTART, RLENGTH), n, " ")
    if (n[1] + 0 < n[3] + 0) {
        bad = 1
        print "kani-covers: unsatisfied cover: " $0 > "/dev/stderr"
    }
}
END {
    if (unfiltered == 0 && summaries == 0) {
        bad = 1
        print "kani-covers: no cover summary in Kani output" > "/dev/stderr"
    }
    exit bad
}
