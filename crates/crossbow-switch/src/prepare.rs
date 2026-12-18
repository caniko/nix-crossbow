//! Generic `*-crossbow` discovery, planning, closure validation, and pluggable
//! prerequisite-root publishing/preparation hooks.
//!
//! This module owns the host-agnostic Crossbow workflow:
//! - Discovering and selecting `*-crossbow` NixOS configurations.
//! - Resolving declarative route hints into exact [`RouteHintSpec`] entries.
//! - Validating authoritative cache-shaped [`ClosurePlan`] outputs against
//!   declared route hints and allowed local builds.
//! - Checking prepared-state fast paths and publishing only missing store paths
//!   through pluggable [`PreparedStateStore`], [`PrerequisitePublisher`], and
//!   [`PrepareHooks`] adapters.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::planner::{
    ClosurePlan, DerivationClass, DerivationCost, DerivationPlan, MissRoute, PlanTarget,
    RouteHintSpec, plan_resolved_closure, resolve_plan_inputs,
};
use crate::state::{
    PreparedState, StateStatus, load_prepared_state, save_prepared_state, state_file_path,
    state_to_labeled_roots,
};
use crate::{
    Error, LabeledRoot, PreparedSwitch, RealizationFailureKind, RealizationPolicy, Result,
    SwitchPlan, Verifier, prepare_planned_switch,
};

/// Conventional NixOS configuration suffix for Crossbow hosts.
pub const CROSSBOW_CONFIG_SUFFIX: &str = "-crossbow";

/// Nix `--apply` expression that filters `nixosConfigurations` for `*-crossbow`.
pub const CROSSBOW_DISCOVERY_EXPR: &str = r#"configs: builtins.filter (name: builtins.match ".*-crossbow" name != null) (builtins.attrNames configs)"#;

/// Parse the JSON array returned by evaluating [`CROSSBOW_DISCOVERY_EXPR`].
pub fn parse_crossbow_configs(raw: &str) -> Result<Vec<String>> {
    serde_json::from_str(raw).map_err(|source| Error::MetadataJson { source })
}

/// Normalize a host or configuration name to `<host>-crossbow`.
pub fn normalize_crossbow_config_name(host: &str) -> Result<String> {
    if host.is_empty() {
        return Err(Error::InvalidCrossbowConfig(
            "host must not be empty".to_owned(),
        ));
    }
    Ok(if host.ends_with(CROSSBOW_CONFIG_SUFFIX) {
        host.to_owned()
    } else {
        format!("{host}{CROSSBOW_CONFIG_SUFFIX}")
    })
}

/// Extract the logical host name from a `<host>-crossbow` configuration name.
pub fn crossbow_host_name(config_name: &str) -> Result<String> {
    config_name
        .strip_suffix(CROSSBOW_CONFIG_SUFFIX)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::InvalidCrossbowConfig(format!("{config_name} is not a Crossbow config name"))
        })
}

/// Select all discovered Crossbow configurations or validate a single requested host.
pub fn select_crossbow_configs(configs: &[String], host: Option<&str>) -> Result<Vec<String>> {
    let Some(host) = host else {
        return Ok(configs.to_vec());
    };
    let config = normalize_crossbow_config_name(host)?;
    if !configs.iter().any(|candidate| candidate == &config) {
        return Err(Error::InvalidCrossbowConfig(format!(
            "Crossbow config {config} not found; discovered: {}",
            configs.join(", ")
        )));
    }
    Ok(vec![config])
}

/// Declarative route hint projected from a NixOS configuration before binding
/// to a frozen flake source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteHintConfig {
    /// Flake attribute path within the frozen flake (must not contain `#`).
    pub target: String,
    /// Miss-handling policy: `fail`, `build-local`, or `remote-native`.
    pub on_miss: String,
    /// Optional diagnostic provenance for the hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Skip cache probing when the derivation is known to build locally.
    #[serde(default)]
    pub skip_probe: bool,
}

/// Bind declarative [`RouteHintConfig`] entries to the source portion of a
/// frozen flake installable (`<source>#<attr>`).
pub fn resolve_route_hints(
    frozen_flake: &str,
    hints: &BTreeMap<String, RouteHintConfig>,
) -> Result<Vec<RouteHintSpec>> {
    let source = frozen_flake
        .split_once('#')
        .map(|(source, _)| source)
        .ok_or_else(|| {
            Error::InvalidCrossbowConfig(format!(
                "invalid frozen flake installable: {frozen_flake}"
            ))
        })?;
    hints
        .iter()
        .map(|(label, hint)| {
            if hint.target.contains('#') {
                return Err(Error::InvalidRouteHint {
                    label: label.clone(),
                    reason: "target must be a flake attribute path".to_owned(),
                });
            }
            let on_miss = match hint.on_miss.as_str() {
                "fail" => MissRoute::Fail,
                "build-local" => MissRoute::BuildLocal,
                "remote-native" => MissRoute::RemoteNative,
                other => {
                    return Err(Error::InvalidRouteHint {
                        label: label.clone(),
                        reason: format!("unknown onMiss `{other}`"),
                    });
                }
            };
            Ok(RouteHintSpec {
                label: label.clone(),
                installable: format!("{source}#{}", hint.target.trim_start_matches(".#")),
                on_miss,
                origin: hint.origin.clone(),
                skip_probe: hint.skip_probe,
            })
        })
        .collect()
}

