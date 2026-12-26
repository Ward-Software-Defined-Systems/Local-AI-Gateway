# Architecture

Maintainer notes. The README is the user guide. This file is updated whenever behaviour changes and
keeps a "Known gaps" list at the end.

## Platforms

macOS (Apple Silicon) and Ubuntu Linux (x86_64 with NVIDIA) are first-class targets; the original
LMS-Monitor and Ollama-Monitor run on both and so does this gateway. Platform-specific code sits behind
`cfg(target_os)` or a `Platform::current()` match: GPU telemetry (`ioreg` and optional `powermetrics` on
macOS, `nvidia-smi` on Linux), the desktop-notification sink (`osascript` / `notify-send`), the service
manager (launchd agent / systemd user unit) and the data directories (Application Support / XDG). Both
telemetry parsers and both unit generators compile and test on every platform; only the live samplers and
the process calls are gated. CI runs the full suite on Linux.

## Process model

One binary, one process. `main` resolves paths, loads and validates `config.toml` (including a compile of
the DLP rules), starts tracing (a daily-rotated file plus stderr when interactive), binds every listening
socket before the runtime exists so a taken port fails fast, then runs the tasks on a multi-thread tokio
runtime:

| Task | Role |
|---|---|
| dashboard server | axum-server over HTTP or TLS: token gate, embedded SPA, REST, `/ws` |
| signal task | SIGINT/SIGTERM stop; SIGHUP reloads `config.toml` and the known-secrets file through `Hot` |
| proxy listeners | one axum server per configured address, over plain HTTP or (with `tls`) HTTPS through axum-server's rustls acceptor: a fixed listener forwards to one backend, the unified listener picks the backend per request (`gateway-proxy`) |
| store writer | the only writing SQLite connection; batches commands into transactions (`gateway-core::store`) |
| retention | deletes bodies, passthrough rows and raw hardware samples past their windows, and stops waiting for jobs not seen to finish within a day, every 10 minutes; reads the policy from `Hot` each run |
| backend pollers | LM Studio and Ollama model lists and reachability, every 2 s (`gateway-backends`); the cloud providers are not polled because the gateway holds no keys |
| hardware sampler | sysinfo plus ioreg or nvidia-smi, every 2 s (`gateway-hardware`) |
| metrics loop | rolling windows from completed requests, republished every 2 s, one log line per feed row |
| alert dispatcher | turns findings, blocks and backend outages into alerts; stores, publishes and delivers them |

Shutdown gives open connections five seconds, under launchd's ten and systemd's fifteen.

### Hot reload

`crates/local-ai-gateway/src/hot.rs` holds what changes without a restart: the current `Config`, the DLP
`Engine`, the pricing table, the retention policy, the alert settings and the unified listener's routing
table (default backend, aliases, routes). `Hot::apply` validates a whole configuration (structure, pricing,
DLP compile, known-secrets file), swaps the engine into the proxy's scanner slot, the capture policy,
pricing and routing table into the proxy context, the alert settings and the retention policy, then
publishes `config_changed` with the sections that differ from the boot configuration and only take effect
on restart (`dashboard`, `backends.<name>`, `unified.listen`, `unified.tls`, `tls`, `hardware`, `log`). CLI overrides (`--dashboard-listen`,
`--log-level`) are re-applied to every reload so a reload of the unchanged file is a no-op. `PUT /api/config`
writes the file atomically (write, rename) and applies; `POST /api/config/reload` and SIGHUP re-read it.
Errors leave everything as it was.

## Workspace

| Crate | Role |
|---|---|
| `gateway-core` | shared types, `config.toml` schema and validation, paths, event bus, aggregation, pricing, the routing table (`routing`), the certificate authority (`tls`), store |
| `gateway-proxy` | listeners (fixed and unified, plain or TLS, every response stamped `x-local-ai-gateway`), classifier (`router`), resolver (`route`), request/response pipelines, parsers, upgrade tunnel, capture, the `RequestScanner` hook, and what is Higgsfield's own (`higgsfield`: endpoint paths, the status and cancel exchange, the job-URL rewrite, the cost probe) |
| `gateway-dlp` | rules, known-secret matcher, engine (JSON walk, raw scan, allowlist, fingerprints, previews), redaction, policy |
| `gateway-backends` | LM Studio and Ollama clients and pollers |
| `gateway-hardware` | sysinfo, ioreg, nvidia-smi, powermetrics |
| `local-ai-gateway` | the binary: CLI, wiring, hot reload, alert dispatcher, web layer, `service` and `setup` |

`frontend/` is a Vite + React + TypeScript + Tailwind app. `crates/local-ai-gateway/build.rs` stages
`frontend/dist` into `OUT_DIR/ui` (or a placeholder page when the frontend is not built) and rust-embed
compiles it in; it emits `rerun-if-changed` for every file under `dist/` so a frontend-only rebuild
re-embeds.

## Routing

A listener has a mode. `Fixed` sends everything to one backend, as the per-backend listeners always did.
`Unified` (`[unified]`, port 4000 by default) holds every enabled backend as a target and chooses per
request. The choice is made as early as the request allows:

