# Cursor subscription login for Patchbay's native agent

Status: **PROPOSED design**, not implemented. Delivery `pb-20261205-04`.
Advisor CLEAR through the triage desk precedes any spike. This note follows the
shape of [`antigravity-login.md`](antigravity-login.md), [`grok-login.md`](grok-login.md),
and the ChatGPT login design delta under [`codex-login.md`](codex-login.md) /
[#646](https://github.com/jpsutton/patchbay/pull/646).

## Evidence vocabulary

All external sources below were retrieved **2026-12-04 (America/New_York)** unless
a different retrieval date is stated on the citation. **Documented** means supported
by the linked primary Cursor page (Terms, Docs) or an attributed Cursor staff
reply on Cursor's own forum. **Observed** means Patchbay code or local CLI behavior
on LT02 without dumping secret values. **Proposed** means a Patchbay product choice.
**UNVERIFIED** marks missing primary evidence.

No live Cursor access tokens, refresh tokens, or Keychain values were copied into
this document or into evidence.

## Goal (original ask)

Enable Settings → Providers to reuse a user's Cursor desktop / Cursor CLI
subscription login for Chat and Patchbay's **native** agent, the way Anthropic
providers can “Use Claude Code login (subscription)” today — without pasting an
API key and without treating the desktop token as `CURSOR_API_KEY`.

ACP `AgentKind::Cursor` (launch `cursor-agent acp`) already reuses the machine's
Cursor login through the official CLI client. That path is **out of scope** for
this design and must remain unchanged.

## Terms and authorization (gate 1 — blocks the spike)

### Documented Terms text

Cursor's Terms of Service (last updated September 3, 2026; retrieved 2026-12-04)
include Use Restrictions §1.5. Among other limits, a user may not:

- “(i) reverse engineer, disassemble, decompile, decode, or otherwise attempt to
  derive or gain access to the source code, object code or **underlying structure
  of the Service**”;
- “(vi) probe, scan or attempt to penetrate the Service”;
- “(viii) harvest, scrape, or extract data from the Service”;
- “(xi) knowingly permit any third party to do any of the foregoing.”

Source: [Cursor Terms of Service](https://cursor.com/terms-of-service)
(also mirrored at `https://www.cursor.com/terms-of-service`).

The Terms grant a limited right to access and use the Service subject to
compliance with those Terms (§1.1). They do **not** publish `api2.cursor.sh`,
Connect/protobuf agent methods, or a license for third-party apps to present a
desktop OAuth access token to private client endpoints. **Documented silence:**
no Terms clause retrieved here affirmatively authorizes a third-party desktop
app to call private Cursor client endpoints with a scraped IDE/CLI login.

### Documented staff reading (same forum, Cursor staff)

Cursor staff member **deanrie** (Dean Rie), answering whether unofficial clients
that authenticate with a user access token and call private, non-public client
endpoints violate the Terms (thread retrieved 2026-12-04):

1. Tools that authenticate with the user's access token and call private client
   endpoints are in the same category as an unofficial proxy. That “goes against
   the Use Restrictions in the Terms of Service, specifically reverse engineering
   or accessing the internal structure of the Service, §1.5.” Unaffiliated clients
   are “not an authorized client.” “Using your subscription outside official
   clients can trigger abuse enforcement, up to and including an account ban.”
2. “A personal, local-only proxy doesn’t change the analysis.” Calling private
   endpoints outside official clients is the issue.
3. Supported ways to use Cursor models outside the IDE: Cursor CLI
   (`cursor-agent`), the Agent SDK / headless TypeScript SDK, and the public
   Cloud Agents API. **All of these always run the Cursor agent harness**; they
   do not give a “raw” model. There is **no** public OpenAI-compatible
   `/v1/chat/completions` endpoint for a third-party harness today.

Sources:

- [Forum thread: Oh My Pi Cursor provider / local proxy ToS](https://forum.cursor.com/t/does-using-oh-my-pis-cursor-provider-or-an-openai-compatible-proxy-to-the-same-endpoints-violate-cursors-tos/167778)
  (staff reply 2026-08-10; follow-up 2026-08-16).
- Related staff reply (same reading): [Using Cursor frontier models in external harnesses](https://forum.cursor.com/t/using-cursor-frontier-models-like-composer-2-5-in-external-harnesses-e-g-codex/164676/5)
  (deanrie, 2026-07-04).

Forum posts are not a substitute for counsel, but they are attributed Cursor
staff statements on Cursor's own forum applying §1.5 to the exact class of
integration this feature would be (third-party harness + private client APIs +
user access token).

### Documented official surfaces (not a raw provider)

- **TypeScript SDK** (`@cursor/sdk`): script the same agent that runs in the IDE /
  CLI / web. Auth is `CURSOR_API_KEY` or `Cursor.auth.login()` minting a stored
  key — not “read the IDE's `accessToken` and call Connect RPCs yourself.”
  Local runtime still sends inference through Cursor-hosted models; the SDK runs
  Cursor's agent loop. Source: [Cursor TypeScript SDK](https://cursor.com/docs/sdk/typescript)
  (retrieved 2026-12-04).
- **Cloud Agents**: isolated Cursor-hosted VMs; public product surface separate
  from private IDE Connect rails. Source: [Cloud Agents](https://cursor.com/docs/cloud-agent)
  (retrieved 2026-12-04; page content may be under active docs branding).
- **ACP Cursor in Patchbay** (Observed): `AgentKind::Cursor` launches
  `cursor-agent acp` with ambient login and **does not** inject
  `CURSOR_API_KEY`. Sign-in hint is `cursor-agent login`. See
  [`agents.md`](agents.md).

### Plain answer to the gate question

**Does Cursor's Terms allow a third-party app (Patchbay) to use the user's Cursor
desktop/CLI login against `api2.cursor.sh` for native Chat / Patchbay-agent
inference?**

- The Terms **do not affirmatively allow** that use.
- Cursor staff have **stated that the same class of use violates §1.5** and can
  lead to account restriction or ban, including when the app is local-only and
  not reselling access.
- Official alternatives **do not expose a raw model** to Patchbay's native
  harness; they keep Cursor's agent harness.

Therefore: a Claude-login-shaped `AuthMode::CursorLogin` that scrapes the
desktop/CLI token and drives private `api2.cursor.sh` inference is **not** on a
documented, staff-supported footing. **The spike does not start** unless David
explicitly accepts that residual risk in the open-decision section below (gate
aligned with the desk brief for this row).

Existing Patchbay **plan metering** already polls undocumented dashboard Connect
RPCs on `api2.cursor.sh` with the local login ([`agents.md`](agents.md)
“Cursor plan usage”; `src-tauri/src/code/cursor_plan.rs`). That shipped behavior
is **Observed**, not newly authorized by this design. Extending the same token
from metering into **inference for a third-party harness** is the ToS-sensitive
step staff called out. This design does not claim plan metering is blessed; it
notes the distinction for David's risk decision.

## Proposed product decisions (only if David accepts the risk)

These are **Proposed** Patchbay choices for a v1 that still pursued private-client
inference after an explicit risk accept. They are **not** permission to build.

| ID | Decision |
| --- | --- |
| D1 | Add `AuthMode::CursorLogin` (`cursor_login`) and a dedicated `ProviderKind::Cursor` (or equivalent). Do **not** hang Cursor login off Anthropic / OpenAI / Gemini kinds. |
| D2 | Default base URL `https://api2.cursor.sh`. Fixed HTTPS host allowlist; refuse before the token is attached if the URL is not allowlisted. No HTTP redirects on auth or inference clients ([#622](https://github.com/jpsutton/patchbay/pull/622) family / pb-20261124-01). |
| D3 | **Read-only credentials v1:** never write Cursor's auth store (`auth.json`, `state.vscdb`, Keychain). Never spend or rotate Cursor refresh tokens. Never inject desktop tokens as `CURSOR_API_KEY` (CLI treats API-key mode as distinct from login). Missing/expired/invalid → fail loud; never send a stale token (pb-20261205-01 lesson). |
| D4 | Resolver order (Observed paths + Proposed Keychain step): `auth.json` (`accessToken`) → IDE `state.vscdb` `cursorAuth/accessToken` → macOS Keychain service `cursor-access-token` (account `cursor-user`, Observed present on LT02) → fail. Identity from `~/.cursor/cli-config.json` `authInfo` and/or `agent status --format json`. Prefer `agent status` when the binary is available. |
| D5 | Secrets that Patchbay *owns* (if any later owned OAuth) use existing `providers::keyring_*` / `secret_vault::Store` ([#592](https://github.com/jpsutton/patchbay/pull/592) / [#609](https://github.com/jpsutton/patchbay/pull/609)). Scraped Cursor tokens are **not** copied into Patchbay's vault in v1; they are read for the request and dropped. Tokens never appear in logs, evidence, transcripts, or mesh sync. |
| D6 | Login is **per-computer only**. No mesh sync of tokens, auth paths, or registration blobs. |
| D7 | **Session fence (same shape as #646 D1):** refuse CursorLogin for any session not started locally by this computer's user — origin-stamped mesh creates/prompts, phone gateways, `created_by`-set agent sessions (workers / desks / Task), and scheduled/unattended runs. The fence covers later prompts and provider switches on those sessions. |
| D8 | Errors go through `Error::from_response` sanitization ([#622](https://github.com/jpsutton/patchbay/pull/622)): no raw provider bodies in UI. |
| D9 | Plan gauge: native sessions on CursorLogin reuse the existing Cursor plan report path (already account-tagged). Native Chat is a **second consumer** of the same subscription pool as ACP Cursor seats — disclose in UI. |
| D10 | Wire format, RPC names, request envelopes, and model catalog schema for inference remain **UNVERIFIED** until a spike that is allowed only after gates 1–4 and David's decisions. Do not invent protobuf method names in product code from third-party blogs. |

### Integration sketch (post-CLEAR, post-risk-accept)

Intended touch points (mirror Claude / Antigravity, not Codex SIWC 1:1):

- `db::AuthMode` + provider row fields
- `save_provider` / discovery validation in `lib.rs`
- `providers::{resolve, ensure_token, llm_config}` + new `cursor_auth.rs` extracted from `cursor_plan::load_auth`
- `crates/patchbay-llm` adapter only for a spike-proven surface
- Settings `ProviderPage` preset + “Use Cursor login (subscription)” checkbox
- `code/native.rs` / Chat sampling path honor D7 fence

SIWC-specific pieces (`dynamic_agent_client`, ChatGPT scopes, public
`api.openai.com/v1/responses` entitlement) **do not map** to Cursor. Peer note
from `pb-20261121-04`: reusable disciplines are keyring ownership, destination
guards, sanitized errors, consent/provenance fences, and evidence gates — not
OpenAI protocol details.

## Open decisions for David

1. **Terms / ban risk (required before any spike).** Accept that implementing
   AuthMode::CursorLogin against private `api2.cursor.sh` client endpoints with a
   scraped desktop/CLI access token is the class of use Cursor staff say violates
   ToS §1.5 and can result in account restriction or ban — including local-only
   use — **or** park/cancel this NATIVE provider feature and keep ACP
   `AgentKind::Cursor` / official SDK as the supported Cursor subscription path.
2. **If parked:** should the desk close `pb-20261205-04` as wontfix/deferred with
   this doc as the evidence, or retarget the row to a smaller hardening slice
   (e.g. Keychain fallback for **plan metering only**, still without inference)?
3. **If accepted:** confirm D1–D10 (especially D3 read-only, D7 fence, D9 double
   pool use) before the throwaway spike brief.
4. **Spike go (separate, after advisor CLEAR + decision 1 accept):** one per-run
   go naming scope (status codes and field names only; throwaway branch never
   pushed; evidence mode 0600; delete after review). Prove or falsify: model
   discovery, one completed stream usable by Patchbay's tool loop, and what
   happens on expired token (must fail loud). First re-read Terms effective date
   on the day of the spike.

## Spike policy

No spike until:

1. Advisor CLEAR on this design doc (via desk), and
2. David's explicit decision on open item 1 (risk accept **or** park), and
3. If risk-accepted: David's separate per-run spike go/brief.

Spike constraints (when authorized): throwaway branch, never pushed; output only
status codes and field names; evidence `0600` and deleted after review; no token
values in chat, PRs, or ledger notes.

## Not covered

- Changes to ACP `AgentKind::Cursor` launch, SignInCard, or `cursor-agent login`.
- Patchbay-owned Cursor OAuth / dynamic client registration (no public program
  analogous to OpenAI SIWC was found for scraping-replacement; SDK keys are a
  different product surface).
- Injecting desktop tokens as `CURSOR_API_KEY`.
- Writing or refreshing Cursor's credential stores.
- Teams dispatch policy for Cursor seats.
- Claiming that existing dashboard plan polling is Terms-cleared.

## Recommendation

**Default recommendation to the desk / David:** park native
`AuthMode::CursorLogin` inference. Treat Cursor subscription for coding work as
already enabled via official `cursor-agent` ACP (and optionally document SDK /
Cloud Agents for non-Patchbay-native needs). Revisit only if Cursor ships a
documented raw-model or third-party-harness program with primary-source Terms that
affirmatively allow it.

If David instead accepts the §1.5 residual risk, implement only behind D1–D10 and
the spike gates above — never silently.
