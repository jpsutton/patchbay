import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { AGENT_LABELS, api, type AgentId } from "../lib/ipc";
import { useStore } from "../lib/store";
import { ProviderPage } from "./ProviderPage";
import { ModelPage } from "./ModelPage";
import { AgentPage, AgentsPage, useAgentList } from "./AgentsPage";
import { AgentPromptPage } from "./AgentPromptPage";
import { isWeb } from "../lib/platform";
import { PREF_SECTIONS, PreferencesPage, type PrefSection } from "./PreferencesPage";
import { CHATGPT_BADGE } from "./chatgptLogin";

type Selection =
  | { kind: "section"; id: PrefSection }
  | { kind: "agent"; id: AgentId }
  | { kind: "provider"; id: string }
  | { kind: "model"; id: string }
  | { kind: "new" };

/**
 * Run `go`, which leaves the open page (another selection, or closing Settings). Unsaved edits on the page
 * ask before they are thrown away.
 */
async function leave(go: () => void) {
  if (useStore.getState().settingsDirty) {
    const { ok } = await useStore.getState().askConfirm({
      title: "Discard unsaved changes?",
      body: "Your changes on this page have not been saved.",
      confirmLabel: "Discard",
      danger: true,
      focusCancel: true,
    });
    if (!ok) return;
  }
  go();
}