0. The path is read in the form it will be sent in (`http::sent_path`). The upstream URL is parsed by the
   HTTP client, and a URL parser resolves dot segments (`..`, `%2e%2e`), reads a backslash as a slash and
   escapes what a path may not hold, so `/v1/x/../chat/completions` reaches a backend as
   `/v1/chat/completions`. The same parser is run on the incoming path first, and everything below (the
   prefix, the format, whether the body is scanned, the recorded path) works on its result. Read as
   written, such a path was an unknown one that went past the scan on a local listener, and
   `/%2e%2e/z-image/turbo` was a Higgsfield endpoint whose estimate URL resolved to the model's own
   endpoint and submitted the generation twice.

1. From the path alone (`RequestMeta::new`): an explicit prefix (`/anthropic/v1/messages` → Anthropic,
   stripped before forwarding) or a provider-specific family (`/api/v0/*` → LM Studio, other `/api/*` →
   Ollama, `/v1beta/*` and `/v1/models/{model}:{method}` → Gemini). Anything else is provisionally the
   default backend and `decided = false`.
2. For an undecided request with a body (`inference`): the body is read first and the model decides, in
   this order: a configured alias (its target replaces `model` in the forwarded body), the live LM Studio
   and Ollama model lists (exact id, then Ollama's canonical spelling; this comes before the `provider/`
   reading because LM Studio ids are `publisher/model`), a `provider/model` spelling using a backend id
   that takes model routes (the prefix is stripped from `model`), the configured `[[unified.routes]]` prefixes (longest
   wins), the built-in patterns (`claude-*` Anthropic; `gemini-*` Gemini; `gpt-*`, `chatgpt-*`, `o1`/`o3`/`o4`,
   `text-embedding-3*` OpenAI; an Ollama `:cloud` tag Ollama), then a provider header, then the default.
3. For an undecided request without a body: a provider header (`anthropic-version` or `x-api-key` →
   Anthropic, `x-goog-api-key` → Gemini, `openai-organization`/`openai-project`/`openai-beta` → OpenAI);
   `GET /v1/models` with none of them is answered by the gateway with the merged list of the local servers'
   models and the aliases (`owned_by` names the backend); `GET /v1/models/{id}` resolves `{id}` like a model;
   anything else goes to the default.

Every record carries `routed_by` (`listener`, `prefix`, `path`, `alias`, `model_list`, `provider_prefix`,
`route`, `model_pattern`, `header`, `default`). The pure functions live in `gateway-proxy/src/route.rs`
(prefixes, families, hints, the live-list lookup, the `compatible` matrix, Gemini's compat path, the
credential guard, the merged list) and `gateway-core/src/routing.rs` (the configured table, which
`Config::validate` checks with the same code and `Hot` reloads live).

Higgsfield is the one backend nothing is routed to by model (`Backend::takes_model_routes`): its requests
name the model in the path and carry no `model`. It is decided in step 1 or not at all, by the `/higgsfield`
prefix or on a listener of its own; `Config::validate` refuses it as `default_backend`, as a
`[[unified.routes]]` backend and as an alias target, and the resolver does not read `higgsfield/x` as a
provider spelling. It has no path family and no header hint either: its paths are arbitrary endpoint ids,
and `Authorization: Key …` is not a header only its clients send. That it is always decided before the
body is read is why `classify` running once, in `RequestMeta::new`, is enough for its own format.

Once the target is a cloud provider: a format it does not serve is refused with 400 `format_not_served`
(Anthropic takes Messages and OpenAI chat; Gemini its own formats plus OpenAI chat and embeddings, which
are sent to `/v1beta/openai/…`; OpenAI the OpenAI family; Higgsfield its own generation format and none of
the language model ones); a request carrying another provider's header
(`x-goog-api-key` to Anthropic, `anthropic-version` to Gemini, …) is refused with 400 `credential_mismatch`
so a key never reaches the wrong host, and so is a Higgsfield credential in either form (`hf-api-key` /
`hf-secret`, or an `Authorization` of scheme `Key`) addressed to another provider, because a Higgsfield
model id begins with a vendor's name and `/openai/<model>` without the prefix is OpenAI's route; any
request with a body outside the inference formats becomes
`cloud_passthrough` (buffered, scanned, forwarded, both bodies stored redacted, kept past the passthrough
retention, not a feed row); `accept-encoding` is removed so the answer can be parsed; a WebSocket upgrade is
refused with 400 because the tunnel cannot scan what it copies; and the request goes out through the second
HTTP client, which refuses to follow redirects (reqwest would carry `x-api-key` and `x-goog-api-key` to the
new host), so a 3xx is passed to the client and recorded as a failure. A completed request to a provider gets
`actual_cost_usd` from `pricing.toml` by the model id (`PricingTable::price_for_model`: lower-case, `.`→`-`,
longest key at a `-`/`:`/`@`/end boundary) and no hypothetical columns, its cached prompt tokens at the
row's cache rates ("What a cached token costs", below); a Higgsfield generation has no tokens and gets its
cost from Higgsfield's own estimate (next section). Local targets accept every format
and header, as before. A backend the listener does not reach (disabled) is refused with 503
`backend_disabled`. Gateway errors to a provider's clients outside the inference formats take that
provider's own error shape.

### What a cached token costs

