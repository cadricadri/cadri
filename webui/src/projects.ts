/** `team` = whole Cadri team; `private` = creator + invited members. */
export type ProjectVisibility = "team" | "private";

export type Project = {
  project_id: string;
  name: string;
  git_remote?: string | null;
  visibility: ProjectVisibility | string;
  created_by: string;
  created_at: string;
  updated_at: string;
};

/** Older engines without /api/projects return []. */
export async function loadProjects(headers: HeadersInit): Promise<Project[]> {
  try {
    const response = await fetch("/api/projects", { headers });
    if (response.status === 404) {
      return [];
    }
    if (!response.ok) {
      return [];
    }
    const body = (await response.json()) as unknown;
    return Array.isArray(body) ? (body as Project[]) : [];
  } catch {
    return [];
  }
}
