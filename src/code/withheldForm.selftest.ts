/**
 * Pure-function checks for spotting a question form OpenCode's guard withheld.
 * Run: node --experimental-strip-types src/code/withheldForm.selftest.ts
 */
import type { AcpToolCall } from "../lib/ipc";
import { withheldFormNote } from "./withheldForm.ts";

const MSG =
  "The question couldn't be shown to the user in this client. Continue without an answer: make reasonable assumptions and state them, or ask the user in your reply if you can't proceed.";
const call = (over: Partial<AcpToolCall>): AcpToolCall => ({ toolCallId: "t1", kind: "other", status: "failed", ...over });
const text = (t: string) => ({ type: "content" as const, content: { type: "text" as const, text: t } });

const hint = withheldFormNote(call({ content: [text(MSG)] }));
if (!hint || !hint.includes("token") || !hint.includes("Not a Patchbay fault")) throw new Error(`content: got ${hint}`);
if (!withheldFormNote(call({ rawOutput: { error: MSG } }))) throw new Error("rawOutput.error");
if (withheldFormNote(call({ status: "completed", content: [text(MSG)] })) !== null) throw new Error("completed call");
if (withheldFormNote(call({ content: [text("The user dismissed this question")] })) !== null) throw new Error("dismissal");
if (withheldFormNote(call({})) !== null) throw new Error("bare failure");

// Malformed agent JSON must not throw.
const bad = (content: unknown) => withheldFormNote(call({ content: content as AcpToolCall["content"] }));
for (const c of [[{ type: "content", content: { type: "text", text: 123 } }], [null], [{ type: "content", content: null }], null, "x"]) {
  if (bad(c) !== null) throw new Error(`malformed ${JSON.stringify(c)}`);
}

console.log("withheldForm selftest ok");
