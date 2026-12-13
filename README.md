# Fin Agent A2A Bridge Policy

A MuleSoft Omni Gateway custom policy (PDK 1.11.0, Rust to WASM) that exposes Intercom's
**Fin Agent API** as an **A2A v1.0** agent, over the JSON-RPC and HTTP+JSON bindings.

A2A clients send messages, and the bridge starts or continues Fin conversations. Fin's
answers arrive as signed webhooks, and the bridge folds them into A2A tasks. Clients read
those tasks by blocking `SendMessage`, buffered streaming, `GetTask`/`ListTasks` or push
notifications. Escalation to human support and Fin procedures are exposed as agent skills.

## Documentation

Start at [docs/README.md](docs/README.md). Quick links:

- [Overview](docs/overview.md)
- [Configuration](docs/configuration.md)
- [Deployment](docs/deployment.md)
- [Testing](docs/testing.md)
- [Limitations](docs/limitations.md)
- [Architecture](docs/architecture/ARCHITECTURE.md)

## Layout

- `fin-agent-a2a-bridge-definition/`: the `gcl.yaml` schema, `exchange.json` and the icon.
- `fin-agent-a2a-bridge-flex/`: the Rust implementation, tests and the local playground.

## Build and test

Requires Rust 1.97.0 (pinned in `rust-toolchain.toml`), `cargo-anypoint` 1.11.0 and `jq`.

```sh
cd fin-agent-a2a-bridge-flex
make setup      # installs cargo-anypoint 1.11.0
make test-unit  # unit tests, no Docker
make build      # builds the WASM policy and the generated definition and implementation
make test       # unit plus integration tests (Docker)
make run        # local playground on port 8185 (see docs/testing.md)
```

`make build` keeps every intermediate file under `target/`, and never writes to
`~/.exchange`.

## Publishing

Publishing and releasing go through the P4A (Policies 4 Agents) platform only. See
[docs/deployment.md](docs/deployment.md#publish).

## License

Apache 2.0, see [LICENSE](LICENSE).
