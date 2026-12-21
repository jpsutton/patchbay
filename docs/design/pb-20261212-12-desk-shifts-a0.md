# Desk shifts A0/A: Teams board projection and snapshot

Status: plan only (design spike pb-20261212-12). No production code. Requested by the patchbay-central
desk for its item pbc-20261212-07 (package A in its remediation plan; spec `specs/desk-shifts.md`).
Central proposes, Patchbay confirms. Central owns selection, preview and reporting (spec, "Where execution
belongs"); Patchbay owns authority, Teams state, admission and confirmation. This plan adds a read side, a
reference preview and a digest fixture. Wake, grant, confirmation, claims and execution are packages B to H
(pb-20261212-13..18) and are out of scope.

Citations are `file:line` in `src-tauri/src` on staging c4cb1130. Lines marked `~` are approximate.

## Review changes since 2fe31142

Applied from the patchbay-central review:

1. Preview ownership (Q2): Central computes the preview it shows. Patchbay publishes the snapshot, a
   canonical reference `preview()` and a pinned digest fixture. B re-runs that function at confirmation
   and refuses on digest mismatch. Slice 3 is the reference implementation, not an authority.
2. External dependencies (Q6): added `kind: "external"` edge, always unsatisfied until package G. An
   unrepresentable dependency is never treated as absent. Edges are never inferred from titles.
3. Version arithmetic: slice 1 is migration index 13, so `MIGRATIONS.len()` and `user_version` become 14.
   `db_version` is 14 throughout.
4. The GET never calls `TeamsDb::open()`. It opens SQLite read-only, never creates or migrates. An older
   schema returns `503 teams_db_older`; a newer one `503 teams_db_newer`.
5. Open human decisions park an item: the snapshot carries a sanitized `open_decisions` state (no text)
   and preview skips with `parked_decision`.
6. `board_revision` is defined over the exact scope returned, and any approval-bound preview must carry
   `expect.board_revision` and `expect.scope`.
7. `done` is defined. A dependency that requires a merge is satisfied only by merged evidence, never by
   local review. Code items count as done only when landed. Fail closed.
8. `role_hash` for a seat with several members is ambiguous: defined to be null and refused when members'
   effective texts differ.
9. Consistency: `item_revision` now covers criteria only (title, type, lane, brief, edges), so an
   approved item does not trip `criteria_changed` just by moving status. Status, severity and decisions
   are covered by `board_revision`.
10. Q7 and Q8 resolved after Central confirmation of dc8c08a6: `landed` later comes only from
    `git merge-base --is-ancestor` on the reviewed head; external refs are `hub:v1:<desk-slug>/<item-id>`.
11. Q1 (Desktop-only writes), Q3 (v1 fail-closed), Q4 (id tiebreak, `triaged_at` later) and Q5 (loopback
    only, `title` untrusted) confirmed.

## 1. How the board is stored today

`teams.db` sits beside `patchbay.sqlite`, with its own `user_version` and its own migration list
(`teams.rs:3`, `MIGRATIONS` at `teams.rs:52`). 13 migrations today (indexes 0 to 12), so `user_version`
is 13. `TeamsDb::open` (`teams.rs:535`) creates the file, runs every step above the stored version in one
transaction each, then seeds built-ins. Idempotent column adds go through `migration_side_effect` /
`ensure_column` (`teams.rs:134`, `teams.rs:154`).

| Data | Table, code | Notes |
|---|---|---|
| Team | `teams` (`teams.rs:70`), `Team` (`teams.rs:354`) | `cwd`, `pr_base`, `worktree_root`, `export_dir` are absolute host paths |
| Template and seats | `templates.seats_json`, `Seat` (`teams.rs:~215`), `Template` (`teams.rs:341`) | seat key, `role_id`, agent, model, `permission_mode`, `count`, `lane` |
| Roles | `roles` (`teams.rs:53`), `Role` / `Caps` (`teams.rs:~175`) | `caps` = writes_items, dispatches, decides, merges. No review capability |
| Role text | `role_text()` (`teams.rs:1295`) | library-linked roles resolve once and pin on `members.role_text`. It writes the pin, so the projection cannot call it |
| Members | `members` (`teams.rs:83`), `Member` (`teams.rs:387`) | `session_id` is a live session id |
| Items | `items` (`teams/items.rs:28`), `ITEM_COLS` (`items.rs:203`), `items()` (`items.rs:212`) | status set `STATUSES` (`items.rs:13`); `plan` is free text; `lane` nullable |
| Item history | `item_events` (`items.rs:42`), append-only by trigger | |
| Decisions | `decisions` (`items.rs:62`) | `status` is `awaiting_advisor`, `awaiting_user`, `cleared` or `resolved` (`items.rs:~127`) |
| Dispatches | `dispatches` (`dispatch.rs:24`) | `base_commit`, `worktree_path`; rate limits count these rows (`dispatch.rs:~38`) |
| Session to team summary | `session_team_state` mesh table (`mesh/sync.rs:92`), `session_team_states()` (`teams.rs:1567`) | feeds `teams` on each session record |

What reaches the outside today:

- UI command `team_board` (`items.rs:951`, registered at `api.rs:315`) returns items, decisions and 30
  events. It is open to every `Caller` (`api.rs:18`: Desktop, Socket, Web) and unversioned.
- `GET /api/v1/sessions` (`session_status.rs:85`) is bearer-token, read-only, mounted on both the daemon
  (`web.rs:328`) and the app share server (`shares.rs:732`). Its `teams` field is only `team_id`,
  `team_name`, `seat`, `role` (`session_status.rs:609`). No items.

Gaps A0 must close. None of the following exist as data:

1. Dependency edges between items. Grep finds none in `teams/`.
2. Acceptance checks. Only free-text `plan`.
3. Approved paths per item.
4. Any revision or hash of items, seats or roles. `updated_at` is wall clock and not stable.
5. Effective role hash.
6. A "merged" or "landed" fact. `pr_url` is a string only, and `done` does not require a merge
   (`DONE_REQUIRES_*`, `items.rs:~15-23`: clean worktree, commits ahead of base or a PR URL).
7. Downgrade detection. `open()` skips migrations above the stored version (`teams.rs:541`), so a newer
   `teams.db` opens silently.
8. A read path that does not mutate. `open()` creates and migrates; `role_text()` writes pins.

## 2. Projection API and snapshot schema

### Route

`GET /api/v1/teams/board` on the same `session_status` router, so it appears on both hosts with the same
token (`session_status.rs:79`, `web.rs:328`, `shares.rs:732`). Query: `team=<id or slug>` (optional;
absent = all non-archived teams), `version=<n>` (optional). It is a pure read and is not a Tauri command,
so `api.rs::refusal` does not apply (section 3).

Read path: open `<data_dir>/teams.db` with `OpenFlags::SQLITE_OPEN_READ_ONLY` (precedent
`code/opencode_state.rs:101`), never `TeamsDb::open()`. No file means no read, nothing created. All SQL
runs in one deferred read transaction so items, edges, decisions and seats are consistent. Role hashes
read `members.role_text` and, for an unpinned live member or an empty seat, the library prompt from
`patchbay.sqlite`, also read-only. `role_text()` is not called because it persists the pin (gap 8).
Caveat: a read-only handle on a WAL database needs the `-wal` and `-shm` files to be readable; if the
open fails the route returns `503 teams_db_unreadable` and does not retry through `open()`.

### Snapshot (version 1)

```json
{
  "schema": "patchbay.teams.board",
  "version": 1,
  "db_version": 14,
  "scope": { "team_id": null },
  "board_revision": "sha256:…",
  "observed_at": 1766170000000,
  "teams": [{
    "team_id": "…", "slug": "…", "id_prefix": "PB", "archived": false,
    "base": { "ref": "staging", "commit": "c4cb1130…|null" },
    "seats": [{ "seat": "coordinator", "lane": null, "role_id": "…",
                "role_hash": "sha256:…|null", "role_source": "pinned|library|stored|mixed",
                "agent": "…", "model": null, "permission_mode": "default",
                "caps": { "writesItems": true, "dispatches": true, "decides": false, "merges": false },
                "count": 1, "filled": 1 }],
    "items": [{
      "item_id": "PB-20261212-01", "item_revision": "sha256:…",
      "title": "…", "type": "bug", "severity": "normal", "status": "triaged", "lane": null,
      "dispatched": false, "landed": false,
      "open_decisions": { "count": 0, "awaiting": null },
      "brief": null | { "brief_revision": "sha256:…",
                        "acceptance": [{ "id": "a1", "text": "…", "check": "…" }],
                        "allowed_paths": ["src-tauri/src/teams/**"] },
      "depends_on": [{ "kind": "item", "item_id": "PB-…", "condition": "merged" },
                     { "kind": "external", "ref": "hub:v1:patchbay/pb-20261110-19", "condition": "merged" }]
    }]
  }]
}
```

Rules:

- `schema` and `version` are mandatory on every response, including errors. `version` is an integer.
  `observed_at` and `db_version` are informational and excluded from every digest.
- Additive-only within a version: new optional fields do not bump `version`; removing, renaming or
  changing the meaning of a field does. Consumers ignore unknown fields and reject unknown `version`.
- Dependency `kind`: `item` (same team) and `external` (an opaque `ref` string, set only by the Desktop
  writer, never derived from a title or plan). Conditions: `reviewed`, `done`, `merged`, defined next.
- `open_decisions`: `count` of decisions with `item_id` equal to the item and status `awaiting_advisor` or
  `awaiting_user`. `awaiting` is `"user"` if any awaits the user, else `"advisor"` if any, else null. No
  question, option, recommendation or answer text, no ids.
- `landed` is always `false` in v1 (no merge evidence exists, gap 6). A later additive source (Q7) sets it.
- `base.commit` is `git rev-parse <pr_base>` run in the team cwd at snapshot time, `null` on any failure.
  Failure is not an error; preview treats `null` as unverifiable. It is the only read outside the SQLite
  transaction, so it can lag a push by moments.

### Dependency conditions and `done`

- `reviewed`: the target's status is `awaiting-review` or `done`. Local review evidence only. It never
  satisfies `done` or `merged`.
- `done`: status is `done` and either the target has no dispatch row (non-code work, `dispatched=false`)
  or `landed` is true. A code item marked `done` with a worktree commit but not landed does not satisfy it,
  because Patchbay's `done` only needs commits ahead of base or a PR URL (gap 6).
- `merged`: `landed` is true, nothing else. In v1 this is never satisfied.
- `external` edges: unsatisfied until package G supplies a claim-backed source. Preview skips the item
  with `external_dependency` (section 4). They are present in `item_revision`, so adding or removing one
  changes the revision.
- Fail closed: any target that is missing, unknown status, or in another team is `unknown_edge`.

### Stable revision rule

Revisions are content hashes, not counters, so they survive reopen, restore and replay:

- `brief_revision = sha256("pb.brief.v1\n" + canonical_json({acceptance by id, allowed_paths sorted}))`.
- `item_revision = sha256("pb.item.v1\n" + canonical_json({team_id, item_id, title, type, lane, brief_revision,
  depends_on sorted by (kind, item_id|ref, condition)}))`. It covers what an approval freezes (spec: item
  IDs, acceptance criteria and limits). It excludes status, severity, `landed`, `open_decisions`,
  `created_at`, `updated_at`, `member_session`, `pr_url`, events and `plan` (free text, may hold secrets). `plan` is bound separately: each item carries
  `plan_hash = sha256("pb.plan.v1\n" + plan)`, outside `item_revision`, so a plan rewritten after approval is
  visible and the plan text never leaves.
- `role_hash = sha256("pb.role.v1\n" + effective_text)`. Effective text per member: its pinned
  `role_text` if set, else the library prompt if linked and present, else stored `instructions` (the order
  of `role_text()`, `teams.rs:1295-1310`, without its write). `role_source` names the source. A seat is
  one hash only if every live member's effective text is identical. With several members whose texts
  differ, `role_hash` is `null` and `role_source` is `mixed`. Justification: B pins instructions by digest,
  and an aggregate would hide drift between members of one seat; refusing is the safe default and costs
  nothing for the common single-member seat. An unfilled seat hashes what a new member would receive.
  The text is never emitted.
- `board_revision = sha256("pb.board.v1\n" + canonical_json({scope, teams}))` over exactly what the
  response returned: the requested scope (`team_id` or null) and the `teams` array after filtering, with
  all fields except `observed_at`, `db_version` and `board_revision` itself. A `team=` response and an
  all-teams response have different revisions by construction.
- Canonical JSON: keys sorted, no whitespace, UTF-8, integers only, arrays in the stated order. One
  function and one fixture file pin exact digests so Central can reimplement and verify.

Changing an excluded field must not change `item_revision`; changing any included field must. Both are
tested. Any change in any returned field except the informational three changes `board_revision`.

### Older, newer and unknown databases

- No `teams.db` file: `200` with `teams: []`, nothing created. This is the "no Teams" case.
- `user_version` below 14: `503 {error: "teams_db_older", db_version, required: 14}`. Chosen over
  serving `brief: null` from old columns because a read-only handle cannot migrate, a second query path
  per old schema is untested surface, and the desktop and daemon migrate at startup through `open()`
  anyway, so a pre-A0 DB only appears on the feed in a brief startup window. Consumers retry. The
  response is explicit, so Central never reads a half-schema as an empty board.
- `user_version` above 14: `503 {error: "teams_db_newer", db_version, required: 14}` (gap 7). The check is
  only in the projection; `open()` is unchanged.
- Unknown requested `version`: `400 {error: "unsupported_version", supported: [1]}`. Absent = latest.
- Unknown item status in the DB (legacy `open`, see the upgrade test at `teams.rs:~2370`) passes through
  as the raw string; preview treats it as not ready.

## 3. Who may call it, and what it must never expose

Callers. The HTTP feed has no `Caller` (that enum is for commands, `api.rs:18`). Its fence is the existing
one: `Authorization: Bearer <web-token>`, plus a loopback peer check on this route (403 for any other address even with a valid token; no peer address fails closed) via `token_matches` (`session_status.rs:98`,
`ipc.rs:75`). Same posture as the sessions feed, which documents that the token already carries full
command power (`session_status.rs:15-17`), so the route adds no reach. Not available to mesh peers (no
`remote.*` method), agents (the injected MCP server gets nothing) or share links. Loopback only (Q5), enforced by the peer-address check.

Writing the new item data (dependencies, external edges, acceptance, allowed paths) is a different matter.
An agent that could write its own allowed paths could widen its own authority. One new Desktop-only
command `team_item_brief_set`, refused for Socket and Web by a new prefix rule in `api.rs::refusal`
(`api.rs:~56`, same pattern as `scheduled_`). The `item_set` agent tool (`items.rs:617`) gains none of
these fields. Confirmed (Q1).

Never expose in the projection:

- Absolute host paths: `cwd`, `worktree_root`, `export_dir`, dispatch `worktree_path`. `allowed_paths`
  are repo-relative globs, validated on write (no absolute path, no `..`, no leading `/` or drive).
- Role text, library prompts, `project_rules`, `unasked_ack` and gap text.
- Session ids (`member_session`, `members.session_id`, `desk_session`). Seats carry a `filled` count only.
- Decision text, ids and answers (only the `open_decisions` count and awaiting side), events, `plan`,
  `pr_url`.
- Any secret-bearing field. `title` is agent-writable free text and untrusted: the schema documents it so,
  and a consumer must keep it out of any prompt without the `strip_forged_tags` fence (`dispatch.rs:~48`).

Test: a snapshot built from a team seeded with sentinel strings in each excluded field contains none of
them anywhere in the serialized output.

## 4. Preview: reference implementation and digest fixture

Ownership. Central computes the preview it shows to the user (S0 already does). Patchbay is authoritative
for admission and confirmation, not for what preview means. Patchbay therefore ships a canonical
reference `preview()` and a pinned fixture; Central's implementation must reproduce the fixture digests.
B calls the same function in process at confirmation and refuses on any `preview_digest` mismatch with
what Central proposed. No new network route is added for preview.

`preview(snapshot, request) -> PreviewResult` is pure: no clock, no random, no I/O, no git. It runs on a
snapshot already built. Same inputs give byte-identical output.

Request: `{ scope, item_ids: [...], pinned: [...], approval: bool, expect: { board_revision, base_commit,
items: {id: item_revision} } }`. For any approval-bound request (`approval: true`), the scope,
`expect.board_revision`, `expect.base_commit` and `expect.items[id]` for every selected item are required, and a
missing one is rejected (`missing_expect`). A display-only preview may omit them. A supplied `scope` must equal
the snapshot's `scope`. Fields are exactly typed: lists are `[]` and objects `{}`, never `null` (null and unknown
fields are parse errors), so Central must send the exact types. B treats a request parse error as a refusal and
never falls back to `Request::default()`.

