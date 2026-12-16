import { createElement } from "react";

/** An error returned by the host, including a refused worker restart. */
export function CodeErrorEntry({
  text,
  onCompact,
  onRewind,
}: {
  text: string;
  /** The same error keeps coming back: repair offers, shown only then. */
  onCompact?: () => void;
  onRewind?: () => void;
}) {
  const actions = onCompact || onRewind;
  return createElement(
    "div",
    { className: "rounded-lg border border-danger/40 bg-danger/10 px-3 py-2 font-mono text-xs text-danger" },
    createElement("div", { className: "whitespace-pre-wrap" }, text),
    actions &&
      createElement(
        "div",
        { className: "mt-2 flex flex-wrap items-center gap-2 font-sans text-[11px] text-muted" },
        createElement("span", null, "Keeps failing the same way."),
        onCompact &&
          createElement(
            "button",
            { type: "button", onClick: onCompact, className: "rounded border border-line px-2 py-0.5 text-muted hover:text-fg" },
            "Compact and retry",
          ),
        onRewind &&
          createElement(
            "button",
            { type: "button", onClick: onRewind, className: "rounded border border-line px-2 py-0.5 text-muted hover:text-fg" },
            "Rewind to before this turn",
          ),
      ),
  );
}
