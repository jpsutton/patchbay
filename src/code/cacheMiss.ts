/** Pure parts of the cache-miss banner, so a selftest can run them without a DOM. */

/** The model picker: the combobox button on desktop (its label adds the current model), the select in the mobile sheet. */
export const MODEL_PICKER = '[role="combobox"][aria-label^="Agent model"], select[aria-label="Agent model"]';

export type SwitchOutcome = "open" | "disabled" | "missing";

/** What "Switch model" can do with what the page has: open the picker, or say why it cannot. */
export function switchModelOutcome(picker: { disabled?: boolean } | null): SwitchOutcome {
  if (!picker) return "missing";
  return picker.disabled ? "disabled" : "open";
}

export const SWITCH_UNAVAILABLE: Record<Exclude<SwitchOutcome, "open">, string> = {
  disabled: "The model picker is off while a reply is running or the agent is starting. Try again when it finishes.",
  missing: "This agent has no model list here. Change the model or provider in Settings.",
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
