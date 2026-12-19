# Desk shifts A0/A: Teams board projection and snapshot

Status: plan only (design spike pb-20261212-12). No production code. Requested by the patchbay-central
desk for its item pbc-20261212-07 (package A in its remediation plan; spec `specs/desk-shifts.md`).
Central proposes, Patchbay confirms: this plan only adds a read side and a pure preview. Wake, grant,
confirmation, claims and execution are packages B to H (pb-20261212-13..18) and are out of scope.

Citations are `file:line` in `src-tauri/src` on staging c4cb1130.

## 1. How the board is stored today

`teams.db` sits beside `patchbay.sqlite`, with its own `user_version` and its own migration list
(`teams.rs:3`, `MIGRATIONS` at `teams.rs:52`). 13 migrations today (indexes 0 to 12). `TeamsDb::open`
(`teams.rs:535`) runs every step above the stored version in one transaction each, then seeds
built-ins. Idempotent column adds go through `migration_side_effect` / `ensure_column`
(`teams.rs:134`, `teams.rs:154`).

| Data | Table, code | Notes |
|---|---|---|
| Team | `teams` (`teams.rs:70`), `Team` (`teams.rs:354`) | `cwd`, `pr_base`, `worktree_root`, `export_dir` are absolute host paths |
| Template and seats | `templates.seats_json`, `Seat` (`teams.rs:~215`), `Template` (`teams.rs:341`) | seat key, `role_id`, agent, model, `permission_mode`, `count`, `lane` |
| Roles | `roles` (`teams.rs:53`), `Role` / `Caps` (`teams.rs:~175`) | `caps` = writes_items, dispatches, decides, merges. No review capability |
| Role text | `role_text()` (`teams.rs:1295`) | library-linked roles are resolved once and pinned on `members.role_text` |
| Members | `members` (`teams.rs:83`), `Member` (`teams.rs:387`) | `session_id` is a live session id |
| Items | `items` (`teams/items.rs:28`), `ITEM_COLS` (`items.rs:203`), `items()` (`items.rs:212`) | status set `STATUSES` (`items.rs:13`); `plan` is free text; `lane` nullable |
| Item history | `item_events` (`items.rs:42`), append-only by trigger | |
| Decisions | `decisions` (`items.rs:62`) | |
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
5. Effective role hash. `role_text()` pins text per member, but nothing is hashed or exposed.
6. A "merged" fact. `pr_url` is a string only (`items.rs` Item struct), so Patchbay cannot know a PR merged.
7. Downgrade detection. `open()` skips migrations above the stored version (`teams.rs:541`), so a newer
   `teams.db` opens silently.

## 2. Projection API and snapshot schema

### Route

`GET /api/v1/teams/board` on the same `session_status` router, so it appears on both hosts with the same
token (`session_status.rs:79`, `web.rs:328`, `shares.rs:732`). Query: `team=<id or slug>` (optional;
absent = all non-archived teams), `version=<n>` (optional). It is a pure read. It is not a Tauri
command, so `api.rs::refusal` does not apply (see section 3).

### Snapshot (version 1)

```json
{
  "schema": "patchbay.teams.board",
  "version": 1,
  "db_version": 13,
  "board_revision": "sha256:…",
  "observed_at": 1766170000000,
  "teams": [{
    "team_id": "…", "slug": "…", "id_prefix": "PB", "archived": false,
    "base": { "ref": "staging", "commit": "c4cb1130…|null" },
    "seats": [{ "seat": "coordinator", "lane": null, "role_id": "…", "role_hash": "sha256:…",
                "role_source": "pinned|library|stored", "agent": "…", "model": null,
                "permission_mode": "default", "caps": { "writesItems": true, "dispatches": true,
                "decides": false, "merges": false }, "count": 1, "filled": 1 }],
    "items": [{
      "item_id": "PB-20261212-01", "item_revision": "sha256:…",
      "title": "…", "type": "bug", "severity": "normal", "status": "triaged", "lane": null,
      "dispatched": false,
      "brief": null | { "brief_revision": "sha256:…", "acceptance": [{ "id": "a1", "text": "…", "check": "…" }],
                        "allowed_paths": ["src-tauri/src/teams/**"] },
      "depends_on": [{ "kind": "item", "item_id": "PB-…", "condition": "done" }]
    }]
  }]
}
```

