import type { AcpToolCall } from "./ipc";

type TerminalMeta = {
  terminal_info?: { terminal_id?: string };
  terminal_output?: { data?: string };
  terminal_output_delta?: { data?: string };
  terminal_exit?: { exit_code?: number | null };
  /** Patchbay's own agent: a call started a background job; `done` when it ended. */
  background_shell?: { id?: string; done?: boolean; exit_code?: number | null };
  /** Patchbay's own agent: the background job a BashOutput or KillShell call is about. */
  background_job?: { id?: unknown; title?: unknown; command?: unknown };
  /** Patchbay's own agent: when the tool started, how long it ran and how long it waited for approval. */
  timing?: { start_ms?: unknown; run_ms?: unknown; wait_ms?: unknown } | null;
  /** Teams worker-git permission enrich (C2). */
  patchbay?: { workerGitPrompt?: boolean; command?: string; cwd?: string };
};

/** Drop agent-supplied Patchbay-reserved display fields (S2 defence in depth). Host enrich lives
 * only on the permission request `_meta.patchbay`, never on live tool-call updates. */
function stripAgentPatchbayFields(tc: AcpToolCall): AcpToolCall {
  const out = { ...tc } as AcpToolCall & Record<string, unknown>;
  delete out.patchbayCommand;
  delete out.patchbayCwd;
  delete out.workerGitPrompt;
  const meta = (out as { _meta?: TerminalMeta | null })._meta;
  if (meta && "patchbay" in meta) {
    const { patchbay: _drop, ...rest } = meta as TerminalMeta & { patchbay?: unknown };
    (out as { _meta?: TerminalMeta | null })._meta = Object.keys(rest).length ? rest : null;
  }
  return out;
}

/** `v` when it is a usable count of milliseconds. The agent sends it, so it is not trusted. */
const msOf = (v: unknown): number | null => (typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : null);

/** What is known about a call with an update's fields put over it. */
export function mergeToolCall(prev: AcpToolCall | undefined, upd: AcpToolCall): AcpToolCall {
  const cleaned = stripAgentPatchbayFields(upd);
  const out: AcpToolCall = stripAgentPatchbayFields({ ...(prev ?? { toolCallId: cleaned.toolCallId }) });
  for (const [k, v] of Object.entries(cleaned)) {
    if (k === "sessionUpdate" || k === "_meta" || v === undefined || v === null) continue;
    // Never re-admit agent patchbay* display fields from an update (S2).
    if (k === "patchbayCommand" || k === "patchbayCwd" || k === "workerGitPrompt") continue;
    // Set below, from checked numbers only.
    if (k === "timing" || k === "runningSince") continue;
    (out as unknown as Record<string, unknown>)[k] = v;
  }
  // The terminal channel (`terminal_output` client capability, see acp.rs): output arrives in
  // chunks, the exit separately; a call that completed with its terminal still open was
  // backgrounded and runs on until its exit arrives.
  const meta = (cleaned as { _meta?: TerminalMeta | null })._meta;
  if (meta) {
    if (meta.terminal_info) out.terminal = true;
    const chunk = meta.terminal_output?.data ?? meta.terminal_output_delta?.data;
    if (chunk) out.terminalOutput = (out.terminalOutput ?? "") + chunk;
    if (meta.terminal_exit) {
      out.terminalExit = { exitCode: meta.terminal_exit.exit_code ?? null };
      out.background = false;
    }
    const job = meta.background_shell;
    if (job?.id) {
      // The job can end before the call's own update lands: once done, it stays done.
      const done = !!job.done || (out.shell?.id === job.id && out.shell.done);
      out.shell = { id: job.id, done, exitCode: job.exit_code ?? out.shell?.exitCode };
      out.background = !done;
    }
    const about = meta.background_job;
    if (typeof about?.id === "string" && about.id) {
      out.job = {
        id: about.id,
        title: typeof about.title === "string" && about.title ? about.title : null,
        command: typeof about.command === "string" && about.command ? about.command : null,
      };
    }
    const startMs = msOf(meta.timing?.start_ms);
    const runMs = msOf(meta.timing?.run_ms);
    if (startMs != null && runMs != null) out.timing = { startMs, runMs, waitMs: msOf(meta.timing?.wait_ms) ?? 0 };
    // Counted on this computer's clock: the host's may differ.
    else if (startMs != null && out.status === "in_progress") out.runningSince ??= Date.now();
    // Do not copy meta.patchbay into display fields — host enrich is request-only (S2).
  }
  if (out.terminal && !out.terminalExit && out.status === "completed") out.background = true;
  return out;
}
