/**
 * The provider page inside Settings, rendered for real (happy-dom) over a fake backend and store: each
 * editor says when it has unsaved edits, a save clears only its own, and every way off the page asks
 * before the edits are thrown away.
 * Run: node src/settings/providerSave.selftest.mjs
 */
import assert from "node:assert/strict";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { Window } from "happy-dom";
import { build } from "vite";

const here = dirname(fileURLToPath(import.meta.url));
const src = resolve(here, "..");

// What Settings imports from the app: a store that holds only what Settings uses (the real zustand), a
// backend driven by the test, and nothing for the pages beside the provider's.
const fakes = {
  [resolve(src, "lib/ipc")]: `
    export const errorText = String;
    export const AGENT_LABELS = { "claude-code": "Claude Code" };
    const t = () => globalThis.__t;
    export const api = {
      listProviders: async () => t().providers,
      listModels: async () => t().models,
      getSetting: async () => null,
      saveProvider: (input) => t().saveProvider(input),
      deleteProvider: (id) => t().deleteProvider(id),
      providerExtras: async (id) => t().extras[id] ?? { headers: [], query: [] },
      setProviderExtras: (...args) => t().setProviderExtras(...args),
      chatgptStatus: async () => null,
      chatgptUseOtherAccount: (id) => t().chatgptUseOtherAccount(id),
      saveModel: async (m) => {
        await t().beforeSaveModel?.();
        const model = { id: \`m\${t().models.length + 1}\`, displayName: m.modelId, providerId: m.providerId, ...m };
        t().models = [...t().models, model];
        return model;
      },
      discoverModels: async () => [{ id: "model-a" }, { id: "model-b" }],
      providerSignInStatus: async () => ({ signedIn: false }),
    };`,
  [resolve(src, "lib/store")]: `
    import { create } from "zustand";
    export const useStore = create((set) => ({
      providers: [], models: [], defaultModelRef: null,
      refreshCatalog: async () => {
        await globalThis.__t.beforeRefreshCatalog?.();
        const [providers, models] = await Promise.all([globalThis.__t.providers, globalThis.__t.models]);
        set({ providers, models, defaultModelRef: models[0]?.id ?? null });
      },
      setDefaultModel: async () => {},
      setToast: (toast) => { globalThis.__t.toasts.push(toast); },
      settingsOpen: true, setSettingsOpen: (settingsOpen) => set({ settingsOpen }),
      settingsSection: null,
      settingsDirty: false, setSettingsDirty: (settingsDirty) => set({ settingsDirty }),
      confirm: null,
      askConfirm: (req) => new Promise((resolve) => {
        globalThis.__t.confirms.push(req);
        set({ confirm: { ...req, resolve: (r) => { set({ confirm: null }); resolve(r); } } });
      }),
    }));`,
  [resolve(src, "lib/platform")]: "export const isWeb = () => false;",
  [resolve(src, "lib/external")]: "export const openExternal = () => {};",
  [resolve(src, "terminal/TerminalPane")]: "export const TerminalPane = () => null;",
  [resolve(src, "settings/chatgptLogin")]: `
    export const CHATGPT_BADGE = "ChatGPT", CHATGPT_SCOPE = "", CHATGPT_USAGE_URL = "";
    export const chatgptSignInLabel = () => "Sign in", chatgptStateText = () => "";`,
  [resolve(src, "settings/ModelPage")]: "export const ModelPage = () => null;",
  [resolve(src, "settings/AgentPromptPage")]: "export const AgentPromptPage = () => null;",
  [resolve(src, "settings/AgentsPage")]: `
    export const AgentPage = () => null, AgentsPage = () => null;
    export function useAgentList() { return { agents: null }; }`,
  [resolve(src, "settings/PreferencesPage")]: `
    export const PREF_SECTIONS = [
      { id: "general", label: "General" }, { id: "roles", label: "Session roles" }, { id: "agent-prompt", label: "Agent prompt" },
    ];
    export const PreferencesPage = () => null;`,
};
const ENTRY = resolve(here, "providerSave.entry.js"); // virtual
const out = await build({
  configFile: false,
  logLevel: "error",
  root: resolve(src, ".."),
  mode: "development",
  define: { "process.env.NODE_ENV": '"development"' },
  plugins: [{
    name: "fakes",
    enforce: "pre",
    resolveId(id, from) {
      if (id === ENTRY) return id;
      const path = id.startsWith(".") && from ? resolve(dirname(from), id) : id;
      return path in fakes ? `\0fake:${path}` : null;
    },
    load(id) {
      if (id === ENTRY) {
        // As the app mounts it: Settings is in the tree only while it is open.
        return `import { createElement } from "react"; import { useStore } from ${JSON.stringify(resolve(src, "lib/store"))};
          import { Settings } from ${JSON.stringify(resolve(src, "settings/Settings.tsx"))};
          import { ConfirmDialog } from ${JSON.stringify(resolve(src, "components/ConfirmDialog.tsx"))};
          export { act, createElement } from "react"; export { createRoot } from "react-dom/client"; export { useStore };
          export function App() { return [useStore((s) => s.settingsOpen) && createElement(Settings, { key: "s" }), createElement(ConfirmDialog, { key: "c" })]; }`;
      }
      return id.startsWith("\0fake:") ? fakes[id.slice(6)] : null;
    },
  }],
  build: { write: false, minify: false, lib: { entry: ENTRY, formats: ["es"] } },
});
const code = (Array.isArray(out) ? out[0] : out).output[0].code;