Rules:

- `schema` and `version` are mandatory on every response, including errors. `version` is an integer.
  `observed_at` and `db_version` are informational and excluded from every digest.
- Additive-only within a version: new optional fields do not bump `version`; removing, renaming or
  changing the meaning of a field does. Consumers ignore unknown fields, and reject unknown `version`.
- Dependency `kind`: `item` (same team) only in v1. `condition`: `done` (status `done`), `reviewed`
  (status `awaiting-review` or `done`), `merged`. Patchbay has no merge evidence (gap 6), so `merged` is
  never satisfied from the snapshot in v1. Fail closed as `unsatisfiable_merge_unknown`. Open question Q3.
- External edges (a Hub id) have no v1 kind. They cannot be expressed; Central keeps them out of the
  snapshot and shows them as unmatched.
- `base.commit` is `git rev-parse <pr_base>` run in the team cwd at snapshot time, `null` on any
  failure. Failure is not an error; preview treats `null` as unverifiable.

### Stable revision rule

Revisions are content hashes, not counters, so they survive reopen, restore and replay:

- `item_revision = sha256("pb.item.v1\n" + canonical_json({item_id, title, type, severity, status, lane,
  brief_revision, depends_on sorted by (item_id, condition)}))`. Excludes `created_at`, `updated_at`,
  `member_session`, `pr_url`, events, and `plan` (free text, may hold secrets; see section 3).
- `brief_revision` = same scheme over acceptance (ordered by id) and sorted `allowed_paths`.
- `role_hash = sha256("pb.role.v1\n" + effective_text)` where effective text is: the member's pinned
  `role_text` if a live member holds the seat, else the library prompt if linked and present, else stored
  `instructions` (the order `role_text()` already uses, `teams.rs:1295-1310`). `role_source` says which.
  The text itself is never emitted.
- `board_revision = sha256("pb.board.v1\n" + canonical_json(teams))` over the whole projection, minus the
  informational fields above.
- Canonical JSON: keys sorted, no whitespace, UTF-8, integers only, arrays in the defined order. One
  function, one fixture file pinning exact digests, so Central can reimplement and verify.

Changing an excluded field must not change a revision, and changing any included field must. Both are
tested.

### Older and unknown databases

- No `teams.db` file: `200` with `teams: []`. The projection must not create the file (`open()` creates it,
  `teams.rs:536`), so it checks existence first. This is the "no Teams" case.
- `user_version` below current: the app has already migrated at startup, because every Teams path uses
  `TeamsDb::open`. The projection reuses `open()` and so migrates like every other reader. A fixture at
  each older version proves it returns `brief: null` and empty `depends_on` for pre-A0 rows, not an error.
  Those items show as not ready in preview (`missing_brief`).
- `user_version` above `MIGRATIONS.len()`: refuse. `503`, `{schema, version, error: "teams_db_newer",
  db_version}`. Needs a new check, since `open()` accepts it today (gap 7). The check belongs in the
  projection read path only; changing `open()` is a behaviour change for the desktop and is not in A0.
- Unknown requested `version`: `400 {error: "unsupported_version", supported: [1]}`. Absent = latest.
- Unknown item status in the DB (legacy `open`, see the upgrade test at `teams.rs:~2370`) passes through
  as the raw string; preview treats it as not ready.

## 3. Who may call it, and what it must never expose

Callers. The HTTP feed has no `Caller` (that enum is for commands, `api.rs:18`). Its fence is the existing
one: loopback, `Authorization: Bearer <web-token>` via `token_matches` (`session_status.rs:98`,
`ipc.rs:75`). Same posture as the sessions feed, which documents that the token already carries full
command power (`session_status.rs:15-17`), so the route adds no reach. Not available to mesh peers (no
`remote.*` method), agents (MCP gets nothing) or share links.

Writing the new item data (dependencies, acceptance, allowed paths) is a different matter. An agent that
could write its own allowed paths could widen its own authority. Plan: one new Desktop-only command
`team_item_brief_set`, refused for Socket and Web by a new prefix rule in `api.rs::refusal`
(`api.rs:~56`, same pattern as `scheduled_`). The `item_set` agent tool (`items.rs:617`) does not gain
these fields. Open question Q1.

Never expose in the projection:

