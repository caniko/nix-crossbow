# Changelog

## [Unreleased]

## [0.5.0] - 2026-12-18

### Added

- Generic `prepare` module covering `*-crossbow` discovery, config selection,
  route-hint resolution, cache-shaped closure validation, and host check reports.
- Pluggable `PreparedStateStore` (with `FilePreparedStateStore`),
  `PrerequisitePublisher`, and `PrepareHooks` traits plus `prepare_host_closure`,
  `publish_missing_paths`, `publish_and_verify_paths`, and `is_prepared_on_cache`.
- NixOS runtime-script shebang closure traversal (`audit_runtime_scripts` and
  `audit_prepared_runtime_scripts`) in `audit`.

## [0.4.0] - 2026-11-27

### Added

- The `audit` API checks executables in a supplied closure for ELF architecture
  mismatches and follows store shebang chains. It supports explicit path
  exceptions and returns typed findings
  ([#17](https://github.com/caniko/nix-crossbow/pull/17)).
- The `recovery` API batches prerequisite builds for changed, added, or missing
  roots, then publishes and verifies their closures before asking the caller to
  release stale roots
  ([#17](https://github.com/caniko/nix-crossbow/pull/17)).

## [0.3.3] - 2026-11-24

- Batch route-hint evaluation in `resolve_hint_drvs` (#14).
- Split planning into `resolve_plan_inputs` and `plan_resolved_closure`.
  Accept already resolved toplevels via `PlanTarget::ResolvedToplevel` and
  disable import from derivation during root and hint resolution (#14).

## [0.2.2] - 2026-11-12

- Release archives: the GitHub release now builds and publishes the signed
  cargo-binstall archives (the previous tag's release workflow failed).

## [0.2.1] - 2026-11-11

- Release checksums (`SHA256SUMS.txt`) are now minisign-signed with the
  public trust root committed at `keys/minisign.pub`.

## [0.2.0] - 2026-10-31

- `DerivationPlan.cost` (`trivial` | `fetch` | `compile`) classifies each
  derivation from its derivation JSON; plans without it read as `compile`.
  The field is omitted when `compile`, so plans sealed before it keep their
  canonical plan id; the plan schema stays at 3.
- Read `pname`/`name` from `structuredAttrs` (derivation JSON version 4), which
  previously dropped them for structured-attrs derivations.

## [0.1.0] - 2026-10-12

First registry release of the existing Crossbow runtime library and executable.

- Cache-shaped realization and prepared activation with substitution-only
  defaults and explicit remote-native realization policy.
- Typed executor, requirement, platform-metadata, and prepared-state APIs.
- Schema-3 plans with exact runtime paths, NAR hashes, direct references,
  dependency-first cross-substituter restoration, and retained GC roots.
- Compatibility with persisted schema-2 plan identities and execution.
- Shared maintained Serde/thiserror macro generation and warning-free native
  compiler checks, without changing runtime or persisted-state behavior.
- Portable Nix packaging for hosted workers, with managed compiler-cache
  wrapping available through the separate `crossbow-switch-cached` output.

[Unreleased]: https://github.com/caniko/nix-crossbow/compare/0.5.0...HEAD
[0.5.0]: https://github.com/caniko/nix-crossbow/compare/0.4.0...0.5.0
[0.4.0]: https://github.com/caniko/nix-crossbow/compare/0.3.3...0.4.0
