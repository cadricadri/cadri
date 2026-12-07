---
name: cadri-project-link
description: Link the current git repo to a Cadri project (create, attach, or skip) so sessions and the team memory book stay project-scoped. Use when Cadri says the repo is unbound or not linked, or the user asks to create or attach a project.
---

# Link this repo to a Cadri project

Cadri keeps sessions and the **team** memory book per project. Sessions from an unlinked repo still upload, but only this user can see them and there is no team memory for the repo. Linking later attaches those earlier sessions to the project. Do this without blocking the user's current task longer than one short decision.

## Decide with the user

1. Confirm the git root (`git rev-parse --show-toplevel`) and remote (`git remote get-url origin` when present).
2. Run `cadri project link` with no flags first. When a teammate already has a project for this remote, it links to that one and there is nothing to ask. Otherwise it says no project uses this repo yet.
3. Ask which path they want:

   - **Create** — new project on this Cadri team for this repo (default when nothing matches).
   - **Attach** — bind to an existing project id from `cadri project list`.
   - **Skip** — keep sessions private to this user, with no team memory, and silence reminders for a while (`cadri project skip`).

4. On **create**, also ask:

   - **Display name** — default is the directory name; they can rename later.
   - **Visibility** — `team` (everyone on this Cadri team) or `private` (this account until they add members). Say they can change this later.

## Commands

From the repo root:

```bash
# Bind to the team's project for this remote, if there is one
cadri project link

# Create + bind, then upload matching sessions and clone this project's books
cadri project link --create --name "…" --visibility team|private

# Bind to a specific project (for example one with no git remote)
cadri project link --project-id proj_…

# Silence unbound reminders for this root/remote
cadri project skip
```

`cadri project list` shows local bindings and, when signed in, remote projects.

## After linking

- Matching sessions for this git root/remote upload into that project, including ones already uploaded before the link.
- Team memory for the project is at `cadri memory path` (uses the cwd binding; or pass `--project`).
- Personal memory stays one book per account (`cadri memory path --scope personal`).
- If the team book is empty, continue with `cadri-memory-seed`. If it already has lessons, use `cadri-memory-join`.

Do not invent a project id. Do not upload into another project's book.
