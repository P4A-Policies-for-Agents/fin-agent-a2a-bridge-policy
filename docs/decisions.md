# Decision log

Short records of the design decisions that shape the bridge. Each one gives the context,
the decision and its consequences. Deeper rationale is in
[architecture/ARCHITECTURE.md](architecture/ARCHITECTURE.md) and the spike notes in
[agent-notes/](agent-notes/).

## ADR-1: Relay streaming dropped

**Context.** A2A streaming ideally sends each Fin reply as it arrives. Fin answers by webhook,
so a streaming response would have to stay open and receive events written by another
request. Spike S5 ([agent-notes/2026-12-13-s5-streaming.md](agent-notes/2026-12-13-s5-streaming.md))
tested this on Omni Gateway with PDK 1.11:

- With PDK APIs alone, a response stays buffered until the upstream stream ends.
- Incremental writes worked only through a raw proxy-wasm hostcall outside the PDK API.
- They could only be triggered by an upstream heartbeat. Writing from a timer crashed the
  WASM VM.
- The connection needed a dedicated upstream that holds the stream open, plus a raised
  response timeout (15 s by default).

**Decision.** Only `buffered` streaming is offered. `streamingMode: relay` is rejected at
configure time.

**Consequences.** Streams replay the events of a bounded window in one body (ADR-4). The
policy needs no streaming upstream and no timeout policy. Revisit when the PDK supports
writing a response body from a timer or another request.

## ADR-2: Caller identity defaults to the authenticated principal

**Context.** Fin needs a stable user id, and the bridge scopes every task to its owner. An
early version read the id from a client header, which let any client impersonate any user.

**Decision.** `userIdExpr` defaults to `authentication.principal`, set by an authentication
policy that runs earlier. The header form stays an explicit opt-in, for deployments where a
trusted upstream sets the header. A request without a usable identity is rejected. The
bridge never falls back to a shared or anonymous id.

**Consequences.** An authentication policy is effectively required (see
[deployment.md](deployment.md#companion-policies)). The principal must identify the end user.
An application-level principal merges all users of that app into one Fin user, and one task
owner. See [identity-and-security.md](identity-and-security.md#caller-identity).

## ADR-3: Escalation hold

**Context.** After an `escalate`, Fin hands the conversation to human support. Live testing
showed Fin then closing its side (`resolved`/`complete`) within about 10 s. Folding that close
normally would mark the task `COMPLETED` while a human may still be about to answer.

**Decision.** Once a task has an `escalated` status, it keeps `escalatedState` through any
later Fin close. Only a new user message (which reopens the task) or `CancelTask` ends the
hold. At the same millisecond, closes sort after other events and user messages sort after
closes, so the result does not depend on event ids.

**Consequences.** An escalated task is not terminal by default (`input-required`), so the
client can keep talking. A client that waits for `COMPLETED` after an escalation waits until
the TTL. See [fin-integration.md](fin-integration.md#escalation) and
[state-and-storage.md](state-and-storage.md#the-fold).

## ADR-4: Buffered stream window of 10 s

**Context.** Spike S5 measured a 15 s default response timeout on proxied traffic. A
buffered stream must finish before any such cut.

**Decision.** A stream waits at most `min(10 s, maxBlockMs)`, and 0 with `returnImmediately`.
`SubscribeToTask` lets a client continue for another window.

**Consequences.** Streams work without changing gateway timeouts. Long Fin turns need more
than one `SubscribeToTask`, or polling, or push. Blocking `SendMessage` keeps `maxBlockMs`
(default 30 s), which was observed to complete past 15 s because the policy answers itself.

## ADR-5: Event-sourced state, per-replica keys, no deletes

**Context.** Webhooks and client calls can land on different replicas. The PDK remote store
replicates by gossip, where CAS is only atomic within one replica and deletes can resurrect.

**Decision.** Every fact is an immutable event in a per-replica list (`pod:{replica}:...`).
Task state is a pure fold over all replicas' events. Nothing is deleted: removal is data
(tombstones, cancel events), and the TTL cleans up.

**Consequences.** Replicas never lose each other's writes, and webhook order does not
matter. Reads cost one key per replica. Uniqueness guarantees that span replicas (rate cap,
escalation claim) are best-effort. See [state-and-storage.md](state-and-storage.md).

**Assumption.** Each replica reports a distinct id. Two pods of one gateway registration
reported distinct ids on a Flex 1.15.0 private-space gateway. Other deployment types were not
checked, and a gateway that reports one id for several pods would break the per-replica
isolation this decision relies on.

## ADR-6: One id for task, context and Fin conversation

**Context.** Fin's `/fin/start` accepts a conversation id chosen by the caller (confirmed
live). The bridge must map a retried `SendMessage` to the same task and avoid opening a
second paid Fin conversation.

**Decision.** A new task's id is the SHA-256 of the caller id and `messageId`. It is used as
the Fin `conversation_id`, the A2A task id and the `contextId`. The only exception is a
user-only escalation, where Fin picks the id and a claim record maps the retry to it.

**Consequences.** Retries are idempotent without extra state. The `contextId` always equals
the task id, so a message whose `contextId` differs from its `taskId` is rejected. See
[fin-integration.md](fin-integration.md#one-id-taskid--contextid--conversation_id).

## ADR-7: `responseFormat` omitted by default

**Context.** Some Intercom plans refuse an explicit `response_format` (`markdown` or
`text`), but accept requests that leave it to Fin's default.

**Decision.** `responseFormat` has no default. When it is unset, the field is not sent, and
Fin answers in its default format (HTML so far).

**Consequences.** Out of the box, answers are `text/html`. Set `responseFormat` only if your
plan allows it.
