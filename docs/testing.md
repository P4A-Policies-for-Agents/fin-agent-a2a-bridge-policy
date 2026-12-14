# Testing

Run every command from `fin-agent-a2a-bridge-flex/`.

| Command | Needs | What it runs |
|---|---|---|
| `make test-unit` | Rust toolchain only | Unit and pipeline tests (`cargo test --lib`) |
| `make test` | Docker, plus `make build` (it runs it) | Unit tests plus the `pdk-test` integration tests in `tests/` |
| `make test-one TEST=<name>` | As `make test` | One test by name |
| `make run` | Docker, `anypoint-cli-v4`, a `.env.local` | The policy in a local gateway playground |

## Unit tests

The unit tests live next to the code (`#[cfg(test)]` modules), and `src/tests.rs` holds
whole-pipeline tests built with `pdk-unit`. They need no Docker and no credentials. They cover
routing, version negotiation, every operation, the fold, the webhook handler, push SSRF
checks and config CRUD, escalation claims and the store layer.

- In test builds the policy opens an **in-memory local store** instead of the remote store.
  The `pdk-unit` harness cannot resume a request after a timer once a storage side call has
  happened, and the blocking wait needs exactly that. The store logic is unit-tested on its
  own against a fake storage, so remote-store behaviour (gossip, CAS between replicas) is
  covered only by that fake.
- Fin is mocked with `pdk-unit` HTTP mocks. No test calls the real Intercom API.

## Integration tests

The `pdk-test` suite in `tests/` runs the built policy in an Omni Gateway container, with
`httpmock` standing in for Fin. It needs Docker and a prior `make build`. See
[`fin-agent-a2a-bridge-flex/tests/README.md`](../fin-agent-a2a-bridge-flex/tests/README.md)
for the scenarios it covers and how to run one of them.

What the suite does and does not prove:

- It uses the production build, so the task store is the PDK remote store. In local mode Flex
  serves that store from its own in-memory storage, so the tests exercise the remote-store code
  path but **not Redis**. The Redis half rests on live evidence from deployed gateways, not on
  a test in this repo.
- It runs one Flex container, so it cannot show two replicas converging. That behaviour is
  covered by unit tests on a multi-replica fake store (listed in the tests README).
- Flex 1.13 builds the policy's own Fin service with the system CA bundle, so the harness
  mounts a generated test certificate as the container's CA bundle instead of changing the
  policy.

## Playground

`make run` builds the policy, renders the playground configuration, creates a disconnected
gateway registration once, then starts the gateway on `http://localhost:8185` with Docker
Compose.

1. Create `.env.local` in the repository root (gitignored, never commit it) with
   `KEY: value` lines:

   ```
   FIN_AGENT_ACCESS_TOKEN: <your Fin Agent API token>
   FIN_WEBHOOK_SECRET: <your webhook signing secret>
   FIN_REGION: us
   ```

   `FIN_REGION` is optional (`us`, `eu` or `au`, default `us`). Values must not contain `&`
   or a backslash. Start from `.env.example`, which also lists keys that test tooling reads
   (`FIN_TEST_USER_ID`, `TUNNEL_BASE_URL`, `DEPLOYED_BASE_URL` and Anypoint keys). The policy
   reads none of them, and only the three above go into the playground configuration.
2. Run `make run`. It writes `playground/config/api.yaml` (mode 600, gitignored) from
   `playground/templates/api.yaml`, and `playground/config/registration.yaml` (gitignored).
3. The playground has no authentication policy, so the caller id comes from the `x-user-id`
   header (`userIdExpr: attributes.headers['x-user-id']`). Use this only locally.

With a real token, the playground calls the **real** Intercom API for the region. The
WireMock container is only the upstream for pass-through traffic. For Fin's answers to reach
the playground, Intercom must be able to call your webhook. Expose port 8185 through an
HTTPS tunnel, and register `https://<your-tunnel-host>/fin/webhook` in the Developer Hub.

```sh
# Agent card
curl -s localhost:8185/.well-known/agent-card.json | jq .

# Ask and wait (HTTP+JSON binding)
curl -s localhost:8185/message:send \
  -H 'content-type: application/json' -H 'a2a-version: 1.0' -H 'x-user-id: <test-user>' \
  -d '{"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"How do I reset my password?"}]}}' | jq .
```

## Testing against a live Fin workspace

Fin calls cost money, can reach real support staff, and are stored in your Intercom
workspace. When you test against a real workspace:

- Use a dedicated test user id, and set `maxNewConvPerUserHour` to cap new conversations.
- **Avoid `escalate` in a shared or production workspace.** It hands the conversation to
  human support.
- To exercise webhook handling without Fin, send a signed synthetic webhook. The signature is
  the hex HMAC-SHA256 of the exact body bytes:

  ```sh
  body='{"event_name":"fin_status_updated","conversation_id":"<task-id>","created_at_ms":1767225600000,"status":"resolved"}'
  sig=$(printf '%s' "$body" | openssl dgst -sha256 -hmac "$FIN_WEBHOOK_SECRET" -hex | sed 's/^.* //')
  curl -s https://<your-gateway-host>/<base>/fin/webhook \
    -H 'content-type: application/json' \
    -H "x-fin-agent-api-webhook-signature: sha256=$sig" \
    --data-binary "$body"
  ```

- Use `configuration.returnImmediately: true` to create a task without waiting, for example
  before you create push configs.
- Fin keeps context across conversations of the same user (see
  [limitations.md](limitations.md)). Use fresh test user ids when a test needs a clean
  conversation.
- Keep tokens and secrets out of shell history and logs. Never paste real conversation ids,
  user ids or workspace details into tickets or committed files.

For end-to-end A2A testing with a mock or real client, the P4A skill set includes an A2A
test flow. See the P4A documentation at https://www.p4a.ai.