Output: `ordered: [{item_id, position, reason, dispatchable}]`, `skipped: [{item_id, code}]`, `rejected: [{item_id|null,
code, detail, members}]` (`detail` is a fixed token, never snapshot text; `members` is the sorted item ids of a `cycle`, else `[]`), `snapshot_digest` (= `board_revision`), `preview_digest` = `sha256("pb.preview.v2\n" + canonical_json({ordered, skipped, rejected, snapshot_digest, approval, scope}))`, where `approval` and `scope` are the request's own, so an approval-bound preview never shares a digest with a display-only one or one for another scope. `preview()` recomputes `board_revision` from the snapshot's `scope` and `teams` and never trusts the supplied string: a mismatch (or a wrong schema or version) is `stale_board` with detail `snapshot_invalid`, `snapshot_digest` null and nothing ordered. Request types reject unknown fields. The fixture pins the canonical JSON bytes: raw UTF-8, serde_json string escaping (control characters as lowercase `\u00xx`), Python `json.dumps(..., ensure_ascii=False, sort_keys=True, separators=(',', ':'))`.

Order (spec "Select", limited to what the snapshot knows): items already `dispatched`, `in-progress` or
`awaiting-review` first (reason `in_flight`; they are already running, so they skip the `triaged` check but every other check applies, and `dispatchable` is `false` for them, `true` otherwise), then `pinned` in request order, then severity rank, then item id ascending as
the final tiebreak. Oldest-ready time is not in the snapshot, so the id tiebreak stands in for v1
(Q4; an optional `triaged_at` can be added later without a version bump).

