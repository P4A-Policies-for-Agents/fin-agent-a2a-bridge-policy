# Streaming and push notifications

## Streaming is buffered

A PDK policy that answers a request itself can send exactly one complete response body. The
spike that tried real incremental relay failed (S5, see
[agent-notes/2026-12-13-s5-streaming.md](agent-notes/2026-12-13-s5-streaming.md) and
[decisions.md](decisions.md#adr-1-relay-streaming-dropped)). So streaming in this bridge is
**buffered**: the policy waits for a bounded window, then returns one `text/event-stream`
body that replays the A2A v1.0 event sequence for that window. The agent card still says
`capabilities.streaming: true`, and its description explains the buffering.

| Call | Waits | Body |
|---|---|---|
| `SendStreamingMessage` / `POST <base>/message:stream` | Until the task settles, at most the **window** (0 with `configuration.returnImmediately: true`) | Task snapshot, one artifact update per artifact, then a status update |
| `SubscribeToTask` / `POST <base>/tasks/{id}:subscribe` | If the task is not settled at the start: until it settles, at most the window. If it is already settled (`INPUT_REQUIRED`): no wait. | The start snapshot as above, then what changed by the end of the wait |
| `SendMessage` (blocking, for comparison) | Until settled, at most `maxBlockMs` | One JSON response |

- **Window** = `min(10000 ms, maxBlockMs)`. "Settled" means `INPUT_REQUIRED`, `COMPLETED`,
  `FAILED` or `CANCELED`.
- `SubscribeToTask` on a terminal task (`COMPLETED`, `FAILED`, `CANCELED`) is
  `UnsupportedOperation` "task is in a terminal state". Use `GetTask` instead.
- Every error is raised before the body is built, so an error is a plain JSON error
  response (see [a2a-operations.md](a2a-operations.md#errors)), never an SSE error frame.
- Response headers: `content-type: text/event-stream`, `cache-control: no-cache`. The body
  is written once, so the first and last events reach the client at the same moment (observed
  live: a stream settled in 8 to 10 s, then all events arrived together followed by a clean
  end of stream).

**Following a long task.** If a stream ends while the task is still `WORKING`, call
`SubscribeToTask` again (or `GetTask`). Each call covers at most one more window.

**Why 10 s.** S5 measured a default 15 s gateway response timeout on proxied traffic.
Keeping streams under 10 s means they work on a gateway with default settings. A blocking
`SendMessage` on a deployed gateway was **not** cut at 15 s (observed 16.8 s and 31.5 s). The
likely reason is that the policy answers itself and never calls the upstream. Behaviour past
about 31 s on a deployed gateway is **unverified**.

### Event shapes

Each event is one SSE frame: `data: <json>` followed by a blank line. There are no `event:`
or `id:` lines.

- **HTTP+JSON** frames are a bare `StreamResponse`.
- **JSON-RPC** frames wrap it: `{"jsonrpc":"2.0","id":<request id>,"result":<StreamResponse>}`.

`StreamResponse` holds exactly one member: `task`, `artifactUpdate` or `statusUpdate`. This
bridge never emits a bare `message`.

An HTTP+JSON stream for a task that settled within the window:

```
data: {"task":{"id":"<task-id>","contextId":"<task-id>","status":{"state":"TASK_STATE_INPUT_REQUIRED","timestamp":"...","message":{...}},"history":[...]}}

data: {"artifactUpdate":{"taskId":"<task-id>","contextId":"<task-id>","artifact":{"artifactId":"<event-id-1>","name":"fin-reply","parts":[{"text":"<p>...</p>","mediaType":"text/html"}]},"append":false,"lastChunk":true}}

data: {"artifactUpdate":{"taskId":"<task-id>","contextId":"<task-id>","artifact":{"artifactId":"<event-id-2>","name":"fin-reply","parts":[{"text":"<p>Is that what you were looking for?</p>","mediaType":"text/html"}]},"append":false,"lastChunk":true}}

data: {"statusUpdate":{"taskId":"<task-id>","contextId":"<task-id>","status":{"state":"TASK_STATE_INPUT_REQUIRED","timestamp":"...","message":{...}}}}

```

Notes:

- The leading `task` event has its **artifacts removed**. They follow as `artifactUpdate`
  events. A client that reads only the first event sees no answer.
- Each Fin reply is its own artifact (`append: false`, `lastChunk: true`). Fin often splits one
  answer into several replies, for example the answer and then "Is that what you were looking
  for?".
- In a `SubscribeToTask` diff, only artifacts that are new since the start are sent, followed
  by one status update if the state changed or new artifacts were sent.
- **There is no `final` field on `statusUpdate`.** That matches A2A v1.0: its
  `TaskStatusUpdateEvent` has only `taskId`, `contextId`, `status` and an optional `metadata`
  (`specification/a2a.proto` at tag `v1.0.0` of the A2A repository). v1.0 marks the end of a
  stream by closing it. Clients written for v0.3, which waited for `final: true`, must
  instead rely on the connection closing, or on the state not being `WORKING`.

## Push notifications

Push lets a client receive task status updates at an HTTPS URL instead of polling.

### Enabling it

Set `pushAllowedHosts` in the policy configuration (see
[configuration.md](configuration.md#push-and-streaming)). Each entry is registered as an
outbound gateway service when the policy starts. PDK 1.11 cannot register services while
handling a request, so a host must be on the list in advance. With an empty list push is
disabled: all four push config methods (Create, Get, List, Delete) answer
`PushNotificationNotSupported` (JSON-RPC -32003; HTTP+JSON 400 `UNIMPLEMENTED`, reason
`PUSH_NOTIFICATION_NOT_SUPPORTED`), and the card says `pushNotifications: false`. While push
is enabled, a URL whose host is not on the list is `InvalidParams`. On a deployed
gateway, a configuration-only update that added or removed a host took about 40 to 47 s to
take effect, even though the deployment reported "applied" after about 10 s.

### Config CRUD

The operations are listed in [a2a-operations.md](a2a-operations.md#push-notification-configs).

- A config needs an owned task, so create the task first. `SendMessage` with
  `returnImmediately: true` and then Create works.
- `url` must pass the SSRF checks and be on the allow-list (an exact host match; a subdomain
  is not enough). See [identity-and-security.md](identity-and-security.md#push-notification-ssrf-controls).
- `id`: 1 to 128 characters of `[A-Za-z0-9-_.~]`, or omitted to get a generated 24-hex-digit
  id. Creating with an existing id replaces that config.
- `token` (sent as `X-A2A-Notification-Token`) and `authentication` (`{"scheme":"Bearer",
  "credentials":...}`, sent as `Authorization: Bearer <credentials>`) are optional.
- At most 5 live configs per task.
- Get, List and the Create response never return `token` or `credentials`.
- Get on an unknown config id is `TaskNotFound`. Delete of an unknown id returns `{}`.
- A stored config outlives a later change to the allow-list. It is still listed, but it is
  not delivered once its host is removed.

### When pushes fire

- **Only on Fin webhooks.** Each webhook event seen for the first time on the receiving
  replica triggers one push to every live config of the task, carrying the task's current
  status.
- **Local changes do not push.** The user's own message, `CancelTask` and a bridge-recorded
  escalation produce no push. The caller already has the result.
- **Duplicates on unchanged state.** A push goes out for every new event, even when the
  folded state did not change. A typical turn produces `WORKING`, `WORKING`,
  `INPUT_REQUIRED` (observed live). A `csat_requested` event, or an event after the task is
  terminal, also pushes the unchanged status.
- **Redelivery across replicas.** De-duplication is per replica, so a Fin redelivery that
  lands on another replica pushes again.
- Receivers should be idempotent, and should compare `status.state` and `status.timestamp`
  rather than count pushes.

### Delivery

```http
POST /a2a-hook?any=query HTTP/1.1
Host: hooks.example.com
Content-Type: application/json
Authorization: Bearer <credentials>
X-A2A-Notification-Token: <token>

{"statusUpdate":{"taskId":"<task-id>","contextId":"<task-id>","status":{"state":"TASK_STATE_INPUT_REQUIRED","timestamp":"...","message":{...}}}}
```

- The body is a bare `StreamResponse` with only `statusUpdate`, with no JSON-RPC envelope and
  no artifacts. `status.message` is Fin's **last** reply, often a closing prompt rather than
  the answer. Call `GetTask` after an `INPUT_REQUIRED` or `COMPLETED` push to read the answer
  from `history` or `artifacts`.
- All pushes for an event start together. Each has a 2 s timeout and is tried once. Any 2xx
  counts as delivered. Failures are logged by task id, config id and failure class.
- Pushes go out before the webhook reply to Fin, which adds up to 2 s to that reply. Push
  results never change the reply.
- The URL is checked against the current allow-list again before each delivery.

Push delivery was verified end to end on a deployed gateway: token, bearer credential and
query string all arrived, and pushes arrived before the blocking `SendMessage` returned.
