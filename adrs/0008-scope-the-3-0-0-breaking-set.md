---
status: accepted
date: 2026-12-07
decision-makers: ["Na'aman Hirschfeld"]
consulted: []
informed: []
---

# Scope the 3.0.0 breaking set

## Context and Problem Statement

The 2.8 and 2.9 lines already shipped source breaks as documented minors ([ADR-0007](0007-ship-the-2-8-api-breaks-as-a-documented-minor-release.md)).
The remaining audit findings are breaking without a mechanical migration: a `serde_json` error type in the public
`LiterLlmError`, dead and duplicate public surface, two serialized config types with conflicting registry semantics,
copy-heavy accessors, wasm/non-wasm trait copies that can drift, and a CLI whose clap defaults override a config
file. A major release is the only place these can land, so the scope has to be fixed before implementation starts.

## Decision Drivers

* Binding generation is the dominant cost: every Rust surface change fans out through alef into nine languages and
  their fixture-driven e2e suites, so the set that touches the shared surface must be closed and bounded.
* A 3.0.0 must justify its major number: it needs the breaks that cannot be done additively, not every open audit
  item.
* Deferred items need their own design and review (config unification, DTO shape, error-model folding), which would
  make this release unreviewable.

## Considered Options

* Ship a 2.x minor with only additive fixes and keep all remaining breaks for a later major.
* Ship the full audit: config unification, `#[non_exhaustive]` on the binding DTOs, the error-model fold, the
  `Embedding` newtype and the rest, in one 3.0.0.
* Ship a bounded breaking set in 3.0.0 and defer the items that need their own design.

## Decision Outcome

Chosen option: "Ship a bounded breaking set in 3.0.0 and defer the items that need their own design", because it
clears the breaks that have no additive path while keeping binding regeneration and fixture churn to one bounded
pass.

In scope for 3.0.0:

* `LiterLlmError` becomes `Clone`; `Serialization(serde_json::Error)` becomes `Serialization { message: String }` so
  `serde_json` stops leaking through the public API; add the documented but missing `error_code() -> u16` accessor;
  delete the hand-written `to_singleflight_error`/`map_message` mappers in favour of `Arc<LiterLlmError>` sharing.
* Remove dead public surface: the unused `streaming` module and its `CancellationToken` re-export, the no-op `http3`
  feature and `TransportConfig::enable_http3`, the `lite` feature (identical to `default`), the `vertex-adc`
  back-compat alias, the deprecated `guardrail::registry::{register, clear, run_stage}`,
  `provider::complex_provider_names()`, and `ClientConfigBuilder::{http_client, http_stream_client}` (they leak
  reqwest into the public API).
* One serialized config type: `LlmConfig` is the only JSON/TOML-facing config. Delete `FileConfig` and its `File*`
  sections, route `create_client_from_json` through `LlmConfig`, and give that path the per-client `ProviderRegistry`
  semantics the runtime API already has (today it writes a process-wide registry, so two JSON-created clients clobber
  each other). `ClientConfig`/`ClientConfigBuilder`/`ClientBuilder` stay the Rust runtime API, unchanged.
* One set of trait definitions for `LlmClient`, `FileClient`, `BatchClient`, `ResponseClient`, `BoxFuture` and
  `BoxStream`: replace the wasm/non-wasm copies with a single definition behind a `MaybeSendSync` supertrait.
* Non-copying: stop materialising every request twice (`PreparedRequest` keeps both a `Value` tree and its serialized
  bytes for the request lifetime), and make the text/attachment accessors that clone on the common path
  (`UserContent::as_text`, `AssistantContent::as_text`, `AssistantMessage::text`, `output_images`, `output_audio`)
  borrow (`Cow<'_, str>`, slices/iterators) with `into_*` variants for ownership.
* Rename `realtime::ContentPart` to `RealtimeContentPart` and export it; remove the legacy `function_call` surface
  (`Message::Function`, `FunctionMessage`, `AssistantMessage::function_call`, `StreamDelta::function_call`,
  `FinishReason::FunctionCall`).
* CLI: rename the `api` subcommand to `serve` with `api` as a clap alias, and make `--host`/`--port` optional so a
  config file's `[server] host`/`port` is no longer silently overwritten by clap defaults.

Explicitly out of scope for 3.0.0, deferred to their own records and design:

* Collapsing `ClientConfig`/`ClientBuilder`/`ClientOptions` into one construction path.
* `#[non_exhaustive]` on the binding DTOs.
* `LlmClientRaw` deduplication.
* Folding operation-level error enums into `LiterLlmError`.
* An `Embedding` wire-form newtype.
* `ClientConfig` field/accessor rework and Azure/Bedrock option grouping.
* `deny_unknown_fields` removal and unknown-field capture.

### Consequences

* Good, because the shared Rust surface is regenerated once, against a closed list, instead of repeatedly per item.
* Good, because the removals and the `MaybeSendSync` unification delete duplication that would otherwise drift.
* Good, because the config and DTO redesigns keep the review budget they need instead of riding a release sweep.
* Bad, because a major release is still a coordinated breaking event for every language's consumers.
* Bad, because the deferred items leave known inconsistencies (two construction paths, exhaustive DTOs) in place
  for another cycle.

### Confirmation

`crates/liter-llm/src/error.rs` compiles with a `Clone` `LiterLlmError` carrying `Serialization { message: String }`
and an `error_code()` accessor covered by the existing `error_codes_are_unique_domain_codes_covering_every_variant`
test in `crates/liter-llm/src/tests.rs`. `CHANGELOG.md` records the 3.0.0 entry as a `**Breaking:**` list mapping to
this scope, the generated `e2e/` suites for every language pass after regeneration, and this record is locked with
`adrlint lock`.

## Pros and Cons of the Options

### Ship a 2.x minor with only additive fixes

* Good, because it breaks nobody and needs no regeneration sweep.
* Bad, because the config, error and accessor breaks have no additive path; the surface stays inconsistent.

### Ship the full audit in one 3.0.0

* Good, because the whole audit lands at once and no deferred inconsistency survives.
* Bad, because the redesigns (config unification, DTO `#[non_exhaustive]`) need their own design and review, and
  the fixture churn would be unbounded.

### Ship a bounded breaking set and defer the rest

* Good, because every break in the set is one that cannot be done additively, so the major number is earned.
* Bad, because the deferred items need a later major or a carefully documented minor.

## More Information

* Previous break policy: [ADR-0007](0007-ship-the-2-8-api-breaks-as-a-documented-minor-release.md)
* Migration notes: `CHANGELOG.md` under `[3.0.0]`
