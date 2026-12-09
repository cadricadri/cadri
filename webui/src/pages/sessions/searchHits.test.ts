import { describe, expect, it } from "vitest";
import { focusMessageIndex, focusSnippet, highlightParts, parseSearchWindow, searchTerms } from "./searchHits";

describe("parseSearchWindow", () => {
  it("splits user and assistant blocks", () => {
    const turns = parseSearchWindow(
      "[user]\nhello load test\n\n[assistant]\nRunning the suite.\n\n[user]\nthanks\n",
    );
    expect(turns).toEqual([
      { role: "user", label: "You", text: "hello load test" },
      { role: "assistant", label: "Agent", text: "Running the suite." },
      { role: "user", label: "You", text: "thanks" },
    ]);
  });

  it("keeps plan blocks as other", () => {
    const turns = parseSearchWindow("[plan: Load test]\nDo the dry run.\n");
    expect(turns).toEqual([{ role: "other", label: "plan: Load test", text: "Do the dry run." }]);
  });
});

describe("highlightParts", () => {
  it("marks each search term", () => {
    expect(highlightParts("Please load the test suite", searchTerms("load test"))).toEqual([
      { text: "Please ", hit: false },
      { text: "load", hit: true },
      { text: " the ", hit: false },
      { text: "test", hit: true },
      { text: " suite", hit: false },
    ]);
  });

  it("does not highlight a longer word that only contains the term", () => {
    expect(highlightParts("more testing needed", searchTerms("test"))).toEqual([
      { text: "more testing needed", hit: false },
    ]);
  });
});

describe("focusMessageIndex", () => {
  it("finds the message that contains the search window snippet", () => {
    const messages = [
      { text: "hello there" },
      { text: "Should this have been caught in an integration test at load test time?" },
      { text: "Short answer on testing." },
    ];
    const focus = focusSnippet(
      "[user]\nShould this have been caught in an integration test at load test time?\n\n[assistant]\nShort answer on testing.\n",
    );
    expect(focusMessageIndex(messages, focus)).toBe(1);
  });
});
