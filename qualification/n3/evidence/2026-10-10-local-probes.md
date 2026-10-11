# Local restore and full-stop probes, 2026-10-10

These are exploratory results from macOS on arm64, recorded in the adjacent JSON
report. They establish no N=3 support or formal scenario acceptance. Source was
the reviewed upstream reconciliation candidate plus the pending lane-B reland,
with the harness changes in this branch. The JSON records binary and report
hashes; raw process logs and data remain in the ignored evidence directory.

| Probe | Result |
|---|---|
| A-10, Rahi features, split | 1/1 passed |
| A-10, Rahi features, co-located | 1/1 passed |
| A-10, Rauthy features, split | 1/1 passed |
| A-10, Rauthy features, co-located | 1/1 passed |
| A-10, one Rahi and one Rauthy cluster, split | 1/1 passed |
| Negative control, Rahi split, one-second SIGTERM grace | Failed as expected: all six nodes forced out |
| Local S3-compatible N=1, Moto 5.1.14 | All five phases passed |

Each positive A-10 run started two independent three-voter clusters with SQLite
and disk-backed cache groups under `LogSync::Immediate`. Twelve writes were
acknowledged, then read through every member before and after stopping all six
processes and restarting on the same data. Each group's membership log id stayed
unchanged, and all twelve SIGTERM stops per run were confirmed graceful. The
recorded durations describe these probes only; they do not set consumer graces
or pass A-9. Every invocation reports `counts_as_qualification: false`.

The S3 probe uploaded an encrypted image, restored it in a separate process,
proved that the same instruction did not erase a later write on another restart,
refused a missing object, and proved that this refusal preserved the database.
The test creates an isolated loopback emulator and disposable credentials. It
uses no real-provider credentials. This does not pass R-1 to R-8, A-12, or
fresh-cell multi-node restore.

The first four positive A-10 probes and the negative control used the original
A-10 harness binary. The mixed-cluster probe used the rebuilt harness after the
proxy-listener test race was fixed. Both hashes are recorded. Node production
behavior was unchanged between these harness builds.

Formal acceptance still needs the proposal's owner decisions, the remaining
scenarios, consecutive run counts, and the named Linux/Kubernetes and transport
security stages. Real-provider S3 needs an approved target and credentials made
available through that environment. No release or dependency pin changes here.

Validation passed: 270 Rust tests and the ordinary cluster suite (real S3
skipped), 12 harness and two protocol tests, clippy for the harness/protocol and
both consumer node profiles, formatting, spec freshness and coupling. The full
suite ran before the test-only snapshot fixture merge from PR #64. The focused
snapshot-rejection regression passed again on the merged candidate.

Remaining gates are explicit: a human marks PR #64 Ready for Review manually,
then its AI review can run; this new branch needs local human review before a
PR. Formal execution needs the proposal's D-2/D-3/D-4 decisions and the approved
provider/environment details. The restore identity/export decisions and later
transport-security decisions still govern their dependent implementation lanes.
