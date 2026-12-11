/**
 * Run: node --experimental-strip-types src/lib/repair.selftest.ts
 */
import { isRepeatedError, rewindTarget } from "./repair.ts";
import type { Entry } from "./store";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

const err = (text = "error response (type invalid_request_error) (HTTP 400)"): Entry => ({ kind: "error", text });
const user = (text: string): Entry => ({ kind: "user", text });

// One failure is retryable; the same failure after a retry with no work between is not.
const once: Entry[] = [user("go"), err()];
assert(!isRepeatedError(once, 1), "one error is not repeated");
const twice: Entry[] = [user("go"), err(), user("continue"), err()];
assert(isRepeatedError(twice, 3), "the same error after a retry is repeated");
assert(!isRepeatedError([user("go"), err(), user("continue"), err("different")], 3), "a different error is not repeated");

// Work between the errors means progress: a retry may help.
const progressed: Entry[] = [user("go"), err(), { kind: "tool", id: "t1" }, err()];
assert(!isRepeatedError(progressed, 3), "an error after new work is not repeated");

// Rewind lands on the prompt that began the turn whose results are rejected, not the retry.
const run: Entry[] = [user("first"), { kind: "agent", text: "done" }, user("read images"), { kind: "tool", id: "t1" }, err(), user("continue"), err()];
assert(rewindTarget(run, 4) === 2, `rewinds to the poisoned turn's prompt, got ${rewindTarget(run, 4)}`);
assert(rewindTarget(run, 6) === 2, `the later retry rewinds to the same point, got ${rewindTarget(run, 6)}`);
assert(rewindTarget([err()], 0) === null, "nothing to rewind to");
