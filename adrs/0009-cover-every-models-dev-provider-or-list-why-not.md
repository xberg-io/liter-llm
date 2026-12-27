---
status: proposed
date: 2026-12-27
decision-makers: ["Na'aman Hirschfeld"]
consulted: []
informed: []
amends: ["0002"]
---

# Cover every models.dev provider or list why not

## Context and Problem Statement

The model catalog of [ADR-0006](0006-model-catalog-generated-from-models-dev.md) follows models.dev daily, but the
provider registry of [ADR-0002](0002-provider-registry-embedded-from-providers-json.md) was extended by hand and by
request. Most catalog providers had pricing and no route, and several routing names found no price. models.dev is
community data, and a base URL taken from it decides which host receives a user's API key.

## Considered Options

* Commit registry entries after checking each base URL, and fail a test on any uncovered catalog provider
* Generate registry entries from the synced catalog, so a new provider routes with the next sync
* Keep adding providers on request

## Decision Outcome

Chosen option: "Commit registry entries after checking each base URL, and fail a test on any uncovered catalog
provider", because a generated entry would send keys to a host nobody reviewed, and adding on request leaves the
catalog and the registry to drift.

An entry is added only when the provider's own documentation names the base URL. Every other catalog id is listed in
`unsupported_catalog_providers` with a reason. `catalog_ids` maps a models.dev id onto an entry with another name,
for routing and pricing. A client created with a provider hint never reroutes a model whose prefix came from
models.dev, because aggregators use company names as model namespaces.

### Consequences

* Good, because a catalog sync that adds a provider fails until someone decides about it.
* Good, because a changed URL upstream never changes where a key goes.
* Bad, because the daily sync pull request now needs a registry change whenever models.dev adds a provider.
* Bad, because a base URL that the provider moves stays wrong until someone notices.

### Confirmation

`crates/liter-llm/src/provider/catalog_coverage_tests.rs` reads the synced catalog and the registry and fails on a
provider that is neither served nor listed, and on one that is both.
