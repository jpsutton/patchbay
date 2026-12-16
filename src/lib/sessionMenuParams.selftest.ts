/**
 * Run: node --experimental-strip-types src/lib/sessionMenuParams.selftest.ts
 * The header title's menu passes sessionActions what the app's own session list passes (pb-20261216-23).
 */
import { headerMenuParams } from "./sessionMenuParams.ts";

function assert(cond: boolean, what: string) {
  if (!cond) throw new Error(`sessionMenuParams selftest failed: ${what}`);
}
const seat = { role: "reviewer", teamId: "t1" };

// Remote app: exactly the remote list's flags, even for a team seat on "this" node (host "").
const r = headerMenuParams({ remote: true, host: "", status: "idle", busy: false, teamRole: seat });
assert(r.desktop === false && r.local === false, "remote: desktop false, local false");
assert(r.teamRole === undefined && r.teamId === undefined, "remote: no team seat, so no restart or role items");
assert(r.running === false, "remote idle: not running");
assert(headerMenuParams({ remote: true, host: "", status: "idle", busy: true }).running === true, "remote: a busy turn counts as running");
assert(headerMenuParams({ remote: true, host: "", status: "starting", busy: false }).running === true, "remote: starting counts as running");

// Desktop: the sidebar's flags.
const d = headerMenuParams({ remote: false, host: "", status: "ready", busy: false, teamRole: seat });
assert(d.desktop === true && d.local === true && d.running === true, "desktop local ready");
assert(d.teamRole === "reviewer" && d.teamId === "t1", "desktop: team seat passes through");
assert(headerMenuParams({ remote: false, host: "peer", status: "idle", busy: true }).local === false, "desktop: a session on another computer is not local");
assert(headerMenuParams({ remote: false, host: "", status: "idle", busy: true }).running === false, "desktop: busy alone is not running (the sidebar ignores it)");

console.log("sessionMenuParams selftest: ok");
