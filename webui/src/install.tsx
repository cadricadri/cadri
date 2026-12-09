import { useState } from "react";

export const DOCS_URL = "https://cadri.io/docs";
export const INSTALL_DOCS_URL = `${DOCS_URL}/installation`;
export const JOIN_DOCS_URL = `${DOCS_URL}/joining`;
export const SEED_DOCS_URL = `${INSTALL_DOCS_URL}#4-seed-memories-same-task`;
export const APP_URL = "https://app.cadri.io";

export const INSTALL_TITLE = "Copy/paste this prompt to install";

export const INSTALL_BODY = `Paste this prompt into Claude Code, Cursor, Codex, or OpenCode. It will ask you which projects you wish to install for, and then will start. Cadri starts learning via bootstrap — it looks at your recent agent session history (e.g. in your ~/.claude, ~/.cursor etc.). Since Cadri is learning about your project for the first time, depending on how far back you go, it can take several minutes to complete bootstrapping. E.g. if you have 100 super long chats it might take ~30min to bootstrap.

While you're waiting, Cadri has an administrator interface for you to see and control what's happening under the hood. Go to ${APP_URL} to see what Cadri sees about your project.`;

/** Prompt the user pastes into their agent. */
export const INSTALL_PROMPT = `Follow the installation instructions at ${INSTALL_DOCS_URL}`;

export const JOIN_TITLE = "Join your team's memory";

export function joinBody(team = "your team"): string {
  return `${team} already has memory. Paste this prompt into Claude Code, Cursor, Codex, or OpenCode. It will ask you which projects you wish to install for, and then will start. Cadri revises the shared books from your recent agent session history (e.g. in your ~/.claude, ~/.cursor etc.). Your personal book starts empty. Depending on how far back you go and how large the project book is, this can take several minutes — longer when both are large.

While you're waiting, Cadri has an administrator interface for you to see and control what's happening under the hood. Go to ${APP_URL} to see what Cadri sees about your project.`;
}

export const JOIN_PROMPT = `Follow the instructions at ${JOIN_DOCS_URL}

You are joining a team that already has a memory book. Revise that shared book from your sessions. This usually takes several minutes, and longer when the book and the session window are both large. The memory window is whichever is smaller: the last 60 days, or the 100 most recent sessions. The Sessions upload is wider: the last 90 days, or the 500 most recent sessions, whichever is smaller. Only read the memory window. To use a smaller window, add a line like: only read the last 10 days or 10 sessions, whichever is smaller.`;

/** Markdown explainer for the Memories empty / initializing states. */
export function installExplainer(
  scope: "team" | "personal",
  phase: "install" | "seeding" | "empty",
  flow: "install" | "join" = "install",
): string {
  if (flow === "join") {
    return joinExplainer(phase);
  }
  if (phase === "install") {
    return [`# ${INSTALL_TITLE}`, "", INSTALL_BODY].join("\n");
  }
  if (phase === "seeding") {
    return [
      "# Memories are being populated",
      "",
      "Your agent is reading recent sessions and writing the lessons worth keeping into your project and personal memories. This usually takes several minutes, and longer when there are many sessions. This page refreshes on its own.",
      "",
      "Haven't installed Cadri on this machine yet? Paste this prompt into your agent.",
    ].join("\n");
  }
  const title = scope === "personal" ? "No personal memories yet" : "No project memories yet";
  return [
    `# ${title}`,
    "",
    "Seeding may still be running, or it finished without a lesson worth keeping. Ask your agent to load the `cadri-memory-seed` skill if this stays empty. You can also upload a Markdown file from the file list.",
    "",
    "Paste this prompt into your agent if Cadri isn't installed on this machine yet.",
  ].join("\n");
}

function joinExplainer(phase: "install" | "seeding" | "empty"): string {
  if (phase === "install") {
    return [`# ${JOIN_TITLE}`, "", joinBody()].join("\n");
  }
  if (phase === "seeding") {
    return [
      "# Your sessions are being folded into the project book",
      "",
      "Your agent is reading the memories your team already has and revising them from your sessions. Your personal book is written in the same pass. This usually takes several minutes, and longer when the book is large. This page refreshes on its own.",
      "",
      "Haven't installed Cadri on this machine yet? Paste this prompt into your agent.",
    ].join("\n");
  }
  return [
    "# No personal memories yet",
    "",
    "The project book already has memories. Ask your agent to load the `cadri-memory-join` skill if your personal book stays empty. You can also upload a Markdown file from the file list.",
    "",
    "Paste this prompt into your agent if Cadri isn't installed on this machine yet.",
  ].join("\n");
}

export function CopyButton({ text, label = "Copy prompt" }: { text: string; label?: string }) {
  const [copied, setCopied] = useState(false);

  return (
    <button
      className="btn"
      type="button"
      onClick={() => {
        void navigator.clipboard.writeText(text).then(
          () => {
            setCopied(true);
            window.setTimeout(() => setCopied(false), 1500);
          },
          () => undefined,
        );
      }}
    >
      {copied ? "Copied" : label}
    </button>
  );
}
