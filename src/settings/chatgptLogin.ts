/** ChatGPT plan sign-in UI text and state (pb-20261121-04, PR C). No usage meter: a badge and a settings link. */

export const CHATGPT_BADGE = "ChatGPT subscription";
export const CHATGPT_USAGE_URL = "https://chatgpt.com/settings/usage";

/** What the plan covers. Reused verbatim; the refusals themselves come from the backend (chatgpt_fence). */
export const CHATGPT_SCOPE =
  "Works only in sessions started from this Patchbay window. Browser access, the CLI, the phone, other computers, forks, imports and older sessions can't use your ChatGPT plan; start a new session here.";

export interface ChatGptStatus {
  providerId: string;
  /** False for a provider row synced from another computer: not signed in here. */
  registration: boolean;
  signedIn: boolean;
}

/** The signed-in state shown under the badge; `again` after a failed attempt on a known registration. */
export function chatgptStateText(s: ChatGptStatus | null, again = false): string {
  if (!s) return "";
  if (!s.registration) return "Not signed in on this computer";
  if (s.signedIn) return "Signed in";
  return again ? "Sign in again" : "Not signed in";
}

/** The primary sign-in button's label: a first sign-in, or another try on a known registration. */
export function chatgptSignInLabel(s: ChatGptStatus | null): string {
  return s?.registration ? "Sign in again" : "Sign in with ChatGPT";
}
