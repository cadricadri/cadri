# Projects (public summary)

Full hosted contract: private repo `cadri-cloud/docs/projects.md` (also linked from
that repo’s `architecture.md`). Session field details:
[session-schema.md](session-schema.md).

## Model

- **1 account ↔ 1 team**; a person may use multiple accounts on one machine.
- A team has **many projects**. Project key = normalized **git remote**; **name**
  is customer-facing and renameable.
- **Visibility:** `team` (whole Cadri team) or `private` (creator + invited
  members). No separate invite mode — share a private project by adding members
  or flipping it to `team`. Ask visibility when creating/seeding.
- **Billing:** seats only. Soft cap **50 projects / team**.
- **Memory:** one **team book per project**; one **personal book per account**.
- **Sessions** store `project_id`, `cwd`, `git_remote`, `git_root`. Seed/upload
  only sessions that match the chosen project. A session from an unlinked repo
  still uploads, with no project: only its uploader can see it. Hooks prompt
  create / attach / skip without blocking, and linking re-sends the repo's
  sessions so the engine attaches them to the project. Uploading never waits on
  a project link (see [onboarding.md](onboarding.md)).
- Session attach/move UI is later. Team memory always requires a project (no
  org-level team book).

## Client layout

`~/.cadri` stays the shared install. Bindings map local path/remote → account +
project. Credentials support multiple accounts per host URL.