export function Settings() {
  const providers = useStore((s) => s.providers);
  const models = useStore((s) => s.models);
  const defaultModelRef = useStore((s) => s.defaultModelRef);
  const refreshCatalog = useStore((s) => s.refreshCatalog);
  const setSettingsOpen = useStore((s) => s.setSettingsOpen);
  const askConfirm = useStore((s) => s.askConfirm);
  const agentList = useAgentList();
  // Home is General. A caller can still name a section or "agent:<id>".
  const [sel, setSel] = useState<Selection>(() => {
    const st = useStore.getState();
    const wanted = PREF_SECTIONS.find((x) => x.id === st.settingsSection);
    // "agent:<id>" opens that agent's page.
    const agent = st.settingsSection?.startsWith("agent:") ? (st.settingsSection.slice(6) as AgentId) : null;
    if (wanted || agent) useStore.setState({ settingsSection: null });
    if (wanted) return { kind: "section", id: wanted.id };
    if (agent && agent in AGENT_LABELS) return { kind: "agent", id: agent };
    return { kind: "section", id: "general" };
  });
  const selection = useRef<Selection | null>(null);
  useLayoutEffect(() => {
    selection.current = sel;
    return () => { selection.current = null; };
  }, [sel]);
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  // Choosing the page that is already open changes nothing, so it cannot lose an edit and does not ask.
  const select = (next: Selection) => {
    const id = (s: Selection) => (s.kind === "new" ? null : s.id);
    if (next.kind === sel.kind && id(next) === id(sel)) return;
    void leave(() => setSel(next));
  };
  const close = () => leave(() => setSettingsOpen(false));
  // A link from inside Settings (a page that points at another) asks for a section while open.
  const wantedSection = useStore((s) => s.settingsSection);
  useEffect(() => {
    const wanted = PREF_SECTIONS.find((x) => x.id === wantedSection);
    if (!wanted) return;
    useStore.setState({ settingsSection: null });
    void leave(() => setSel({ kind: "section", id: wanted.id }));
  }, [wantedSection]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // A confirm that is already open takes this key itself.
      if (e.key === "Escape" && !useStore.getState().confirm) void leave(() => setSettingsOpen(false));
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [setSettingsOpen]);

  const selModel = sel.kind === "model" ? models.find((m) => m.id === sel.id) : undefined;
  const selProvider =
    sel.kind === "provider"
      ? providers.find((p) => p.id === sel.id)
      : selModel
        ? providers.find((p) => p.id === selModel.providerId)
        : undefined;

  // Fall back when the selected item disappears (deleted elsewhere).
  useEffect(() => {
    if ((sel.kind === "provider" && !selProvider) || (sel.kind === "model" && !selModel)) {
      setSel(providers[0] ? { kind: "provider", id: providers[0].id } : { kind: "new" });
    }
  }, [sel, selProvider, selModel, providers]);

  const toggle = (id: string) =>
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  const title =
    sel.kind === "section"
      ? PREF_SECTIONS.find((x) => x.id === sel.id)?.label
      : sel.kind === "agent"
        ? AGENT_LABELS[sel.id]
        : sel.kind === "new"
          ? "New provider"
          : sel.kind === "model"
            ? "Model"
            : (selProvider?.name ?? "Provider");

  return (
    <div
      className="fixed inset-0 z-40 flex items-center justify-center bg-black/55 p-2 backdrop-blur-[2px] sm:p-6"
      onClick={close}
    >
      <div
        className="flex h-[min(720px,96vh)] w-[min(1000px,98vw)] flex-col overflow-hidden sm:flex-row rounded-2xl border border-border bg-bg shadow-float"
        onClick={(e) => e.stopPropagation()}
      >
        <aside className="flex max-h-[34%] w-full shrink-0 flex-col border-b border-border bg-panel sm:max-h-none sm:w-60 sm:border-b-0 sm:border-r">
          <nav className="flex-1 overflow-y-auto pb-2" aria-label="Settings sections">
            <div className="px-4 pb-1.5 pt-4 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">
              Preferences
            </div>
            {PREF_SECTIONS.filter((x) => x.id !== "browser" || !isWeb()).map((x) => (
              <div key={x.id}>
                <button
                  className={`mx-2 flex w-[calc(100%-1rem)] items-center rounded-md px-3 py-1.5 text-left text-xs ${
                    sel.kind === "section" && sel.id === x.id ? "bg-panel-2 text-fg" : "text-fg/85 hover:bg-panel-2/60"
                  }`}
                  onClick={() => select({ kind: "section", id: x.id })}
                >
                  {x.label}
                </button>
                {x.id === "agents" &&
                  (agentList.agents?.map((a) => a.id) ?? (Object.keys(AGENT_LABELS) as AgentId[])).map((id) => (
                    <button
                      key={id}
                      className={`mx-2 flex w-[calc(100%-1rem)] items-center rounded-md py-1 pl-7 pr-2 text-left text-xs ${
                        sel.kind === "agent" && sel.id === id ? "bg-panel-2 text-fg" : "text-fg/85 hover:bg-panel-2/60"
                      }`}
                      onClick={() => select({ kind: "agent", id })}
                    >
                      {AGENT_LABELS[id]}
                    </button>
                  ))}
              </div>
            ))}
            <div className="px-4 pb-1.5 pt-5 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">
              Providers & models
            </div>
            {providers.map((p) => {
              const ms = models.filter((m) => m.providerId === p.id);
              const open = !collapsed.has(p.id);
              const active = sel.kind === "provider" && sel.id === p.id;
              return (
                <div key={p.id} className="mb-1">
                  <div
                    className={`mx-2 flex items-center gap-1 rounded-md pr-1 ${active ? "bg-panel-2" : "hover:bg-panel-2/60"}`}
                  >
                    <button
                      className="flex h-6 w-5 shrink-0 items-center justify-center text-[11px] text-muted hover:text-fg"
                      onClick={() => toggle(p.id)}
                      aria-label={open ? `Collapse ${p.name}` : `Expand ${p.name}`}
                      aria-expanded={open}
                    >
                      {open ? "⌄" : "›"}
                    </button>
                    <button
                      className="flex min-w-0 flex-1 flex-col py-1.5 text-left"
                      onClick={() => select({ kind: "provider", id: p.id })}
                    >
                      <span className="truncate text-xs font-medium text-fg">{p.name}</span>
                      <span className="truncate text-[11px] text-muted">
                        {p.authMode === "chatgpt_login" ? `${CHATGPT_BADGE} · ${p.baseUrl}` : p.baseUrl}
                      </span>
                    </button>
                    <span className="shrink-0 text-[11px] text-muted">{ms.length}</span>
                  </div>
                  {open &&
                    ms.map((m) => {
                      const mActive = sel.kind === "model" && sel.id === m.id;
                      return (
                        <button
                          key={m.id}
                          className={`mx-2 flex w-[calc(100%-1rem)] items-center gap-2 rounded-md py-1 pl-7 pr-2 text-left text-xs ${
                            mActive ? "bg-panel-2 text-fg" : "text-fg/85 hover:bg-panel-2/60"
                          }`}
                          onClick={() => select({ kind: "model", id: m.id })}
                          title={m.modelId}
                        >
                          <span className="min-w-0 flex-1 truncate">{m.displayName}</span>
                          {m.paramsError && <span className="text-xs text-danger" title={m.paramsError}>Invalid settings</span>}
                          {m.id === defaultModelRef && (
                            <span className="shrink-0 font-mono text-[10px] text-faint" title="Default model">default</span>
                          )}
                        </button>
                      );
                    })}
                  {open && ms.length === 0 && (
                    <button
                      className="mx-2 w-[calc(100%-1rem)] py-1 pl-7 text-left text-[12px] text-muted hover:text-fg"
                      onClick={() => select({ kind: "provider", id: p.id })}
                    >
                      No models — add some
                    </button>
                  )}
                </div>
              );
            })}
          </nav>
          <button
            className={`m-3 rounded-md border border-dashed border-border px-3 py-1.5 text-xs hover:border-accent ${
              sel.kind === "new" ? "border-accent text-accent-ink" : "text-muted"
            }`}
            onClick={() => select({ kind: "new" })}
          >
            + Add provider
          </button>
        </aside>
        <main className="flex min-h-0 min-w-0 flex-1 flex-col">
          <div className="flex items-center justify-between border-b border-border px-5 py-3">
            <div className="text-sm font-semibold">{title}</div>
            <div className="flex items-center gap-3">
              {sel.kind === "provider" && selProvider && (
                <button
                  className="text-xs text-muted hover:text-danger"
                  onClick={async () => {
                    const { ok } = await askConfirm({
                      title: "Delete provider?",
                      body: `"${selProvider.name}", its models and its stored API key will be removed.`,
                      confirmLabel: "Delete",
                      danger: true,
                    });
                    if (!ok) return;
                    const message = await api.deleteProvider(selProvider.id);
                    if (message) useStore.getState().setToast(message);
                    await refreshCatalog();
                    setSel({ kind: "new" });
                  }}
                >
                  Delete provider
                </button>
              )}
              <button
                className="text-lg leading-none text-muted hover:text-fg"
                onClick={close}
                aria-label="Close"
              >
                ×
              </button>
            </div>
          </div>
          <div className="flex-1 overflow-y-auto px-5 pt-4">
            {sel.kind === "section" && sel.id === "agents" ? (
              <div className="pb-4">
                <AgentsPage list={agentList} onOpen={(id) => select({ kind: "agent", id })} />
              </div>
            ) : sel.kind === "section" && sel.id === "agent-prompt" ? (
              <AgentPromptPage />
            ) : sel.kind === "agent" ? (
              <div className="pb-4">
                <AgentPage key={sel.id} id={sel.id} list={agentList} />
              </div>
            ) : sel.kind === "section" ? (
              <div className="pb-4">
                <PreferencesPage section={sel.id} />
              </div>
            ) : sel.kind === "model" && selModel ? (
              <ModelPage
                model={selModel}
                provider={selProvider}
                onDeleted={() => setSel({ kind: "provider", id: selModel.providerId })}
              />
            ) : (
              <div className="pb-4">
                <ProviderPage
                  key={sel.kind === "provider" ? sel.id : undefined}
                  leave={leave}
                  provider={sel.kind === "provider" ? (selProvider ?? null) : null}
                  onSaved={async (p) => {
                    await refreshCatalog();
                    setSel((current) =>
                      current === sel && (sel.kind !== "provider" || sel.id !== p.id)
                        ? { kind: "provider", id: p.id }
                        : current,
                    );
                  }}
                  onOpenModel={(id) => {
                    if (selection.current !== sel) return;
                    void leave(() => setSel((current) => current === sel ? { kind: "model", id } : current));
                  }}
                />
              </div>
            )}
          </div>
        </main>
      </div>
    </div>
  );
}
