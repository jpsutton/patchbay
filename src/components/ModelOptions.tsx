import { useStore } from "../lib/store";
import { CHATGPT_BADGE } from "../settings/chatgptLogin";

/**
 * The `<option>`s of a model select: every model grouped by provider, the default marked, and
 * a "Select model" placeholder while nothing is chosen. The select around it sets the look.
 * `replacing` is a model about to be deleted: it is left out, and ChatGPT plan providers are marked.
 */
export function ModelOptions({ value, replacing }: { value: string | null; replacing?: string }) {
  const models = useStore((s) => s.models);
  const providers = useStore((s) => s.providers);
  const defaultModelRef = useStore((s) => s.defaultModelRef);
  return (
    <>
      {value === null && <option value="">Select model</option>}
      {providers.map((p) => {
        const ms = models.filter((m) => m.providerId === p.id && m.id !== replacing);
        if (ms.length === 0) return null;
        return (
          <optgroup key={p.id} label={replacing && p.authMode === "chatgpt_login" ? `${p.name} (${CHATGPT_BADGE})` : p.name}>
            {ms.map((m) => (
              <option key={m.id} value={m.id}>
                {m.displayName}
                {m.id === defaultModelRef ? " (default)" : ""}
              </option>
            ))}
          </optgroup>
        );
      })}
    </>
  );
}
