/** Pure parts of the cache-miss banner, so a selftest can run them without a DOM. */

/** The model picker: the combobox button on desktop (its label adds the current model), the select in the mobile sheet. */
export const MODEL_PICKER = '[role="combobox"][aria-label^="Agent model"], select[aria-label="Agent model"]';

/**
 * The picker in the pane that owns `from`. A pane's footer may also hold a hidden copy of the picker
 * (a control moved into the overflow menu stays mounted, `data-footer-moved`): skip it, the live copy is in the menu.
 */
export function findPicker(from: Element): HTMLButtonElement | HTMLSelectElement | null {
  const scope = from.closest("[data-pane]") ?? document;
  const all = scope.querySelectorAll<HTMLButtonElement | HTMLSelectElement>(MODEL_PICKER);
  return Array.from(all).find((el) => !el.closest("[data-footer-moved]")) ?? null;
}

export type SwitchOutcome = "open" | "disabled" | "missing";

/** What "Switch model" can do with what the page has: open the picker, or say why it cannot. */
export function switchModelOutcome(picker: { disabled?: boolean } | null): SwitchOutcome {
  if (!picker) return "missing";
  return picker.disabled ? "disabled" : "open";
}

export const SWITCH_UNAVAILABLE: Record<Exclude<SwitchOutcome, "open">, string> = {
  disabled: "The model picker is off while a reply is running or the agent is starting. Try again when it finishes.",
  missing: "No model picker is visible. If the composer overflow menu is closed, open it to pick a model, or change the model or provider in Settings.",
};

export interface BannerState {
  dismissed: boolean;
  details: boolean;
  /** Why "Switch model" did nothing, shown in the banner. */
  note: string | null;
}

export type BannerAction = { type: "dismiss" } | { type: "details" } | { type: "note"; note: string | null } | { type: "reset" };

export const BANNER_START: BannerState = { dismissed: false, details: false, note: null };

export function bannerReducer(s: BannerState, a: BannerAction): BannerState {
  switch (a.type) {
    case "dismiss":
      return { ...s, dismissed: true };
    case "details":
      return { ...s, details: !s.details };
    case "note":
      return { ...s, note: a.note };
    // A later hit clears the warning; a new streak after that is shown again.
    case "reset":
      return BANNER_START;
  }
}

/** Focus and open the model picker of the pane that owns `from`; says why when it cannot. */
export function openModelPicker(from: Element): SwitchOutcome {
  const picker = findPicker(from);
  const outcome = switchModelOutcome(picker);
  if (outcome !== "open" || !picker) return outcome;
  picker.focus();
  // The desktop picker is a button that toggles its own list; a native select opens through showPicker.
  if (picker instanceof HTMLSelectElement) {
    try {
      picker.showPicker?.();
    } catch {
      // Not displayed (a closed sheet): the focus above is all that can be done.
    }
  } else if (picker.getAttribute("aria-expanded") !== "true") picker.click();
  return "open";
}
