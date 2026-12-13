# Fin Agent A2A Bridge documentation

The Fin Agent A2A Bridge is an Omni Gateway custom policy that exposes Intercom's Fin Agent
API as an A2A v1.0 agent.

## Reading order

New to the policy? Read these in order:

1. [overview.md](overview.md): what it does, the end-to-end flow, and the operations it
   supports.
2. [deployment.md](deployment.md): build, publish, API instance and companion policies.
3. [configuration.md](configuration.md): every property, examples and configure-time errors.
4. [fin-integration.md](fin-integration.md): Intercom setup, webhooks, status mapping and
   escalation.
5. [limitations.md](limitations.md): what does not work, or is not verified.

## Reference

| Document | Covers |
|---|---|
| [a2a-operations.md](a2a-operations.md) | Routing, version negotiation, every A2A operation, skills, the agent card, errors |
| [streaming-and-push.md](streaming-and-push.md) | Buffered streaming, SSE event shapes, push notification configs and delivery |
| [identity-and-security.md](identity-and-security.md) | Trust model, caller identity, owner isolation, webhook signatures, SSRF controls, logging, data handling |
| [state-and-storage.md](state-and-storage.md) | Storage keys, the event fold, TTL and cost |
| [testing.md](testing.md) | Unit and integration tests, the local playground, safe live testing |
| [decisions.md](decisions.md) | Decision log (ADRs) |
| [architecture/ARCHITECTURE.md](architecture/ARCHITECTURE.md) | The detailed design reference |
| [agent-notes/](agent-notes/) | Spike reports: [S1 to S4](agent-notes/2026-12-12-spikes.md), [S5 streaming](agent-notes/2026-12-13-s5-streaming.md) |

## Conventions

- "Omni Gateway" is the product. Toolchain names keep "Flex" (`cargo-anypoint`, the
  `fin-agent-a2a-bridge-flex` directory, `-flex` asset ids), because the toolchain has not been
  renamed.
- Placeholders look like `<your-gateway-host>`, `<base>` and `<task-id>`.
- **Unverified** marks behaviour that was not observed on a deployed gateway or a live
  Fin workspace.