A provider charges a prompt token it read from its cache a fraction of the input rate, and Anthropic and
OpenAI charge one written to it more than the input rate. An agent sends the same long prompt over and over,
so most of its prompt tokens are cached ones and the flat rate would be several times the bill. Each parser
therefore fills `Parsed.cache` (`CacheTokens`: read, written, and the part of the written kept for the longer
lifetime) beside `prompt_tokens`, which stays the whole prompt in every format:

| Format | Read | Written | In the prompt count it reports |
|---|---|---|---|
| Anthropic Messages | `cache_read_input_tokens` | `cache_creation_input_tokens`; the 1-hour part is `cache_creation.ephemeral_1h_input_tokens`, which a stream sends in `message_start` only | no: the parser adds both |
| OpenAI chat and completions | `prompt_tokens_details.cached_tokens` | `….cache_write_tokens` | yes |
| OpenAI Responses | `input_tokens_details.cached_tokens` | `….cache_write_tokens`; the 12-hour part is `….cache_write_tokens_details.ttl_12h_tokens` | yes |
| Gemini | `cachedContentTokenCount` | not reported | yes |
| Gemini Interactions | `total_cached_tokens` | not reported | yes |

`pricing::actual_cost` splits the prompt with them and charges each part at the row's `cache_per_mtok_usd`
(whole rates, not surcharges; a missing `read` or `write` is the input rate, a missing `write_long` the
`write` rate). Counts that add up to more than the prompt are cut to it. The three counts are stored with the
record, so a cost can be checked later. Local traffic keeps the flat hypothetical cost: what a provider's
cache would have held of it is not known.

Seen in real answers so far: both Anthropic counts (a capture of each), the Responses read count (Ollama's
captures report one) and `cachedContentTokenCount` (recorded traffic replayed through the parsers). The
others, OpenAI's write counts among them, are tested on the shapes in the providers' API references.

## Higgsfield: requests that answer later

Higgsfield's generation API (`gateway-proxy/src/higgsfield.rs`, `parsers/higgsfield.rs`) breaks three
assumptions the rest of the pipeline makes: the model is the path, the answer to a request is not its
result, and there are no tokens to price.

**Classification.** `POST /{endpoint id}` is `higgsfield_generate` when the path has two or more segments
and does not begin with one of the API's own names (`requests`, `files`, `estimate`, `models`, `v1`). The
API publishes no list of endpoints, so the shape of the path is all there is. `request_fields_for` takes
the model from the path. Its other calls with a body (upload slots, estimates, the older `/v1` API) are
`cloud_passthrough`.

**Answers are not scanned.** The response scan runs on every 2xx answer that has text, a
`cloud_passthrough` one included, and on none of Higgsfield's (`higgsfield::answers_are_scanned`, asked in
`Finisher::finish`). They are job metadata, never a model's output, and they carry storage addresses: an
upload slot's `upload_url` is a presigned URL, whose query names the storage's access key id and, under a
temporary key, a session token. The `aws-access-key-id` and `generic-secret-assignment` rules report those
on every upload: the slot Higgsfield handed out on 2026-11-26 is an S3 presigned URL signed with a
temporary key (`ASIA…`, with its `X-Amz-Security-Token`), the engine found both rules in it, and the same
call through the gateway raised nothing. A status read never went to the scan (`job_exchange` runs no
parser), so the final answer that `update_job` stores is as it came too. Bodies bound for Higgsfield are
scanned like any provider's, and so is a refusal from it: an error answer (any non-2xx, any backend) goes
through the response scan before it is kept (`scan_error_answer`), because it can say back what it was
sent, and a validation error of Higgsfield's carries the refused `input`.

**The receipt.** A submission is answered at once with `{"status": "queued", "request_id", "status_url",
"cancel_url"}`. The parser keeps the status as the stop reason and the request id as the record's
`job_id`, with `job_pending` set while the status is not a terminal one (`completed`, `failed`, `nsfw`,
`canceled`).

**Following the job.** `handle` sends a body-less `GET /requests/{id}/status` or `POST
/requests/{id}/cancel` to `higgsfield::job_exchange`, which forwards it, reads the small answer (up to 256
KiB; a longer or compressed one is relayed unread) and applies what it says to the row that submitted the
job, through the store's `update_job`: a status that is not terminal replaces the stop reason; a terminal
one, or an accepted cancel, also clears `job_pending`, makes the job's end the row's (`ended_at`,
`total_ms` from the submission to the moment the end was seen), keeps Higgsfield's `error` for a failure
and sets the cost to zero when the job is not charged. A final status also takes the receipt's place as
the stored response body; an accepted cancel is a 202 with no body, so the receipt stays. The exchange
itself is recorded as the passthrough row it always was, now with `job_id`. Nothing is held in memory
between a submission and its status reads: the update finds its row by `(backend, job_id)` among the
pending ones, so it applies once however often a finished status is read again, a status about a job this
gateway did not see submitted changes nothing, and a restart in between loses nothing. It relies on one
ordering: a client cannot read a status before it has the receipt, `drive` holds the client's body open
until the record has been handed to the store, and the store applies its commands in the order they were
sent.

