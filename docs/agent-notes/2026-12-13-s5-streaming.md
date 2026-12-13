# S5 real-streaming gate (2026-12-13)

Throwaway experiment run against Omni Gateway 1.13.0 (local mode, Docker) with PDK 1.11.0 and a local
heartbeat SSE upstream. The spike code ran on branch `spike/s5-streaming` as uncommitted edits
(`src/spike_s5.rs`, a two-line hook in `src/lib.rs`, `futures = "0.3"` in `Cargo.toml`, and a
playground compose override). None of it is committed. Only this note is.

## Summary

| Question | Outcome |
| --- | --- |
| Can a RESPONSE-phase filter `write_chunk` new events incrementally while an upstream holds the SSE connection open? | YES, but only with a non-PDK workaround (raw `resume_http_response` hostcall). With PDK APIs alone the response stays buffered until the stream ends. |
| Can it wake on something other than an upstream chunk (a timer)? | NO. Writing on a timer wake-up crashes the WASM VM. The upstream heartbeat is the only usable wake-up. |
| Event latency (webhook stored to client receipt) | Uniform in [0, heartbeat interval]. hb 1 s: p50 527 ms, max 949 ms. hb 5 s: p50 2484 ms, max 4419 ms. |
| Connection limit | 15 s by default (gateway `response-timeout`). Raised to 3600 s with `response-timeout-flex`, a stream stayed open 900 s, until the upstream closed it, with no cut. No idle cut at 70 s; a silent gap is cut at 300 s. |
| Client disconnect | The filter future is dropped (no leak seen). The filter is not told, and it cannot end the response itself. |
| Incremental or buffered? | Incremental with the workaround (one socket read per heartbeat). Fully buffered without it. |
| **Verdict for `streamingMode: relay` as the default** | **FAIL (relay is PARTIAL as an opt-in experiment).** Keep `buffered` as the default. |

## Question

With the PDK `experimental` feature and an upstream that holds an SSE connection open with periodic
heartbeats, can a RESPONSE-phase filter `write_chunk` new events (read from DataStorage as Fin webhooks
arrive) to the client incrementally, waking on something that is not an upstream chunk (heartbeat
cadence or a timer)? Measure event latency, the connection-buffer limit, client-disconnect behavior,
operator burden, and whether chunks arrive incrementally.

## Configuration

