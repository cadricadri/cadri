---
name: cadri-install
description: Installs Cadri on this machine from cadri.io/docs/installation, cadri.io/docs/joining, or cadri.io/docs/localhost, then seeds or joins memory in the same task. Use when the user pastes a prompt from those docs, or asks to set up, install, or repair the Cadri install. A memory push conflict is cadri-memory-repair.
---

# Install Cadri

If the user asked for local Cadri, or the URL is https://cadri.io/docs/localhost, or they named https://cadri.io/install-local.sh, run:

```bash
curl -fsSL https://cadri.io/install-local.sh | bash
```

Wait until it exits. There is no browser sign-in. Tell the user to open http://127.0.0.1:5173. The engine is http://127.0.0.1:8080. Then read the summary the script prints and continue from step 3 below, using those local URLs instead of https://app.cadri.io/sessions. Do not run the hosted installer.

Otherwise:

1. Read the URL the user gave. If they did not give one, read https://cadri.io/docs/installation. The commands are the same either way:

   ```bash
   curl -fsSL https://cadri.io/install.sh | bash
   ~/.local/bin/cadri init
   ```

2. `cadri init` opens a browser once so the user can approve this machine. Right after the installer finishes and before (or as) you run init, tell the user exactly:

   CLI is installed. Next up: cadri init — to approve access, find the window Cadri opened in your browser.

   Then wait for approval to finish.
3. Read the summary `cadri init` prints:
   - Every agent it lists should show where its hooks went. Report any that say "not installed" and why.
   - Do not group follow-ups under a heading like "Two things need you." Say what init already finished, then only the actions still left, each as what to do and why.
   - If Codex is listed, say: Codex will not run the new Cadri hooks until you trust them, so those sessions stay uncaptured. In the ChatGPT desktop app, choose Review hooks in the composer, or open Settings → Hooks, and trust the Cadri hooks. `/hooks` is only a command inside a terminal Codex session, not in the desktop app.
   - If the Cursor line says nothing to do because `cadri memory` is allowlisted, say that as a finished step, not a request: memory commands run without an approval card, including in the background, and Cursor reads allowed commands from `~/.cursor/permissions.json` instead of Settings. If the line instead says to add `cadri memory` yourself, that is the action: add it where the line names, so those commands do not stop for approval. It is the only Cursor approval Cadri asks for. If the line mentions `agent login`, say it separately and only as optional: run `agent login` or set `CURSOR_API_KEY` before scripted `agent` turns, because signing into the Cursor app does not sign in that command. If they only use the Cursor app, they skip it.
   - Local init (`cadri init --local` from a git repo) creates and links a team-visibility project for that tree when none is bound yet, then clones the books. Hosted init never creates a project: when the repo is not linked it clones only the personal book and says `Next: link this repo`. Sessions upload either way; linking decides who can see them and turns on team memory. Do step 5's **Projects** choice before seeding or joining.
   - If memory was skipped because git is missing, or init says the books were not cloned, explain that git is Cadri's memory storage and ask the user to run `xcode-select --install` when git is missing. Then run `cadri memory clone` and `cadri memory clone --scope personal`. Do not seed or join until both clones exist.
   - If init says to create your team in the Cadri browser app: open https://app.cadri.io (not the install docs). Sign in if needed, **Name your team** when prompted, then re-run `cadri init` here. Do not treat the InstallGate copy-prompt screen as team creation — that screen only appears after a team exists.
4. Tell the user their sessions are showing up on the Sessions page, and print the link: https://app.cadri.io/sessions . The page opens as soon as this person's sessions arrive. Memory work continues after that.
5. Before you read the repo or any sessions, tell the user this usually takes several minutes, and longer when the repo or the window is large.

   **Projects (required before seeding).** Prefer running install from the repo
   they care about. Run `cadri discover --json --seed` and read
   `projects.candidates` (each has `path`, `git_remote`, `suggested_name`,
   `session_count`). Ask how to proceed:

   - **This repo** — only the current working tree (default when they ran install inside one repo).
   - **Pick** — they choose one or more candidates from the list.
   - **All listed** — every candidate in that seed window.

   For each chosen repo, ask:

   1. **Display name** — default `suggested_name` (the directory name); they can rename.
   2. **Who can see it** — `team` (everyone on this Cadri team) or `private` (only this account until they add people later). Say they can change this later.

   Then create/link with
   `cadri project link --create --name "…" --visibility team|private`
   (from that repo’s directory). That re-sends the repo's sessions into the project,
   clones the team book, and prints which memory skill comes next.

   Explain that Cadri briefs each chosen git root and learns only from sessions
   that match that project. When `cadri init` names `cadri-memory-join`, also say
   you will read the team book they are joining, so a large book takes longer.
   Load the skill init names and finish it in this same task. `cadri init`
   returning is not the end of the install.
   - `cadri-memory-join` — the team book already has memories. Revise that shared book from this repo and these sessions, and write or revise the personal book.
   - `cadri-memory-seed` — the team book has no lessons yet. Write the first briefing from this repo, then the session lessons.

   If init said the books were not cloned, clone them first, then choose: a markdown file in the team book other than `MEMORY.md` or `README.md` means `cadri-memory-join`. Otherwise `cadri-memory-seed`.

If the user's message names a tighter memory window, pass it through to that skill. Otherwise memories come from whichever is smaller: the last 60 days, or the 100 most recent sessions. The upload is wider: the last 90 days, or the 500 most recent sessions, whichever is smaller. Read the memory window, not the whole upload.

To remove Cadri's hooks and skills later: `cadri uninstall`.

After this install, Cadri checks for a CLI update once a day. `cadri update` checks now. A source checkout stays on that checkout.
