+++
id = "handling-errors"
title = "Handling Errors"
description = "Typed errors, fail-loud propagation, actionable messages, and lifecycle-bounded idempotent retries."
delivery = "auto"
tier = "coding_core"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security"]
+++

- Fail loud: every unhandled error condition must propagate as an explicit typed error. Never swallow failures or discard a good value on a transient error.
- Return typed errors naming the failed operation and wrapping the underlying cause (`source()`) so callers can match structurally. Convert errors to text only at display or logging boundaries.
- Never flatten typed causes into plain strings inside error variants.
- Report success only from confirmed outcomes. Pass failures across process or FFI boundaries as typed data, never as unwinding panics or exceptions.
- Tear down peers, child processes, or remote resources only on real lifecycle or fatal signals (process exit, closed transport, dropped handle, invalid protocol stream), never merely because they are slow.
- Show an error to a person only when automatic recovery cannot resolve it and human action is required. Otherwise recover automatically or continue without the optional component.
- Give every displayed error a real next step from one central error-formatting source: explain how the user can fix a user-correctable cause, or state that an internal failure was recorded and what the user can try or where to check status.
- Log every internal failure and every failed retry attempt, and always return failures to waiting callers instead of only logging them on one side.

## Retries and fallbacks
- Automatically retry only failures known to be temporary (transient busy/network errors) on operations that are safe to repeat (read-only or protected by a durable idempotency key).
- Never auto-retry validation refusals or unclassified errors; surface them immediately with a next step.
- Display active retries as progress with attempt count, never as an error, and let waiting users cancel them.
- Honor remote retry timing (`Retry-After`); otherwise use randomized backoff bounded by the operation's lifecycle or cancellation condition, never an arbitrary fixed retry count or constant timeout.
- Give every unwatched retry an explicit stop condition tied to when the result is no longer needed.
- When an external system rejects an optional request feature, degrade cleanly without that feature and show a visible note that it was omitted.
