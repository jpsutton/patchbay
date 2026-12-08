import { CHATGPT_SCOPE, chatgptSignInLabel, chatgptStateText } from "./chatgptLogin.ts";

function assert(cond: unknown, msg: string) {
  if (!cond) throw new Error(`chatgptLogin.selftest: ${msg}`);
}

assert(CHATGPT_SCOPE.startsWith("Works only in sessions started from this Patchbay window."), "scope leads with where it works");
assert(CHATGPT_SCOPE.includes("Browser access, the CLI, the phone, other computers, forks, imports and older sessions"), "scope names every other path");
assert(CHATGPT_SCOPE.endsWith("start a new session here."), "scope says what to do");

assert(chatgptStateText(null) === "", "nothing until status loads");
assert(chatgptStateText({ providerId: "p", registration: false, signedIn: false }) === "Not signed in on this computer", "synced row");
assert(chatgptStateText({ providerId: "p", registration: true, signedIn: true }) === "Signed in", "signed in");
assert(chatgptStateText({ providerId: "p", registration: true, signedIn: false }) === "Not signed in", "known registration, no error");
assert(chatgptStateText({ providerId: "p", registration: true, signedIn: false }, true) === "Sign in again", "after a failed attempt");

assert(chatgptSignInLabel(null) === "Sign in with ChatGPT", "first sign-in");
assert(chatgptSignInLabel({ providerId: "p", registration: true, signedIn: false }) === "Sign in again", "another try");