**A client that hangs up.** hyper drops a handler when its client goes, and whatever the handler was
awaiting goes with it. Neither read of a Higgsfield answer is awaited there. A status read or a cancel
runs in a task of its own (`job_exchange` spawns it and waits), so it is carried to its end, its row is
told and its in-flight entry is cleared whoever is still listening; a cancel the client did not wait for
is still a cancel. A submission's receipt is read as the first step of the stream `drive` is given, in the
driver's task, and the head goes to the client before it: if the client leaves while the receipt is
arriving, the driver reads on for the rest (`SubmitParser::awaiting_trailer` is true until the object is
whole, the same grace a language model's usage frame gets), because Higgsfield has accepted the generation
and will charge it. A submission whose client leaves before the receipt's head has come is not carried:
its call is dropped like any backend's and it is recorded as the client's abort (`pipeline::Waiting`,
under Invariants), with no job, since nothing came back to name one.

**The job URLs.** The receipt and every status name `status_url` and `cancel_url` on Higgsfield's origin.
With `rewrite_job_urls` an answer that is JSON by its content type and not compressed is read whole
(anything else, a stream above all, is relayed as it comes, since holding it would stall it) and those two
top-level fields, when they are under the configured upstream, are moved to `RequestMeta.client_base`: the
listener's scheme, the authority the request named (the request target's under HTTP/2, else `Host`, taken
only when it is a plain `host[:port]`) and the prefix as the client spelled it. Each value is replaced
where the parser found it: `Members` reads the top-level object with every value lent as a slice of the
input (`RawValue`), and the slice's address is its place. Nothing is searched for and nothing is written
out again, so every other byte is the upstream's: the same URL elsewhere in the answer stays, and a value
written with escapes is found as surely as a plain one. The parser and the capture run on the rewritten
bytes (`drive` takes them as a one-chunk stream), so the stored body is what the client received.

**Cost.** `inference` builds a `CostProbe` for an accepted submission (`estimate_cost`): `POST
{upstream}/estimate/{endpoint id}` with the submission's body and the client's credential headers, and
nothing else of the request. The address is checked as the HTTP client will read it (`estimate_url`): the
same body at the model's own endpoint is a generation, so an estimate is asked at the estimate's path or
not at all, and an endpoint id holds no dot segment to begin with. `Finisher::finish` spawns it after the
record is with the store, and only when the answer named a job that has not already ended without a
result. Its `{"usd"}` reaches the row through `set_request_cost` and the dashboard as `request_updated`.
The estimate and the job's end arrive in no fixed order, and the two store commands commute: a cost is set
only on a row that has none, a job that is not charged is set to zero, and of several rows naming the same
job (a submission repeated under one `Idempotency-Key`) the second to be priced takes zero.

**Events.** A changed row is published as `request_updated` with what changed (`job_status`,
`job_finished`, `cost`). The dashboard replaces the row in place; the metrics loop does not ingest it
again and logs a feed line for a finished job; the alert dispatcher ignores it. The dashboard keeps the
last snapshot it is told, and a row's two changes (the job's end, the cost) come from two tasks, so each
is sent to the store and published as one turn under a lock (`higgsfield::in_turn`): the order of the
publishing is the order of the store, and the last snapshot is the row as it stands.

## DLP engine

`gateway-dlp` is pure: no I/O, every rule has a millisecond test. A `Rule` is a regex (crate syntax, no
look-around), the capture group holding the secret, optional lowercase keywords that must occur in the text
before the regex runs, an optional Shannon-entropy floor, and an optional validator (Luhn, IBAN mod-97, JWT
header). The built-in rules plus `[[dlp.custom_rules]]` compile into one `RegexSet` for the first pass;
only rules that hit run `captures_iter`. Disabled rules are compiled as `a^` so the set never matches them.
Custom rule ids may not shadow built-in ids (override those under `[dlp.rules.<id>]`).

`Engine::scan_text` returns every match with overlaps collapsed to the most severe, then longest, span.
`scan_request` parses JSON bodies and scans each string leaf so findings carry a JSON path and the stored
copy is re-serialised with the leaves redacted (the placeholder `[REDACTED:<rule>:<fp8>]` holds no quotes or
backslashes, so the copy stays valid JSON); non-JSON bodies are scanned raw with byte offsets. Bodies past
`max_scan_bytes` are scanned up to the cap and flagged. `scan_response` scans the reassembled reply text,
replaces each value in the raw stream copy where it occurs whole, and falls back to the redacted reply text
when a value was split across chunks, so no secret is ever stored.

Known secrets (`known-secrets.toml`, read by the binary with a mode check) are matched in every form they
travel in: raw, percent-encoded, base64 standard and URL-safe, padded or not, and the bare token of a
`Bearer` value; overlapping hits collapse to the longest. Findings carry `fingerprint` (the first 32 hex
characters of the SHA-256 of the value) and `preview` (`AKIA…MPLE` for twelve characters or more, `****`
below, the BEGIN/END markers for PEM blocks). The allowlist (rule, regex on the value, fingerprint prefix,
direction, backend) removes matches before policy; a built-in entry drops the dummy keys local clients send
(`sk-lm-studio`, `ollama`, `no-key`, …).

Policy resolution (`policy.rs`): the rule's default → `[dlp] default_action` / `response_action` →
`[dlp.backends.<name>]` → `[dlp.rules.<id>]` → for cloud-routed requests the stricter of the result and
`[dlp.cloud] request_action` (or `pii_action` for PII rules). Cloud only tightens. `redact` is the rule's
default or its override, and off entirely when `redact_stored_copies = false`.

