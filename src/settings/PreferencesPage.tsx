import { createContext, useContext, useEffect, useId, useState, type ReactNode } from "react";
import type { Preferences } from "../lib/ipc";
import { useStore } from "../lib/store";
import { isRemoteApp, isWeb } from "../lib/platform";
import { Toggle } from "../components/Toggle";
import { input } from "./ProviderPage";
import { DiagnosticsPage } from "./DiagnosticsPage";
import { McpPage } from "./McpPage";
import { MeshPage } from "./MeshPage";
import { BrowserAccessPage } from "./BrowserAccessPage";
import { PromptsPage } from "./PromptsPage";
import { RolesPage } from "./RolesPage";
import { TeamsPage } from "./TeamsPage";
import { UsagePage } from "./UsagePage";
import { ReadAloudSettings } from "./ReadAloudSettings";

export type PrefSection = "general" | "chat" | "prompts" | "roles" | "agents" | "agent-prompt" | "mcp" | "terminal" | "mesh" | "browser" | "teams" | "usage" | "diagnostics";

export const PREF_SECTIONS: { id: PrefSection; label: string; group: string }[] = [
  { id: "general", label: "General", group: "Preferences" },
  { id: "chat", label: "Chat", group: "Preferences" },
  { id: "prompts", label: "Prompts", group: "Preferences" },
  { id: "terminal", label: "Terminal", group: "Preferences" },
  { id: "agents", label: "Coding agents", group: "Code" },
  { id: "agent-prompt", label: "Agent prompt", group: "Code" },
  { id: "roles", label: "Session roles", group: "Code" },
  { id: "teams", label: "Teams", group: "Code" },
  { id: "mcp", label: "MCP servers", group: "Code" },
  { id: "mesh", label: "Mesh", group: "Connections" },
  { id: "browser", label: "Browser access", group: "Connections" },
  { id: "usage", label: "Usage", group: "Activity" },
  { id: "diagnostics", label: "Diagnostics", group: "Activity" },
];

const RowLabel = createContext<string | undefined>(undefined);

export function Row({ label, hint, children }: { label: string; hint?: ReactNode; children: ReactNode }) {
  return (
    <div className="flex flex-col gap-2 border-b border-border py-3 last:border-b-0 sm:flex-row sm:items-start sm:justify-between sm:gap-6">
      <div className="min-w-0">
        <div className="text-sm">{label}</div>
        {hint && <div className="mt-0.5 text-xs text-muted">{hint}</div>}
      </div>
      <div className="min-w-0 sm:shrink-0">
        <RowLabel.Provider value={label}>{children}</RowLabel.Provider>
      </div>
    </div>
  );
}

export function Choice<T extends string>({
  value,
  options,
  onChange,
}: {
  value: T;
  options: { value: T; label: string }[];
  onChange: (v: T) => void;
}) {
  const name = useId();
  const label = useContext(RowLabel);
  return (
    <div className="flex flex-wrap rounded-md border border-border bg-panel p-0.5 text-xs" role="radiogroup" aria-label={label}>
      {options.map((o) => (
        <label
          key={o.value}
          className={`relative flex min-h-10 flex-auto cursor-pointer items-center justify-center rounded px-2.5 py-1 has-[:focus-visible]:ring-2 has-[:focus-visible]:ring-accent sm:min-h-6 ${value === o.value ? "bg-bg text-fg shadow-sm" : "text-muted hover:text-fg"}`}
        >
          <input
            className="sr-only"
            type="radio"
            name={name}
            value={o.value}
            checked={value === o.value}
            onChange={() => onChange(o.value)}
          />
          {o.label}
        </label>
      ))}
    </div>
  );
}

