# ADR 0008: Cache keys and location — BLAKE3 + SQLite in the OS cache dir

- Status: Accepted
- Date: 2026-12-09

## Context

The original plan deferred the persistent cache until keys could include
repository identity, exact revision OIDs, side and path identity, worktree
fingerprint, analysis options, grammar/resolver version, and relevant Git
filter configuration. The competing product concept puts BLAKE3 + SQLite
caching in Phase 1 (it is the feature that makes re-opening a PR instant) but
stores the database at `.git/flowdiff.db`.

Storing our cache inside the user's repository has real costs: it mutates a
directory the tool only reads, it leaks analysis fingerprints into possibly
shared repos, and behavior would change when the repo is read-only (e.g. PR
worktrees opened read-only). A hash-only cache key (the plan's Phase-1 label
scheme) is equally wrong in the other direction: it silently aliases distinct
targets.

## Decision

- **Location**: the OS cache directory (e.g. `%LOCALAPPDATA%` / XDG cache),
  keyed by a hash of the repository identity (remote URL if present, else the
  repo's absolute work-tree path). Never write inside `.git/`.
- **Content hashing**: BLAKE3 over the exact revision bytes analyzed.
- **Key schema** (all components; any change invalidates):
  repository identity + exact base/head OIDs (or worktree fingerprint) +
  revision side + path + analysis options + grammar version + resolver
  provenance (syntax vs. LSP) + relevant Git filter configuration
  (`core.autocrlf`, `core.eol`, attributes affecting conversion) + tool
  version.
- **Stored values**: Tier-1 structural symbols and resolved edges. Tier-2 LSP
  results are cached only with resolver provenance and LSP server version in
  the key.
- The cache is an accelerator, never a source of truth: a miss recomputes; a
  hit is validated by comparing the full key, never by path+mtime alone.
- `doctor` reports cache path, size, and hit/miss counts.

## Consequences

- Reopening a PR or flipping between commits is instant on cache hit;
  correctness is unaffected on miss.
- PR worktrees opened read-only work (cache lives outside the repo).
- Cache growth needs a documented eviction policy (LRU by last-access, capped
  size, user-clearable via `doctor`) — implemented with the S11 slice, not
  before.
- Deleting the cache is always safe; nothing else depends on its contents.