B dispatches only `ordered` entries with `dispatchable: true`, and must re-check in the same transaction that
writes the dispatch that no `dispatches` row exists for the item and its status is `triaged`. B refuses whenever
`rejected` is non-empty, not only on a `preview_digest` mismatch. The snapshot recompute checks consistency, not
provenance: B must build its own snapshot in process, never accept one from a caller.

A snapshot containing any non-integer JSON number is `snapshot_invalid` (checked before hashing). A missing or
non-bool `dispatched` is skipped with `unknown_dispatch_state` (fail closed; a dependency target with it missing
counts as dispatched).

Reason codes (closed set; unknown future codes are ignored by old consumers):

| Code | Class | Trigger |
|---|---|---|
| `cycle` | rejected | dependency cycle among selected or reachable items; detail `cycle`, ids in `members` |
| `unknown_edge` | rejected | details `unknown_item`, `ambiguous_item_id` (requested id), `target` (edge target not in this team), `target_status` (unknown status), `condition`, `kind` |
| `base_moved` | rejected | `expect.base_commit` differs from `base.commit` (detail `base_commit`), or `base.commit` is null when approval-bound or a base is expected (`base_unverifiable`) |
| `criteria_changed` | rejected | `expect.items[id]` differs from `item_revision` |
| `stale_board` | rejected | `expect.board_revision` set and differs from `board_revision` (detail `board_revision`); scope differs from the snapshot's (`scope`); invalid snapshot (`snapshot_invalid`) |
| `missing_expect` | rejected | approval-bound request without `expect.board_revision`, `expect.base_commit` or scope (details `board_revision`, `base_commit`, `scope`), or without `expect.items[id]` for a selected item |
| `missing_brief` | skipped | no acceptance or no allowed_paths |
| `not_triaged` | skipped | status neither `triaged` nor in flight (spec: positive readiness evidence; `noticed` and `blocked` are refused although manual dispatch allows them) |
| `parked_decision` | skipped | `open_decisions.count` not 0 (negative or missing parks too): park only that item, others proceed |
| `dependency_unmet` | skipped | an `item` edge's condition is not satisfied |
| `external_dependency` | skipped | any `external` edge (unsatisfied until G) |
| `no_seat` | skipped | no filled worker seat in the item's lane |
| `seat_role_ambiguous` | skipped | the lane's seat has `role_hash: null` |
| `unknown_dispatch_state` | skipped | `dispatched` missing or not a bool |
| `unknown_status` | skipped | status string outside `STATUSES` |

