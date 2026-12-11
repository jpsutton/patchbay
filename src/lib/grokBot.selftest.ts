/**
 * Run: node --experimental-strip-types src/lib/grokBot.selftest.ts
 */
import { gbotDisplay } from "./grokBot.ts";
import type { GbotStatus } from "./ipc.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

const base: GbotStatus = { available: true, program: "/usr/local/bin/gbot", source: "path" };

// In flight.
assert(gbotDisplay(null).dot === "text-muted", "checking is muted");

// Not installed at all: the backend's own hint is the whole line.
const missing: GbotStatus = { available: false, program: "", source: "missing", error: "gbot was not found" };
assert(gbotDisplay(missing).text === "gbot was not found", "missing uses the backend error");
assert(gbotDisplay(missing).dot === "text-danger", "missing is an error");

// Found on PATH with a usable session.
const ok: GbotStatus = {
  ...base,
  version: "0.12.5",
  doctor: { gatewayAuthPresent: true, grokBotAppSession: { present: true, usable: true } },
};
const okLine = gbotDisplay(ok);
assert(okLine.text === "gbot 0.12.5 — signed in", `signed in line: ${okLine.text}`);
assert(okLine.dot === "text-ok", "signed in is ok");

// npx source has no version but still reports its invocation.
const npxLine = gbotDisplay({
  ...base,
  program: "npx --package=grok-bot-cli gbot",
  source: "npx",
  doctor: { gatewayAuthPresent: true, grokBotAppSession: { present: true, usable: true } },
});
assert(npxLine.text === "npx --package=grok-bot-cli gbot · via npx — signed in", `npx line: ${npxLine.text}`);

// The app missing or signed out is a warning, not a failure: the CLI itself works.
const signedOut: GbotStatus = {
  ...base,
  version: "0.12.5",
  doctor: { gatewayAuthPresent: false, grokBotAppSession: { present: false, usable: false } },
};
assert(gbotDisplay(signedOut).dot === "text-warn", "signed out is a warning");
assert(gbotDisplay(signedOut).text.includes("not signed in"), "names the missing sign-in");
const unusable: GbotStatus = {
  ...base,
  version: "0.12.5",
  doctor: { gatewayAuthPresent: true, grokBotAppSession: { present: true, usable: false } },
};
assert(gbotDisplay(unusable).dot === "text-warn", "unusable session is a warning");
assert(gbotDisplay(unusable).text.includes("sign in"), "tells the user what to do");

// A doctor that failed shows its error even though the CLI runs.
const doctorFailed: GbotStatus = { ...base, version: "0.12.5", error: "`gbot` failed: boom" };
assert(gbotDisplay(doctorFailed).dot === "text-danger", "doctor failure is an error");
assert(gbotDisplay(doctorFailed).text.includes("boom"), "keeps the doctor error");

console.log("grokBot.selftest: ok");
