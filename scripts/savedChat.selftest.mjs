// Exercise the real store with a made-up transcript and an in-process IPC stub.
import assert from "node:assert/strict";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const src = resolve(root, "src");
const old = [{ kind: "user", text: "old question" }, { kind: "agent", text: "old answer" }];
let stored, attachAnswer, saves, readTranscript, beforeWrite;
globalThis.__savedChatTestApi = {
  getCodeTranscript: async (id) => readTranscript(id),
  saveCodeTranscript: async (id, json) => { await beforeWrite?.(id, json); stored = json; saves++; },
  codeAttach: async () => attachAnswer,
  codeStart: async () => {},
  listCodeSessions: async () => globalThis.__savedChatSessions ?? [],
  codeUsage: async () => null,
};
const FAKE = "\0saved-chat:ipc";
const ipc = JSON.stringify(resolve(src, "lib/ipc.ts"));
const makeServer = () => createServer({
  root, configFile: false, logLevel: "error",
  optimizeDeps: { noDiscovery: true, include: [] },
  server: { middlewareMode: true, ws: false },
  plugins: [{
    name: "saved-chat-backend", enforce: "pre",
    resolveId(id, from) {
      if (from === FAKE) return null;
      const path = id.startsWith(".") && from ? resolve(dirname(from), id) : id;
      return path === resolve(src, "lib/ipc") ? FAKE : null;
    },
    load(id) {
      if (id !== FAKE) return null;
      return `import * as real from ${ipc}; export * from ${ipc}; export const api = { ...real.api, ...globalThis.__savedChatTestApi };`;
    },
  }],
});
const server = await makeServer();
const settle = () => new Promise((resolve) => setImmediate(resolve));
const restarting = { type: "restarting" };
const notice = { type: "notice", message: "Couldn't resume the agent's previous session." };
const mcpNotice = { type: "notice", message: "Skipped an MCP server." };
const ready = (loaded) => ({ type: "sessionReady", acpSessionId: "agent-session", loaded });
const user = (text) => ({ type: "userPrompt", promptId: "prompt-" + text, origin: "test", text });
const update = (sessionUpdate, text) => ({ type: "update", update: { sessionUpdate, content: { type: "text", text } } });
const chunk = (text) => update("agent_message_chunk", text);
const replay = [update("user_message_chunk", old[0].text), chunk(old[1].text)];
const done = { type: "promptDone", stopReason: "end_turn" };
const turn = [user("new question"), chunk("new answer"), done];
const secondTurn = [user("second question"), chunk("second answer"), done];
const texts = (entries) => entries.filter(({ kind }) => kind === "user" || kind === "agent").map(({ text }) => text);
const oldTexts = texts(old);
const newTexts = ["new question", "new answer"];
const secondTexts = ["second question", "second answer"];
const finishPoint = { s: "test-stream", n: 10 };

let reset, view, live, store, fourthServer;
const failed = [];
let cases = 0;
async function run(name, steps, options = {}) {
  cases++;
  stored = options.empty ? null : JSON.stringify({ entries: old, toolCalls: {} });
  const initial = stored;
  readTranscript = () => stored;
  saves = 0;
  reset();
  attachAnswer = { running: false, busy: false, events: [] };
  try {
    await steps();
    await settle();
    const parts = view();
    const saved = stored ? JSON.parse(stored) : {};
    const expected = options.empty ? [] : oldTexts;
    assert.deepEqual(texts([...(parts.earlier?.entries ?? []), ...(parts.history?.entries ?? []), ...parts.entries]),
      [...(options.emptyView ? [] : expected), ...(options.view ?? newTexts)], "turns in the view");
    assert.deepEqual(texts([...(saved.earlier?.entries ?? []), ...(saved.entries ?? [])]),
      [...expected, ...(options.saved ?? newTexts)], "turns in storage");
    if (options.unchanged) {
      assert.equal(stored, initial);
      assert.equal(saves, 0);
    }
    console.log(`PASS ${name}`);
  } catch (error) {
    failed.push(name);
    console.error(`FAIL ${name}: ${error.message}`);
  }
}

function assertPlacement(loaded, note) {
  const { earlier, history, entries } = view();
  assert.equal(history, null);
  assert.deepEqual(texts(earlier?.entries ?? []), loaded ? [] : oldTexts);
  assert.deepEqual(entries.slice(0, loaded ? 3 : 1).map(({ text }) => text),
    [...(loaded ? oldTexts : []), note.message]);
}

