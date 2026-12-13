# Overview

The Fin Agent A2A Bridge is a custom Omni Gateway policy. It makes Intercom's
[Fin Agent API](https://developers.intercom.com/) reachable as an
[A2A v1.0](https://a2a-protocol.org/) agent. An A2A client sends A2A requests to an API
instance on the gateway. The policy answers them itself, calling Fin on the way, and never
forwards A2A traffic to the upstream.

- **Protocol:** A2A v1.0 only, over the JSON-RPC and HTTP+JSON bindings. There is no A2A
  v0.3 support and no gRPC binding.
- **Build:** a PDK 1.11.0 policy in Rust, compiled to WebAssembly (`wasm32-wasip1`). It uses
  the split model, with a definition project (`fin-agent-a2a-bridge-definition`) and an
  implementation project (`fin-agent-a2a-bridge-flex`). The toolchain still uses the "Flex"
  naming. The product is Omni Gateway.
- **State:** tasks are rebuilt from events kept in the gateway's remote data storage, so
  every replica can answer for every task.

## Who it is for

- **Gateway operators** who want to put Fin behind their gateway's authentication, rate
  limiting and logging, and publish it to an agent network as a standard A2A agent.
- **A2A client developers** (orchestrator agents, agent networks, test tools) who want to talk
  to Fin through A2A instead of the Intercom-specific API.

## What a client can do

| A2A operation | What happens |
|---|---|
| `SendMessage` | Starts a Fin conversation, or continues one, and waits (bounded) for Fin's answer. |
| `SendStreamingMessage`, `SubscribeToTask` | The same, answered as one buffered SSE body (see [streaming-and-push.md](streaming-and-push.md)). |
| `GetTask`, `ListTasks` | Read the caller's own tasks. |
| `CancelTask` | Marks the task canceled in the bridge. Fin has no cancel API. |
| Push notification config CRUD | Register an HTTPS webhook (on an operator allow-list) that receives task status updates. |
| Agent card, `GetExtendedAgentCard` | Discovery: the skills `ask`, `escalate` and any Fin procedures. |

Skills are chosen per message with `message.metadata.skillId`: `ask` (default), `escalate`
(hand over to a human) or `run_procedure_<id>`. See [a2a-operations.md](a2a-operations.md).

## End-to-end flow

Fin is asynchronous. A Fin call only acknowledges the request. The answer arrives later as a
signed webhook, which may land on any gateway replica. The bridge stores that webhook as an
event, and the waiting request (or a later `GetTask`) folds the events into the A2A task.

```mermaid
sequenceDiagram
    autonumber
    participant C as A2A client
    participant G as Omni Gateway<br/>(auth policy, then bridge)
    participant S as Remote data storage
    participant F as Fin Agent API

    C->>G: SendMessage (A2A-Version: 1.0)
    G->>G: resolve caller identity (principal)
    G->>F: POST /fin/start {conversation_id, message, user}
    F-->>G: 2xx ack (status thinking)
    G->>S: task header + user message event
    loop every pollIntervalMs, up to maxBlockMs
        G->>S: read events, fold task
    end
    F->>G: POST <base>/fin/webhook (signed fin_replied / fin_status_updated)
    G->>G: verify HMAC signature
    G->>S: append event, mark seen
    G-->>F: 200 {"ok":true}
    G-->>C: Task (INPUT_REQUIRED with Fin's answer, or WORKING if the wait ran out)
    C->>G: GetTask / SubscribeToTask (later)
    G->>S: read events, fold task
    G-->>C: Task
```

The same flow in ASCII:

```
A2A client --SendMessage--> [ gateway: auth policy -> bridge policy ] --/fin/start--> Fin
                                     |       ^                                         |
                          header +   |       |  fold events                            |
                          user event v       |  (poll until settled)                   |
                               [ remote data storage ] <--append event-- webhook <-----+
                                                          (signed, any replica)
```

Key points:

- **One id for everything.** For a conversation the bridge starts, the A2A `taskId`, the A2A
  `contextId` and the Fin `conversation_id` are the same value. The bridge picks it (a hash of
  the caller and the `messageId`), so a retried `SendMessage` maps to the same task. See
  [fin-integration.md](fin-integration.md).
- **Bounded waits.** A blocking `SendMessage` waits up to `maxBlockMs` (default 30 s).
  Streaming calls wait up to 10 s. A task that has not settled in time is returned as
  `TASK_STATE_WORKING`, and the client follows up with `GetTask` or `SubscribeToTask`.
- **Owner isolation.** Each task belongs to the caller identity that created it. Other callers
  get `TaskNotFound`. See [identity-and-security.md](identity-and-security.md).

## Where to go next

- Configure it: [configuration.md](configuration.md)
- Deploy it: [deployment.md](deployment.md)
- Wire up Intercom: [fin-integration.md](fin-integration.md)
- Know the limits: [limitations.md](limitations.md)
- Internals: [architecture/ARCHITECTURE.md](architecture/ARCHITECTURE.md)
