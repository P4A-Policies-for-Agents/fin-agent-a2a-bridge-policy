# Tests

Unit tests live next to the code (`src/**`, mostly `src/tests.rs`) and need nothing but the
toolchain. Integration tests live here. They run the built WASM in Flex Gateway local mode on
Docker through `pdk-test`, with one httpmock container standing in for Fin, the push receiver
and the API backend.

## Run

| Command | What it runs | Needs |
| --- | --- | --- |
| `make test-unit` | unit tests only | toolchain |
| `make test` | `make build`, then unit and integration tests | Docker running |
| `make test-one TEST=<name>` | `make build`, then the tests whose name contains `<name>` | Docker running |

Docker is the only requirement. **No credentials are needed.** The tests use fixture secrets
(`tests/common/mod.rs`: `it-fixture-access-token`, `it-fixture-webhook-secret`) and never reach
the network outside the Docker network that `pdk-test` creates. A fresh clone with Docker passes.

- `make test` and `make test-one` first run `make test-registration`, which creates
  `tests/config/registration.yaml` once with `flexctl registration create --mode=disconnected`
  (a local-mode registration, no Anypoint account). The file is gitignored and device-specific.
  Delete it to regenerate.
- The Flex image is `mulesoft/flex-gateway:1.13.0`. Override it with
  `make test FLEX_TEST_IMAGE_VERSION=<tag>` (it sets `PDK_TEST_FLEX_IMAGE_VERSION`).
- `pdk-test` runs the tests one at a time. Each test starts its own Flex and httpmock (about
  13 s each).
- After a run, the container logs are in `target/pdk-test/requests/<test>/` (`api.intercom.log`
  is Flex, `mock.log` is httpmock).

## Topology

```text
 test ──http──▶ api.intercom.io:8081  (Flex: the A2A API with the policy, upstream mock:5000/backend/)
                api.intercom.io:443   (Flex: a TLS terminator API, upstream mock:5000/)
 policy ──https──▶ api.intercom.io:443 ──http──▶ mock:5000/fin/...       Fin calls
 policy ──https──▶ api.intercom.io:443 ──http──▶ mock:5000/receiver/...  push deliveries
```

The policy derives the Fin host from `region` (`https://api.intercom.io` for `us`), and
`pdk-test` offers one plain-HTTP httpmock per test with no custom containers. So the Flex
container is named `api.intercom.io`, which the Docker network resolves to itself, and it hosts
a second API on 443 that terminates TLS and forwards to the mock. The policy code and config are
not changed for the tests.

TLS trust: each run generates a self-signed certificate for `api.intercom.io` (`rcgen`, under
the cargo test temp dir, never committed). The policy registers its own Fin service at init, and
Flex builds that cluster with the system CA bundle, ignoring a `tls-outbound` binding on the same
service name (checked on Flex 1.13.0). So the harness mounts the test certificate as the
container's `/etc/ssl/certs/ca-certificates.crt`. Certificate validation stays on, including the
`api.intercom.io` SAN check. Nothing in the container makes other outbound TLS calls.

Every test registers a backend sentinel (any path under `/backend`) and asserts it got zero
requests, so every A2A call is answered by the policy and never proxied upstream.

## What is covered

| Test | Covers |
| --- | --- |
| `hard_gate_blocking_send_settled_by_webhook_during_wait` | New-task blocking SendMessage: Fin called once, a signed webhook delivered during the wait settles the task, the response is COMPLETED, zero backend requests |
| `jsonrpc_send_webhook_get_task_round_trip` | SendMessage → signed webhook → GetTask on JSON-RPC |
| `http_json_send_webhook_get_task_round_trip` | The same on HTTP+JSON (`POST /message:send`, `GET /tasks/{id}`) |
| `version_gate_rejects_unsupported_version_on_both_bindings` | `A2A-Version: 0.3` is -32009 in-band on JSON-RPC and 400 `FAILED_PRECONDITION` on HTTP+JSON |
| `streaming_send_returns_buffered_event_stream` | `POST /message:stream` answers `text/event-stream` with task, artifactUpdate and statusUpdate |
| `push_delivered_to_allow_listed_host_and_other_hosts_refused` | A push config on a `pushAllowedHosts` host gets the push. Any other host is refused at create time |
| `bad_hmac_webhook_rejected_without_state_change` | A wrongly signed webhook gets 401 and the task stays WORKING |
| `default_identity_rejects_spoofed_user_header` | Without `userIdExpr`, a spoofed `x-user-id` is refused (`caller identity is missing`). Every other test runs with the header opt-in |

### Storage

The integration build is the production build, so the task store is
`DataStorageBuilder::remote`. In local mode without a shared-storage configuration, Flex serves
the remote-store API from its built-in shared storage (`flex-agent-storage.sock`, in memory, one
container). The tests exercise the remote-store code path, side calls included, but **not Redis**:
`pdk-test` cannot start a Redis container, so there is no shared Redis to configure.

### Not covered here

- **Two-replica convergence.** Two replicas sharing a store would need two Flex containers on one
  Redis. `pdk-test` 1.11 offers neither a Redis service nor custom containers, and each Flex's
  built-in storage is private to its container. Convergence is covered by the unit tests on the
  multi-replica fake storage: `src/store/events.rs`
  (`load_events_sorted_by_created_at_across_replicas`, `header_absent_semantics_and_cross_replica_reads`,
  `replica_only_writes_own_keys`), `src/store/counters.rs`, `src/store/card.rs`,
  `src/store/registry.rs`, and `src/handlers/push.rs` (`create_rejected_when_record_cap_reached`).
