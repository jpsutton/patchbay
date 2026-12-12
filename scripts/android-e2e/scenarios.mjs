#!/usr/bin/env node
// Scripted checks of Patchbay Remote in the emulator, against the node `up` started. They read the
// phone's own DOM over the DevTools protocol, so a passing run means the screen showed it.
//
//   scenarios.mjs --seed FILE --src DIR [--only a,b]     (--list prints the names)
//
// A scenario that needs code the checked-out source does not have is SKIPPED, not failed, so the
// same suite runs on every branch. Exit 1 when any scenario FAILED, or when --only names no
// scenario at all; skipped ones are not a failure. `adb` picks the device from ANDROID_SERIAL.
// Needs Node 22 or newer.

import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { adb, attach, clickButton, until } from "./phone.mjs";
import { settingsScenarios } from "./settings.mjs";
import { connect } from "./daemon.mjs";

const APP = "dev.patchbay.remote";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const J = JSON.stringify;

const args = Object.fromEntries(
  process.argv
    .slice(2)
    .reduce((a, v, i, all) => (v.startsWith("--") ? [...a, [v.slice(2), all[i + 1]?.startsWith("--") || all[i + 1] == null ? "1" : all[i + 1]]] : a), []),
);

/** True when `file` exists in the checked-out source and, if given, contains `text`. */
const source = (file, text) => {
  const p = join(args.src ?? ".", file);
  return existsSync(p) && (text == null || readFileSync(p, "utf8").includes(text));
};

// ---- things done in the page ----

const click = (page, sel) => page.evalJs(`(() => { const e = document.querySelector(${J(sel)}); if (!e || e.disabled) return false; e.click(); return true; })()`);
const clickText = (page, text) =>
  page.evalJs(`(() => { const want = ${J(text)}; const e = [...document.querySelectorAll('*')].find((x) => x.children.length === 0 && x.textContent.trim() === want); if (!e) return false; e.click(); return true; })()`);
const setComposer = (page, value) =>
  page.evalJs(`(() => { const el = document.querySelector('textarea'); if (!el) return false; Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(el, ${J(value)}); el.dispatchEvent(new Event('input', { bubbles: true })); return true; })()`);
const waitText = (page, what, re, ms = 30_000) => until(what, ms, async () => re.test(await page.text()));
const waitFor = (page, what, sel, ms = 30_000) => until(what, ms, () => page.evalJs(`!!document.querySelector(${J(sel)})`));
const labels = (page) =>
  page.evalJs(`[...document.querySelectorAll('[aria-label^="Reorder "]')].map((e) => e.getAttribute('aria-label').slice(8))`);

async function main(page) {
  await until("the Chats and Code lists", 60_000, async () => /\bChats\b/.test(await page.text()) && /\bCode\b/.test(await page.text()));
  return page;
}

/** Back to the lists, then into the seeded session. */
async function openSession(ctx, title = ctx.seed.session.title) {
  const { page } = ctx;
  for (let i = 0; i < 4 && (await page.evalJs(`!!document.querySelector('[aria-label="Back"]')`)); i++) {
    await click(page, '[aria-label="Back"]');
    await sleep(500);
  }
  await until("the Code tab", 10_000, () => page.evalJs(clickButton("Code", false)));
  await until(`"${title}" in the list`, 15_000, () => clickText(page, title));
  await waitFor(page, "the composer", "textarea", 20_000);
}

async function send(ctx, text) {
  await until("the composer", 10_000, () => setComposer(ctx.page, text));
  await until("Send", 5_000, () => click(ctx.page, '[aria-label="Send"]'));
}

/** One finger down, a slow drag, one finger up, in the page's own pixels. */
async function drag(page, from, to) {
  const touch = (type, p) => page.send("Input.dispatchTouchEvent", { type, touchPoints: p ? [{ x: p.x, y: p.y }] : [] });
  await touch("touchStart", from);
  await sleep(600);
  for (let i = 1; i <= 14; i++) {
    await touch("touchMove", { x: from.x + ((to.x - from.x) * i) / 14, y: from.y + ((to.y - from.y) * i) / 14 });
    await sleep(40);
  }
  await sleep(300);
  await touch("touchEnd");
}


// ---- turns the phone is not watching ----

