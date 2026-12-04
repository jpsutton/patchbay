/**
 * Checks for one dictation press (pb-20261203-20): Read aloud starting mid-hold, the app pausing, and a
 * dropped channel. Run: node --experimental-strip-types src/lib/dictationCore.selftest.ts
 */
import { createDictation, RUN_LIMIT_MS, STOPPED_RESPONDING, type DictationHandlers } from "./dictationCore.ts";
import type { DictationEvent } from "./ipc.ts";

function assert(ok: boolean, what: string) {
  if (!ok) throw new Error(`dictationCore selftest failed: ${what}`);
}
const tick = () => new Promise<void>((r) => setTimeout(r, 0));

function rig() {
  const log: string[] = [];
  let speaking: string | null = null;
  let emit: (e: DictationEvent) => void = () => {};
  const speakFns = new Set<() => void>();
  const hideFns = new Set<() => void>();
  const timers = new Map<number, { fn: () => void; ms: number }>();
  let nextTimer = 1;
  let startGate: Promise<void> = Promise.resolve();
  const core = createDictation({
    speakingNow: () => speaking,
    stopSpeech: () => {
      speaking = null;
      log.push("stopSpeech");
    },
    permission: async () => ({ granted: true, available: true }),
    start: async (onEvent) => {
      emit = onEvent;
      log.push("start");
      await startGate;
    },
    stop: async (cancel) => {
      log.push(cancel ? "cancel" : "stop");
    },
    recordRun: () => log.push("run"),
    onSpeaking: (fn) => (speakFns.add(fn), () => speakFns.delete(fn)),
    onHidden: (fn) => (hideFns.add(fn), () => hideFns.delete(fn)),
    setTimer: (fn, ms) => {
      timers.set(nextTimer, { fn, ms });
      return nextTimer++;
    },
    clearTimer: (t) => void timers.delete(t as number),
  });
  const ev: string[] = [];
  const h: DictationHandlers = {
    onListening: () => ev.push("listening"),
    onPartial: (t) => ev.push(`partial:${t}`),
    onFinal: (t) => ev.push(`final:${t}`),
    onError: (m) => ev.push(`error:${m}`),
    onCancelled: () => ev.push("cancelled"),
  };
  return {
    core, h, ev, log, timers, hideFns, speakFns,
    emit: (e: DictationEvent) => emit(e),
    speak: (id: string | null) => ((speaking = id), speakFns.forEach((f) => f())),
    hide: () => hideFns.forEach((f) => f()),
    gateStart: () => {
      let open = () => {};
      startGate = new Promise<void>((r) => (open = r));
      return open;
    },
  };
}

// (a) Read aloud starts while the mic is held: the press is cancelled, nothing is sent, the mic closes.
{
  const r = rig();
  assert(await r.core.start(r.h), "starts");
  r.emit({ kind: "listening" });
  r.emit({ kind: "partial", text: "hello" });
  r.speak("msg-1");
  assert(r.ev.join() === "listening,partial:hello,cancelled", `(a) cancelled, no final: ${r.ev}`);
  assert(r.log.includes("cancel") && !r.log.includes("stop"), "(a) the native mic is cancelled");
  assert(!r.core.isRunning(), "(a) not running");
  assert(r.speakFns.size === 0 && r.hideFns.size === 0 && r.timers.size === 0, "(a) watchers and timer released");
  r.emit({ kind: "final", text: "late" });
  assert(!r.ev.includes("final:late"), "(a) a late final from the dropped press is ignored");
  // The button works again.
  assert(await r.core.start(r.h), "(a) a new press starts");
}
// Speech already playing at the press is stopped first (half-duplex, unchanged), and is not a cancel.
{
  const r = rig();
  r.speak("old");
  assert(await r.core.start(r.h), "starts over speech");
  assert(r.log[0] === "stopSpeech" && !r.ev.includes("cancelled"), "speech stopped, press kept");
}
// Read aloud starting while the phone is still starting the mic: dropped as soon as it lands.
{
  const r = rig();
  const open = r.gateStart();
  const p = r.core.start(r.h);
  await tick();
  r.speak("msg-2");
  assert(r.ev.join() === "cancelled", "(a) cancelled while starting");
  open();
  assert((await p) === true, "start resolves");
  assert(r.log.filter((l) => l === "cancel").length === 2, "(a) the mic that opened late is closed too");
}

