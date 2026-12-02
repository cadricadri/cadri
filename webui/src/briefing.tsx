import { useEffect, useState } from "react";

export const BRIEFING_SKIP_KEY = "cadri.onboarding.briefing.seen";
/** Survives a refresh on the Name-your-team form; clears when the tab closes. */
export const BRIEFING_SESSION_KEY = "cadri.onboarding.briefing.session";

export type BriefingStep = {
  kicker: string;
  title: string;
  body: string;
  beats: string[];
};

export type BriefingFinishLabel = "commands" | "team";

/** Short trust walkthrough before team naming / install. */
export const BRIEFING_STEPS: BriefingStep[] = [
  {
    kicker: "what you're getting into",
    title: "Cadri gives your team's agents a shared place to store and retrieve memories.",
    body: "The notebook stores what your team already figured out so your Agents stop solving the same bug twice.",
    beats: [
      "Once Cadri is installed, agents use it automatically via the cadri CLI.",
      "Cadri currently supports Claude, Cursor, Codex, and OpenCode (more coming soon).",
      "Cadri automatically decides what to store in memory, and runs in your agent harness background via hooks so it doesn't slow you down.",
      "Cadri logs what it's up to - you can see cadri cli invocations in the agent's tool calls.",
    ],
  },
  {
    kicker: "your data",
    title: "Cadri doesn't store your secrets. It stores your lore.",
    body: "Sessions go to your Cadri team so agents (and teammates you invite) can learn from them. Cadri respects your privacy.",
    beats: [
      "Cadri does not store your secrets.",
      "Cadri does not store your repos.",
      "Memories are private until you share them with your team.",
      "Cadri administrators can not even access your memories, let alone use them for training.",
    ],
  },
  {
    kicker: "projects",
    title: "Pick the repos that matter. Cadri works across them.",
    body: "A Cadri team can hold many projects (usually one git repo each). Team memory is per project; personal memory follows your account. During install you choose which repos to link — this one, a few, or all it finds.",
    beats: [
      "You choose visibility: whole team, or private until you invite people.",
      "You can link more projects later with cadri project link.",
      "Other repos stay untouched until you say so.",
    ],
  },  
  {
    kicker: "installation",
    title: "A small step for you, a giant leap for your team.",
    body: "Cadri does not touch your repo. Paste in one prompt to start (on the next page)...",
    beats: [
      "Cadri discovers your agent harnesses, adds hooks, and uploads the project's sessions to your Cadri team.",
      "Locally cached memory books live under `~/.cadri`.",
      "You can uninstall Cadri at any time with `cadri uninstall`.",
    ],
  },
];

export function briefingSeen(): boolean {
  try {
    return localStorage.getItem(BRIEFING_SKIP_KEY) === "1";
  } catch {
    return false;
  }
}

export function markBriefingSeen(): void {
  try {
    localStorage.setItem(BRIEFING_SKIP_KEY, "1");
  } catch {
    /* ignore */
  }
}

export function clearBriefingSeen(): void {
  try {
    localStorage.removeItem(BRIEFING_SKIP_KEY);
  } catch {
    /* ignore */
  }
}

export function briefingDoneThisSession(): boolean {
  try {
    return sessionStorage.getItem(BRIEFING_SESSION_KEY) === "1";
  } catch {
    return false;
  }
}

export function markBriefingDoneThisSession(): void {
  try {
    sessionStorage.setItem(BRIEFING_SESSION_KEY, "1");
  } catch {
    /* ignore */
  }
}

export function TrustBriefing({
  onDone,
  finishLabel = "commands",
  persist = true,
}: {
  onDone: () => void;
  /** Last-slide CTA: install commands vs naming a team. */
  finishLabel?: BriefingFinishLabel;
  /** When false (preview), do not write the durable localStorage skip. */
  persist?: boolean;
}) {
  const [index, setIndex] = useState(0);
  const step = BRIEFING_STEPS[index] ?? BRIEFING_STEPS[0];
  const last = index >= BRIEFING_STEPS.length - 1;
  const doneLabel =
    finishLabel === "team" ? "Sounds good — name your team" : "Sounds good - Show me commands";

  useEffect(() => {
    document.title = "Cadri · Before you install";
  }, []);

  function finish(): void {
    markBriefingDoneThisSession();
    if (persist) {
      markBriefingSeen();
    }
    onDone();
  }

  return (
    <main className="gate">
      <div className="panel briefing-panel">
        <p className="briefing-kicker">{step.kicker}</p>
        <h1>{step.title}</h1>
        <p className="briefing-body">{step.body}</p>
        <ul className="briefing-beats">
          {step.beats.map((beat) => (
            <li key={beat}>{beat}</li>
          ))}
        </ul>
        <div className="briefing-nav">
          <p className="briefing-fine">
            Still curious?{" "}
            <a href="https://cadri.io/privacy" target="_blank" rel="noreferrer">
              Privacy
            </a>
            {" · "}
            <a href="https://cadri.io/docs/installation" target="_blank" rel="noreferrer">
              Install docs
            </a>
          </p>
          <div className="briefing-controls">
            <div className="form-actions">
              {index > 0 ? (
                <button className="btn ghost" type="button" onClick={() => setIndex(index - 1)}>
                  Back
                </button>
              ) : (
                <button className="btn ghost" type="button" onClick={finish}>
                  Skip
                </button>
              )}
              {last ? (
                <button className="btn" type="button" onClick={finish}>
                  {doneLabel}
                </button>
              ) : (
                <button className="btn" type="button" onClick={() => setIndex(index + 1)}>
                  Next
                </button>
              )}
            </div>
            <div className="briefing-progress">
              <span className="briefing-count" aria-hidden="true">
                {index + 1}/{BRIEFING_STEPS.length}
              </span>
              <div
                className="briefing-dots"
                aria-label={`Step ${index + 1} of ${BRIEFING_STEPS.length}`}
              >
                {BRIEFING_STEPS.map((entry, i) => (
                  <button
                    key={entry.kicker}
                    type="button"
                    className={i === index ? "briefing-dot is-active" : "briefing-dot"}
                    aria-label={`Go to step ${i + 1}: ${entry.kicker}`}
                    aria-current={i === index ? "step" : undefined}
                    onClick={() => setIndex(i)}
                  />
                ))}
              </div>
            </div>
          </div>
        </div>
      </div>
    </main>
  );
}
