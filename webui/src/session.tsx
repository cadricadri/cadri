import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type FormEvent,
  type ReactNode,
} from "react";
import {
  authHeaders,
  clearToken,
  fetchAuthMode,
  readToken,
  saveToken,
  type AuthMode,
} from "./auth";
import {
  briefingDoneThisSession,
  briefingSeen,
  clearBriefingSeen,
  markBriefingSeen,
  TrustBriefing,
} from "./briefing";
import { defaultTeamName, type InviteResult, type Me, type OrgResult } from "./ee/workos";
import {
  CopyButton,
  INSTALL_BODY,
  INSTALL_DOCS_URL,
  INSTALL_PROMPT,
  INSTALL_TITLE,
  JOIN_DOCS_URL,
  JOIN_PROMPT,
  joinBody,
} from "./install";
import { countMySessions, hasTopicFile, onboardingDecision, sessionsReady } from "./onboarding";
import { pollDelay } from "./poll";
import { clearMemoryCaches, primeMemoryBook, setMemoryIdentity } from "./pages/memories/books";
import { loadProjects } from "./projects";

type WorkosModule = typeof import("./ee/workos");

const INSTALL_SKIP_KEY = "cadri.onboarding.install.skipped";

function teamNamedKey(userId: string): string {
  return `cadri.teamNamed.${userId}`;
}

function teamNameConfirmed(userId: string): boolean {
  try {
    return localStorage.getItem(teamNamedKey(userId)) === "1";
  } catch {
    return false;
  }
}

function markTeamNamed(userId: string): void {
  try {
    localStorage.setItem(teamNamedKey(userId), "1");
  } catch {
    /* ignore */
  }
}

/** Sign-in provisions a team named from the email. Ask once before treating that as final. */
function needsTeamName(me: Me): boolean {
  if (teamNameConfirmed(me.user_id)) {
    return false;
  }
  return me.org_name === defaultTeamName(me.email);
}
/** First-minute refresh while the install screen is waiting for a session. */
const INSTALL_POLL_MS = 2_000;

type Gate =
  | { kind: "loading" }
  | { kind: "token"; message: string }
  | { kind: "redirecting" }
  | { kind: "briefing"; next: "organization" | "install"; mode: AuthMode; me: Me | null; flow: "install" | "join" }
  | { kind: "organization"; me: Me | null }
  | { kind: "install"; mode: AuthMode; me: Me | null; flow: "install" | "join" }
  | { kind: "error"; message: string }
  | { kind: "app"; mode: AuthMode; me: Me | null };

function installSkipped(): boolean {
  try {
    return localStorage.getItem(INSTALL_SKIP_KEY) === "1";
  } catch {
    return false;
  }
}

function markInstallSkipped(): void {
  try {
    localStorage.setItem(INSTALL_SKIP_KEY, "1");
  } catch {
    /* ignore */
  }
}

function warmMemoryBooks(headers: Record<string, string>, me: Me | null, projectId?: string | null): void {
  setMemoryIdentity(me);
  primeMemoryBook("personal", headers);
  if (projectId) {
    primeMemoryBook("team", headers, projectId);
  }
}

export type Session = {
  mode: AuthMode;
  workos: boolean;
  me: Me | null;
  headers: () => Record<string, string>;
  unauthorized: () => void;
  forgetToken: () => void;
  signOut: () => Promise<string | null>;
  sendInvite: (email: string) => Promise<InviteResult>;
};

const SessionContext = createContext<Session | null>(null);

export function useSession(): Session {
  const value = useContext(SessionContext);
  if (!value) {
    throw new Error("useSession must be used within SessionProvider");
  }
  return value;
}

