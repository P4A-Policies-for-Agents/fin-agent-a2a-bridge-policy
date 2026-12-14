# Configuration

The schema is `fin-agent-a2a-bridge-definition/gcl.yaml`. At configure time the policy
validates it into `config::Settings` (`fin-agent-a2a-bridge-flex/src/config.rs`) and checks
the identity expression (`src/identity.rs`). An invalid configuration is rejected when the
policy is configured, with a message that names the property. Messages about the two secrets
never contain their values, and both are redacted from debug output. Messages about other
properties may quote the rejected value (for example an unknown region).

## Properties

### Fin connection

| Property | Type | Default | Allowed values | Effect |
|---|---|---|---|---|
| `accessToken` | string, **required**, sensitive | none | non-empty after trimming | Intercom access token. It is sent as `Authorization: Bearer <token>` on every Fin call and is never accepted from or returned to A2A callers. |
| `region` | string (enum) | `us` | `us`, `eu`, `au` | Picks the Fin API host: `api.intercom.io`, `api.eu.intercom.io` or `api.au.intercom.io`. The host is registered as an outbound gateway service when the policy starts. |
| `intercomVersion` | string | `"2.18"` | `<major>.<minor>`, at least `2.14` | Value of the `Intercom-Version` header on every Fin call. See [API versions](fin-integration.md#api-versions). |
| `responseFormat` | string (enum) | unset | `html`, `markdown` | When set, it is sent to Fin as `response_format`. When unset the field is left out and Fin's default applies (HTML was observed). Fin can refuse an explicit value on some Intercom plans, so leave it unset unless your plan allows it. The Agent Card's output modes follow this value (`text/html` when unset or `html`, `text/markdown` for `markdown`). |

### Webhook

| Property | Type | Default | Allowed values | Effect |
|---|---|---|---|---|
| `webhookSecret` | string, **required**, sensitive | none | non-empty after trimming surrounding whitespace | HMAC-SHA256 key that verifies the `X-Fin-Agent-API-Webhook-Signature` header on Fin webhooks. Copy it from the Intercom Developer Hub. |
| `webhookPath` | string | `/fin/webhook` | must start with `/` | Path that receives Fin webhooks. It matches both with and without the API instance base path, so the callback URL is `<your-gateway-host><base-path><webhookPath>`. |

### Conversation behaviour

| Property | Type | Default | Allowed values | Effect |
|---|---|---|---|---|
| `mode` | string (enum) | `conversation` | `conversation`, `stateless-ask` | `conversation` starts each task with `/fin/start` and keeps one Fin conversation per task, so follow-up messages continue it. `stateless-ask` sends each new task to `/fin/ask` as a one-shot question: the task never reports `INPUT_REQUIRED` (it completes with the answer) and takes no follow-ups. |
| `escalatedState` | string (enum) | `input-required` | `input-required`, `failed` | A2A state shown while a task is escalated to a human. With `input-required` the task stays open and the user can keep writing. With `failed` the task becomes terminal. The state is sticky: see [Escalation](fin-integration.md#escalation). |
| `maxNewConvPerUserHour` | integer | `0` | `0` to 4294967295 | Best-effort cap on new Fin conversations per user per fixed clock hour. It counts new tasks and escalations without a task. `0` turns it off. Over the cap, the call fails with `RateLimited` and a `Retry-After` header counting to the end of the hour. Storage errors fail open. |

### Identity

| Property | Type | Default | Allowed values | Effect |
|---|---|---|---|---|
| `userIdExpr` | string | `authentication.principal` | `authentication.principal`, `attributes.headers['<name>']`, `attributes.headers["<name>"]`, `attributes.headers.<name>`, each optionally wrapped in `#[...]` | Where the caller identity (the Fin `user.id`) comes from. Header names may contain letters, digits, `-`, `_` and `.`, and are matched case-insensitively. Any other expression is rejected at configure time. See [identity-and-security.md](identity-and-security.md). |
| `discoveryUserId` | string | unset | any; blank means unset | Fin user id used to list Fin procedures for the public agent card. When unset, the public card shows only `ask` and `escalate` and makes no Fin call. |

There is no fallback between identity sources. A request that resolves no identity, a blank
one, one longer than 256 characters or one with control characters is rejected with
`InvalidParams` ("caller identity is missing").

### Timing and storage

| Property | Type | Default | Allowed values | Effect |
|---|---|---|---|---|
| `taskTtlMs` | integer | `86400000` (24 h) | 1 to 4294967295 | TTL of the remote data store that holds all task state. After it, tasks, events, push configs and dedupe markers expire. |
| `maxBlockMs` | integer | `30000` | at least 1 | Longest a blocking `SendMessage` waits for the task to settle. It also caps the 10 s streaming window. There is no upper bound in the schema, and behaviour of a request held longer than about 31.5 s is unverified. |
| `pollIntervalMs` | integer | `500` | at least 1, and not more than `maxBlockMs` | Delay between storage reads while a request waits. Lower values answer sooner and read storage more often. |
| `cardTtlMs` | integer | `300000` (5 min) | at least 1 | How long the procedures discovered for the public agent card are cached. A failed discovery is cached for `min(cardTtlMs, 30000)`. |

### Push and streaming

| Property | Type | Default | Allowed values | Effect |
|---|---|---|---|---|
| `pushAllowedHosts` | array of string | empty | each `host` or `host:port`, passing the SSRF checks | The only hosts push notifications can go to. Each entry is registered as an outbound gateway service at start-up. **Empty disables push**: the four push config methods answer `PushNotificationNotSupported` (-32003), and the card reports `pushNotifications: false`. Entries are trimmed and lowercased, blanks are skipped, and duplicates are removed (`host` and `host:443` are the same). An invalid entry fails configuration, and the error names only its index. |
| `streamingMode` | string (enum) | `buffered` | `buffered` | Only buffered streaming exists. The value `relay` is rejected with a message that points to the S5 spike note. See [decisions.md](decisions.md#adr-1-relay-streaming-dropped). |

### Interactions

- `pollIntervalMs` must not exceed `maxBlockMs`.
- The streaming window is `min(10000, maxBlockMs)`. With `maxBlockMs` below 10 s, streams are
  shorter too.
- A `pushAllowedHosts` entry equal to the Fin API host is not registered a second time.
- `mode: stateless-ask` turns any `INPUT_REQUIRED` into `COMPLETED`. With
  `escalatedState: input-required` that includes an escalated stateless task. With `failed`
  it stays `FAILED`.
- `taskTtlMs` bounds everything stored: an `INPUT_REQUIRED` task left alone longer than the
  TTL disappears (`TaskNotFound`), and a Fin webhook redelivered after the TTL is treated as
  new.

## Example: minimal binding

The minimum is the two secrets. This assumes an authentication policy runs before the bridge
and sets a per-user principal.

```yaml
accessToken: "<your-intercom-access-token>"
webhookSecret: "<your-fin-webhook-signing-secret>"
```

## Example: complete binding

```yaml
accessToken: "<your-intercom-access-token>"
webhookSecret: "<your-fin-webhook-signing-secret>"
region: eu
intercomVersion: "2.18"
webhookPath: /fin/webhook
# responseFormat: markdown        # only if your Intercom plan allows it
mode: conversation
escalatedState: input-required
userIdExpr: "authentication.principal"
discoveryUserId: "<a-fin-user-id-for-discovery>"
taskTtlMs: 86400000
maxBlockMs: 30000
pollIntervalMs: 500
cardTtlMs: 300000
maxNewConvPerUserHour: 20
pushAllowedHosts:
  - hooks.example.com
  - notify.example.org:8443
streamingMode: buffered
```

## Example: header identity (trusted upstream only)

Use this only when a trusted policy in front of the bridge sets or overwrites the header.
Otherwise any client can claim any Fin user.

```yaml
accessToken: "<your-intercom-access-token>"
webhookSecret: "<your-fin-webhook-signing-secret>"
userIdExpr: "attributes.headers['x-user-id']"
```

## Configure-time errors

| Message | Cause |
|---|---|
| `accessToken must not be empty` / `webhookSecret must not be empty` | Empty secret (a missing one fails the schema first). |
| `unknown region '<v>' (expected us, eu or au)` | Region outside the enum. |
| `intercomVersion '<v>' is not of the form <major>.<minor>` | Malformed version. |
| `intercomVersion <v> is below the minimum 2.14` | Version below 2.14. |
| `webhookPath must start with '/'` | Relative path. |
| `unknown responseFormat '<v>' (expected html or markdown)`, `unknown mode '<v>'`, `unknown escalatedState '<v>'`, `unknown streamingMode '<v>'` | Value outside the enum. |
| `streamingMode 'relay' is not supported: spike S5 failed (...)` | `relay` requested. |
| `<name> must be >= 1, got <v>` | A zero timing value. |
| `taskTtlMs must be <= 4294967295` | TTL too large for the store. |
| `pollIntervalMs must not exceed maxBlockMs` | Inconsistent timings. |
| `maxNewConvPerUserHour out of range: <v>` | Negative or too large. |
| `pushAllowedHosts[<i>] is invalid: <reason>` | Entry `<i>` failed the host checks. The entry itself is not echoed. |
| `userIdExpr '<v>' is not supported: use authentication.principal or attributes.headers['<header-name>']` | Any other identity expression. |

The exact wording lives in `src/config.rs` and `src/identity.rs`.
