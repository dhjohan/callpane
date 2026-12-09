# ADR 0001: Repository opening hygiene

- Status: Accepted
- Date: 2026-12-09

## Context

Callpane analyzes repositories that may be untrusted. Git configuration can name
external clean, smudge, and long-running process filter drivers. Later worktree or
content operations can spawn those commands with Callpane's privileges. System,
global, and environment configuration also make opening depend on state outside the
selected repository. Silently ignoring unreadable configuration could hide a hostile
driver declaration.

`gix::Repository` is `Send` but not `Sync`. Retaining one in a shared context would
both complicate ownership and retain configuration and object-database state across
operations.

## Decision

`fd-git` exposes a path-only `RepoContext` and reopens a fresh `gix::Repository` for
each operation. Discovery and opening use `gix::open::Options::isolated()` together
with `strict_config(true)`. Isolated options permit repository-local configuration
only and deny environment access; strict mode makes configuration read failures hard
errors. No Git executable is run by shipped code.

Immediately after opening, the implementation inspects the gix configuration
snapshot. Any non-empty `filter.<name>.clean`, `smudge`, `process`, or `required`
value fails closed with `GitError::UnsafeRepositoryConfig`, containing a sorted,
deduplicated list of full key names. Empty values do not select a command.
`core.autocrlf`, `core.eol`, and in-repository attributes such as `* text=auto` are
built-in text conversion settings and remain permitted.

`pinned_commit()` uses revision parsing, object lookup, and tag peeling in one fresh
handle, returning only a detached commit object ID. Invalid or non-commit revisions
produce `RevisionNotFound` with the original revspec and diagnostic.

### Verified gix 0.91.0 APIs

The implementation was checked against these versioned documentation pages:

- `gix::discover_opts` and discovery options:
  <https://docs.rs/gix/0.91.0/gix/fn.discover_opts.html> and
  <https://docs.rs/gix/0.91.0/gix/discover/upwards/struct.Options.html>
- `gix::open_opts`: <https://docs.rs/gix/0.91.0/gix/fn.open_opts.html>
- `gix::open::Options::isolated`, `strict_config`, and trust behavior:
  <https://docs.rs/gix/0.91.0/gix/open/struct.Options.html>
- `gix::open::Permissions::isolated`:
  <https://docs.rs/gix/0.91.0/gix/open/struct.Permissions.html>
- `gix::Repository` thread locality, paths, `config_snapshot`, and
  `rev_parse_single`: <https://docs.rs/gix/0.91.0/gix/struct.Repository.html>
- Configuration snapshots, sections, values, and source metadata:
  <https://docs.rs/gix/0.91.0/gix/config/struct.Snapshot.html>,
  <https://docs.rs/gix/0.91.0/gix/config/struct.File.html>, and
  <https://docs.rs/gix/0.91.0/gix/config/file/struct.SectionRef.html>
- `gix::Object::peel_to_commit` and `gix::Id::object`:
  <https://docs.rs/gix/0.91.0/gix/struct.Object.html> and
  <https://docs.rs/gix/0.91.0/gix/struct.Id.html>
- `gix::ObjectId`: <https://docs.rs/gix/0.91.0/gix/enum.ObjectId.html>
- `gix::Error::is_not_found` for discovery classification:
  <https://docs.rs/gix/0.91.0/gix/struct.Error.html>

There is no API substitution: isolated open options directly implement the required
local-only configuration source policy, and snapshot section iteration implements
filter inspection without manual file parsing.

## Consequences

Repositories declaring Git LFS or any other external filter are refused even when
the configured program is benign. A later, separately reviewed escape hatch would
need an explicit trust decision and a narrowly defined operation policy; it must not
be an ambient configuration override. Until then, callers must remove or empty the
driver declarations before opening such a repository.

Reopening costs repository initialization work per operation, but prevents stale
configuration and lets sequential operations observe newly created commits. The
context can be shared without sharing a non-`Sync` handle. Callers must still avoid
invoking gix operations that intentionally launch other command classes (for example
external diff, merge, signing, credential, or transport helpers) on untrusted input.
This ADR's opening check is not a blanket sandbox for every gix operation.
