/** One labelled block from a session search window (`[user]` / `[assistant]` / …). */
export type SearchTurn = {
  role: "user" | "assistant" | "other";
  label: string;
  text: string;
};

const BLOCK = /^\[(user|assistant|plan:[^\]]*|canvas:[^\]]*)\]\s*$/i;

/** Split the engine's windowed search document into chat turns. */
export function parseSearchWindow(text: string): SearchTurn[] {
  const turns: SearchTurn[] = [];
  let role: SearchTurn["role"] = "other";
  let label = "";
  let body: string[] = [];
  const flush = () => {
    const joined = body.join("\n").trim();
    if (!label || !joined) {
      body = [];
      return;
    }
    turns.push({ role, label, text: joined });
    body = [];
  };
  for (const line of text.split("\n")) {
    const match = BLOCK.exec(line.trim());
    if (match) {
      flush();
      const raw = match[1];
      const key = raw.toLowerCase();
      if (key === "user") {
        role = "user";
        label = "You";
      } else if (key === "assistant") {
        role = "assistant";
        label = "Agent";
      } else {
        role = "other";
        label = raw;
      }
      continue;
    }
    if (label) {
      body.push(line);
    }
  }
  flush();
  return turns;
}

/** Distinct lowercase search words, matching the engine's term split. */
export function searchTerms(query: string): string[] {
  const found: string[] = [];
  for (const word of query.split(/[^a-zA-Z0-9]+/)) {
    const lower = word.toLowerCase();
    if (lower.length < 2 || found.includes(lower)) {
      continue;
    }
    found.push(lower);
  }
  return found;
}

/** Split `text` into plain and match spans for highlighting. */
export function highlightParts(text: string, terms: string[]): Array<{ text: string; hit: boolean }> {
  if (!terms.length || !text) {
    return [{ text, hit: false }];
  }
  const pattern = new RegExp(`\\b(${terms.map(escapeRegExp).join("|")})\\b`, "gi");
  const parts: Array<{ text: string; hit: boolean }> = [];
  let last = 0;
  for (const match of text.matchAll(pattern)) {
    const index = match.index ?? 0;
    if (index > last) {
      parts.push({ text: text.slice(last, index), hit: false });
    }
    parts.push({ text: match[0], hit: true });
    last = index + match[0].length;
  }
  if (last < text.length) {
    parts.push({ text: text.slice(last), hit: false });
  }
  return parts.length ? parts : [{ text, hit: false }];
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** A short slice of the search window used to find the same turn on the detail page. */
export function focusSnippet(windowText: string): string {
  const turns = parseSearchWindow(windowText);
  const turn =
    turns.find((item) => item.role === "user" || item.role === "assistant") ?? turns[0];
  if (!turn) {
    return "";
  }
  return turn.text.replace(/\s+/g, " ").trim().slice(0, 120);
}

/** Index of the message that best matches a focus snippet from search. */
export function focusMessageIndex(
  messages: Array<{ text: string; notes?: string[] }>,
  focus: string,
  terms: string[] = [],
): number {
  const needle = focus.replace(/\s+/g, " ").trim().toLowerCase();
  if (needle) {
    let best = -1;
    let bestScore = 0;
    messages.forEach((message, index) => {
      const hay = [message.text, ...(message.notes ?? [])]
        .join(" ")
        .replace(/\s+/g, " ")
        .trim()
        .toLowerCase();
      if (!hay) {
        return;
      }
      if (hay.includes(needle) || needle.includes(hay.slice(0, Math.min(40, needle.length)))) {
        const score = Math.min(hay.length, needle.length);
        if (score > bestScore) {
          best = index;
          bestScore = score;
        }
      }
    });
    if (best >= 0) {
      return best;
    }
  }
  if (terms.length) {
    return messages.findIndex((message) => {
      const hay = [message.text, ...(message.notes ?? [])].join(" ").toLowerCase();
      return terms.some((term) => new RegExp(`\\b${escapeRegExp(term)}\\b`, "i").test(hay));
    });
  }
  return -1;
}
