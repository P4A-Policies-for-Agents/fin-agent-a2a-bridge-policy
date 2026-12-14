# Fin Agent A2A Bridge: architecture

An Omni Gateway policy that exposes Intercom's Fin Agent API as an **A2A v1.0**
agent (JSON-RPC and HTTP+JSON bindings; no v0.3, no gRPC). Split-model PDK 1.11.0
project: `fin-agent-a2a-bridge-definition` (schema) and `fin-agent-a2a-bridge-flex`
(implementation). Code and config keep the "Flex" naming used by the toolchain.

## Findings that shape the design

1. **Fin is asynchronous.** `/fin/ask|start|reply|procedures/{id}/run` acknowledge with
   `status: thinking`. Answers arrive as signed webhooks (`fin_replied`,
   `fin_status_updated`, `csat_requested`) with no ordering or retry guarantees.
2. **A request can wait.** `Timer::sleep` lets a filter hold a request and poll shared
   storage, so a blocking `SendMessage` can dispatch to Fin and wait (bounded) for the
   webhook-written state.
3. **Streaming.** A policy that answers locally can only send one complete response, and
   real incremental relay failed its gate (spike S5, see
   `docs/agent-notes/2026-12-13-s5-streaming.md`). Streaming is therefore buffered only:
   `SendStreamingMessage` and `SubscribeToTask` wait up to 10 s (capped by `maxBlockMs`) and
   return one SSE body replaying the v1.0 event sequence collected in that window.
   `SubscribeToTask` lets a client follow a running task across windows.
4. **Gossip storage hazards.** Remote `DataStorage` is eventually consistent: no
   delete-then-recreate, CAS is local to a replica.
5. **The webhook may land on a different replica** than the one that handled
   `SendMessage`, possibly before any task mapping replicated.

## Request routing (one filter, classify in order)

1. `GET /.well-known/agent-card.json`: v1.0 Agent Card (no version gate).
2. `POST <webhookPath>` (default `/fin/webhook`): webhook handler, HMAC-gated, never version-gated.
3. A2A traffic requires `A2A-Version: 1.0` (header or `?A2A-Version=1.0`); otherwise
   `VERSION_NOT_SUPPORTED` (`-32009`). Legacy method names (`message/send`, `tasks/get`, ...)
   yield `METHOD_NOT_FOUND`. No v0.3 fallback.
4. JSON-RPC errors are HTTP 200 in-band with `error.data` a single-element
   `google.rpc.ErrorInfo` array. HTTP+JSON errors use the native status and a
   `google.rpc.Status`. Non-A2A paths pass through.

## Operation mapping

