/**
 * Detector for a tool call a model wrote as text (pb-20261205-28).
 * Run: node --experimental-strip-types src/lib/textToolCall.selftest.ts
 */
import type { Entry } from "./store";
import { endsWithToolCallMarkup, turnWroteToolCallAsText } from "./textToolCall.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

// The reported shape: reasoning prose, then the call, closed, as the last thing in the reply.
const REPORTED =
  "I will tell the desk.\n\n<tool_call><function=server.send_message><parameter=target>\nSome title\n</parameter><parameter=message>\nhello\n</parameter></function></tool_call>";
const user: Entry = { kind: "user", text: "go" };
const turn = (...rest: Entry[]): Entry[] => [user, ...rest];
const agent = (text: string): Entry => ({ kind: "agent", text });

// Positive.
assert(turnWroteToolCallAsText(turn(agent(REPORTED)), "end_turn"), "reported shape");
assert(turnWroteToolCallAsText(turn({ kind: "thought", text: "hm" }, agent(REPORTED), { kind: "info", text: "x" }), "end_turn"), "thought and info around it");
assert(endsWithToolCallMarkup("<function=ls><parameter=path>/tmp"), "unclosed final parameter");
assert(endsWithToolCallMarkup('ok\n<tool_call>\n{"name": "ls", "arguments": {"path": "/"}}\n</tool_call>\n'), "json shape");
assert(endsWithToolCallMarkup("<function=ls></function>"), "no parameters");

// Negative: a message that discusses the markup in the middle of its text.
assert(!turnWroteToolCallAsText(turn(agent(`${REPORTED}\n\nThat is the format some models use; it needs a parser.`)), "end_turn"), "markup then prose");
assert(!endsWithToolCallMarkup("Models write <function=NAME> when their parser is off, and then stop."), "inline mention");
assert(!endsWithToolCallMarkup("Example:\n```\n<function=ls><parameter=path>/</parameter></function>\n```"), "inside a code fence");
assert(!endsWithToolCallMarkup("Use <tool_call> tags for this, then close it."), "bare tag in prose");
// Negative: a turn that DID run a tool.
assert(!turnWroteToolCallAsText(turn({ kind: "tool", id: "t1" }, agent(REPORTED)), "end_turn"), "turn ran a tool");
// Negative: a stop that is not end_turn.
for (const r of ["cancelled", "max_tokens", "max_turn_requests", "error", "EndTurn"]) {
  assert(!turnWroteToolCallAsText(turn(agent(REPORTED)), r), `stopReason ${r}`);
}
// Negative: an earlier turn's tool use or markup does not count for this turn.
assert(
  turnWroteToolCallAsText([user, { kind: "tool", id: "t0" }, agent("done"), { kind: "user", text: "again" }, agent(REPORTED)], "end_turn"),
  "only this turn's entries count (earlier tool use ignored)",
);
assert(!turnWroteToolCallAsText([user, agent(REPORTED), { kind: "user", text: "again" }, agent("fine")], "end_turn"), "earlier turn's markup ignored");
assert(!turnWroteToolCallAsText(turn(), "end_turn"), "no agent text");

console.log("textToolCall selftest: ok");
