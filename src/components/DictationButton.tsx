import { useEffect, useRef, useState } from "react";
import { cancelDictation, startDictation, stopDictation } from "../lib/dictation";
import { useStore } from "../lib/store";
import { MicIcon } from "./icons";

/**
 * Hold to talk, on the Android phone app. One press is one utterance: it listens as long as the
 * button is held (the phone's recognizer ending on a pause does not end it), shows what it hears
 * in the box, and on release leaves the final text there, or sends it when "Send when I let go"
 * is on. Dictation never changes text typed before the press.
 */
export function DictationButton({
  disabled,
  onTranscript,
}: {
  disabled?: boolean;
  /** `text` is everything heard in this press; `final` when the press is over; `cancelled` when it was dropped (the box goes back to what it held before). */
  onTranscript: (text: string, final: boolean, cancelled?: boolean) => void;
}) {
  const [phase, setPhase] = useState<"idle" | "starting" | "listening">("idle");
  const held = useRef(false);
  const starting = useRef(false);
  const releasedEarly = useRef(false);
  const cancelledEarly = useRef(false);
  /** Which press the handlers belong to: a late event from a cancelled press must not reach a later one. */
  const press = useRef(0);
  const cb = useRef(onTranscript);
  cb.current = onTranscript;

  // Leaving the screen mid-press abandons it.
  useEffect(
    () => () => {
      if (!held.current) return;
      press.current++;
      // Not started yet: the start that is still in flight must be dropped when it lands.
      if (starting.current) cancelledEarly.current = true;
      cancelDictation();
    },
    [],
  );

  const down = (e: React.PointerEvent) => {
    if (disabled || held.current) return;
    e.currentTarget.setPointerCapture?.(e.pointerId);
    held.current = true;
    starting.current = true;
    releasedEarly.current = false;
    cancelledEarly.current = false;
    setPhase("starting");
    const mine = ++press.current;
    const live = () => mine === press.current && held.current && !cancelledEarly.current;
    void startDictation({
      onListening: () => live() && setPhase("listening"),
      onPartial: (t) => live() && cb.current(t, false),
      onFinal: (t) => {
        if (!live()) return;
        held.current = false;
        setPhase("idle");
        cb.current(t, true);
      },
      // Read aloud began, or the app went to the background, mid-press: dropped, nothing sent.
      onCancelled: () => {
        if (mine !== press.current || !held.current) return;
        if (starting.current) {
          cancelledEarly.current = true; // dropped when the start that is in flight lands
          return;
        }
        held.current = false;
        press.current++;
        setPhase("idle");
        cb.current("", true, true);
      },
      onError: (m) => {
        if (!live()) return;
        held.current = false;
        setPhase("idle");
        useStore.getState().setToast(m);
        cb.current("", true);
      },
    }).then((ok) => {
      starting.current = false;
      if (!ok) {
        // It never started (an error was already shown): do not stay on "starting".
        held.current = false;
        setPhase("idle");
        return;
      }
      // Let go (or cancelled) before the phone had started: finish, or drop, at once.
      if (cancelledEarly.current) {
        held.current = false;
        press.current++;
        setPhase("idle");
        cancelDictation();
        cb.current("", true, true);
      } else if (releasedEarly.current) stopDictation();
    });
  };

  const up = () => {
    if (!held.current) return;
    if (starting.current) releasedEarly.current = true;
    else stopDictation();
  };

  // The system took the gesture (a swipe, an app switch): the user did not let go, so nothing is
  // finished and nothing is sent, even with "Send when I let go" on.
  const cancel = () => {
    if (!held.current) return;
    if (starting.current) {
      cancelledEarly.current = true;
      return;
    }
    held.current = false;
    press.current++;
    setPhase("idle");
    cancelDictation();
    cb.current("", true, true);
  };

  const on = phase !== "idle";
  const label = "Hold to dictate";
  return (
    <button
      type="button"
      className={`flex h-9 w-9 shrink-0 touch-none select-none items-center justify-center rounded-[10px] border transition-colors disabled:opacity-40 ${
        on ? "border-accent bg-accent text-accent-fg" : "border-border text-muted hover:bg-panel-2/60 hover:text-fg"
      }`}
      onPointerDown={down}
      onPointerUp={up}
      onPointerCancel={cancel}
      onContextMenu={(e) => e.preventDefault()}
      disabled={disabled}
      title={label}
      aria-label={label}
      aria-pressed={on}
    >
      <MicIcon size={16} />
    </button>
  );
}
