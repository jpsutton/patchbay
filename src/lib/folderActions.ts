import type { ItemAction } from "../components/ItemMenu";
import type { AgentId, AgentInfo, LibraryRole } from "./ipc";

/**
 * The right-click menu of a folder's "+": one item per installed agent, then one per library role
 * (started on the role's own agent when it is installed there, else the default). Defined once so the
 * sidebar and any other place that offers "new session here" list the same things.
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
  const usable = agents.filter((a) => a.available);
  return [
    ...usable.map((a) => ({
      label: `New ${a.label} session${a.id === defaultAgent ? " (default)" : ""}`,
      onSelect: () => start(a.id),
    })),
    ...roles.map((r) => {
      const agent = r.agent && usable.some((a) => a.id === r.agent) ? r.agent : isRemote ? undefined : defaultAgent;
      return { label: `New session with role: ${r.name}`, onSelect: () => start(agent, r) };
    }),
  ];
}