/** Text/number field that saves on blur or Enter and shows the backend's validation error. */
export function Deferred({
  value,
  onCommit,
  placeholder,
  mono,
  width = "w-56",
}: {
  value: string;
  onCommit: (v: string) => Promise<string | null>;
  placeholder?: string;
  mono?: boolean;
  width?: string;
}) {
  const rowLabel = useContext(RowLabel);
  const [draft, setDraft] = useState(value);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => setDraft(value), [value]);
  const commit = async () => {
    if (draft === value) return;
    const err = await onCommit(draft);
    setError(err);
    if (err) setDraft(value);
  };
  return (
    <div className="flex flex-col items-end gap-1">
      <input
        className={`${input} ${width} ${mono ? "font-mono" : ""}`}
        aria-label={rowLabel}
        value={draft}
        placeholder={placeholder}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => e.key === "Enter" && (e.target as HTMLInputElement).blur()}
      />
      {error && (
        <span className="max-w-56 text-right text-[12px] text-danger" role="alert">
          {error}
        </span>
      )}
    </div>
  );
}

export function LongText({
  value,
  onCommit,
  placeholder,
}: {
  value: string;
  onCommit: (v: string) => Promise<string | null>;
  placeholder: string;
}) {
  const rowLabel = useContext(RowLabel);
  const [draft, setDraft] = useState(value);
  const [state, setState] = useState<"idle" | "saved" | string>("idle");
  useEffect(() => setDraft(value), [value]);
  return (
    <div className="flex flex-col gap-1 py-3">
      <textarea
        className={`${input} h-32 resize-y font-mono text-xs`}
        aria-label={rowLabel}
        value={draft}
        placeholder={placeholder}
        onChange={(e) => {
          setDraft(e.target.value);
          setState("idle");
        }}
        onBlur={async () => {
          if (draft === value) return;
          const err = await onCommit(draft);
          setState(err ?? "saved");
        }}
      />
      <div className="h-4 text-[12px]">
        {state === "saved" ? (
          <span className="text-ok">Saved</span>
        ) : state !== "idle" ? (
          <span className="text-danger">{state}</span>
        ) : (
          <span className="text-muted">Saves when you leave this field.</span>
        )}
      </div>
    </div>
  );
}

const MOD = navigator.platform.toLowerCase().includes("mac") ? "⌘" : "Ctrl";

function usePreferenceControls() {
  const prefs = useStore((s) => s.prefs);
  const update = useStore((s) => s.updatePrefs);
  const setToast = useStore((s) => s.setToast);
  const set = async <K extends keyof Preferences>(k: K, v: Preferences[K]) => {
    const err = await update({ [k]: v } as Partial<Preferences>);
    if (err) setToast(err);
  };

  return { prefs, update, set };
}

export function AppearanceSettings() {
  const { prefs, set } = usePreferenceControls();
  return (
    <>
      <Row label="Theme">
        <Choice
          value={prefs.theme}
          onChange={(v) => set("theme", v)}
          options={[
            { value: "system", label: "System" },
            { value: "light", label: "Light" },
            { value: "dark", label: "Dark" },
          ]}
        />
      </Row>
      <Row label="Text size">
        <Choice
          value={prefs.textSize}
          onChange={(v) => set("textSize", v)}
          options={[
            { value: "small", label: "Small" },
            { value: "default", label: "Default" },
            { value: "large", label: "Large" },
          ]}
        />
      </Row>
      <Row label="Icon size">
        <Choice
          value={prefs.iconSize}
          onChange={(v) => set("iconSize", v)}
          options={[
            { value: "small", label: "Small" },
            { value: "medium", label: "Medium" },
            { value: "large", label: "Large" },
          ]}
        />
      </Row>
    </>
  );
}

export function DefaultPromptSetting() {
  const restore = useStore((s) => s.restoreGatewayPrompt);
  const setToast = useStore((s) => s.setToast);
  const [resetCount, setResetCount] = useState(0);
  const { prefs, update } = usePreferenceControls();
  return (
    <RowLabel.Provider value="Default system prompt">
      <div className="pt-3 text-sm">Default system prompt</div>
      <div className="mt-0.5 text-xs text-muted">
        {isRemoteApp() ? "New chats use the computer’s prompt until you save your own on this phone. Clear the text to use no prompt." : "Copied into each new conversation. You can still change it per conversation."}
      </div>
      <LongText
        key={resetCount}
        value={prefs.defaultSystemPrompt ?? ""}
        placeholder="e.g. You are a concise assistant. Prefer short answers with code examples."
        onCommit={(v) => update({ defaultSystemPrompt: v })}
      />
      {isRemoteApp() && (
        <button
          className="mb-3 min-h-11 rounded-md border border-border px-3 text-sm"
          onClick={async () => {
            const error = await restore();
            if (!error) setResetCount((count) => count + 1);
            setToast(error ?? "Phone override removed. New chats use the computer’s prompt when available.");
          }}
        >
          Use computer’s prompt
        </button>
      )}
    </RowLabel.Provider>
  );
}

