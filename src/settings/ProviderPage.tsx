import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  api,
  errorText,
  type AuthMode,
  type ChatGptStatus,
  type DiscoveredModel,
  type Provider,
  type ProviderExtraNames,
  type ProviderKind,
  type ProviderSignIn,
} from "../lib/ipc";
import { canSaveExtras, extraEntries, extrasDirty, type ExtraRow, type ExtrasLoad } from "../lib/providerExtras";
import { openExternal } from "../lib/external";
import { useStore } from "../lib/store";
import { TerminalPane } from "../terminal/TerminalPane";
import { CHATGPT_BADGE, CHATGPT_SCOPE, CHATGPT_USAGE_URL, chatgptSignInLabel, chatgptStateText } from "./chatgptLogin";

/** Where Grok Build's own sign-in is served from; a Grok login provider points here. */
const GROK_PROXY_URL = "https://cli-chat-proxy.grok.com/v1";
const ANTIGRAVITY_URL = "https://daily-cloudcode-pa.googleapis.com";
const OPENAI_URL = "https://api.openai.com/v1";

/** The subscription logins each API type can use (more than one for some). */
const LOGIN_MODES: Partial<Record<ProviderKind, AuthMode[]>> = {
  anthropic: ["claude_login", "anthropic_profile"],
  openai_responses: ["grok_login", "chatgpt_login"],
  gemini: ["antigravity_login"],
};

const PRESETS: { label: string; kind: ProviderKind; baseUrl: string; authMode?: AuthMode }[] = [
  { label: "OpenAI", kind: "openai_chat", baseUrl: "https://api.openai.com/v1" },
  { label: "Anthropic", kind: "anthropic", baseUrl: "https://api.anthropic.com/v1" },
  {
    label: "Anthropic (Console sign-in)",
    kind: "anthropic",
    baseUrl: "https://api.anthropic.com/v1",
    authMode: "anthropic_profile",
  },
  { label: "Grok (subscription)", kind: "openai_responses", baseUrl: GROK_PROXY_URL, authMode: "grok_login" },
  { label: "Antigravity (subscription)", kind: "gemini", baseUrl: ANTIGRAVITY_URL, authMode: "antigravity_login" },
  { label: "Google Gemini", kind: "gemini", baseUrl: "https://generativelanguage.googleapis.com/v1beta" },
  { label: "OpenRouter", kind: "openai_chat", baseUrl: "https://openrouter.ai/api/v1" },
  { label: "Ollama (local)", kind: "openai_chat", baseUrl: "http://localhost:11434/v1" },
  { label: "LM Studio (local)", kind: "openai_chat", baseUrl: "http://localhost:1234/v1" },
];

const KIND_LABEL: Record<ProviderKind, string> = {
  openai_chat: "OpenAI-compatible · Chat Completions",
  openai_responses: "OpenAI · Responses API",
  anthropic: "Anthropic-compatible · Messages",
  gemini: "Google · Gemini API",
};

export const input =
  "w-full rounded-md border border-border bg-bg px-2 py-1.5 text-sm outline-none focus:border-accent";

export function Field({
  label,
  hint,
  wide,
  className,
  children,
}: {
  label: string;
  hint?: ReactNode;
  wide?: boolean;
  className?: string;
  children: ReactNode;
}) {
  return (
    <label className={`flex flex-col gap-1 text-xs text-muted ${wide ? "col-span-2" : ""} ${className ?? ""}`}>
      {label}
      {children}
      {hint && <span className="text-[12px] text-muted/80">{hint}</span>}
    </label>
  );
}

/** Tell the page whether an editor has unsaved edits, and that it has none once the editor goes away. */
function useReportDirty(dirty: boolean, onDirty?: (dirty: boolean) => void) {
  useEffect(() => {
    onDirty?.(dirty);
    return () => onDirty?.(false);
  }, [dirty, onDirty]);
}

type Leave = (go: () => void) => Promise<void>;

