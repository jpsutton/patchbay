# Server request concurrency

The request limit applies across Chat, native-agent sessions, subagents, and
summarization in the same Patchbay process. Local servers share one normalized
server limit across providers. Non-local servers share a limit only within the
same provider: separate cloud provider entries remain independent even at the
same URL. Two entries for the same cloud account are still separate scopes; no
credential values are compared or included in registry keys. The lowest positive
limit within the scope wins, including models with no limit of their own.

## Server identity

`patchbay_llm::normalized_server` parses the provider base URL and keys capacity by:

- Lowercase scheme and host.
- Explicit port, filling the scheme's default when omitted (HTTP 80, HTTPS 443).
- Case-sensitive URL path, removing all trailing slashes. The root path is empty.

Thus `HTTP://BOX:80/v1/` and `http://box/v1` share capacity. Different schemes,
ports, hosts, or paths remain independent. DNS aliases such as `localhost` and
`127.0.0.1` are not merged; normalization performs no DNS lookup. User information,
query parameters, and fragments do not grant separate capacity on the same server.
Invalid URLs retain a trimmed opaque key and are still refused by the HTTP client.
This key never rewrites the request URL or changes credential destination checks.

Local classification reuses `Config::is_local`: loopback, private and IPv4
link-local addresses, carrier-grade NAT (including Tailscale), IPv6 unique-local
addresses, bare hostnames, and the existing local-name suffixes (`.localhost`,
`.local`, `.lan`, `.internal`, `.home.arpa`, `.ts.net`). No DNS lookup is performed.
This classification is unchanged by the scope fix.

For non-local servers, the registry key additionally includes
`Config::concurrency_scope`, set by `providers::llm_config` to the provider identity.
Local keys ignore that field. Library callers without a provider catalog must
supply their own stable nonsecret credential-scope identity; `None` retains a
shared unscoped bucket on that server. The field is never sent on the wire.

## Minimum and lifetime

`providers::resolve` reads the current model/provider catalog and computes the
minimum across usable models on the selected normalized server and scope, including
models that have never been selected. Local servers include the entire catalog;
cloud servers include only models belonging to the selected provider. A row refused by parameter validation contributes
no capacity setting. The model's stored setting is preserved; only the resulting
request configuration receives the effective minimum.

The LLM library owns one counting semaphore per normalized server and scope. Each live
client contributes its effective limit, and cloned clients own independent
registrations. Unlimited clients also count admitted requests. A lower limit
introduced while requests are running stops new admissions until the existing
requests drain below the limit; it does not cancel or replace their guards.

Catalog edits are read when a model is resolved for a new client.
`NativeHost::model_client` resolves the catalog and constructs a fresh LLM client;
`Session::model_client` delegates without caching it. The native turn loop calls
this at every agent step, not just the first step of a user turn. Goal checks and
explicit compaction also obtain new clients. Thus a raised cap is picked up on
the next model-client resolution, including the next step of an ongoing turn;
active clients in other calls can still contribute their older stricter cap. Existing clients
keep their configuration snapshot, as they do for other model parameters. Their
stricter limit remains effective until those clients are dropped or explicitly
reconfigured. Dropping a registration can raise capacity and wakes waiting calls;
the registry does not retain a historical minimum after the last such client.
Weak registry entries are pruned as other clients are created.

An owned request guard covers one HTTP attempt, including its stream. Completion,
error, cancellation, or dropping the request future returns capacity. A queued
request observes cancellation; a retry's backoff and native tool execution hold no
guard. A mutex protects the admission count and minimum together; a notification
is registered before checking capacity to prevent a lost release wakeup. No mutex
is held during network I/O or an async wait. Wakeups recheck capacity; FIFO order
between waiting calls is not promised.

## Regression evidence

Tests hold real HTTP responses open to prove limits 1, 2, and unlimited cannot
admit a second call together. Additional tests cover normalized aliases, independent
servers, draining preexisting unlimited calls, cancellation, registration removal,
and an unused configured model controlling a peer's effective limit. Verification
also restores a `(base_url, limit)` registry key temporarily and requires the
concurrency test to fail before restoring the production source.

Cloud regression coverage holds a response open for one provider and confirms a
second provider at the same public hostname can complete independently, while an
unlimited model of the first provider waits. A test-only DNS override routes the
public hostname to a loopback HTTP fixture; it makes no external network request.
Provider tests verify an unused cloud model supplies its own provider's minimum
without capping a second provider. Local HTTP tests use distinct provider scopes
and still share one server cap. A URL-only cloud-key mutation must fail the
independent-provider HTTP admission assertion.