The proxy sees the engine through `gateway_proxy::scan::RequestScanner`
(`crates/local-ai-gateway/src/dlp.rs` adapts it). A block answers 403 with a body shaped for the request's
API family and `x-gateway-blocked: dlp`, records `Outcome::Blocked` with the redacted body and findings,
and never contacts the upstream. The response side is asked twice over: for the reply text when a 2xx
answer ends (`Finisher::finish`), and for an error answer whole before it is kept (`scan_error_answer`),
since a refusal can say back what it was sent; the summary that is logged is read from the redacted copy.

## Alerts

`crates/local-ai-gateway/src/alerts.rs` subscribes to the bus. Findings are queued by request id and turned
into one alert when `request_completed` arrives, if the findings reach `notify_min_severity` or the outcome
is `blocked`. A backend unreachable for three polls in a row raises `backend_unreachable`; the first
reachable poll after that raises `backend_recovered`. Every alert is stored (`alerts` table) and published
(`alert` event) untrottled; the desktop and webhook sinks are throttled per `(kind, rule, backend)` to one
per `throttle_secs`, and the next delivered alert carries `suppressed_before_this` in its detail. Desktop
notifications run `osascript` (macOS) or `notify-send` (Linux; its absence is logged once and the sink is
off); the webhook posts JSON with the configured headers (`headers_file` merged in) and retries once. Text
reaching a sink is built from masked fields only.

## Web layer

`access.rs` gates every route on the token cookie (`laig_token`, HttpOnly, SameSite=Strict, Secure under
TLS) or `?token=` (which passes `/api` and `/ws` directly and sets the cookie with a 303 elsewhere).
`assets.rs` serves the embedded SPA with `Cache-Control: no-store` and a SPA fallback. REST handlers live
under `web/api/` (status, models, hardware, metrics, requests, alerts, dlp, config, session, tls); `ws.rs` sends
`hello` then every bus event verbatim and tells a lagging client to `resync`. `AppState` reads the
configuration, engine and pricing through `Hot`, so a reload is visible to the next request.

## TLS

`gateway_core::tls` is the gateway's certificate authority. The first start mints `tls/ca.pem` and
`tls/ca-key.pem` (ECDSA P-256, ten years, mode 0600 for the key) in the data directory; one file without the
other is an error, never a silent replacement, because clients may trust what is there. Every start then
issues a fresh server certificate (`tls/cert.pem`, `tls/key.pem`) for the names the listeners answer to:
`localhost`, both loopback addresses, the host name (`gateway_hardware::host_name`), the configured `[tls]
sans` and the specific addresses of the TLS listeners, valid 820 days (Apple's ceiling for a trusted server
certificate) with `serverAuth` and an authority key identifier. The CA's distinguished name is fixed so a
reloaded CA signs through parameters rebuilt around the stored key, which is what makes the leaf's issuer
match `ca.pem` byte for byte without an X.509 parser in the tree; the proxy's handshake test proves the
chain. `web/tls.rs` prepares the material once per start and builds one `RustlsConfig` that the dashboard
and every proxy listener with `tls` share (`TlsMode::enabled_for` decides per address; the dashboard
defaults to `auto`, the proxy listeners to `off`). TLS listeners run on axum-server's acceptor, which serves
hyper with upgrades, so the WebSocket tunnel works over TLS; ALPN offers `h2` and `http/1.1`. The CA is
printed by `tls ca-cert`, described by `tls show`, downloadable at `GET /api/tls/ca` and shown with its
fingerprint in the Settings tab. Clients trust the CA; the leaf is not meant to be pinned.

## Invariants

- The proxy never changes the bytes a client receives, with one enumerated exception: in a Higgsfield
  answer, the `status_url` and `cancel_url` fields are moved to the address the client used
  (`rewrite_job_urls`), and nothing else in the answer is touched. The request changes it makes are
  enumerated too: the path goes out in its resolved form (dot segments resolved, as the HTTP client's URL
  parser always sent it), and that is the form the gateway reads (`http::sent_path`); the
  OpenAI `stream_options.include_usage` rewrite on streaming requests (every listener); and on the unified
  listener only, the explicit `/anthropic/`-style prefix stripped from the path, `model` rewritten when an
  alias or a `provider/model` spelling resolved it, `/v1/…` → `/v1beta/openai/…` for OpenAI-format requests
  to Gemini, and `accept-encoding` removed from requests to cloud providers.
- The gateway originates no request to a provider, with one enumerated exception: the estimate of what an
  accepted Higgsfield generation costs (`estimate_cost`), sent to the upstream the submission went to, with
  the body the DLP scan passed and the client's credential, which is dropped with the call.
- A record is written once, when its request ends. The one change made to a written record is to the row of
  a request that submitted a job: `update_job` and `set_request_cost` touch its `stop_reason`,
  `job_pending`, `ended_at`, `total_ms`, `timings_estimated`, `error_summary`, `actual_cost_usd` and its
  stored response body, and nothing else. The hourly rollup is not revisited.
