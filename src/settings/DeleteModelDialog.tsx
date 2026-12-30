import { useEffect, useState } from "react";
import { ModelOptions } from "../components/ModelOptions";
import { errorText, type Model, type ModelSessionUsage } from "../lib/ipc";
import { useStore } from "../lib/store";
import { CHATGPT_SCOPE } from "./chatgptLogin";
import { confirmText, hasReplacement, usageText } from "./deleteModel";
import { input } from "./ProviderPage";

/** Deletes a model Code sessions run on, once the user picked the model they move to. Styled after ConfirmDialog. */
export function DeleteModelDialog({
  model,
  usage,
  onDelete,
  onClose,
}: {
  model: Model;
  usage: ModelSessionUsage;
  /** Rejects when nothing was deleted. */
  onDelete: (replacementId: string) => Promise<void>;
  onClose: () => void;
}) {
  const models = useStore((s) => s.models);
  const providers = useStore((s) => s.providers);
  const [picked, setPicked] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const canMove = hasReplacement(model.id, models, providers);
  // A pick deleted meanwhile (on another computer) is no pick.
  const pickedModel = models.find((m) => m.id === picked && m.id !== model.id);
  const pick = pickedModel?.id ?? null;
  const onPlan = providers.some((p) => p.id === pickedModel?.providerId && p.authMode === "chatgpt_login");

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      // Before Settings' own Escape, which would close Settings too.
      e.stopPropagation();
      if (!busy) onClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [busy, onClose]);

  const submit = async () => {
    if (!pick) return;
    setBusy(true);
    setError(null);
    try {
      await onDelete(pick);
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-[70] flex items-center justify-center bg-black/55 p-6 backdrop-blur-[2px]"
      onClick={() => !busy && onClose()}
    >
      <div
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="delete-model-title"
        aria-describedby="delete-model-body"
        className="w-[min(440px,92vw)] rounded-2xl border border-border bg-raised p-5 shadow-float"
        onClick={(e) => e.stopPropagation()}
      >
        <div id="delete-model-title" className="mb-2 break-words text-sm font-semibold">
          Delete {model.displayName}?
        </div>
        <div id="delete-model-body" className="mb-4 text-xs leading-5 text-muted">
          {usageText(usage)}{" "}
          {canMove ? "Pick the model to use instead." : "Add another model before deleting this one."}
        </div>
        {canMove && (
          <select
            autoFocus
            aria-label="Replacement model"
            className={`${input} mb-4`}
            value={pick ?? ""}
            disabled={busy}
            onChange={(e) => setPicked(e.target.value || null)}
          >
            <ModelOptions value={pick} replacing={model.id} />
          </select>
        )}
        {onPlan && <div className="mb-4 text-xs leading-5 text-muted">{CHATGPT_SCOPE}</div>}
        {error && (
          <div role="alert" className="mb-4 max-h-[30vh] overflow-y-auto break-words text-xs leading-5 text-danger">
            {error}
          </div>
        )}
        <div className="flex justify-end gap-2">
          <button
            autoFocus={!canMove}
            className="h-[34px] rounded-lg px-3.5 text-xs text-muted hover:bg-panel-2 hover:text-fg disabled:opacity-50"
            disabled={busy}
            onClick={onClose}
          >
            Cancel
          </button>
          <button
            className="h-[34px] rounded-lg bg-danger px-3.5 text-xs font-semibold text-bg disabled:opacity-50"
            disabled={!pick || busy}
            onClick={submit}
          >
            {busy ? "Moving…" : confirmText(usage)}
          </button>
        </div>
      </div>
    </div>
  );
}
