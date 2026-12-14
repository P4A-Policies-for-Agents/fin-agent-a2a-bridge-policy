# Limitations and known gaps

Each item says whether it comes from the design, from Fin, or is simply unverified.

## Protocol

- **Buffered streaming only.** Streams cover at most 10 s, and all events arrive together at
  the end. There is no incremental relay. See
  [decisions.md](decisions.md#adr-1-relay-streaming-dropped).
- **No `final` flag** on stream status updates. This is correct for A2A v1.0, but clients
  built for v0.3 may wait for `final` and never see it. They must treat the closed connection
  as the end of the stream. See [streaming-and-push.md](streaming-and-push.md#event-shapes).
- **The leading `task` event of a stream has no artifacts.** The answer follows in
  `artifactUpdate` events.
- **A2A v1.0 only.** v0.3 method names and requests without `A2A-Version: 1.0` are refused.
  See [a2a-operations.md](a2a-operations.md#version-negotiation).
- **Text only.** Text parts are joined with newlines and sent to Fin. File and data parts are
  ignored, and a message with no text part is rejected.
- **`contextId` alone does not continue a task.** Without `taskId`, a message starts a new
  task even if it carries a known `contextId`. Send `taskId` to follow up.
- Only `configuration.returnImmediately` is read. Other `configuration` fields are ignored.

## Fin

- **No real cancel.** `CancelTask` only stops the bridge from tracking the task. The Fin
  conversation carries on in Intercom.
- **Context crosses tasks on Fin's side.** Fin keeps context across all conversations of
  the same user id. The bridge isolates tasks per owner, but Fin may refer to an earlier
  task's content in a new one.
- **HTML answers.** Fin answers in HTML with citation markup by default. `responseFormat` can
  change this, but some plans refuse an explicit value.
- **Answers are often split.** One turn can produce several replies, for example an answer
  followed by a closing question. `status.message` is only the last of them. Read `history`
  or `artifacts` for the full answer.
- **Procedures are unverified.** No workspace tested so far had procedures, so the
  capabilities entry shape and the `/fin/procedures/{id}/run` endpoint are assumptions. See
  [fin-integration.md](fin-integration.md#procedures).
- **The escalation outcome is invisible.** The task only shows that Fin accepted the
  escalation, not whether a human picked it up. Live, Fin accepted the escalation call (2xx)
  and closed its side about 10 s later. A human handover in the Intercom inbox was not
  observed end to end.
- **Webhook payload versions.** Which payload shape Intercom sends (2.15 or 2.16+) is decided
  on the Intercom side. The parser accepts both. How the shape is chosen was not verified.

## Timing

- **Long blocking calls are unverified.** Blocking `SendMessage` calls of 16.8 s and 31.5 s
  completed on a deployed gateway. Past about 31 s the gateway or an intermediate proxy may
  cut the response. Use `returnImmediately` and polling or push for long tasks.
- **A follow-up can outlast the blocking window.** A blocking follow-up returns as soon as
  Fin's close arrives. On one live run the close came after more than 50 s, as `resolved`
  rather than `awaiting_user_reply`, so the call returned `WORKING` at `maxBlockMs` and the task
  became `COMPLETED` later. Nothing was lost: `GetTask` showed the full history. Poll
  `GetTask` or use push when you need the final state.
- **Configuration changes are slow to apply.** They took about 40 to 47 s to take effect on a
  deployed gateway.
- **Replication delay between replicas is unmeasured.** A webhook that lands on another
  replica becomes visible after gossip. The polling wait tolerates that, but the delay itself
  has not been measured.

## State

- **Clock skew.** Fin events carry Fin's timestamps and local events carry the gateway clock.
  A large skew can misorder a user message and a Fin reply. See
  [state-and-storage.md](state-and-storage.md#consequences).
- **Same-millisecond close.** A user message in the same millisecond as Fin's close, on a
  task that is not escalated, is ignored: the close completes the task first.
- **TTL.** All state expires after `taskTtlMs`. There is no explicit delete, and no archive.
- **Unknown conversations.** Webhook events for conversations the bridge did not start are
  stored until the TTL.
- **Event cap: 500 events per task per replica.** Past it, new user messages and cancels
  are `InvalidParams`, and new Fin webhook events for the task are acknowledged but dropped,
  so the task stops changing. Start a new task for a conversation that long.
- **ListTasks lists at most the newest 200 tasks per user per replica.** Older tasks drop
  out of the index (they stay readable with `GetTask` until the TTL). Order is newest
  created first, not most recently updated, and the `status` filter applies within each page,
  so a filtered page can be short.
- **Not encrypted at rest.** Task content and push credentials sit in the gateway store in
  clear text.

## Push

- **Pushes carry status, not artifacts.** Call `GetTask` after a settled push to read the
  answer.
- **Duplicate pushes.** One push per new webhook event, even when the state did not change
  (for example `WORKING`, `WORKING`, `INPUT_REQUIRED`). Fin redeliveries that land on another
  replica push again.
- **One attempt, 2 s timeout.** There are no retries, and the 2 s are added to the webhook
  reply.
- **Local changes do not push.** A cancel, the user's own message and a bridge-recorded
  escalation send no push.
- **Dead configs.** A config whose host was removed from `pushAllowedHosts` is still listed,
  but it is never delivered.
- At most 5 configs per task.

## Limits and guards

- **The rate cap is best-effort.** `maxNewConvPerUserHour` sums per-replica counters, and the
  counts converge through gossip. Concurrent replicas can briefly allow more than the cap.
  Storage errors fail open.
- **A retry after a failed task write can call `/fin/start` twice.** A new task calls Fin
  first and then writes its header. If Fin accepted the call and the header write failed, the
  client sees an error, and a retry with the same `messageId` calls `/fin/start` (or
  `/fin/ask`, or the procedure run) again with the same conversation id. How Fin handles a
  duplicate start for an existing conversation id has not been verified.
- **Escalation retries can double-escalate.** A user-only escalation (no task) is guarded
  by a claim record. A retry after 30 s, while the first call's outcome was never recorded,
  calls Fin again. Two replicas retrying at the same moment can both call Fin, because a
  claim is only atomic within one replica.
- **Agent card cost.** With `discoveryUserId` set, a card request whose cache is cold calls
  Fin's capabilities endpoint. A failed fetch is remembered for at most 30 s.
- **Body size.** Requests over 1 MiB are rejected. On a deployed gateway, a large webhook
  body was refused by the gateway with a plain-text `413` before the policy saw it.

## Operations and security notes

- **Registry growth with per-restart replica ids.** Each live write refreshes the replica
  registry's TTL, and a registered id is never removed. If the gateway reports a new instance
  name on every restart (for example per-pod names), dead ids accumulate and every read fans
  out over all of them, so read cost grows over time. Stale entries are not skipped yet.
- **TLS for self-registered services (Flex 1.13).** A `tls-outbound` binding has no effect on
  services the policy registers itself (the Intercom service and the push host services). They
  use the system CA bundle, so push receivers need publicly trusted certificates. A private or
  self-signed CA cannot be trusted, and validation cannot be turned off.
- **Replay of a genuine webhook.** The dedupe marker is per replica and expires with the
  TTL, and the event time is not checked. A replay that reaches another replica, or one that
  arrives after the marker expired while the event list still lives, can re-send push
  notifications for that task. It cannot change task state.
- **Fin call volume from the cards.** The extended card makes an uncached capabilities call
  per request, and the public card has no single-flight lock on expiry. Rate-limit the card
  paths with a gateway policy.
- **Any procedure id is runnable.** `run_procedure_<id>` accepts any syntactically safe id,
  not only the procedures advertised to the caller. Authorization rests on Fin.
- **Plaintext at rest.** Push secrets (tokens and credentials) and conversation content are
  stored unencrypted in the remote data storage, bounded by `taskTtlMs`. PDK data-store
  encryption is experimental and is not enabled.
- **No minimum strength for `webhookSecret`.** Any non-empty value is accepted after
  trimming. Use a long random secret from the Developer Hub.
- **Push is a confused deputy within allowed hosts.** A client chooses the path, query,
  `Authorization` value and notification token sent to an allow-listed host, from the
  gateway's egress address. Do not list hosts that trust the gateway's address.
- **Per-request storage read and pass-through.** Every request, including pass-through and
  card requests, first checks that this replica is registered. Non-card traffic that is not
  A2A goes to the upstream, which should be a harmless sink.
