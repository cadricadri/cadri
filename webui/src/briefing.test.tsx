import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  BRIEFING_SESSION_KEY,
  BRIEFING_SKIP_KEY,
  BRIEFING_STEPS,
  TrustBriefing,
} from "./briefing";

afterEach(() => {
  cleanup();
});

beforeEach(() => {
  localStorage.removeItem(BRIEFING_SKIP_KEY);
  sessionStorage.removeItem(BRIEFING_SESSION_KEY);
});

describe("trust briefing", () => {
  it("walks through every fear-addressing step", () => {
    render(<TrustBriefing onDone={() => undefined} />);
    expect(screen.getByRole("heading", { name: BRIEFING_STEPS[0].title })).toBeTruthy();
    for (let i = 1; i < BRIEFING_STEPS.length; i += 1) {
      fireEvent.click(screen.getByRole("button", { name: "Next" }));
      expect(screen.getByRole("heading", { name: BRIEFING_STEPS[i].title })).toBeTruthy();
    }
    expect(screen.getByRole("button", { name: "Sounds good - Show me commands" })).toBeTruthy();
  });

  it("names the team CTA when the next gate is organization", () => {
    render(<TrustBriefing finishLabel="team" onDone={() => undefined} />);
    for (let i = 1; i < BRIEFING_STEPS.length; i += 1) {
      fireEvent.click(screen.getByRole("button", { name: "Next" }));
    }
    expect(screen.getByRole("button", { name: "Sounds good — name your team" })).toBeTruthy();
  });

  it("remembers that the briefing was seen", () => {
    let done = false;
    render(
      <TrustBriefing
        onDone={() => {
          done = true;
        }}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Skip" }));
    expect(done).toBe(true);
    expect(localStorage.getItem(BRIEFING_SKIP_KEY)).toBe("1");
    expect(sessionStorage.getItem(BRIEFING_SESSION_KEY)).toBe("1");
  });

  it("can skip durable localStorage during preview", () => {
    render(<TrustBriefing persist={false} onDone={() => undefined} />);
    fireEvent.click(screen.getByRole("button", { name: "Skip" }));
    expect(localStorage.getItem(BRIEFING_SKIP_KEY)).toBeNull();
    expect(sessionStorage.getItem(BRIEFING_SESSION_KEY)).toBe("1");
  });
});
