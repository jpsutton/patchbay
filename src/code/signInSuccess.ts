import type { Terminal } from "@xterm/xterm";

/** How long a login command that reported success has to exit by itself before Patchbay moves on. */
export const SIGNED_IN_GRACE_MS = 1500;

/**
 * Claude Code's success line, alone or after its dialog's border. `claude auth login` prints it and
 * exits; `/login` in its TUI prints it and waits there. Anchored, so the same words typed at a
 * prompt or quoted inside a sentence don't count.
 */
const SIGNED_IN = /^[\s│⎿]*Login successful(?:\.|[\s│]*$)/;

/**
 * Whether the terminal shows Claude Code's sign-in success line. Reads the screen, not the output
 * bytes: a TUI splits the line across writes and moves the cursor where a space would be.
 */
export function showsSignedIn(term: Pick<Terminal, "buffer" | "rows">): boolean {
  const buf = term.buffer.active;
  for (let y = 0; y < term.rows; y++) {
    if (SIGNED_IN.test(buf.getLine(buf.baseY + y)?.translateToString(true) ?? "")) return true;
  }
  return false;
}
