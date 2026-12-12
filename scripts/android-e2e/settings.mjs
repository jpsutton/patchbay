// Settings scenarios use the debug WebView like the other phone checks. Only
// the host fixture and verification use the daemon API. All phone edits go
// through the actual controls, including blur and the native radio groups.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { clickButton, until } from "./phone.mjs";

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Evaluated inside the WebView. Resolve controls by their visible or accessible
// labels so a missing control fails instead of passing on stored values alone.
async function settingsUI(action, changes) {
  const summary = (name) => [...document.querySelectorAll("summary")].find((s) => s.textContent.trim() === name);
  if (!summary("Appearance")) return false;
  for (const group of ["Appearance", "Chat and replies", "Code notices"]) {
    const header = summary(group);
    if (!header) throw new Error("Missing settings group " + group);
    if (!header.parentElement.open) header.click();
  }
  const radio = (name) => document.querySelector('[role="radiogroup"][aria-label="' + name + '"]');
  const toggle = (name) => [...document.querySelectorAll("label")].find((l) => l.textContent.startsWith(name))?.querySelector("input");
  const controls = {
    theme: radio("Theme"),
    textSize: radio("Text size"),
    iconSize: radio("Icon size"),
    defaultSystemPrompt: document.querySelector('textarea[aria-label="Default system prompt"]'),
    expandReasoning: toggle("Expand reasoning by default"),
    textToolCallNotice: toggle("Notice for tool calls written as text"),
    stallNoticeMinutes: document.querySelector('input[aria-label="Flag quiet tools after (minutes)"]'),
  };
  for (const [key, field] of Object.entries(controls)) {
    if (!field || !field.getClientRects().length) throw new Error("Missing or hidden setting " + key);
  }
  if (action === "appearance") {
    const root = document.documentElement;
    const group = summary("Appearance").parentElement;
    group.scrollIntoView({ block: "center" });
    return {
      theme: root.dataset.theme,
      font: parseFloat(getComputedStyle(root).fontSize),
      icon: document.querySelector('button[aria-label="Close"] svg').getBoundingClientRect().width,
      background: getComputedStyle(document.body).backgroundColor,
      overflow: group.scrollWidth - group.clientWidth,
    };
  }
  if (action === "edit") {
    for (const [key, value] of Object.entries(changes)) {
      const field = controls[key];
      if (field.matches('[role="radiogroup"]')) {
        field.querySelector('input[value="' + value + '"]').click();
      } else if (field.type === "checkbox") {
        if (field.checked !== value) field.click();
      } else {
        field.focus();
        Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), "value").set.call(field, String(value));
        field.dispatchEvent(new Event("input", { bubbles: true }));
        // A real keystroke and focus change are separate events. Let React
        // commit the draft before blur. The next click still follows blur immediately.
        await new Promise((resolve) => setTimeout(resolve, 0));
        field.blur();
      }
    }
    return true;
  }
  return Object.fromEntries(Object.entries(controls).map(([key, field]) => {
    if (field.matches('[role="radiogroup"]')) return [key, field.querySelector(":checked")?.value];
    if (field.type === "checkbox") return [key, field.checked];
    return [key, key === "stallNoticeMinutes" ? Number(field.value) : field.value];
  }));
}

const ui = (ctx, action, patch) => ctx.page.evalJs(`(${settingsUI})(${JSON.stringify(action)}, ${JSON.stringify(patch)})`);

async function openSettings(ctx, restart = false) {
  if (restart) await ctx.restart();
  // A freshly attached headless WebView can be visible without DOM focus.
  // Without focus, blur does not fire and a draft never reaches the backend.
  await ctx.page.send("Emulation.setFocusEmulationEnabled", { enabled: true });
  await until("phone settings", 15000, () => ctx.page.evalJs(`(() => {
    if (document.querySelector('textarea[aria-label="Default system prompt"]')) return true;
    const button = document.querySelector('[aria-label="Settings"]') || document.querySelector('[aria-label="Back"]');
    button?.click();
    return false;
  })()`));
  await until("connected gateway", 30000, async () => (await ctx.page.text()).includes("Connected through"));
  return ui(ctx, "read");
}

async function expectSettings(ctx, expected) {
  await until("saved phone settings", 15000, async () => {
    const actual = await ui(ctx, "read");
    for (const [key, value] of Object.entries(expected)) assert.equal(actual[key], value, key);
    return true;
  });
}

async function edit(ctx, patch) {
  const before = await ui(ctx, "read");
  await ui(ctx, "edit", patch);
  await expectSettings(ctx, patch);
  // A field can show a draft while its blur save is still pending. Wait for
  // the native backend before force-stopping, without writing through IPC.
  await until("native preferences saved", 10000, async () => {
    const saved = await ctx.page.evalJs('window.__TAURI_INTERNALS__.invoke("get_preferences")');
    for (const [key, value] of Object.entries(patch)) {
      // Unchanged defaults need not have an entry in the sparse phone document.
      if (before[key] !== value) assert.equal(saved[key], value, "native " + key);
    }
    return true;
  });
}

async function restartAndCheck(ctx, expected) {
  await openSettings(ctx, true);
  await expectSettings(ctx, expected);
}

async function withHost(ctx, test) {
  const client = await ctx.daemon();
  try {
    const original = await client.call("get_preferences");
    try {
      await test(client, original);
    } finally {
      await client.call("set_preferences", { prefs: original });
    }
  } finally {
    client.close();
  }
}

