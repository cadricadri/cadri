import { Fragment, useCallback, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { Link, Navigate, useNavigate, useSearchParams } from "react-router";
import { sessionUserLabel } from "../../funNames";
import { pollDelay } from "../../poll";
import { reportContentReady } from "../../telemetry";
import { UserName } from "./UserName";
import { ProjectName } from "./ProjectName";
import { Page } from "../../page";
import { useSession } from "../../session";
import { loadMemoryLog } from "../memories/books";
import { ActivityChart } from "./ActivityChart";
import { loadProjects, type Project } from "../../projects";
import { lastUploadAt, STALE_UPLOAD_MS } from "../../onboarding";
import {
  applyFilters,
  distinct,
  matchesFacets,
  readFilters,
  searchParams,
  UNASSIGNED_PROJECT,
  withFilters,
  type Filters,
} from "./filters";
import { SessionFilters } from "./FilterBar";
import { HarnessBadge, harnessInfo } from "./HarnessLogo";
import { focusSnippet, highlightParts, parseSearchWindow, searchTerms } from "./searchHits";
import {
  commitLink,
  formatTime,
  sessionLink,
  shortId,
  type LinkedCommit,
  type MemoryBook,
  type SessionRow,
  type SessionSearchHit,
} from "./types";

/** Matches the memories page: a full seed can run well past a few minutes. */
const SEEDING_HINT_MS = 2 * 60 * 60 * 1000;
/** First-minute refresh while the sessions list is still empty. */
const SESSIONS_EMPTY_POLL_MS = 3_000;

export default function SessionList() {
  const session = useSession();
  const navigate = useNavigate();
  const [params, setParams] = useSearchParams();
  const legacySession = params.get("session");
  const [status, setStatus] = useState("Loading…");
  const [phase, setPhase] = useState<"loading" | "done">("loading");
  const [rows, setRows] = useState<SessionRow[]>([]);
  const [projects, setProjects] = useState<Project[]>([]);
  const [commits, setCommits] = useState<Array<{ at: string; book: MemoryBook }>>([]);
  const [commitsReady, setCommitsReady] = useState(false);
  const [hits, setHits] = useState<SessionSearchHit[] | null>(null);
  const [searching, setSearching] = useState(false);
  const request = useRef(0);
  const searchRequest = useRef(0);
  const emptyPollSince = useRef<number | null>(null);
  useEffect(() => {
    if (phase === "done") {
      reportContentReady("/sessions");
    }
  }, [phase]);

  const seeding = rows.length === 0 && phase === "done" && status.startsWith("Seeding");
  const filters = readFilters(params);
  const [now, setNow] = useState(() => Date.now());
  const oldestUpload = rows.reduce((oldest, row) => Math.min(oldest, Date.parse(row.created_at)), Number.POSITIVE_INFINITY);
  const memoryPending =
    phase === "done" &&
    rows.length > 0 &&
    commitsReady &&
    commits.length === 0 &&
    Number.isFinite(oldestUpload) &&
    now - oldestUpload < SEEDING_HINT_MS;
  const [sort, setSort] = useState<Sort>({ key: "end", dir: "desc" });

  const load = useCallback(async () => {
    const id = ++request.current;
    setPhase("loading");
    setNow(Date.now());
    try {
      const response = await fetch("/api/sessions", { headers: session.headers() });
      if (id !== request.current) {
        return;
      }
      if (response.status === 401) {
        session.unauthorized();
        return;
      }
      if (response.status === 402) {
        setRows([]);
        setStatus("This team's trial has ended.");
        setPhase("done");
        return;
      }
      if (!response.ok) {
        throw new Error(`${response.status} ${response.statusText}`);
      }
      const sessions = (await response.json()) as SessionRow[];
      setRows(sessions);
      setProjects(await loadProjects(session.headers()));
      setStatus(sessions.length === 0 ? "Seeding sessions from your agents…" : "");
      setPhase("done");
    } catch (error) {
      if (id !== request.current) {
        return;
      }
      setRows([]);
      setStatus(error instanceof Error ? `Could not load sessions: ${error.message}` : "Could not load sessions.");
      setPhase("done");
    }
  }, [session]);

  const loadCommits = useCallback(async () => {
    setCommitsReady(false);
    const books: MemoryBook[] = ["team", "personal"];
    const logs = await Promise.all(
      books.map((book) =>
        loadMemoryLog(book, session.headers())
          .then((log) => log.map((commit) => ({ at: commit.at, book })))
          .catch(() => []),
      ),
    );
    setCommits(logs.flat());
    setCommitsReady(true);
  }, [session]);

  useEffect(() => {
    void load();
    void loadCommits();
  }, [load, loadCommits]);

  useEffect(() => {
    if (!params.has("chip")) {
      return;
    }
    const next = new URLSearchParams(params);
    next.delete("chip");
    setParams(next, { replace: true });
  }, [params, setParams]);

  useEffect(() => {
    if (rows.length > 0 || (phase === "done" && !status.startsWith("Seeding"))) {
      emptyPollSince.current = null;
    }
  }, [rows.length, phase, status]);

  useEffect(() => {
    if (!seeding) {
      return;
    }
    if (emptyPollSince.current === null) {
      emptyPollSince.current = Date.now();
    }
    const delay = pollDelay(Date.now() - emptyPollSince.current, SESSIONS_EMPTY_POLL_MS);
    const id = window.setTimeout(() => void load(), delay);
    return () => window.clearTimeout(id);
  }, [seeding, load]);

  const query = filters.q?.trim() || null;
  const searchQuery = query
    ? searchParams(filters, now).toString()
    : "";

  useEffect(() => {
    if (!searchQuery) {
      setHits(null);
      setSearching(false);
      return;
    }
    const id = ++searchRequest.current;
    setSearching(true);
    const timer = window.setTimeout(() => {
      void (async () => {
        try {
          const response = await fetch(`/api/search/sessions?${searchQuery}`, {
            headers: session.headers(),
          });
          if (id !== searchRequest.current) {
            return;
          }
          if (response.status === 401) {
            session.unauthorized();
            return;
          }
          if (!response.ok) {
            throw new Error(`${response.status} ${response.statusText}`);
          }
          setHits((await response.json()) as SessionSearchHit[]);
        } catch (error) {
          if (id !== searchRequest.current) {
            return;
          }
          setHits([]);
          setStatus(
            error instanceof Error ? `Could not search sessions: ${error.message}` : "Could not search sessions.",
          );
        } finally {
          if (id === searchRequest.current) {
            setSearching(false);
          }
        }
      })();
    }, 250);
    return () => window.clearTimeout(timer);
  }, [searchQuery, session]);

  const shown = applyFilters(rows, filters, now);
  const ordered = useMemo(() => sortRows(shown, sort), [shown, sort]);
  const chartRows = rows.filter((row) => matchesFacets(row, filters));

  function toggleSort(key: SortKey): void {
    setSort((current) =>
      current.key === key ? { key, dir: current.dir === "desc" ? "asc" : "desc" } : { key, dir: "desc" },
    );
  }

  const meId = session.me?.user_id;
  const orgId = session.me?.org_id;
  const userLabel = useCallback((userId: string) => sessionUserLabel(userId, meId, orgId), [meId, orgId]);

  function change(changes: Partial<Filters>): void {
    setParams((current) => withFilters(current, changes), { replace: true });
  }

  function pickDay(key: string): void {
    change({ range: "custom", from: key, to: key });
  }

  function openRow(event: MouseEvent<HTMLTableRowElement>, row: SessionRow): void {
    if ((event.target as HTMLElement).closest("a, button, summary, details")) {
      return;
    }
    navigate(sessionLink(row.session_id));
  }

  if (legacySession) {
    return <Navigate to={sessionLink(legacySession)} replace />;
  }

  const myLastUpload = meId ? lastUploadAt(rows, meId) : null;
  const uploadsStale = phase === "done" && myLastUpload !== null && now - myLastUpload > STALE_UPLOAD_MS;

  const filtered = shown.length !== rows.length;
  const count = query
    ? searching
      ? "Searching…"
      : `${hits?.length ?? 0} match${(hits?.length ?? 0) === 1 ? "" : "es"}.`
    : `${shown.length} session${shown.length === 1 ? "" : "s"}${filtered ? ` of ${rows.length}` : ""}.`;

  return (
    <Page title="Sessions">
      {seeding ? (
        <>
          <p className="status" role="status">
            {status}
          </p>
          <div className="sessions-empty">
            <img
              className="sessions-empty-art"
              src="/images/pantheon-collab.png"
              width={768}
              height={512}
              alt="Pixel art of humans and robots building a temple together"
            />
            <p className="hint">
              Waiting for <code>cadri init</code> to upload sessions. Paste the install prompt into your agent if you
              have not already.
            </p>
          </div>
        </>
      ) : (
        <>
          <ActivityChart
            rows={chartRows}
            commits={commits}
            filters={filters}
            now={now}
            onChange={change}
            onPickDay={pickDay}
          />
          <SessionFilters
            filters={filters}
            harnesses={distinct(rows, (row) => row.harness)}
            models={distinct(rows, (row) => row.model)}
            users={distinct(rows, (row) => row.user_id).sort((left, right) =>
              userLabel(left).localeCompare(userLabel(right)),
            )}
            projects={[
              ...projects.map((project) => ({ value: project.project_id, label: project.name })),
              { value: UNASSIGNED_PROJECT, label: "Unassigned" },
            ]}
            userLabel={userLabel}
            onChange={change}
          />
          <p className="status" role="status">
            {status || (phase === "loading" && rows.length === 0 ? "Loading…" : count)}
          </p>
          {uploadsStale && myLastUpload !== null ? (
            <p className="hint" role="status">
              Your last session upload was {formatTime(new Date(myLastUpload).toISOString())}. If you have used your
              agents since, run <code>cadri status</code> in a terminal to see why uploads stopped. Sessions in repos
              not linked to a project stay on your machine until you run <code>cadri project link</code>.
            </p>
          ) : null}
          {memoryPending ? (
            <p className="hint">
              Memories are still being written from these sessions. That usually takes several minutes. The Memories
              page updates when they land.
            </p>
          ) : null}
          {query ? (
            <SearchResults
              hits={hits}
              searching={searching}
              query={query}
              onOpen={(hit) =>
                navigate(
                  sessionLink(hit.session_id, {
                    q: query,
                    focus: focusSnippet(hit.text),
                  }),
                )
              }
            />
          ) : rows.length > 0 ? (
            <div className="table-scroll">
              <table className="session-table">
                <thead>
                  <tr>
                    <th>Session ID</th>
                    <th className="session-harness">Agent Harness</th>
                    <th>User</th>
                    <th>Project</th>
                    <th>Session Prompt</th>
                    <SortHeader label="Activity" column="activity" sort={sort} onSort={toggleSort} />
                    <SortHeader label="Memories Generated" column="memories" sort={sort} onSort={toggleSort} />
                    <SortHeader className="session-time" label="Start" column="start" sort={sort} onSort={toggleSort} />
                    <SortHeader className="session-time" label="End" column="end" sort={sort} onSort={toggleSort} />
                  </tr>
                </thead>
                <tbody>
                  {ordered.map((row) => (
                    <tr key={row.session_id} className="session-row" onClick={(event) => openRow(event, row)}>
                      <td className="session-id">
                        <Link to={sessionLink(row.session_id)} title={row.session_id} data-tour="session-detail-link">
                          {shortId(row.session_id)}
                        </Link>
                      </td>
                      <td className="session-harness">
                        <div className="harness-cell">
                          <HarnessBadge
                            harness={row.harness}
                            onPick={row.harness ? () => change({ harness: row.harness ?? null }) : undefined}
                          />
                          {row.model ? <span className="session-model">{row.model}</span> : null}
                        </div>
                      </td>
                      <td className="session-user">
                        {row.user_id ? (
                          <button
                            type="button"
                            className="user-pick"
                            aria-label={`Show sessions for ${userLabel(row.user_id)}`}
                            onClick={(event) => {
                              event.stopPropagation();
                              change({ user: row.user_id ?? null });
                            }}
                          >
                            <UserName userId={row.user_id} />
                          </button>
                        ) : (
                          "—"
                        )}
                      </td>
                      <td className="session-user">
                        {row.project_id ? (
                          <button
                            type="button"
                            className="user-pick"
                            aria-label={`Show sessions for ${projectName(projects, row.project_id)}`}
                            onClick={(event) => {
                              event.stopPropagation();
                              change({ project: row.project_id ?? null });
                            }}
                          >
                            <ProjectName
                              projectId={row.project_id}
                              name={projectName(projects, row.project_id)}
                            />
                          </button>
                        ) : (
                          "—"
                        )}
                      </td>
                      <td className="session-prompt">
                        <span className="session-prompt-text">{row.prompt || row.preview || "No prompt"}</span>
                      </td>
                      <td className="session-activity">
                        <ActivityBar row={row} />
                      </td>
                      <td>
                        <MemoryLinks commits={row.memory_commits} />
                      </td>
                      <td className="session-time">
                        <TimeStamp iso={row.started_at} />
                      </td>
                      <td className="session-time">
                        <TimeStamp iso={row.ended_at} />
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
              {shown.length === 0 ? <p className="memory-empty">No sessions match these filters.</p> : null}
            </div>
          ) : null}
        </>
      )}
    </Page>
  );
}

function SearchResults({
  hits,
  searching,
  query,
  onOpen,
}: {
  hits: SessionSearchHit[] | null;
  searching: boolean;
  query: string;
  onOpen: (hit: SessionSearchHit) => void;
}) {
  const terms = useMemo(() => searchTerms(query), [query]);
  if (searching && hits === null) {
    return <p className="memory-empty">Searching…</p>;
  }
  if (!hits || hits.length === 0) {
    return <p className="memory-empty">No sessions matched that search.</p>;
  }
  return (
    <ul className="session-search-hits">
      {hits.map((hit) => {
        const turns = parseSearchWindow(hit.text);
        const meta = [
          shortId(hit.session_id),
          harnessInfo(hit.harness).label,
          hit.model,
          formatTime(hit.started_at),
        ]
          .filter(Boolean)
          .join(" · ");
        return (
          <li key={hit.session_id}>
            <button type="button" className="session-search-hit" onClick={() => onOpen(hit)}>
              <div className="session-search-meta">{meta}</div>
              {hit.truncated ? <p className="session-search-ellipsis">…</p> : null}
              <ol className="session-search-thread chat-thread">
                {turns.map((turn, index) => (
                  <li
                    key={index}
                    className={
                      turn.role === "user"
                        ? "chat-turn chat-user"
                        : turn.role === "assistant"
                          ? "chat-turn chat-assistant"
                          : "chat-turn session-search-other"
                    }
                  >
                    <span className="chat-who">{turn.label}</span>
                    <div className="chat-bubble">
                      <p className="chat-plain">
                        <Highlighted text={turn.text} terms={terms} />
                      </p>
                    </div>
                  </li>
                ))}
              </ol>
              {hit.truncated ? <p className="session-search-ellipsis">…</p> : null}
            </button>
          </li>
        );
      })}
    </ul>
  );
}

function Highlighted({ text, terms }: { text: string; terms: string[] }) {
  return (
    <>
      {highlightParts(text, terms).map((part, index) =>
        part.hit ? <mark key={index}>{part.text}</mark> : <Fragment key={index}>{part.text}</Fragment>,
      )}
    </>
  );
}

type SortKey = "activity" | "memories" | "start" | "end";
type SortDir = "asc" | "desc";
type Sort = { key: SortKey; dir: SortDir };

function sortRows(rows: SessionRow[], sort: Sort): SessionRow[] {
  const value = (row: SessionRow): number => {
    switch (sort.key) {
      case "activity":
        return row.event_count;
      case "memories":
        return row.memory_commits.length;
      case "start":
        return Date.parse(row.started_at) || 0;
      case "end":
        return Date.parse(row.ended_at) || 0;
    }
  };
  const direction = sort.dir === "asc" ? 1 : -1;
  return [...rows].sort((left, right) => (value(left) - value(right)) * direction);
}

function SortHeader({
  label,
  column,
  sort,
  onSort,
  className,
}: {
  label: string;
  column: SortKey;
  sort: Sort;
  onSort: (key: SortKey) => void;
  className?: string;
}) {
  const active = sort.key === column;
  return (
    <th className={className} aria-sort={active ? (sort.dir === "asc" ? "ascending" : "descending") : "none"}>
      <button type="button" className={active ? "sort-button active" : "sort-button"} onClick={() => onSort(column)}>
        {label}
        {active ? (
          <span className="sort-arrow" aria-hidden="true">
            {sort.dir === "asc" ? "↑" : "↓"}
          </span>
        ) : null}
      </button>
    </th>
  );
}

function TimeStamp({ iso }: { iso: string }) {
  const text = formatTime(iso);
  const split = text.indexOf(", ");
  if (split === -1) {
    return text;
  }
  return (
    <>
      {text.slice(0, split + 1)}
      <br />
      {text.slice(split + 2)}
    </>
  );
}

function activitySummary(row: SessionRow): string {
  const calls = row.tool_call_count === 1 ? "1 tool call" : `${row.tool_call_count} tool calls`;
  return `${row.user_turns} user, ${row.assistant_turns} agent, ${calls}`;
}

function ActivityBar({ row }: { row: SessionRow }) {
  const total = Math.max(1, row.event_count);
  const parts = [
    { key: "user", count: row.user_turns, tip: "User messages" },
    { key: "assistant", count: row.assistant_turns, tip: "Agent replies" },
    { key: "tool", count: row.tool_call_count, tip: "Tool calls" },
  ];
  return (
    <div className="activity-cell">
      <span className="activity-count">{row.event_count} events</span>
      <span className="activity-track" aria-label={activitySummary(row)}>
        {parts.map((part) =>
          part.count > 0 ? (
            <span
              key={part.key}
              className={`activity-part activity-${part.key}`}
              style={{ width: `${(part.count / total) * 100}%` }}
              title={part.tip}
            />
          ) : null,
        )}
      </span>
      <span className="activity-tail">{activitySummary(row)}</span>
    </div>
  );
}

function memoryCount(count: number): string {
  return `${count} ${count === 1 ? "memory" : "memories"}`;
}

function projectName(projects: Project[], projectId: string): string {
  return projects.find((project) => project.project_id === projectId)?.name ?? projectId;
}

function MemoryLinks({ commits }: { commits: LinkedCommit[] }) {
  if (commits.length === 0) {
    return <span className="session-none">—</span>;
  }
  if (commits.length === 1) {
    const [commit] = commits;
    return (
      <Link className="memory-link" to={commitLink(commit)} title={commit.message}>
        {memoryCount(1)}
      </Link>
    );
  }
  return (
    <details className="memory-links">
      <summary>{memoryCount(commits.length)}</summary>
      <ul>
        {commits.map((commit) => (
          <li key={`${commit.book}:${commit.id}`}>
            <Link to={commitLink(commit)}>{commit.message || shortId(commit.id)}</Link>
          </li>
        ))}
      </ul>
    </details>
  );
}