const win = new Window({ url: "http://localhost/" });
const body = win.document.body;
for (const k of ["window", "document", "navigator", "HTMLElement", "Element", "Node"]) {
  Object.defineProperty(globalThis, k, { value: k === "window" ? win : win[k], configurable: true, writable: true });
}
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const { act, createElement, createRoot, useStore, App } =
  await import(`data:text/javascript;base64,${Buffer.from(code).toString("base64")}`);

// The backend: it trims a name as it stores it, and gives a new provider its id.
const P1 = { id: "p1", name: "One", kind: "openai_chat", baseUrl: "https://one/v1", hasKey: false, authMode: "api_key" };
const P2 = { id: "p2", name: "Two", kind: "openai_chat", baseUrl: "https://two/v1", hasKey: true, authMode: "api_key" };
const CHATGPT = { ...P2, id: "chat", name: "Chat account", kind: "openai_responses", hasKey: false, authMode: "chatgpt_login" };
const t = (globalThis.__t = {
  providers: [P1, P2, CHATGPT],
  accountCalls: [],
  models: [],
  extras: { p1: { headers: ["api-key"], query: [] } },
  toasts: [],
  confirms: [],
  saveProvider: async (input) => {
    const { apiKey, ...rest } = input;
    const previous = t.providers.find((x) => x.id === input.id);
    const hasKey = apiKey === undefined ? previous?.hasKey ?? false : !!apiKey;
    const p = { ...rest, id: input.id ?? "p3", name: input.name.trim(), hasKey };
    t.providers = [...t.providers.filter((x) => x.id !== p.id), p];
    return p;
  },
  setProviderExtras: async (id, headers, query) => {
    t.extras[id] = { headers: headers.map((h) => h.name), query: query.map((q) => q.name) };
    return t.extras[id];
  },
  chatgptUseOtherAccount: async (id) => {
    t.accountCalls.push(id);
    const p = { ...CHATGPT, id: "chat-other", name: "Other chat account" };
    t.providers = [...t.providers, p];
    return p;
  },
  deleteProvider: async (id) => {
    t.providers = t.providers.filter((p) => p.id !== id);
    return null;
  },
});

