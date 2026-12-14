# A2A operations

The bridge speaks A2A v1.0 over two bindings: JSON-RPC 2.0 and HTTP+JSON. Both work on the
same API instance and share all task state. The routing code is in
`fin-agent-a2a-bridge-flex/src/a2a/route.rs`, and the handlers are in `src/handlers/`.

In the examples below, `<base>` is the API instance base path on `<your-gateway-host>`, for
example `https://<your-gateway-host>/fin-agent`.

## Request routing

The policy checks each request in this order:

1. **Agent card:** `GET /.well-known/agent-card.json`, with or without the `<base>` prefix.
   Served without a version header or caller identity. Other methods on that path pass
   through to the upstream.
2. **Fin webhook:** `POST <webhookPath>` (default `/fin/webhook`), with or without `<base>`.
   HMAC-verified, never version-gated. See [fin-integration.md](fin-integration.md#webhooks).
3. **A2A traffic:** a `POST` to `<base>` itself is JSON-RPC. Any other path under `<base>` is
   HTTP+JSON. An unknown route or verb under `<base>` is `MethodNotFound` (HTTP 404). It is not
   passed through.
4. **Everything else passes through** to the upstream: paths outside `<base>`, and a `GET`
   on `<base>` itself.

For A2A traffic, the policy checks these in order. A request that fails one is answered at
once:

- **Body size:** the body must be at most 1 MiB (declared `content-length` and actual
  length). Otherwise the answer is `PayloadTooLarge` (HTTP 413).
- **Version:** see [Version negotiation](#version-negotiation).
- **Caller identity:** if none resolves, the answer is `InvalidParams` "caller identity is
  missing". See [identity-and-security.md](identity-and-security.md).

## Version negotiation

Every A2A request must carry `A2A-Version: 1.0`, either as a header (the value is trimmed and
must be exactly `1.0`) or as the query parameter `A2A-Version=1.0` (the key is
case-insensitive, the value must be exactly `1.0`). There is no fallback to v0.3:

| Request | Answer |
|---|---|
| A v1.0 method without the version | `VersionNotSupported` (`-32009`, HTTP 400) |
| A v0.3 method name (`message/send`, `tasks/get`, any name with `/`) with `A2A-Version: 1.0` | `MethodNotFound` (`-32601`) |
| A v0.3 method name without the version | `VersionNotSupported` |
| Any other malformed request without the version | `VersionNotSupported` |

The agent card and the webhook are not version-gated.

## Operations

| Operation | JSON-RPC method | HTTP+JSON route |
|---|---|---|
| Send a message | `SendMessage` | `POST <base>/message:send` |
| Send, streaming | `SendStreamingMessage` | `POST <base>/message:stream` |
| Get a task | `GetTask` | `GET <base>/tasks/{id}` |
| List tasks | `ListTasks` | `GET <base>/tasks` |
| Cancel a task | `CancelTask` | `POST <base>/tasks/{id}:cancel` |
| Subscribe to a task | `SubscribeToTask` | `POST <base>/tasks/{id}:subscribe` |
| Create a push config | `CreateTaskPushNotificationConfig` | `POST <base>/tasks/{id}/pushNotificationConfigs` |
| Get a push config | `GetTaskPushNotificationConfig` | `GET <base>/tasks/{id}/pushNotificationConfigs/{configId}` |
| List push configs | `ListTaskPushNotificationConfigs` | `GET <base>/tasks/{id}/pushNotificationConfigs` |
| Delete a push config | `DeleteTaskPushNotificationConfig` | `DELETE <base>/tasks/{id}/pushNotificationConfigs/{configId}` |
| Extended agent card | `GetExtendedAgentCard` | `GET <base>/extendedAgentCard` |

Binding rules:

- **JSON-RPC** requests are `POST <base>` with `{"jsonrpc":"2.0","id":...,"method":...,"params":{...}}`.
  Responses are HTTP 200 with `{"jsonrpc":"2.0","id":...,"result":...}`. Errors are also
  HTTP 200 (see [Errors](#errors)).
- **JSON-RPC parameter names:** `GetTask`, `CancelTask` and `SubscribeToTask` take the task
  in `id`. The push methods take `taskId`, and Get and Delete also take the config `id`.
- **HTTP+JSON** responses return the bare result object. For `POST`, an empty or
  whitespace-only body counts as `{}`. For `GET`, parameters come from the query string:
  percent-decoded, with `+` read as a space. Numbers and booleans are accepted as JSON values
  or as strings (`"5"`, `"true"`).
- **Tenant prefix:** HTTP+JSON routes also match with one extra leading path segment, for
  example `<base>/{tenant}/message:send`. The segment is ignored.

### SendMessage

```http
POST <base> HTTP/1.1
Host: <your-gateway-host>
A2A-Version: 1.0
Content-Type: application/json
Authorization: Bearer <client-token-checked-by-your-auth-policy>

{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{
  "message":{"messageId":"m-001","role":"ROLE_USER",
             "parts":[{"text":"How do I reset my password?"}]},
  "configuration":{"returnImmediately":false}}}
```

```json
{"jsonrpc":"2.0","id":1,"result":{"task":{
  "id":"<task-id>","contextId":"<task-id>",
  "status":{"state":"TASK_STATE_INPUT_REQUIRED","timestamp":"2026-01-01T10:00:09.412Z",
            "message":{"messageId":"<event-id>","role":"ROLE_AGENT","taskId":"<task-id>","contextId":"<task-id>",
                       "parts":[{"text":"<p>You can reset it from ...</p>","mediaType":"text/html"}]}},
  "history":[{"messageId":"m-001","role":"ROLE_USER","taskId":"<task-id>","contextId":"<task-id>",
              "parts":[{"text":"How do I reset my password?"}]},
             {"messageId":"<event-id>","role":"ROLE_AGENT","taskId":"<task-id>","contextId":"<task-id>",
              "parts":[{"text":"<p>You can reset it from ...</p>","mediaType":"text/html"}]}],
  "artifacts":[{"artifactId":"<event-id>","name":"fin-reply",
                "parts":[{"text":"<p>You can reset it from ...</p>","mediaType":"text/html"}],
                "metadata":{"sources":[{"title":"Reset your password","type":"article","url":"https://example.com/help/reset"}]}}]}}}
```

The HTTP+JSON form is `POST <base>/message:send` with the `params` object as the body. It
returns `{"task":{...}}`. The values above are illustrative. The exact fields come from
`src/fold.rs`.

Message rules (`src/handlers/send.rs`):

- `message` is required and must be a valid A2A `Message`, with `role` `ROLE_USER`.
- `messageId` must be 1 to 256 characters after trimming. It is the idempotency key: a retry
  of a new-task `SendMessage` with the same caller and `messageId` returns the same task
  without a second Fin call. A follow-up retried with the same `messageId` on the same
  `taskId` is deduplicated the same way (see
  [fin-integration.md](fin-integration.md#one-id-taskid--contextid--conversation_id)).
- Only `text` parts are used. They are joined with newlines, and at least one non-blank text
  part is required. Other part kinds (`raw`, `url`, `data`) are ignored.
- `taskId` continues an existing task. When both `taskId` and `contextId` are set they must
  be equal (`taskId = contextId` for this agent). **A `contextId` without a `taskId` does not
  continue anything: it starts a new task.**
- `configuration.returnImmediately: true` returns as soon as Fin has acknowledged (the task
  is usually `TASK_STATE_WORKING`). Otherwise the call waits until the task settles
  (`INPUT_REQUIRED`, `COMPLETED`, `FAILED` or `CANCELED`) or `maxBlockMs` runs out, then
  returns the task as it is.
- Other `configuration` fields are ignored: `historyLength` (the returned task carries its
  full history), `acceptedOutputModes` and an inline push config. Use the push config
  operations instead.

Follow-up rules:

| Task state | `ask` follow-up | Answer when not allowed |
|---|---|---|
| `INPUT_REQUIRED` | allowed (Fin `/fin/reply`) | n/a |
| `WORKING` | not allowed | `UnsupportedOperation` "task is not awaiting input" |
| `COMPLETED`, `FAILED`, `CANCELED` | not allowed | `UnsupportedOperation` "task is in a terminal state" |
| any, on a `stateless-ask` task | not allowed | `UnsupportedOperation` "stateless tasks do not accept follow-up messages" |
| another caller's or unknown task | n/a | `TaskNotFound` |

### Skills

The skill is chosen per message with `message.metadata.skillId`:

| `skillId` | With a `taskId` | Without a `taskId` |
|---|---|---|
| absent, `null` or `ask` | Fin `/fin/reply` (task must be `INPUT_REQUIRED`) | Fin `/fin/start` (or `/fin/ask` in `stateless-ask` mode). A new task. |
| `escalate` | Fin `/fin/escalate` for that conversation. Any non-terminal state. A no-op if the task is already escalated. | Fin `/fin/escalate` with the caller's user id. A new conversation-mode task under the conversation id Fin returns. |
| `run_procedure_<id>` | Fin `/fin/procedures/{id}/run` in that conversation (task must be `INPUT_REQUIRED`) | The same endpoint in a new conversation, in the configured `mode` |

`<id>` must match `[A-Za-z0-9_-]{1,64}`. Any other `skillId` is `InvalidParams` with a fixed
message: "message.metadata.skillId must be ask, escalate or run_procedure_&lt;id&gt;" or
"message.metadata.skillId has an invalid procedure id". The procedure endpoint path is
**unverified** against a live workspace that has procedures. See
[fin-integration.md](fin-integration.md#procedures).

The text of an `escalate` message is sent to Fin as the escalation `context` and recorded in
the task history.

### GetTask

```json
{"jsonrpc":"2.0","id":2,"method":"GetTask","params":{"id":"<task-id>","historyLength":2}}
```

HTTP+JSON: `GET <base>/tasks/<task-id>?historyLength=2`. `historyLength` keeps the last *n*
history messages. The result is the bare task object.

### ListTasks

| Parameter | Default | Effect |
|---|---|---|
| `contextId` | none | Only the task with this id (`contextId = taskId`). |
| `status` | none | Only tasks in this state, for example `TASK_STATE_INPUT_REQUIRED`. |
| `pageSize` | 50 | Clamped to 1 to 100 (a larger or zero value is not an error). |
| `pageToken` | none | Offset token from the previous page's `nextPageToken`. |
| `historyLength` | full | Trims each task's history. |
| `includeArtifacts` | `false` | When false, artifacts are stripped. |
| `statusTimestampAfter` | none | Not supported. It is ignored. |

Task ids and push config ids longer than 128 characters are rejected with `InvalidParams`.

Only the caller's own tasks are listed, from the per-user task index. The index keeps the
newest 200 task ids per user on each replica; when a new task is created at the cap, the
oldest id drops out of the index. That task still exists (`GetTask` works until the TTL),
but `ListTasks` no longer lists it. Tasks are listed in index order, newest created first on
each replica (own replica first). Paging runs over the ids before any task is loaded, so one
call folds at most `pageSize` tasks. `contextId` filters the ids; `status` is applied within
the page, so a filtered page can hold fewer than `pageSize` tasks (keep following
`nextPageToken`). `totalSize` is the number of indexed ids that match `contextId`. The
result is
`{"tasks":[...],"nextPageToken":"<offset or empty>","pageSize":50,"totalSize":<n>}`.
`nextPageToken` is `""` on the last page.

HTTP+JSON: `GET <base>/tasks?status=TASK_STATE_INPUT_REQUIRED&pageSize=10`.

### CancelTask

`{"method":"CancelTask","params":{"id":"<task-id>"}}` or `POST <base>/tasks/<task-id>:cancel`.

- `WORKING` or `INPUT_REQUIRED`: the bridge records a local cancel event and returns the task
  as `TASK_STATE_CANCELED`. Later Fin events for it are ignored.
- Already `CANCELED`: returns the task again (idempotent).
- `COMPLETED` or `FAILED`: `TaskNotCancelable` (`-32002`, HTTP 409).

Fin has no cancel API, so the Fin conversation itself is not stopped. See
[fin-integration.md](fin-integration.md#cancel).

### SendStreamingMessage and SubscribeToTask

These take the same parameters as `SendMessage` and `GetTask` (`id`). They answer with one
`text/event-stream` body, collected within a window of at most 10 s. Calling
`SubscribeToTask` on a task that is already terminal is `UnsupportedOperation`. See
[streaming-and-push.md](streaming-and-push.md) for the event sequence and examples.

### Push notification configs

```json
{"jsonrpc":"2.0","id":3,"method":"CreateTaskPushNotificationConfig","params":{
  "taskId":"<task-id>","id":"my-hook","url":"https://hooks.example.com/a2a",
  "token":"<opaque-token>","authentication":{"scheme":"Bearer","credentials":"<receiver-secret>"}}}
```

The config may be flat (as above, the v1.0 form) or nested under `pushNotificationConfig`.
Any `taskId` in the body must match the task. The result is the public view, without
secrets:
`{"id":"my-hook","taskId":"<task-id>","url":"https://hooks.example.com/a2a","authentication":{"scheme":"Bearer"}}`.
List returns `{"configs":[...],"nextPageToken":""}`. Delete returns `{}`, including for an
unknown config id.

Validation, limits and delivery are covered in
[streaming-and-push.md](streaming-and-push.md#push-notifications).

## Agent card

`GET <base>/.well-known/agent-card.json` returns the public card. It needs no version
header and no identity. Response headers: `cache-control: public, max-age=60` and
`vary: Host, X-Forwarded-Proto`.

```json
{
  "name": "Fin Agent",
  "description": "Bridges the A2A v1.0 protocol to Intercom's Fin Agent. Streaming is buffered: ... Push notifications are not enabled. Authentication is the responsibility of the operator's gateway policies in front of this agent; ...",
  "version": "0.1.0",
  "supportedInterfaces": [
    {"url": "https://<your-gateway-host>/fin-agent", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
    {"url": "https://<your-gateway-host>/fin-agent", "protocolBinding": "HTTP+JSON", "protocolVersion": "1.0"}
  ],
  "capabilities": {"streaming": true, "pushNotifications": false, "extendedAgentCard": true},
  "defaultInputModes": ["text/plain"],
  "defaultOutputModes": ["text/html"],
  "skills": [
    {"id": "ask", "name": "Ask Fin", "description": "Ask Fin a support question; follow-up messages continue the conversation.", "tags": ["support", "fin"], "outputModes": ["text/html"]},
    {"id": "escalate", "name": "Escalate to a human", "description": "Hand the conversation over to a human support agent.", "tags": ["support", "escalation"], "outputModes": ["text/html"]}
  ]
}
```

- **URL:** built per request from `x-forwarded-proto` (only `http` or `https`; otherwise
  `:scheme`, otherwise `https`), the `:authority` or `Host` header (validated as a plain
  `host[:port]`), and the base path. If the gateway sits behind a load balancer that rewrites
  the host, put an A2A agent card policy in front of the bridge to rewrite the URL. See
  [deployment.md](deployment.md#companion-policies).
- **`pushNotifications`** is true only when `pushAllowedHosts` is non-empty. The description
  changes to match.
- **Output modes:** `defaultOutputModes` and every skill's `outputModes` follow
  `responseFormat`, the format Fin answers in: omitted or `html` gives `["text/html"]`,
  `markdown` gives `["text/markdown"]` (and `plain`, if Fin's format were ever set to it,
  gives `["text/plain"]`). The example above uses the default.
- **No `securitySchemes`** are declared. Authentication belongs to your gateway policies.
- **Procedures:** when `discoveryUserId` is set, the card also lists one
  `run_procedure_<id>` skill per Fin procedure (at most 50), tagged `procedure` and `fin`.
  Names (100 characters max) and descriptions (500 characters max) come from Fin and are
  wrapped in `<untrusted-content>` tags. The procedure list is cached for `cardTtlMs`. If
  discovery fails, the card is still served with only `ask` and `escalate`.

The **extended card** (`GetExtendedAgentCard`, `GET <base>/extendedAgentCard`) follows the
normal version and identity rules. It returns the same card, with procedures discovered for
the caller's own user id. It is not cached, so each call costs one Fin call.

## Errors

JSON-RPC errors are HTTP 200 with an in-band error. `data` holds one `google.rpc.ErrorInfo`:

```json
{"jsonrpc":"2.0","id":2,"error":{"code":-32001,"message":"Task not found",
  "data":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TASK_NOT_FOUND","domain":"a2a-protocol.org"}]}}
```

HTTP+JSON errors use the HTTP status and a `google.rpc.Status` body:

```json
{"error":{"code":404,"status":"NOT_FOUND","message":"Task not found",
  "details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TASK_NOT_FOUND","domain":"a2a-protocol.org"}]}}
```

`ErrorInfo.domain` is `a2a-protocol.org` for the standard A2A and JSON-RPC reasons, so clients
and gateway policies that branch on `(domain, reason)` recognise them. The bridge-specific
reasons (`UPSTREAM_*`, `PAYLOAD_TOO_LARGE` and the -32029 rate limit) use the domain
`fin-agent-a2a-bridge`. The `domain` column gives it per reason.

`ErrorInfo.metadata.detail` carries the specific reason for `InvalidParams`,
`InvalidRequest`, `UnsupportedOperation`, `Upstream` and `Internal`. `RateLimited` carries
`metadata.retryAfterSeconds` (a string) and a `retry-after` response header on both bindings.

| Error | JSON-RPC code | HTTP | `status` | `reason` | `domain` | Typical cause |
|---|---|---|---|---|---|---|
| VersionNotSupported | -32009 | 400 | FAILED_PRECONDITION | VERSION_NOT_SUPPORTED | `a2a-protocol.org` | Missing or wrong `A2A-Version` |
| MethodNotFound | -32601 | 404 | NOT_FOUND | METHOD_NOT_FOUND | `a2a-protocol.org` | Unknown method or route, v0.3 name |
| InvalidParams | -32602 | 400 | INVALID_ARGUMENT | INVALID_PARAMS | `a2a-protocol.org` | Bad message, skill, page size, push config. Missing identity. |
| TaskNotFound | -32001 | 404 | NOT_FOUND | TASK_NOT_FOUND | `a2a-protocol.org` | Unknown task, another caller's task, unknown push config, Fin 404 |
| TaskNotCancelable | -32002 | 409 | FAILED_PRECONDITION | TASK_NOT_CANCELLABLE | `a2a-protocol.org` | Cancel on `COMPLETED` or `FAILED` |
| PushNotificationNotSupported | -32003 | 400 | UNIMPLEMENTED | PUSH_NOTIFICATION_NOT_SUPPORTED | `a2a-protocol.org` | Any of the four push config methods while push is disabled (`pushAllowedHosts` empty) |
| UnsupportedOperation | -32004 | 400 | UNIMPLEMENTED | UNSUPPORTED_OPERATION | `a2a-protocol.org` | Follow-up on a busy, terminal or stateless task. Subscribe to a terminal task. |
| UpstreamAuth | -32603 | 502 | UNAVAILABLE | UPSTREAM_AUTH_FAILED | `fin-agent-a2a-bridge` | Fin answered 401 or 403 (check `accessToken`) |
| RateLimited | -32029 | 429 | RESOURCE_EXHAUSTED | RESOURCE_EXHAUSTED | `fin-agent-a2a-bridge` | Fin 429, or `maxNewConvPerUserHour` reached |
| Upstream | -32603 | 502 | UNAVAILABLE | UPSTREAM_ERROR | `fin-agent-a2a-bridge` | Other Fin status ("Fin returned HTTP &lt;n&gt;"), "Fin is unreachable" (including the 10 s timeout), "Fin returned an invalid response", an escalation already in progress |
| UpstreamProtocol | -32603 | 502 | UNAVAILABLE | UPSTREAM_PROTOCOL | `fin-agent-a2a-bridge` | Fin acknowledged a new task under a different conversation id than the one the bridge sent; nothing is stored |
| Internal | -32603 | 500 | INTERNAL | INTERNAL | `a2a-protocol.org` | "storage unavailable" (a write to the data store failed), "temporarily unavailable" (push config write), serialization failure |
| ParseError | -32700 | 400 | INVALID_ARGUMENT | PARSE_ERROR | `a2a-protocol.org` | Body is not JSON |
| InvalidRequest | -32600 | 400 | INVALID_ARGUMENT | INVALID_REQUEST | `a2a-protocol.org` | `jsonrpc` is not `"2.0"`, `method` missing |
| PayloadTooLarge | -32600 | 413 | INVALID_ARGUMENT | PAYLOAD_TOO_LARGE | `fin-agent-a2a-bridge` | Body over 1 MiB |

Streaming calls raise every error before the body is built, so a streaming error is a
plain error response, never an SSE frame.

## Unsupported

- A2A v0.3 and its method names; the gRPC binding.
- Non-text input parts. Output is always text parts (Fin's HTML or Markdown, labelled with
  `mediaType`).
- Roles other than `ROLE_USER` on incoming messages.
- Inline push config in `SendMessage.configuration`.
- Incremental (relay) streaming. See [decisions.md](decisions.md#adr-1-relay-streaming-dropped).
- Fin's CSAT flow as a skill (`csat_requested` webhooks are stored but have no effect).