// (b) App pause / page hidden cancels an active hold; nothing sent, mic released.
{
  const r = rig();
  await r.core.start(r.h);
  r.emit({ kind: "partial", text: "words" });
  r.hide();
  assert(r.ev.join() === "partial:words,cancelled", `(b) cancelled, no final: ${r.ev}`);
  assert(r.log.includes("cancel") && !r.core.isRunning(), "(b) mic released, not running");
  r.hide();
  assert(r.ev.filter((e) => e === "cancelled").length === 1, "(b) a second hide does nothing");
}
// No press, no cancel: hiding while idle touches nothing.
{
  const r = rig();
  r.hide();
  r.speak("x");
  assert(r.ev.length === 0 && r.log.length === 0, "(b) idle: nothing happens");
}

// (c) The channel drops before a final or failed event: running resets and the button works again.
{
  const r = rig();
  await r.core.start(r.h);
  r.emit({ kind: "listening" });
  assert(r.core.isRunning() && r.timers.size === 1, "(c) a press has a watchdog");
  const [t] = [...r.timers.values()];
  assert(t.ms === RUN_LIMIT_MS && RUN_LIMIT_MS > 60_000, "(c) the watchdog outlasts the phone's 60 s hold limit");
  t.fn();
  assert(r.ev.at(-1) === `error:${STOPPED_RESPONDING}`, "(c) the user is told");
  assert(!r.core.isRunning() && r.log.includes("cancel"), "(c) running reset, mic released");
  assert(await r.core.start(r.h), "(c) the button starts a new press");
}
// A normal final clears the watchdog: it can no longer fire into a later press.
{
  const r = rig();
  await r.core.start(r.h);
  r.emit({ kind: "final", text: "ok" });
  assert(r.timers.size === 0 && !r.core.isRunning(), "(c) final settles the press");
  assert(r.ev.at(-1) === "final:ok", "final delivered");
}
// The phone sends telemetry AFTER final/failed (DictationMachine.kt): it must still be recorded, once.
{
  const r = rig();
  await r.core.start(r.h);
  r.emit({ kind: "final", text: "ok" });
  r.emit({ kind: "telemetry", run: '{"outcome":"final","heldMs":900}' });
  assert(r.log.filter((l) => l === "run").length === 1, "telemetry after final is recorded once");
  assert(r.ev.join() === "final:ok", "telemetry never reaches the handlers as text");
  await r.core.start(r.h);
  r.emit({ kind: "failed", code: 7, reason: "no match" });
  r.emit({ kind: "telemetry", run: '{"outcome":"failed"}' });
  assert(r.log.filter((l) => l === "run").length === 2, "telemetry after failed is recorded");
}
// Telemetry after a cancel is recorded as the run's own numbers, and is never passed on as text.
{
  const r = rig();
  const seen: string[] = [];
  const core = createDictation({
    speakingNow: () => null, stopSpeech() {}, permission: async () => ({ granted: true, available: true }),
    start: async (onEvent) => { emitCancel = onEvent; }, stop: async () => {}, recordRun: (j) => seen.push(j),
    onSpeaking: () => () => {}, onHidden: (fn) => ((hide = fn), () => {}), setTimer: () => 1, clearTimer() {},
  });
  let emitCancel: (e: DictationEvent) => void = () => {};
  let hide: () => void = () => {};
  await core.start(r.h);
  hide();
  emitCancel({ kind: "telemetry", run: '{"outcome":"cancelled","heldMs":1200}' });
  assert(seen.length === 1 && seen[0].includes('"cancelled"'), "telemetry after a cancel is recorded as cancelled");
  assert(r.ev.join() === "cancelled", "and nothing else reaches the handlers");
}
// A failed start (permission refused) leaves nothing stuck.
{
  const r = rig();
  const core = createDictation({
    speakingNow: () => null, stopSpeech() {}, permission: async () => ({ granted: false, available: true }),
    start: async () => {}, stop: async () => {}, recordRun() {},
    onSpeaking: () => () => {}, onHidden: () => () => {}, setTimer: () => 1, clearTimer() {},
  });
  assert((await core.start(r.h)) === false && !core.isRunning(), "a refused permission is not running");
}

console.log("dictationCore selftest: ok");
