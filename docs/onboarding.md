# Onboarding state

What a machine and a repo can be in, what moves them between states, and the rules
that keep capture working in every one of them. When a change adds a state or a
gate, update this page and the tests named under **Invariants**.

## Machine (per server URL and account)

Stored in `~/.config/cadri/credentials.json` and checked by `auth.check()`.

```mermaid
stateDiagram-v2
    [*] --> SignedOut
    SignedOut --> SigningIn: init / login / session start
    SigningIn --> NoTeam: approved, account has no organization
    SigningIn --> Ready: approved, one organization
    SigningIn --> SignedOut: code expired or denied
    NoTeam --> Ready: team created in web app, login again
    Ready --> Ready: access token refreshed
    Ready --> Expired: server rejects the refresh token
    Ready --> Unreachable: server or WorkOS down
    Unreachable --> Ready: refresh succeeds later
    Expired --> SigningIn: session start starts a device login
    Ready --> Lapsed: upload returns 402
    Lapsed --> Ready: billing restored
```

- **Unreachable is not Expired.** A network failure or 5xx keeps the saved tokens
  and the user signed in. Only a refused refresh token signs the user out.
- **Refresh tokens are single-use.** WorkOS rotates them, so two processes that
  refresh the same token at once leave one of them with a dead token. Every
  read-modify-write of the credentials file holds `credentials.lock`, and a
  refresh re-reads the slot under the lock first: if another process already
  saved a fresh token, it uses that one instead of spending its own.
- **A refresh writes only its own account.** It finds the slot by the refresh
  token it spent, keeps `active_account`, and refuses to overwrite a
  multi-account entry it cannot identify.

## Repo (per git root)

Stored in `~/.cadri/project-bindings.json`.

```mermaid
stateDiagram-v2
    [*] --> Unlinked
    Unlinked --> Linked: cadri project link [--create]
    Unlinked --> Skipped: user says skip
    Skipped --> Linked: cadri project link
    Linked --> Unlinked: cadri project unlink
```

| Repo state | Sessions upload | Who sees them | Team book |
| --- | --- | --- | --- |
| Unlinked | yes, no `project_id` | the uploader | none |
| Skipped | yes, no `project_id` | the uploader | none, no reminders |
| Linked | yes, with `project_id` | the project's members | cloned |

Linking re-sends the repo's local sessions with the project id. The engine's upsert
keeps an existing `project_id` and fills a missing one, so earlier uploads join
the project.

## Install sequence (hosted)

```mermaid
sequenceDiagram
    participant U as User
    participant A as Agent
    participant C as cadri CLI
    participant E as Engine
    A->>C: cadri init
    C->>U: browser device approval
    U-->>C: approved
    C->>E: device token (engine binds the sole organization)
    C->>C: install hooks for every agent found
    C->>E: upload 90 days or 500 sessions (no project when unlinked)
    alt repo linked
        C->>E: clone team + personal book
        C-->>A: Next: cadri-memory-seed or cadri-memory-join
    else repo unlinked
        C->>E: clone personal book
        C-->>A: Next: link this repo
        A->>U: project name? team or private?
        A->>C: cadri project link --create --name … --visibility …
        C->>E: create project, re-send repo sessions with project_id
        C->>E: clone team + personal book
        C-->>A: Next: cadri-memory-seed or cadri-memory-join
    end
```

`cadri init --local` creates and links a team project for the current repo
itself, so it always takes the linked branch.

Init and `cadri project link` upload whichever set is smaller: sessions from the last 90 days, or the 500 most recent. Seeding and joining read a smaller set from disk: the last 60 days, or the 100 most recent (`cadri discover --seed`).

## Invariants

1. **Capture never depends on link state.** The Stop hook uploads from any repo.
   A project only decides visibility. (`test_unlinked_repo_still_uploads`,
   `test_linked_repo_uploads_with_its_project`)
2. **Capture never silently drops a session.** A failed upload is recorded in
   `state/last_upload.json`, reported to the engine, and queued in
   `state/upload-queue/` when a retry can succeed. The next successful upload
   drains the queue.
3. **Credentials change under one lock, one account at a time.**
   (`test_parallel_hooks_spend_a_refresh_token_once`, `AccountRefreshTests`)
4. **Optional Stop work cannot block the upload.** Reading the transcript for
   plans and canvases is best effort: a failure goes to `hooks.log` and the digest
   and upload still happen. (`test_any_json_shape_is_read_without_raising`)
5. **Every "Next:" line names a step that can succeed from the current state.**
   `init` in an unlinked repo asks for a link instead of telling the agent to
   clone a team book that has no project.
   (`test_init_in_an_unlinked_repo_clones_personal_and_asks_to_link`)
