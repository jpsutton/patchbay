/** Run: node --experimental-strip-types src/lib/confirmUserEntry.selftest.ts */
import { confirmUserEntry } from "./confirmUserEntry.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`confirmUserEntry selftest failed: ${msg}`);
}

const att = [{ id: "a1", name: "x.png" }] as never;
const stamped = confirmUserEntry({ kind: "user", text: "see", attachments: att, promptId: "p" }, "node-a", "sent");
assert(stamped.origin === "node-a", "an attachment entry gets the event's origin");
const agent = confirmUserEntry({ kind: "user", text: "hi", promptId: "p" }, "agent:n:s", "sent");
assert(agent.origin === "agent:n:s", "agent origin stamped");
const kept = confirmUserEntry({ kind: "user", text: "hi", origin: "node-a" }, "node-b", "sent");
assert(kept.origin === "node-a", "an existing origin is not overwritten");
assert(confirmUserEntry({ kind: "user", text: "q", pending: true }, "n", "steered").pending === true, "steered stays pending");
assert(confirmUserEntry({ kind: "user", text: "q", pending: true }, "n", "sent").pending === false, "sent clears pending");
console.log("confirmUserEntry selftest ok");
