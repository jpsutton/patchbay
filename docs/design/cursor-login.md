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

## Official SDK and API options (David: “Do we have any SDK options?”)

Docs-only survey. No endpoints were called for this section. Retrieval date for
every linked docs page: **2026-12-04 (America/New_York)** unless noted. Live
pages under `cursor.com/docs/…` currently render under a “Grok Build” product
title while keeping published package/env names such as `@cursor/sdk` and
`CURSOR_API_KEY` — that branding state is Documented from the pages themselves.

None of the official options below expose a raw chat/completions (or equivalent)
model API that Patchbay's NATIVE agent loop and tools could drive. Cursor staff
have stated the same for CLI/SDK/Cloud Agents: they “always run the Cursor agent
harness” and “don’t give you a raw model,” and there is no public OpenAI-compatible
`/v1/chat/completions` for a third-party harness
([forum reply](https://forum.cursor.com/t/does-using-oh-my-pis-cursor-provider-or-an-openai-compatible-proxy-to-the-same-endpoints-violate-cursors-tos/167778),
2026-08-10 / 2026-08-16).

### 1. TypeScript Agent SDK (`@cursor/sdk`)

Source: [Cursor / docs — TypeScript SDK](https://cursor.com/docs/sdk/typescript)
(markdown sibling `…/sdk/typescript.md`, retrieved 2026-12-04).

1. **Harness vs raw model:** Runs **Cursor's own agent loop** (local inline in
   the Node process, or cloud). Docs: “Local means local agent loop, not local
   model”; “All inference goes through [hosted] models”; you script “the same
   agent that runs in the … editor and web app.” **Not** raw model inference for
   Patchbay-native tools.
2. **Auth / third-party license:** `CURSOR_API_KEY` or `apiKey`, or
   `Cursor.auth.login()` to mint/store a key via browser login. Accepts **user
   API keys** (Dashboard → API Keys) and **service account API keys**. This is
   the documented, supported way for third-party code to call the agent (unlike
   scraping a desktop access token for private Connect RPCs). Subject to the
   general [Terms of Service](https://cursor.com/terms-of-service).
3. **Cost:** “SDK runs follow the same pricing, request pools, and Privacy Mode
   rules as runs from the IDE and Cloud Agents.” User API keys bill to that
   user's plan; service-account keys bill to the owning team. Spend appears under
   an SDK tag on the usage dashboard.
4. **Patchbay fit:** **Nothing new as a native provider.** Optional future:
   a separate agent backend / orchestrator that embeds `@cursor/sdk` (overlaps
   ACP `cursor-agent`, different IPC). Not a Settings → Providers AuthMode.

### 2. Headless / ACP CLI (`agent` / docs “headless”)

Sources: [Headless & scripting](https://cursor.com/docs/cli/headless) (live page
at that URL documents `grok -p` / `grok agent stdio` and `XAI_API_KEY` as of
2026-12-04 retrieval); Patchbay [`agents.md`](agents.md) (Observed product:
`AgentKind::Cursor` → `cursor-agent acp`, sign-in `cursor-agent login`); LT02
`agent --help` (Observed: `--print`, `--api-key` / `CURSOR_API_KEY`,
`CURSOR_API_ENDPOINT` default `https://api2.cursor.sh`). Staff forum (above)
lists “Cursor CLI `cursor-agent`” as an official outside-IDE path.

1. **Harness vs raw model:** CLI/ACP runs **Cursor's agent harness** (tools,
   permissions, streaming session). Not a raw model for Patchbay-native.
2. **Auth:** Interactive **login** (`agent login` / ambient desktop login) or
   **API key** env (`CURSOR_API_KEY` on the Observed CLI; live docs page at
   `/docs/cli/headless` currently shows `XAI_API_KEY` for its `grok` examples).
   Official-client use is the staff-supported path; scraping private endpoints is
   not.
3. **Cost:** Same subscription / plan usage as IDE agent work when using the
   Cursor agent (staff + SDK billing language for the related SDK path). Exact
   headless-vs-interactive meter labels: **UNVERIFIED** beyond “plan usage”
   class.
4. **Patchbay fit:** **Already shipped** as ACP `AgentKind::Cursor`. No new
   native provider. Headless `agent -p` is not a better native AuthMode; it is
   another Cursor harness entrypoint.

### 3. Cloud Agents API (public REST, public beta)

Sources: [Cloud Agents](https://cursor.com/docs/cloud-agent),
[Cloud Agents API endpoints](https://cursor.com/docs/cloud-agent/api/endpoints)
(and overview sibling; retrieved 2026-12-04).

1. **Harness vs raw model:** Launches **Cloud Agents** that work on repos in
   Cursor-hosted (or self-hosted) environments — still Cursor's agent, not raw
   completions for Patchbay's loop. API shape is create agent + runs/prompts
   (`POST /v1/agents`, etc.), not chat-completions.
2. **Auth:** Documented **Basic or Bearer** with a **user API key** (Dashboard →
   API Keys) or **service account API key**. Licensed as the public Cloud Agents
   API (beta); still under the ToS.
3. **Cost:** “Cloud Agents use your plan's usage like other agent work, at the
   selected model's rate” (Cloud Agents page). Legacy request-based plans noted
   separately on that page.
4. **Patchbay fit:** **Nothing new for native providers.** Could be a future
   optional “kick off a Cursor Cloud Agent” integration (Teams / automation),
   not Chat sampling and not Patchbay-native tools.

### 4. Dashboard API keys / service accounts (credential product)

Sources: SDK Authentication section (same TypeScript SDK page); Enterprise
[Service accounts](https://cursor.com/docs/account/enterprise/service-accounts)
(retrieved via docs index / SDK links, 2026-12-04).

1. **Harness vs raw model:** Keys authenticate the **SDK, CLI, and Cloud Agents
   API** — still harness products. **UNVERIFIED / not found on these pages:** a
   public raw-model HTTP API keyed only by `CURSOR_API_KEY` for third-party
   harnesses (staff explicitly say that OpenAI-compatible endpoint is not
   shipped).
2. **Auth:** User keys and (Enterprise) service-account keys; `Cursor.auth.login()`
   can mint a stored key for interactive hosts. This is distinct from reading
   IDE `accessToken` / Keychain for private Connect RPCs.
3. **Cost:** Bills to the user plan or team pool as above; service accounts can
   have spend limits (service-accounts page).
4. **Patchbay fit:** Useful if Patchbay ever embeds the **SDK** or calls Cloud
   Agents REST with a user-supplied key stored via Patchbay's keyring — still
   **not** a Claude-login-shaped native provider.

### Advisor grading answers (1)–(5)

**(1) Raw model for Patchbay's native loop?** **No.** Plainly: every official
SDK / CLI / Cloud Agents surface surveyed above runs **Cursor's own agent loop**
(Cursor's tools, permissions, and session machinery). The TypeScript SDK docs
state it is “an agent SDK, not a standalone model-inference or chat-completions
API” and that Cursor “does not currently document a raw Router endpoint for
arbitrary model calls”
([sdk/typescript.md](https://cursor.com/docs/sdk/typescript.md), retrieved
2026-12-04). Staff forum replies say CLI/SDK/Cloud Agents “always run the Cursor
agent harness” and “don’t give you a raw model”
([thread](https://forum.cursor.com/t/does-using-oh-my-pis-cursor-provider-or-an-openai-compatible-proxy-to-the-same-endpoints-violate-cursors-tos/167778)).
Therefore **none of them can be a native provider** (`AuthMode` feeding
Patchbay's tools, permissions, and history). A native provider requires raw
inference Patchbay drives; the SDK does not provide that.

**(2) If harness-only, new AgentKind vs AuthMode — and over ACP Cursor?** Fit,
if any, is an **agent kind** (Cursor's loop + Cursor's tools), **not** an
`AuthMode`. Patchbay already has that as ACP `AgentKind::Cursor`
(`cursor-agent acp` in [`agents.md`](agents.md)). Embedding `@cursor/sdk` would
be a second harness transport (Node SDK IPC vs ACP stdio), not a Claude-login
provider. **Material add over today's ACP Cursor:** none required for the
original ask. Possible non-goals: Cloud runtime via the same SDK, or SDK hooks /
`sandboxOptions` (see (5)) — those are incremental harness features, not a reason
to invent `AuthMode::CursorLogin`. If nothing else is wanted, **ship nothing new**.

**(3) Auth — permitted credential.** For official SDK/Cloud Agents use, the
documented credential is a **user- or service-account API key** minted through
Cursor's documented flow (`CURSOR_API_KEY` / `apiKey`, or `Cursor.auth.login()`
which “mints and stores one through a browser login” — same SDK page). **Never**
the scraped desktop/CLI `accessToken` / Keychain item used against private
Connect RPCs (that class is the §1.5 issue in the Terms gate above). CLI ambient
`agent login` remains valid only inside the official CLI/ACP client, not as a
token Patchbay re-presents on private APIs.

**(4) Billing (Documented).** “SDK runs follow the **same pricing, request pools,
and Privacy Mode rules** as runs from the IDE and Cloud Agents.” User API keys
“bill to that user's plan”; service-account keys “bill to the team that owns the
service account” ([sdk/typescript.md](https://cursor.com/docs/sdk/typescript.md)
Usage and billing, retrieved 2026-12-04). Cloud Agents: “use your plan's usage
like other agent work”
([cloud-agent](https://cursor.com/docs/cloud-agent), retrieved 2026-12-04). SDK
draw is **subscription / plan usage**, tagged under SDK on the usage dashboard —
not a separate public token-meter API product.

**(4b) Does `@cursor/sdk` licence / terms allow embedding in a third-party
Apache-2.0 app?** **Not under an Apache-2.0 (or other OSI) grant — cite package
licence + Terms.**

- **Package licence (Documented):** npm `@cursor/sdk@1.5.5` publishes
  `LICENSE.md` (retrieved 2026-12-04 from
  `https://unpkg.com/@cursor/sdk@1.5.5/LICENSE.md`): “# Cursor SDK License /
  © Anysphere Inc. All rights reserved. Use is subject to Cursor's
  [Terms of Service](https://cursor.com/terms-of-service).”
  `package.json` `license` field is `SEE LICENSE IN LICENSE.md`.
- **Terms (Documented):** those Terms (last updated September 3, 2026; retrieved
  2026-12-04) govern access to Anysphere's “software, platform, APIs,
  Documentation, and related tools” ([cursor.com/terms-of-service](https://cursor.com/terms-of-service)),
  including Use Restrictions §1.5. They do **not** re-license the SDK as
  Apache-2.0 or otherwise grant Patchbay a right to redistribute Anysphere code
  under Patchbay's licence.
- **Plain answer:** Embedding or vendoring `@cursor/sdk` inside Patchbay's
  Apache-2.0 tree is **not** cleared by an open-source SDK licence, because there
  isn't one. Any embed is a **David legal/product decision** under Cursor's
  all-rights-reserved notice + ToS (**UNVERIFIED** as counsel-ready permission).
  Calling the Cloud Agents **HTTP API** with a user-minted key avoids shipping
  the SDK package but still is not a native provider and still sits under the
  ToS.

**(5) Can Patchbay's permission prompts gate SDK / Cloud Agent file and shell
actions?** **No — Cursor's harness acts unprompted by default; Patchbay
ApprovalSetup does not get ACP-style gates.**

- **SDK (Documented):** [sdk/typescript.md](https://cursor.com/docs/sdk/typescript.md)
  note “Quickstart approves tool calls automatically” (retrieved 2026-12-04):
  “The default local agent runs tool calls (shell, edit, write, etc.) **without
  asking for approval**; there's no human-in-the-loop prompt in headless mode.”
  Optional gates are **Cursor** hooks (`beforeShellExecution`, `preToolUse`) or
  `local.sandboxOptions.enabled: true` — not Patchbay's permission cards.
- **Cloud Agents:** still Cursor's agent in a VM; file/shell execution is inside
  that harness/environment, not Patchbay-native tools answering ACP
  `request_permission`. No Documented bridge that maps Cloud Agent tool calls
  into Patchbay ApprovalSetup (**UNVERIFIED** any such bridge).
- **Compare today's ACP Cursor (Observed in-repo):** `ApprovalSetup::for_agent`
  for `AgentKind::Cursor` in `src-tauri/src/code/agents.rs` lines 303–312:

```303:312:src-tauri/src/code/agents.rs
            // Cursor has no per-session approval control over ACP.
            AgentKind::Cursor => Self {
                select_mode: None,
                hide_modes: &[],
                gaps: &[
                    "Cursor edits files in this project without asking, in every mode.",
                    "Shell commands on Cursor's own allowlist (~/.cursor/cli-config.json) run without asking.",
                ],
                ..Self::default()
            },
```

  Same gap class is recorded in [`approval-modes.md`](approval-modes.md). An SDK
  agent kind would **inherit ungated Cursor-harness edits/allowlisted shell**
  unless Patchbay separately wired SDK hooks into its UI — still Cursor tools,
  not Patchbay-native tools.

### Recommendation (SDK question)

Official SDK/CLI/Cloud Agents options exist and are the Terms-aligned programmatic
paths, but they are **harness-only**, bill as **plan/SDK usage**, use **API keys
(not scraped desktop tokens)**, ship under an **all-rights-reserved / ToS**
package licence (not Apache-2.0), and **do not** give Patchbay ApprovalSetup the
same gate it has on agents that ask over ACP. **None** replace Claude-style
subscription login for Patchbay's NATIVE agent. Keep ACP `cursor-agent`; park
`AuthMode::CursorLogin` against private `api2.cursor.sh` unless David accepts that
ToS risk; do not add a second Cursor agent kind unless a concrete gap vs ACP is
named.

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
already enabled via official `cursor-agent` ACP. Official SDK / headless CLI /
Cloud Agents API options exist but only run Cursor's harness (see **Official SDK
and API options** above) — they do not unlock a native AuthMode. Revisit only if
Cursor ships a documented raw-model or third-party-harness program with
primary-source Terms that affirmatively allow it.

If David instead accepts the §1.5 residual risk, implement only behind D1–D10 and
the spike gates above — never silently.
