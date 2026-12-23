import type { GrokCloudConfig, GrokCloudTarget } from "../lib/ipc";

const targets: Record<GrokCloudTarget, string> = {
  cloud: "Managed cloud",
  machine: "Named machine",
  pool: "Worker pool",
};

export const grokCloudWarning = "Grok runs remotely and can edit code and run commands without asking Patchbay for approval. Your Grok account may be billed.";

export function grokCloudTargetLabel(config: GrokCloudConfig) {
  return config.target === "cloud" ? targets.cloud : `${targets[config.target]} · ${config.name}`;
}

export function normalizeGrokCloudConfig(config: GrokCloudConfig): GrokCloudConfig {
  return {
    ...config,
    repo: config.repo.trim(),
    startingRef: config.startingRef.trim(),
    name: config.target === "cloud" ? "" : config.name.trim(),
  };
}

export function GrokCloudFields({ config, models, onChange, inputClass }: {
  config: GrokCloudConfig;
  models: string[];
  onChange: (config: GrokCloudConfig) => void;
  inputClass: string;
}) {
  const field = (key: "repo" | "startingRef" | "name", label: string, placeholder?: string) => (
    <label className="flex min-w-0 flex-col gap-1 text-xs text-muted">
      {label}
      <input
        className={inputClass}
        value={config[key]}
        placeholder={placeholder}
        onChange={(e) => onChange({ ...config, [key]: e.target.value })}
        autoComplete="off"
        spellCheck={false}
      />
    </label>
  );
  return (
    <div className="flex flex-col gap-3">
      {field("repo", "Repository URL", "https://github.com/owner/repo")}
      {field("startingRef", "Starting ref", "Branch or full commit SHA")}
      <label className="flex flex-col gap-1 text-xs text-muted">
        Model
        <select className={inputClass} value={config.model} onChange={(e) => onChange({ ...config, model: e.target.value })}>
          <option value="">{models.length ? "Choose a model" : "Models load after connecting"}</option>
          {config.model && !models.includes(config.model) && <option value={config.model} disabled>{config.model} (unavailable)</option>}
          {models.map((model) => <option key={model} value={model}>{model}</option>)}
        </select>
      </label>
      <label className="flex flex-col gap-1 text-xs text-muted">
        Execution target
        <select className={inputClass} value={config.target} onChange={(e) => onChange({
          ...config, target: e.target.value as GrokCloudTarget, name: "",
        })}>
          {(Object.keys(targets) as GrokCloudTarget[]).map((target) => <option key={target} value={target}>{targets[target]}</option>)}
        </select>
      </label>
      {config.target !== "cloud" && field("name", config.target === "machine" ? "Machine name" : "Pool name")}
    </div>
  );
}
