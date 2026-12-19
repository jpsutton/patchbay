import { useEffect, useReducer } from "react";
import type { CacheMiss } from "../lib/ipc";
import { BANNER_START, MODEL_PICKER, SWITCH_UNAVAILABLE, bannerReducer, switchModelOutcome, type BannerState } from "./cacheMiss";

/** Non-blocking warning that the provider's prompt cache keeps missing: every turn is billed for the full prompt. */
export function CacheMissBanner({ miss, initial = BANNER_START }: { miss: CacheMiss | null | undefined; initial?: BannerState }) {
  const [{ dismissed, details, note }, dispatch] = useReducer(bannerReducer, initial);
  useEffect(() => {
    if (!miss) dispatch({ type: "reset" });
  }, [miss]);
  if (!miss || dismissed) return null;
  const what = [miss.provider, miss.model].filter(Boolean).join(" ");
  const switchModel = () => {
    const picker = document.querySelector<HTMLButtonElement | HTMLSelectElement>(MODEL_PICKER);
    const outcome = switchModelOutcome(picker);
    if (outcome !== "open") return dispatch({ type: "note", note: SWITCH_UNAVAILABLE[outcome] });
    dispatch({ type: "note", note: null });
    picker!.focus();
    // The desktop picker is a button that toggles its own list; a native select opens through showPicker.
    if (picker instanceof HTMLSelectElement) {
      try {
        picker.showPicker?.();
      } catch {
        // Not displayed (a closed sheet): the focus above is all that can be done.
      }
    } else if (picker!.getAttribute("aria-expanded") !== "true") picker!.click();
  };
  const btn = "rounded border border-line px-2 py-0.5 text-muted hover:text-fg";
  return (
    <div role="status" className="mx-3 mb-2 rounded border border-warn px-3 py-2 text-[12px] leading-5 text-fg">
      <div>
        The prompt cache is not hitting{what ? ` on ${what}` : ""}. Each turn is billed for the full ~
        {miss.input.toLocaleString()}-token prompt, so your usage limit drains much faster. Consider switching model or provider.
      </div>
      <div className="mt-1.5 flex flex-wrap gap-2">
        <button type="button" className={btn} onClick={switchModel}>
          Switch model
        </button>
        <button type="button" className={btn} aria-expanded={details} onClick={() => dispatch({ type: "details" })}>
          Details
        </button>
        <button type="button" className={btn} onClick={() => dispatch({ type: "dismiss" })}>
          Dismiss
        </button>
      </div>
      {note && <div className="mt-1.5 text-muted">{note}</div>}
      {details && (
        <ul className="mt-1.5 font-mono text-[11px] text-muted">
          {miss.turns.map((t, i) => (
            <li key={i}>
              turn {i + 1}: {t.cached.toLocaleString()} cached of {t.input.toLocaleString()} input tokens
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
