import { useEffect, useRef, useState } from "react";
import type { Terminal } from "@xterm/xterm";
import { api, errorText, type AgentId, type AuthChoice } from "../lib/ipc";
import { useStore } from "../lib/store";
import { TerminalPane } from "../terminal/TerminalPane";
import { Dot } from "../components/Dot";
import { showsSignedIn, SIGNED_IN_GRACE_MS } from "./signInSuccess";

/**
 * The agent wants a sign-in: before it starts a session, or (`again`) mid-session, after it
 * refused a prompt. Offers the methods it advertised. A browser or API-key method goes to ACP
 * `authenticate` and the agent does the rest. A terminal method runs the agent's login command
 * in a terminal here; when that succeeds, Patchbay restarts the agent so it picks up the login.
 */
export function SignInCard({
  sessionId,
  agent,
  cwd,
  message,
  methods,
  again,
}: {
  sessionId: string;
  agent: AgentId;
  cwd: string;
  message: string;
  methods: AuthChoice[];
  again: boolean;
}) {
  const [keyFor, setKeyFor] = useState<string | null>(null);
  const [key, setKey] = useState("");
  const [pending, setPending] = useState<AuthChoice | null>(null);
  const [terminal, setTerminal] = useState<AuthChoice | null>(null);
  const [error, setError] = useState<string | null>(null);
  // This terminal's login has ended (by its exit or its success line): act on that once.
  const ended = useRef(false);
  const grace = useRef<number | undefined>(undefined);
  const stopGrace = () => {
    window.clearTimeout(grace.current);
    grace.current = undefined;
  };
  useEffect(() => stopGrace, []);

  const signIn = async (m: AuthChoice, apiKey?: string) => {
    setPending(m);
    setError(null);
    try {
      // Resolves once the agent's session is up, or mid-session once it accepts the sign-in. The
      // card goes away with the sessionReady or authResolved event.
      await api.codeAuthenticate(sessionId, m.id, apiKey);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setPending(null);
    }
  };

  // Stopping the agent ends a sign-in it is waiting on (a browser flow); a fresh one asks again.
  const cancel = () => {
    setPending(null);
    useStore.getState().startAgent(sessionId);
  };

  // The login command ended. Signed in: a fresh agent process reads the new login (and resumes
  // the session); the card goes away as the old one exits.
  const terminalDone = (m: AuthChoice, code: number | null) => {
    stopGrace();
    if (ended.current) return;
    ended.current = true;
    if (code === 0) useStore.getState().startAgent(sessionId);
    else setError(`${m.name}: the sign-in ${code == null ? "didn't start" : `exited with code ${code}`}.`);
  };

  // Claude Code's `/login` stays in its TUI after signing in, so its exit may never come. The
  // success line stands in for it, after a moment for a command that does exit. It is only a cue to
  // restart: the fresh agent checks the login itself, and asks again if there is none.
  const terminalOutput = (m: AuthChoice, term: Terminal) => {
    if (ended.current || grace.current !== undefined || !showsSignedIn(term)) return;
    grace.current = window.setTimeout(() => terminalDone(m, 0), SIGNED_IN_GRACE_MS);
  };

  const keyMethod = methods.find((m) => m.id === keyFor);
  return (
    <section
      aria-label="Sign-in required"
      className="flex flex-col gap-3 rounded-xl border border-accent/45 bg-accent/[0.06] p-3.5"
    >
      <div className="flex items-center gap-2">
        <Dot className="signal-pulse text-accent" />
        <span className="text-xs font-medium text-accent-ink">
          {again ? "Sign in to continue" : "Sign in to start the agent"}
        </span>
      </div>
      <div className="text-sm text-muted">{message}</div>
      {terminal ? (
        <div className="flex flex-col gap-2">
          <div className="h-56 overflow-hidden rounded-lg border border-border">
            <TerminalPane
              id={sessionId}
              cwd={cwd}
              visible
              authMethod={terminal.id}
              onExit={(code) => terminalDone(terminal, code)}
              onOutput={agent === "claude-code" ? (term) => terminalOutput(terminal, term) : undefined}
            />
          </div>
          <div className="flex flex-wrap items-center gap-3 text-sm">
            <span className="min-w-0 flex-1 text-muted">
              Finish signing in ({terminal.name}) in the terminal. When it's done, Patchbay restarts the agent
              {again ? " and you can resend your message" : ""}.
            </span>
            <button
              className="h-[34px] rounded-lg border border-border bg-panel px-3 text-xs text-fg hover:bg-panel-2"
              onClick={() => {
                stopGrace();
                setTerminal(null);
                setError(null);
              }}
            >
              Back
            </button>
          </div>
        </div>
      ) : pending ? (
        <div className="flex flex-wrap items-center gap-3 text-sm">
          <Dot size={6} className="signal-pulse text-live" />
          <span className="min-w-0 flex-1">
            Signing in ({pending.name})…{" "}
            <span className="text-muted">If a browser window opened, finish signing in there.</span>
          </span>
          <button
            className="h-[34px] rounded-lg border border-border bg-panel px-3 text-xs text-fg hover:bg-panel-2"
            onClick={cancel}
          >
            Cancel
          </button>
        </div>
      ) : keyMethod ? (
        <form
          className="flex flex-wrap items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            if (key.trim()) signIn(keyMethod, key.trim());
          }}
        >
          <input
            type="password"
            autoFocus
            autoComplete="off"
            spellCheck={false}
            aria-label={keyMethod.name}
            placeholder={keyMethod.name}
            className="h-[34px] min-w-0 flex-1 rounded-lg border border-border bg-bg px-3 font-mono text-[13px] text-fg outline-none focus:border-accent"
            value={key}
            onChange={(e) => setKey(e.target.value)}
          />
          <button
            type="submit"
            disabled={!key.trim()}
            className="h-[34px] rounded-lg bg-accent px-3.5 text-xs font-semibold text-accent-fg hover:brightness-105 disabled:opacity-50"
          >
            Sign in
          </button>
          <button
            type="button"
            className="h-[34px] rounded-lg px-3 text-xs text-muted hover:bg-panel-2"
            onClick={() => {
              setKeyFor(null);
              setKey("");
            }}
          >
            Back
          </button>
          <div className="basis-full text-xs text-faint">Goes to the agent. Patchbay doesn't store it.</div>
        </form>
      ) : (
        <div className="flex flex-wrap items-center gap-2">
          {methods.map((m, i) => (
            <button
              key={m.id}
              title={m.description ?? undefined}
              className={`h-[34px] rounded-lg px-3.5 text-xs ${
                i === 0
                  ? "bg-accent font-semibold text-accent-fg hover:brightness-105"
                  : "border border-border bg-panel text-fg hover:bg-panel-2"
              }`}
              onClick={() => {
                setError(null);
                if (m.terminal) {
                  ended.current = false;
                  setTerminal(m);
                }
                else if (m.apiKey) setKeyFor(m.id);
                else signIn(m);
              }}
            >
              {m.name}
            </button>
          ))}
        </div>
      )}
      {error && <div className="text-xs text-danger">{error}</div>}
    </section>
  );
}