Rejected means the whole preview is invalid (cycle, unknown edge, moved base, changed criteria, stale or
missing board): `ordered` is empty. Skipped means that one item is out and the rest proceed. Dependency
satisfaction uses only the snapshot and the conditions in section 2; a dependency outside the selection
is satisfied only by its own snapshot state. A dependency that requires a merge is satisfied only by
`landed`, never by local review. Nothing is inferred from titles or plan text.

## 5. Tests and slices

Contract tests (Rust, in the existing modules; no new framework):

- Older DB: build the DB by replaying `MIGRATIONS[..n]` plus `migration_side_effect` and synthetic rows,
  as the existing guard does (`teams.rs:2349-2395`), at the previous schema and at an older one. Expect
  `503 teams_db_older` with `required: 14`, and assert the file, its `user_version` and its mtime are
  unchanged (read-only, no migration, no `-wal` growth beyond what the reader needs).
- Newer DB: stamp `user_version = MIGRATIONS.len() + 1`; expect `503 teams_db_newer`.
- No file: `teams: []`, no `teams.db` created in the data dir.
- Current DB: unreadable (`-wal` unreadable) gives `503 teams_db_unreadable`, no fallback to `open()`.
- Unknown `version=2` gives 400 with `supported`; every response carries `schema` and `version`.
- Revision stability: reopen, reorder inserts, bump `updated_at`, add events, change status or severity:
  `item_revision` unchanged. Change title, type, lane, a path, an acceptance check, an edge (including an
  external one): `item_revision` changes. Any returned-field change moves `board_revision`. `team=` and
  all-teams responses have different `board_revision`. Digests pinned in one fixture file.
