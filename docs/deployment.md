# Deployment

## Build

The policy uses the split layout. `fin-agent-a2a-bridge-definition/` holds the schema
(`gcl.yaml`, `exchange.json`). `fin-agent-a2a-bridge-flex/` holds the Rust implementation.

```sh
cd fin-agent-a2a-bridge-flex
make setup   # once: installs cargo-anypoint 1.11.0
make build   # builds the definition, generates src/generated/config.rs, compiles the WASM
```

Requirements: the Rust toolchain pinned in `rust-toolchain.toml` (1.97.0, with the
`wasm32-wasip1` target), `cargo-anypoint` 1.11.0 and `jq`. `make build`:

- builds the definition and stages it under `target/` (it never writes to your real
  `~/.exchange`);
- regenerates `src/generated/config.rs` from the built `gcl.yaml`, and strips the generated
  `init` (the policy defines its own `init` that registers the Intercom and push services);
- compiles `target/wasm32-wasip1/release/fin_agent_a2a_bridge_policy.wasm`, then runs
  `cargo-anypoint build-policy` with a minimum gateway runtime of **1.9.3**;
- writes the policy reference name to `target/policy-ref-name.txt`.

| Asset | Id | Version |
|---|---|---|
| Policy definition | `fin-agent-a2a-bridge-policy` | 0.1.0 |
| Policy implementation | `fin-agent-a2a-bridge-policy-flex` | 0.1.0 |

The `groupId` in `exchange.json` and `Cargo.toml` is an all-zero placeholder, not a real
organization id.

## Publish

Publish and release only through the P4A (Policies 4 Agents) platform: catalog submission,
then deploy to a workspace. The platform builds the policy from the repository and publishes
it to your Anypoint organization. See the P4A documentation at https://www.p4a.ai. Do not
publish with `make publish`, `anypoint-cli` Exchange commands or the Exchange API.

## Runtime topology

```
A2A client ──▶ auth policy ──▶ agent card policy (optional) ──▶ fin-agent-a2a-bridge ──▶ (upstream: pass-through only)
                                                                      │
Intercom ── signed webhook ──▶ POST <base>/fin/webhook ───────────────┘
                                                                      └──▶ Intercom Fin Agent API (registered service)
```

### API instance

- Create an Omni Gateway API instance with a base path, for example `/fin-agent/`. The
  bridge answers A2A traffic, the agent card and the webhook itself. Only traffic it does not
  recognise as A2A (for example `GET` on the base path) reaches the upstream. Choose an
  upstream that is harmless for that traffic.
- **Outbound TLS (Flex 1.13).** A `tls-outbound` binding has no effect on the services this
  policy registers itself. They use the system CA bundle, so push receivers need publicly
  trusted certificates. See [limitations.md](limitations.md).
- The Intercom host is derived from `region` and registered as an outbound service when the
  policy starts. It does not need to be the upstream.
- Each host in `pushAllowedHosts` is registered the same way. Adding a host is a
  configuration change, not a republish.

### Companion policies

| Order | Policy | Why |
|---|---|---|
| 1 | An authentication policy (JWT validation, client id enforcement, ...) | Sets `authentication.principal`, which is the default `userIdExpr`. Without a principal, every A2A request is rejected with "caller identity is missing". See [identity-and-security.md](identity-and-security.md#caller-identity). |
| 2 | The MuleSoft A2A agent card policy (optional) | Rewrites the interface URLs in the agent card to your public URL (its consumer URL setting). It must run **before** the bridge, because the bridge answers the card request itself. |
| 3 | `fin-agent-a2a-bridge` | |

Observed in practice:

- With the agent card policy at order 1 and the bridge at order 2, the card URLs were
  rewritten. The change took about 2.5 minutes to appear.
- API Manager can renumber policy orders when you add or remove a policy. Setting an order
  that another policy already has produced duplicate orders. Check the effective order after
  every change.
- The webhook needs no authentication policy, because the bridge verifies Intercom's HMAC
  signature. Intercom cannot send your gateway credentials, so if your authentication policy
  applies to every path, exempt `<base>/fin/webhook` (for example with a resource-level
  condition). Otherwise Intercom's calls are rejected before they reach the bridge. Exempt
  that exact path and the `POST` method only, never a prefix such as `/fin/*`: A2A routes
  accept one leading tenant segment, so `<base>/fin/message:send` is a valid A2A route and
  would skip authentication under a wildcard exemption.

### Webhook URL

Register `https://<your-gateway-host>/<base>/fin/webhook` in Intercom (see
[fin-integration.md](fin-integration.md#intercom-setup)). The bridge matches `webhookPath`
both with and without the API base path, and only for `POST`.

### Gateway limits

- Request bodies over 1 MiB are rejected. For A2A requests the bridge returns a
  `PAYLOAD_TOO_LARGE` error (see [a2a-operations.md](a2a-operations.md#errors)). For webhooks
  it returns `413` when the declared length is too large. A webhook body over 1 MiB on a deployed
  gateway was rejected earlier by the gateway itself, with a plain-text `413`.
- Response timeouts. A blocking `SendMessage` of 16.8 s and one of 31.5 s both completed on a
  deployed gateway. Behaviour past about 31 s is **unverified**. Keep `maxBlockMs` at or
  below the default 30 s unless you have tested a longer value on your gateway. Streams stay
  under 10 s by design (see [streaming-and-push.md](streaming-and-push.md)).

## Configuration changes

- A configuration-only change to the policy binding took effect about 40 to 47 s after it was
  made, even though the deployment reported "applied" after about 10 s. Wait about a minute
  before you test a change.
- The policy re-runs its start-up on every configuration change, so new push hosts or a new
  region are registered without a republish.

## Upgrades and multi-replica

- Stored records carry no format version. A release that changes a stored format could
  leave tasks created before the upgrade unreadable until the TTL expires them. Check the
  release notes, and upgrade when no task you need is still open.
- Several replicas share task state through the gateway's distributed storage. Replication
  delay between replicas has **not been measured**. See
  [state-and-storage.md](state-and-storage.md).