/// Generic plan describing one Crossbow host target, its systems, cache
/// substituters, routing hints, and concurrency bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossbowHostPlan {
    /// Logical host name (without `-crossbow` suffix).
    pub host: String,
    /// Full NixOS configuration name (`<host>-crossbow`).
    pub config_name: String,
    /// Configured build host label (or `<unset>`).
    pub build_host: String,
    /// Nix system of the build host.
    pub build_system: String,
    /// Target Nix host platform system.
    pub host_system: String,
    /// Primary binary-cache URL for publication/display.
    pub cache_url: String,
    /// Ordered substituter URLs used for exact availability probing.
    pub cache_urls: Vec<String>,
    /// Allowed local-build package patterns (`pname` or `prefix*` -> reason).
    pub local_builds: BTreeMap<String, String>,
    /// Exact route hints bound to `frozen_flake_attr`.
    pub route_hints: Vec<RouteHintSpec>,
    /// Optional `--max-jobs` cap for toplevel builds.
    pub max_jobs: Option<u32>,
    /// Optional `--max-jobs` cap for `nix-store -r` prerequisite realization.
    pub realise_max_jobs: Option<u32>,
    /// Frozen (or unresolved) flake installable for the host config.
    pub frozen_flake_attr: String,
    /// Exact toplevel attribute path for the host config.
    pub toplevel_attr: String,
}

/// Machine-readable report produced by a Crossbow configuration or exact check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrossbowCheckReport {
    /// Logical host name.
    pub host: String,
    /// Full NixOS configuration name.
    pub config_name: String,
    /// Configured build host label.
    pub build_host: String,
    /// Build-host Nix system.
    pub build_system: String,
    /// Target Nix system.
    pub host_system: String,
    /// Primary binary-cache URL.
    pub cache_url: String,
    /// Ordered substituter URLs probed.
    pub cache_urls: Vec<String>,
    /// Frozen or unresolved flake installable.
    pub frozen_flake_attr: String,
    /// Exact toplevel attribute path.
    pub toplevel_attr: String,
    /// `"exact"` when closure planning ran, otherwise `"declared"`.
    pub mode: &'static str,
    /// `"ready"`, `"blocked"`, or `"declared"`.
    pub status: &'static str,
    /// Exact closure plan when `mode == "exact"`.
    pub closure: Option<ClosurePlan>,
    /// Validation failure message when `status == "blocked"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
}

/// Evaluate a [`CrossbowHostPlan`] and optional [`ClosurePlan`] into a
/// [`CrossbowCheckReport`].
#[must_use]
pub fn build_check_report(
    plan: CrossbowHostPlan,
    closure: Option<ClosurePlan>,
) -> CrossbowCheckReport {
    let blocker = closure.as_ref().and_then(|closure| {
        validate_cache_shaped_closure(&plan.host, closure, &plan.route_hints, &plan.local_builds)
            .err()
            .map(|error| error.to_string())
    });
    let status = match (&closure, &blocker) {
        (_, Some(_)) => "blocked",
        (Some(_), None) => "ready",
        (None, None) => "declared",
    };
    CrossbowCheckReport {
        host: plan.host,
        config_name: plan.config_name,
        build_host: plan.build_host,
        build_system: plan.build_system,
        host_system: plan.host_system,
        cache_url: plan.cache_url,
        cache_urls: plan.cache_urls,
        frozen_flake_attr: plan.frozen_flake_attr,
        toplevel_attr: plan.toplevel_attr,
        mode: if closure.is_some() {
            "exact"
        } else {
            "declared"
        },
        status,
        closure,
        blocker,
    }
}

/// Run an evaluation-bound resolver, explicitly release the acquired evaluation
/// handle before planning, and then invoke the pure/networked planner.
pub fn plan_with_evaluation<'a, L, I, P, E>(
    target: PlanTarget<'a>,
    acquire: impl FnOnce() -> std::result::Result<L, E>,
    resolve: impl FnOnce(PlanTarget<'a>) -> std::result::Result<I, E>,
    plan: impl FnOnce(I) -> std::result::Result<P, E>,
) -> std::result::Result<P, E> {
    let evaluation = acquire()?;
    let inputs = resolve(target);
    drop(evaluation);
    plan(inputs?)
}

