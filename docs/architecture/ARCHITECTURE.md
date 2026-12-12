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
3. **Streaming.** A policy that answers locally can only send one complete response. The
   default `streamingMode: relay` holds the response open (upstream heartbeat) and writes
   Fin events with `write_chunk` as webhooks arrive. This depends on an experimental PDK
   capability validated by a spike; if it does not hold, the default becomes `buffered`
   (one SSE body replaying the v1.0 event sequence). Both modes are supported.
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
| skill = procedure / escalate | `/fin/procedures/{id}/run` / `/fin/escalate`, chosen via `message.metadata.skillId` |
| blocking vs `returnImmediately` | blocking waits up to `maxBlockMs`, then returns the current task |
| `SendStreamingMessage`, `SubscribeToTask` | relay or buffered SSE per `streamingMode`; `SubscribeToTask` on a terminal task is unsupported |
| `GetTask`, `ListTasks`, `CancelTask` | fold stored events; cancel is a local `CANCELED` marker (Fin has no cancel API) |
| `*TaskPushNotificationConfig` | per-replica push-config records |
| `GetExtendedAgentCard` | `/fin/capabilities` for the caller's user id |

Status map: `thinking|replying` to `TASK_STATE_WORKING`; `awaiting_user_reply` to
`TASK_STATE_INPUT_REQUIRED`; `escalated` to `INPUT_REQUIRED` or `FAILED` (config
`escalatedState`); `resolved|complete` to `TASK_STATE_COMPLETED`.

## State: event-sourced, per-replica append-only keys

- Remote store with TTL `taskTtlMs`; a replica registry written at `configure`.
- **Each replica writes only its own keys; nothing is ever deleted** (deletion is a
  tombstone flag): `pod:{r}:ev:{conversation_id}` (event list, appended under local CAS
  retry), `pod:{r}:task:{task_id}` (immutable header, `StoreMode::Absent`),
  `pod:{r}:push:{task_id}` (push configs), `pod:{r}:user:{user_id}` (task index).
- **Task = pure fold** of all replicas' events for the conversation, ordered by
  `created_at_ms`, de-duplicated by event id. Reads fan out over the registry. A webhook
  needs only `conversation_id` (which is the task id), which removes the
  webhook-before-mapping race.
- Webhook dedupe (5-minute window, possible redelivery): `Absent` put on a per-event
  `seen` key; push side effects only for events first seen on this replica.

## Webhook handler

Verifies `X-Fin-Agent-API-Webhook-Signature` as HMAC-SHA256 of the raw body with a
constant-time compare (bare hex and `sha256=`-prefixed accepted); rejects missing or
invalid signatures with 401 and enforces a body-size cap. Parses `fin_replied` /
`fin_status_updated` tolerantly across Intercom versions 2.15 and 2.16+, records
`csat_requested` without mapping it, appends the event, then fans out push
notifications. Push targets are SSRF-guarded: https only, optional `pushAllowedHosts`,
no private or loopback addresses. Responds 200 quickly.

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
| `responseFormat` (html, markdown) | `markdown` |
| `mode` (conversation, stateless-ask) | `conversation` |
| `escalatedState` (input-required, failed) | `input-required` |
| `userIdExpr`, `discoveryUserId` | caller header, none |
| `taskTtlMs`, `maxBlockMs`, `pollIntervalMs`, `cardTtlMs` | 86400000, 30000, 500, 300000 |
| `pushAllowedHosts` | empty (any public https host) |
| `maxNewConvPerUserHour` (0 = off) | `0` |
| `streamingMode` (relay, buffered) | `relay` |

## Identity and errors

The caller identity maps to the Fin `user.id`; only the User role is supported. Tasks are
owner-scoped: operations on another user's task yield `TaskNotFound` (no existence leak).

**Trust note:** the default `userIdExpr` reads the `x-user-id` request header, and the
gateway does not strip that header. A trusted upstream policy (for example an
authentication policy earlier in the chain) must set or overwrite it. If clients can send
it directly, a client-supplied value impersonates another Fin user and grants access to
that user's tasks.
Fin 401/403 map to an upstream-auth error, 404 to `TaskNotFound` (`-32001`), 429 to a
rate-limit error with `Retry-After`, and 5xx/timeouts to an internal error whose
`ErrorInfo.reason` names the cause.

## Module map (`fin-agent-a2a-bridge-flex/src`)

`config` (Settings), `a2a/{types,version,route,error}` (v1.0 wire layer, pure),
`fin/{model,client,webhook}` (Fin wire layer), `store/{registry,events,push}`
(gossip-safe storage), `fold` (task = fold(header, events)), `handlers/{send,tasks,push,webhook,card}`,
`sse`, `guard`, `ssrf`.

## Non-goals

v0.3 and legacy method names; gRPC; `/fin/csat` as an A2A skill; Object Store v2 backend;
Fin roles other than User.
