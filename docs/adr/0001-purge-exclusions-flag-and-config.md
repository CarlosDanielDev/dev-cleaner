# ADR 0001: Purge exclusions — flag only or flag and config

- Status: accepted (stub)
- Date: 2026-12-01
- Issue: #174

## Context

`purge` plans every reclaimable artifact under the scanned roots. Sometimes a
subtree must stay out of one clean-up: a `node_modules` someone is still using,
a `target` being archived. The `denylist` config key already keeps paths from
ever being offered, but it works at the scan boundary — excluded from the
denylist means never scanned, never counted, never reported. That is stronger
than most clean-ups want, and the interface gives no per-run way to use it.

The fork: accept exclusions only as a `--exclude` flag on `purge`, or also as
an equivalent `exclude = [...]` config key.

## Decision

Both. The flag carries a run's exclusions (`--exclude <path>`, repeatable);
the config key carries fixed ones. They apply together, as one union, and
everything under an excluded path — subtrees included — leaves the plan. The
printed plan, its totals, and the confirmation phrase are all computed from
the filtered plan, so the phrase a dry run asks for describes exactly what an
`--execute` would move.

## Rationale

- The flag fits a one-off clean-up: no config edit for a decision that dies
  with the run.
- The config key fits standing exclusions: a path worth keeping out of every
  clean-up should not have to be retyped each time.
- The denylist is not reused, because it also hides paths from the scans
  themselves. An exclusion must remain visible everywhere else — in scans,
  counts, and reports — and only withdraw a subtree from the plan.

## Consequences

- Default behaviour is unchanged: no flag and no key leaves every plan as it
  was.
- `purge --execute` still requires `--confirm` with the phrase of a dry run;
  exclusion changes the plan, and with it the phrase, never the confirmation
  contract.
