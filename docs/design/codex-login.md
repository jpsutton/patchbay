# ChatGPT subscription login for Patchbay's native agent

Status: **PROPOSED design delta**, not implemented or permission for live sign-in.
Delivery `pb-20261121-04`; original design `pb-20261111-33`,
[#500](https://github.com/jpsutton/patchbay/pull/500). David endorsed the supported
direction on 2026-12-04. Advisor CLEAR through the triage desk precedes a spike.

## Evidence vocabulary

All external sources below were retrieved **2026-12-04 (America/New_York)**.
**Documented** means supported by the linked primary OpenAI page, not tested in
Patchbay. **Proposed** means a Patchbay choice. **UNVERIFIED** identifies missing
evidence. No live credentials were inspected.

## Outcome and changed decisions

Patchbay's native agent and Chat use the user's eligible ChatGPT plan while
retaining Patchbay's agent loop, local tools, permissions and history.

| Original ruling | Proposed disposition |
| --- | --- |
| D2: existing OpenAI kind, separate auth mode | Keep `ProviderKind::OpenaiResponses`; add `AuthMode::ChatgptLogin` (`chatgpt_login`), not `CodexLogin`. |
| D3: CLI login only, no Patchbay OAuth | Replace with Patchbay-owned Sign in with ChatGPT (SIWC), dynamic registration and user consent. |
| Read-only CLI credentials, no refresh | Replace with renewal of Patchbay's own credentials. Never read, refresh, write or delete Codex credentials. |
| D5: subscription badge, no meter | Keep; add official usage-settings link and limit recovery. |
| Internal `chatgpt.com/backend-api/codex` routes | Retire; use public Responses with a token authorized for this flow. |

The old endpoint and CLI-format assumptions are retired, not validated. Codex
tokens are not assumed interchangeable with SIWC tokens. No Codex subprocess,
ACP bridge, first-party identity impersonation or backend-api proxy is required.

## Program, terms and entitlement gates

**Documented:** OpenAI describes ChatGPT-plan use for open-source/local apps and
a separate onboarding route for paid/remotely hosted offerings. The quickstart
identifies eligible Plus/Pro users, without API keys. Identity sign-in alone does
not authorize inference. [Program overview](https://developers.openai.com/siwc/token-sharing-open-source),
[quickstart](https://developers.openai.com/siwc/quickstart).

**Documented terms:** use Patchbay's own name and supported authorization; keep
tokens local and under user control. Supply required privacy notices, disclosures
and controls. Requests must serve the authenticated user from their local runtime
or one only they control; background use needs express consent. Do not pool
subscriptions, serve another user's requests, bypass limits, or expose unrelated
tools to general-purpose API access. SIWC plan use must not require payment to
Patchbay or an upgrade. Integration accepts the terms on the developer's behalf;
an organization needs an authorized representative.
[SIWC Terms, sections 1–3.1](https://openai.com/policies/sign-in-with-chatgpt-terms/)
(version effective 2026-11-04 as shown on the page on 2026-12-04).

**H1 — David's distribution decision, 2026-12-05:** Patchbay as shipped is free
and runs only on users' own machines. Use OpenAI's self-serve open-source/local
route for the shipped desktop app.

**H2 — David's terms decision, 2026-12-05:** David accepts the SIWC Terms for
Patchbay.

No spike starts without accepted primary-source evidence for (a) the local
token-sharing program and its terms and (b) ChatGPT-plan entitlement on public
Responses. Sources here and under Requests supply documentary evidence for
advisor review; if either remains UNVERIFIED, stop. Resolve distribution fit
before live use as well.

## Registration and local host identity

**Documented flow:** start the loopback listener, generate fresh state, nonce and
PKCE S256, then open the system browser. Initial authorization uses
`client_id=dynamic_agent_client`, `agent_name_hint=Patchbay` and `ext_agent_host_id`.
Request `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`
for resource `https://api.openai.com/v1`. Retain the issued callback client ID;
exchange the code using that ID, verifier and exact callback URI. Validate state
and the ID-token signature, issuer, audience, expiry and nonce. Activate only a
verified identity with granted plan scope; declined/missing consent disables
inference. No client secret or partner API key is needed for this flow.
[Registration and sign-in](https://developers.openai.com/siwc/token-sharing-open-source/sign-in).

**Proposed layout:** backend-owned, atomic, owner-only `chatgpt-host.json` in the
locked Patchbay data folder holds only a version and a UUIDv4 URI host ID.
Generate once before sign-in; reuse across restart/reauthorization. Independent
runtime provisioning gets a new ID; copying a data folder must not clone an
active host identity. The data-folder lock enforces one runtime writer.

The issued client ID is bound to user/workspace. OpenAI permits multiple hosts
under one registration. **Patchbay v1 login is per-computer only**, a stricter
product choice: authorize locally; never sync host IDs, registration credentials
or token records through the mesh. Keep the verified identity/client association
in protected storage; do not use email alone as identity. A provider references
an opaque local registration ID. [Client/host distinction](https://developers.openai.com/siwc/token-sharing-open-source).

## Credential storage and ownership

Binding `pb-20261111-34` rule: secret values stay in the OS keyring, never synced
rows, logs or transcripts. Reuse `providers::keyring_*` and `secret_vault::Store`
from [#592](https://github.com/jpsutton/patchbay/pull/592) and
[#609](https://github.com/jpsutton/patchbay/pull/609). macOS combines secrets into
one vault item **per data-folder scope**, not a new OS item per token; other
platforms retain the store's existing per-account behavior.

Logical account `chatgpt-login:<local-registration-id>` stores the token record: access
and refresh token, the issued client ID, `expires_at` and `earliest_refresh_at` (absolute epoch seconds). **The scope
is not stored in it** (run 3: the Windows blob is tight, access token about 2,106 B and refresh token about 196 B
against 2,560 B; with a ~47-character client ID the worst case is about 2,400 B): a record exists only for a sign-in
whose plan permission was verified, and a refresh answer with an explicit scope lacking it is refused (an absent scope
is unchanged, RFC 6749 5.1). The record carries its own client ID, so a token is always refreshed and revoked with the
client it was issued to; a stored record or pending token without a registration blocks a new first sign-in
(`UnregisteredSignIn`: sign out first), so a new registration is never bound to an old token. **The ID token is not stored** (advisor 4fc55534, PR A): it
is validated once at sign-in and only verified non-secret claims are kept (issuer, client
ID, subject, `sid` if present, a minimal account label) in the separate account
`chatgpt-login-reg:<id>`; re-sign-in sends no `id_token_hint`, so OpenAI's account
selector shows. A third account, `chatgpt-login-revoke:<id>`, lists replaced refresh
tokens whose revocation is unconfirmed. Provider rows hold only the auth mode and
opaque reference. Do not use `store_key`'s inline-DB fallback. Keyring refusal or
unavailability fails visibly. Secret types use redacted Debug output.

Use `keyring_try_get` to distinguish refused from missing. Check `Store::delete`'s
`Deleted` outcome before claiming removal. Write/read-back success precedes
removal of an older sole recoverable copy. Failed deletion must not resurrect an
old token on restart; never delete unrelated registrations or the whole vault.
These are requirements following the existing store, not new proven behavior.
See [`providers.rs`](../../src-tauri/src/providers.rs) and
[`secret_vault.rs`](../../src-tauri/src/secret_vault.rs).

**Capacity gate (PR A):** `secret_vault.rs` documents Windows' 2,560-byte
credential-blob limit. keyring 3.6.3 `set_password` stores UTF-16 (1,280 characters), but
`set_secret` stores raw bytes with the 2,560-byte limit, so on Windows only this module's
accounts use the raw-bytes API, never mixed (a stored value with a NUL byte is refused as
"another format"). The write is gated on the byte length of the serialized record and
fails loudly, never split or stored elsewhere. The Windows text when it does not fit is:
"Patchbay can't store a ChatGPT sign-in on Windows yet: it's too big for Windows
Credential Manager. Use an API key on this computer." Whether a real record fits stays
UNVERIFIED until run 3 reports real byte lengths (LT01 raw lines). Prove representative
storage on every supported platform before shipping auth/storage. This gate
blocks the auth/storage build PR, not the separately authorized throwaway spike.
Any capacity extension needs security review of replacement/deletion; no unsafe splitting or
plaintext fallback to claim support.

Backend refresh is serialized per registration, re-reading after locking; the
data-folder lock excludes a competing process. Replace the whole token record
and verify persistence before durable success. Renewal uses the issued client ID,
not the dynamic entrypoint. Sign-out stops requests, revokes every refresh token it
holds, checks local deletion and discloses unconfirmed remote revocation. Retain
non-token registration mapping and host ID for later sign-in.

**Run-2 facts (authorized run, 2026-12-05) and the rules they force:**

- OpenAI does **not** reject a replayed superseded refresh token: the replay returned 200
  and a refresh token. Treat every refresh token as long-lived. After every successful
  refresh the superseded token is written to the pending-revocation list *before* the new
  record, then revoked (retry with backoff on a network error, 429 or 5xx) and removed from
  the list on success; an unconfirmed revocation is told to the user, not swallowed.
- Never refresh before `earliest_refresh_at` (absolute epoch seconds, a JSON number).
- The revocation endpoint answers an empty 200 **even for an already-invalid token**, so a
  200 proves only that OpenAI accepted the request. User text says "OpenAI accepted the
  sign-out", never "verified".
- A Disconnect in ChatGPT is not notified to the app. A refresh that then fails terminally
  (400/401/403) means sign in again: no other account and no API key.
- Sign-out revokes the current token, any still-superseded one and an unsaved replacement,
  then deletes the local record and the pending list (OpenAI's guide: finish signing out
  locally and say revocation was not confirmed). Every sign-out text says that signing out
  alone does not remove Patchbay's access to the plan, and says where to look:
  **ChatGPT > Settings > Security and login > Login connections**, "if Patchbay is listed with a remove
  option, remove it". The path is a place to look, not a promise of a Disconnect button (run 3: the ChatGPT screens
  show no such control for Patchbay entries today), so no text may promise one. An unconfirmed revocation says so.
- The OAuth success alone is not eligibility: an OAuth success would not establish
  eligibility. The plan scope `chatgpt.tokens.use.direct` must be granted, else nothing is
  stored and the new refresh token is revoked.
- ID token: RS256 only, key chosen by `kid` (its `kty`/`alg`/`use` must agree), at most one
  signing-key refetch on an unknown `kid`; issuer, audience, `exp` (30 s leeway) and nonce.

**Account security notification (OIDC Back-Channel Logout): not required.** The
[page](https://developers.openai.com/siwc/account-security-notification) (retrieved
2026-12-07) describes OpenAI sending a signed Logout Token to *your backend*, matched
against sessions stored by issuer, client ID, subject and `sid`. Patchbay's login is per
computer, runs no public endpoint, and its loopback listener lives only during sign-in.
The local-app guide (Accounts and sessions) instead tells local apps to revoke on
sign-out and to point the user to Disconnect in ChatGPT Settings, which this design does.
The stored `sub` and `sid` keep the door open. The help-center article
(`help.openai.com/en/articles/20001542`) is user-facing only (advisor 4fc55534). Out of
scope.

**Sign-out that cannot finish deleting must not resurrect the sign-in.** Sign-out first
writes a non-secret, owner-only marker (`chatgpt-signed-out.json`, registration ids only,
atomic) in the data folder; the credential load, `is_signed_in` and `access_token` refuse a
marked registration (a damaged marker refuses too). The marker is lifted when deletion is
confirmed, or by a completed sign-in. A failed marker write is part of the failure text.

**Pending-revocation cap.** At most four replaced tokens may await revocation. At the cap, a
refresh first retries revoking them (same backoff); still at the cap, it refuses *before*
the refresh token is spent, with a text naming sign-out or the ChatGPT Login connections page.
[Accounts and sessions](https://developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions).

Use returned expiry and `earliest_refresh_at` for renewal scheduling. Persist the
returned rotating refresh token with its access token; do not assume a CLI token
layout or hardcode lifetimes. [Token reference](https://developers.openai.com/siwc/token-sharing-open-source/token-reference).

**Fail loud (`pb-20261205-01`):** failed refresh stops the request. No stale token,
account rotation, API-key fallback or silent billing change. Temporary failure
preserves stored credentials for bounded retry; terminal invalidation requires
reauthorization. If rotation succeeds but persistence fails, report durability
failure, keep the replacement only in protected memory for a persistence retry,
block inference and never retry the spent refresh token. Serialize sign-out with
refresh. [Error recovery](https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery).

Precedents for account isolation/resolution, not permission to copy plaintext or
stale-token fallbacks: [`grok-login.md`](grok-login.md),
[`antigravity-login.md`](antigravity-login.md),
[`grok_auth.rs`](../../src-tauri/src/grok_auth.rs) and
[`antigravity_auth.rs`](../../src-tauri/src/antigravity_auth.rs).

## Network, errors and mesh boundaries

Proposed fixed HTTPS origins: `api.openai.com:443` for `/v1/models` and
`/v1/responses`; `auth.openai.com:443` for authorization, exchange and validated
OIDC/JWKS/revocation metadata. Validate metadata destinations against the auth
origin. Additional hosts need review. Reject userinfo, non-default ports, IPs,
look-alike/suffix hosts, arbitrary paths and provider extras overriding auth or
destinations. Validate before resolving a credential; no custom gateway here.

Every backend client uses `redirect::Policy::none()` and refuses 3xx, including
metadata, refresh and revocation (`pb-20261124-01`). Browser OAuth redirects are
separate: the short-lived listener binds only `127.0.0.1` and accepts the pending
exact `http://127.0.0.1:<port>/auth/callback` with state validation. Browser login
pages do not expand the backend allowlist.

HTTP provider/auth failures use `patchbay_llm::Error::from_response` per
[#622](https://github.com/jpsutton/patchbay/pull/622): status and sanitized known
code, no provider words or raw body. Sanitize streaming errors and OAuth callback
failures too. New auth diagnostics must remain credential-safe even under debug;
the spike never enables the existing debug-body opt-in.

Tokens, authorization URLs/hints, account IDs and email never enter logs,
request evidence, error messages, transcripts or mesh payloads. Local UI receives
only a minimal verified account label. Exclude records from `mesh/secrets.rs`
transfers and provider-row sync. An incoming provider reference is not a local
login. Another person's mesh activity must not charge this account.

**V1 acceptance rule:** `ChatgptLogin` refuses any session not started locally
by this computer's user. Specifically, refuse mesh-forwarded creates/prompts
with an origin present, phone-gateway sessions, agent-created sessions with
`created_by` set (including workers, desks and Task subagents), and scheduled or
unattended runs. Apply the fence to session creation and every prompt/model use,
so a later forwarded prompt or provider switch cannot bypass it. Missing origin
and `created_by` alone do not prove a local user start; phone-gateway and
scheduled/unattended provenance must also be excluded. Current code is not
claimed to enforce these new guards. Phone and team support requires a later,
consent-gated design.

## Requests and model discovery

**Documented entitlement route:** the separately authorized bearer token calls
`GET https://api.openai.com/v1/models` and
`POST https://api.openai.com/v1/responses` using ChatGPT-plan permission, not API
key billing. OpenAI explicitly excludes backend-api endpoints for this flow.
Discovery parses `models[]`, keeps `visibility == "list"` in server order,
displays `display_name` and sends `slug`. Refresh on registration change; listing
does not prove a completed Patchbay inference.
[Models and inference](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference).

Auth-specific Responses profile, leaving API-key providers' behavior intact:

- Send `stream: true`, `store: false`, full history in `input`, and instructions
  through `instructions` or developer messages.
- Omit `max_output_tokens`, `temperature`, `top_p`, `previous_response_id` and
  every other unsupported field in the linked preview limitations.
- Namespace function/custom declarations or use supported `additional_tools`
  input items. Preserve local tool/call-result mapping; today's flat declarations
  are not sufficient proof of compatibility.
- No hosted MCP/connectors, `tool_search`, native computer-use tool, file search,
  image generation, Code Interpreter, audio/video or Files uploads in v1. A local
  executor still needs a supported function-call representation.

[Preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations).

Success requires `response.completed` with completed status; failed, incomplete,
interrupted or truncated streams fail. Replay matching tool-call results by ID.
Text streaming alone cannot establish native-agent compatibility.
[Inference completion example](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference).

Integration points: `db::AuthMode`, provider validation/discovery in `lib.rs`,
`providers::{resolve, ensure_token, llm_config}`, `code/native.rs`'s `AppHost`,
and `crates/patchbay-llm/src/wire/responses.rs`. Audit token renewal inside long
tool loops, not just turn start. Eventual coverage includes Chat, compaction,
model switching and concurrent native sessions. These are proposed changes.

## Badge and retained scope

Show **Using ChatGPT plan**, confirm first plan-enabled sign-in once, and link
**Manage usage** to `https://chatgpt.com/settings/usage`. A limit stops new plan
requests and offers that link, without inventing a reset time or allowance.
[UI/UX guidelines](https://developers.openai.com/siwc/ui-ux-guidelines),
[error recovery](https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery).

Retain v1's existing OpenAI kind, subscription badge without numeric meter/history,
no private usage endpoint/polling, local-only credentials, no enterprise/custom
hosts and no change to API-key providers or ACP Codex. No CLI directory field or
keychain scraping. Switching provider/account is explicit, never an error fallback.

## Delivery and acceptance

1. Docs-only design PR, draft against `staging`; advisor CLEAR via desk
   `41f80055-f868-40af-af4e-8620100e704f`. Release freeze applies. This is partial
   delivery of the feature, not feature completion.
2. Separate throwaway spike after evidence gates and doc CLEAR, with distribution
   and terms acceptance decided in H1/H2, and David's explicit per-run go for his own account. Never
   push or merge it. Prove
   discovery, a completed stream, one native Patchbay tool/result round trip and
   renewal. Output only HTTP status codes and field names; no account-bearing
   bodies or token values. Evidence mode `0600`, deleted after review. Clear
   scratch credentials with checked deletion; report failures without secrets.
   Its first step re-reads the primary SIWC Terms page and records the effective
   date shown there; a change is re-evaluated before sign-in.
3. Bounded build PRs: auth/storage needs advisor security CLEAR; others normal
   review. Mock tests use fake accounts/stores, never real credentials/network.
   Cover denied/missing/oversized storage, concurrent refresh/rotation/persistence
   failure, checked deletion, metadata/redirect traps, consent/limit/revocation,
   mesh exclusion, no silent fallback and no secret-bearing diagnostics. Include
   a test that a `ChatgptLogin` provider refuses an origin-stamped or agent-created
   session, plus phone-gateway, scheduled/unattended, forwarded-prompt and
   provider-switch refusal cases; locally user-started sessions are the control.

Runtime entitlement, native tool compatibility, platform storage capacity and
availability for David's account remain **UNVERIFIED** pending authorized proof.

**Registration and host ID are reused across sign-ins (run 3).** A fresh host ID per sign-in registers a new client and
a new entry in ChatGPT's list every time. Sign-out keeps the registration (issued client ID and verified claims) and the
host ID file; the next sign-in sends the issued client ID and no `agent_name_hint` or `ext_agent_host_id`.
