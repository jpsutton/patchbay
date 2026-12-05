# Server request concurrency

The request limit applies to one normalized server across Chat, native-agent
sessions, subagents, and summarization in the same Patchbay process. It is not a
separate allowance for each model or wire format. The lowest positive limit wins;
a model with no limit shares any limit configured for its server.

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

## Minimum and lifetime

`providers::resolve` reads the current model/provider catalog and computes the
minimum across usable models on the selected normalized server, including models
that have never been selected. A row refused by parameter validation contributes
no capacity setting. The model's stored setting is preserved; only the resulting
request configuration receives the effective minimum.

The LLM library owns one counting semaphore per normalized server. Each live
client contributes its effective limit, and cloned clients own independent
registrations. Unlimited clients also count admitted requests. A lower limit
introduced while requests are running stops new admissions until the existing
requests drain below the limit; it does not cancel or replace their guards.

Catalog edits are read when a model is resolved for a new client. Existing clients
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
