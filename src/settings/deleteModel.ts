/** Texts and rules of the dialog that deletes a model Code sessions run on (pb-20261223-05). */
import type { Model, ModelSessionUsage, Provider } from "../lib/ipc";

export function usageText({ total, archived }: ModelSessionUsage): string {
  const some = archived > 0 ? ` (${archived} archived)` : "";
  return total === 1 ? `1 Code session uses this model${some}.` : `${total} Code sessions use this model${some}.`;
}

export function confirmText({ total }: ModelSessionUsage): string {
  return total === 1 ? "Move 1 session and delete" : `Move ${total} sessions and delete`;
}

/** Whether the picker has anything to offer: a model other than `id`, under a provider that is listed. */
export function hasReplacement(id: string, models: Pick<Model, "id" | "providerId">[], providers: Pick<Provider, "id">[]): boolean {
  return models.some((m) => m.id !== id && providers.some((p) => p.id === m.providerId));
}