- Absolute host paths: `cwd`, `worktree_root`, `export_dir`, dispatch `worktree_path`. `allowed_paths`
  are repo-relative globs, validated on write (no absolute path, no `..`, no leading `/` or drive).
- Role text, library prompts, `project_rules`, `unasked_ack` and gap text.
- Session ids (`member_session`, `members.session_id`, `desk_session`). Seats carry a `filled` count only.
- Decisions, events, `plan` text, `pr_url`. None are needed to order work.
- Any secret-bearing field. `title` is agent-writable free text: document it as untrusted data in the
  schema and keep it out of any consumer's prompt without the `strip_forged_tags` fence
  (`dispatch.rs:~48`).

Test: a snapshot built from a team seeded with sentinel strings in each excluded field contains none of
them anywhere in the serialized output.

## 4. Deterministic preview

`preview(snapshot, request) -> PreviewResult`, a pure function: no clock, no random, no I/O, no git. It
runs on a snapshot already built. Same inputs give byte-identical output.

Request: `{ team_id, item_ids: [...], expect: { board_revision?, base_commit?, items: {id: item_revision},
pinned: [ids] } }`. Approval freezes ids and criteria (spec), so `expect.items` carries the revisions the
person saw.

Output: `ordered: [{item_id, position, reason}]`, `skipped: [{item_id, code}]`, `rejected: [{item_id|null,
code, detail}]`, `snapshot_digest` (= `board_revision`), `preview_digest` (hash of the canonical output).

