# Resident control: host-only safety slice

This design is deliberately not a resident process or a controller integration. The
existing foreground stdin bridge has its own EOF and malformed-input semantics;
neither it nor `command listen` is changed. `status` remains an offline,
non-atomic projection, and `AgentWatch` is a separate supervision record.

The slice models a single host-owned worker with explicit process/worker and
project/goal/task/loop/attempt identities. It starts at a quiescent boundary;
dispatch is permitted only while running and after the host has polled its command
source at that boundary. A poll error, corrupt command, EOF, or termination
request prevents further dispatch. This is a contract for an embedding host, not
an OS signal handler, persistence mechanism, process liveness proof, or replay.

During an in-flight operation a pause or cancel is only pending: the host must
wait for the operation to return before applying it at a boundary. A termination
or source failure prevents dispatch immediately and becomes failed at the next
boundary; it does not claim the in-flight operation was interrupted. Resume is
valid only when paused. Terminal states cannot be restarted. Command identity is
checked against all provided lineage fields; unsupported or invalid transitions
fail closed. No model, tool, or external effect is executed by this module.

Cancellation and failure are independent observed facts; failure takes precedence
in the status when both occur. A `terminate` call after cancellation records
failure without erasing cancellation. Poll processes the supplied batch in order,
including a valid cancellation after a bad command. Once a poll has returned with
terminal status, subsequent polls do not read the source: unread commands are not
observed or retained by this state machine. During an in-flight operation, failure
does not end the operation or prevent the host from polling a later cancellation.
`PartialFailure` carries commands decoded before a later failure in the same poll;
the state machine records both the decoded commands and the failure. It does not
claim that an unread command after a corrupt tail was received or preserved.

The host reports each returned operation as succeeded, failed, or uncertain.
Failure and uncertainty both stop dispatch; the exact outcome remains visible.
An operation return clears `in_flight` even if cumulative usage is absent or
regresses. In that case the last accepted usage is retained, accounting becomes
pending and the worker fails closed. A separate settlement accepts only a
nondecreasing cumulative value, never repeats the operation, and cannot clear
failure or authorize dispatch.

The worker preserves its supplied usage counter and only accepts monotonic usage
updates, including on cancellation or failure. It has no authority to reconstruct
budgets, deduplicate durable commands, acknowledge inbox entries, or recover
after a process restart. A fresh process must reconcile durable events, command
receipts, budgets, attempts and uncertain side effects before any future worker
may dispatch. `new` cannot distinguish a restart from a fresh run: enforcing
that reconciliation is the embedding host's responsibility. There is no automatic
replay or recovery implementation here.

Future integration must bind command consumption and controller/audit updates to
a crash-consistent protocol, handle competing workers and fencing, supervise OS
signals, define EOF policy for each source, publish a live status with freshness,
and test in-flight effects and budget accounting. Streaming and live control are
not delivered by this slice.
