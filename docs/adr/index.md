# Architecture decisions

For someone changing the code who finds a limit and wants to know whether it
is meant.

An RFC argues a change before it is built. A technical-debt entry records
something owed. An ADR records a limit that is **kept on purpose**: what the
code does, why that is the right trade, and what it costs. Code that relies on
one says so in a comment pointing at its section, so the next person does not
reopen it as debt. An ADR is reopened only by a new fact that contradicts its
reasoning, and then it is superseded, not edited away.

| # | Decision | Date | Status |
| --- | --- | --- | --- |
| [ADR-0001](/adr/0001-accepted-limits) | Nine limits found by the `shortcut:` sweep that are the intended behaviour, not debt | 2026-11-30 | Accepted |
| [ADR-0002](/adr/0002-a-blocked-version-is-hidden-from-listings-and-still-refused-by-name) | A blocked version is hidden from listings and still refused by name | 2026-08-16 | Accepted |
| [ADR-0003](/adr/0003-a-typed-repository-read-is-not-the-wildcard-rfc-0019-refused) | A typed repository read is not the wildcard RFC 0019 refused | 2026-12-03 | Accepted |
