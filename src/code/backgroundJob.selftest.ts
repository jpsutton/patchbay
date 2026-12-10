/**
 * Pure-function checks for naming the background command a BashOutput or KillShell call is about.
 * Run: node --experimental-strip-types src/code/backgroundJob.selftest.ts
 */
import type { AcpToolCall } from "../lib/ipc";
import { findStarter, jobArgs, jobIdOf, jobOf, labelWithJob } from "./backgroundJob.ts";
import { shellCommandOf } from "./toolLabel.ts";

function eq(actual: unknown, expected: unknown, msg: string) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`${msg}: expected ${e}, got ${a}`);
}

const starter: AcpToolCall = {
  toolCallId: "t1",
  title: "Watch release build in background",
  kind: "execute",
  rawInput: { command: "gh run watch 123 --exit-status", description: "Watch release build in background", run_in_background: true },
  shell: { id: "bash_3", done: false },
};
const read: AcpToolCall = {
  toolCallId: "t2",
  title: "Read output of bash_3",
  kind: "read",
  rawInput: { bash_id: "bash_3", wait_seconds: 120 },
};
const kill: AcpToolCall = { toolCallId: "t3", title: "Stop bash_3", kind: "execute", rawInput: { shell_id: "bash_3" } };

// shellCommandOf
eq(shellCommandOf({ command: "  ls -la " }), "ls -la", "trimmed string");
eq(shellCommandOf({ cmd: ["git", "status", 3] }), "git status", "argv list");
eq(shellCommandOf({ bash_id: "bash_1" }), null, "no command");
eq(shellCommandOf("ls"), null, "string input");
eq(shellCommandOf(null), null, "null input");

// jobIdOf
eq(jobIdOf(read), "bash_3", "bash_id");
eq(jobIdOf(kill), "bash_3", "shell_id");
eq(jobIdOf(starter), null, "a Bash call names no job");
eq(jobIdOf({ rawInput: { bash_id: "  " } }), null, "blank id");
eq(jobIdOf({}), null, "no input");

// findStarter: by the shell id the agent reported
eq(findStarter("bash_3", [{ t1: starter, t2: read }])?.toolCallId, "t1", "by shell id");
eq(findStarter("bash_9", [{ t1: starter }]), null, "other id");
eq(findStarter("bash_3", [undefined, null, { t2: read }, { t1: starter }])?.toolCallId, "t1", "later part, gaps skipped");

// findStarter: by the text Bash returned, for an agent that sends no job id
const byText: AcpToolCall = {
  toolCallId: "t4",
  rawInput: { command: "sleep 5" },
  content: [{ type: "content", content: { type: "text", text: "Command running in background with ID: bash_7. Read its output with BashOutput." } }],
};
eq(findStarter("bash_7", [{ t4: byText }])?.toolCallId, "t4", "by started text");
// Output that only mentions a job never counts, nor does a call without a command.
const mention: AcpToolCall = {
  toolCallId: "t5",
  rawInput: { bash_id: "bash_7" },
  content: [{ type: "content", content: { type: "text", text: "Command running in background with ID: bash_7." } }],
};
eq(findStarter("bash_7", [{ t5: mention }]), null, "no command, not a starter");

// jobOf
eq(jobOf(read, starter), { id: "bash_3", title: "Watch release build in background", command: "gh run watch 123 --exit-status" }, "from starter");
eq(jobOf(read, null), null, "no starter, no job");
eq(jobOf({ toolCallId: "x", rawInput: { command: "ls" } }, starter), null, "not a job call");
const sent = { id: "bash_3", title: "Run the tests", command: "cargo test" };
eq(jobOf({ ...read, job: sent }, null), sent, "what the agent sent wins, no search needed");
const bare: AcpToolCall = { toolCallId: "t6", title: "`make all`", rawInput: { command: "make all" }, shell: { id: "bash_4", done: false } };
eq(jobOf({ toolCallId: "t7", rawInput: { bash_id: "bash_4" } }, bare), { id: "bash_4", title: "`make all`", command: "make all" }, "no description: the title");

// labelWithJob
const job = { id: "bash_3", title: "Watch release build in background", command: "gh run watch 123" };
eq(labelWithJob("Read output of bash_3", job), "Read output of bash_3: Watch release build in background", "added");
eq(labelWithJob("Read output of bash_3: Watch release build in background", job), "Read output of bash_3: Watch release build in background", "not twice");
eq(labelWithJob("Stop bash_3", { id: "bash_3", title: null, command: "make" }), "Stop bash_3: make", "command when no title");
eq(labelWithJob("Stop bash_3", null), "Stop bash_3", "no job");
eq(labelWithJob("", job), "Watch release build in background", "no title");

// jobArgs
eq(jobArgs(read), ["waits up to 120s for it to end"], "wait");
eq(jobArgs({ rawInput: { bash_id: "b", filter: "error|fail", wait_seconds: 0 } }), ["only lines matching error|fail"], "filter, no wait");
eq(jobArgs(kill), [], "kill has none");
eq(jobArgs({}), [], "no input");

console.log("backgroundJob selftest ok");