/** A daemon-side client, as a desktop window or the CLI would be. */
async function daemon(ctx) {
  if (!args.ws || !args["token-file"]) throw new Error("--ws and --token-file are needed to drive the node");
  return connect(args);
}

/** One prompt through the node, then wait until the agent is idle again. */
async function nodeTurn(c, id, text) {
  await c.call("code_prompt", { id, text, attachmentIds: [], mentions: [], promptId: crypto.randomUUID(), force: false });
  await sleep(1500);
  await until(`the turn "${text}" to end`, 90_000, async () => !(await c.call("code_attach", { id })).busy);
}

/**
 * Three turns; the phone sees the first and goes back to the list, the node runs two more, and the
 * phone opens the session again: it must show all of them. `saved`: a window saved the transcript
 * after the first turn, as the desktop does, and none was open after that.
 */
async function awayAndBack(ctx, title, saved) {
  const c = await daemon(ctx);
  try {
    const known = await c.call("list_code_sessions");
    const cwd = known.find((x) => x.title === ctx.seed.session.title)?.cwd;
    const models = await c.call("list_models");
    const model = models.find((m) => m.modelId === "mock-agent");
    if (!cwd || !model) throw new Error("the seeded session or the mock agent model is missing");
    const s = await c.call("create_code_session", { cwd, modelRef: model.id, agent: ctx.seed.session.agent ?? "patchbay" });
    await c.call("update_code_session", { id: s.id, title });
    await c.call("code_start", { id: s.id });
    await openSession(ctx, title);
    await send(ctx, "AWAY-ONE");
    await until("the first turn's reply", 60_000, async () => ((await ctx.page.text()).match(/AWAY-ONE/g) ?? []).length >= 2);
    await until("the first turn to end", 30_000, async () => !(await c.call("code_attach", { id: s.id })).busy);
    if (saved) {
      // What a desktop window writes at the end of a turn: its view, and the point of the last event it applied.
      const through = (await c.call("code_attach", { id: s.id, catchUp: true })).point;
      const entries = [
        { kind: "user", text: "AWAY-ONE" },
        { kind: "agent", text: "AWAY-ONE" },
      ];
      await c.call("save_code_transcript", { id: s.id, json: JSON.stringify({ v: 1, through, entries, toolCalls: {} }) });
    }
    // Back to the list: the phone stops following the session.
    for (let i = 0; i < 4 && (await ctx.page.evalJs(`!!document.querySelector('[aria-label="Back"]')`)); i++) {
      await click(ctx.page, '[aria-label="Back"]');
      await sleep(500);
    }
    await nodeTurn(c, s.id, "AWAY-TWO");
    await nodeTurn(c, s.id, "AWAY-THREE");
    await openSession(ctx, title);
    const want = ["AWAY-ONE", "AWAY-TWO", "AWAY-THREE"];
    await until("all three turns on the phone", 20_000, async () => {
      const t = await ctx.page.text();
      return want.every((w) => t.includes(w));
    }).catch(async (e) => {
      const t = await ctx.page.text();
      throw new Error(`${e.message}; the phone shows: ${want.map((w) => `${w}=${t.includes(w)}`).join(" ")}`);
    });
  } finally {
    c.close();
  }
}

// Older phones stored drag order locally. Current phones retain which project
// groups are collapsed. Check the supported behavior on each checkout.
const localReorder = source("src/remote/CodeSessionList.tsx", "Reorder ");

async function checkProjectCollapse(ctx) {
  const alpha = `[...document.querySelectorAll('button[aria-expanded]')].find(b => b.querySelector('span')?.textContent === 'alpha-app')`;
  const expectGroup = (expanded) => until("alpha-app " + (expanded ? "expanded" : "collapsed"), 20000, async () => {
    const state = await ctx.page.evalJs(`(${alpha})?.getAttribute("aria-expanded")`);
    const text = await ctx.page.text();
    return state === String(expanded) && text.includes("Beta one") &&
      ["Alpha one", "Alpha two"].every((title) => text.includes(title) === expanded);
  });
  // Start expanded even when repeating the check on a running stack.
  await until("alpha-app project", 20000, () => ctx.page.evalJs(`!!(${alpha})`));
  await ctx.page.evalJs(`(${alpha})?.closest('[aria-expanded="false"]')?.click()`);
  await expectGroup(true);
  await ctx.page.evalJs(`(${alpha}).click()`);
  await expectGroup(false);
  await sleep(4000); // Android WebView flushes local storage asynchronously.
  await ctx.restart();
  await until("the Code tab", 30000, () => ctx.page.evalJs(clickButton("Code", false)));
  await expectGroup(false);
  await ctx.page.evalJs(`(${alpha}).click()`);
  await expectGroup(true);
}