- A request that reached a backend call ends in one record and leaves nothing in flight, whoever goes
  first. Once the head of an answer has come, the driver task (`drive`) or the passthrough body's
  `Tracked` wrapper sees the client go. Before it there is neither: hyper drops the handler of a client
  that has gone, and the call upstream with it, which is how a backend learns to stop. `pipeline::Waiting`
  is held across that wait (the call itself and the reading of an error answer; the handshake, for an
  upgrade) and, dropped there, records the request as `client_aborted` with no status, its scanned body
  and findings kept, or just lets go of a passthrough exchange that is not recorded. It never keeps a call
  alive for a client that has gone; the two that are carried to their end are a Higgsfield status read and
  cancel (`job_exchange`).
- Every response from a proxy listener carries `x-local-ai-gateway: <version>`, set by a response layer in
  `listener::serve` after the handler, so it covers proxied streams (the head only; the body bytes stand),
  gateway-generated answers and refusals, and the 101 of a tunnel; a header of that name from an upstream
  is replaced, never passed off as the gateway's. The dashboard listener has `/api/status` instead.
- The gateway holds no provider keys. A client's credentials go only to the backend its request resolved
  to; a request whose headers belong to another provider is refused; a cloud provider's redirect is never
  followed.
- No request or response body, header value or access token is ever written to the log. Bodies reach only
  the SQLite capture store: request bodies, reply text and error answers DLP-redacted, and what Higgsfield
  answers to a request it accepted as it came (it is not scanned). `x-goog-api-key`, `hf-api-key` and
  `hf-secret` join the redacted headers; credential query parameters are redacted in the stored query and
  in logged URLs. An error summary is a line of the backend's own message and is logged, so it is read
  from the copy of the answer that is kept, redacted where the scan found something, and it never takes a
  value that can echo the request: of Higgsfield's `detail` it keeps the field and the validator's words
  of a refusal line and not the value the line quotes (`refusal_without_its_value`; any other line that
  quotes something is kept up to the quote), and of a validation item the `msg` and the field's name when
  that is a plain word, never the item's `input`. It is one line, and so is the feed line it is written
  into: control characters and line breaks become spaces (`rejection::one_line`), whichever of the
  record's texts they came in.
- A finding never carries the matched value: fingerprint and masked preview only. Nothing typed into the
  test box is stored or logged.
- Unknown `config.toml` keys are errors. Validation errors stop startup and refuse a reload; warnings are logged.
- `dashboard.auth = false` is only accepted on a loopback bind; `tls = "auto"` enables HTTPS off loopback.
- Private keys (`tls/ca-key.pem`, `tls/key.pem`) and the token are written with mode 0600. The CA key never
  leaves the data directory and is never logged or served; only `ca.pem` is. The server certificate is
  reissued at every start, so nothing in the gateway depends on its continuity.
- Tests need no terminal, sudo, GPU, LM Studio or Ollama; anything that touches the machine is `#[ignore]`.
- A reload either applies whole or changes nothing.

## Fixtures

`fixtures/` holds real captures, never hand-edited: LM Studio 0.4.25 (MLX engine, `qwen/qwen3.6-27b`) and
Ollama 0.40.6 (`gemma4:12b-mlx`) answering every inference format with a tiny `max_tokens`, plus model lists,
an `ioreg` dump, an `nvidia-smi` query from an Ubuntu server with one idle 12 GiB card, three Ollama error
bodies and eight LM Studio context-overflow refusals (a 6000-token prompt into a 2048-token context). What
they settled: LM Studio sends a usage frame on
`/v1/chat/completions` and `/api/v0/chat/completions` streams only when `stream_options.include_usage` is set
(hence `rewrite_include_usage`, which now covers `LmStudioNative` too), puts `usage` on the last frame of
completion streams unasked, carries engine `stats` only on non-streaming `/api/v0` objects, and reports zero
prompt tokens for embeddings. Ollama splits an Anthropic prompt between `input_tokens` and
`cache_read_input_tokens` (the parser sums them into the prompt), streams thinking as `thinking_delta` /
`thinking` / `response.reasoning_summary_text.delta`, and sends no usage on `/v1/completions` streams. Reasoning text from
every format is part of the reassembled reply, so DLP sees it. An oversized prompt is refused by LM Studio 0.4.25
with the "tokens to keep from the initial prompt" wording and no numbers: 400 on `/v1/chat/completions`,
`/v1/completions` and `/api/v0/chat/completions`, 500 on `/v1/messages` and `/v1/responses`, and an
`event: error` frame inside a 200 stream for all three streaming formats (the Responses stream also sends
`response.failed`). The pipeline treats any error status or error frame whose message parses as an overflow
as `rejected`, records the status the client received, and takes the context length from the latest model
list when the message has none.

