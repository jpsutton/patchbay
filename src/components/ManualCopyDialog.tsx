import { useEffect, useRef } from "react";
import { useStore } from "../lib/store";
import { keyLabel } from "../lib/shortcuts";

/**
 * The text a copy could not put on the clipboard, selected, to copy by hand. Browsers give a page
 * opened over plain HTTP no clipboard, which is how Browser access is reached on a private network.
 */
export function ManualCopyDialog() {
  const text = useStore((s) => s.manualCopy);
  const setText = useStore((s) => s.setManualCopy);
  const box = useRef<HTMLTextAreaElement>(null);
  const select = () => {
    box.current?.focus();
    box.current?.setSelectionRange(0, box.current.value.length);
  };

  useEffect(() => {
    if (text === null) return;
    const before = document.activeElement as HTMLElement | null;
    select();
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      setText(null);
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      before?.focus?.();
    };
  }, [text, setText]);

  if (text === null) return null;
  return (
    <div
      className="fixed inset-0 z-[70] flex items-center justify-center bg-black/55 p-6 backdrop-blur-[2px]"
      onClick={() => setText(null)}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="manual-copy-title"
        className="w-[min(520px,92vw)] rounded-2xl border border-border bg-raised p-5 shadow-float"
        onClick={(e) => e.stopPropagation()}
      >
        <div id="manual-copy-title" className="mb-2 text-sm font-semibold">
          Copy this text yourself
        </div>
        <p className="mb-3 text-xs leading-5 text-muted">
          The browser didn't let Patchbay copy it. The text is selected: press {keyLabel("Mod+C")}, or touch and hold it
          and choose Copy.
        </p>
        <textarea
          ref={box}
          readOnly
          value={text}
          aria-label="Text to copy"
          className="mb-4 h-[min(240px,40vh)] w-full resize-none select-text rounded-lg border border-border bg-bg p-3 font-mono text-[13px] outline-none focus:border-accent"
        />
        <div className="flex justify-end gap-2">
          <button className="h-[34px] rounded-lg border border-border px-3.5 text-xs hover:bg-panel-2" onClick={select}>
            Select all
          </button>
          <button
            className="h-[34px] rounded-lg bg-accent px-3.5 text-xs font-semibold text-accent-fg"
            onClick={() => setText(null)}
          >
            Done
          </button>
        </div>
      </div>
    </div>
  );
}