const settle = () => act(async () => { await new Promise((r) => setTimeout(r, 30)); });
const state = () => useStore.getState();
const title = () => body.querySelector("main .font-semibold")?.textContent;
/** How many editors show their unsaved text. */
const unsaved = () => [...body.querySelectorAll("span")].filter((s) => s.textContent === "Unsaved changes").length;
const button = (label) => {
  const b = [...body.querySelectorAll("button")].find((x) => x.textContent === label);
  assert.ok(b, `button "${label}"`);
  return b;
};
const sidebar = (name) => {
  const b = [...body.querySelectorAll("aside button")].find((x) => x.querySelector("span")?.textContent === name);
  assert.ok(b, `sidebar item "${name}"`);
  return b;
};
const click = (el) => act(async () => el.click());
const choose = (name) => click(sidebar(name));
const nameInput = () => body.querySelector('input[placeholder="My provider"]');
const headerValue = (n) => body.querySelector(`input[aria-label="Headers value ${n}"]`);
/** Type into a controlled input: the value through the element's own setter, then the event React listens to. */
const type = (el, value) => act(async () => {
  Object.getOwnPropertyDescriptor(win.HTMLInputElement.prototype, "value").set.call(el, value);
  el.dispatchEvent(new win.Event("input", { bubbles: true }));
});
const escape = () => act(async () => {
  win.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
});
/** Answer the confirm that is open and let what asked for it finish; returns the request. */
const answer = async (ok) => {
  const { confirm } = state();
  assert.ok(confirm, "a confirm is open");
  await act(async () => confirm.resolve({ ok, checked: false }));
  await settle();
  return t.confirms.at(-1);
};
/** Hold the next backend call before it stores anything. */
const hold = (method) => {
  const original = t[method];
  const { promise, resolve, reject } = Promise.withResolvers();
  let called = false;
  t[method] = async (...args) => {
    called = true;
    t[method] = original;
    await promise;
    return original(...args);
  };
  return {
    started: () => called,
    finish: () => {
      assert.ok(called, `${method} started`);
      return act(async () => resolve());
    },
    fail: (error) => {
      assert.ok(called, `${method} started`);
      return act(async () => reject(error));
    },
  };
};
// These controls have no enclosing legend, so a disabled fieldset also disables them.
const disabled = (el) => el.disabled || !!el.closest("fieldset[disabled]");
const isOpen = () => state().settingsOpen;
/** The button that has the focus, which is the one Enter presses. */
const focused = () => win.document.activeElement?.textContent;

const el = win.document.createElement("div");
body.appendChild(el);
const root = createRoot(el);
await act(async () => root.render(createElement(App)));
await act(async () => { await state().refreshCatalog(); });

const keyInput = () => body.querySelector('input[type="password"]');
const urlInput = () => body.querySelector('input[placeholder="https://api.example.com/v1"]');
/** Edit the provider as `edit` says, start a save that waits, leave (discarding) and come back before the reply. */
const returnDuringSave = async (edit = () => type(nameInput(), "  Renamed  ")) => {
  await choose("One");
  await edit();
  const save = hold("saveProvider");
  await click(button("Save provider"));
  await click(button("General"));
  await answer(true);
  await choose("One");
  return save;
};
/** What "Save provider" sends for provider one. */
const savedInput = (name, baseUrl, apiKey = undefined) => ({
  id: "p1", name, kind: "openai_chat", baseUrl, authMode: "api_key",
  claudeConfigDir: undefined, grokHome: undefined, geminiHome: undefined, anthropicConfigDir: undefined, anthropicProfile: undefined,
  apiKey,
});
/**
 * Edit as `before` says and save, leave, come back before the reply and edit as `edit` says. Once the
 * reply has come: what the next save sends, and what the form showed before it.
 */
const saveAfterReturning = async (edit, before = () => type(nameInput(), "  Renamed  ")) => {
  const save = await returnDuringSave(before);
  await edit();
  const sent = [];
  const backend = t.saveProvider;
  t.saveProvider = (input) => (sent.push(input), backend(input));
  try {
    await save.finish();
    const shown = [nameInput().value, urlInput().value, keyInput().value, unsaved()];
    await click(button("Save provider"));
    return { sent, shown };
  } finally {
    t.saveProvider = backend;
  }
};

