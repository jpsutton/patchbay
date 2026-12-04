/**
 * The turn-taking of one dictation press on the app side, with every outside thing injected so
 * `dictationCore.selftest.ts` can run it without a phone (pb-20261203-20). `dictation.ts` wires the
 * real ones. No audio or spoken text is stored or logged here: text only passes through to the handlers.
 */
import type { DictationEvent } from "./ipc";

export const MIC_DENIED =
  "Microphone access is off. Allow it for Patchbay in the phone's Settings > Apps > Patchbay > Permissions, then try again.";
export const NO_RECOGNIZER = "This phone has no speech recognizer. Install or enable Google's speech services.";
export const STOPPED_RESPONDING = "Dictation stopped responding. Try again.";

/**
 * The longest a press can last before the phone must have said something final: its hold limit (60 s),
 * its finish watchdog (2.5 s) and a margin. Past it the channel is taken as dropped (DictationMachine.kt).
 */
export const RUN_LIMIT_MS = 60_000 + 2_500 + 7_500;

export interface DictationHandlers {
  /** The recognizer is listening: the user may speak. */
  onListening: () => void;
  /** Everything heard so far in this press. */
  onPartial: (text: string) => void;
  /** The press is over. Empty when nothing was heard. */
  onFinal: (text: string) => void;
  onError: (message: string) => void;
  /** The press was dropped, nothing sent: Read aloud began, or the app went to the background. */
  onCancelled: () => void;
}

export interface DictationDeps {
  speakingNow: () => string | null;
  stopSpeech: () => void;
  permission: () => Promise<{ granted: boolean; available: boolean }>;
  start: (onEvent: (e: DictationEvent) => void) => Promise<void>;
  /** `cancel` true drops the run; false finishes what was heard. */
  stop: (cancel: boolean) => Promise<void>;
  recordRun: (json: string) => void;
  /** Calls `fn` when Read aloud starts speaking; returns how to stop listening for it. */
  onSpeaking: (fn: () => void) => () => void;
  /** Calls `fn` when the app is paused or the page hidden; returns how to stop listening for it. */
  onHidden: (fn: () => void) => () => void;
  setTimer: (fn: () => void, ms: number) => unknown;
  clearTimer: (t: unknown) => void;
}

export function createDictation(d: DictationDeps) {
  let running = false;
  /** Which press is live: a late event from an earlier one must not reach this one. */
  let run = 0;
  let timer: unknown = null;
  let unwatch: Array<() => void> = [];

  const settle = () => {
    running = false;
    run++;
    if (timer !== null) d.clearTimer(timer);
    timer = null;
    unwatch.forEach((f) => f());
    unwatch = [];
  };

  /** Drop the press: nothing is sent, the mic is released. */
  const abort = (h: DictationHandlers) => {
    if (!running) return;
    settle();
    void d.stop(true).catch(() => {});
    h.onCancelled();
  };

  async function start(h: DictationHandlers): Promise<boolean> {
    if (running) return false;
    running = true;
    const mine = ++run;
    const live = () => running && mine === run;
    // Read aloud starting while the mic is held, or the app going to the background: the press is dropped.
    unwatch = [d.onSpeaking(() => d.speakingNow() !== null && abort(h)), d.onHidden(() => abort(h))];
    try {
      // Half-duplex: stop the phone talking before the mic opens, or it transcribes itself.
      if (d.speakingNow() !== null) d.stopSpeech();
      const perm = await d.permission();
      if (!perm.granted) throw new Error(MIC_DENIED);
      if (!perm.available) throw new Error(NO_RECOGNIZER);
      if (!live()) return true; // dropped while the permission was asked
      // The channel can drop with no final or failed event: free the button when the press cannot still be going.
      // Armed once the prompt is answered, so a slow tap on it is not a drop.
      timer = d.setTimer(() => {
        if (!live()) return;
        settle();
        void d.stop(true).catch(() => {});
        h.onError(STOPPED_RESPONDING);
      }, RUN_LIMIT_MS);
      await d.start((e) => {
        // The phone sends the run's numbers right AFTER the final or failed event (the press is already
        // settled by then) and after a cancel: they belong to this press's own channel, so always keep them.
        if (e.kind === "telemetry") return d.recordRun(e.run);
        if (!live()) return;
        switch (e.kind) {
          case "listening":
            h.onListening();
            break;
          case "partial":
            h.onPartial(e.text);
            break;
          case "final":
            settle();
            h.onFinal(e.text);
            break;
          case "failed":
            settle();
            h.onError(`Dictation failed: ${e.reason}`);
            break;
        }
      });
      // Dropped while the phone was starting: the mic it just opened must close.
      if (!live()) void d.stop(true).catch(() => {});
      return true;
    } catch (err) {
      if (live()) settle();
      h.onError(typeof err === "string" ? err : err instanceof Error ? err.message : "Dictation could not start");
      return false;
    }
  }

  return {
    start,
    /** Button up: finish what was heard. */
    stop: () => void d.stop(false).catch(() => {}),
    /** Abandon the press (the screen went away). */
    cancel: () => {
      if (!running) return;
      settle();
      void d.stop(true).catch(() => {});
    },
    isRunning: () => running,
  };
}