- Role hash: library-linked pinned; library edited later (pinned member unchanged); library deleted
  (falls back); stored-only; two members of one seat with differing texts give `role_hash: null`,
  `role_source: mixed`; the projection does not write a pin (members table unchanged).
- Leakage: the sentinel test from section 3, including decision text and `plan`.
- Auth: no token, wrong token, `Bearer` only; both hosts (mirror `web.rs:1072`).
- Brief write: Desktop accepted; Socket and Web refused; absolute and `..` paths rejected; external edge
  accepted only through this command.
- Preview, one test per code in the table, plus: double run gives identical bytes; permuted input order
  gives identical output; cycles of 1, 2 and 3 nodes; an `external` edge never reads as absent and the
  item is excluded from `ordered`; an item with an open human decision is skipped as `parked_decision`
  while an independent item still orders; an approval-bound request without `expect.board_revision` is
  rejected; a `merged` dependency whose target is `done` with a dispatch and `landed:false` stays
  unsatisfied (regression for the local-review-is-not-merge rule); `reviewed` never satisfies `done` or
  `merged`; a title that names another item creates no edge.
- Teams absent and Teams present both covered, as the Central plan requires.
- Fixture parity: `preview-v2` fixture (snapshots, requests, expected outputs and digests) is the contract
  Central tests against.

