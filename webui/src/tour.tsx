import { useEffect, useState, type CSSProperties } from "react";
import { useLocation, useNavigate } from "react-router";
import { createPortal } from "react-dom";
import { useSession } from "./session";

type TourStep = {
  title: string;
  body: string[];
  path: string;
  target: string;
  mobileTarget?: string;
};

const TOUR_STEPS: TourStep[] = [
  {
    title: "Memories is a shared brain for you and your agents to collaborate",
    body: [
      "Memories are automatically written by the Cadri plugin you installed during onboarding. Browse and edit memories here. Most of the time, you shouldn’t need to; Cadri keeps them up to date.",
    ],
    path: "/",
    target: '[data-tour="memories-nav"]',
    mobileTarget: '[data-tour="menu"]',
  },
  {
    title: "Switch between projects and personal memory",
    body: [
      "Memories are grouped into projects (usually corresponding to a repo or group of related repos). Project books are shared across teammates, and you can invite folks to collaborate.",
      "“Me” holds your personal preferences on how you like your agent to work, and is not shared with teammates.",
      "Behind the scenes, Cadri gives your agent your memories to make it smarter.",
    ],
    path: "/",
    target: '[data-tour="memory-scope"]',
  },
  {
    title: "Read, organize, and edit what Cadri knows",
    body: ["Browse the files, open a memory, and make corrections or add a lesson. Cadri keeps a history of changes, so you can see how the book evolves."],
    path: "/",
    target: '[data-tour="memory-workspace"]',
  },
  {
    title: "See the Memory Commit History",
    body: ["See the changelog of how Cadri iterates on memories over time."],
    path: "/",
    target: '[data-tour="memory-history"]',
  },
  {
    title: "See all your previous agent sessions",
    body: ["Sessions are the work Cadri learned from. Search and filter them, then open a session to revisit the conversation behind a memory. Cadri searches both sessions and memories."],
    path: "/sessions",
    target: '[data-tour="sessions-nav"]',
    mobileTarget: '[data-tour="menu"]',
  },
  {
    title: "Open a session to see what happened",
    body: ["Read the full conversation here. The sidebar connects it to generated memories, tool calls, and other session activity."],
    path: "/sessions",
    target: '[data-tour="session-chat"]',
  },
  {
    title: "You’re all set up!",
    body: ["Cadri will work in the background via hooks in your agent harness. You can always check in here to see what Cadri’s up to. If you’d like to revisit, check out “Take a tour”."],
    path: "/",
    target: '[data-tour="tour-link"]',
    mobileTarget: '[data-tour="menu"]',
  },
];

const TEAM_STEP: TourStep = {
  title: "Cadri is better with friends",
  body: ["When you invite your friends to join your projects on Cadri, you mutually benefit from sharing memories. Your agents get smarter from their sessions and memories, and vice versa."],
  path: "/team",
  target: '[data-tour="team-nav"]',
  mobileTarget: '[data-tour="menu"]',
};

export const TOUR_SEEN_KEY = "cadri.onboarding.product-tour.seen";