try {
  /** A new window: the store with nothing remembered. */
  const newWindow = async (from) => {
    from.moduleGraph.invalidateAll();
    const loaded = await from.ssrLoadModule("/src/lib/store.ts");
    if (from === server) store = loaded;
    loaded.useStore.setState((x) => ({ prefs: { ...x.prefs, notifications: false } }));
    return loaded.useStore;
  };
  let useStore = await newWindow(server);
  const st = () => useStore.getState();
  reset = () => useStore.setState({ code: {} });
  view = () => st().code.s;
  live = (...events) => st().applyCodeEvents("s", events);
  const open = () => st().attachAgent("s");
  const start = () => st().startAgent("s");

  for (const [name, opened, button, loaded, note] of [
    ["1 open, failed resume with notice", true, false, false, notice],
    ["2 Start/Restart, failed resume with notice", true, true, false, notice],
    ["3 unopened, failed resume with notice", false, false, false, notice],
    ["4 open, resumed with MCP notice and no replay", true, false, true, mcpNotice],
    ["5 unopened, resumed without replay", false, false, true],
    ["6 unopened, fresh session without notice", false, false, false],
  ]) {
    await run(name, async () => {
      if (opened) await open();
      if (button) await start();
      live(restarting, ...(note ? [note] : []), ready(loaded), ...turn);
      await settle();
      if (note) assertPlacement(loaded, note);
    });
  }

  for (const opened of [true, false]) {
    for (const twice of [false, true]) {
      await run(`replay, ${opened ? "open" : "unopened"}, ${twice ? "two turns" : "one turn"}`, async () => {
        if (opened) await open();
        live(restarting, ...replay, ready(true), ...turn);
        if (twice) live(...secondTurn);
      }, twice ? { view: [...newTexts, ...secondTexts], saved: [...newTexts, ...secondTexts] } : {});
    }
  }
  for (const loaded of [true, false]) {
    await run(`open idle without notice, loaded=${loaded}`, async () => {
      await open();
      live(restarting, ready(loaded), ...turn);
    });
  }
  for (const busy of [true, false]) {
    await run(`opened ${busy ? "during" : "after"} the turn`, async () => {
      attachAnswer = {
        running: true, busy,
        events: [ready(false), restarting, notice, { ...turn[0], replay: true }, ...(busy ? [] : turn.slice(1))],
      };
      await open();
      if (busy) live(...turn.slice(1));
    });
  }
  await run("turn still running", async () => {
    await open();
    live(restarting, notice, ready(false), ...turn.slice(0, -1));
  }, { saved: [], unchanged: true });
  await run("window reloaded before the next prompt", async () => {
    await open();
    await start();
    live(restarting, notice, ready(false));
    await settle();
    reset();
    attachAnswer = { running: true, busy: false, events: [ready(false), restarting, notice] };
    await open();
    live(...turn);
  });

  await run("load pending at promptDone", async () => {
    const load = Promise.withResolvers();
    const original = stored;
    readTranscript = () => load.promise;
    live(restarting, ready(true), ...turn.slice(0, -1));
    st().applyCodeEvents("s", [done], [finishPoint]);
    assert.equal(stored, original, "save must wait for the load");
    assert.equal(saves, 0);
    load.resolve(original);
    await settle();
    assert.equal(saves, 1);
    assert.deepEqual(JSON.parse(stored).through, finishPoint);
  });
  for (const unreadable of [false, true]) {
    await run(unreadable ? "unreadable transcript" : "transcript load rejected", async () => {
      readTranscript = () => unreadable ? "{" : Promise.reject(new Error("read failed"));
      live(restarting, ready(false), ...turn);
      await settle();
      assert.equal(view().placeholder, true);
    }, { saved: [], unchanged: true, emptyView: true });
  }
  await run("opened while fallback load is pending", async () => {
    const load = Promise.withResolvers();
    readTranscript = () => load.promise;
    live(restarting, ready(true));
    const opening = Promise.withResolvers();
    readTranscript = () => opening.promise;
    const opened = open();
    // The stale read settles before the attach has received its own transcript.
    load.resolve(JSON.stringify({ entries: [{ kind: "user", text: "stale read" }] }));
    await settle();
    assert.deepEqual(view().entries, []);
    assert.equal(saves, 0);
    opening.resolve(stored);
    await opened;
    live(restarting, ready(true), ...turn);
  });
  await run("restarted again while fallback load is pending", async () => {
    const load = Promise.withResolvers();
    readTranscript = () => load.promise;
    live(restarting, ready(true));
    live(restarting);
    load.resolve(JSON.stringify({ entries: [{ kind: "user", text: "stale read" }] }));
    await settle();
    assert.equal(view().placeholder, true);
    assert.deepEqual(texts(view().entries), []);
    readTranscript = () => stored;
    live(ready(true), ...turn);
  });
  await run("Start/Restart before the window has opened the session", async () => {
    await start();
    live(restarting, notice, ready(false), ...turn);
    await settle();
    assertPlacement(false, notice);
  });
  const exited = { type: "status", state: "exited", message: null };
  const failedStart = [notice, { type: "error", message: "The agent did not start." }, exited];
  // As the composer does it: the sending window shows the message before the agent starts.
  const type = () => st().pushCodeEntry("s", { kind: "user", text: "new question", attachments: [], promptId: turn[0].promptId });
  for (const [name, first] of [
    ["failed start", failedStart],
    ["agent that ended partway through its replay", [replay[0], exited]],
  ]) {
    for (const typed of [false, true]) {
      await run(`${name}, then ${typed ? "a message" : "Restart"}`, async () => {
        await open();
        await start();
        live(restarting, ...first);
        if (typed) type();
        else await start();
        live(restarting, notice, ready(false), ...turn);
      });
    }
  }
  for (const loaded of [true, false]) {
    for (const note of [[notice], []]) {
      await run(`message to a stopped session, loaded=${loaded}, ${note.length ? "with" : "without"} a notice`, async () => {
        await open();
        type();
        live(restarting, ...note, ready(loaded), ...turn);
      });
    }
  }
  await run("message to a stopped session that replays", async () => {
    await open();
    type();
    live(restarting, ...replay, ready(true), ...turn);
  });
  await run("no stored transcript", async () => {
    live(restarting, ready(false), ...turn);
    await settle();
    assert.equal(view().placeholder, false);
    assert.equal(saves, 1);
  }, { empty: true });
  // pb-20261227-03 review and pb-20261227-11: attaching, partial replays, `earlier`, reads that
  // fail or are still going. `want.view` and `want.saved` list every message, oldest first.
  const starting = { type: "status", state: "starting", message: null };
  const readyStatus = { type: "status", state: "ready", message: null };
  const replayOf = (...said) => said.map((text, i) => update(i % 2 ? "agent_message_chunk" : "user_message_chunk", text));
  const thirdTurn = [user("third question"), chunk("third answer"), done];
  const thirdTexts = ["third question", "third answer"];
  const earlier = [{ kind: "user", text: "earlier question" }, { kind: "agent", text: "earlier answer" }];
  const earlierTexts = texts(earlier);
  const withEarlier = { entries: old, toolCalls: {}, earlier: { entries: earlier, toolCalls: {} } };
  const running = (events, more = {}) => { attachAnswer = { running: true, busy: false, events, ...more }; };
  /** The newest page of a longer session file; it holds updates, not events. */
  const page = (events) => ({ updates: events.map((e) => e.update), start: 5, end: 9, promptsBefore: 3 });
  const inView = () => texts([...(view().earlier?.entries ?? []), ...(view().history?.entries ?? []), ...view().entries]);
  const inStore = () => {
    const saved = JSON.parse(stored);
    return texts([...(saved.earlier?.entries ?? []), ...saved.entries]);
  };
  async function check(name, steps, want, seed = { entries: old, toolCalls: {} }) {
    cases++;
    stored = seed && JSON.stringify(seed);
    const initial = stored;
    readTranscript = () => stored;
    saves = 0;
    reset();
    attachAnswer = { running: false, busy: false, events: [] };
    try {
      await steps();
      await settle();
      if (want.view) assert.deepEqual(inView(), want.view, "turns in the view");
      if (want.saved) assert.deepEqual(inStore(), want.saved, "turns in storage");
      if (want.unchanged) assert.equal(stored, initial, "the stored chat is left alone");
      console.log(`PASS ${name}`);
    } catch (error) {
      failed.push(name);
      console.error(`FAIL ${name}: ${error.message}`);
    }
  }
  const both = (...turns) => ({ view: turns.flat(), saved: turns.flat() });
  const point = (n) => ({ s: "test-stream", n });
  /** A turn whose end carries the point `n`. */
  const turnAt = (events, n) => st().applyCodeEvents("s", events, events.map((e) => (e === done ? point(n) : undefined)));

  // 1. H1: the answer's leading ready belongs after the restart it stands before.
  for (const [how, answer] of [
    ["", [ready(true), restarting, starting, ...replay, readyStatus]],
    [" (no status events)", [ready(true), restarting, ...replay, { ...turn[0], replay: true }, ...turn.slice(1)]],
  ]) {
    await check(`attach after a replayed restart, then a new session${how}`, async () => {
      running(answer);
      await open();
      if (!how) live(...turn);
      live(...secondTurn);
      await settle();
      assert.deepEqual(inView(), [...oldTexts, ...newTexts, ...secondTexts]);
      assert.deepEqual(inStore(), [...oldTexts, ...newTexts, ...secondTexts]);
      live(restarting, starting, ready(false), readyStatus, ...thirdTurn);
    }, both(oldTexts, newTexts, secondTexts, thirdTexts));
  }
  await check("attach: an unsaved turn before the restart is kept", async () => {
    running([ready(false), ...turn.slice(0, 2), restarting, starting, readyStatus]);
    await open();
    live(...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));
  await check("attach while the agent starts, after an unsaved turn", async () => {
    running([...turn.slice(0, 2), restarting, starting]);
    await open();
    live(ready(true), readyStatus, ...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));
  for (const loaded of [true, false]) {
    await check(`attach after two restarts with a turn between them, loaded=${loaded}`, async () => {
      running([ready(loaded), restarting, starting, readyStatus, ...turn, restarting, starting, readyStatus]);
      await open();
      live(...secondTurn);
    }, both(oldTexts, newTexts, secondTexts));
  }

  const commands = { type: "update", update: { sessionUpdate: "available_commands_update", availableCommands: [] } };
  await check("attach after a new session's turn and a restart that replayed only that turn", async () => {
    running([ready(true), restarting, starting, commands, readyStatus, ...turn, restarting, starting, ...replayOf(...newTexts), commands, readyStatus]);
    await open();
    live(...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));
  await check("attach just after a second restart began", async () => {
    running([ready(true), restarting, starting, readyStatus, ...turn, restarting]);
    await open();
    live(starting, ready(true), readyStatus, ...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));

  // 2. M1: opened mid-turn, resumed without a replay.
  await check("attach during a turn after a restart without a replay", async () => {
    running([ready(true), restarting, starting, readyStatus, { ...turn[0], replay: true }], { busy: true });
    await open();
    live(...turn.slice(1), ...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));

  // 3. M2: part of a replay, then a new session.
  for (const how of ["opened", "unopened", "attached"]) {
    await check(`partial replay, then a new session, ${how}`, async () => {
      const events = [restarting, starting, replay[0], notice];
      if (how === "opened") await open();
      if (how === "attached") {
        running([ready(false), ...events, readyStatus]);
        await open();
      } else live(...events, ready(false), readyStatus);
      live(...turn);
      await settle();
      assert(view().entries.some(({ text }) => text === notice.message), "the notice stays");
    }, both(oldTexts, newTexts));
  }

  // 4. A saved chat that has `earlier`.
  for (const how of ["opened", "unopened", "Start on an unopened session"]) {
    for (const replays of [true, false]) {
      for (const loaded of replays ? [true] : [true, false]) {
        await check(`chat with earlier turns, ${how}, ${replays ? "replay" : `no replay, loaded=${loaded}`}`, async () => {
          if (how === "opened") await open();
          if (how.startsWith("Start")) await start();
          live(restarting, starting, ...(replays ? replay : []), ready(loaded), readyStatus, ...turn);
        }, both(earlierTexts, oldTexts, newTexts), withEarlier);
      }
    }
  }
  await check("replay in an unopened window is not saved while the earlier turns can't be read", async () => {
    readTranscript = () => Promise.reject(new Error("read failed"));
    live(restarting, starting, ...replay, ready(true), readyStatus, ...turn);
  }, { unchanged: true }, withEarlier);

  // 4a. The replay of an answer, whole, still going, or cut off at its start.
  await check("attach while the agent starts, before its replay", async () => {
    running([restarting, starting]);
    await open();
    live(...replay, ready(true), readyStatus, ...turn);
  }, both(oldTexts, newTexts));
  await check("attach in the middle of a replay", async () => {
    running([restarting, starting, replay[0]]);
    await open();
    live(replay[1], ready(true), readyStatus, ...turn);
  }, both(oldTexts, newTexts));
  for (const lead of [true, false]) {
    await check(`attach with only the end of a replay, ${lead ? "ready" : "still starting"}`, async () => {
      running([...(lead ? [ready(true)] : []), replay[1], ...(lead ? [readyStatus] : [])], { partial: true });
      await open();
      if (!lead) live(ready(true), readyStatus);
      live(...turn);
    }, both(oldTexts, newTexts));
  }
  await check("window that starts listening in the middle of a replay", async () => {
    live(replay[1], ready(true), readyStatus, ...turn);
  }, both(oldTexts, newTexts));

  // 4b. The saved chat could not be read when the session was opened.
  for (const again of [true, false]) {
    for (const loaded of [true, false]) {
      await check(`failed read on opening a stopped session, ${again ? "then read" : "never read"}, loaded=${loaded}`, async () => {
        readTranscript = () => Promise.reject(new Error("read failed"));
        await open();
        if (again) readTranscript = () => stored;
        live(restarting, starting, ready(loaded), readyStatus, ...turn);
      }, again ? both(oldTexts, newTexts) : { view: newTexts, unchanged: true });
    }
  }
  await check("failed read on opening a running session", async () => {
    readTranscript = () => Promise.reject(new Error("read failed"));
    running([ready(true)]);
    await open();
    live(...turn);
  }, { unchanged: true });
  await check("host offline on opening, then live turns", async () => {
    attachAnswer = { running: false, busy: false, events: [], offline: true };
    await open();
    live(...turn);
  }, { view: [...oldTexts, ...newTexts], unchanged: true });

  // 4c. A view that may lack saved turns is merged with them; the newest page alone is not saved.
  for (const button of [false, true]) {
    await check(`partial view, ${button ? "Restart button" : "restart"}, no replay`, async () => {
      running([ready(true)], { partial: true });
      await open();
      if (button) await start();
      live(restarting, starting, ready(true), readyStatus, ...turn);
    }, both(oldTexts, newTexts));
    await check(`newest page only, ${button ? "Restart button" : "restart"}, no replay`, async () => {
      running([ready(true)], { history: page(replay) });
      await open();
      if (button) await start();
      live(restarting, starting, ready(false), readyStatus, ...turn);
    }, { unchanged: true });
  }
  await check("partial view, then a whole replay", async () => {
    running([ready(true)], { partial: true });
    await open();
    live(restarting, starting, ...replay, ready(true), readyStatus, ...turn);
  }, both(oldTexts, newTexts));
  await check("newest page only stays unsaved at ready", async () => {
    running([ready(true)], { history: page(replay) });
    await open();
    live(...turn);
  }, { unchanged: true });

  // 4d. What comes between the restart and the new agent's start is no replay.
  for (const loaded of [true, false]) {
    await check(`late output of the old agent, loaded=${loaded}`, async () => {
      await open();
      live(restarting, chunk("late words"), starting, ready(loaded), readyStatus, ...turn);
    }, both(oldTexts, ["late words"], newTexts));
    await check(`message typed while the agent starts, loaded=${loaded}`, async () => {
      await open();
      live(restarting, starting);
      type();
      live(ready(loaded), readyStatus, ...turn);
    }, both(oldTexts, newTexts));
    await check(`the old agent's turn ends after the restart, loaded=${loaded}`, async () => {
      await open();
      live(...turn.slice(0, 2), restarting, { type: "promptDone", stopReason: "cancelled" });
      await settle();
      assert.equal(saves, 0, "nothing is saved while the turns wait");
      live(starting, ready(loaded), readyStatus, ...secondTurn);
    }, both(oldTexts, newTexts, secondTexts));
  }
  await check("late output of the old agent, then a replay", async () => {
    await open();
    live(restarting, chunk("late words"), starting, ...replay, ready(true), readyStatus, ...turn);
  }, both(oldTexts, ["late words"], newTexts));

  // 4e. Turns that end while the saved chat is being read.
  for (const button of [false, true]) {
    for (const whole of [false, true]) {
      for (const loaded of [true, false]) {
        await check(`${button ? "Restart button" : "restart"} during a read, after a turn ended, ${whole ? "with" : "without"} a replay, loaded=${loaded}`, async () => {
          readTranscript = () => new Promise(() => {});
          live(restarting, starting, ...(whole ? replay : []), ready(true), readyStatus, ...turn);
          await settle();
          readTranscript = () => stored;
          if (button) await start();
          live(restarting, starting, ready(loaded), readyStatus, ...secondTurn);
        }, both(earlierTexts, oldTexts, newTexts, secondTexts), withEarlier);
      }
    }
  }
  await check("restart after a failed read keeps the turn that ended", async () => {
    readTranscript = () => Promise.reject(new Error("read failed"));
    live(restarting, starting, ready(true), readyStatus, ...turn);
    await settle();
    readTranscript = () => stored;
    live(restarting, starting, ready(true), readyStatus, ...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));
  await check("replay, restart during the read with no turn ended, no replay", async () => {
    readTranscript = () => new Promise(() => {});
    live(restarting, starting, ...replay, ready(true), readyStatus);
    readTranscript = () => stored;
    live(restarting, starting, ready(true), readyStatus, ...turn);
  }, both(oldTexts, newTexts));
  for (const [loaded, second] of [[true, false], [false, false], [true, true], [false, true]]) {
    await check(`another window saved the turn before the read, loaded=${loaded}${second ? ", and one more ended" : ""}`, async () => {
      const load = Promise.withResolvers();
      readTranscript = () => load.promise;
      live(restarting, starting, ready(loaded), readyStatus);
      turnAt(turn, 10);
      if (second) turnAt(secondTurn, 20);
      const theirs = [...old, { kind: "user", text: newTexts[0] }, { kind: "agent", text: newTexts[1] }];
      stored = JSON.stringify(loaded
        ? { entries: theirs, toolCalls: {}, through: point(10) }
        : { entries: theirs.slice(2), toolCalls: {}, earlier: { entries: old, toolCalls: {} }, through: point(10) });
      load.resolve(stored);
      await settle();
      if (!second) assert.equal(saves, 0, "nothing new to save");
      if (!second) turnAt(secondTurn, 20);
    }, both(oldTexts, newTexts, secondTexts));
  }
  await check("a restored chat has no background command still running", async () => {
    live(restarting, starting, ready(true), readyStatus);
    await settle();
    assert.equal(view().toolCalls.t1.background, false);
  }, {}, { entries: [...old, { kind: "tool", id: "t1" }], toolCalls: { t1: { toolCallId: "t1", title: "sleep", status: "completed", background: true } } });

  // 5. L4 and L5.
  await check("no empty earlier part after the first message", async () => {
    await open();
    type();
    live(restarting, starting, ready(false), readyStatus, ...turn);
    assert.equal(view().earlier, null);
  }, both(newTexts), null);
  await check("a typed message stays after a second failed start", async () => {
    await open();
    await start();
    live(restarting, starting, ...failedStart);
    type();
    live(restarting, starting, ...failedStart);
  }, { view: [...oldTexts, "new question"], unchanged: true });
  // Round 2: a replay is merged with the saved chat, never put in its place (see mergeChat).
  const refusal = { kind: "notice", noticeKind: "refusal", text: "Upgrade your plan to continue" };
  const withRefused = { entries: [{ kind: "user", text: "blue" }, refusal, ...old], toolCalls: {} };
  const reload = async (answer) => {
    await settle();
    reset();
    attachAnswer = answer;
    await open();
    await settle();
  };
  const stopped = { running: false, busy: false, events: [] };
  for (const how of ["opened", "unopened"]) {
    await check(`2.1 a replay without the refused message, ${how}`, async () => {
      if (how === "opened") await open();
      live(restarting, starting, ...replay, ready(true), readyStatus, ...turn);
      await settle();
      assert(stored.includes(refusal.text), "the refusal is stored");
      await reload(stopped);
    }, both(["blue"], oldTexts, newTexts), withRefused);
  }
  await check("2.1 a replay that ends early", async () => {
    await open();
    live(...turn, ...secondTurn, restarting, starting, ...replay, ready(true), readyStatus, ...thirdTurn);
  }, both(oldTexts, newTexts, secondTexts, thirdTexts));
  await check("2.1 a replay without the turn the agent died in", async () => {
    await open();
    live(...turn, ...secondTurn.slice(0, 2), { type: "status", state: "exited", message: null });
    live(restarting, starting, ...replayOf(...oldTexts, ...newTexts), ready(true), readyStatus, ...thirdTurn);
  }, both(oldTexts, newTexts, secondTexts, thirdTexts));
  await check("2.1 a replay with part of the turn the agent died in", async () => {
    await open();
    live(...turn.slice(0, 2), restarting, starting, ...replayOf(...oldTexts, newTexts[0], "new"), ready(true), readyStatus, ...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));
  await check("2.1 a whole replay after many restarts changes nothing", async () => {
    await open();
    for (let i = 0; i < 4; i++) live(restarting, starting, ...replay, ready(true), readyStatus);
    live(...turn);
    for (let i = 0; i < 4; i++) live(restarting, starting, ...replayOf(...oldTexts, ...newTexts), ready(true), readyStatus);
    live(...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));

  const removed = async (at) => {
    await open();
    live(...turn, ...secondTurn);
    await settle();
    st().truncateCode("s", at);
    await settle();
  };
  await check("2.1 rewind is stored at once", async () => {
    await removed(4);
    assert.deepEqual(inStore(), [...oldTexts, ...newTexts]);
    await reload(stopped);
  }, both(oldTexts, newTexts));
  await check("2.1 rewind to the first message, then reload", async () => {
    await removed(0);
    await reload(stopped);
  }, both());
  await check("2.1 rewind, restart with a replay, one turn", async () => {
    await removed(2);
    live(restarting, starting, ...replay, ready(true), readyStatus, ...thirdTurn);
  }, both(oldTexts, thirdTexts));
  await check("2.1 rewind, then a restart that an unopened window sees", async () => {
    await removed(2);
    reset();
    live(restarting, starting, ...replay, ready(true), readyStatus, ...thirdTurn);
  }, both(oldTexts, thirdTexts));
  await check("2.1 rewind in a partial view", async () => {
    running([ready(true)], { partial: true });
    await open();
    live(...turn, ...secondTurn);
    st().truncateCode("s", 4);
    await reload(stopped);
  }, both(oldTexts, newTexts));

  for (const how of ["no replay", "replay"]) {
    for (const loaded of how === "replay" ? [true] : [false, true]) {
      await check(`2.2 partial view, a turn, a restart, two turns, reload (${how}, loaded=${loaded})`, async () => {
        running([ready(true)], { partial: true });
        await open();
        live(...turn, restarting, starting, ...(how === "replay" ? replay : []), ready(loaded), readyStatus, ...secondTurn, ...thirdTurn);
        await reload(stopped);
      }, both(oldTexts, newTexts, secondTexts, thirdTexts));
    }
  }
  await check("2.2 partial view keeps what another window saved", async () => {
    running([ready(true)], { partial: true });
    await open();
    stored = JSON.stringify({ entries: [...old, { kind: "user", text: newTexts[0], promptId: turn[0].promptId }, { kind: "agent", text: newTexts[1] }], toolCalls: {} });
    live(...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));
  await check("2.2 a transcript that lags behind the host's is not written over", async () => {
    running([ready(true)], { through: point(9) });
    await open();
    live(...turn);
  }, { view: [...oldTexts, ...newTexts], unchanged: true });
  await check("2.2 a transcript newer than the host's answer shows its turns once", async () => {
    running([ready(true), ...turn.map((e, i) => ({ ...e, _pt: point(11 + i) }))], { through: point(10), point: point(13) });
    await open();
    live(...secondTurn);
  }, both(oldTexts, newTexts, secondTexts), { entries: [...old, { kind: "user", text: newTexts[0], promptId: turn[0].promptId }, { kind: "agent", text: newTexts[1] }], toolCalls: {}, through: point(13) });

  await check("2.3 a notice before ready in an earlier replayed start", async () => {
    running([ready(true), restarting, starting, notice, ...replay, readyStatus, ...turn, restarting, starting, ...replayOf(...oldTexts, ...newTexts), readyStatus]);
    await open();
    live(...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));

  await check("2.4 new session, reload, then a restart with a replay", async () => {
    running([ready(false)], { through: point(10), point: point(10) });
    await open();
    live(restarting, starting, ...replayOf(...newTexts), ready(true), readyStatus, ...secondTurn);
  }, both(oldTexts, newTexts, secondTexts), { entries: [{ kind: "user", text: newTexts[0] }, { kind: "agent", text: newTexts[1] }], toolCalls: {}, earlier: { entries: old, toolCalls: {} }, through: point(10) });
  await check("2.5 an open approval, question and usage survive a restart in the answer", async () => {
    const permission = { type: "permission", requestId: "p1", request: { toolCall: { toolCallId: "t9", title: "rm", status: "pending", kind: "execute" }, options: [] } };
    const usage = { type: "usage", usage: { used: 7 } };
    running([ready(true), permission, { type: "question", requestId: "f1", form: {} }, usage, restarting, starting, ...replay, readyStatus, { ...turn[0], replay: true }], { busy: true });
    await open();
    assert.deepEqual(view().permissions.map((x) => x.requestId), ["p1"]);
    assert.deepEqual(view().questions.map((x) => x.requestId), ["f1"]);
    assert.deepEqual(view().usage, usage.usage);
    live(...turn.slice(1));
  }, both(oldTexts, newTexts));

  await check("2.1 rewind with only the newest page shown, then a restart with a replay", async () => {
    running([ready(true)], { history: page(replayOf(...oldTexts, ...newTexts)) });
    await open();
    st().truncateCode("s", 2);
    await settle();
    assert.deepEqual(inStore(), [...thirdTexts, ...oldTexts]);
    live(restarting, starting, ...replayOf(...thirdTexts, ...oldTexts), ready(true), readyStatus, ...secondTurn);
  }, both(thirdTexts, oldTexts, secondTexts), { entries: [...thirdTexts, ...oldTexts, ...newTexts].map((text, i) => ({ kind: i % 2 ? "agent" : "user", text })), toolCalls: {} });

  // More ways to lose a turn.
  await check("a short replay after the newest page only", async () => {
    running([ready(true)], { history: page(replay) });
    await open();
    live(restarting, starting, ...replay, ready(true), readyStatus, ...turn);
  }, both(thirdTexts, oldTexts, newTexts), { entries: [{ kind: "user", text: thirdTexts[0] }, { kind: "agent", text: thirdTexts[1] }, ...old], toolCalls: {} });
  await check("a refused message through restarts with and without a replay, and reloads", async () => {
    await open();
    for (const [events, loaded] of [[replay, true], [[], true], [replay, true], [[replay[0], notice], false], [[], true]]) {
      live(restarting, starting, ...events, ready(loaded), readyStatus);
      await settle();
    }
    live(...turn);
    await reload(stopped);
    live(restarting, starting, ...replayOf(...newTexts), ready(true), readyStatus, ...secondTurn);
    await reload(stopped);
    assert(stored.includes(refusal.text));
  }, both(["blue"], oldTexts, newTexts, secondTexts), withRefused);
  await check("the same question asked again is not taken for the first", async () => {
    await open();
    const again = [{ ...user(old[0].text), promptId: "again" }, chunk(old[1].text), done];
    live(...again, restarting, starting, ...replay, ready(true), readyStatus, ...turn);
  }, both(oldTexts, oldTexts, newTexts));
  await check("a message right after a rewind in a partial view", async () => {
    running([ready(true)], { partial: true });
    await open();
    live(...turn);
    await settle();
    st().truncateCode("s", 2);
    live(...secondTurn, restarting, starting, ready(true), readyStatus, ...thirdTurn);
  }, both(oldTexts, secondTexts, thirdTexts));
  // Round 3. 3.1: what the agent replays of a message is not always what was typed. Patchbay's own
  // agent: turn.rs `blocks_to_parts`, session.rs `entry_updates`. The slash form is Claude Code's.
  const said = (text, reply, sent = {}) => [{ ...user(text), promptId: "p-" + text + reply, ...sent }, chunk(reply), done];
  const file = '<file name="a.txt" type="text/plain">\nline one\n</file>';
  const picture = [{ id: "i", sha256: "x", name: "p.png", mime: "image/png", kind: "image", size: 1, path: "/p.png" }];
  const summary = "— Earlier conversation summarized —\nWe talked.";
  const u = (text) => update("user_message_chunk", text);
  for (const [name, events, again, want] of [
    ["a mention", said("look at this", "seen"), [u("[Attached file: /x/b.ts]"), u("look at this"), chunk("seen")], ["look at this", "seen"]],
    ["two mentions, one with brackets in its path", said("look at this", "seen"), [u("[Attached file: /x/[id].ts]"), u("[Attached file: /x/c.ts]"), u("look at this"), chunk("seen")], ["look at this", "seen"]],
    ["a text attachment", said("read it", "done so"), [u(file), u("read it"), chunk("done so")], ["read it", "done so"]],
    ["a mention, an attachment and no reply", said("read it", ""), [u("[Attached file: /x/b.ts]"), u(file), u("read it")], ["read it"]],
    ["an attachment without a text", said("", "done so", { attachments: [{ ...picture[0], kind: "text", name: "a.txt" }] }), [u(file), chunk("done so")], ["", "done so"]],
    ["a picture without a text", said("", "a cat", { attachments: picture }), [chunk("a cat")], ["", "a cat"]],
    ["a slash command", said("/review the diff", "fine"), [u("<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>the diff</command-args>"), chunk("fine")], ["/review the diff", "fine"]],
    ["a slash command without arguments", said("/review", "fine"), [u("<command-name>/review</command-name>"), chunk("fine")], ["/review", "fine"]],
    ["two messages steered in together", [...said("first", "").slice(0, 1), ...said("second", "both")], [u("first"), u("second"), chunk("both")], ["first", "second", "both"]],
    ["/compact", [user("/compact"), update("agent_thought_chunk", "Summarized the conversation to free up context.\n"), done], [chunk(summary)], ["/compact", summary]],
  ]) {
    await check(`3.1 ${name} is replayed`, async () => {
      await open();
      live(...events);
      for (let i = 0; i < 3; i++) {
        live(restarting, starting, ...replay, ...again, ready(true), readyStatus);
        await settle();
      }
      live(...turn);
    }, both(oldTexts, want, newTexts));
  }

  // 3.2 A session file's page that begins at the start of the conversation, without a message the host refused.
  const refusedChat = { entries: [...old, { kind: "user", text: "not sent" }, { kind: "error", text: "Not sent. Limit" }], toolCalls: {} };
  const whole = (events) => ({ ...page(events), start: 0, promptsBefore: 0 });
  await check("3.2 a page from the start lacks a refused message", async () => {
    running([ready(true)], { history: whole(replay) });
    await open();
    live(...turn);
    await settle();
    live(...secondTurn);
  }, { saved: [...oldTexts, "not sent", ...newTexts, ...secondTexts] }, refusedChat);
  await check("3.2 the same, opened while stopped and then started", async () => {
    attachAnswer = { ...stopped, history: whole(replay) };
    await open();
    live(restarting, starting, ...replay, ready(true), readyStatus, ...turn);
  }, both(oldTexts, ["not sent"], newTexts), refusedChat);
  await check("3.2 rewind to the first message of such a page keeps what was never shown", async () => {
    running([ready(true)], { history: whole(replay) });
    await open();
    st().truncateCode("s", 0);
  }, { saved: ["not sent"] }, { entries: [...refusedChat.entries.slice(2), ...old], toolCalls: {} });

  // 3.3 Two windows on one session: each has a store of its own, and both get every event.
  const secondServer = await makeServer();
  try {
    let other;
    const twoWindows = async () => {
      useStore = await newWindow(server);
      other = await newWindow(secondServer);
    };
    const all = async (...events) => {
      live(...events);
      await settle();
      other.getState().applyCodeEvents("s", events);
      await settle();
    };
    const otherView = () => texts(other.getState().code.s.entries);
    const asked = [...old, { kind: "user", text: "remove me" }, { kind: "agent", text: "gone" }];
    for (const [name, seed, first, how] of [
      ["heard live", undefined, [user("remove me"), chunk("gone"), done], "opened"],
      ["loaded without prompt ids", { entries: asked, toolCalls: {} }, [], "opened"],
      ["heard after a restart, never opened", undefined, [restarting, starting, ready(true), readyStatus, user("remove me"), chunk("gone"), done], "unopened"],
    ]) {
      await check(`3.3 rewound turns do not come back from a second window (${name})`, async () => {
        await twoWindows();
        await open();
        if (how === "opened") await other.getState().attachAgent("s");
        await all(...first);
        assert.deepEqual(inStore(), texts(asked), "both have the turn");
        st().truncateCode("s", 2);
        await settle();
        assert(Array.isArray(JSON.parse(stored).rewound), "the rewind is noted");
        await all(...turn);
        assert.deepEqual(inStore(), [...oldTexts, ...newTexts], "after the resend");
        assert.deepEqual(otherView(), [...oldTexts, ...newTexts], "in the second window");
        await all(restarting, starting, ...replayOf(...oldTexts, ...newTexts), ready(true), readyStatus);
        await all(...secondTurn);
        assert.deepEqual(otherView(), [...oldTexts, ...newTexts, ...secondTexts], "in the second window, after a restart");
        await reload(stopped);
      }, both(oldTexts, newTexts, secondTexts), seed);
    }
    for (const how of ["the next message", "a restart"]) {
      await check(`3.3 ${how} arrives before the second window has read of the rewind`, async () => {
        await twoWindows();
        await open();
        await other.getState().attachAgent("s");
        st().truncateCode("s", 2);
        await settle();
        const later = how === "a restart" ? [restarting, starting, ...replayOf(...oldTexts, ...newTexts), ready(true), readyStatus, secondTurn[0]] : [secondTurn[0]];
        await all(...turn, ...later);
        await all(...secondTurn.slice(1));
        assert.deepEqual(otherView(), [...oldTexts, ...newTexts, ...secondTexts], "in the second window");
        await reload(stopped);
      }, both(oldTexts, newTexts, secondTexts), { entries: asked, toolCalls: {} });
      await check(`3.3 ${how} not complete yet when the second window reads of the rewind`, async () => {
        await twoWindows();
        await open();
        await other.getState().attachAgent("s");
        st().truncateCode("s", 2);
        await settle();
        await all(...turn, ...(how === "a restart" ? [restarting] : [secondTurn[0]]));
        await all(...(how === "a restart" ? [starting, ready(true), readyStatus, secondTurn[0]] : []), ...secondTurn.slice(1));
        await reload(stopped);
      }, both(oldTexts, newTexts, secondTexts), { entries: asked, toolCalls: {} });
    }
    await check("3.3 the same words said again after a rewind stay", async () => {
      await twoWindows();
      await open();
      await other.getState().attachAgent("s");
      st().truncateCode("s", 2);
      await settle();
      await all({ ...user("remove me"), promptId: "again" }, chunk("gone"), done);
      await all(...turn);
      await reload(stopped);
    }, both(oldTexts, ["remove me", "gone"], newTexts), { entries: asked, toolCalls: {} });
    await check("3.3 the same words said before the rewound turn stay", async () => {
      await twoWindows();
      await open();
      await other.getState().attachAgent("s");
      st().truncateCode("s", 4);
      await settle();
      await all(...turn);
    }, both(["remove me", "gone"], oldTexts, newTexts), { entries: [...asked.slice(2), ...asked], toolCalls: {} });
  } finally {
    await secondServer.close();
  }

  await check("3.3 the host still finds how far a marked transcript goes", async () => {
    await open();
    st().truncateCode("s", 0);
    turnAt(turn, 7);
    await settle();
    // `saved_through` in crates/patchbay-mesh/src/remote.rs reads this from the start.
    assert(stored.startsWith('{"v":1,"through":{"s":"test-stream","n":7}'), stored.slice(0, 80));
    assert(JSON.parse(stored).rewound.length > 0);
  }, both(newTexts));

  // 3.4 The rewound turn is found by what it is, not by counting from the end.
  await check("3.4 rewind in a partial view while storage has a turn more", async () => {
    const [a, b, c, d] = ["A", "B", "C", "D"].map((x) => [{ kind: "user", text: `q${x}`, promptId: x }, { kind: "agent", text: `a${x}` }]);
    stored = JSON.stringify({ entries: [...a, ...b, ...c], toolCalls: {} });
    running([ready(true)], { partial: true });
    await open();
    stored = JSON.stringify({ entries: [...a, ...b, ...c, ...d], toolCalls: {} });
    st().truncateCode("s", 4);
  }, both(["qA", "aA", "qB", "aB"]));

  await check("a turn of calls only, numbered anew by every replay", async () => {
    const call = (id) => ({ type: "update", update: { sessionUpdate: "tool_call", toolCallId: id, title: "ls", status: "completed", kind: "execute" } });
    await open();
    live(user("list"), call("live"), done);
    for (let i = 0; i < 5; i++) live(restarting, starting, ...replay, u("list"), call(`r${i}`), ready(true), readyStatus);
    live(...turn);
    await settle();
    assert.equal(view().entries.filter((x) => x.kind === "tool").length, 1);
  }, both(oldTexts, ["list"], newTexts));
  // Round 4. Saves of a session go one after another, reads included.
  const later = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  let seed = 11;
  const random = (n) => (seed = (seed * 48271) % 2147483647) % n;
  const five = [turn, secondTurn, thirdTurn, said("fourth", "4"), said("fifth", "5")];
  const fiveTexts = [newTexts, secondTexts, thirdTexts, ["fourth", "4"], ["fifth", "5"]];
  const quiet = async () => { for (let i = 0; i < 12; i++) await later(4); };
  await check("4.1 reads that answer in any order leave the newest view", async () => {
    for (let round = 0; round < 40; round++) {
      useStore = await (round ? useStore : newWindow(server));
      reset();
      stored = JSON.stringify({ entries: old, toolCalls: {} });
      readTranscript = () => stored;
      running([ready(true), ...five.flat()]);
      const opened = open();
      await settle();
      readTranscript = async () => { await later(random(5)); return stored; };
      await opened;
      if (round % 2) for (const events of five.map((events, i) => events.map((e) => (e.promptId ? { ...e, promptId: `more-${i}`, text: `${e.text} again` } : e)))) {
        live(...events);
        if (random(2)) await later(random(3));
      }
      await quiet();
      assert.deepEqual(inStore(), inView(), `round ${round}`);
      assert(inStore().includes("fifth"));
    }
  }, {});
  await check("4.1 a turn that ended is stored though the first read answers last", async () => {
    await open();
    const first = Promise.withResolvers();
    let reads = 0;
    readTranscript = () => (reads++ ? stored : first.promise);
    live(...turn);
    live(...secondTurn);
    await settle();
    first.resolve(stored);
  }, both(oldTexts, newTexts, secondTexts));
  await check("4.1 a rewind is not undone by the save before it", async () => {
    await open();
    const first = Promise.withResolvers();
    let reads = 0;
    readTranscript = () => (reads++ ? stored : first.promise);
    live(...turn);
    st().truncateCode("s", 2);
    await settle();
    first.resolve(stored);
  }, both(oldTexts));
  await check("4.1 saves that wait become one when the later view only goes on", async () => {
    await open();
    const first = Promise.withResolvers();
    let reads = 0;
    readTranscript = () => (reads++ ? stored : first.promise);
    for (const events of five) live(...events);
    first.resolve(stored);
    await settle();
    assert.equal(saves, 2);
  }, both(oldTexts, ...fiveTexts));
  for (const partial of [false, true]) {
    await check(`4.1 a read that fails between two others, ${partial ? "partial" : "whole"} view`, async () => {
      running([ready(true)], { partial });
      await open();
      for (const [i, events] of five.entries()) {
        readTranscript = () => i === 1 || i === 2 ? Promise.reject(new Error("read failed")) : later(1).then(() => stored);
        live(...events);
        await later(4);
      }
      await quiet();
    }, both(oldTexts, ...fiveTexts));
  }
  await check("4.1 a write that fails does not stop the next", async () => {
    await open();
    beforeWrite = () => Promise.reject(new Error("write failed"));
    live(...turn);
    await settle();
    beforeWrite = undefined;
    live(...secondTurn);
  }, { saved: [...oldTexts, ...newTexts, ...secondTexts] });
  const patience = globalThis.setTimeout;
  // The store's long waits end at once here.
  const hurry = async (steps) => {
    globalThis.setTimeout = (f, ms, ...rest) => patience(f, ms > 1000 ? 5 : ms, ...rest);
    try { await steps(); } finally { globalThis.setTimeout = patience; beforeWrite = undefined; }
  };
  await check("4.1 a read that never answers does not stop later saves", () => hurry(async () => {
    await open();
    let reads = 0;
    readTranscript = () => (reads++ ? stored : new Promise(() => {}));
    live(...turn);
    live(...secondTurn);
    await quiet();
  }), both(oldTexts, newTexts, secondTexts));
  await check("4.1 a write that hangs and lands late does not replace the newer one", () => hurry(async () => {
    await open();
    const hung = Promise.withResolvers();
    let writes = 0;
    beforeWrite = () => (writes++ ? undefined : hung.promise);
    live(...turn);
    await settle();
    live(...secondTurn);
    await quiet();
    assert.deepEqual(inStore(), [...oldTexts, ...newTexts, ...secondTexts], "the next save went ahead");
    hung.resolve();
    await quiet();
  }), both(oldTexts, newTexts, secondTexts));
  // One link to the host, shared by all writes still open; the host call gives up after 60 s. The clock
  // is a counter of seconds, so nothing here depends on how fast the test runs.
  const slowLink = async (alone, steps) => {
    const real = [globalThis.setTimeout, globalThis.clearTimeout];
    const timers = new Map();
    let [now, next, open, writes] = [0, 0, [], 0];
    globalThis.setTimeout = (f, ms = 0) => (timers.set(++next, { f, at: now + ms / 1000 }), next);
    globalThis.clearTimeout = (id) => void timers.delete(id);
    beforeWrite = () => new Promise((land, fail) => { writes++; open.push({ left: alone, since: now, land, fail }); });
    const pass = async (seconds) => {
      for (const end = now + seconds; now < end; ) {
        now++;
        const share = 1 / open.length;
        const busy = open;
        open = [];
        for (const w of busy) {
          w.left -= share;
          if (w.left <= 1e-9) w.land();
          else if (now - w.since >= 60) w.fail(new Error("the host did not answer"));
          else open.push(w);
        }
        await settle();
        for (const [id, t] of [...timers]) if (t.at <= now && timers.delete(id)) t.f();
        await settle();
      }
    };
    try {
      useStore = await newWindow(server);
      await steps(pass);
      await pass(240);
      const sent = writes;
      await pass(600);
      assert.equal(writes, sent, "no writes once nothing changes");
      assert.equal(open.length, 0, "no write still open");
      return writes;
    } finally {
      [globalThis.setTimeout, globalThis.clearTimeout] = real;
      beforeWrite = undefined;
    }
  };
  for (const [alone, turns] of [[12, 4], [24, 2], [28, 4], [28, 5]]) {
    await check(`5.1 writes of ${alone} s, ${turns} turns 10 s apart`, async () => {
      const writes = await slowLink(alone, async (pass) => {
        await open();
        for (const events of five.slice(0, turns)) {
          live(...events);
          await pass(10);
        }
      });
      assert(writes <= 2 * turns, `${writes} writes`);
    }, both(oldTexts, ...fiveTexts.slice(0, turns)));
  }
  await check("5.1 writes of 28 s with a rewind between the turns", async () => {
    const writes = await slowLink(28, async (pass) => {
      await open();
      live(...turn);
      await pass(10);
      live(...secondTurn);
      await pass(10);
      st().truncateCode("s", 4);
      await pass(10);
      live(...thirdTurn);
    });
    assert(writes <= 8, `${writes} writes`);
  }, both(oldTexts, newTexts, thirdTexts));
  await check("5.1 a rewind is the last thing before slow writes answer", async () => {
    const writes = await slowLink(28, async (pass) => {
      await open();
      live(...turn);
      await pass(10);
      live(...secondTurn);
      await pass(25);
      st().truncateCode("s", 4);
    });
    assert(writes <= 6, `${writes} writes`);
  }, both(oldTexts, newTexts));

  await check("4.1 another session does not wait", async () => {
    await open();
    readTranscript = (id) => (id === "s" ? new Promise(() => {}) : JSON.stringify({ entries: [], toolCalls: {} }));
    let wrote = [];
    beforeWrite = (id) => { wrote.push(id); };
    live(...turn);
    st().applyCodeEvents("t", [restarting, starting, ready(false), readyStatus, ...secondTurn]);
    await settle();
    await settle();
    beforeWrite = undefined;
    assert.deepEqual(wrote, ["t"]);
    useStore = await newWindow(server);
  }, {});
  await check("4.1 a session deleted while its save waits is not written", async () => {
    await open();
    useStore.setState({ codeSessions: [{ id: "s", title: "s", activity: "chat", archivedAt: null }] });
    const first = Promise.withResolvers();
    readTranscript = () => first.promise;
    live(...turn, ...secondTurn);
    globalThis.__savedChatSessions = [];
    await st().refreshCodeSessions();
    first.resolve(stored);
    await settle();
    assert.equal(saves, 0);
  }, { unchanged: true });
  await check("4.1 a page that goes away sends what still waits", async () => {
    useStore = await newWindow(server);
    await open();
    readTranscript = () => new Promise(() => {});
    live(...turn, ...secondTurn);
    store.flushSaves?.();
    await settle();
  }, both(oldTexts, newTexts, secondTexts));
  await check("4.1 a page that goes away leaves storage alone when the view may lack turns", async () => {
    useStore = await newWindow(server);
    running([ready(true)], { partial: true });
    await open();
    readTranscript = () => new Promise(() => {});
    live(...turn);
    store.flushSaves?.();
    await settle();
  }, { unchanged: true });
  useStore = await newWindow(server);
  await check("4.1 opening waits for the save of a turn that just ended", async () => {
    await open();
    const first = Promise.withResolvers();
    let reads = 0;
    const before = stored;
    readTranscript = () => (reads++ ? stored : first.promise);
    live(...turn);
    const opened = open();
    await settle();
    first.resolve(before);
    await opened;
    live(restarting, starting, ready(false), readyStatus, ...secondTurn);
  }, both(oldTexts, newTexts, secondTexts));

  await check("4.4 a mark set again later does not hide the same words said since", async () => {
    // Window 1 rewound "go / OK" and knows it. An older version then saved the turn said again, without
    // prompt ids and without the mark. This window opens on that, and only then the mark is back.
    const go = [{ kind: "user", text: "go" }, { kind: "agent", text: "OK" }];
    useStore = await newWindow(server);
    fourthServer = await makeServer();
    const open4 = await newWindow(fourthServer);
    await open();
    st().truncateCode("s", 2);
    await settle();
    const marks = JSON.parse(stored).rewound;
    await later(5);
    stored = JSON.stringify({ entries: [...old, ...go], toolCalls: {} });
    await open4.getState().attachAgent("s");
    stored = JSON.stringify({ entries: [...old, ...go], toolCalls: {}, rewound: marks });
    open4.getState().applyCodeEvents("s", turn);
    await settle();
    await reload(stopped);
  }, both(oldTexts, ["go", "OK"], newTexts), { entries: [...old, { kind: "user", text: "go" }, { kind: "agent", text: "OK" }], toolCalls: {} });
} finally {
  await fourthServer?.close();
  await server.close();
}
console.log(`savedChat.selftest: ${failed.length ? "FAIL " + failed.join("; ") : `ok (${cases} cases)`}`);
process.exitCode = failed.length ? 1 : 0;
