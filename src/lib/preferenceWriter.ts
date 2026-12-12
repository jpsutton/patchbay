/**
 * The desktop backend replaces the whole preferences document. A blur and a click can
 * save different fields before the first write returns. Merge each patch only
 * when it reaches the front of this window's queue, using the latest saved state.
 */
export function preferenceWriter<T extends object>(
  current: () => T,
  persist: (next: T, patch: Partial<T>) => Promise<void>,
  apply: (next: T) => void,
) {
  let tail = Promise.resolve<string | null>(null);
  return (patch: Partial<T> | (() => Promise<T>)) => {
    tail = tail.then(async () => {
      try {
        if (typeof patch === "function") {
          // A reset must run after any pending blur save, then read the inherited value.
          apply(await patch());
        } else {
          const next = { ...current(), ...patch };
          await persist(next, patch);
          apply(next);
        }
        return null;
      } catch (error) {
        // Report the failure to this caller and let the next patch proceed.
        return String(error);
      }
    });
    return tail;
  };
}
