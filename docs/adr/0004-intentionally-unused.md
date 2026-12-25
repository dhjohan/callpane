# ADR 0004: (intentionally unused)

- Status: Reserved — never written
- Date: 2026-12-12

## Context

The ADR sequence runs 0001, 0002, 0003, then 0005 — there is no 0004, and no
commit, plan row, or handoff note references one. The numbers were assigned in
two batches: 0001-0003 during the engine-spine slices, and 0005-0008 in the
product-overlay amendment, whose list starts at 0005 because 0004 had already
been skipped when the amendment was written.

## Decision

ADR numbers are identifiers, not ordinals: a gap is allowed and this number
stays reserved so the sequence never needs renumbering. No ADR 0004 exists and
none is owed. The sequence has since moved past this reservation -- 0009 is the
flow report projection and 0010 is cross-file resolution -- so the next
unassigned ADR number is 0011.

## Consequences

- A reader finding no 0004 gets this answer instead of an archaeology project.
- Nothing may silently reuse the number for an unrelated decision.
- If a future decision genuinely needs the slot, it supersedes this record
  explicitly rather than quietly filling the gap.