export function SessionProvider({ children }: { children: ReactNode }) {
  const [gate, setGate] = useState<Gate>({ kind: "loading" });
  const modeRef = useRef<AuthMode>("none");
  const workosRef = useRef<WorkosModule | null>(null);

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      // Local/preview: walk briefing → Name your team → install without WorkOS.
      if (new URLSearchParams(location.search).get("briefing") === "1") {
        setGate({
          kind: "briefing",
          next: "organization",
          mode: "none",
          me: null,
          flow: "install",
        });
        return;
      }
      if (new URLSearchParams(location.search).get("install") === "1") {
        setGate({ kind: "install", mode: "none", me: null, flow: "install" });
        return;
      }
      const mode = await fetchAuthMode();
      if (cancelled) {
        return;
      }
      modeRef.current = mode;
      if (mode === "none") {
        setGate({ kind: "app", mode, me: null });
        return;
      }
      if (mode === "token") {
        setGate(
          readToken() === null
            ? { kind: "token", message: "Enter the API token for this Cadri server." }
            : { kind: "app", mode, me: null },
        );
        return;
      }
      const api = await import("./ee/workos");
      if (cancelled) {
        return;
      }
      workosRef.current = api;
      const result = await api.loadMe();
      if (cancelled) {
        return;
      }
      if (result.kind === "unauthorized") {
        setGate({ kind: "redirecting" });
        api.signIn();
        return;
      }
      if (result.kind === "no_organization") {
        // A prior preview/abandoned signup can leave briefing.seen set and skip the
        // 4-slide carousel. Until they have a team, show it unless they finished it
        // earlier in this same tab (so refresh on Name your team stays put).
        if (!briefingDoneThisSession()) {
          clearBriefingSeen();
          setGate({
            kind: "briefing",
            next: "organization",
            mode: "workos",
            me: null,
            flow: "install",
          });
          return;
        }
        setGate({ kind: "organization", me: null });
        return;
      }
      if (result.kind === "error") {
        setGate({ kind: "error", message: result.message });
        return;
      }
      const me = result.kind === "ok" ? result.me : null;
      if (me && needsTeamName(me)) {
        if (!briefingSeen() && !briefingDoneThisSession()) {
          setGate({
            kind: "briefing",
            next: "organization",
            mode: "workos",
            me,
            flow: "install",
          });
          return;
        }
        setGate({ kind: "organization", me });
        return;
      }
      if (me && !installSkipped()) {
        const flow = await detectOnboarding(authHeaders("workos"), me.user_id);
        if (cancelled) {
          return;
        }
        const projects = await loadProjects(authHeaders("workos"));
        if (cancelled) {
          return;
        }
        warmMemoryBooks(authHeaders("workos"), me, projects[0]?.project_id);
        if (flow === "ready") {
          markInstallSkipped();
          markBriefingSeen();
          setGate({ kind: "app", mode: "workos", me });
          return;
        }
        if (!briefingSeen()) {
          setGate({ kind: "briefing", next: "install", mode: "workos", me, flow });
          return;
        }
        setGate({ kind: "install", mode: "workos", me, flow });
        return;
      }
      if (!installSkipped()) {
        if (!briefingSeen()) {
          setGate({
            kind: "briefing",
            next: "install",
            mode: "workos",
            me,
            flow: "install",
          });
          return;
        }
        setGate({ kind: "install", mode: "workos", me, flow: "install" });
        return;
      }
      if (me) {
        const projects = await loadProjects(authHeaders("workos"));
        if (cancelled) {
          return;
        }
        warmMemoryBooks(authHeaders("workos"), me, projects[0]?.project_id);
      }
      setGate({ kind: "app", mode: "workos", me });
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const headers = useCallback(() => authHeaders(modeRef.current), []);

  const unauthorized = useCallback(() => {
    if (modeRef.current === "token") {
      clearToken();
      setGate({ kind: "token", message: "The API token was rejected. Enter a valid token." });
      return;
    }
    if (modeRef.current === "workos") {
      setGate({ kind: "redirecting" });
      workosRef.current?.signIn();
    }
  }, []);

  const forgetToken = useCallback(() => {
    if (modeRef.current !== "token") {
      return;
    }
    clearToken();
    setGate({ kind: "token", message: "Token forgotten. Enter an API token to continue." });
  }, []);

  const signOut = useCallback(async (): Promise<string | null> => {
    const api = workosRef.current;
    if (!api) {
      return "Could not sign out.";
    }
    try {
      const target = await api.signOut();
      clearMemoryCaches();
      location.assign(target);
      return null;
    } catch (error) {
      return error instanceof Error ? `Could not sign out: ${error.message}` : "Could not sign out.";
    }
  }, []);

  const sendInvite = useCallback((email: string): Promise<InviteResult> => {
    const api = workosRef.current;
    if (!api) {
      return Promise.resolve({ kind: "error", message: "Could not send the invite. Try again." });
    }
    return api.sendInvite(email);
  }, []);

  const session = useMemo<Session | null>(() => {
    if (gate.kind !== "app") {
      return null;
    }
    return {
      mode: gate.mode,
      workos: gate.mode === "workos",
      me: gate.me,
      headers,
      unauthorized,
      forgetToken,
      signOut,
      sendInvite,
    };
  }, [gate, headers, unauthorized, forgetToken, signOut, sendInvite]);

  if (gate.kind === "loading") {
    return <Boot>Loading…</Boot>;
  }
  if (gate.kind === "redirecting") {
    return <Boot>Redirecting to sign in…</Boot>;
  }
  if (gate.kind === "error") {
    return <Boot>{gate.message}</Boot>;
  }
  if (gate.kind === "token") {
    return (
      <TokenGate
        message={gate.message}
        onSubmit={(value) => {
          saveToken(value);
          modeRef.current = "token";
          setGate({ kind: "app", mode: "token", me: null });
        }}
      />
    );
  }
  if (gate.kind === "briefing") {
    const preview = new URLSearchParams(location.search).get("briefing") === "1" || gate.mode === "none";
    return (
      <TrustBriefing
        finishLabel={gate.next === "organization" ? "team" : "commands"}
        persist={!preview}
        onDone={() => {
          if (new URLSearchParams(location.search).get("briefing") === "1") {
            const url = new URL(location.href);
            url.searchParams.delete("briefing");
            history.replaceState(null, "", url.pathname + url.search + url.hash);
          }
          if (gate.next === "organization") {
            setGate({ kind: "organization", me: gate.me });
            return;
          }
          setGate({ kind: "install", mode: gate.mode, me: gate.me, flow: gate.flow });
        }}
      />
    );
  }
  if (gate.kind === "organization") {
    const named = gate.me;
    return (
      <OrganizationGate
        onSkip={
          named
            ? () => {
                markTeamNamed(named.user_id);
                warmMemoryBooks(authHeaders("workos"), named);
                setGate({ kind: "install", mode: "workos", me: named, flow: "install" });
              }
            : null
        }
        onSubmit={async (name) => {
          const api = workosRef.current;
          if (!api) {
            // Preview (?briefing=1): show the team form, then the install prompt.
            const previewMe: Me = {
              user_id: "preview",
              email: null,
              org_id: "preview",
              org_name: name,
            };
            setGate({ kind: "install", mode: "none", me: previewMe, flow: "install" });
            return { kind: "ok", me: previewMe };
          }
          const result = await api.createOrganization(name);
          if (result.kind === "unauthorized") {
            setGate({ kind: "redirecting" });
            api.signIn();
          } else if (result.kind === "ok") {
            markTeamNamed(result.me.user_id);
            warmMemoryBooks(authHeaders("workos"), result.me);
            setGate({ kind: "install", mode: "workos", me: result.me, flow: "install" });
          }
          return result;
        }}
      />
    );
  }
  if (gate.kind === "install") {
    const previewInstall =
      gate.mode === "none" || new URLSearchParams(location.search).get("install") === "1";
    return (
      <InstallGate
        flow={gate.flow}
        orgName={gate.me?.org_name ?? null}
        userId={gate.me?.user_id ?? null}
        onReady={() => {
          if (previewInstall) {
            return;
          }
          markInstallSkipped();
          window.location.assign("/sessions");
        }}
        onSkip={() => {
          if (previewInstall) {
            return;
          }
          markInstallSkipped();
          window.location.assign("/sessions");
        }}
        headers={() => authHeaders(gate.mode)}
      />
    );
  }
  if (!session) {
    return <Boot>Loading…</Boot>;
  }
  return <SessionContext.Provider value={session}>{children}</SessionContext.Provider>;
}