Order (from the spec's "Select" step, restricted to what the snapshot knows): items already `dispatched` or
`in-progress` or `awaiting-review` first, then pinned in request order, then severity rank, then item id
ascending as the final tiebreak. Oldest-ready time is not in the snapshot (it would
need event history), so id order stands in. Open question Q4.

Reason codes (closed set; unknown future codes ignored by old consumers):

| Code | Class | Trigger |
|---|---|---|
| `cycle` | rejected | dependency cycle among selected or reachable items; lists the cycle |
| `unknown_edge` | rejected | `depends_on` target not in this team |
| `base_moved` | rejected | `expect.base_commit` differs from `base.commit`, or either is null |
| `criteria_changed` | rejected | `expect.items[id]` differs from `item_revision` |
| `stale_board` | rejected | `expect.board_revision` set and differs |
| `missing_brief` | skipped | no acceptance or no allowed_paths |
| `not_triaged` | skipped | status not `triaged` (spec: positive readiness evidence; `noticed` and `blocked` are refused although manual dispatch allows them) |
| `dependency_unmet` | skipped | an edge's condition not satisfied |
| `unsatisfiable_merge_unknown` | skipped | `merged` condition |
| `no_seat` | skipped | no filled worker seat in the item's lane |
| `unknown_status` | skipped | status string outside `STATUSES` |

Rejected means the whole preview is invalid (cycle, unknown edge, moved base, changed criteria, stale
board): `ordered` is empty. Skipped means that one item is out and the rest proceed. Dependency
satisfaction uses only the snapshot: a dependency outside the selection is satisfied only by its own
snapshot status. Local review never satisfies `merged`.

## 5. Tests and slices

Contract tests (Rust, in the existing modules; no new framework):

- Older DBs: for each prior schema index, build the DB by replaying `MIGRATIONS[..n]` plus
  `migration_side_effect` and synthetic rows, as the existing guard does (`teams.rs:2349-2395`). Assert
  the projection returns v1 with `brief: null`. Includes the legacy `open` status row.
- Newer DB: stamp `user_version = MIGRATIONS.len() + 1`; expect `503 teams_db_newer`.
- No file: no `teams.db` created, `teams: []`.
- Unknown `version=2` gives 400 with `supported`; response always carries `schema` and `version`.
- Revision stability: reopen, reorder inserts, bump `updated_at`, add events: digests unchanged. Change
  title, status, a path, a dependency, or role text: digests change. Pinned digests in one fixture file.
- Role hash: library-linked pinned, library edited later (pinned member unchanged), library deleted
  (falls back), stored-only.
- Leakage: sentinel test from section 3.
- Auth: no token, wrong token, `Bearer` only; both hosts (mirror `web.rs:1072`).
- Brief write: Desktop accepted; Socket and Web refused; absolute and `..` paths rejected.
- Preview: one test per code in the table, double-run identical bytes, permuted input order gives
  identical output, cycle detection on 2 and 3 node cycles and a self edge.
- Teams absent and Teams present both covered, as the Central plan requires.

Slices (linear dependency, each shippable and CI-green alone):

| PR | Scope | Files | Est. | Needs |
|---|---|---|---|---|
| 1. Brief storage | Migration index 13: `item_briefs(team_id, item_id, acceptance_json, allowed_paths_json)` and `item_deps(team_id, item_id, depends_on, condition)`; validation; Desktop-only `team_item_brief_set`; migration side-effect and upgrade test updates | `teams.rs` (MIGRATIONS, `migration_side_effect`, tests), `teams/items.rs`, `api.rs` (command line + `refusal` + its tests), `lib.rs` (registration) | ~350 lines | none |
| 2. Snapshot and route (A0) | Snapshot builder, canonical JSON and hashing (`sha2` already a dependency, `Cargo.toml:89`), role hash, `/api/v1/teams/board`, version and old/newer-DB behaviour, fixtures | new `teams/snapshot.rs`, `teams.rs` (mod, `pub(crate)` exports), `session_status.rs` (route and tests), `web.rs`/`shares.rs` mount tests | ~600 lines | PR 1 |
| 3. Preview (A) | Pure `preview()`, reason codes, digest, request/response types; optional `POST /api/v1/teams/shift-preview` | new `teams/preview.rs`, `session_status.rs` (route), tests | ~450 lines | PR 2 (types only) |

No frontend change is needed in any slice. The ledger fields in PR 1 may later get a Teams page editor.

## 6. Open questions

- Q1 (David): who may author dependencies, acceptance and allowed paths? Recommended: Desktop only, so an
  agent cannot widen its own authority; coordinators propose through `decision_open`. Alternative:
  coordinator `item_set` can write them, with B's confirmation as the gate.
- Q2 (Central): does Central compute preview itself from the snapshot (S0 already does), or call Patchbay's
  preview? Recommended: Patchbay's is authoritative for B; Central keeps its own for S0 and the shared
  digest fixture proves they agree.
- Q3 (David): where does "merged" come from? Patchbay has only `pr_url` (gap 6). Options: a Desktop-set
  `merged` flag, a git check at snapshot time (`merge-base --is-ancestor` of the dispatch head into base),
  or leave unsatisfiable. Recommended: git check, in a later slice; v1 stays fail-closed.
- Q4 (Central): is "oldest ready time" needed for ordering? Needs a triage timestamp in the snapshot
  (derivable from `item_events`). Recommended: add `triaged_at` as an optional field after v1 if the pilot
  shows ties matter.
- Q5 (David): may `title` leave the machine path? It goes only to loopback consumers here. Confirm no mesh
  exposure is wanted.
- Q6 (Central): Hub-owned items have no edge kind in v1. Confirm Central shows them as unmatched rather
  than needing an `external` kind now.

## 7. Risks

- Leakage of paths and role text. Mitigated by the allow-list builder (fields named explicitly, no
  `serde` derive of internal structs, since `Team` and `Item` derive `Serialize` and would leak) and the
  sentinel test. Role hashes reveal only equality of text; an attacker with the library cannot invert a
  hash of long text, but short custom roles are guessable. The hash is salted by the `pb.role.v1` prefix
  only. Acceptable on loopback behind the token; revisit before any mesh exposure.
- Agent-writable authority fields (Q1). Desktop-only writes. Items edited after approval change
  `item_revision`, which preview rejects as `criteria_changed`.
- Replay. The snapshot is read-only and carries no grant, so replaying it is harmless. The risk is a stale
  snapshot used to approve: every approval path binds to `board_revision` and `item_revision`, and B must
  recompute locally rather than trust a presented digest. `observed_at` is advisory and not trusted.
- Torn reads. Snapshot built in one SQLite read transaction so items, deps and seats are consistent.
  Git base lookup is outside it, so `base.commit` can lag a push by moments. Preview rejects on mismatch.
- Downgrade silently opens a newer DB (gap 7). Covered by the 503 check.
- Digest drift between Central and Patchbay. One fixture file with pinned digests, versioned with the
  schema; a canonicalization change is a `version` bump.
- Scope creep into B to H. This plan stores nothing about shifts, grants or windows, and defines no write
  endpoint other than the one brief setter.
