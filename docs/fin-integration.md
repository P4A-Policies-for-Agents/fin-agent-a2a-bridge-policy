# Fin integration

This page covers how the bridge calls Fin, how Fin calls back, and how Fin's states become
A2A task states. The code is in `fin-agent-a2a-bridge-flex/src/fin/`
(`client.rs`, `webhook.rs`, `model.rs`, `capabilities.rs`), `src/handlers/send.rs` and
`src/fold.rs`. The public Fin Agent API reference is in the
[Intercom developer docs](https://developers.intercom.com/).

## Outbound calls

- **Host:** chosen by `region` (`api.intercom.io`, `api.eu.intercom.io`,
  `api.au.intercom.io`). It is always HTTPS. The host is registered as a gateway service when
  the policy starts, because PDK policies can only call services registered there.
- **Headers:** `Authorization: Bearer <accessToken>`, `Intercom-Version: <intercomVersion>`,
  `Content-Type: application/json`, `Accept: application/json`.
- **Timeout:** 10 s per call.
- **Bodies are never logged.** Failures are logged with the Fin path and status only.

| A2A action | Fin call | Body |
|---|---|---|
| New task, `mode: conversation` | `POST /fin/start` | `{conversation_id, message:{author:"user", body, timestamp_ms}, user:{id}, response_format?}` |
| New task, `mode: stateless-ask` | `POST /fin/ask` | same |
| Follow-up on an `INPUT_REQUIRED` task | `POST /fin/reply` | same, with the task's `conversation_id` |
| Procedure | `POST /fin/procedures/{id}/run` | `{conversation_id, user:{id}, message:{author, body}}` |
| Escalate a task | `POST /fin/escalate` | `{conversation_id, context}` |
| Escalate without a task | `POST /fin/escalate` | `{user:{id}, context}` |
| Agent card procedures | `POST /fin/capabilities` | `{user:{id}}` |

`user.id` is the resolved caller identity. `body` is the message's text parts joined with
newlines. `response_format` is sent only when `responseFormat` is configured.

### Fin errors

| Fin answer | A2A error |
|---|---|
| 2xx | success (the body is an ack, see below) |
| 401, 403 | `UpstreamAuth` (HTTP 502). Check the token and its scopes. |
| 404 | `TaskNotFound` |
| 429 | `RateLimited`, with Fin's `Retry-After` passed on when it is given in seconds |
| other status | `Upstream` "Fin returned HTTP &lt;n&gt;" |
| timeout, connection failure | `Upstream` "Fin is unreachable" |
| unparsable ack where one is required | `Upstream` "Fin returned an invalid response" |

## One id: taskId = contextId = conversation_id

For a new task the bridge mints the Fin `conversation_id` itself:
`sha256(len-prefixed caller id, len-prefixed messageId)` as hex. It sends that id in
`/fin/start` or `/fin/ask`. Fin uses a caller-chosen `conversation_id` (verified live on
`/fin/start`). The task id is the minted id, and it is also the A2A `contextId`. Fin's ack
must echo it: an ack whose `conversation_id` differs is refused with `UpstreamProtocol`
(reason `UPSTREAM_PROTOCOL`) and nothing is stored. An ack that cannot be parsed is logged and
the task is tracked under the minted id. If a header already exists at the id when the
bridge writes it (a concurrent retry got there first), the stored header is reloaded and its
owner must be the caller; otherwise the request is `TaskNotFound`.

Consequences:

- A webhook only needs `conversation_id` to find its task, so it does not matter which
  replica received the original request or whether any mapping has replicated yet.
- Retrying a new-task `SendMessage` with the same `messageId` by the same caller returns the
  existing task without calling Fin again.
- Two different callers using the same `messageId` get different conversations.
- Follow-ups and procedure runs on an existing task (`taskId` set) are deduplicated by
  `messageId` too: before calling `/fin/reply` (or the procedure endpoint) the bridge checks
  the task's events for a user message with the same `messageId`. If one exists, Fin is not
  called again and the task is returned as it stands, whatever its state. The check runs on
  the events visible to the replica, so a retry that races the first request (before its user
  message is stored or replicated) can still reach Fin twice.

An escalation *without* a task is different: Fin picks the conversation, so the task is
tracked under the `conversation_id` in Fin's ack. That field is required, and its absence is
an `Upstream` error. The minted id is then only a retry key. See the
[escalation claim](architecture/ARCHITECTURE.md#skills-routing) in the architecture
reference.

## Webhooks

Fin delivers answers and status changes as webhooks to `<your-gateway-host><base-path><webhookPath>`
(default path `/fin/webhook`). The path matches with or without the base path.

Handling (`src/handlers/webhook.rs`):

1. **Size:** a body over 1 MiB gets 413 `{"error":"payload too large"}`. On a deployed
   gateway a very large body can be refused earlier by the gateway's own buffer limit, as a
   plain-text 413. An empty body gets 400.
2. **Signature:** the `X-Fin-Agent-API-Webhook-Signature` header (case-insensitive name) must
   be the hex HMAC-SHA256 of the raw body under `webhookSecret`. Bare hex or `sha256=<hex>`,
   any letter case, compared in constant time. A missing or wrong signature gets 401
   `{"error":"invalid signature"}`.
3. **Parse:** fields `event_name`, `conversation_id` and `created_at_ms` (a number, a numeric
   string or an RFC 3339 timestamp).
   - `fin_replied`: `message.body`, `message.format` (default `html`), `message.sources[]`
     (`title`, `type`, `url`) and an optional `status`. An unknown status is ignored.
   - `fin_status_updated`: `status` (required) and an optional `reason`. A status the bridge
     does not know gets 200 `{"ok":true}`, a warning in the log and nothing stored, the same
     as an unknown `event_name`, so Fin does not retry it.
   - `csat_requested`: recorded, with no effect on the task.
   - Any other `event_name` gets 200 `{"ok":true}` and nothing is stored.
   - A malformed known event gets 400 `{"error":"invalid webhook payload"}`.
4. **Store:** the event is appended to this replica's event log for the conversation, then a
   per-event "seen" marker is written. If either write fails the answer is 500
   `{"error":"temporarily unavailable"}`, so Fin can redeliver. The retry is safe because
   events are de-duplicated by id.
5. **Push:** if the marker was new on this replica and the task exists, push notifications
   are sent before the reply. See [streaming-and-push.md](streaming-and-push.md#push-notifications).
6. **Reply:** 200 `{"ok":true}`.

The event id is a hash of the conversation id, `created_at_ms`, the event type and a body
discriminator. A redelivered webhook has the same id.

Events are stored even when no task exists for the conversation. If the Intercom app
delivers webhooks for conversations the bridge did not start, those events sit in storage
until the TTL and are never shown to anyone.

## Status mapping

| Fin status | A2A state |
|---|---|
| `thinking`, `replying` | `TASK_STATE_WORKING` |
| `awaiting_user_reply` | `TASK_STATE_INPUT_REQUIRED` |
| `escalated` | `TASK_STATE_INPUT_REQUIRED` or `TASK_STATE_FAILED` (`escalatedState`) |
| `resolved`, `complete` | `TASK_STATE_COMPLETED`, except while escalated (below) |
| `fin_replied` without a status | `TASK_STATE_WORKING` |
| local user message | `TASK_STATE_WORKING` |
| local cancel | `TASK_STATE_CANCELED` |

- A new task with no events yet is `TASK_STATE_SUBMITTED`.
- Once a task is terminal (`COMPLETED`, `FAILED`, `CANCELED`), later events are ignored.
- In `mode: stateless-ask`, `INPUT_REQUIRED` is reported as `COMPLETED`.
- Each `fin_replied` becomes an agent message in `history` and an artifact named
  `fin-reply`. The artifact id is the event id, the part `mediaType` is `text/html`,
  `text/markdown` or `text/plain` from the reply format, and `metadata.sources` lists the
  cited sources. When the task is `INPUT_REQUIRED`, `COMPLETED` or `FAILED`, `status.message`
  is the last agent message.
- `status.timestamp` is the time of the last event (RFC 3339 with milliseconds).

The full ordering rules are in [state-and-storage.md](state-and-storage.md#the-fold).

## Escalation

`escalate` (see [a2a-operations.md](a2a-operations.md#skills)) calls `/fin/escalate`. Any
2xx counts as success, and the ack body is not read. The bridge then records the user's
message and a local `escalated` status, so the task shows `escalatedState` at once.

**The escalation hold.** Once a task has an `escalated` status, from the bridge or from a Fin
webhook, it stays at `escalatedState` even if Fin later reports `resolved` or `complete`.
This matters because Fin often closes its side right after a handover. Only two things end
the hold:

- a new user message on the task (the task goes back to `WORKING`, and a later close
  completes it normally), or
- `CancelTask`.

Other Fin statuses after the escalation (`thinking`, `replying`, a reply) show their normal
state in between, but do not lift the hold. Escalating an escalated task is a no-op that
returns the current task without calling Fin. With `escalatedState: failed`, the task is
terminal as soon as it escalates.

What the bridge cannot show: whether a human actually picked up the conversation. Fin's
handover happens in the Intercom inbox. The A2A task only knows that Fin accepted the
escalation. Live testing showed Fin closing the conversation about 10 s after an
escalation, which is why the hold exists. See
[decisions.md](decisions.md#adr-3-escalation-hold).

## Procedures

Fin procedures appear as `run_procedure_<id>` skills when Fin's `/fin/capabilities` lists
them. The capabilities call is `POST` with `{"user":{"id":...}}` (verified live on API 2.18).
The response is `{"version", "capabilities":[{name, description, endpoint, method, inputSchema}]}`.
An entry is a procedure when its `endpoint` is `/fin/procedures/{id}/run`.

**Unverified:** the workspaces probed so far listed no procedures. Both the entry shape and the
run endpoint `/fin/procedures/{id}/run` are assumptions. Unknown shapes produce zero
procedures, never an error.

## Cancel

Fin has no cancel endpoint. `CancelTask` only records a local `Canceled` event. The A2A
task is `CANCELED` for every replica, and later Fin events for it are ignored. The Fin
conversation itself carries on, and a human or Fin may still act on it in Intercom.

## API versions

`intercomVersion` sets the `Intercom-Version` header (minimum 2.14, default 2.18). It
affects the Fin calls. Which webhook payload shape Fin sends is decided on the Intercom side
(not verified whether it follows this header or the app's settings). The parser accepts both
shapes:

- **2.15 and earlier:** `fin_replied` carries the closing status itself
  (`awaiting_user_reply` or `complete`).
- **2.16 and later:** every `fin_replied` carries `replying`, and the close arrives as a
  separate `fin_status_updated`. At the same millisecond the reply sorts before the close,
  so Fin's closing words appear before the task settles.

The ack `created_at_ms` has been seen as an ISO string rather than a number. Webhook
timestamps are accepted in both forms.

## Intercom setup

1. **Access token:** create or use an Intercom app with access to the Fin Agent API, and put
   its access token in `accessToken`. A token without Fin access shows up as `UpstreamAuth`
   errors.
2. **Region:** set `region` to the workspace's data region.
3. **Webhook callback:** in the Intercom Developer Hub, set the Fin Agent API webhook callback
   URL to `<your-gateway-host><base-path>/fin/webhook` (or your `webhookPath`). The URL must
   be reachable from the internet over HTTPS.
4. **Signing secret:** once the callback is saved, the Developer Hub shows the webhook
   signing secret. Put it in `webhookSecret` and redeploy or update the policy binding. Until
   it matches, every webhook gets 401, and tasks stay `WORKING` until the wait runs out.
5. **Response format:** leave `responseFormat` unset unless your plan allows it. On some plans
   an explicit value is refused as plan-restricted, which shows up as an `Upstream` error.
6. **Check:** send a `SendMessage`. Within a few seconds the task should reach
   `INPUT_REQUIRED` with Fin's answer.

## Notes from live use

- Fin answers in HTML by default (`text/html` parts with citation markup). Clients that show
  plain text should convert or strip it. Treat the content as untrusted.
- Fin keeps context across conversations for the same `user.id`. A new task for the same user
  can refer back to an earlier one. Tasks are isolated in the bridge, but not on Fin's side.
  See [identity-and-security.md](identity-and-security.md#data-sent-to-fin).
- On a deployed gateway, simple answers settled in about 7 to 17 s.