function Boot({ children }: { children: string }) {
  useEffect(() => {
    document.title = "Cadri";
  }, []);
  return (
    <main className="gate">
      <p className="boot">{children}</p>
    </main>
  );
}

function TokenGate({ message, onSubmit }: { message: string; onSubmit: (value: string) => void }) {
  useEffect(() => {
    document.title = "Cadri";
  }, []);

  function submit(event: FormEvent<HTMLFormElement>): void {
    event.preventDefault();
    const value = new FormData(event.currentTarget).get("token");
    if (typeof value !== "string" || value.trim() === "") {
      return;
    }
    onSubmit(value.trim());
  }

  return (
    <main className="gate">
      <form className="panel" onSubmit={submit}>
        <h1>API token</h1>
        <p className="hint">{message}</p>
        <p className="hint">
          The API token is saved in <code>docker/.env</code> and printed when Docker starts Cadri.
          Share it with other people on your local network so they can open Cadri. Anyone with the
          token can read and write sessions.
        </p>
        <label className="field" htmlFor="token-input">
          API token
          <input id="token-input" name="token" type="password" autoComplete="off" required autoFocus />
        </label>
        <button className="btn" type="submit">
          Save
        </button>
      </form>
    </main>
  );
}

function InstallGate({
  flow,
  orgName,
  userId,
  onReady,
  onSkip,
  headers,
}: {
  flow: "install" | "join";
  orgName: string | null;
  userId: string | null;
  onReady: () => void;
  onSkip: () => void;
  headers: () => Record<string, string>;
}) {
  const [status, setStatus] = useState("Waiting for your agent to connect…");
  const joining = flow === "join";
  const prompt = joining ? JOIN_PROMPT : INSTALL_PROMPT;
  const docsUrl = joining ? JOIN_DOCS_URL : INSTALL_DOCS_URL;
  const team = orgName ?? "your team";

  useEffect(() => {
    document.title = joining ? "Cadri · Join" : "Cadri · Install";
  }, [joining]);

  useEffect(() => {
    let cancelled = false;
    let timer = 0;
    const started = Date.now();
    const arm = () => {
      timer = window.setTimeout(() => {
        void tick().finally(() => {
          if (!cancelled) {
            arm();
          }
        });
      }, pollDelay(Date.now() - started, INSTALL_POLL_MS));
    };
    const tick = async () => {
      try {
        const response = await fetch("/api/sessions", { headers: headers() });
        if (cancelled) {
          return;
        }
        if (response.status === 401 || response.status === 403 || response.status === 409) {
          cancelled = true;
          window.clearTimeout(timer);
          return;
        }
        if (!response.ok) {
          return;
        }
        const rows = (await response.json()) as { user_id?: string }[];
        if (Array.isArray(rows) && sessionsReady(rows, userId)) {
          cancelled = true;
          window.clearTimeout(timer);
          setStatus("Sessions found — opening Cadri…");
          onReady();
        }
      } catch {
        /* keep polling */
      }
    };
    void tick();
    arm();
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [headers, onReady, userId]);

  return (
    <main className="gate">
      <div className="panel install-panel">
        <h1>{joining ? `Join ${team}` : INSTALL_TITLE}</h1>
        <p className="hint">{joining ? joinBody(team) : INSTALL_BODY}</p>
        <pre className="install-prompt">{prompt}</pre>
        <div className="form-actions">
          <CopyButton text={prompt} />
          <a className="btn ghost" href={docsUrl} target="_blank" rel="noreferrer">
            Open docs
          </a>
          <button className="btn ghost" type="button" onClick={onSkip}>
            Skip for now
          </button>
        </div>
        <p className="form-status" role="status">
          {status}
        </p>
      </div>
    </main>
  );
}

async function detectOnboarding(
  headers: Record<string, string>,
  userId: string,
): Promise<"ready" | "install" | "join"> {
  try {
    const [projects, sessionResponse] = await Promise.all([
      loadProjects(headers),
      fetch("/api/sessions", { headers }),
    ]);
    let teamHasLessons = false;
    for (const project of projects) {
      const treeResponse = await fetch(
        `/api/memories/tree?scope=team&project=${encodeURIComponent(project.project_id)}`,
        { headers },
      );
      if (!treeResponse.ok) {
        continue;
      }
      const tree = (await treeResponse.json()) as { files?: { path: string }[] };
      if (hasTopicFile(tree.files ?? [])) {
        teamHasLessons = true;
        break;
      }
    }
    let mySessionCount = 0;
    if (sessionResponse.ok) {
      const rows = (await sessionResponse.json()) as { user_id?: string }[];
      if (Array.isArray(rows)) {
        mySessionCount = countMySessions(rows, userId);
      }
    }
    return onboardingDecision({ teamHasLessons, mySessionCount });
  } catch {
    return "install";
  }
}

function OrganizationGate({
  onSubmit,
  onSkip,
}: {
  onSubmit: (name: string) => Promise<OrgResult>;
  onSkip: (() => void) | null;
}) {
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    document.title = "Cadri";
  }, []);

  function submit(event: FormEvent<HTMLFormElement>): void {
    event.preventDefault();
    const value = new FormData(event.currentTarget).get("name");
    const name = typeof value === "string" ? value.trim() : "";
    if (!name) {
      return;
    }
    setNote("Saving the team…");
    setBusy(true);
    void onSubmit(name).then((result) => {
      if (result.kind === "error") {
        setNote(result.message);
        setBusy(false);
      }
    });
  }

  return (
    <main className="gate">
      <form className="panel" onSubmit={submit}>
        <h1>Name your team.</h1>
        <p className="hint">
          This is the Cadri team for your account — billing, invites, and the projects you link
          next. A team can hold many repos; team memory is per project, personal memory follows
          you. People join only by email invite. Signing up without an invite starts a separate
          team. Includes a 30-day trial, then monthly billing per active member.
        </p>
        <label className="field" htmlFor="org-name">
          Team name
          <input
            id="org-name"
            name="name"
            required
            maxLength={100}
            autoComplete="organization"
            autoFocus
          />
        </label>
        <div className="form-actions">
          <button className="btn" type="submit" disabled={busy}>
            Save team
          </button>
          {onSkip ? (
            <button className="btn ghost" type="button" disabled={busy} onClick={onSkip}>
              Skip for now
            </button>
          ) : null}
          <p className="form-status" role="status">
            {note}
          </p>
        </div>
      </form>
    </main>
  );
}
