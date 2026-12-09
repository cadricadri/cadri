import type { MemoryCommit } from "../memories/types";

export type MemoryBook = "team" | "personal";

export type LinkedCommit = MemoryCommit & { book: MemoryBook };

export type SessionRow = {
  session_id: string;
  hook_event: string | null;
  created_at: string;
  updated_at: string;
  bytes: number;
  preview: string;
  user_id?: string;
  harness?: string;
  harness_version?: string;
  model?: string;
  model_version?: string;
  compaction_summary?: string;
  /** First thing the person typed. */
  prompt?: string;
  started_at: string;
  ended_at: string;
  user_turns: number;
  assistant_turns: number;
  tool_call_count: number;
  event_count: number;
  tool_counts: Record<string, number>;
  has_writes: boolean;
  memory_commits: LinkedCommit[];
  project_id?: string | null;
  cwd?: string | null;
  git_remote?: string | null;
  git_root?: string | null;
};

export type ChatMessage = {
  role: "user" | "assistant";
  /** For the assistant, the reply after the turn's last tool call. */
  text: string;
  /** Assistant narration written between tool calls. */
  notes?: string[];
  at?: string;
};

export type ToolCall = {
  name: string;
  at?: string;
};

/** A design written down before building. Tool calls stay out of the chat. */
export type SessionPlan = {
  title: string;
  overview?: string;
  body: string;
  source: string;
  /** Chat message this plan follows, so the card sits in the thread there. */
  after_message?: number;
};

/** A canvas written beside the chat, stored as the markdown the page can render. */
export type SessionCanvas = {
  slug: string;
  title: string;
  body: string;
  source: string;
  after_message?: number;
};

export type SessionDetail = SessionRow & {
  messages: ChatMessage[];
  tool_calls: ToolCall[];
  plans?: SessionPlan[];
  canvases?: SessionCanvas[];
};

/** One hit from `/api/search/sessions`. */
export type SessionSearchHit = SessionRow & {
  text: string;
  truncated: boolean;
};

export function commitLink(commit: { id: string; book: string }): string {
  const personal = commit.book === "personal" || commit.book === "user";
  return personal
    ? `/memories/commits/${commit.id}?scope=personal`
    : `/memories/commits/${commit.id}`;
}

export function sessionLink(
  sessionId: string,
  opts?: { q?: string | null; focus?: string | null },
): string {
  const path = `/sessions/${encodeURIComponent(sessionId)}`;
  const params = new URLSearchParams();
  const q = opts?.q?.trim();
  const focus = opts?.focus?.trim();
  if (q) {
    params.set("q", q);
  }
  if (focus) {
    params.set("focus", focus.slice(0, 160));
  }
  const query = params.toString();
  return query ? `${path}?${query}` : path;
}

export function shortId(id: string): string {
  if (id.length <= 8) {
    return id;
  }
  // OpenCode ids (`ses_<time><random>`) share their leading characters within a minute.
  return id.startsWith("ses_") ? id.slice(-8) : id.slice(0, 8);
}

const dateTime = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });

export function formatTime(iso: string): string {
  const time = new Date(iso);
  return Number.isNaN(time.getTime()) ? iso : dateTime.format(time);
}

export function formatDuration(startIso: string, endIso: string): string {
  const seconds = Math.max(0, Math.round((Date.parse(endIso) - Date.parse(startIso)) / 1000));
  if (!Number.isFinite(seconds)) {
    return "";
  }
  if (seconds < 60) {
    return `${seconds}s`;
  }
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) {
    return `${minutes}m ${seconds % 60}s`;
  }
  const hours = Math.floor(minutes / 60);
  return `${hours}h ${minutes % 60}m`;
}
