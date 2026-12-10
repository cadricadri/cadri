import { lazy, Suspense, useEffect, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { Link, NavLink, Navigate, Route, Routes, useLocation, useParams } from "react-router";
import { NavGlyph } from "./icons";
import { Page } from "./page";
import { useSession } from "./session";
import { ProductTour, TOUR_SEEN_KEY } from "./tour";

const Memories = lazy(() => import("./pages/Memories"));
const Sessions = lazy(() => import("./pages/sessions/SessionList"));
const SessionDetail = lazy(() => import("./pages/sessions/SessionDetail"));
const CommitDiff = lazy(() => import("./pages/memories/CommitDiff"));
const Usage = lazy(() => import("./pages/Usage"));
const Team = lazy(() => import("./pages/Team"));
const Billing = lazy(() => import("./pages/Billing"));

const NARROW = "(max-width: 959px)";

function useNarrowScreen(): boolean {
  const [matches, setMatches] = useState(() => window.matchMedia(NARROW).matches);
  useEffect(() => {
    const media = window.matchMedia(NARROW);
    const onChange = () => setMatches(media.matches);
    media.addEventListener("change", onChange);
    return () => media.removeEventListener("change", onChange);
  }, []);
  return matches;
}

function linkClass({ isActive }: { isActive: boolean }): string {
  return isActive ? "nav-link active" : "nav-link";
}

export function App() {
  return (
    <Shell>
      <Suspense fallback={<p className="status">Loading…</p>}>
        <Routes>
          <Route path="/" element={<Memories />} />
          <Route path="/memories/commits/:id" element={<CommitDiff />} />
          <Route path="/sessions" element={<Sessions />} />
          <Route path="/sessions/:sessionId" element={<SessionDetail />} />
          <Route path="/transcripts" element={<Navigate to="/sessions" replace />} />
          <Route path="/transcripts/:sessionId" element={<TranscriptRedirect />} />
          <Route path="/usage" element={<Usage />} />
          <Route
            path="/team"
            element={
              <WorkosRoute>
                <Team />
              </WorkosRoute>
            }
          />
          <Route
            path="/billing"
            element={
              <WorkosRoute>
                <Billing />
              </WorkosRoute>
            }
          />
          <Route path="*" element={<Navigate to="/" replace />} />
        </Routes>
      </Suspense>
    </Shell>
  );
}

function TranscriptRedirect() {
  const { sessionId = "" } = useParams();
  return <Navigate to={`/sessions/${encodeURIComponent(sessionId)}`} replace />;
}

function WorkosRoute({ children }: { children: ReactNode }) {
  const session = useSession();
  if (!session.workos) {
    return <Navigate to="/" replace />;
  }
  return children;
}

function Shell({ children }: { children: ReactNode }) {
  const session = useSession();
  const narrow = useNarrowScreen();
  const [open, setOpen] = useState(false);
  const [tourOpen, setTourOpen] = useState(false);
  const menuRef = useRef<HTMLButtonElement>(null);
  const navRef = useRef<HTMLElement>(null);
  const wasOpen = useRef(false);
  const { pathname } = useLocation();
  const access = useBillingAccess(session.workos, pathname);

  useEffect(() => {
    try {
      if (localStorage.getItem(TOUR_SEEN_KEY) !== "1") {
        setTourOpen(true);
      }
    } catch {
      // Keep first-run onboarding available when storage is blocked.
      setTourOpen(true);
    }
  }, []);

  function closeTour(): void {
    try {
      localStorage.setItem(TOUR_SEEN_KEY, "1");
    } catch {
      // Dismissal still applies for this visit.
    }
    setTourOpen(false);
  }

  useEffect(() => {
    setOpen(false);
  }, [pathname]);

  useEffect(() => {
    if (!narrow) {
      setOpen(false);
    }
  }, [narrow]);

  useEffect(() => {
    if (!open || !narrow) {
      return;
    }
    const frame = requestAnimationFrame(() => {
      navRef.current?.querySelector<HTMLElement>("a.nav-link")?.focus();
    });
    return () => cancelAnimationFrame(frame);
  }, [open, narrow]);

  useEffect(() => {
    if (wasOpen.current && !open && narrow) {
      menuRef.current?.focus();
    }
    wasOpen.current = open;
  }, [open, narrow]);

  useEffect(() => {
    if (!open || !narrow) {
      return;
    }
    function onKey(event: globalThis.KeyboardEvent): void {
      if (event.key === "Escape") {
        setOpen(false);
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, narrow]);

  function onTab(event: KeyboardEvent<HTMLElement>): void {
    if (!narrow || !open || event.key !== "Tab" || !navRef.current) {
      return;
    }
    const focusable = Array.from(navRef.current.querySelectorAll<HTMLElement>("a, button")).filter(
      (element) => !element.hasAttribute("disabled"),
    );
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (!first || !last) {
      return;
    }
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  }

  return (
    <div className="app">
      <a className="skip" href="#content">
        Skip to content
      </a>
      {narrow && open ? (
        <button className="scrim" type="button" aria-label="Close menu" onClick={() => setOpen(false)} />
      ) : null}
      <aside
        id="app-nav"
        className={open ? "nav open" : "nav"}
        ref={navRef}
        inert={narrow && !open}
        onKeyDown={onTab}
      >
        <NavLink to="/" end className="brand">
          <img className="logo" src="/favicon/favicon-32.png" alt="" width={32} height={32} />
          Cadri
        </NavLink>
        <nav className="nav-links" aria-label="Pages">
          <NavLink
            to="/"
            end
            data-tour="memories-nav"
            className={({ isActive }) => linkClass({ isActive: isActive || pathname.startsWith("/memories/") })}
            data-tone="pink"
          >
            <NavGlyph name="memories" />
            Memories
          </NavLink>
          <NavLink to="/sessions" className={linkClass} data-tone="cyan" data-tour="sessions-nav">
            <NavGlyph name="sessions" />
            Sessions
          </NavLink>
          <NavLink to="/usage" className={linkClass} data-tone="sun" data-tour="usage-nav">
            <NavGlyph name="usage" />
            Usage Statistics
          </NavLink>
          <div className="nav-rule" role="separator" />
          {session.workos ? (
            <NavLink to="/team" className={linkClass} data-tone="lav" data-tour="team-nav">
              <NavGlyph name="team" />
              Team
            </NavLink>
          ) : null}
          <a className="nav-link" data-tone="cyan" href="https://cadri.io/docs">
            <NavGlyph name="docs" />
            Docs
          </a>
          {session.workos ? (
            <NavLink to="/billing" className={linkClass} data-tone="pink">
              <NavGlyph name="billing" />
              Billing
            </NavLink>
          ) : null}
        </nav>
        <AccountFooter />
      </aside>
      <div className="main">
        <header className="topbar">
          <button
            ref={menuRef}
            className="menu"
            type="button"
            aria-expanded={open}
            aria-controls="app-nav"
            aria-label={open ? "Close menu" : "Open menu"}
            data-tour="menu"
            onClick={() => setOpen((value) => !value)}
          >
            <span />
            <span />
            <span />
          </button>
          <NavLink to="/" end className="topbar-title">
            <img className="logo" src="/favicon/favicon-32.png" alt="" width={24} height={24} />
            Cadri
          </NavLink>
        </header>
        <div id="content" className="content" tabIndex={-1} inert={narrow && open}>
          {access === "locked" && pathname !== "/billing" ? <TrialEnded /> : children}
        </div>
      </div>
      {tourOpen ? <ProductTour onClose={closeTour} /> : null}
    </div>
  );
}

type BillingAccess = "unknown" | "open" | "locked";

function useBillingAccess(workos: boolean, pathname: string): BillingAccess {
  const [access, setAccess] = useState<BillingAccess>(workos ? "unknown" : "open");

  useEffect(() => {
    if (!workos) {
      setAccess("open");
      return;
    }
    let cancelled = false;
    void (async () => {
      try {
        const response = await fetch("/api/billing");
        if (cancelled) {
          return;
        }
        if (!response.ok) {
          setAccess("open");
          return;
        }
        const body = (await response.json()) as { access?: boolean };
        setAccess(body.access === false ? "locked" : "open");
      } catch {
        if (!cancelled) {
          setAccess("open");
        }
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [workos, pathname]);

  return access;
}

function TrialEnded() {
  return (
    <Page title="Trial ended">
      <p className="lede">This team's trial has ended. Add a payment method to open Cadri again.</p>
      <p className="lede">
        <Link className="text-link" to="/billing">
          Go to Billing
        </Link>
      </p>
    </Page>
  );
}

function AccountFooter() {
  const session = useSession();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  if (session.mode === "token") {
    return (
      <NavBottom>
        <div className="nav-actions">
          <button className="btn ghost nav-signout" type="button" onClick={session.forgetToken}>
            Forget token
          </button>
          <ThemeToggle />
        </div>
      </NavBottom>
    );
  }
  if (session.mode !== "workos" || !session.me) {
    return (
      <NavBottom>
        <ThemeToggle />
      </NavBottom>
    );
  }
  const me = session.me;
  return (
    <NavBottom>
      <p className="account">{[me.email ?? me.user_id, me.org_name ?? me.org_id].join(" · ")}</p>
      {error ? (
        <p className="form-status" role="status">
          {error}
        </p>
      ) : null}
      <div className="nav-actions">
        <button
          className="btn ghost nav-signout"
          type="button"
          disabled={busy}
          onClick={() => {
            setBusy(true);
            setError(null);
            void session.signOut().then((message) => {
              if (message) {
                setError(message);
                setBusy(false);
              }
            });
          }}
        >
          Sign out
        </button>
        <ThemeToggle />
      </div>
    </NavBottom>
  );
}

function NavBottom({ children }: { children: ReactNode }) {
  return (
    <div className="nav-bottom">
      <SupportLine />
      <footer className="nav-footer">{children}</footer>
    </div>
  );
}

const themeKey = "cadri-theme";

type ThemeChoice = "auto" | "dark" | "light";

function readTheme(): ThemeChoice {
  try {
    const value = localStorage.getItem(themeKey);
    return value === "dark" || value === "light" ? value : "auto";
  } catch {
    return "auto";
  }
}

function applyTheme(choice: ThemeChoice): void {
  if (choice === "auto") {
    document.documentElement.removeAttribute("data-theme");
    return;
  }
  document.documentElement.dataset.theme = choice;
}

function ThemeToggle() {
  const [choice, setChoice] = useState<ThemeChoice>(readTheme);

  useEffect(() => {
    applyTheme(choice);
    try {
      if (choice === "auto") {
        localStorage.removeItem(themeKey);
      } else {
        localStorage.setItem(themeKey, choice);
      }
    } catch {
      // The choice still applies for this visit when storage is blocked.
    }
  }, [choice]);

  return (
    <div className="theme-toggle" role="group" aria-label="Color theme">
      <button type="button" aria-label="Auto" title="Auto" aria-pressed={choice === "auto"} onClick={() => setChoice("auto")}>
        <ThemeGlyph>
          <rect x="3" y="4" width="18" height="12" rx="1.5" />
          <path d="M8 20h8" />
          <path d="M12 16v4" />
        </ThemeGlyph>
      </button>
      <button type="button" aria-label="Light" title="Light" aria-pressed={choice === "light"} onClick={() => setChoice("light")}>
        <ThemeGlyph>
          <circle cx="12" cy="12" r="4" />
          <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M4.93 19.07l1.41-1.41M17.66 6.34l1.41-1.41" />
        </ThemeGlyph>
      </button>
      <button type="button" aria-label="Dark" title="Dark" aria-pressed={choice === "dark"} onClick={() => setChoice("dark")}>
        <ThemeGlyph>
          <path d="M21 14.5A8.5 8.5 0 1 1 9.5 3 7 7 0 0 0 21 14.5z" />
        </ThemeGlyph>
      </button>
    </div>
  );
}

function ThemeGlyph({ children }: { children: ReactNode }) {
  return (
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" aria-hidden="true">
      {children}
    </svg>
  );
}

function SupportLine() {
  const [tourOpen, setTourOpen] = useState(false);
  return (
    <>
      <p className="nav-support">
        <button type="button" data-tour="tour-link" onClick={() => setTourOpen(true)}>Take a tour</button>
        <span aria-hidden="true"> · </span>
        questions? <a href="mailto:support@cadri.io">support@cadri.io</a>
      </p>
      {tourOpen ? <ProductTour onClose={() => setTourOpen(false)} /> : null}
    </>
  );
}