/** Sign-in, status, sign-out and the plan's scope for a ChatGPT subscription provider. */
function ChatGptLoginSection({ provider, onSaved, leave, setFormBusy }: {
  provider: Provider | null;
  onSaved: (p: Provider) => Promise<void>;
  leave: Leave;
  setFormBusy: (busy: boolean) => void;
}) {
  const [status, setStatus] = useState<ChatGptStatus | null>(null);
  const [waiting, setWaiting] = useState(false);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const setToast = useStore((s) => s.setToast);
  const id = provider?.id;

  useEffect(() => {
    let live = true;
    setStatus(null);
    setNote("");
    setWaiting(false);
    if (id) {
      api.chatgptStatus(id).then(
        (s) => live && setStatus(s),
        (e) => live && setNote(errorText(e)),
      );
    }
    return () => {
      live = false;
    };
  }, [id]);

  if (!provider) {
    return <p className="text-xs text-muted">Save this provider, then sign in to ChatGPT.</p>;
  }
  const refresh = async () => setStatus(await api.chatgptStatus(provider.id));
  const signIn = async () => {
    setBusy(true);
    setNote("");
    try {
      setStatus(await api.chatgptSignInBegin(provider.id));
      setWaiting(true);
      setStatus(await api.chatgptSignInWait(provider.id));
    } catch (e) {
      setNote(errorText(e));
    } finally {
      setWaiting(false);
      setBusy(false);
    }
  };
  const signOut = async () => {
    try {
      setToast(await api.chatgptSignOut(provider.id));
      await refresh();
    } catch (e) {
      setNote(errorText(e));
    }
  };
  const otherAccount = async () => {
    setFormBusy(true);
    try {
      await onSaved(await api.chatgptUseOtherAccount(provider.id));
    } catch (e) {
      setNote(errorText(e));
    } finally {
      setFormBusy(false);
    }
  };
  const button = "rounded-md border border-border px-3 py-1.5 text-xs hover:border-accent disabled:opacity-50";
  return (
    <div className="flex flex-col gap-2 rounded-md border border-border p-3">
      <div className="flex items-center gap-2 text-xs">
        <span className="rounded-full border border-border px-2 py-0.5 font-medium">{CHATGPT_BADGE}</span>
        <span className="text-muted">{chatgptStateText(status, !!note)}</span>
      </div>
      <p className="text-xs text-muted">{CHATGPT_SCOPE}</p>
      {waiting && <p className="text-xs text-muted">Waiting for the browser sign-in. Cancel to stop.</p>}
      <div className="flex flex-wrap gap-2">
        {waiting ? (
          <button className={button} onClick={() => api.chatgptSignInCancel()}>
            Cancel
          </button>
        ) : (
          <button className={button} disabled={busy} onClick={signIn}>
            {chatgptSignInLabel(status)}
          </button>
        )}
        <button className={button} onClick={signOut}>
          Sign out
        </button>
        <button className={button} onClick={() => leave(otherAccount)}>
          Use a different ChatGPT account
        </button>
        <button className={button} onClick={() => openExternal(CHATGPT_USAGE_URL)}>
          Manage usage
        </button>
      </div>
      {note && <p className="text-xs text-danger">{note}</p>}
    </div>
  );
}