// ---- the scenarios, in the order they build on each other ----

const scenarios = [
  {
    name: "send-and-ask",
    note: "a Code turn from the phone reaches the host and its permission card shows",
    async run(ctx) {
      await openSession(ctx);
      await send(ctx, "!edit");
      await waitText(ctx.page, "the permission card", /Permission required/);
    },
  },
  {
    name: "message-times",
    needs: () => source("src/components/MessageTime.tsx"),
    note: "messages carry a time on the phone",
    async run(ctx) {
      await waitText(ctx.page, "a message time", /just now|\b\d{1,2}:\d{2}\s?(AM|PM)?\b/i, 10_000);
    },
  },
  {
    name: "edit-after-stop",
    needs: () => source("src/code/CodeView.tsx", "amendAfterStop"),
    note: "Stop on the phone reopens the last message for editing, with Resend",
    async run(ctx) {
      await until("Stop", 10_000, () => click(ctx.page, '[aria-label="Stop"]'));
      await until("Resend", 15_000, () =>
        ctx.page.evalJs(`[...document.querySelectorAll('button')].some((b) => b.textContent.trim() === 'Resend')`),
      );
      const v = await ctx.page.evalJs(`document.querySelector('textarea')?.value ?? ''`);
      if (!v.includes("!edit")) throw new Error(`the edit box holds "${v}", not the stopped message`);
      await until("Cancel", 5_000, () => ctx.page.evalJs(clickButton("Cancel", true)));
    },
  },
  {
    name: "diff-sheet",
    needs: () => source("src/code/CodeView.tsx", "lines added"),
    note: "an allowed edit shows in the phone's Changes sheet with its line counts",
    async run(ctx) {
      await send(ctx, "!edit");
      await waitText(ctx.page, "the permission card", /Permission required/);
      await until("Allow", 10_000, () => ctx.page.evalJs(clickButton("Allow", true)));
      await waitFor(ctx.page, "the Diff chip", '[aria-label^="Diff,"]', 30_000);
      await click(ctx.page, '[aria-label^="Diff,"]');
      await waitText(ctx.page, "the Changes sheet", /Changes[\s\S]*patchbay-test\.txt/);
      await until("Close changes", 5_000, () => click(ctx.page, '[aria-label="Close changes"]'));
    },
  },
  {
    name: "fork",
    needs: () => source("src/code/CodeView.tsx", "Fork from here"),
    note: "Fork from here on the phone opens a new session with the earlier conversation and the message in its composer",
    async run(ctx) {
      const { page } = ctx;
      const title = ctx.seed.session.title;
      await openSession(ctx);
      const forks = () => page.evalJs(`document.querySelectorAll('[aria-label="Fork from here"]').length`);
      // Fork shows only while the agent is idle; the turns before this one may still be ending.
      await until("two Fork from here buttons", 60_000, async () => (await forks()) >= 2);
      const before = await forks();
      const text = await page.evalJs(
        `(() => { const b = [...document.querySelectorAll('[aria-label="Fork from here"]')].pop(); const t = b?.closest('.group')?.querySelector('.whitespace-pre-wrap')?.textContent ?? ''; b?.click(); return t; })()`,
      );
      if (!text) throw new Error("could not read and click the last user message's Fork from here");
      await waitText(page, "the fork toast", /Forked into a new session/);
      const esc = title.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      await waitText(page, "the fork's title", new RegExp(`${esc} \\(fork\\)`));
      await until("the message in the fork's composer", 15_000, async () =>
        (await page.evalJs(`document.querySelector('textarea')?.value ?? ''`)).includes(text.trim()),
      );
      // The fork holds the conversation before that message: one user message fewer.
      await until(`${before - 1} user messages in the fork`, 60_000, async () => (await forks()) === before - 1);
      await setComposer(page, "");
      // Fork session, from the header: the whole conversation, so as many user messages as the source.
      const forkTitle = new RegExp(`${esc} \\(fork\\)`);
      await openSession(ctx);
      await until("the source's Fork from here buttons again", 60_000, async () => (await forks()) === before);
      if (forkTitle.test(await page.text())) throw new Error("the source session already shows a fork's title");
      await until("the Fork session button", 10_000, () => click(page, '[aria-label^="Fork session"]'));
      await waitText(page, "the whole-session fork's title", forkTitle);
      await until(`${before} user messages in the whole-session fork`, 60_000, async () => (await forks()) === before);
      const draft = await page.evalJs(`document.querySelector('textarea')?.value ?? ''`);
      if (draft) throw new Error(`a whole-session fork should open with an empty composer, not "${draft}"`);
      // The scenarios after this one look at the seeded session, not its forks.
      await openSession(ctx);
    },
  },
  {
    name: "session-info",
    needs: () => source("src/code/SessionInfoDialog.tsx"),
    note: "the info dialog shows both session ids; with host info, the host's version and OS",
    async run(ctx) {
      await until("the Session info button", 10_000, () => click(ctx.page, '[aria-label^="Session info"]'));
      await waitText(ctx.page, "the dialog", /Session info[\s\S]*Patchbay session ID/);
      const t = await ctx.page.text();
      const ids = t.match(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g) ?? [];
      if (ids.length < 2) throw new Error(`expected a Patchbay and an agent session id, saw ${ids.length}`);
      if (source("src-tauri/src/lib.rs", "host_info")) {
        await waitText(ctx.page, "the host's Patchbay version and OS", /Patchbay\s+\d+\.\d+\.\d+\s*·\s*(macOS|Linux|Windows)/, 20_000);
      }
      await until("Close", 5_000, () => click(ctx.page, '[aria-label="Close"]'));
    },
  },
  {
    name: "find-in-session",
    needs: () => source("src/components/FindBar.tsx"),
    note: "Find opens from the header button or, when the header is crowded, from More; it counts hits and Esc closes it",
    async run(ctx) {
      const { page } = ctx;
      // Reachable at every header width: the button, else More -> Find in session.
      if (!(await click(page, '[aria-label="Find in session"]'))) {
        await until("the More button", 10_000, () => click(page, '[aria-label="More"]'));
        await until("Find in session in More", 10_000, () => clickText(page, "Find in session"));
      }
      await waitFor(page, "the find box", 'input[aria-label="Find in this session"]');
      await page.evalJs(
        `(() => { const el = document.querySelector('input[aria-label="Find in this session"]'); Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(el, 'e'); el.dispatchEvent(new Event('input', { bubbles: true })); return true; })()`,
      );
      await until("a hit count", 10_000, async () =>
        /^\d+ of \d+$/.test(await page.evalJs(`document.querySelector('[role=status]')?.textContent ?? ''`)),
      );
      await page.evalJs(
        `document.querySelector('input[aria-label="Find in this session"]').dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))`,
      );
      await until("the find box closed", 5_000, async () => !(await page.evalJs(`!!document.querySelector('input[aria-label="Find in this session"]')`)));
    },
  },
  {
    name: localReorder ? "group-and-reorder" : "group-and-collapse",
    needs: () => source("src/remote/CodeSessionList.tsx"),
    note: localReorder
      ? "sessions group by project, a group drags to a new place, and the order survives a restart"
      : "project grouping and a collapsed folder survive restart, and expanding restores its sessions",
    async run(ctx) {
      const { page } = ctx;
      for (let i = 0; i < 4 && (await page.evalJs(`!!document.querySelector('[aria-label="Back"]')`)); i++) {
        await click(page, '[aria-label="Back"]');
        await sleep(500);
      }
      await until("Settings", 10_000, () => click(page, '[aria-label="Settings"]'));
      await until("the grouping switch", 10_000, () =>
        page.evalJs(`(() => { const l = [...document.querySelectorAll('label')].find((x) => x.textContent.includes('Group code sessions by project')); const i = l?.querySelector('input'); if (!i) return false; if (!i.checked) i.click(); return true; })()`),
      );
      await until("Close", 5_000, () => click(page, '[aria-label="Close"]'));
      await until("the Code tab", 10_000, () => page.evalJs(clickButton("Code", false)));
      if (!localReorder) return checkProjectCollapse(ctx);
      await until("three or more project groups", 20_000, async () => (await labels(page)).length >= 3);
      const before = await labels(page);
      const last = before[before.length - 1];
      const at = (name) =>
        page.evalJs(`(() => { const e = [...document.querySelectorAll('[aria-label^="Reorder "]')].find((x) => x.getAttribute('aria-label') === ${J(`Reorder ${name}`)}); if (!e) return null; const r = e.getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; })()`);
      const from = await at(last);
      const to = await at(before[0]);
      if (!from || !to) throw new Error("could not find the group drag handles");
      await drag(page, from, { x: to.x, y: to.y - 20 });
      await until("the group to move to the top", 10_000, async () => (await labels(page))[0] === last);
      const after = await labels(page);
      // The order stays on the phone: stop the app, start it again, look again. The WebView writes its
      // storage a moment after the drag, so a kill in the same second would lose the order, as it would for a user.
      await sleep(4_000);
      await ctx.restart();
      await until("the Code tab", 30_000, () => ctx.page.evalJs(clickButton("Code", false)));
      await until("the groups again", 20_000, async () => (await labels(ctx.page)).length === after.length);
      const kept = await labels(ctx.page);
      if (kept.join("|") !== after.join("|")) throw new Error(`the order was ${after.join(", ")}, after a restart ${kept.join(", ")}`);
    },
  },
  {
    name: "away-and-back",
    needs: () => source("src/remote/RemoteApp.tsx"),
    note: "turns that finish while the phone is on the list are in the transcript when it opens the session again",
    async run(ctx) {
      await awayAndBack(ctx, "E2E away and back", false);
    },
  },
  {
    name: "away-and-back-saved",
    needs: () => source("src/remote/RemoteApp.tsx"),
    note: "the same, when a window saved the transcript after the first turn and none was open for the rest",
    async run(ctx) {
      await awayAndBack(ctx, "E2E away and back, saved", true);
    },
  },
  ...settingsScenarios,
];

