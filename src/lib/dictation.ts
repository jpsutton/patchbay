/**
 * Push-to-talk dictation on the Android phone app (pb-20261106-08). The phone's own recognizer does the
 * listening; this is the app side: ask for the microphone, start and stop a press, hand back the text,
 * keep the run log. Half-duplex with Read aloud: the mic is not used while the phone is speaking.
 */
import { api } from "./ipc";
import { isAndroidApp } from "./platform";
import { speakingNow, stopSpeech, subscribeSpeaking } from "./speech";
import { createDictation, MIC_DENIED, NO_RECOGNIZER, type DictationHandlers } from "./dictationCore";
import { loadRuns, parseRun, pushRun, formatRuns, type DictationRunLog } from "./dictationLog";

const KEY = "pb.dictation.runs";

export function dictationSupported(): boolean {
  return isAndroidApp();
}

export { MIC_DENIED, NO_RECOGNIZER };
export type { DictationHandlers };

export function loadLog(): DictationRunLog[] {
  try {
    return loadRuns(localStorage.getItem(KEY));
  } catch {
    return [];
  }
}

export function clearLog() {
  try {
    localStorage.removeItem(KEY);
  } catch {
    /* storage unavailable */
  }
}

export function logText(): string {
  return formatRuns(loadLog());
}

function recordRun(json: string) {
  const run = parseRun(json, new Date().toISOString());
  if (!run) return;
  try {
    localStorage.setItem(KEY, JSON.stringify(pushRun(loadLog(), run)));
  } catch {
    /* storage unavailable */
  }
}

const core = createDictation({
  speakingNow,
  stopSpeech,
  permission: () => api.dictationPermission(),
  start: (onEvent) => api.dictationStart(onEvent),
  stop: (cancel) => api.dictationStop(cancel),
  recordRun,
  onSpeaking: subscribeSpeaking,
  onHidden: (fn) => {
    // The app paused or the page hid: Android WebViews report both as `visibilitychange` / `pagehide`.
    const hidden = () => document.visibilityState === "hidden" && fn();
    document.addEventListener("visibilitychange", hidden);
    window.addEventListener("pagehide", fn);
    return () => {
      document.removeEventListener("visibilitychange", hidden);
      window.removeEventListener("pagehide", fn);
    };
  },
  setTimer: (fn, ms) => setTimeout(fn, ms),
  clearTimer: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
});

/** Button down. Returns false (after calling `onError`) when it could not start. */
export const startDictation = core.start;

/** Button up: finish what was heard. */
export const stopDictation = core.stop;

/** Abandon the press (the screen went away). */
export const cancelDictation = core.cancel;