`fixtures/anthropic` and `fixtures/gemini` were captured on 2026-10-24 from the real APIs with
`claude-haiku-5-5`, `gemini-3.5-flash-lite` and `gemini-embedding-2`, the same "Say hi." prompt and a small
`max_tokens`. What they settled: both providers' OpenAI-compatible chat endpoints send usage only when the
request carries `stream_options.include_usage` (Anthropic as a trailing frame with empty `choices`, Gemini on
every chunk with cumulative counts), so `rewrite_include_usage` is on for every backend; Anthropic's
`message_delta` repeats `input_tokens` beside the final `output_tokens` and the stream carries a `ping`
event; Gemini's last SSE frame holds an empty text part with only a `thoughtSignature`, its `usageMetadata`
repeats on every frame, reasoning is billed as `thoughtsTokenCount` with no thought part returned even when
`includeThoughts` is set (so `gen_tokens` is candidates plus thoughts and a thought part in the text is
tested on the documented shape), and `:embedContent` reports `usageMetadata.promptTokenCount`. Both
unknown-model refusals are 404s carrying the providers' ordinary error objects; Google answers an `alt=sse`
request's error with a bare JSON object under `text/event-stream`, which the error branch parses like any
other body. The Gemini parser (`parsers/gemini.rs`) reads SSE frames with `alt=sse`, one object, or a JSON
array parsed when complete. A second set the same day covered the shapes that depend on the model: Opus 5.5
reasoning on a puzzle (the thinking block is one empty `thinking_delta` plus a `signature_delta` by
default, the summary text with `display: summarized`; `output_tokens` already counts the thinking), a Haiku
pair with a 15k-token cached system prompt (`cache_creation_input_tokens`, then `cache_read_input_tokens`,
both part of the prompt count), `gemini-4-argon` at `thinkingLevel: high` returning a part marked `thought`
before the answer (Google's prompt count rises on the final frame; the last frame wins), and
`gemini-3-pro-image` declining a prompt on recitation grounds with a 200 whose candidate has an empty
`content` and no candidate count, since Google omits zero counts: the parser then takes `totalTokenCount`
minus `promptTokenCount`. Fable 5.1 chose not to think on either prompt it was given, so its streams were
plain and were not kept. There is no OpenAI capture: the OpenAI shapes are covered by the other four
servers. The Responses API itself has been used through the gateway (December 2026).

`fixtures/gemini/interactions-*` were captured on 2026-10-25 through the scratch unified listener's `/gemini/`
prefix with a throwaway key, for the Interactions API (`POST /v1beta/interactions`,
`parsers/interactions.rs`, the agent application's image route): a plain and a streamed "Say hi." on
`gemini-3.5-flash-lite`, a streamed `gemini-4-argon` answer with `thinking_level: high` and
`thinking_summaries: auto`, a `gemini-3.5-flash-lite` run cut by `max_output_tokens: 64`, Google's
`image/png` refusal, and a 512-pixel `gemini-3.1-flash-image` answer (534 KB, 747 image tokens inside
1,123 output tokens). What they settled: `interaction.created` carries the model and no status,
`interaction.status_update` says `in_progress`, and the counts arrive only on `interaction.completed`,
whose `status` is the stop reason (`completed`, or `incomplete` when the output cap, which counts the
thinking tokens, cut the answer); every answer opens with a `thought` step whose `thought_signature` delta
is opaque, a `thought_summary` delta comes only when asked and from a model that writes one (3.5 Flash
Lite at `low` sent the signature alone), an image answer's `thought` step has no content and its image
part is `data` plus `mime_type`, and a refusal is `{"error":{"message","code"}}` with a string code.

`fixtures/higgsfield/` holds Higgsfield's answers of 2026-11-26, taken straight from `api.higgsfield.ai`
(a fixture is the provider's bytes, and the gateway would have moved two URLs): the receipt of a
`z-image/turbo` submission and of a `soul/v2` one sent again under its `Idempotency-Key`, a status
`in_progress` and one `canceled`, a cancel refused with 400, a deletion, three estimates, and the refusals
(401, 404 for a model and for a request, 422 for a reused key, 500 for a body that is not JSON, and seven
400s for a parameter). Two answers are not among them and are written out in the tests with names of no
one's: a completed status and an upload slot. The address of a picture, and both addresses of a slot,
carry an identifier of the account in their path, and the slot's is signed besides.

What they settled. `status_url` and `cancel_url` are on `api.higgsfield.ai`, the configured upstream, in
the receipt and in every status, so the rewrite finds them. A receipt carries `expires_after`, a finished
status `expires_at`. A submission sent again under its key is answered `queued` with the first request's
id although that request has completed, and is priced zero here; the key with another body is a 422. A
cancel is 202 with no body while the request is queued, and 400 `Request is in progress` after. A deletion
answers `{"request_id", "status": "deleted"}`, twice if asked twice; the status of a deleted request still
reads `completed`, byte for byte as before, while its picture's address answers 403. The estimate is
`{"type": "estimate", "credits", "usd", "discount"}`, the amounts decimal strings; it follows `batch_size`
(four `soul/v2` pictures are four times one's credits) and the resolution where the model prices by it
(`soul/v2` at `1080p` is dearer than at `720p`; `z-image/turbo` is the same at `1k` and `2k`).

A parameter is not refused the way the reference has it. The answer is a 400 whose `detail` is one line in
the `jsonschema` library's words, `resolution: '8k' is not one of ['1k', '2k']`: the field, the value as
it was sent (whole: 300 characters came back), and what was wrong with it. That value is the client's
text, so the summary keeps the field and the validator's words and drops it
(`rejection::refusal_without_its_value`). FastAPI's list of items with an `input` was not among the
answers, and is still read. Neither was every limit the reference states: a prompt longer than
`z-image/turbo`'s 800 characters and a parameter no schema names were both accepted as generations.
Through a gateway on the debug binary the same day, a `soul/v2` generation was followed from its receipt
to `completed` in 34 seconds and priced by the estimate, its repeat took zero, and an upload slot raised
no finding.

## Known gaps

- A rejected record from LM Studio 0.4.25 has no `input_tokens`, and its `context_length` is a lookup in the
  latest model list, so it is `None` when the model was unloaded before the next poll. The llama.cpp wording
  with numbers, from the terminal monitors' logs, is kept for `llmster`.
- An error inside a 2xx stream is recorded as `failed` or `rejected` with the 200 status the client already
  received.
- Open streams that outlive the shutdown grace are cut without a `client_aborted` record.
- A request whose client leaves before the backend answers is recorded as the client's abort, and what the
  backend did with it is not known. A Higgsfield submission abandoned then may have been accepted and
  charged; its row has no job and no cost. The record is written by a task the dropped handler leaves
  behind (`Waiting`), so a handler that is dropped because the gateway is shutting down is recorded under
  the same words when that task still gets to run. The few awaits a handler makes that are not waits for
  the backend (handing a record to the store) are not covered.
- Response-side DLP is a single scan of the reassembled text at the end; findings mid-stream and stopping
  a stream on a finding are not implemented. An error frame inside a 2xx stream is not reply text: its
  message is kept as the record's summary and the frame is stored as it came.
- `backends.<name>.capture_bodies`, `record_passthrough`, `rewrite_include_usage`, `rewrite_job_urls` and
  `estimate_cost` live in the listener and need a restart; the Settings tab reports them under
  `backends.<name>`.
- The `cloud_egress` alert kind exists but is unused; cloud requests are counted (status, Security tab) rather
  than alerted per request.
- The Requests inspector shows the raw captured stream; reply text is reassembled client-side from the
  OpenAI, Anthropic, Responses, Ollama, Gemini and Interactions chunk shapes, so a format the parser does not
  know shows raw only.
- `service` and `setup` have been exercised on macOS. The gateway itself has run on the Ubuntu box; the
  Linux `service` and `setup` arms are unit-tested (unit text, paths) and still await a run by hand there.
- No format translation: a request reaches a cloud provider in a format it serves or is refused. A
  model-less request with a body and no provider header goes to `default_backend`.
- The cloud providers are not polled, so they show no reachability, version or model list; the merged
  `GET /v1/models` answer is gateway-generated and not recorded (`RequestRecord.backend` is not optional).
- A Gemini stream without `alt=sse` is parsed once the array is complete, so its figures arrive at the end.
- WebSocket upgrades to cloud providers are refused on every listener (Gemini Live, OpenAI Realtime).
- Real spend is the standard tier's list price: long-context thresholds and the priority, fast and flex
  tiers are not applied, though a request or its answer often names the tier (`service_tier`, `speed`). A
  batch job is passthrough and has no cost, and Ollama `:cloud` has no price. A version without a row in
  `pricing.toml` takes the rate of the longest key that prefixes its id, an older model's, so a new model
  needs its row when it comes out.
- A cached token that the answer does not report is charged as input. Google charges for writing to the
  Gemini 4 models' cache from 2027-01-12, and its API reference names no count for that yet. Whether its
  OpenAI-compatible endpoint reports cached tokens has not been seen. The storage fee of explicit caching is
  not counted.
- Schema v2 rows name the cloud providers, v3 adds the job columns and Higgsfield's rows, and v4 the cached
  token counts; rows from before v4 have the flat cost. An older build fails whole page queries on a backend
  or a format it does not know (`rows.rs` parses both strictly), so the database file must not be shared with
  or downgraded to one from before v3. A v3 build names its columns and works on a v4 file.
- A Higgsfield job is followed only through the status reads that pass by. A client that takes a webhook,
  polls Higgsfield directly (the Python SDK's by-id helpers do, whatever base URL it was given) or stops
  early leaves the row at the last status seen with its estimate as its cost, and retention clears
  `job_pending` after a day. The gateway cannot ask on its own: it holds no key once the request is over.
- A Higgsfield job that failed after it was accepted keeps `outcome = completed` (the exchange that
  submitted it completed) and says how it ended in `stop_reason`, so the outcome filter does not find it.
  The hourly rollup and the rolling windows counted the submission when it was written and are not
  revisited when the job ends.
- A Higgsfield generation is recognised by the shape of its path. A new call of the API with two segments
  under a name the reserved list does not know would be recorded as a generation whose answer named no job;
  the list is `higgsfield::RESERVED`. A cancel that carries a body is scanned as cloud passthrough and
  does not end the row. The older `/v1` job-set API is forwarded and scanned, not followed.
- The cost of a Higgsfield generation is one estimate, asked when it is accepted. A failed estimate is not
  retried and leaves the row unpriced. The estimate request is not recorded as a row.
- The job-URL rewrite takes the scheme from the listener and the host from the request. Behind another
  proxy that terminates TLS or changes the host it would hand back the wrong address; `rewrite_job_urls =
  false` is the remedy. The HTTP/2 form of the client address (the request target's authority) is
  unit-tested only: the test client speaks HTTP/1.
- The server certificate is valid 820 days from the start that issued it and is not renewed while the
  process runs; `tls` and `[tls] sans` changes need a restart for the same reason, although axum-server
  could reload the certificate live. Listeners stay unauthenticated under TLS; there are no client
  certificates.
- The reqwest root store is webpki; a corporate TLS interceptor in front of the providers would need
  `rustls-tls-native-roots`. Cloud uploads above the 64 MiB request cap get 413.
