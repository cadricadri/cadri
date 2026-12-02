import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import {
  CopyButton,
  DOCS_URL,
  INSTALL_DOCS_URL,
  INSTALL_PROMPT,
  JOIN_DOCS_URL,
  JOIN_PROMPT,
  SEED_DOCS_URL,
  installExplainer,
} from "../../install";

export type EmptyPhase = "install" | "seeding" | "empty";
export type EmptyFlow = "install" | "join";

type MemoryScope = "team" | "personal";

export function EmptyBook({
  scope,
  phase,
  flow = "install",
}: {
  scope: MemoryScope;
  phase: EmptyPhase;
  flow?: EmptyFlow;
}) {
  const prompt = flow === "join" ? JOIN_PROMPT : INSTALL_PROMPT;
  return (
    <div className="memory-file">
      <div className="memory-slug">
        <p className="memory-crumb">
          <span aria-current="page">INITIALIZING.md</span>
        </p>
      </div>
      <section className="memory-preview memory-onboarding" aria-label="INITIALIZING.md">
        <ReactMarkdown remarkPlugins={[remarkGfm]}>{installExplainer(scope, phase, flow)}</ReactMarkdown>
        <pre className="install-prompt">{prompt}</pre>
        <div className="form-actions">
          <CopyButton text={prompt} />
          {links(phase, flow).map((link) => (
            <a key={link.href} className="btn ghost" href={link.href} target="_blank" rel="noreferrer">
              {link.label}
            </a>
          ))}
        </div>
      </section>
    </div>
  );
}

function links(phase: EmptyPhase, flow: EmptyFlow): { href: string; label: string }[] {
  const install = {
    href: flow === "join" ? JOIN_DOCS_URL : INSTALL_DOCS_URL,
    label: flow === "join" ? "How joining works" : "Open install docs",
  };
  if (phase === "install") {
    return [install];
  }
  if (flow === "join") {
    return [install, { href: DOCS_URL, label: "Docs" }];
  }
  return [install, { href: SEED_DOCS_URL, label: "How seeding works" }, { href: DOCS_URL, label: "Docs" }];
}