| A2A v1.0 | Behaviour |
|---|---|
| `SendMessage`, new task | `/fin/start` (`/fin/ask` when `mode=stateless-ask`); `taskId = contextId = Fin conversation_id` |
| `SendMessage`, task in `INPUT_REQUIRED` | `/fin/reply`; terminal task is rejected as unsupported |
| skill = procedure / escalate | `/fin/procedures/{id}/run` / `/fin/escalate`, chosen via `message.metadata.skillId`; see [Skills routing](#skills-routing) |
| blocking vs `returnImmediately` | blocking waits up to `maxBlockMs`, then returns the current task |
| `SendStreamingMessage`, `SubscribeToTask` | buffered SSE: events collected within a 10 s window (capped by `maxBlockMs`); `SubscribeToTask` on a terminal task is unsupported |
| `GetTask`, `ListTasks`, `CancelTask` | fold stored events; cancel is a local `CANCELED` marker (Fin has no cancel API) |
| `*TaskPushNotificationConfig` | Create/Get/List/Delete on per-replica push-config records; see [Push notifications](#push-notifications) |
| `GetExtendedAgentCard` | public card plus `/fin/capabilities` skills for the caller's user id; see [Agent Card](#agent-card) |

Status map: `thinking|replying` to `TASK_STATE_WORKING`; `awaiting_user_reply` to
`TASK_STATE_INPUT_REQUIRED`; `escalated` to `INPUT_REQUIRED` or `FAILED` (config
`escalatedState`); `resolved|complete` to `TASK_STATE_COMPLETED`, except after an
escalation (below).

Escalation is sticky: once the event log holds an `escalated` status the task is held
escalated, and a later `resolved` or `complete` (Fin closing its side after the handover)
does not complete it; it keeps the `escalatedState` state. Only a user message lifts the hold
(the task reopens to `WORKING`, and a later close then completes it normally), or the task is
canceled. Other Fin statuses after the escalation (`thinking`, `replying`, a reply, ...) show
their normal state in between but do not lift the hold; on API 2.16+ every Fin reply carries
`replying`, so Fin's closing words arrive before the close. At the same millisecond a close
sorts after every non-close event, and a user message after the close. A close stamped earlier than the escalation (clock skew between
Fin and the gateway) reads as a close before any escalation and completes the task. With
`failed` the task is already terminal. `stateless-ask` tasks still turn `INPUT_REQUIRED` into
`COMPLETED`.

## Skills routing

`SendMessage` picks the skill from `message.metadata.skillId`. Absent (or null) is `ask`;
otherwise exactly `ask`, `escalate` or `run_procedure_<id>`, where `<id>` passes the same
sanitizer the Agent Card applies (`[A-Za-z0-9_-]{1,64}`). Anything else is `InvalidParams`
(JSON-RPC -32602, HTTP 400) with a fixed message that does not echo the value.

| Skill | With an owned `taskId` | Without a task |
|---|---|---|
| `ask` | `/fin/reply` (task must be `INPUT_REQUIRED`) | `/fin/start`, or `/fin/ask` in `stateless-ask` |
| `run_procedure_<id>` | `/fin/procedures/{id}/run` in that conversation (task must be `INPUT_REQUIRED`) | the same endpoint in a new conversation (minted id, as for `start`) |
| `escalate` | `/fin/escalate` with `conversation_id` (any non-terminal task) | `/fin/escalate` with the caller's `user.id`; a new task |

- **Ownership:** every skill that names a `taskId` loads it with the caller check; another
  user's (or an unknown) task is `TaskNotFound`. Stateless tasks accept no follow-up skill.
- **Escalation state:** a 2xx from `/fin/escalate` records an `escalated` status on the task,
  so the task shows the state `escalatedState` maps it to (`INPUT_REQUIRED` or `FAILED`). The
  response body is not interpreted. An escalation without a task is always a conversation-mode
  task. The user id is always present at this point (a request without identity is rejected
  earlier as `InvalidParams`).
- **Escalating without a task (identity and retry):** Fin picks the conversation, so the
  task is tracked under the `conversation_id` of Fin's ack, which is REQUIRED (missing, empty
  or not a string is `Upstream` "Fin returned an invalid response", and nothing is stored).
  The minted id (hash of user and `messageId`) is only the retry key. Before the Fin call the
  replica claims it in `pod:{r}:esc:{minted}` (`StoreMode::Absent`, own key only, no deletes):
  `Claimed` while the call runs, `Done` with Fin's id and the claim time afterwards, `Failed`
  when the call, the rate guard or the ack check fails (the release is a plain put, so a retry
  can proceed). A retry finds `Done` on any replica and returns the same task with no second
  Fin call; a retry while another call is in flight gets `Upstream` ("already in progress").
  A `Claimed` record older than 30 s is treated as abandoned (replica died) and may be
  re-claimed. This assumes replica clocks within about 20 s; a clock running ahead delays
  the re-claim after a crash by skew + 30 s, capped by the storage TTL.
  Known gaps (the price of the own-key `Absent` design and of not blocking retries):
  - A retry "finds `Done`" only once the record has replicated. A retry landing on another
    replica before `Claimed` (or `Done`) has gossiped can escalate twice.
  - If Fin accepted the escalation but the ack was unusable, or the replica died before
    writing `Done`, a retry escalates again.
  - If writing `Done` fails, the task is still created, but a retry after 30 s escalates
    again (within 30 s it is refused as in progress).
  The header, user message and escalated status are written idempotently from the claim
  (existing header, deterministic event ids), so a retry also repairs a task whose
  bookkeeping was cut short.
- **Escalating an already escalated task:** an idempotent no-op. While the task is held
  escalated (from a previous escalate or Fin's webhook; see the status map), the current task
  is returned and Fin is not called again. Fin's later statuses, including `resolved` and
  `complete`, do not re-enable it; a user message on the task does.
  The second escalate's text is neither sent to Fin nor recorded. `ask` still works on an
  escalated task (it is `INPUT_REQUIRED` under the default `escalatedState`).
- **Procedures:** the path is built in one place (`fin::client::procedure_run_path`).
  **Unverified:** `/fin/procedures/{id}/run` is assumed from the capabilities listing shape;
  the probed workspace had no procedures. `/fin/escalate` is live-verified as `POST`; its body
  shape (`conversation_id` or `user`, plus the caller's message text as `context`) is not.
- **`stateless-ask`:** the one-shot task never reports `INPUT_REQUIRED`. When Fin ends on
  `awaiting_user_reply`, the task completes (`COMPLETED`) with the text so far. This is applied
  in the fold, so `GetTask`, the wait loop and push bodies agree. The override acts on the folded state, so it
  also turns an `escalated` status into `COMPLETED` in stateless mode when `escalatedState`
  is `input-required`; with `failed` the task stays `FAILED`.

## State: event-sourced, per-replica append-only keys

- Remote store with TTL `taskTtlMs`; a replica registry written at `configure`.
- **Each replica writes only its own keys; nothing is ever deleted** (deletion is a
  tombstone flag): `pod:{r}:ev:{conversation_id}` (event list, appended under local CAS
  retry, at most `MAX_EVENTS_PER_TASK` = 500 events), `pod:{r}:task:{task_id}` (immutable header, `StoreMode::Absent`),
  `pod:{r}:push:{task_id}` (push configs), `pod:{r}:user:{user_id}` (task index, newest `MAX_TASKS_PER_USER` = 200 ids; `ListTasks`
  pages over it before loading any task),
  `pod:{r}:esc:{minted}` (user-escalate claim and alias), `pod:{r}:seen:{event_id}`
  (webhook dedupe marker), `pod:{r}:cnt:{name}` (per-replica counters, summed on read, for
  the conversation cap) and `pod:{r}:card` (cached procedure list). The shared
  `replica-registry` is the only key outside `pod:{r}:`; each request re-asserts its own
  replica in it. Full list: [../state-and-storage.md](../state-and-storage.md#keys).
- **Task = pure fold** of all replicas' events for the conversation, ordered by
  `created_at_ms` (same millisecond: other events, then Fin closes, then user messages,
  then event id), de-duplicated by event id. Reads fan out over the registry. A webhook
  needs only `conversation_id` (which is the task id), which removes the
  webhook-before-mapping race.
- Webhook dedupe (Fin may redeliver): `Absent` put on a per-event `seen` key, which lives
  until the storage TTL (nothing is deleted) and is per replica, so a redelivery that lands
  on another replica is first-seen there. Push side effects only for events first seen on
  this replica.

## Webhook handler

Verifies `X-Fin-Agent-API-Webhook-Signature` as HMAC-SHA256 of the raw body with a
constant-time compare (bare hex and `sha256=`-prefixed accepted); rejects missing or
invalid signatures with 401 and enforces a body-size cap. Parses `fin_replied` /
`fin_status_updated` tolerantly across Intercom versions 2.15 and 2.16+, records
`csat_requested` without mapping it, appends the event, writes the per-event `seen`
marker, and (only when the marker is new) sends push notifications before replying.
If the marker write fails the handler answers 500 so Fin redelivers; the retry is
idempotent because the append dedupes on the event id, and its marker write triggers the
pushes. Push outcomes never change the reply to Fin.

## Agent Card

`GET /.well-known/agent-card.json` (under the policy base path) is served by the policy, with
no `A2A-Version` header and no caller identity; other methods on that path pass through. The
extended card is `GetExtendedAgentCard` (JSON-RPC) and `GET /extendedAgentCard` (HTTP+JSON),
and follows the normal version and identity rules.

- **Interfaces:** `supportedInterfaces` lists `JSONRPC` and `HTTP+JSON`, each with
  `protocolVersion: "1.0"`, both at the gateway-facing URL. No gRPC. The URL is built from
  `:authority`/`Host` (validated as a plain `host[:port]`) and `x-forwarded-proto` (only
  `http`/`https`), falling back to the bare base path. Those headers are client-controlled and
  used for nothing else; operators should front the gateway with a canonical host.
- **Capabilities, kept honest:** `streaming` follows the constant
  `handlers::card::STREAMING_IMPLEMENTED` (true: buffered streaming) and the
  description says so through the same helper ("Streaming is buffered ... 10-second window"); `pushNotifications` is true only when
  `pushAllowedHosts` is non-empty; `extendedAgentCard` is true.
- **Skills:** always `ask` and `escalate`; plus `run_procedure_<id>` for each procedure
  `/fin/capabilities` returns for `discoveryUserId` (none, and no Fin call, when it is unset).
  At most 50 procedures; ids must match `[A-Za-z0-9_-]{1,64}` (others are skipped) so the
  skill id maps back to the procedure id. Names and descriptions are untrusted Fin text: they
  stay in (or are put into) `<untrusted-content>` tags, are length-capped (100/500 characters)
  a closing tag inside the text is escaped, control characters become spaces, and an existing opening tag is kept only if it is at most 64 characters of simple `name="value"` attributes (otherwise replaced by the bare tag). The Fin token never appears in the card.
- **Security:** no `securitySchemes` are declared; the description states that authentication
  is the operator's gateway policies' responsibility. The policy enforces no API key itself.
- **Cache:** only the procedures are cached (the URL is rendered per request, so a forged
  `Host` cannot poison the cache). Each replica writes its own `pod:{r}:card` with a plain put
  (value: `fetched_at_ms`, `valid_for_ms`, discovery user, procedures; nothing request-derived); readers take the
  freshest entry across replicas; nothing is deleted. Valid for `cardTtlMs`. There is no
  single-flight: when an entry expires, concurrent requests may each call Fin once.
- **Failure:** a capabilities failure (transport, non-2xx, bad JSON) serves the static skills
  with HTTP 200 and caches that outcome for `min(cardTtlMs, 30000)` ms, so a failing Fin is not
  called on every card request. Logs carry neither the token nor the body.
- **Extended card:** the public card with skills fetched for the caller's own user id. Not
  cached (it is per user), so each call costs one Fin call; a failure falls back to the static
  skills.
- **Fin capabilities call (live-verified on API 2.18):** `POST /fin/capabilities` with
  `{"user":{"id":...}}`; a `GET` is a 404 and an empty body a 422. The response is
  `{"version", "capabilities": [{name, description, endpoint, method, inputSchema}]}`. An
  entry is a procedure when its `endpoint` is `/fin/procedures/{id}/run` (id from the endpoint,
  name and description from the entry); `reply`, `ask`, `escalate` and anything else are
  ignored. **Unverified:** the probed workspace listed no procedures, so the procedure entry
  shape is an assumption; unknown shapes yield zero procedures, never an error. The PDK HTTP
  client offers no response-size cap, so the response is read whole.

## Push notifications

**PDK finding: no request-time service registration.** PDK 1.11 registers outbound
services only in the Flex `init` entrypoint (`FlexAbi::service_create`); the policy cannot
register a cluster for a host it first sees in a request. So:

- every `pushAllowedHosts` entry is registered as a gateway service in `init` (and built
  identically in `configure`, so cluster names match);
- `CreateTaskPushNotificationConfig` refuses (InvalidParams) any URL whose host is not on
  that list. **An empty `pushAllowedHosts` disables push notifications**: all four push
  config methods return `PushNotificationNotSupported` (-32003). The agent card sets `capabilities.pushNotifications` to true only when the list is
  non-empty, and its description states that delivery only reaches hosts on the allow-list.

Methods (both bindings): Create, Get, List, Delete. Configs follow task ownership (another
user's task, an unknown task, or an unknown config id is `TaskNotFound`). At most 5 live
configs per task; a Create with an existing id replaces it. Delete writes a tombstone only
when a live config with that id exists, and the tombstone keeps only the id and the deleted
flag (url, token and credentials are dropped). Deleting an unknown or already deleted id
returns `{}` and writes nothing. `authentication.scheme` must be `Bearer`.

**Bounded records.** Each replica keeps at most 20 records (4 x the live cap, live and
tombstones together) per task in `pod:{r}:push:{task_id}`. On every write it drops the
oldest records whose removal changes no config's resolved state: first tombstones that no
longer hide a live record on another replica, then local records already out-ranked by
another replica's tombstone. A tombstone that still hides another replica's config is never
dropped. If a Create still does not fit, it fails with InvalidParams `too many push
notification records for this task` (fixed text); this needs many configs created on one
replica and deleted through another.

**Secrets are write-only.** `token` and `authentication.credentials` are stored (for
delivery) but never returned: Get, List and the Create response omit them and keep only
`authentication.scheme`, which tells the client credentials are set.

**Delivery.** For each event first seen on this replica, every live config of the task
gets one `POST` of a `StreamResponse` with the task's current `statusUpdate`, with
`Authorization: Bearer <credentials>` and/or `X-A2A-Notification-Token: <token>`. All pushes
start before any is awaited; each has a 2 s timeout. Failures are logged with the task id,
config id and a failure class only (never the URL, whose query may hold secrets, the token,
or a body). The URL is re-checked against the current allow-list at delivery.

**SSRF guard** (`ssrf.rs`, applied to every Create URL and every `pushAllowedHosts` entry):
`https` only; no userinfo, fragment, whitespace, control or non-ASCII characters; at most
2048 bytes; multi-label DNS names only; `localhost`, `*.localhost`, `*.local`, `*.internal`,
`*.localdomain`, `*.home.arpa` and `metadata.google.internal` refused; IP literals refused in
loopback, private (10/8, 172.16/12, 192.168/16), link-local (169.254/16 incl. the cloud
metadata address, fe80::/10), CGNAT (100.64/10), unspecified, multicast, broadcast,
documentation and benchmarking ranges, unique-local fc00::/7, and IPv6 forms that embed a
refused IPv4 address (IPv4-mapped, IPv4-compatible, NAT64 64:ff9b::/96, 6to4), the
IPv4-translated ::ffff:0:0:0/96 and local-use NAT64 64:ff9b:1::/48 ranges outright; any numeric host that is
not a canonical dotted quad (decimal, octal, hex, short forms) is refused; a port other than
443 only when that `host:port` is allow-listed.

**Residual risk: DNS rebinding.** The proxy-wasm sandbox has no DNS resolver, so the guard
checks names, not resolved addresses. An allow-listed hostname whose DNS is changed (or
rebound) to point at an internal address would receive pushes. Only allow-list hosts whose
DNS you control or trust; the gateway's own egress controls are the backstop.

**Other limits.** Dedupe is per replica, so a Fin redelivery that lands on a different
replica pushes again; receivers should treat pushes as idempotent. Push delivery runs
before the webhook reply, adding up to one push timeout (2 s) to it. Push secrets sit in the task
store like other task data (not separately encrypted).

## Configuration

Defined in `gcl.yaml`; `access_token` and `webhook_secret` are sensitive. The validated
`config::Settings` view applies defaults and rejects invalid values (Intercom version
below 2.14, unknown region, bad enums, inconsistent timings).

| Key | Default |
|---|---|
| `accessToken`, `webhookSecret` | required |
| `region` (us, eu, au; selects the API host) | `us` |
| `intercomVersion` (>= 2.14) | `2.18` |
| `webhookPath` | `/fin/webhook` |
| `responseFormat` (html, markdown) | unset: `response_format` is omitted from Fin requests and Fin's default applies (an explicit value can be refused as plan-restricted) |
| `mode` (conversation, stateless-ask) | `conversation` |
| `escalatedState` (input-required, failed) | `input-required` |
| `userIdExpr` (`authentication.principal` or `attributes.headers['<name>']`), `discoveryUserId` | `authentication.principal`, none |
| `taskTtlMs`, `maxBlockMs`, `pollIntervalMs`, `cardTtlMs` | 86400000, 30000, 500, 300000 |
| `pushAllowedHosts` (`host` or `host:port`; the only push targets) | empty (push disabled) |
| `maxNewConvPerUserHour` (0 = off) | `0` |
| `streamingMode` (buffered only; `relay` is rejected) | `buffered` |

## Identity and errors

The caller identity maps to the Fin `user.id`; only the User role is supported. Tasks are
owner-scoped: operations on another user's task yield `TaskNotFound` (no existence leak).

**Trust model:** by default (`userIdExpr` = `authentication.principal`) the caller is the
principal set by an upstream authentication policy (for example the `sub` set by JWT
validation) and read through the PDK `Authentication` injectable. A client cannot write it.
The principal must be a stable, non-secret, per-end-user identifier: it is sent to Fin as
`user.id` and used in storage keys. An application-level principal (for example a client
application id) merges all users of that app into one Fin user with shared tasks and
conversation cap, and a raw credential must never be the principal. A
request with no principal, or a blank, over-long or control-character one, is rejected as
missing identity; there is no fallback to a header, so a spoofed header is never consulted.
Operators can opt in to a header with `attributes.headers['<name>']` (for example
`attributes.headers['x-user-id']`). The gateway does not strip that header, so a trusted
upstream policy must set or overwrite it; if clients can send it directly, a client-supplied
value impersonates another Fin user and grants access to that user's tasks.
Fin 401/403 map to an upstream-auth error, 404 to `TaskNotFound` (`-32001`), 429 to a
rate-limit error with `Retry-After`, and any other status, a timeout or an unparsable ack
to an upstream error (`-32603`, HTTP 502, reason `UPSTREAM_ERROR`) whose detail names the
cause ("Fin returned HTTP n", "Fin is unreachable", "Fin returned an invalid response").

## Module map (`fin-agent-a2a-bridge-flex/src`)

`config` (Settings), `identity` (caller identity from `userIdExpr`), `civil` (calendar date
arithmetic and RFC 3339 formatting), `a2a/{types,version,route,error}` (v1.0 wire layer, pure),
`fin/{model,client,webhook,capabilities}` (Fin wire layer and procedure discovery),
`store/{registry,events,push,escalate,counters,card,testutil}` (gossip-safe storage),
`fold` (task = fold(header, events), stream diff), `handlers/{send,stream,tasks,push,webhook,card}`,
`sse`, `guard` (conversation cap), `ssrf`, `tests` (pipeline tests).

## Non-goals

v0.3 and legacy method names; gRPC; `/fin/csat` as an A2A skill; Object Store v2 backend;
Fin roles other than User.
