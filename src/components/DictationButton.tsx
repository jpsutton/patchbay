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
  /** `text` is everything heard in this press; `final` when the press is over. */
  onTranscript: (text: string, final: boolean) => void;
}) {
  const [phase, setPhase] = useState<"idle" | "starting" | "listening">("idle");
  const held = useRef(false);
  const starting = useRef(false);
  const releasedEarly = useRef(false);
  const cb = useRef(onTranscript);
  cb.current = onTranscript;

  // Leaving the screen mid-press abandons it.
  useEffect(() => () => { if (held.current) cancelDictation(); }, []);

  const down = (e: React.PointerEvent) => {
    if (disabled || held.current) return;
    e.currentTarget.setPointerCapture?.(e.pointerId);
    held.current = true;
    starting.current = true;
    releasedEarly.current = false;
    setPhase("starting");
    void startDictation({
      onListening: () => setPhase("listening"),
      onPartial: (t) => cb.current(t, false),
      onFinal: (t) => {
        held.current = false;
        setPhase("idle");
        cb.current(t, true);
      },
      onError: (m) => {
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
      // Let go before the phone had started: finish at once.
      if (releasedEarly.current) stopDictation();
    });
  };

  const up = () => {
    if (!held.current) return;
    if (starting.current) releasedEarly.current = true;
    else stopDictation();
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
      onPointerCancel={up}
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
