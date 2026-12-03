/**
 * Push-to-talk dictation on the Android phone app (pb-20261106-08). The phone's own recognizer does the
 * listening; this is the app side: ask for the microphone, start and stop a press, hand back the text,
 * keep the run log. Half-duplex with Read aloud: the mic is not used while the phone is speaking.
 */
import { api, type DictationEvent } from "./ipc";
import { isAndroidApp } from "./platform";
import { speakingNow, stopSpeech } from "./speech";
import { loadRuns, parseRun, pushRun, formatRuns, type DictationRunLog } from "./dictationLog";

const KEY = "pb.dictation.runs";

export function dictationSupported(): boolean {
  return isAndroidApp();
}

export const MIC_DENIED =
  "Microphone access is off. Allow it for Patchbay in the phone's Settings > Apps > Patchbay > Permissions, then try again.";
export const NO_RECOGNIZER = "This phone has no speech recognizer. Install or enable Google's speech services.";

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

export interface DictationHandlers {
  /** The recognizer is listening: the user may speak. */
  onListening: () => void;
  /** Everything heard so far in this press. */
  onPartial: (text: string) => void;
  /** The press is over. Empty when nothing was heard or the press was cancelled. */
  onFinal: (text: string) => void;
  onError: (message: string) => void;
}

let running = false;

/** Button down. Returns false (after calling `onError`) when it could not start. */
export async function startDictation(h: DictationHandlers): Promise<boolean> {
  if (running) return false;
  running = true;
  try {
    // Half-duplex: stop the phone talking before the mic opens, or it transcribes itself.
    if (speakingNow()) stopSpeech();
    const perm = await api.dictationPermission();
    if (!perm.granted) throw new Error(MIC_DENIED);
    if (!perm.available) throw new Error(NO_RECOGNIZER);
    await api.dictationStart((e: DictationEvent) => {
      switch (e.kind) {
        case "listening":
          h.onListening();
          break;
        case "partial":
          h.onPartial(e.text);
          break;
        case "final":
          running = false;
          h.onFinal(e.text);
          break;
        case "failed":
          running = false;
          h.onError(`Dictation failed: ${e.reason}`);
          break;
        case "telemetry":
          recordRun(e.run);
          break;
      }
    });
    return true;
  } catch (err) {
    running = false;
    h.onError(typeof err === "string" ? err : err instanceof Error ? err.message : "Dictation could not start");
    return false;
  }
}

/** Button up: finish what was heard. */
export function stopDictation() {
  void api.dictationStop(false).catch(() => {});
}

/** Abandon the press (the screen went away). */
export function cancelDictation() {
  running = false;
  void api.dictationStop(true).catch(() => {});
}