const regressions = {
  async otherAccount() {
    await choose("Chat account");
    const switchAccount = () => click(button("Use a different ChatGPT account"));
    const failed = hold("chatgptUseOtherAccount");
    await switchAccount();
    assert.ok(disabled(nameInput()), "provider fields are disabled while switching accounts");
    assert.ok(disabled(button("Save provider")), "provider save is disabled while switching accounts");
    await failed.fail("Could not switch accounts");
    assert.ok(body.textContent.includes("Could not switch accounts"));
    assert.equal(disabled(nameInput()), false, "provider fields unlock after a failed account switch");

    const refresh = Promise.withResolvers();
    t.beforeRefreshCatalog = () => refresh.promise;
    const saved = hold("chatgptUseOtherAccount");
    await switchAccount();
    await saved.finish();
    assert.ok(disabled(nameInput()), "provider fields stay disabled until the new account can open");
    t.beforeRefreshCatalog = null;
    await act(async () => refresh.resolve());
    assert.deepEqual([title(), disabled(nameInput())], ["Other chat account", false], "the new account opens unlocked");
  },
  async lateModel() {
    await choose("One");
    const manual = body.querySelector('input[placeholder^="or type a model id"]');
    const added = Promise.withResolvers();
    t.beforeSaveModel = () => added.promise;
    await type(manual, "late-model");
    await act(async () => manual.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    await click(button("General"));
    await act(async () => added.resolve());
    t.beforeSaveModel = null;
    assert.deepEqual(
      [title(), !!body.querySelector('aside button[title="late-model"]')],
      ["General", true],
      "a late model appears in the sidebar without opening",
    );
  },
  async lateModelWithDraft() {
    await choose("One");
    const manual = body.querySelector('input[placeholder^="or type a model id"]');
    const added = Promise.withResolvers();
    t.beforeSaveModel = () => added.promise;
    await type(manual, "late-model");
    await act(async () => manual.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    await choose("Two");
    await type(nameInput(), "Two draft");
    const asks = t.confirms.length;
    await act(async () => added.resolve());
    t.beforeSaveModel = null;
    assert.deepEqual(
      [title(), nameInput().value, unsaved(), state().settingsDirty, t.confirms.length, state().confirm],
      ["Two", "Two draft", 1, true, asks, null],
      "a late model reply on another page that has a draft asks nothing, and leaves the page and the draft",
    );
    assert.ok(body.querySelector('aside button[title="late-model"]'), "the late model is in the sidebar");
  },
  async returnClean() {
    const save = await returnDuringSave();
    await save.finish();
    assert.deepEqual([title(), nameInput().value, unsaved()], ["Renamed", "Renamed", 0], "a clean returning form shows the saved name");
  },
  async returnDirty() {
    const save = await returnDuringSave();
    await type(nameInput(), "New draft");
    await save.finish();
    assert.deepEqual([title(), nameInput().value, unsaved()], ["Renamed", "New draft", 1], "a returning form keeps its draft");
    await type(nameInput(), "One");
    assert.equal(unsaved(), 1, "the old stored name is now an unsaved edit");
    await type(nameInput(), "Renamed");
    assert.deepEqual([unsaved(), state().settingsDirty], [0, false], "the draft is compared with the newly stored name");
  },
  async returnEditedUrl() {
    const { sent, shown } = await saveAfterReturning(() => type(urlInput(), "https://edited/v1"));
    assert.deepEqual(sent, [savedInput("Renamed", "https://edited/v1")], "the next save sends the saved name, not the old one");
    assert.deepEqual(shown, ["Renamed", "https://edited/v1", "", 1], "the name takes its saved value; only the edited URL is unsaved");
  },
  async returnEditedName() {
    const { sent, shown } = await saveAfterReturning(
      () => type(nameInput(), "Draft"),
      async () => {
        await type(nameInput(), "  Renamed  ");
        await type(urlInput(), "https://renamed/v1");
      },
    );
    assert.deepEqual(sent, [savedInput("Draft", "https://renamed/v1")], "the next save sends the edit, and the other field as stored");
    assert.deepEqual(shown, ["Draft", "https://renamed/v1", "", 1], "the URL takes its saved value; only the edited name is unsaved");
  },
  async returnWithKey() {
    const { sent, shown } = await saveAfterReturning(() => type(keyInput(), "typed-key"));
    assert.deepEqual(sent, [savedInput("Renamed", "https://one/v1", "typed-key")], "the next save sends the saved name with the typed key");
    assert.deepEqual(shown, ["Renamed", "https://one/v1", "typed-key", 1], "the typed key stays, and is the one unsaved change");
  },
  async changedElsewhereAfterSave() {
    await choose("One");
    await type(nameInput(), "Renamed");
    // The save works, but the refresh that follows it never answers.
    t.beforeRefreshCatalog = () => new Promise(() => {});
    await click(button("Save provider"));
    t.beforeRefreshCatalog = null;
    assert.deepEqual([nameInput().value, unsaved()], ["Renamed", 0], "the save is shown before the refresh");
    t.providers = t.providers.map((p) => (p.id === "p1" ? { ...p, name: "Elsewhere" } : p));
    await act(async () => { await state().refreshCatalog(); });
    assert.deepEqual([nameInput().value, unsaved()], ["Elsewhere", 0], "a saved field takes the newer stored value");
  },
  async lateProvider() {
    await click(button("+ Add provider"));
    await click(button("OpenRouter"));
    const save = hold("saveProvider");
    await click(button("Add provider"));
    await click(button("General"));
    await answer(true);
    await save.finish();
    sidebar("OpenRouter");
    assert.equal(title(), "General", "a late Add provider reply leaves the current page open");
  },
  async removeWithDraft() {
    await choose("Two");
    await type(keyInput(), "replacement-key");
    await click(button("Remove key"));
    assert.equal(keyInput().placeholder, "optional for local servers", "the stored key was removed");
    assert.deepEqual([keyInput().value, unsaved(), state().settingsDirty], ["replacement-key", 1, true], "removing the stored key keeps the unsaved key");
  },
};

const requested = process.argv[2];
if (requested) assert.ok(Object.hasOwn(regressions, requested), `unknown scenario: ${requested}`);
for (const [name, run] of Object.entries(regressions)) {
  if (requested && requested !== name) continue;
  await run();
  console.log(`providerSave.selftest: ${name}: ok`);
  if (requested) process.exit(0);
  await act(async () => state().setSettingsOpen(false));
  Object.assign(t, { providers: [P1, P2, CHATGPT], accountCalls: [], models: [], toasts: [], confirms: [] });
  await act(async () => {
    await state().refreshCatalog();
    state().setSettingsOpen(true);
  });
}

// Labels, and a page that starts clean.
await choose("One");
await settle();
assert.equal(title(), "One");
assert.ok(button("Save provider"), "an existing provider's button names what it saves");
assert.ok(button("Save headers and parameters"), "the extras button names what it saves");
assert.deepEqual([unsaved(), state().settingsDirty], [0, false], "a page as loaded is clean");

// Each editor reports its own edits; choosing the page that is already open changes nothing.
await type(nameInput(), "Onex");
assert.deepEqual([unsaved(), state().settingsDirty], [1, true], "a typed name is unsaved");
await type(headerValue(1), "secret");
assert.equal(unsaved(), 2, "the extras report their own edit");
let asks = t.confirms.length;
await choose("One");
assert.deepEqual([t.confirms.length, nameInput().value], [asks, "Onex"], "choosing the open provider again asks nothing and keeps the edits");

// "Save provider" saves the provider only: the extras rows stay, and still read as unsaved.
await type(nameInput(), "  Onex  ");
const providerSave = hold("saveProvider");
await click(button("Save provider"));
assert.ok(disabled(nameInput()), "provider fields are disabled while saving");
assert.ok(disabled(button("Save provider")), "provider save is disabled while saving");
await providerSave.finish();
assert.equal(disabled(nameInput()), false, "provider fields are enabled after saving");
assert.equal(disabled(button("Save provider")), false, "provider save is enabled after saving");
assert.equal(nameInput().value, "Onex", "the form shows the name as stored");
assert.equal(headerValue(1).value, "secret", "the extras rows are kept");
assert.deepEqual([unsaved(), state().settingsDirty, t.confirms.length], [1, true, asks], "after that save only the extras are unsaved, and nothing asked");

// The extras' own save clears them alone.
await type(nameInput(), "Onex2");
const extrasSave = hold("setProviderExtras");
await click(button("Save headers and parameters"));
assert.ok(disabled(headerValue(1)), "header fields are disabled while saving");
assert.ok(disabled(button("Add header")), "adding a header is disabled while saving");
await extrasSave.finish();
assert.equal(disabled(headerValue(1)), false, "header fields are enabled after saving");
assert.equal(disabled(button("Add header")), false, "adding a header is enabled after saving");
assert.deepEqual([unsaved(), state().settingsDirty], [1, true], "the extras are saved; the name is still unsaved");
assert.equal(t.toasts.at(-1), "Headers and parameters saved");
assert.equal(headerValue(1).value, "", "a saved row shows a blank value again");

// Leaving asks, with the one question; Cancel keeps the page and its edits.
const chooseTwo = () => choose("Two");
await chooseTwo();
assert.equal(focused(), "Cancel", "Enter keeps the edits");
const discard = await answer(false);
assert.deepEqual(
  [discard.title, discard.body, discard.confirmLabel, discard.danger],
  ["Discard unsaved changes?", "Your changes on this page have not been saved.", "Discard", true],
);
assert.deepEqual([title(), nameInput().value, state().settingsDirty], ["Onex", "Onex2", true], "Cancel keeps the page and its edits");
await chooseTwo();
await answer(true);
assert.deepEqual([title(), nameInput().value, state().settingsDirty], ["Two", "Two", false], "Discard leaves, and the new page is clean");

// Escape asks while there are edits, and closes without a question when there are none.
await type(nameInput(), "Twos");
await escape();
await answer(false);
assert.ok(isOpen(), "Cancel keeps Settings open");
await escape();
await answer(true);
assert.deepEqual([isOpen(), state().settingsDirty], [false, false], "Discard closes Settings, and nothing stays dirty");

await act(async () => state().setSettingsOpen(true));
assert.equal(title(), "General", "Settings opens on General");
asks = t.confirms.length;
await escape();
assert.deepEqual([isOpen(), t.confirms.length], [false, asks], "Escape closes clean Settings without a question");

// The close button and a click outside ask too. (The provider is "Onex" since the save above renamed it.)
await act(async () => state().setSettingsOpen(true));
await choose("Onex");
await type(nameInput(), "Changed");
await click(body.querySelector('button[aria-label="Close"]'));
await answer(false);
assert.ok(isOpen(), "Cancel at the close button keeps Settings open");
await click(body.querySelector("main").parentElement.parentElement);
await answer(true);
assert.equal(isOpen(), false, "Discard at a click outside closes Settings");

// "+ Add provider" is another way off the page.
await act(async () => state().setSettingsOpen(true));
await choose("Onex");
assert.equal(nameInput().value, "Onex", "edits were thrown away with the page");
await type(nameInput(), "Changed");
await click(button("+ Add provider"));
await answer(false);
assert.equal(title(), "Onex");
await click(button("+ Add provider"));
await answer(true);
assert.deepEqual([title(), unsaved(), state().settingsDirty], ["New provider", 0, false], "the new provider's page is clean");

// Adding a provider moves to it without a question.
assert.ok(button("Add provider"), "a new provider keeps its own button");
await click(button("OpenRouter"));
assert.equal(unsaved(), 1, "a preset fills the empty form, which is a change");
asks = t.confirms.length;
await click(button("Add provider"));
await settle();
assert.deepEqual([t.confirms.length, title(), state().settingsDirty], [asks, "OpenRouter", false], "the new provider opens with no question");
assert.ok(button("Save provider"), "it now has an existing provider's button");

// "Delete provider" asks its own question only, with edits on the page.
await type(nameInput(), "Other");
await click(button("Delete provider"));
assert.equal(focused(), state().confirm.confirmLabel, "other questions still focus their confirm button");
const del = await answer(true);
assert.deepEqual([del.title, t.confirms.length], ["Delete provider?", asks + 1], "only the delete's own question");
assert.deepEqual([title(), state().settingsDirty], ["New provider", false]);

// A link that asks for another section is guarded like a sidebar click.
await choose("Onex");
await type(nameInput(), "Linked");
await act(async () => useStore.setState({ settingsSection: "roles" }));
await answer(false);
assert.deepEqual([title(), state().settingsSection], ["Onex", null], "Cancel keeps the page; the request is used up");
await act(async () => useStore.setState({ settingsSection: "roles" }));
await answer(true);
assert.equal(title(), "Session roles");

// A pending save can refresh the sidebar after leaving without replacing Two's draft.
await choose("Onex");
await type(nameInput(), "  Onex  ");
const lateSave = hold("saveProvider");
await click(button("Save provider"));
await chooseTwo();
await answer(true);
await type(nameInput(), "Two draft");
await lateSave.finish();
assert.deepEqual(
  [title(), nameInput().value, unsaved(), state().settingsDirty],
  ["Two", "Two draft", 1, true],
  "a late save leaves Two open with its draft",
);
await choose("Onex");
await answer(true);

// A model typed on the page opens once it is added; with edits on the page, that asks first.
await choose("Onex");
const manual = () => body.querySelector('input[placeholder^="or type a model id"]');
const enter = () => act(async () => {
  manual().dispatchEvent(new win.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
});
asks = t.confirms.length;
await type(manual(), "model-a");
await enter();
await settle();
assert.deepEqual([t.confirms.length, title()], [asks, "Model"], "a model added from the page opens with no question while the page is clean");
await choose("Onex");
await type(nameInput(), "With models");
await type(manual(), "model-b");
await enter();
await settle();
await answer(false);
assert.deepEqual([title(), nameInput().value], ["Onex", "With models"], "Cancel keeps the provider page");
await click(body.querySelector('aside button[title="model-b"]'));
await answer(true);
assert.equal(title(), "Model", "Discard opens the model from the sidebar");

// A question that takes the place of another focuses its own button: the added model asks to leave while
// "Delete provider?" is still open.
await choose("Onex");
await type(nameInput(), "With models");
const added = Promise.withResolvers();
t.beforeSaveModel = () => added.promise;
await type(manual(), "model-c");
await enter();
await click(button("Delete provider"));
assert.equal(focused(), state().confirm.confirmLabel);
await act(async () => added.resolve());
await settle();
assert.equal(state().confirm?.confirmLabel, "Discard", "the leave question is the one shown now");
assert.equal(focused(), "Cancel", "Enter keeps the edits there too");
await answer(true);
t.beforeSaveModel = null;

// Unsaved extras do not outlive their editor: after "Delete provider" nothing asks.
t.extras.p1 = { headers: ["api-key"], query: [] };
await choose("Onex");
await settle();
await type(headerValue(1), "secret");
assert.equal(state().settingsDirty, true, "an edited extra makes the page dirty");
await click(button("Delete provider"));
asks = t.confirms.length;
await answer(true);
assert.equal(state().settingsDirty, false, "the page is clean once its provider is gone");
await choose("Two");
assert.equal(t.confirms.length, asks, "the next choice asks nothing");

// Removing a key uses the same lock and handles errors without discarding edits.
await type(nameInput(), "  Two  ");
const failedRemoval = hold("saveProvider");
await click(button("Remove key"));
assert.ok(disabled(nameInput()), "provider fields are disabled while removing a key");
assert.ok(disabled(button("Remove key")), "Remove key is disabled while removing a key");
await failedRemoval.fail("Could not remove key");
assert.equal(t.toasts.at(-1), "Could not remove key", "a removal error is shown");
assert.deepEqual([disabled(nameInput()), nameInput().value, unsaved()], [false, "  Two  ", 1]);
const removal = hold("saveProvider");
await click(button("Remove key"));
await removal.finish();
assert.deepEqual([disabled(nameInput()), nameInput().value, unsaved()], [false, "Two", 0]);
assert.equal(body.querySelector('input[type="password"]').placeholder, "optional for local servers");

await choose("Chat account");
await type(nameInput(), "Chat draft");
const otherAccount = () => click(button("Use a different ChatGPT account"));
const accountSave = hold("chatgptUseOtherAccount");
await otherAccount();
assert.equal(state().confirm?.confirmLabel, "Discard", "a dirty account switch asks before creating anything");
await answer(false);
assert.equal(accountSave.started(), false, "Cancel makes no backend call");
assert.deepEqual([t.accountCalls, title(), nameInput().value, unsaved()], [[], "Chat account", "Chat draft", 1]);
await otherAccount();
await answer(true);
assert.equal(accountSave.started(), true, "Discard starts the backend call");
assert.equal(title(), "Chat account", "the account page stays open until the reply");
await accountSave.finish();
assert.deepEqual([t.accountCalls, title(), unsaved(), state().settingsDirty], [["chat"], "Other chat account", 0, false]);

console.log("providerSave.selftest: ok");
// The DOM and the bundler keep handles open; every check above has run.
process.exit(0);