/// Validate that a toplevel target and every route hint are already resolved
/// to concrete `/nix/store/*.drv` paths.
pub fn validate_pre_resolved_inputs(
    target: PlanTarget<'_>,
    route_hints: &[RouteHintSpec],
) -> Result<()> {
    if !matches!(target, PlanTarget::ResolvedToplevel { .. }) {
        return Err(Error::InvalidPreResolvedInput(
            "pre-resolved Crossbow planning requires PlanTarget::ResolvedToplevel".to_owned(),
        ));
    }
    for hint in route_hints {
        if !(hint.installable.starts_with("/nix/store/") && hint.installable.ends_with(".drv")) {
            return Err(Error::InvalidPreResolvedInput(format!(
                "pre-resolved Crossbow planning requires concrete .drv route hints, got {} ({})",
                hint.label, hint.installable
            )));
        }
    }
    Ok(())
}

/// Plan and validate a cache-shaped closure whose toplevel and route hints are
/// already resolved to concrete `/nix/store/*.drv` paths (for example after
/// remote evaluation).
pub fn require_cache_shaped_closure_pre_resolved(
    host: &str,
    target: PlanTarget<'_>,
    build_system: &str,
    host_system: &str,
    cache_urls: &[String],
    route_hints: &[RouteHintSpec],
    local_builds: &BTreeMap<String, String>,
) -> Result<ClosurePlan> {
    validate_pre_resolved_inputs(target, route_hints)?;
    let inputs = resolve_plan_inputs(target, route_hints)?;
    let closure = plan_resolved_closure(
        inputs,
        build_system,
        host_system,
        cache_urls,
        &RealizationPolicy::SubstituteOnly,
    )?;
    validate_cache_shaped_closure(host, &closure, route_hints, local_builds)?;
    Ok(closure)
}

/// Return derivations marked for local build that were declared as
/// must-substitute cache packages or `MissRoute::Fail` hints.
#[must_use]
pub fn declared_cache_build_leaks<'a>(
    closure: &'a ClosurePlan,
    route_hints: &[RouteHintSpec],
) -> Vec<&'a DerivationPlan> {
    let must_substitute = route_hints
        .iter()
        .filter(|hint| hint.on_miss == MissRoute::Fail)
        .map(|hint| hint.label.as_str())
        .collect::<BTreeSet<_>>();
    closure
        .derivations
        .iter()
        .filter(|derivation| {
            derivation.class == DerivationClass::BuildLocal
                && derivation.hint.as_deref().is_some_and(|hint| {
                    hint.starts_with("cache-package:") || must_substitute.contains(hint)
                })
        })
        .collect()
}

/// Return local compile derivations whose `pname` is not covered by an entry
/// (exact name or `prefix*` wildcard) in `local_builds`.
///
/// Only package compiles need a declaration: trivial and fixed-output builds
/// are cheaper locally than substituted, and `pname`-less derivations are NixOS
/// assembly glue (units, config files, wrappers).
#[must_use]
pub fn undeclared_local_compiles<'a>(
    closure: &'a ClosurePlan,
    local_builds: &BTreeMap<String, String>,
) -> Vec<&'a DerivationPlan> {
    let declared = |pname: &str| {
        local_builds.keys().any(|key| match key.strip_suffix('*') {
            Some(prefix) => pname.starts_with(prefix),
            None => key == pname,
        })
    };
    closure
        .derivations
        .iter()
        .filter(|derivation| {
            derivation.class == DerivationClass::BuildLocal
                && derivation.cost == DerivationCost::Compile
                && derivation
                    .pname
                    .as_deref()
                    .is_some_and(|pname| !declared(pname))
        })
        .collect()
}

