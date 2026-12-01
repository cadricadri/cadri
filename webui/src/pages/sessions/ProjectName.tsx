import { type CSSProperties } from "react";
import { accentFor } from "../../funNames";

/** Project label with a stable Cadri accent, matching the user chip. */
export function ProjectName({ projectId, name }: { projectId: string; name: string }) {
  return (
    <span className="user-name" style={{ "--user-color": accentFor(projectId) } as CSSProperties}>
      <i className="user-swatch" aria-hidden="true" />
      <span>{name}</span>
    </span>
  );
}