async function run() {
  if (args.list) return scenarios.forEach((s) => console.log(`${s.name}\t${s.note}`));
  if (!args.seed) throw new Error("--seed is required");
  const seed = JSON.parse(readFileSync(args.seed, "utf8"));
  const only = args.only ? new Set(args.only.split(",")) : null;
  // A --only that matches nothing would run zero scenarios and exit 0; fail before touching
  // the phone, naming what was asked for.
  if (only && !scenarios.some((s) => only.has(s.name))) {
    throw new Error(`--only matched no scenario; asked for: ${[...only].join(", ")} (scenarios.mjs --list prints the names)`);
  }
  let page = await main(await attach());
  const ctx = {
    seed,
    get page() {
      return page;
    },
    seedFile: args.seed,
    daemon: () => daemon(ctx),
    send: (text) => send(ctx, text),
    async restart() {
      page.done();
      adb("shell", "am", "force-stop", APP);
      adb("shell", "am", "start", "-n", `${APP}/.MainActivity`);
      page = await attach();
      await main(page);
    },
  };
  const results = [];
  try {
    for (const s of scenarios) {
      if (only && !only.has(s.name)) continue;
      if (s.needs && !s.needs()) {
        console.log(`SKIP ${s.name} (this checkout does not have it)`);
        results.push("skip");
        continue;
      }
      const t = Date.now();
      try {
        await s.run(ctx);
        console.log(`ok   ${s.name} (${Math.round((Date.now() - t) / 1000)}s)`);
        results.push("ok");
      } catch (e) {
        console.log(`FAIL ${s.name}: ${e.message}`);
        results.push("fail");
      }
    }
  } finally {
    page.done();
  }
  const n = (k) => results.filter((r) => r === k).length;
  console.log(`scenarios: ${n("ok")} passed, ${n("fail")} failed, ${n("skip")} skipped`);
  if (n("fail")) process.exit(1);
}

run().catch((e) => {
  console.error(`scenarios.mjs: ${e.message}`);
  process.exit(1);
});
