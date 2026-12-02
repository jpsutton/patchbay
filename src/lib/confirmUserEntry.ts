import type { Entry } from "./store";

type UserEntry = Extract<Entry, { kind: "user" }>;

/** The host confirmed a prompt this window already shows. The optimistic entry carries no
 * origin (attachments included), so stamp it from the event (pb-20261202-28). */
export function confirmUserEntry(x: UserEntry, origin: string | undefined, delivery: string | undefined): UserEntry {
  return {
    ...x,
    ...(!x.origin && origin ? { origin } : {}),
    ...(x.pending && delivery !== "steered" ? { pending: false } : {}),
  };
}
