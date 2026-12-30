import { takeoverCandidates, takeoverLabel } from "../lib/roles";
import { memberName, remoteHost, useStore } from "../lib/store";
import { fmtAgo } from "../lib/format";

/** Which session a takeover role replaces. "" is nobody. `selfId` leaves out the session taking over. */
export function TakeoverSelect({
  value,
  onChange,
  selfId,
  className,
}: {
  value: string;
  onChange: (id: string) => void;
  selfId?: string;
  className: string;
}) {
  const sessions = useStore((s) => s.codeSessions);
  const mesh = useStore((s) => s.mesh);
  return (
    <select className={className} value={value} aria-label="Takes over from" onChange={(e) => onChange(e.target.value)}>
      <option value="">Nobody</option>
      {takeoverCandidates(sessions, selfId).map((c) => (
        <option key={c.id} value={c.id}>
          {takeoverLabel(c, fmtAgo(c.updatedAt), remoteHost(c, mesh) && memberName(mesh, remoteHost(c, mesh)))}
        </option>
      ))}
    </select>
  );
}
