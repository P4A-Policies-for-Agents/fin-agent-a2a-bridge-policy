# State and storage

The bridge keeps no task state in memory between requests. Every request rebuilds the task
from storage. That way a webhook that lands on one replica and a `GetTask` that lands on
another see the same task.

## The store

- One remote PDK DataStorage store named `fin-agent-a2a-bridge`, opened with `taskTtlMs`
  (default 24 h) as its TTL. On a multi-replica gateway, the gateway replicates it between
  replicas (gossip), so it is eventually consistent.
- **Nothing is ever deleted.** Under gossip, a delete can resurrect or destroy entries, so
  removal is modelled as data (tombstones, terminal events) and the TTL cleans up.
- **Each replica writes only its own keys**, under `pod:{replica}:`. The replica id is the
  gateway instance name (the PDK `flex_name`, which is the Envoy node id). On a Flex 1.15.0
  private-space gateway with two pods, each pod reported its own id (observed on card
  responses from a diagnostic build), so pods do not share a key set. This was checked on that
  deployment type only; if a gateway gave two pods the same id, they would share one key set
  and their CAS writes would no longer be isolated. The policy logs `replica=<id>` when it
  starts. Reads fan out over every registered replica and merge the results.
  CAS is only safe within one replica under gossip, so this layout avoids lost updates
  between replicas.
- **Not encrypted at rest.** The policy does not turn on the PDK 1.11 experimental store
  encryption. See [identity-and-security.md](identity-and-security.md#data-at-rest).
- Unit tests use an in-memory local store instead (see [testing.md](testing.md)). The store
  logic is the same.

## Keys

| Key | Value | Written |
|---|---|---|
| `replica-registry` | Set of replica ids. The only shared key. | At start-up, and re-asserted on every request if this replica is missing |
| `pod:{r}:task:{id}` | Task header: task id, owner user id, creation time, mode (`conversation` or `stateless-ask`) | Once per task (`Absent`) |
| `pod:{r}:user:{user}` | List of the user's task ids, the newest 200 per replica | When a task is created |
| `pod:{r}:ev:{conversation}` | This replica's list of events for the conversation (Fin webhook events and local events), at most 500 per replica | Append per event |
| `pod:{r}:seen:{eventId}` | Marker that this replica has processed a webhook event | First delivery (`Absent`) |
| `pod:{r}:push:{taskId}` | Push config records and tombstones, at most 20 per replica | Create and Delete |
| `pod:{r}:esc:{mintedId}` | Claim record for a user-only escalation | See [fin-integration.md](fin-integration.md#escalation) |
| `pod:{r}:cnt:conv:{user}:{hour}` | This replica's count of new conversations for the rate cap | Before each new Fin conversation, when the cap is on |
| `pod:{r}:card` | Cached procedure list for the agent card | After a capabilities fetch |

**Event cap.** One replica keeps at most 500 events per conversation
(`MAX_EVENTS_PER_TASK`). Every append rewrites the whole list and every read deserialises it,
so the cap bounds both. An append past the cap is refused: a caller's `SendMessage` or
`CancelTask` gets `InvalidParams` ("task has reached its event limit"), and a webhook event
for the task is acknowledged with 200 and dropped (a redelivery could never be stored).
A repeated user-only escalation that Fin answers with a conversation that is already
escalated appends nothing.

Read-modify-write cycles use CAS with at most 8 retries. If they are exhausted, the request
fails with an internal error. The registry is the exception: two replicas registering at once
can drop one entry, so each reader always includes its own replica id, and every request
re-adds the replica if it is missing.

## The fold

Task state is a pure function of the header and every known event of the conversation.
`GetTask`, `ListTasks`, the stream, push bodies and the blocking `SendMessage` all compute it
the same way:

1. Collect the events from every replica and de-duplicate them by event id.
2. Sort by `created_at_ms`. Within one millisecond, order by rank (other events 0, Fin
   closes `resolved`/`complete` 1, user messages 2), then by event id.
3. Start in `SUBMITTED`, with the task's creation time as the timestamp.
4. Apply each event:
   - A user message gives `WORKING` and appends to `history`. It also lifts an escalation hold.
   - A Fin reply appends an artifact `fin-reply` and an agent message. The state comes from the
     reply's status, or is `WORKING` if it has none.
   - A status event gives the mapped state (see [fin-integration.md](fin-integration.md#status-mapping)).
   - `csat_requested` changes nothing.
   - Cancel gives `CANCELED`.
5. **Stop at the first terminal state.** Later events are ignored.
6. **Escalation hold.** After an `escalated` status, Fin's `resolved`/`complete` keeps the
   escalated state instead of completing the task. Only a user message (which reopens the
   task) or a cancel ends the hold. See [decisions.md](decisions.md#adr-3-escalation-hold).
7. `status.message` is the last agent message when the state is `INPUT_REQUIRED`,
   `COMPLETED` or `FAILED`. `status.timestamp` is the time of the last applied event.
8. In `stateless-ask` mode, a final `INPUT_REQUIRED` is reported as `COMPLETED`.

### Consequences

- **Clocks.** Fin's events carry Fin's timestamps, and local events (user message, cancel,
  escalation) carry the gateway clock. Order across the two depends on the clocks agreeing. A
  large skew can put a user message before the Fin reply it answers.
- **Same millisecond.** A user message in the same millisecond as a Fin close sorts after
  the close. On a held (escalated) task that reopens the task as intended. On a task that is
  not held, the close completes the task first and the user message is ignored. In practice
  this needs a sub-millisecond race with Fin.
- **Order-independent.** Events can arrive in any order and from any replica. The result
  depends only on the set of events.
- **Late replication.** An event that has not yet gossiped to the reading replica is simply
  missing from that read, and appears on a later read.

## Lifetime

- Every key carries the `taskTtlMs` TTL. After it expires the task is unknown (`TaskNotFound`).
  If one of a task's keys expires before another, the task can be partly visible. For example,
  the header can outlive an event list. Keep the TTL well above the longest conversation you
  need to read back.
- Webhook events for conversations the bridge did not start (for example other Intercom
  traffic sent to the same webhook) are stored anyway, and wait for the TTL.
- The `seen` markers also last for the TTL. A redelivery after that is treated as new, but the
  per-replica event list still drops the duplicate while that list lives.

## Cost

- One request reads the registry, then one key per replica for each record it needs.
- `GetTask` reads the header and the event lists.
- `ListTasks` reads the user's id index (at most 200 ids per replica, oldest dropped
  first), pages over the ids, and only then loads and folds the tasks of that page, so one
  call loads at most `pageSize` tasks.
- The blocking `SendMessage` and the stream re-read the events every `pollIntervalMs`
  (default 500 ms) until the task settles or the wait ends.

**Replied event ids.** A `fin_replied` event id is derived from the reply body and its
`created_at_ms`. Two identical replies in the same millisecond share an id, so the second is
treated as a redelivery and is not stored. This only affects display and is harmless.
