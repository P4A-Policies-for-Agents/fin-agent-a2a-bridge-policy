# Identity and security

## Trust model

| Party | Trusted for | How it is checked |
|---|---|---|
| Your authentication policy (in front of the bridge) | Who the caller is | The bridge reads the principal it sets. The bridge itself enforces no API key, token or client id. |
| A2A caller | Nothing beyond its identity | Every task operation is scoped to the caller's identity. |
| Fin webhook sender | Task events | HMAC-SHA256 signature with `webhookSecret`. |
| Fin content (answers, procedure names) | Nothing | Passed through as data. Procedure text in the card is wrapped in `<untrusted-content>`. |
| Push receivers | Nothing | HTTPS only, operator allow-list, SSRF checks. |

The bridge holds the only Fin credential (`accessToken`). Callers never send or see it. The
public agent card says that authentication is the operator's responsibility and declares no
`securitySchemes`.

## Caller identity

The caller identity becomes the Fin `user.id`. It is also the owner of every task the caller
creates. It is resolved by `src/identity.rs` from `userIdExpr`:

- **Default, `authentication.principal`:** the principal set by an upstream authentication
  policy (for example the subject of a validated JWT), read through the PDK `Authentication`
  injectable. A client cannot write it.
- **Opt-in, `attributes.headers['<name>']`:** a request header. **The gateway does not strip
  it.** A trusted policy in front of the bridge must set or overwrite it. If clients can send
  it directly, any client can claim to be any Fin user and read that user's tasks.

Rules:

- No fallback between the two. With the default, a request without a principal is rejected.
  It never falls back to a header.
- A missing value, a blank one, one longer than 256 characters or one with control
  characters is rejected as `InvalidParams` "caller identity is missing".
- The agent card and the Fin webhook do not need a caller identity. Everything else does.

**Choose the principal carefully.** It must be a stable, non-secret, per-end-user
identifier, because it is sent to Fin and used in storage keys. If the principal is an
application identity (for example a client application id), every user of that
application shares one Fin user: the same tasks, the same Fin memory and the same
conversation cap. Never use a raw credential as the principal.

## Owner isolation

- Every operation that names a task (`GetTask`, `CancelTask`, `SubscribeToTask`, follow-up
  `SendMessage`, escalate, procedures, push config CRUD) loads it with an owner check.
  Another caller's task gets the same `TaskNotFound` as a task that does not exist, so task
  ids do not leak.
- `ListTasks` lists only the caller's own tasks.
- The idempotency key for new tasks includes the caller, so two callers with the same
  `messageId` never share a task.
- Push notifications for a task go only to configs registered on that task by its owner.