/// Validate that a planned closure satisfies Crossbow's cache-shaped policy:
/// no declared cache package leaks, no unhandled derivations, no remote-native
/// misses under substitute-only policy, and no undeclared local compiles.
pub fn validate_cache_shaped_closure(
    host: &str,
    closure: &ClosurePlan,
    route_hints: &[RouteHintSpec],
    local_builds: &BTreeMap<String, String>,
) -> Result<()> {
    let leaks = declared_cache_build_leaks(closure, route_hints);
    if !leaks.is_empty() {
        let preview = leaks
            .iter()
            .take(10)
            .map(|derivation| {
                format!(
                    "{} [{}] ({})",
                    derivation
                        .hint
                        .as_deref()
                        .unwrap_or(derivation.drv.as_str()),
                    derivation.drv,
                    derivation.system
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::ClosureValidationBlocked {
            host: host.to_owned(),
            count: leaks.len(),
            reason: "declared cache package(s) would be built locally",
            preview,
        });
    }
    let undeclared = undeclared_local_compiles(closure, local_builds);
    let (derivations, reason) = if closure.counts.unhandled > 0 {
        (
            closure
                .derivations
                .iter()
                .filter(|derivation| derivation.class == DerivationClass::Unhandled)
                .collect::<Vec<_>>(),
            "unhandled derivation(s)",
        )
    } else if closure.counts.host_remote > 0 {
        (
            closure
                .derivations
                .iter()
                .filter(|derivation| derivation.class == DerivationClass::HostRemote)
                .collect(),
            "remote-native derivation(s) under substitute-only policy",
        )
    } else if !undeclared.is_empty() {
        (
            undeclared,
            "undeclared local compile(s); declare each pname with a reason in crossbow.buildSettings.localBuilds or make it substitutable",
        )
    } else {
        return Ok(());
    };

    let count = derivations.len();
    let preview = derivations
        .iter()
        .take(10)
        .map(|derivation| {
            format!(
                "{} [{}] ({})",
                derivation.display_label(),
                derivation.drv,
                derivation.system
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::ClosureValidationBlocked {
        host: host.to_owned(),
        count,
        reason,
        preview,
    })
}

/// Return an operator-facing remediation hint for a structured realization
/// failure class.
#[must_use]
pub fn realization_failure_hint(kind: &RealizationFailureKind) -> &'static str {
    match kind {
        RealizationFailureKind::MissingCacheRoot => {
            "publish the missing root to a configured substituter before retrying Crossbow"
        }
        RealizationFailureKind::WrongPlatform => {
            "wire the dependency through the relevant Crossbow/cross package path or publish its target-native output"
        }
        RealizationFailureKind::RemoteBuilder => {
            "restore the selected remote builder or retry with a healthy declared builder"
        }
        RealizationFailureKind::NixRealization | RealizationFailureKind::Unknown => {
            "inspect the bounded realization diagnostic and restore the named prerequisite"
        }
    }
}

/// Pluggable persistence backend for Crossbow prepared-root state.
pub trait PreparedStateStore {
    /// Load prepared roots matching the exact `(host, frozen_flake_ref)` pair.
    /// Returns `Ok(None)` when no state exists or the saved flake ref is stale.
    fn load_prepared_roots(
        &self,
        host: &str,
        frozen_flake_ref: &str,
    ) -> Result<Option<Vec<LabeledRoot>>>;

    /// Load the last recorded roots for `host`, even when `frozen_flake_ref`
    /// has changed, so slow-path recovery can diff added/changed/removed roots.
    fn load_previous_prepared_roots(
        &self,
        host: &str,
        frozen_flake_ref: &str,
    ) -> Result<Option<Vec<LabeledRoot>>>;

    /// Persist prepared roots for `(host, frozen_flake_ref)`.
    fn save_prepared_roots(
        &self,
        host: &str,
        frozen_flake_ref: &str,
        roots: &[LabeledRoot],
        prepared_at: Option<String>,
    ) -> Result<()>;
}

/// Filesystem-backed [`PreparedStateStore`] using per-host JSON files inside a
/// caller-chosen directory.
#[derive(Debug, Clone)]
pub struct FilePreparedStateStore {
    base_dir: PathBuf,
}

impl FilePreparedStateStore {
    /// Create a store rooted at `base_dir`.
    #[must_use]
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    /// Return the base directory backing this store.
    #[must_use]
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }
}

impl PreparedStateStore for FilePreparedStateStore {
    fn load_prepared_roots(
        &self,
        host: &str,
        frozen_flake_ref: &str,
    ) -> Result<Option<Vec<LabeledRoot>>> {
        let path = state_file_path(&self.base_dir, host);
        match load_prepared_state(&path, frozen_flake_ref)? {
            StateStatus::Current(state) => Ok(Some(state_to_labeled_roots(&state))),
            StateStatus::Missing | StateStatus::Stale { .. } => Ok(None),
        }
    }

    fn load_previous_prepared_roots(
        &self,
        host: &str,
        frozen_flake_ref: &str,
    ) -> Result<Option<Vec<LabeledRoot>>> {
        let path = state_file_path(&self.base_dir, host);
        match load_prepared_state(&path, frozen_flake_ref)? {
            StateStatus::Current(state) | StateStatus::Stale { state, .. } => {
                Ok(Some(state_to_labeled_roots(&state)))
            }
            StateStatus::Missing => Ok(None),
        }
    }

    fn save_prepared_roots(
        &self,
        host: &str,
        frozen_flake_ref: &str,
        roots: &[LabeledRoot],
        prepared_at: Option<String>,
    ) -> Result<()> {
        let path = state_file_path(&self.base_dir, host);
        let mut roots_map = BTreeMap::new();
        let mut fingerprints_map = BTreeMap::new();
        for root in roots {
            roots_map.insert(root.label.clone(), root.path.clone());
            if !root.fingerprint.is_empty() {
                fingerprints_map.insert(root.label.clone(), root.fingerprint.clone());
            }
        }
        let state = PreparedState {
            frozen_flake_ref: frozen_flake_ref.to_owned(),
            roots: roots_map,
            fingerprints: fingerprints_map,
            prepared_at,
        };
        save_prepared_state(&path, &state)
    }
}

/// Fast-path check: returns `Ok(true)` when prepared roots for `(host,
/// frozen_flake_ref)` exist in `store` and every root is present according to
/// `verifier`.
pub fn is_prepared_on_cache(
    store: &dyn PreparedStateStore,
    host: &str,
    frozen_flake_ref: &str,
    verifier: &dyn Verifier,
) -> Result<bool> {
    let Some(saved_roots) = store.load_prepared_roots(host, frozen_flake_ref)? else {
        return Ok(false);
    };
    let paths: Vec<String> = saved_roots.into_iter().map(|root| root.path).collect();
    let missing = verifier.verify_present(&paths)?;
    Ok(missing.is_empty())
}

/// Pluggable publisher for uploading only cache-missing prerequisite or
/// closure store paths, with optional progress hooks.
pub trait PrerequisitePublisher {
    /// Upload the exact `missing` store paths that were absent from the cache.
    fn push_missing(&self, missing: &[String]) -> Result<()>;

    /// Called when every candidate path is already present on the cache.
    fn on_all_present(&self, _total: usize) {}

    /// Called immediately before uploading `missing` paths (`cached` already present).
    fn on_pushing(&self, _missing: usize, _cached: usize) {}
}

/// Probe `paths` with `verifier`, upload only the missing subset via
/// `publisher`, and return the uploaded paths.
///
/// Returns [`Error::EmptyPublishSet`] when `paths` is empty.
pub fn publish_missing_paths(
    paths: &[String],
    publisher: &dyn PrerequisitePublisher,
    verifier: &dyn Verifier,
) -> Result<Vec<String>> {
    if paths.is_empty() {
        return Err(Error::EmptyPublishSet);
    }
    let missing = verifier.verify_present(paths)?;
    if missing.is_empty() {
        publisher.on_all_present(paths.len());
    } else {
        publisher.on_pushing(missing.len(), paths.len() - missing.len());
        publisher.push_missing(&missing)?;
    }
    Ok(missing)
}

/// Probe `paths`, upload only missing paths via `publisher`, and verify only
/// the newly uploaded paths with `verifier`.
///
/// Fails closed with [`Error::MissingCachePaths`] if any uploaded path is
/// still absent after publication.
pub fn publish_and_verify_paths(
    paths: &[String],
    publisher: &dyn PrerequisitePublisher,
    verifier: &dyn Verifier,
) -> Result<Vec<String>> {
    let uploaded = publish_missing_paths(paths, publisher, verifier)?;
    if uploaded.is_empty() {
        return Ok(uploaded);
    }
    let missing = verifier.verify_present(&uploaded)?;
    if missing.is_empty() {
        return Ok(uploaded);
    }
    let preview = missing
        .iter()
        .take(10)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::MissingCachePaths {
        count: missing.len(),
        preview,
    })
}

/// Lifecycle hooks allowing callers to supply evaluation admission, auditing,
/// state persistence, and UI reporting during [`prepare_host_closure`].
pub trait PrepareHooks {
    /// Plan the authoritative cache-shaped closure for `plan`.
    fn plan_closure(&self, plan: &CrossbowHostPlan) -> Result<ClosurePlan>;

    /// Optional notification after the closure plan passes validation.
    fn on_closure_planned(&self, _plan: &CrossbowHostPlan, _closure: &ClosurePlan) {}

    /// Execute the validated closure plan and return the [`PreparedSwitch`].
    /// Defaults to [`prepare_planned_switch`].
    fn realize_planned(
        &self,
        switch: &SwitchPlan<'_>,
        closure: &ClosurePlan,
    ) -> Result<PreparedSwitch> {
        prepare_planned_switch(switch, closure)
    }

    /// Optional audit gate executed after realization and before publication.
    fn audit_prepared(&self, _plan: &CrossbowHostPlan, _prepared: &PreparedSwitch) -> Result<()> {
        Ok(())
    }

    /// Optional state persistence hook called after publication and verification.
    fn save_prepared_state(
        &self,
        _plan: &CrossbowHostPlan,
        _prepared_root: &LabeledRoot,
    ) -> Result<()> {
        Ok(())
    }
}

/// Orchestrate one cache-shaped Crossbow host preparation without activation:
/// plan -> validate -> realize -> audit -> publish missing + verify -> save state.
pub fn prepare_host_closure(
    plan: &CrossbowHostPlan,
    hooks: &dyn PrepareHooks,
    publisher: &dyn PrerequisitePublisher,
    verifier: &dyn Verifier,
) -> Result<PreparedSwitch> {
    let closure = hooks.plan_closure(plan)?;
    validate_cache_shaped_closure(&plan.host, &closure, &plan.route_hints, &plan.local_builds)?;
    hooks.on_closure_planned(plan, &closure);

    let switch = SwitchPlan {
        action: "build",
        flake_attr: &plan.frozen_flake_attr,
        toplevel_attr: &plan.toplevel_attr,
        target_ssh: None,
        use_substitutes: false,
        capture: true,
        sudo: false,
        remote_sudo: false,
        max_jobs: plan.max_jobs,
        realization_policy: RealizationPolicy::SubstituteOnly,
    };
    let prepared = hooks.realize_planned(&switch, &closure)?;
    hooks.audit_prepared(plan, &prepared)?;
    publish_and_verify_paths(&prepared.closure, publisher, verifier)?;

    let prepared_root = LabeledRoot {
        label: "system-toplevel".to_owned(),
        path: prepared.toplevel.to_string_lossy().into_owned(),
        fingerprint: prepared.fingerprint.clone(),
    };
    hooks.save_prepared_state(plan, &prepared_root)?;
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::{PLAN_SCHEMA_VERSION, PlanCounts};
    use std::cell::{Cell, RefCell};
    use tempfile::TempDir;

    fn sample_derivation(
        drv: &str,
        class: DerivationClass,
        cost: DerivationCost,
        pname: Option<&str>,
        hint: Option<&str>,
    ) -> DerivationPlan {
        DerivationPlan {
            drv: drv.to_owned(),
            name: Some(pname.unwrap_or("unit").to_owned()),
            pname: pname.map(str::to_owned),
            output_names: vec!["out".to_owned()],
            outputs: vec!["/nix/store/out".to_owned()],
            system: "x86_64-linux".to_owned(),
            class,
            cost,
            route: crate::RealizationRoute::default(),
            hint: hint.map(str::to_owned),
            probe: None,
            actions: Vec::new(),
            dependencies: Vec::new(),
        }
    }

    fn sample_closure(derivations: Vec<DerivationPlan>) -> ClosurePlan {
        let mut counts = PlanCounts::default();
        for derivation in &derivations {
            match derivation.class {
                DerivationClass::LocalPresent => counts.local_present += 1,
                DerivationClass::HostSubstituted => counts.host_substituted += 1,
                DerivationClass::BuildLocal => counts.build_local += 1,
                DerivationClass::HostRemote => counts.host_remote += 1,
                DerivationClass::Unhandled => counts.unhandled += 1,
            }
        }
        ClosurePlan {
            schema_version: PLAN_SCHEMA_VERSION,
            plan_id: "sha256-test".to_owned(),
            flake_installable: "/nix/store/src#edge-crossbow".to_owned(),
            toplevel_installable:
                "/nix/store/src#nixosConfigurations.edge-crossbow.config.system.build.toplevel"
                    .to_owned(),
            build_system: "x86_64-linux".to_owned(),
            host_system: "aarch64-linux".to_owned(),
            // fields validated by ClosurePlan::canonical_plan_id in planner tests
            roots: Vec::new(),
            runtime_paths: Vec::new(),
            counts,
            derivations,
        }
    }

    fn sample_host_plan() -> CrossbowHostPlan {
        CrossbowHostPlan {
            host: "edge".to_owned(),
            config_name: "edge-crossbow".to_owned(),
            build_host: "builder".to_owned(),
            build_system: "x86_64-linux".to_owned(),
            host_system: "aarch64-linux".to_owned(),
            cache_url: "https://cache.example".to_owned(),
            cache_urls: vec!["https://cache.example".to_owned()],
            local_builds: BTreeMap::new(),
            route_hints: Vec::new(),
            max_jobs: Some(4),
            realise_max_jobs: Some(2),
            frozen_flake_attr: "/nix/store/src#edge-crossbow".to_owned(),
            toplevel_attr:
                "/nix/store/src#nixosConfigurations.edge-crossbow.config.system.build.toplevel"
                    .to_owned(),
        }
    }

    #[test]
    fn discovery_and_selection_follow_crossbow_suffix_convention() {
        let configs = parse_crossbow_configs(r#"["alpha-crossbow","beta-crossbow"]"#).unwrap();
        assert_eq!(
            select_crossbow_configs(&configs, None).unwrap(),
            vec!["alpha-crossbow", "beta-crossbow"]
        );
        assert_eq!(
            select_crossbow_configs(&configs, Some("alpha")).unwrap(),
            vec!["alpha-crossbow"]
        );
        assert_eq!(
            select_crossbow_configs(&configs, Some("beta-crossbow")).unwrap(),
            vec!["beta-crossbow"]
        );
        assert_eq!(crossbow_host_name("alpha-crossbow").unwrap(), "alpha");
        assert!(crossbow_host_name("alpha").is_err());
        assert!(crossbow_host_name("-crossbow").is_err());
        assert!(normalize_crossbow_config_name("").is_err());
        assert!(select_crossbow_configs(&configs, Some("missing")).is_err());
    }

    #[test]
    fn route_hints_resolve_against_frozen_flake_source() {
        let mut hints = BTreeMap::new();
        hints.insert(
            "cache-package:foo".to_owned(),
            RouteHintConfig {
                target: "packages.aarch64-linux.foo".to_owned(),
                on_miss: "fail".to_owned(),
                origin: Some("cache".to_owned()),
                skip_probe: false,
            },
        );
        let resolved = resolve_route_hints("/nix/store/src#edge-crossbow", &hints).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].installable,
            "/nix/store/src#packages.aarch64-linux.foo"
        );
        assert_eq!(resolved[0].on_miss, MissRoute::Fail);

        hints.insert(
            "bad".to_owned(),
            RouteHintConfig {
                target: "github:foo/bar#baz".to_owned(),
                on_miss: "build-local".to_owned(),
                origin: None,
                skip_probe: false,
            },
        );
        assert!(resolve_route_hints("/nix/store/src#edge-crossbow", &hints).is_err());
    }

    #[test]
    fn validate_closure_blocks_leaks_and_undeclared_compiles_but_allows_declared() {
        let hint = RouteHintSpec {
            label: "kernel".to_owned(),
            installable: "/nix/store/src#kernel".to_owned(),
            on_miss: MissRoute::Fail,
            origin: None,
            skip_probe: false,
        };
        let leak_closure = sample_closure(vec![sample_derivation(
            "/nix/store/a-kernel.drv",
            DerivationClass::BuildLocal,
            DerivationCost::Compile,
            Some("linux"),
            Some("kernel"),
        )]);
        let err = validate_cache_shaped_closure(
            "edge",
            &leak_closure,
            std::slice::from_ref(&hint),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("declared cache package(s)"));

        let compile_closure = sample_closure(vec![sample_derivation(
            "/nix/store/b-custom.drv",
            DerivationClass::BuildLocal,
            DerivationCost::Compile,
            Some("custom-agent-1"),
            None,
        )]);
        assert!(
            validate_cache_shaped_closure("edge", &compile_closure, &[], &BTreeMap::new()).is_err()
        );

        let mut allowed = BTreeMap::new();
        allowed.insert("custom-agent-*".to_owned(), "fast local build".to_owned());
        validate_cache_shaped_closure("edge", &compile_closure, &[], &allowed).unwrap();
    }

    #[test]
    fn plan_with_evaluation_drops_lease_before_planning() {
        let held = Cell::new(false);
        struct Guard<'a>(&'a Cell<bool>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let result: std::result::Result<&str, &str> = plan_with_evaluation(
            PlanTarget::Installable(".#toplevel"),
            || {
                held.set(true);
                Ok(Guard(&held))
            },
            |_| {
                assert!(held.get());
                Ok("resolved")
            },
            |inputs| {
                assert!(!held.get());
                Ok(inputs)
            },
        );
        assert_eq!(result.unwrap(), "resolved");
    }

    #[test]
    fn publish_and_verify_uploads_only_missing_and_rechecks_uploaded_subset() {
        struct RecordingVerifier {
            calls: RefCell<Vec<Vec<String>>>,
            responses: RefCell<Vec<Vec<String>>>,
        }
        impl Verifier for RecordingVerifier {
            fn verify_present(&self, paths: &[String]) -> Result<Vec<String>> {
                self.calls.borrow_mut().push(paths.to_vec());
                Ok(self.responses.borrow_mut().remove(0))
            }
        }
        struct RecordingPublisher {
            pushed: RefCell<Vec<Vec<String>>>,
        }
        impl PrerequisitePublisher for RecordingPublisher {
            fn push_missing(&self, missing: &[String]) -> Result<()> {
                self.pushed.borrow_mut().push(missing.to_vec());
                Ok(())
            }
        }

        let paths = vec!["/nix/store/aaa".to_owned(), "/nix/store/bbb".to_owned()];
        let verifier = RecordingVerifier {
            calls: RefCell::new(Vec::new()),
            responses: RefCell::new(vec![vec!["/nix/store/bbb".to_owned()], Vec::new()]),
        };
        let publisher = RecordingPublisher {
            pushed: RefCell::new(Vec::new()),
        };

        let uploaded = publish_and_verify_paths(&paths, &publisher, &verifier).unwrap();
        assert_eq!(uploaded, vec!["/nix/store/bbb".to_owned()]);
        assert_eq!(
            *publisher.pushed.borrow(),
            vec![vec!["/nix/store/bbb".to_owned()]]
        );
        assert_eq!(
            *verifier.calls.borrow(),
            vec![paths, vec!["/nix/store/bbb".to_owned()]]
        );
    }

    #[test]
    fn file_prepared_state_store_round_trips_and_fast_path_checks_cache() {
        let dir = TempDir::new().unwrap();
        let store = FilePreparedStateStore::new(dir.path());
        let roots = vec![LabeledRoot {
            label: "system-toplevel".to_owned(),
            path: "/nix/store/aaa-system".to_owned(),
            fingerprint: "sha256-abc".to_owned(),
        }];
        store
            .save_prepared_roots("edge", "/nix/store/src#edge-crossbow", &roots, None)
            .unwrap();

        struct AllPresent;
        impl Verifier for AllPresent {
            fn verify_present(&self, _paths: &[String]) -> Result<Vec<String>> {
                Ok(Vec::new())
            }
        }
        assert!(
            is_prepared_on_cache(&store, "edge", "/nix/store/src#edge-crossbow", &AllPresent)
                .unwrap()
        );
        assert!(
            !is_prepared_on_cache(&store, "edge", "/nix/store/new#edge-crossbow", &AllPresent)
                .unwrap()
        );
        assert_eq!(
            store
                .load_previous_prepared_roots("edge", "/nix/store/new#edge-crossbow")
                .unwrap(),
            Some(roots)
        );
    }

    #[test]
    fn prepare_host_closure_runs_pipeline_in_order() {
        struct MockHooks {
            events: RefCell<Vec<&'static str>>,
        }
        impl PrepareHooks for MockHooks {
            fn plan_closure(&self, _plan: &CrossbowHostPlan) -> Result<ClosurePlan> {
                self.events.borrow_mut().push("plan");
                Ok(sample_closure(Vec::new()))
            }
            fn on_closure_planned(&self, _plan: &CrossbowHostPlan, _closure: &ClosurePlan) {
                self.events.borrow_mut().push("planned");
            }
            fn realize_planned(
                &self,
                switch: &SwitchPlan<'_>,
                _closure: &ClosurePlan,
            ) -> Result<PreparedSwitch> {
                self.events.borrow_mut().push("realize");
                Ok(PreparedSwitch {
                    frozen_flake: switch.flake_attr.to_owned(),
                    toplevel_attr: switch.toplevel_attr.to_owned(),
                    toplevel: PathBuf::from("/nix/store/aaa-system"),
                    closure: vec!["/nix/store/aaa-system".to_owned()],
                    fingerprint: "sha256-test".to_owned(),
                })
            }
            fn audit_prepared(
                &self,
                _plan: &CrossbowHostPlan,
                _prepared: &PreparedSwitch,
            ) -> Result<()> {
                self.events.borrow_mut().push("audit");
                Ok(())
            }
            fn save_prepared_state(
                &self,
                _plan: &CrossbowHostPlan,
                root: &LabeledRoot,
            ) -> Result<()> {
                assert_eq!(root.label, "system-toplevel");
                self.events.borrow_mut().push("save");
                Ok(())
            }
        }
        struct NoopPub;
        impl PrerequisitePublisher for NoopPub {
            fn push_missing(&self, _missing: &[String]) -> Result<()> {
                Ok(())
            }
        }
        let hooks = MockHooks {
            events: RefCell::new(Vec::new()),
        };
        let prepared =
            prepare_host_closure(&sample_host_plan(), &hooks, &NoopPub, &crate::TrustPublish)
                .unwrap();
        assert_eq!(prepared.toplevel, PathBuf::from("/nix/store/aaa-system"));
        assert_eq!(
            *hooks.events.borrow(),
            vec!["plan", "planned", "realize", "audit", "save"]
        );
    }

    #[test]
    fn check_report_classifies_declared_ready_and_blocked() {
        let plan = sample_host_plan();
        let declared = build_check_report(plan.clone(), None);
        assert_eq!(declared.mode, "declared");
        assert_eq!(declared.status, "declared");
        assert!(declared.blocker.is_none());

        let ready = build_check_report(plan.clone(), Some(sample_closure(Vec::new())));
        assert_eq!(ready.mode, "exact");
        assert_eq!(ready.status, "ready");
        assert!(ready.blocker.is_none());

        let blocked_closure = sample_closure(vec![sample_derivation(
            "/nix/store/x-bad.drv",
            DerivationClass::Unhandled,
            DerivationCost::Compile,
            Some("bad"),
            None,
        )]);
        let blocked = build_check_report(plan, Some(blocked_closure));
        assert_eq!(blocked.mode, "exact");
        assert_eq!(blocked.status, "blocked");
        assert!(blocked.blocker.is_some());
    }
}