export function ProductTour({ onClose }: { onClose: () => void }) {
  const navigate = useNavigate();
  const location = useLocation();
  const session = useSession();
  const [index, setIndex] = useState(0);
  const [rect, setRect] = useState<DOMRect | null>(null);
  const steps = session.workos
    ? [...TOUR_STEPS.slice(0, -1), TEAM_STEP, TOUR_STEPS[TOUR_STEPS.length - 1]]
    : TOUR_STEPS;
  const step = steps[index] ?? steps[0];
  const stepPath = step.path;
  const onStepPath = index === 5
    ? location.pathname.startsWith("/sessions")
    : location.pathname === stepPath;
  const isNarrow = window.matchMedia("(max-width: 959px)").matches;
  const cardWidth = Math.min(440, window.innerWidth - 32);
  let cardStyle: CSSProperties = {};
  if (index === 0) {
    const left = isNarrow ? 16 : Math.min((rect?.right ?? 0) + 16, window.innerWidth - cardWidth - 16);
    cardStyle = {
      left: Math.max(16, left),
      top: isNarrow ? Math.max(60, (rect?.bottom ?? 40) + 12) : Math.max(16, rect?.top ?? 16),
      right: "auto",
      bottom: "auto",
    };
  } else if (index === 1) {
    cardStyle = {
      top: Math.max(16, Math.min((rect?.bottom ?? 40) + 12, window.innerHeight - 360)),
      right: 16,
      bottom: "auto",
    };
  } else if (index === 2 || index === 4) {
    cardStyle = {
      left: "50%",
      top: "45%",
      right: "auto",
      bottom: "auto",
      transform: "translate(-50%, -50%)",
    };
  }

  useEffect(() => {
    if (index !== 3) {
      return;
    }
    const historyTab = () => document.querySelector<HTMLButtonElement>('[data-tour="memory-history"]');
    const activate = () => {
      const tab = historyTab();
      if (!tab) {
        return false;
      }
      if (tab.getAttribute("aria-pressed") !== "true") {
        tab.click();
      }
      return true;
    };
    if (activate()) {
      return;
    }
    const observer = new MutationObserver(() => {
      if (activate()) {
        observer.disconnect();
      }
    });
    observer.observe(document.body, { childList: true, subtree: true });
    return () => observer.disconnect();
  }, [index, location.pathname]);

  useEffect(() => {
    if (index !== 5 || location.pathname !== "/sessions") {
      return;
    }
    const openFirstSession = () => {
      const link =
        document.querySelector<HTMLAnchorElement>('[data-tour="session-detail-link"]') ??
        document.querySelector<HTMLAnchorElement>(".session-table .session-id a");
      if (!link) {
        return false;
      }
      const href = link.getAttribute("href");
      if (!href) {
        return false;
      }
      const detailPath = new URL(href, window.location.origin).pathname;
      if (location.pathname !== detailPath) {
        navigate(detailPath);
      }
      return true;
    };
    if (openFirstSession()) {
      return;
    }
    const observer = new MutationObserver(() => {
      if (openFirstSession()) {
        observer.disconnect();
      }
    });
    observer.observe(document.body, { childList: true, subtree: true });
    return () => observer.disconnect();
  }, [index, location.pathname, navigate]);

  useEffect(() => {
    if (!onStepPath) {
      navigate(stepPath);
    }
  }, [navigate, onStepPath, stepPath]);

  useEffect(() => {
    let frame = 0;
    const measure = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
      const mobile = window.matchMedia("(max-width: 959px)").matches;
      const selector = mobile && step.mobileTarget ? step.mobileTarget : step.target;
      const element = document.querySelector<HTMLElement>(selector);
      if (!element) {
        setRect(null);
        return;
      }
      element.scrollIntoView?.({ block: "nearest", inline: "nearest" });
      const bounds = element.getBoundingClientRect();
      if (bounds.right < 0 || bounds.left > window.innerWidth || bounds.bottom < 0 || bounds.top > window.innerHeight) {
        setRect(null);
      } else {
        setRect(bounds);
      }
      });
    };
    const observer = new MutationObserver(measure);
    observer.observe(document.body, { childList: true, subtree: true });
    window.addEventListener("resize", measure);
    measure();
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", measure);
      cancelAnimationFrame(frame);
    };
  }, [index, location.pathname, step]);

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent): void {
      if (event.key === "Escape") {
        onClose();
      }
      if (event.key === "ArrowRight") {
        setIndex((value) => Math.min(steps.length - 1, value + 1));
      }
      if (event.key === "ArrowLeft") {
        setIndex((value) => Math.max(0, value - 1));
      }
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose, steps.length]);

  function finish(): void {
    try {
      localStorage.setItem(TOUR_SEEN_KEY, "1");
    } catch {
      // The tour can still be dismissed for this visit when storage is blocked.
    }
    onClose();
  }

  return createPortal((
    <div className="product-tour-layer">
      {!rect ? <div className="tour-dimmer" aria-hidden="true" /> : null}
      {rect ? (
        <div
          className="tour-spotlight"
          style={{ top: rect.top - 5, left: rect.left - 5, width: rect.width + 10, height: rect.height + 10 }}
          aria-hidden="true"
        />
      ) : null}
      <section className="product-tour" style={cardStyle} role="dialog" aria-modal="true" aria-labelledby="tour-title" aria-describedby="tour-body">
        <div className="tour-heading">
          <p className="tour-kicker">A quick tour · {index + 1} of {steps.length}</p>
          <button className="tour-close" type="button" aria-label="Close tour" onClick={finish}>×</button>
        </div>
        <h2 id="tour-title">{step.title}</h2>
        <div id="tour-body" className="tour-copy">
          {step.body.map((paragraph) => <p key={paragraph}>{paragraph}</p>)}
        </div>
        <div className="tour-footer">
          <button className="btn ghost" type="button" onClick={finish}>Skip tour</button>
          <div className="tour-controls">
            {index > 0 ? <button className="btn ghost" type="button" onClick={() => setIndex(index - 1)}>Back</button> : null}
            {index === steps.length - 1 ? (
              <button className="btn" type="button" onClick={finish}>Finish</button>
            ) : (
              <button className="btn" type="button" onClick={() => setIndex(index + 1)}>Next</button>
            )}
          </div>
        </div>
      </section>
    </div>
  ), document.body);
}
