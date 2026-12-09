# ADR 0006: Positioning — a lens launched from the agent loop, not an editor

- Status: Accepted
- Date: 2026-12-09

## Context

Reviewers already live in VS Code / Cursor / Neovim and increasingly beside an
AI coding agent (Claude Code, Codex, Cursor). Tools in this space that demand
project import or brand themselves as editors lose. The failure mode is asking
the user to leave their loop.

## Decision

The product is a **3-second ephemeral lens** launched from the terminal or the
agent's workflow, and it hands work *back* to the loop:

- **Bare invocation**: `flowdiff` opens uncommitted/staged changes; `flowdiff main..HEAD`
  reviews a branch; `flowdiff pr <n>` checks out the PR head into an isolated
  temporary worktree and never touches the user's dirty checkout.
- **Watch mode is a first-class entry point**: keep the agent on one screen and
  the lens on another; changes refresh live without stealing focus (S15).
- **Bidirectional export** (S16): line comments become a token-efficient
  Markdown fix prompt (caller→callee chain, exact lines, comments) the reviewer
  pastes back into their agent, and/or a real pending GitHub PR review submitted
  via the user's existing `gh` CLI auth — with explicit user approval before any
  network write and no separate GitHub App OAuth.

The CLI subcommands from the original reader plan (`list`/`print`/`doctor`/
`flow`) remain; the bare and shorthand invocations are aliases that resolve to
the same target validation and engine path (no second analysis path).

## Consequences

- CLI target validation must accept zero-arg and shorthand forms, mapping to
  the same `DiffTarget` contract so identity/coalescing stay intact.
- PR mode requires isolated-worktree management and cleanup to be part of the
  design, not an afterthought (deferred until S6/S16 respectively make it
  concrete).
- Watch mode reuses generations, fingerprints, bounded queues, and coalescing
  from the engine plan; no new concurrency model.
- Never claim runtime execution: the lens is read+comment+export, not an editor.