**Isolation stops at the bridge.** Fin keeps context per `user.id` across conversations
(observed live: a new task's answer referred to an earlier task by the same user). Two A2A
tasks of one user are separate in the bridge, but Fin may use what it learned in one when
answering the other. To keep conversations independent on Fin's side, use separate
identities.

## Webhook authenticity

- `X-Fin-Agent-API-Webhook-Signature` must equal the hex HMAC-SHA256 of the raw body under
  `webhookSecret` (bare or `sha256=`-prefixed). It is compared in constant time.
- An unsigned or wrongly signed request is rejected with 401 before the body is parsed.
- An empty secret never verifies. The schema also requires the secret.
- A valid signature only proves the body came from someone who knows the secret. Rotate the
  secret in the Developer Hub and the binding together. A replay of a genuine webhook is
  de-duplicated by event id on the replica that saw it, but the marker is per replica and
  expires, so a replay can re-send push notifications. It cannot change task state. See
  [limitations.md](limitations.md).

## Notes on trust boundaries

- **Header identity needs overwrite, not append.** In header mode the bridge needs exactly
  one instance of the header. If the trusted front policy adds the header instead of
  overwriting it, the client's own instance is still present, the request has two instances
  and it is rejected as "caller identity is missing".
- **Webhook exemption.** Exempt the exact webhook path and the `POST` method from the
  authentication policy, not a prefix. See [deployment.md](deployment.md).
- **Procedure ids.** Any syntactically safe `run_procedure_<id>` is accepted; Fin decides
  whether the caller may run it.
- **Plaintext at rest.** Push secrets and conversation content are stored in plaintext in
  the remote storage and expire with `taskTtlMs`.
- **`webhookSecret` strength.** No minimum is enforced; use a long random secret.
- **Allow-listed push hosts.** The gateway sends client-chosen paths and credentials to them
  from its own address, so they must not trust that address.
- **Card cost.** Card requests can drive Fin capability calls; rate-limit them.

## Push notification SSRF controls

Push URLs come from A2A clients, and the gateway fetches them, so they are a server-side
request forgery risk. Controls (`src/ssrf.rs`, `src/handlers/push.rs`):

- **Operator allow-list.** Only hosts in `pushAllowedHosts` can be targets. Each is
  registered as a gateway service at start-up. An empty list disables push entirely: the push config methods return
  `PushNotificationNotSupported` (-32003).
- **URL checks** on every Create and on every allow-list entry:
  - `https` only;
  - no userinfo, no fragment, no whitespace, control or non-ASCII characters, at most 2048
    bytes;
  - multi-label DNS names only. `localhost` and local-only suffixes (`.localhost`, `.local`,
    `.internal`, `.localdomain`, `.home.arpa`) are refused;
  - IP literals in non-public ranges are refused: loopback, private, link-local (including
    the cloud metadata address), CGNAT, unspecified, multicast, broadcast, documentation,
    benchmarking, IPv6 unique-local, and IPv6 forms that embed a refused IPv4 address;
  - non-canonical numeric hosts (`2130706433`, `0177.0.0.1`, `0x7f.1`, `127.1`) are refused;
  - a port other than 443 needs that exact `host:port` on the allow-list.
- **Re-check at delivery.** The URL is checked against the current allow-list again before
  each push.
- **Header-safe secrets.** `token` and `authentication.credentials` must be visible ASCII,
  at most 4096 characters, so they cannot inject headers. Only the `Bearer` scheme is
  accepted.
- **Write-only secrets.** Get, List and the Create response never return `token` or
  `credentials`, only `authentication.scheme`.
- **Fixed error messages.** Errors never echo the URL, token or credentials.

**Residual risk: DNS rebinding.** The WebAssembly sandbox has no DNS resolver, so the checks
apply to names, not resolved addresses. An allow-listed name whose DNS is changed to point
inside your network would receive pushes. Allow-list only hosts whose DNS you control or
trust, and keep the gateway's egress controls as the backstop.

## Size and rate limits

| Limit | Value | Result |
|---|---|---|
| A2A request body | 1 MiB (declared and actual) | `PayloadTooLarge` (HTTP 413) |
| Webhook body | 1 MiB | 413 `{"error":"payload too large"}` (the gateway may refuse it earlier with a plain 413) |
| `messageId` | 1 to 256 characters | `InvalidParams` |
| Caller identity | 256 characters | rejected as missing identity |
| Events per task | 500 per replica | `InvalidParams` (a webhook event past the cap is acknowledged and dropped) |
| Tasks listed per user | newest 200 per replica | older tasks are not listed (`GetTask` still works) |
| Push configs per task | 5 live | `InvalidParams` |
| Push URL | 2048 bytes | `InvalidParams` |
| Fin call timeout | 10 s | `Upstream` "Fin is unreachable" |
| Push call timeout | 2 s | logged, not retried |
| New conversations per user | `maxNewConvPerUserHour` (off by default) | `RateLimited` with `Retry-After` |

`maxNewConvPerUserHour` stays off by default. With it off, only Fin's own API rate limit
bounds how many tasks (and Fin conversations or user-only escalations) one authenticated
caller can open, and each new task costs storage until `taskTtlMs`. Set it, or put a rate
limiting policy in front of the bridge, on any deployment exposed to untrusted callers.

The conversation cap protects Fin quota and cost. It is not a security boundary: the count
is summed across replicas and can briefly under-count, and storage errors fail open. Use a
gateway rate-limiting policy for hard limits.

## Logging

- Log lines carry the prefix `[fin-agent-a2a-bridge]`.
- Logs never contain the access token, the webhook secret, Fin request or response bodies,
  message text, push URLs (their query strings may hold secrets), push tokens or credentials.
- Logged: Fin call path and HTTP status, storage error classes, push outcomes by task id,
  config id and failure class, and at configure time the Fin host, Intercom version,
  streaming mode and replica id.
- Task ids and push config ids appear in push outcome lines. A bridge-minted task id is a
  hash, not user data, but a client-chosen config id is logged as given.

## Data at rest

Task state is stored in the gateway's remote data storage (namespace `fin-agent-a2a-bridge`)
for `taskTtlMs`: caller ids, message text, Fin answers and sources, and push configs
including their secrets. The policy does not turn on PDK data-store encryption, so protect
the storage backend as you would any store of user data. Nothing is deleted before the TTL.
See [state-and-storage.md](state-and-storage.md).

## Data sent to Fin

| Field | Content |
|---|---|
| `user.id` | The caller identity |
| `conversation_id` | The task id |
| `message.body` | The text parts of the A2A message |
| `context` (escalate) | The text of the escalate message |
| `response_format` | Only if configured |

Nothing else from the A2A request (headers, metadata, non-text parts) is forwarded.

## Content from Fin

Fin answers are passed through unchanged as text parts, usually HTML with citation markup.
The bridge does not sanitize them. A client that renders them, or an agent that passes them
to a model, should treat them as untrusted input. Procedure names and descriptions in the
agent card are length-capped, stripped of control characters and wrapped in
`<untrusted-content>` tags.

## Agent card URL

The card's interface URL is built from the request's `Host`/`:authority` and
`x-forwarded-proto` headers, which the client controls. The values are validated and used
for nothing else. The cache holds only the procedure list, never the URL, so a forged `Host`
cannot poison other callers' cards. Front the gateway with a canonical host, or rewrite the
card with an agent card policy.
