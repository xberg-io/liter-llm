---
status: accepted
date: 2026-12-01
decision-makers: ["Na'aman Hirschfeld"]
consulted: []
informed: []
---

# Ship the 2.8 API breaks as a documented minor release

## Context and Problem Statement

The 2.8 cleanup closed fifty issues in one release line. Several of them change the Rust source surface: extensible public types become `#[non_exhaustive]`, request and error types gain fields, `LlmConfig::into_client_builder` returns `Result`, and the proxy's `serve` returns a typed error. Under strict SemVer those are major-version changes, yet the work was planned and reviewed as a 2.8 minor.

## Decision Drivers

* The cleanup was scoped and reviewed as one 2.8 release; splitting it delays every fix that is already merged.
* Almost every break is mechanical and has a documented migration (constructor, `Default`, `..Default::default()`, `?`, a new match arm).
* Binding-exported DTOs stay exhaustive because alef 0.132.8 emits struct literals for them, so the break is limited to the Rust surface.
* Consumers need one coherent upgrade note rather than breaks spread across releases.

## Considered Options

* Release the breaks as 3.0.0.
* Ship them in 2.8.0 with a migration note and marked breaking entries.
* Hold the breaking changes until a later major and release only additive work now.

## Decision Outcome

Chosen option: "Ship them in 2.8.0 with a migration note and marked breaking entries", because the breaks are mechanical, fully documented, and the release was planned as a single 2.8 line. Every break carries a `**Breaking:**` CHANGELOG entry with its migration and its tracking issue.

### Consequences

* Good, because the fifty-issue cleanup ships together and consumers get one upgrade guide.
* Good, because the Rust API gains the extensibility it needs without another release cycle.
* Bad, because a 2.x minor can require source edits, which departs from strict SemVer.
* Bad, because downstream tools that assume minors are source-compatible need a note in their upgrade policy.

### Confirmation

`CHANGELOG.md` carries the `**Breaking:**` entries and the migration guidance, this ADR is locked with `adrlint lock`, and `cargo public-api`-style surface checks are not yet wired: the review of each PR and the `alef verify` gate are the current evidence.

## Pros and Cons of the Options

### Release the breaks as 3.0.0

* Good, because it matches strict SemVer.
* Bad, because it delays every additive fix in the same cleanup and splits the migration across two releases.

### Ship them in 2.8.0 with a migration note

* Good, because the release ships as planned with one migration guide.
* Bad, because a minor can require source edits.

### Hold the breaking changes for a later major

* Good, because 2.8 stays source-compatible.
* Bad, because the cleanup's API work (non_exhaustive, typed errors) is its point; holding it leaves the surface half-migrated.

## More Information

* Tracking issue: xberg-io/liter-llm#568
* Break sweep: xberg-io/liter-llm#519
* Migration notes: `CHANGELOG.md` under `[2.8.0]`
