# Fin Agent A2A Bridge Policy

A MuleSoft Omni Gateway custom policy (PDK 1.11.0, Rust to WASM) that exposes
Intercom's **Fin Agent API** as an **A2A v1.0** agent over the JSON-RPC and
HTTP+JSON bindings.

> Status: scaffold. The configuration schema and the validated `Settings` view
> exist; the A2A and Fin wire layers, storage, and handlers are added task by task.
> See [docs/architecture/ARCHITECTURE.md](docs/architecture/ARCHITECTURE.md).

## Layout

- `fin-agent-a2a-bridge-definition/`: `gcl.yaml` schema, `exchange.json`, icon.
- `fin-agent-a2a-bridge-flex/`: the Rust implementation, tests and playground.

## Build and test

Requires Rust 1.97.0 (pinned in `rust-toolchain.toml`) and `cargo-anypoint` 1.11.0.

```
cd fin-agent-a2a-bridge-flex
make setup      # installs cargo-anypoint 1.11.0
make test-unit  # unit tests, no Docker
make build      # builds the WASM policy and generated definition/implementation
```

`make build` builds the definition locally, regenerates `src/generated/config.rs`
from `gcl.yaml`, and keeps all intermediate files under `target/` (nothing is written
to `~/.exchange`). It requires `jq`.

Publishing and releasing go through the P4A platform only.

## License

Apache 2.0, see [LICENSE](LICENSE).

## Local playground

The playground runs the policy in a Flex Gateway container with a WireMock backend. Secrets
stay out of git:

- `playground/templates/api.yaml` is the tracked template with placeholders.
- `make playground-config` renders the gitignored `playground/config/api.yaml` from the
  template, reading `FIN_AGENT_ACCESS_TOKEN`, `FIN_WEBHOOK_SECRET` and `FIN_REGION` from
  `.env.local` (one directory above the crate). Nothing is printed.
- `make playground-registration` creates the disconnected Flex registration once, into the
  gitignored `playground/config/registration.yaml`.
- `make run` does both, then starts the stack on port 8185 (the Fin API listener).

Expose port 8185 (for example with a tunnel) to receive Fin webhooks at `/fin/webhook`. Only
do this with the gateway running and the webhook secret set.

Target variables in `.env.local` (copy `.env.example`): `TUNNEL_BASE_URL` for local testing
through a tunnel to port 8185, and `DEPLOYED_BASE_URL` for a deployed gateway. Test tooling
reads them to pick where to send requests and which callback URL to register. The policy
does not read them.
