import type { ItemAction } from "../components/ItemMenu";
import type { AgentId, AgentInfo, LibraryRole } from "./ipc";
import { effectiveAgent } from "./roles.ts";

/**
 * The right-click menu of a folder's "+": one item per installed agent, then one per library role
 * (started on the role's own agent when it is installed there, else the default). Defined once so the
 * sidebar's menu is built in one place.
 */
export function folderActions({
  agents,
  roles,
  defaultAgent,
  isRemote,
  start,
}: {
  agents: AgentInfo[];
  roles: LibraryRole[];
  defaultAgent: AgentId;
  isRemote: boolean;
  start: (agent?: AgentId, role?: LibraryRole) => void;
}): ItemAction[] {
  const usable = agents.filter((a) => a.available && a.id !== "grok-cloud");
  const usableIds = usable.map((a) => a.id);
  return [
    ...usable.map((a) => ({
      label: `New ${a.label} session${a.id === defaultAgent ? " (default)" : ""}`,
      onSelect: () => start(a.id),
    })),
    ...roles.map((r) => {
      // The same rule as New Session: the role's agent when usable here, else the default
      // (none when remote, so that computer picks its own).
      const agent = effectiveAgent(false, null, r, usableIds, isRemote ? null : defaultAgent) ?? undefined;
      return { label: `New session with role: ${r.name}`, onSelect: () => start(agent, r) };
    }),
  ];
}