async function checkNewChat(ctx, client, prompt) {
  const before = new Set((await client.call("list_conversations")).map((c) => c.id));
  await ctx.page.evalJs(`document.querySelector('button[aria-label="Close"]').click()`);
  await until("Chats", 5000, () => ctx.page.evalJs(clickButton("Chats", true)));
  await until("New chat", 5000, () => ctx.page.evalJs(clickButton("New chat", true)));
  await ctx.send("Settings prompt check");
  await until("new chat with the expected system prompt", 20000, async () => {
    const chat = (await client.call("list_conversations")).find((c) => !before.has(c.id));
    if (!chat) return false;
    // A new conversation starts with no prompt. Wait for the actual turn
    // before checking, or the explicit-empty case could pass prematurely.
    const messages = await client.call("list_messages", { conversationId: chat.id });
    return messages.some((m) => m.role === "assistant" && m.content) && (chat.systemPrompt ?? "") === prompt;
  });
}

export const settingsScenarios = [
  {
    name: "settings-persistence",
    note: "all six newly exposed preferences survive an app restart",
    async run(ctx) {
      const start = await openSettings(ctx);
      const patch = {
        theme: start.theme === "dark" ? "light" : "dark",
        textSize: start.textSize === "large" ? "small" : "large",
        expandReasoning: !start.expandReasoning,
        textToolCallNotice: !start.textToolCallNotice,
        defaultSystemPrompt: "Phone " + crypto.randomUUID(),
        stallNoticeMinutes: start.stallNoticeMinutes === 17 ? 0 : 17,
      };
      await edit(ctx, patch);
      await restartAndCheck(ctx, patch);
    },
  },
  {
    name: "settings-rapid",
    note: "a prompt blur followed immediately by a toggle and timer edit loses no change",
    async run(ctx) {
      const start = await openSettings(ctx);
      const patch = {
        defaultSystemPrompt: "Rapid " + crypto.randomUUID(),
        expandReasoning: !start.expandReasoning,
        stallNoticeMinutes: start.stallNoticeMinutes === 0 ? 1440 : 0,
      };
      // No wait between the prompt blur and toggle. Check all writes after restart.
      await edit(ctx, patch);
      await restartAndCheck(ctx, patch);
    },
  },
  {
    name: "settings-isolation",
    note: "phone preferences remain local even for keys the desktop syncs",
    async run(ctx) {
      await withHost(ctx, async (client, host) => {
        await openSettings(ctx);
        const patch = {
          theme: host.theme === "dark" ? "light" : "dark",
          expandReasoning: !host.expandReasoning,
          textToolCallNotice: !host.textToolCallNotice,
          defaultSystemPrompt: "Only on this phone",
          stallNoticeMinutes: host.stallNoticeMinutes === 27 ? 28 : 27,
          textSize: host.textSize === "large" ? "small" : "large",
        };
        // Force real transitions even when run after another settings test.
        await edit(ctx, Object.fromEntries(Object.keys(patch).map((k) => [k, host[k]])));
        await edit(ctx, patch);
        await restartAndCheck(ctx, patch);
        const after = await client.call("get_preferences");
        for (const key of Object.keys(patch)) assert.equal(after[key], host[key], "Host changed: " + key);
      });
    },
  },
  {
    name: "settings-appearance",
    note: "theme, font and icon size visibly change without horizontal overflow",
    async run(ctx) {
      await openSettings(ctx);
      const views = [];
      for (const [theme, size] of [["light", "small"], ["dark", "large"]]) {
        await edit(ctx, { theme, textSize: size, iconSize: size });
        const view = await ui(ctx, "appearance");
        assert.equal(view.theme, theme);
        assert.equal(view.overflow, 0);
        views.push(view);
        await pause(350);
        const png = execFileSync("adb", ["exec-out", "screencap", "-p"], { maxBuffer: 8 * 1024 * 1024 });
        writeFileSync(join(dirname(ctx.seedFile), "shots", "settings-" + theme + ".png"), png);
      }
      assert.ok(views[1].font > views[0].font && views[1].icon > views[0].icon, JSON.stringify(views));
      assert.notEqual(views[1].background, views[0].background);
    },
  },
  {
    name: "settings-prompt",
    note: "inherit, override, clear and restore a gateway prompt, then use it in a new chat",
    async run(ctx) {
      await withHost(ctx, async (client, host) => {
        const setHost = (defaultSystemPrompt) => client.call("set_preferences", { prefs: { ...host, defaultSystemPrompt } });
        const restore = async () => {
          await until("restore computer prompt", 5000, () => ctx.page.evalJs(clickButton("Use computer’s prompt", true)));
          await until("prompt reset saved", 5000, async () => (await ctx.page.text()).includes("Phone override removed"));
        };
        await setHost("Gateway A");
        await openSettings(ctx);
        await restore();
        await restartAndCheck(ctx, { defaultSystemPrompt: "Gateway A" });
        await edit(ctx, { stallNoticeMinutes: 19 });
        await setHost("Gateway B");
        await restartAndCheck(ctx, { defaultSystemPrompt: "Gateway B" });
        await edit(ctx, { defaultSystemPrompt: "Phone override" });
        await restartAndCheck(ctx, { defaultSystemPrompt: "Phone override" });
        await checkNewChat(ctx, client, "Phone override");
        await openSettings(ctx);
        await edit(ctx, { defaultSystemPrompt: "" });
        await restartAndCheck(ctx, { defaultSystemPrompt: "" });
        await checkNewChat(ctx, client, "");
        await openSettings(ctx);
        await restore();
        await expectSettings(ctx, { defaultSystemPrompt: "Gateway B" });
        await checkNewChat(ctx, client, "Gateway B");
      });
    },
  },
];