export function QuietTurnSetting() {
  const { prefs, update } = usePreferenceControls();
  return (
    <Row
      label={isRemoteApp() ? "Flag quiet tools after (minutes)" : "Flag quiet turns after (minutes)"}
      hint={isRemoteApp()
        ? "Flag a running tool after this much silence. Set to 0 to disable the phone timer. The computer can still report a stalled turn."
        : "Flag a quiet agent turn without stopping it. Set to 0 to disable this timer."}
    >
      <Deferred
        value={String(prefs.stallNoticeMinutes)}
        placeholder="10"
        mono
        width="w-24"
        onCommit={(v) => {
          const t = v.trim();
          if (!/^\d+$/.test(t) || Number(t) > 1440) return Promise.resolve("Enter a whole number from 0 to 1440");
          return update({ stallNoticeMinutes: Number(t) });
        }}
      />
    </Row>
  );
}

export function PreferencesPage({ section }: { section: PrefSection }) {
  const { prefs, update, set } = usePreferenceControls();
  if (section === "general") {
    return (
      <div className="flex max-w-xl flex-col">
        <h3 className="text-sm font-semibold">Appearance</h3>
        <AppearanceSettings />
        <h3 className="mt-4 text-sm font-semibold">App behavior</h3>
        <Row
          label="Send messages with"
          hint={`Shift+Enter adds a line. To interrupt a running Code turn and send now, press ${prefs.sendKey === "enter" ? MOD : MOD + "+Shift"}+Enter.`}
        >
          <Choice
            value={prefs.sendKey}
            onChange={(v) => set("sendKey", v)}
            options={[
              { value: "enter", label: "Enter" },
              { value: "mod-enter", label: `${MOD}+Enter` },
            ]}
          />
        </Row>
        <Row label="Open on launch">
          <Choice
            value={prefs.launchTab}
            onChange={(v) => set("launchTab", v)}
            options={[
              { value: "last", label: "Last used" },
              { value: "chat", label: "Chat" },
              { value: "code", label: "Code" },
            ]}
          />
        </Row>
        {/* The browser draws its own frame. */}
        {!isWeb() && (
        <Row
          label="Title bar"
          hint={
            prefs.titleBar === "app"
              ? "Patchbay draws minimize, maximize and close itself. Drag the top bars to move the window; double-click them to maximize."
              : "Your window manager draws the title bar, with its own buttons and theme."
          }
        >
          <Choice
            value={prefs.titleBar}
            onChange={(v) => set("titleBar", v)}
            options={[
              { value: "system", label: "System" },
              { value: "app", label: "Patchbay" },
            ]}
          />
        </Row>
        )}
        <Row label="Notifications" hint="When a reply or agent turn finishes, or the agent needs approval, while Patchbay is in the background.">
          <Toggle label="Notifications" checked={prefs.notifications} onChange={(v) => set("notifications", v)} />
        </Row>
        {/* Global shortcuts belong to the desktop app. */}
        {!isWeb() && (
        <Row
          label="Quick entry shortcut"
          hint={
            <>
              Global shortcut that opens a small prompt window from anywhere, e.g. <span className="font-mono">Alt+Space</span>{" "}
              or <span className="font-mono">CommandOrControl+Shift+Space</span>. Blank turns it off. On Wayland the
              desktop may ask you to confirm it, and its own shortcut settings have the final say.
            </>
          }
        >
          <Deferred
            value={prefs.quickEntryShortcut}
            placeholder="Off"
            mono
            width="w-48"
            onCommit={(v) => update({ quickEntryShortcut: v.trim() })}
          />
        </Row>
        )}
        <h3 className="mt-4 text-sm font-semibold">Code sessions</h3>
        <Row
          label="Group Code sessions by project name"
          hint="Sessions in same-named folders share one group, whichever computer hosts them. Sessions on another computer get a cloud icon naming it."
        >
          <Toggle label="Group Code sessions by project name" checked={prefs.groupByProject} onChange={(v) => set("groupByProject", v)} />
        </Row>
        <Row label="Group Code sessions by team">
          <Toggle label="Group Code sessions by team" checked={prefs.groupByTeam} onChange={(v) => set("groupByTeam", v)} />
        </Row>
        <Row
          label="Notice for tool calls written as text"
          hint="When a Code reply ends with a tool call the model wrote as plain text, so it never ran, say so under the message and offer Retry."
        >
          <Toggle label="Notice for tool calls written as text" checked={prefs.textToolCallNotice} onChange={(v) => set("textToolCallNotice", v)} />
        </Row>
      </div>
    );
  }

  if (section === "prompts") return <PromptsPage />;
  if (section === "roles") return <RolesPage />;
  if (section === "mcp") return <McpPage />;
  if (section === "mesh") return <MeshPage />;
  if (section === "browser") return <BrowserAccessPage />;
  if (section === "teams") return <TeamsPage />;
  if (section === "usage") return <UsagePage />;
  if (section === "diagnostics") return <DiagnosticsPage />;

  if (section === "chat") {
    return (
      <div className="flex max-w-xl flex-col">
        <Row label="Expand reasoning by default" hint="Show a model's thinking without clicking to open it.">
          <Toggle label="Expand reasoning by default" checked={prefs.expandReasoning} onChange={(v) => set("expandReasoning", v)} />
        </Row>
        <Row
          label="Generate conversation titles"
          hint="After the first reply, ask the same model for a short title. Code sessions whose agent doesn't name them get one too, after the first and third turns. Each costs one small extra request."
        >
          <Toggle label="Generate conversation titles" checked={prefs.generateTitles} onChange={(v) => set("generateTitles", v)} />
        </Row>
        <Row
          label="Web search"
          hint="Let the model search the web. Anthropic, OpenAI (Responses API) and Gemini models use their provider's own search, billed by the provider. Other models use Brave Search, which needs a key under Settings → Coding agents → Patchbay. Models decide when to search."
        >
          <Toggle label="Web search" checked={prefs.chatWebSearch} onChange={(v) => set("chatWebSearch", v)} />
        </Row>
        <ReadAloudSettings />
        <DefaultPromptSetting />
      </div>
    );
  }

  return (
    <div className="flex max-w-xl flex-col">
      <Row label="Shell" hint="Absolute path. Blank uses your login shell.">
        <Deferred
          value={prefs.terminalShell}
          placeholder="/bin/zsh"
          mono
          onCommit={(v) => update({ terminalShell: v.trim() })}
        />
      </Row>
      <Row label="Font size">
        <Deferred
          value={String(prefs.terminalFontSize)}
          mono
          width="w-24"
          onCommit={(v) => {
            if (!/^\d+$/.test(v.trim())) return Promise.resolve("Enter a whole number");
            return update({ terminalFontSize: Number(v.trim()) });
          }}
        />
      </Row>
      <Row
        label="Local echo"
        hint="Show what you type right away, dimmed, before the shell echoes it back. Auto turns it on when the echo is slow, such as for a session on another computer."
      >
        <Choice
          value={prefs.terminalLocalEcho}
          onChange={(v) => update({ terminalLocalEcho: v })}
          options={[
            { value: "auto", label: "Auto" },
            { value: "on", label: "Always" },
            { value: "off", label: "Off" },
          ]}
        />
      </Row>
      <p className="pt-3 text-xs text-muted">Applies to terminals opened after the change.</p>
    </div>
  );
}