Slices (linear dependency, each shippable and CI-green alone):

| PR | Scope | Files | Est. | Needs |
|---|---|---|---|---|
| 1. Brief storage | Migration index 13 (`user_version` 14): `item_briefs(team_id, item_id, acceptance_json, allowed_paths_json)` and `item_deps(team_id, item_id, kind, target, condition)`; validation; Desktop-only `team_item_brief_set`; migration side-effect and upgrade test updates | `teams.rs` (MIGRATIONS, `migration_side_effect`, tests), `teams/items.rs`, `api.rs` (command line, `refusal`, its tests), `lib.rs` (registration) | ~350 lines | none |
| 2. Snapshot and route (A0) | Read-only reader, snapshot builder, canonical JSON and hashing (`sha2` already a dependency, `Cargo.toml:89`), role hash, `/api/v1/teams/board`, version, older/newer/unreadable/no-file behaviour, digest fixture | new `teams/snapshot.rs`, `teams.rs` (mod and `pub(crate)` exports only), `session_status.rs` (route and tests), `web.rs` and `shares.rs` (mount tests), `docs/headless.md` (one line on the route) | ~650 lines | PR 1 |
| 3. Reference preview (A) | Pure `preview()`, reason codes, digests, request and response types, `preview-v2` fixture; no route | new `teams/preview.rs`, fixture file beside the tests, `teams.rs` (mod) | ~450 lines | PR 2 (types) |

