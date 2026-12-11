---
name: cadri-memory-repair
description: Resolves a Cadri memory push conflict or a memory book that will not sync. Use when cadri memory push or the Cadri plugin reports a conflict or a repair. Routine memory reads and edits stay on cadri-memory.
---

# Repairing a Cadri memory book

A memory book is a git clone shared by every agent session on this machine. Cadri resolves conflicts in a separate scratch worktree so the shared clone stays usable while you work. Never resolve conflicts in the shared clone, and never run `git push`, `git reset`, `git stash`, or `git rebase` there yourself.

**Input.** `cadri memory push` reported a conflict or failure, or `cadri memory status` shows a repair in progress or a clone that needs re-cloning.

Resolve clear conflicts and retry safe transient failures yourself. Ask the user only when the two sides encode incompatible facts or choices that the repo cannot settle.

**Output.** What you resolved, which files, and anything you left for the user.

## See what is wrong

```bash
cadri memory status
```

It lists each book's state: clean, unpushed commits, a repair in progress (with the worktree path and conflicted files), or a clone that needs re-cloning.

## Resolve a conflict

`cadri memory push` printed the worktree path and the conflicted files, for example `~/.cadri/memory/<host>/<org>/team.repair`. In that worktree, for each conflicted file:

1. Read the whole file, including both sides between `<<<<<<<`, `=======`, and `>>>>>>>`.
2. Keep facts from both sides when they can both be true. When one side clearly corrects stale information, keep the correction. If both sides make mutually exclusive claims and repo evidence cannot decide, preserve both in your report and ask the user which is right.
3. Apply the file rules and "How to write it" in `cadri-memory/references/maintain.md`. Skip that file's instruction to load this skill; you are already here. Remove every conflict marker.
4. Keep the frontmatter valid: `MEMORY.md` indexes have none; every other file has exactly `name` and `description`.

Then continue from anywhere:

```bash
cadri memory push --continue --book team    # or --book personal
```

It checks for leftover markers, finishes the rebase, pushes, and moves the shared clone to the result. If it reports more conflicts (the next commit in the rebase, or the server moved again), resolve those the same way and run it again.

## Give up for now

```bash
cadri memory push --abort --book team
```

The unpushed commits stay in the shared clone, and Cadri retries them later. Use this when the conflict needs the user's judgment.

## Other problems

- **Book missing:** run `cadri memory clone --scope team` (or `personal`) and retry the push once.
- **Recent edits are still active:** leave them alone; the Stop sweep will retry after they are quiet. Do not spin on the deferral message.
- **Server not reachable:** confirm `cadri memory status` shows the commit is saved locally. If the server is available now, retry once; otherwise let the next sweep publish it.
- **Busy book:** wait briefly and retry once.
- **Rejected push or invalid book:** inspect the command's validation output and `cadri memory status`; fix the stated issue, then retry once. Never run git commit/reset/push yourself.
- **Not signed in:** if the command gives a sign-in link, complete it; otherwise ask the user to run `cadri login`.
