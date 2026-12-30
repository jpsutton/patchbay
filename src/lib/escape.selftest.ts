/**
 * Escape on an open overlay must not also stop the running turn, and an overlay nobody can
 * see must not keep Escape from stopping it.
 * Run: node --experimental-strip-types src/lib/escape.selftest.ts
 */
import { claimEscape, overlayOwnsEscape } from "./escape.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

/** A document whose overlay query finds one element per entry: true when it sits in an inert view. */
const doc = (...inert: boolean[]) => {
  let asked = "";
  const root = {
    querySelectorAll: (selector: string) => {
      asked = selector;
      return inert.map((i) => ({ closest: (s: string) => (i && s === "[inert]" ? {} : null) }));
    },
  } as unknown as Document;
  return { root, asked: () => asked };
};

const none = doc();
assert(!overlayOwnsEscape(none.root), "nothing open: Escape stops the turn");
assert(none.asked() === '[aria-modal="true"], [role="menu"]', "modal dialogs and menus are what count");
assert(overlayOwnsEscape(doc(false).root), "an open overlay takes Escape");
assert(!overlayOwnsEscape(doc(true).root), "an overlay in a hidden view does not");
assert(overlayOwnsEscape(doc(true, false).root), "a visible overlay behind a hidden one does");

/** Whether an overlay (in an inert view or not) marks the key as handled. */
const claims = (inert: boolean) => {
  let claimed = false;
  const overlay = { closest: (s: string) => (inert && s === "[inert]" ? {} : null) } as unknown as Element;
  claimEscape({ preventDefault: () => (claimed = true) }, overlay);
  return claimed;
};
assert(claims(false), "a visible overlay claims its Escape");
assert(!claims(true), "one in a hidden view leaves it to the app");

console.log("escape selftest: ok");