No frontend change is needed in any slice.

## 6. Open questions

Confirmed by Central review: Q1 Desktop-only writes of dependencies, acceptance and allowed paths;
Q3 `merged` is fail-closed in v1 and local review never satisfies it; Q4 id tiebreak now, `triaged_at`
later; Q5 titles are loopback-only and untrusted text; Q6 Hub rows are represented by `external` edges,
always unsatisfied until G. Q2 settled: Central owns preview, Patchbay ships the reference and fixture.

Resolved by Central confirmation of dc8c08a6:

- Q7 (resolved): v1 is fail-closed, `landed` is always false. A later slice derives `landed` from
  `git merge-base --is-ancestor <reviewed_head> <base>` on the exact reviewed head, run against the team's
  base. It is never derived from `pr_url`, item status or a Desktop-set boolean. If the reviewed head is
  not an ancestor (squash or rebase merge), the dependency stays unsatisfied until a verified platform
  merge SHA exists. Local review never satisfies `merged` or code-`done`.
- Q8 (resolved): an `external` ref is `hub:v1:<desk-slug>/<item-id>`. `desk-slug` matches
  `[a-z0-9][a-z0-9-]*`; `item-id` matches `[A-Za-z0-9][A-Za-z0-9._-]*`. Case-sensitive, no percent-encoding,
  no whitespace. It maps losslessly to Central's `<source_slug>::<id>`. A0 treats the ref as an opaque
  string; package G validates and resolves it. A new scheme gets a new prefix (`hub:v2:`, `other:v1:`).

No questions remain open for A0/A.

## 7. Risks

- Leakage of paths and role text. Mitigated by an allow-list builder (fields named explicitly, no `serde`
  derive of internal structs: `Team` and `Item` derive `Serialize` and would leak) and the sentinel test.
  A role hash reveals only text equality; short custom roles are guessable. The salt is only the
  `pb.role.v1` prefix. Acceptable on loopback behind the token; revisit before any mesh exposure.
- Agent-writable authority fields. Desktop-only writes. An edit after approval changes `item_revision`,
  which preview rejects as `criteria_changed`.
- Replay. The snapshot is read-only and carries no grant, so replaying it is harmless. The risk is a stale
  snapshot used to approve: every approval-bound preview binds to `board_revision`, scope and
  `item_revision`, and B recomputes locally and refuses on digest mismatch. `observed_at` is advisory.
- Read-only open on WAL. A reader with no write access to the data directory may fail; the failure is
  explicit (`teams_db_unreadable`) and never falls back to a writing open.
- Torn reads. SQLite reads are one transaction. Only `base.commit` is outside it; preview rejects on
  mismatch.
- Preview drift between Central and Patchbay. One fixture with pinned digests, versioned with the schema;
  a canonicalization or reason-code semantics change is a `version` bump.
- Scope creep into B to H. This plan stores nothing about shifts, grants or windows, and defines no write
  path other than the one brief setter.
