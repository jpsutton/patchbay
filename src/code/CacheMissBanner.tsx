import { useEffect, useState } from "react";
import type { CacheMiss } from "../lib/ipc";

/** Non-blocking warning that the provider's prompt cache keeps missing: every turn is billed for the full prompt. */
export function CacheMissBanner({ miss }: { miss: CacheMiss | null | undefined }) {
  const [dismissed, setDismissed] = useState(false);
  const [details, setDetails] = useState(false);
  // A later hit clears the warning; a new streak after that should be shown again.
  useEffect(() => {
    if (!miss) {
      setDismissed(false);
      setDetails(false);
    }
  }, [miss]);
  if (!miss || dismissed) return null;
  const what = [miss.provider, miss.model].filter(Boolean).join(" ");
  const focusModel = () => document.querySelector<HTMLElement>('[aria-label="Agent model"]')?.focus();
  const btn = "rounded border border-line px-2 py-0.5 text-muted hover:text-fg";
  return (
    <div role="status" className="mx-3 mb-2 rounded border border-warn px-3 py-2 text-[12px] leading-5 text-fg">
      <div>
        The prompt cache is not hitting{what ? ` on ${what}` : ""}. Each turn is billed for the full ~
        {miss.input.toLocaleString()}-token prompt, so your usage limit drains much faster. Consider switching model or provider.
      </div>
      <div className="mt-1.5 flex flex-wrap gap-2">
        <button type="button" className={btn} onClick={focusModel}>
          Switch model
        </button>
        <button type="button" className={btn} aria-expanded={details} onClick={() => setDetails((d) => !d)}>
          Details
        </button>
        <button type="button" className={btn} onClick={() => setDismissed(true)}>
          Dismiss
        </button>
      </div>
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