- Gateway: `mulesoft/flex-gateway:1.13.0`, local mode, `make -o playground-config run` with
  `COMPOSE_PROJECT_NAME=s5spike`, host port 8186 (the main checkout's playground on 8185 was not touched).
  Envoy runs `--concurrency 4` (4 workers).
- Policy: this repo at `afa99ef` plus the spike edits, PDK 1.11.0, features `experimental` and
  `enable_stop_iteration`, built with `make build`.
- `playground/config/api.yaml`, written by hand with dummy values:
  - ApiInstance `fin-agent-a2a-bridge` on `http://0.0.0.0:8185`, upstream `http://host.docker.internal:9555`.
  - Policy 0: `fin-agent-a2a-bridge-policy-flex-v0-1` with `accessToken: dummy`,
    `webhookSecret: dummy-secret`, `region: us`.
  - Policy 1 (added for the long runs only): `response-timeout-flex` with `timeout: 3600`.
  `.env.local` was not read. No Intercom, Anypoint, or Exchange calls were made.
- Storage: the shipped mode, `store_builder.remote(..)`. Locally this is the in-gateway remote store on
  one replica. Cross-replica gossip cannot run locally, so it was not tested. The store is shared across
  the 4 Envoy workers: a webhook handled on one worker was seen by a stream on another.
- Heartbeat upstream (outside the repo, `python3 -I`, standard library only): `ThreadingHTTPServer` on
  port 9555. `GET /spike-s5/stream?conv=..&hb=..` answers `200 text/event-stream`, chunked, with response
  headers that tell the spike filter the conversation id and mode, then writes `: hb N <ts>\n\n` every
  `hb` seconds until the client goes away (or `max` seconds).
- Driver (outside the repo): opens a raw socket stream through the gateway and, from t = 2 s, posts
  synthetic `fin_replied` webhooks to `/fin/webhook` (body `seq-N`, header
  `x-fin-agent-api-webhook-signature` = hex HMAC-SHA256 of the raw body with `dummy-secret`). It records
  the time each webhook POST returned 200 (the event is stored by then) and the time `seq-N` first shows
  up on the stream socket. Latency = socket receipt minus webhook ack, all measured on the client host.
- Spike filter (`on_response`): only acts on responses carrying the spike conversation header. It removes
  `content-length`, turns the response into `into_body_stream_state()`, and for each upstream chunk loads
  the conversation's events from the store (`Store::load_events`), skips ids already sent, and writes
  `chunk + data: {..}\n\n` frames with `write_chunk`. A drop guard logs when the filter future is dropped.

## Variants and raw results

All runs: hb = heartbeat interval, events posted every 1.4 to 3.7 s.

| Mode | What the filter does | Result |
| --- | --- | --- |
| bypass (no rewrite) | nothing | Incremental (15 reads in 16 s). Cut at 16.0 s by the gateway. |
| `noop` | reads chunks only | Incremental. |
| `plain` | writes chunk + a synthetic frame, no storage await | Incremental (12 reads in 12 s). `write_chunk` itself streams. |
| `heartbeat` | per chunk: await store read, then `write_chunk` | Client gets headers only (1 read, 233 B). Filter logged 10 writes (2948 B) that never left Envoy. Cut at ~16 s. |
| `prefetch` | store read between chunks, write synchronous in the chunk callback | Same: 0 events delivered, 1 read. |
| `timer` | merge chunk stream with a 500 ms `Timer::sleep` tick, write on tick | VM crash at the first write on a tick (see below). 0 events, connection closed at 4 s. |
| `prefetch-resume` | `prefetch` + raw `resume_http_response()` after each store read | 4/4 events, latency 983 to 1983 ms at hb 1 s (one extra interval, because the read is one chunk ahead). |
| `heartbeat-resume` | `heartbeat` + raw `resume_http_response()` after the write | 4/4 events, latency 0 to 1000 ms at hb 1 s. Every write and resume returned Ok. |

Why the PDK-only variants buffer: any awaited side call in PDK 1.11 (a remote store operation is an HTTP
callout to the storage service; `Timer::sleep` too) pauses the HTTP context, so the body callback returns
`StopIterationAndBuffer`. PDK resumes the response only when the exchange is dropped, that is, at end of
stream. Envoy therefore buffers every chunk the filter writes until the upstream closes. Calling
`pdk::classy::proxy_wasm::hostcalls::resume_http_response()` (re-exported, but not a PDK API and not
documented) after the store read releases the buffered data and restores streaming.

Why `timer` crashes: on a timer wake-up there is no current body callback and no buffered body, so the
`set_buffer(HttpResponseBody, ..)` behind `write_chunk` returns status 2. proxy-wasm 0.2.6 panics on that
status instead of returning an error, the policy is built with `panic = abort`, and the VM traps
(`proxy_on_http_call_response failed ... wasm trap: unreachable`). The connection closes. The gateway
recreated the VM and later runs passed again (one run right after the crash lost 1 of 2 events,
probably a VM-recreate effect, not proven; three repeats then gave 4/4).

## Measurements (`heartbeat-resume`, `response-timeout-flex` timeout 3600)

| # | Run | Events | Latency min / p50 / max | Socket reads | Notes |
| --- | --- | --- | --- | --- | --- |
| 1 | hb 1 s, 12 events every 1.37 s, client closes at 22 s | 12/12 | 0 / 527 / 949 ms | 24 | each: 0, 617, 244, 858, 485, 89, 707, 330, 949, 570, 192, 811 ms. Survived past 15 s. |
| 2 | hb 5 s, 8 events every 3.7 s, client closes at 40 s | 8/8 | 558 / 2484 / 4419 ms | 9 | each: 2990, 4272, 558, 1842, 3120, 4419, 706, 1978 ms |
| 3 | long hold, hb 5 s, 15 events every 60 s, upstream closes at 900 s | 15/15 | 3010 / 3286 / 3632 ms | 182 | Held 901 s until the upstream closed (181 heartbeats). No gateway cut. Latency drifts because the 60 s event cadence and the 5 s heartbeat phase slide against each other. | |
| 4 | idle gap, hb 70 s, 1 event | 1/1 | 67999 ms | 3 | No bytes for 70 s, not cut. Ended by the driver after the event arrived. |
| 5 | idle gap, hb 330 s, 1 event | 0/1 | n/a | 2 | Cut by the gateway at 301.0 s with no bytes sent: a 300 s stream-idle timeout. The event (posted at 2 s) never went out because no heartbeat came. The upstream still wrote heartbeats successfully at 330 s and 660 s and first failed at 990 s, so Envoy released the upstream side some time after the downstream cut (between 330 and 990 s; the exact moment was not measured). | |
| 6 | size, 200 KB padding per chunk, hb 1 s, 20 s (`prefetch-resume`) | 4/4 | 1992 / 1997 / 2000 ms | 261 | 4.0 MB delivered in 20 s. No cumulative cap. |
| 7 | size, 1.2 MB padding per chunk, hb 1 s, 20 s (`prefetch-resume`) | 0/4 | n/a | 21 | Every write failed with `Exceeded body size: 1200028. Max body size: None`. The original heartbeat chunk passed through, and the events in those writes were lost. |

Latency is the heartbeat phase: an event waits for the next upstream chunk, then goes out within a few
ms. Expected latency is about hb/2, and the worst case is hb plus a few ms. The store read itself is under
a few ms (S2: warm remote get about 1 ms).

## The five requested results

1. **Event latency (webhook stored to client receipt, at the client).** Bounded by the heartbeat interval:
   hb 1 s gives p50 0.53 s and max 0.95 s. hb 5 s gives p50 2.5 s and max 4.4 s. Webhook arrival latency
   from Intercom (Fin reply to webhook delivery) needs a real Fin agent and was NOT measured. It adds on
   top of these numbers.
2. **Connection limit.** By default the gateway cuts the response at 15 s (the built-in `response-timeout`,
   seen identically with no filter rewrite), whatever the heartbeat. With `response-timeout-flex` set to
   3600 s, a stream stayed open the full 900 s the upstream was set to hold it (15/15 events), so the ceiling is the configured timeout, not a buffer limit. The 3600 s ceiling itself was not run to the end. A 70 s silent gap was not cut (the 60 s stream-idle default did not apply here).
   A 330 s silent gap was cut at 301 s, so the gateway has a 300 s stream-idle timeout (the 60 s `stream-idle-timeout` default seen in the policy definitions did not apply to this route). Byte size: no cumulative limit was seen (4 MB through one connection). A single
   `write_chunk` larger than the 1 MB default buffer fails with `ExceededBodySize`. Each write is one
   heartbeat chunk plus the new frames, so the per-write size is what counts.
3. **Client disconnect.** In every run that ended with the client closing, the drop guard logged
   `relay future dropped` with the iteration count, Envoy reset the upstream connection, and the upstream
   saw a broken pipe at its next heartbeat write (so it holds its socket for up to one heartbeat interval).
   No leak was seen. The filter gets no explicit signal and runs no cleanup code after its last await;
   cleanup must live in `Drop`. The same holds at upstream end-of-stream: in the 900 s run the future was
   dropped at iteration 182 and the code after the chunk loop (`relay end` log) never ran, in any run.
   End-of-stream itself does reach the client: `curl` finished cleanly at the upstream close in bypass,
   `plain` and `heartbeat-resume` modes. The filter also cannot end the response: the stream ends only when the
   upstream closes, the client disconnects, or the gateway timeout fires. So `max_stream_ms` and "end on
   terminal / INPUT_REQUIRED" cannot be enforced by the filter. They need the heartbeat upstream to close
   the stream (for example, told by a response header or query parameter).
4. **Operator burden.** The operator must run and route a heartbeat upstream that: accepts the relay
   request, answers `200 text/event-stream` chunked without `content-length`, writes a comment frame every
   `hb` seconds (latency is bounded by `hb`, so 1 to 2 s is the practical range), and closes the stream at
   the end (maximum duration, or a signal from the policy). The operator must also raise the API's response
   timeout above the longest expected stream (`response-timeout-flex`), because 15 s is shorter than most
   Fin replies. Heartbeat interval: it must stay under 300 s (the stream-idle cut), and latency needs set
   it far lower (1 to 2 s).
5. **Incremental or buffered.** With PDK APIs only: one buffered body at the end (or nothing, if the
   timeout fires first). With the raw resume hostcall: incremental, one socket read per heartbeat.

## Verdict: FAIL for `relay` as the default (PARTIAL as an opt-in)

Real streaming is physically possible, but not in a form that can be the default:

- It works only through an undocumented raw proxy-wasm hostcall (`resume_http_response`) that works
  around PDK's pause model. This is not a PDK API, it is not in any skill or doc, and a PDK change to the
  pause or resume logic could break it silently or turn it into a double resume.
- The only wake-up source is the upstream chunk. Timer wake-ups crash the VM, so relay cannot run without
  an operator-provided heartbeat upstream. The default must work with no extra infrastructure.
- The default 15 s response timeout kills every stream that outlives it. Relay also needs the operator to
  raise the timeout with a second policy.
- The filter cannot end the stream on terminal or INPUT_REQUIRED, or enforce `max_stream_ms`. That needs
  cooperation from the heartbeat upstream.
- A failed `write_chunk` (over the size guard) loses the events written in it, unless the code marks an
  event as sent only after the write succeeds.
- Not measured locally: cross-replica gossip delay (webhook on replica A, stream on replica B) adds to the
  latency, and real Fin webhook timing needs a real Fin agent.

Per the plan rule ("fail => default `buffered`, document why, keep relay code only if it is working"):
set `streamingMode` default to `buffered`. If relay is kept, ship it only as an opt-in, marked
experimental, with: the `EXPERIMENTAL` annotation on the resume hostcall, a required heartbeat-upstream
setting (fall back to buffered when it is absent, matching
`relay_requires_heartbeat_upstream_else_falls_back_to_buffered`), documentation that the API needs
`response-timeout-flex` above the maximum stream length, end-of-stream signalled to the upstream (header or
query parameter carrying the stop condition), mark-sent-after-successful-write, and no timer-driven writes.
The tests `relay_ends_on_input_required` and `relay_respects_max_stream_ms` can only pass if the heartbeat
upstream closes the stream when told to.

## Environment notes

- The default playground port and container names were changed only in the uncommitted spike compose
  file, so this spike did not collide with the main checkout's playground.
- `curl` to `localhost:9555` hung on IPv6. Use `127.0.0.1`.
- The driver detects the end of a stream only when the socket closes, not at the chunked terminator. Envoy
  keeps the downstream keep-alive connection open after the response ends, so the 900 s run's driver
  reported 4507 s. The stream itself ended at 901 s (upstream log and `curl` check). Runs 3 and 5 use the
  upstream and gateway logs for timing, not the driver's elapsed time.
- The `heartbeat-resume` branch of the spike did not apply padding, so the size probes used
  `prefetch-resume`, which has the same resume hack.
- Everything ran locally against localhost and Docker. No credentials were used.