function ProviderEditor({
  provider,
  onSaved,
  leave,
  onDirty,
}: {
  provider: Provider | null;
  onSaved: (p: Provider) => Promise<void>;
  leave: Leave;
  /** Whether the form differs from what is stored. */
  onDirty?: (dirty: boolean) => void;
}) {
  const [name, setName] = useState(provider?.name ?? "");
  const [kind, setKind] = useState<ProviderKind>(provider?.kind ?? "openai_chat");
  const [baseUrl, setBaseUrl] = useState(provider?.baseUrl ?? "");
  const [key, setKey] = useState("");
  const [authMode, setAuthMode] = useState<AuthMode>(provider?.authMode ?? "api_key");
  const [claudeDir, setClaudeDir] = useState(provider?.claudeConfigDir ?? "");
  const [grokHome, setGrokHome] = useState(provider?.grokHome ?? "");
  const [geminiHome, setGeminiHome] = useState(provider?.geminiHome ?? "");
  const [anthropicDir, setAnthropicDir] = useState(provider?.anthropicConfigDir ?? "");
  const [anthropicProfile, setAnthropicProfile] = useState(provider?.anthropicProfile ?? "");
  const [busy, setBusy] = useState(false);
  // The stored provider the form shows (null: a new provider), which is what an edit differs from.
  const [saved, setSaved] = useState(provider);
  const [previousProvider, setPreviousProvider] = useState(provider);
  const setToast = useStore((s) => s.setToast);
  const useClaudeLogin = kind === "anthropic" && authMode === "claude_login";
  const useGrokLogin = kind === "openai_responses" && authMode === "grok_login";
  const useChatgptLogin = kind === "openai_responses" && authMode === "chatgpt_login";
  const useAntigravityLogin = kind === "gemini" && authMode === "antigravity_login";
  const useAnthropicProfile = kind === "anthropic" && authMode === "anthropic_profile";
  const useLogin = useClaudeLogin || useGrokLogin || useChatgptLogin || useAntigravityLogin || useAnthropicProfile;
  // The sign-in can run once the provider is saved with this sign-in (it runs with the stored settings).
  const savedSignIn =
    provider && provider.authMode === authMode && (useClaudeLogin || useAnthropicProfile) ? provider : null;

  /** Show a stored provider in the form (null: the empty form for a new one). */
  const fill = (p: Provider | null, keepKey = false) => {
    setName(p?.name ?? "");
    setKind(p?.kind ?? "openai_chat");
    setBaseUrl(p?.baseUrl ?? "");
    setAuthMode(p?.authMode ?? "api_key");
    setClaudeDir(p?.claudeConfigDir ?? "");
    setGrokHome(p?.grokHome ?? "");
    setGeminiHome(p?.geminiHome ?? "");
    setAnthropicDir(p?.anthropicConfigDir ?? "");
    setAnthropicProfile(p?.anthropicProfile ?? "");
    if (!keepKey) setKey("");
  };

  /**
   * The stored provider changed and it is the same one: a field the user has not edited (the form still
   * shows its old stored value) takes the new stored value, an edited field keeps its edit, and a typed
   * key stays.
   */
  const refill = (was: Provider, now: Provider) => {
    const take = <T,>(value: T, old: T, stored: T, set: (v: T) => void) => {
      if (value === old) set(stored);
    };
    take(name, was.name, now.name, setName);
    take(kind, was.kind, now.kind, setKind);
    take(baseUrl, was.baseUrl, now.baseUrl, setBaseUrl);
    take(authMode, was.authMode, now.authMode, setAuthMode);
    take(claudeDir, was.claudeConfigDir ?? "", now.claudeConfigDir ?? "", setClaudeDir);
    take(grokHome, was.grokHome ?? "", now.grokHome ?? "", setGrokHome);
    take(geminiHome, was.geminiHome ?? "", now.geminiHome ?? "", setGeminiHome);
    take(anthropicDir, was.anthropicConfigDir ?? "", now.anthropicConfigDir ?? "", setAnthropicDir);
    take(anthropicProfile, was.anthropicProfile ?? "", now.anthropicProfile ?? "", setAnthropicProfile);
  };

  /** A save that worked: the backend trims what it stores, so the form shows that and reads as saved. */
  const showSaved = (p: Provider, keepKey: boolean) => {
    fill(p, keepKey);
    setSaved(p);
    onSaved(p);
  };

  // Any field that differs from the stored provider, or a typed key.
  const dirty =
    key !== "" ||
    name !== (saved?.name ?? "") ||
    kind !== (saved?.kind ?? "openai_chat") ||
    baseUrl !== (saved?.baseUrl ?? "") ||
    authMode !== (saved?.authMode ?? "api_key") ||
    claudeDir !== (saved?.claudeConfigDir ?? "") ||
    grokHome !== (saved?.grokHome ?? "") ||
    geminiHome !== (saved?.geminiHome ?? "") ||
    anthropicDir !== (saved?.anthropicConfigDir ?? "") ||
    anthropicProfile !== (saved?.anthropicProfile ?? "");
  // A catalog refresh updates the stored provider the form shows: another provider fills the form, and
  // the same one keeps its edits.
  if (provider !== previousProvider) {
    setPreviousProvider(provider);
    if (provider && saved && provider.id === saved.id) refill(saved, provider);
    else fill(provider);
    setSaved(provider);
  }
  useReportDirty(dirty, onDirty);

  const save = async (removeKey = false) => {
    setBusy(true);
    try {
      const p = await api.saveProvider({
        id: provider?.id,
        name,
        kind,
        baseUrl,
        authMode: useLogin ? authMode : "api_key",
        claudeConfigDir: useClaudeLogin ? claudeDir : undefined,
        grokHome: useGrokLogin ? grokHome : undefined,
        geminiHome: useAntigravityLogin ? geminiHome : undefined,
        anthropicConfigDir: useAnthropicProfile ? anthropicDir : undefined,
        anthropicProfile: useAnthropicProfile ? anthropicProfile : undefined,
        apiKey: useLogin || removeKey ? "" : key || undefined,
      });
      showSaved(p, removeKey);
    } catch (e) {
      setToast(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <fieldset disabled={busy} className="flex min-w-0 flex-col gap-3">
      {!provider && (
        <div className="flex flex-wrap gap-2">
          {PRESETS.map((p) => (
            <button
              key={p.label}
              className="rounded-md border border-border px-2 py-1 text-xs hover:border-accent"
              onClick={() => {
                setName(p.label);
                setKind(p.kind);
                setBaseUrl(p.baseUrl);
                setAuthMode(p.authMode ?? "api_key");
              }}
            >
              {p.label}
            </button>
          ))}
        </div>
      )}
      <label className="flex flex-col gap-1 text-xs text-muted">
        Name
        <input className={input} value={name} onChange={(e) => setName(e.target.value)} placeholder="My provider" />
      </label>
      <label className="flex flex-col gap-1 text-xs text-muted">
        API type
        <select
          className={input}
          value={kind}
          onChange={(e) => {
            const next = e.target.value as ProviderKind;
            setKind(next);
            if (!LOGIN_MODES[next]?.includes(authMode)) setAuthMode("api_key");
          }}
        >
          {(Object.keys(KIND_LABEL) as ProviderKind[]).map((k) => (
            <option key={k} value={k}>
              {KIND_LABEL[k]}
            </option>
          ))}
        </select>
      </label>
      <label className="flex flex-col gap-1 text-xs text-muted">
        Base URL (with its version path, e.g. /v1)
        <input
          className={`${input} font-mono`}
          value={baseUrl}
          onChange={(e) => setBaseUrl(e.target.value)}
          placeholder="https://api.example.com/v1"
        />
      </label>
      {kind === "anthropic" && (
        <label className="flex items-start gap-2 text-xs text-muted">
          <input
            type="checkbox"
            className="mt-0.5"
            checked={useClaudeLogin}
            onChange={(e) => setAuthMode(e.target.checked ? "claude_login" : "api_key")}
          />
          <span>
            Use Claude Code login (subscription)
            <span className="mt-0.5 block text-muted">
              Reuses the login from claude on this machine. Uses your Max/Pro usage, not an API key.
            </span>
          </span>
        </label>
      )}
      {kind === "anthropic" && (
        <label className="flex items-start gap-2 text-xs text-muted">
          <input
            type="checkbox"
            className="mt-0.5"
            checked={useAnthropicProfile}
            onChange={(e) => setAuthMode(e.target.checked ? "anthropic_profile" : "api_key")}
          />
          <span>
            Use Anthropic Console sign-in (ant profile)
            <span className="mt-0.5 block text-muted">
              Signs in to one Console workspace with a short-lived token that renews itself, instead of an API key.
              For workspaces that allow no keys, such as a Cyber Verification Program grant. Billed to the Console
              organization.
            </span>
          </span>
        </label>
      )}
      {kind === "openai_responses" && (
        <>
          <label className="flex items-start gap-2 text-xs text-muted">
            <input
              type="checkbox"
              className="mt-0.5"
              checked={useGrokLogin}
              onChange={(e) => {
                setAuthMode(e.target.checked ? "grok_login" : "api_key");
                if (e.target.checked && !baseUrl.trim()) setBaseUrl(GROK_PROXY_URL);
              }}
            />
            <span>
              Use Grok login (subscription)
              <span className="mt-0.5 block text-muted">
                Reuses the login from grok on this machine. Uses your SuperGrok, X Premium or Grok Team usage, not
                an API key. Use Grok's own base URL, {GROK_PROXY_URL}.
              </span>
            </span>
          </label>
          <label className="flex items-start gap-2 text-xs text-muted">
            <input
              type="checkbox"
              className="mt-0.5"
              checked={useChatgptLogin}
              onChange={(e) => {
                setAuthMode(e.target.checked ? "chatgpt_login" : "api_key");
                if (e.target.checked && !baseUrl.trim()) setBaseUrl(OPENAI_URL);
              }}
            />
            <span>
              Use ChatGPT subscription
              <span className="mt-0.5 block text-muted">
                Signs in to your ChatGPT plan for Patchbay's own agent, not an API key. Use {OPENAI_URL}.
              </span>
            </span>
          </label>
        </>
      )}
      {kind === "gemini" && (
        <label className="flex items-start gap-2 text-xs text-muted">
          <input
            type="checkbox"
            className="mt-0.5"
            checked={useAntigravityLogin}
            onChange={(e) => {
              setAuthMode(e.target.checked ? "antigravity_login" : "api_key");
              if (e.target.checked) setBaseUrl(ANTIGRAVITY_URL);
            }}
          />
          <span>
            Use Antigravity login (subscription)
            <span className="mt-0.5 block text-muted">
              Reuses the login from agy or Antigravity IDE on this machine. Uses your Antigravity / Google AI plan
              quota, not a Gemini API key. Use {ANTIGRAVITY_URL}.
            </span>
          </span>
        </label>
      )}
      {useGrokLogin && (
        <>
          <label className="flex flex-col gap-1 text-xs text-muted">
            Grok home
            <input
              className={`${input} font-mono`}
              value={grokHome}
              onChange={(e) => setGrokHome(e.target.value)}
              placeholder="$GROK_HOME, else ~/.grok (default)"
            />
            <span>
              To use another Grok account, enter the GROK_HOME you signed in to it with, e.g. ~/.grok-team. Add one
              provider per account. Sign in with <code>grok login</code> (<code>grok login --device-auth</code> on a
              server).
            </span>
          </label>
          <p className="text-xs text-ok">Signed in via grok on this machine — no API key stored.</p>
        </>
      )}
      {useChatgptLogin && <ChatGptLoginSection provider={provider} onSaved={onSaved} leave={leave} setFormBusy={setBusy} />}
      {useAntigravityLogin ? (
        <>
          <label className="flex flex-col gap-1 text-xs text-muted">
            Gemini home
            <input
              className={`${input} font-mono`}
              value={geminiHome}
              onChange={(e) => setGeminiHome(e.target.value)}
              placeholder="$GEMINI_HOME, else ~/.gemini (default)"
            />
            <span>To use another Google account, enter the Gemini home it uses. Add one provider per account.</span>
          </label>
          <p className="text-xs text-ok">Signed in via Antigravity on this machine — no API key stored.</p>
        </>
      ) : useAnthropicProfile ? (
        <>
          <label className="flex flex-col gap-1 text-xs text-muted">
            Anthropic config directory
            <input
              className={`${input} font-mono`}
              value={anthropicDir}
              onChange={(e) => setAnthropicDir(e.target.value)}
              placeholder="empty: the ant CLI's default directory"
            />
            <span>
              Optional. An absolute path (no ~ and no ..), passed to ant as ANTHROPIC_CONFIG_DIR. Stays on this computer.
            </span>
          </label>
          <label className="flex flex-col gap-1 text-xs text-muted">
            ant profile
            <input
              className={`${input} font-mono`}
              value={anthropicProfile}
              onChange={(e) => setAnthropicProfile(e.target.value)}
              placeholder="defense"
            />
            <span>
              Required: the profile you signed in under, one per workspace (`ant auth login --profile NAME`). Only
              https://api.anthropic.com is used with it.
            </span>
          </label>
          {savedSignIn ? (
            <SignInPanel provider={savedSignIn} tool="ant auth login" />
          ) : (
            <p className="text-xs text-muted">Save the provider, then sign in here (needs the ant CLI).</p>
          )}
        </>
      ) : useGrokLogin || useChatgptLogin ? null : useClaudeLogin ? (
        <>
          <label className="flex flex-col gap-1 text-xs text-muted">
            Claude config directory
            <input
              className={`${input} font-mono`}
              value={claudeDir}
              onChange={(e) => setClaudeDir(e.target.value)}
              placeholder="~/.claude (default)"
            />
            <span>
              To use another Claude account, enter the CLAUDE_CONFIG_DIR you signed in to it with, e.g.
              ~/.claude-team. Add one provider per account.
            </span>
            <span>
              With no directory, a CLAUDE_CODE_OAUTH_TOKEN (from <code>claude setup-token</code>) in Patchbay's
              environment is used instead of the login. It is never renewed.
            </span>
          </label>
          {savedSignIn ? (
            <SignInPanel provider={savedSignIn} tool="claude auth login" />
          ) : (
            <p className="text-xs text-ok">Signed in via Claude Code on this machine — no API key stored.</p>
          )}
        </>
      ) : (
        <label className="flex flex-col gap-1 text-xs text-muted">
          API key {provider?.hasKey && <span className="text-ok">(stored — leave blank to keep)</span>}
          <input
            className={`${input} font-mono`}
            type="password"
            value={key}
            onChange={(e) => setKey(e.target.value)}
            placeholder={provider?.hasKey ? "••••••••" : "optional for local servers"}
            autoComplete="off"
          />
        </label>
      )}
      <div className="flex items-center gap-2">
        <button
          className="rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-accent-fg disabled:opacity-50"
          disabled={busy || !name.trim() || !baseUrl.trim() || (useAnthropicProfile && !anthropicProfile.trim())}
          onClick={() => save()}
        >
          {provider ? "Save provider" : "Add provider"}
        </button>
        {provider?.hasKey && !useLogin && (
          <button
            className="rounded-md px-3 py-1.5 text-xs text-muted hover:text-danger"
            onClick={() => save(true)}
          >
            Remove key
          </button>
        )}
        {dirty && <span className="text-xs text-muted">Unsaved changes</span>}
      </div>
    </fieldset>
  );
}

/**
 * A sign-in provider's login on this computer, and a button that runs its sign-in (`claude auth login`, or
 * `ant auth login` for an Anthropic profile) in a terminal here, then reads back what it wrote.
 */
function SignInPanel({ provider, tool }: { provider: Provider; tool: string }) {
  const [status, setStatus] = useState<ProviderSignIn | null>(null);
  const [terminal, setTerminal] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  // Settings the stored provider runs with: a change means its sign-in is another one.
  const settings = `${provider.id}|${provider.claudeConfigDir ?? ""}|${provider.anthropicConfigDir ?? ""}|${provider.anthropicProfile ?? ""}`;
  const refresh = () =>
    api
      .providerSignInStatus(provider.id)
      .then(setStatus)
      .catch((e) => setStatus({ signedIn: false, error: errorText(e) }));
  useEffect(() => {
    setStatus(null);
    setTerminal(false);
    setNote(null);
    refresh();
  }, [settings]);

  // A Claude login shows its account; an Anthropic profile shows only its profile and workspace names.
  const who = status?.accountEmail;
  const where = status?.workspaceName;
  return (
    <div className="flex flex-col gap-2 rounded-md border border-border p-2 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <span className={`min-w-0 flex-1 ${status?.signedIn ? "text-ok" : "text-muted"}`}>
          {status == null
            ? "Checking the sign-in…"
            : status.signedIn
              ? [
                  "Signed in",
                  who && `as ${who}`,
                  where && `· workspace ${where}`,
                  status.profile && `· profile ${status.profile}`,
                ]
                  .filter(Boolean)
                  .join(" ")
              : "Not signed in on this computer."}
        </span>
        {!terminal && (
          <button
            className="rounded-md border border-border px-2 py-1 hover:border-accent"
            onClick={() => {
              setNote(null);
              setTerminal(true);
            }}
          >
            {status?.signedIn ? "Sign in again" : "Sign in"}
          </button>
        )}
      </div>
      {status && !status.signedIn && status.error && <div className="text-muted">{status.error}</div>}
      {terminal && (
        <>
          <div className="h-56 overflow-hidden rounded-md border border-border">
            <TerminalPane
              id={provider.id}
              cwd=""
              visible
              loginProvider={provider.id}
              onExit={(code) => {
                setNote(
                  code === 0
                    ? null
                    : `The sign-in ${code == null ? "didn't start" : `exited with code ${code}`}.`,
                );
                if (code === 0) setTerminal(false);
                refresh();
              }}
            />
          </div>
          <div className="flex items-center gap-2">
            <span className="min-w-0 flex-1 text-muted">
              Finish signing in ({tool}) in the terminal: it opens your browser, or prints a link and asks for the code.
            </span>
            <button className="rounded-md px-2 py-1 text-muted hover:text-fg" onClick={() => setTerminal(false)}>
              Close
            </button>
          </div>
        </>
      )}
      {note && <div className="text-danger">{note}</div>}
    </div>
  );
}

/** Extra request headers or query parameters. Values are write-only: a stored value is never shown. */
function ExtraList({
  title,
  hint,
  rows,
  onChange,
  addLabel,
}: {
  title: string;
  hint: string;
  rows: ExtraRow[];
  onChange: (rows: ExtraRow[]) => void;
  addLabel: string;
}) {
  const set = (i: number, patch: Partial<ExtraRow>) => onChange(rows.map((r, j) => (j === i ? { ...r, ...patch } : r)));
  return (
    <div className="flex flex-col gap-1.5">
      <div className="text-xs text-muted">{title}</div>
      {rows.map((r, i) => (
        <div key={i} className="flex gap-2">
          <input
            className={`${input} flex-1 font-mono`}
            aria-label={`${title} name ${i + 1}`}
            value={r.name}
            disabled={r.stored}
            onChange={(e) => set(i, { name: e.target.value })}
            placeholder="name"
            autoComplete="off"
          />
          <input
            className={`${input} flex-1 font-mono`}
            aria-label={`${title} value ${i + 1}`}
            type="password"
            value={r.value}
            onChange={(e) => set(i, { value: e.target.value })}
            placeholder={r.stored ? "•••••••• (stored — blank keeps)" : "value"}
            autoComplete="off"
          />
          <button
            className="rounded-md px-2 text-xs text-muted hover:text-danger"
            aria-label={`Remove ${title} ${i + 1}`}
            onClick={() => onChange(rows.filter((_, j) => j !== i))}
          >
            Remove
          </button>
        </div>
      ))}
      <button
        className="self-start rounded-md border border-border px-2 py-1 text-xs hover:border-accent"
        onClick={() => onChange([...rows, { name: "", value: "", stored: false }])}
      >
        {addLabel}
      </button>
      <span className="text-xs text-muted">{hint}</span>
    </div>
  );
}

function ProviderExtras({ provider, onDirty }: { provider: Provider; onDirty?: (dirty: boolean) => void }) {
  const [headers, setHeaders] = useState<ExtraRow[]>([]);
  const [query, setQuery] = useState<ExtraRow[]>([]);
  // The stored names as last loaded; the rows are compared with them.
  const [names, setNames] = useState<ProviderExtraNames>({ headers: [], query: [] });
  const [load, setLoad] = useState<ExtrasLoad>("loading");
  const [busy, setBusy] = useState(false);
  const setToast = useStore((s) => s.setToast);
  // The provider this editor shows now; a save that finishes after a switch must not touch the new one.
  const current = useRef<string | null>(null);
  const show = (n: ProviderExtraNames) => {
    const row = (name: string): ExtraRow => ({ name, value: "", stored: true });
    setHeaders(n.headers.map(row));
    setQuery(n.query.map(row));
    setNames(n);
    setLoad("loaded");
  };
  useEffect(() => {
    let live = true;
    current.current = provider.id;
    setHeaders([]);
    setQuery([]);
    setLoad("loading");
    setBusy(false);
    api.providerExtras(provider.id).then(
      (n) => live && show(n),
      (e) => {
        if (!live) return;
        setLoad("failed");
        setToast(errorText(e));
      },
    );
    return () => {
      live = false;
      current.current = null;
    };
  }, [provider.id]);
  const dirty = extrasDirty(load, names.headers, headers) || extrasDirty(load, names.query, query);
  useReportDirty(dirty, onDirty);
  return (
    <fieldset disabled={busy} className="flex min-w-0 flex-col gap-3">
      <div className="text-sm font-medium">Extra headers and query parameters</div>
      {load === "failed" && (
        <p className="text-xs text-danger">
          The stored names could not be loaded, so saving is off to protect them. Select the provider again to retry.
        </p>
      )}
      <ExtraList
        title="Headers"
        hint="Sent with every request, e.g. api-key for Azure or HTTP-Referer for OpenRouter."
        rows={headers}
        onChange={setHeaders}
        addLabel="Add header"
      />
      <ExtraList
        title="Query parameters"
        hint="Added to the request URL, e.g. api-version. Put them here, not in the base URL."
        rows={query}
        onChange={setQuery}
        addLabel="Add query parameter"
      />
      <p className="text-xs text-muted">
        A row with a blank value keeps its stored value. Removing every row and saving clears them all.
      </p>
      <div className="flex items-center gap-2">
        <button
          className="rounded-md border border-border px-3 py-1.5 text-xs hover:border-accent disabled:opacity-50"
          disabled={!canSaveExtras(load, busy)}
          onClick={async () => {
            const id = provider.id;
            setBusy(true);
            try {
              const stored = await api.setProviderExtras(id, extraEntries(headers), extraEntries(query));
              if (current.current !== id) return;
              show(stored);
              setToast("Headers and parameters saved");
            } catch (e) {
              if (current.current === id) setToast(errorText(e));
            } finally {
              if (current.current === id) setBusy(false);
            }
          }}
        >
          Save headers and parameters
        </button>
        {dirty && <span className="text-xs text-muted">Unsaved changes</span>}
      </div>
      <p className="text-xs text-muted">
        Values are stored in the OS keychain only, never in the database, and are not synced to other devices.
        Without a keychain they cannot be saved.
      </p>
    </fieldset>
  );
}

/** Fetch the provider's model list, or add a model by id. */
function AddModels({ provider, onAdded }: { provider: Provider; onAdded: (modelRef: string) => void }) {
  const models = useStore((s) => s.models).filter((m) => m.providerId === provider.id);
  const refreshCatalog = useStore((s) => s.refreshCatalog);
  const defaultModelRef = useStore((s) => s.defaultModelRef);
  const setDefaultModel = useStore((s) => s.setDefaultModel);
  const setToast = useStore((s) => s.setToast);
  const [found, setFound] = useState<DiscoveredModel[] | null>(null);
  const [filter, setFilter] = useState("");
  const [manual, setManual] = useState("");
  const [loading, setLoading] = useState(false);

  useEffect(() => {
    setFound(null);
    setFilter("");
  }, [provider.id]);

  const add = async (modelId: string, displayName?: string, contextWindow?: number | null, open = false) => {
    try {
      const m = await api.saveModel({ providerId: provider.id, modelId, displayName, contextWindow });
      await refreshCatalog();
      if (!defaultModelRef) await setDefaultModel(m.id);
      if (open) onAdded(m.id);
    } catch (e) {
      setToast(errorText(e));
    }
  };

  const have = new Set(models.map((m) => m.modelId));
  const shown = (found ?? []).filter((m) => m.id.toLowerCase().includes(filter.toLowerCase()));

  return (
    <div className="flex flex-col gap-3">
      <div className="text-sm font-medium">Add models</div>
      <div className="flex gap-2">
        <button
          className="rounded-md border border-border px-3 py-1.5 text-xs hover:border-accent disabled:opacity-50"
          disabled={loading}
          onClick={async () => {
            setLoading(true);
            try {
              setFound(await (provider.authMode === "chatgpt_login" ? api.chatgptDiscoverModels(provider.id) : api.discoverModels(provider.id)));
            } catch (e) {
              setToast(errorText(e));
            } finally {
              setLoading(false);
            }
          }}
        >
          {loading ? "Fetching…" : "Fetch available models"}
        </button>
        <input
          className={`${input} flex-1 font-mono text-xs`}
          placeholder="or type a model id and press Enter"
          value={manual}
          onChange={(e) => setManual(e.target.value)}
          onKeyDown={async (e) => {
            if (e.key === "Enter" && manual.trim()) {
              await add(manual.trim(), undefined, undefined, true);
              setManual("");
            }
          }}
        />
      </div>
      {found && (
        <div className="rounded-md border border-border">
          <input
            className="w-full border-b border-border bg-transparent px-2 py-1.5 text-xs outline-none"
            placeholder={`Filter ${found.length} models`}
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
          />
          <div className="max-h-64 overflow-y-auto">
            {shown.map((m) => (
              <div key={m.id} className="flex items-center gap-2 px-2 py-1 text-xs hover:bg-panel-2">
                <span className="min-w-0 flex-1 truncate font-mono">{m.id}</span>
                {m.contextWindow && <span className="text-muted">{Math.round(m.contextWindow / 1000)}k ctx</span>}
                {have.has(m.id) ? (
                  <span className="text-muted">added</span>
                ) : (
                  <button className="text-accent-ink" onClick={() => add(m.id, m.displayName, m.contextWindow)}>
                    add
                  </button>
                )}
              </div>
            ))}
            {shown.length === 0 && <div className="px-2 py-2 text-xs text-muted">No matches</div>}
          </div>
        </div>
      )}
      <p className="text-xs text-muted">
        Added models appear under this provider in the sidebar. Select one to set its parameters and prices.
      </p>
    </div>
  );
}

export function ProviderPage({
  provider,
  onSaved,
  leave,
  onOpenModel,
}: {
  provider: Provider | null;
  onSaved: (p: Provider) => Promise<void>;
  leave: Leave;
  onOpenModel: (modelRef: string) => void;
}) {
  // Each editor reports its own unsaved edits; either one makes the page dirty for leaving it.
  const [unsavedDetails, setUnsavedDetails] = useState(false);
  const [unsavedExtras, setUnsavedExtras] = useState(false);
  const dirty = unsavedDetails || unsavedExtras;
  useEffect(() => {
    useStore.getState().setSettingsDirty(dirty);
    return () => {
      useStore.getState().setSettingsDirty(false);
    };
  }, [dirty]);

  return (
    <div className="flex max-w-xl flex-col gap-6">
      <ProviderEditor provider={provider} onSaved={onSaved} leave={leave} onDirty={setUnsavedDetails} />
      {provider && <ProviderExtras provider={provider} onDirty={setUnsavedExtras} />}
      {provider && <AddModels provider={provider} onAdded={onOpenModel} />}
      <p className="text-xs text-muted">
        Keys are stored in the OS keychain when available. Chat and Patchbay's coding agent call the
        provider directly from this app; other agents receive keys only through their process environment.
      </p>
    </div>
  );
}
