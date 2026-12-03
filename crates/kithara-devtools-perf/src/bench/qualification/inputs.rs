use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    super::result::AllocatorPolicy,
    model::{Artifact, Plan, Receipt},
    raw::{self, ProcessIdentity},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pilot {
    pub(super) schema_version: u32,
    pub(super) plan: Artifact,
    pub(super) invocations: Vec<Receipt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HostPolicy {
    schema_version: u32,
    power_source: String,
    thermal_state: String,
    max_competing_cpu_percent: f64,
}

impl HostPolicy {
    pub(super) fn load(plan: &Plan) -> Result<Self> {
        let policy: Self = serde_json::from_slice(&fs::read(&plan.host_policy.path)?)
            .context("parse frozen host policy")?;
        ensure!(
            policy.schema_version == 1
                && policy.power_source == "ac"
                && policy.thermal_state == "nominal"
                && policy.max_competing_cpu_percent.is_finite()
                && (0.0..=100.0).contains(&policy.max_competing_cpu_percent),
            "unsupported or unbounded qualification host policy"
        );
        Ok(policy)
    }

    pub(super) fn check(
        &self,
        record: &serde_json::Value,
        observer: u32,
        child: u32,
    ) -> Result<bool> {
        ensure!(
            record["observer_pid"].as_u64() == Some(u64::from(observer)),
            "host observer differs from native process header"
        );
        let observed_child = match record
            .get("child_pid")
            .context("host child identity is missing")?
        {
            serde_json::Value::Null => None,
            value => Some(u32::try_from(
                value.as_u64().context("invalid host child identity")?,
            )?),
        };
        ensure!(
            observed_child.is_none_or(|pid| pid == child),
            "host snapshot excludes a different measured child"
        );
        let snapshots: Vec<HostArtifact> = serde_json::from_value(
            record
                .get("artifacts")
                .context("host observation has no raw evidence")?
                .clone(),
        )?;
        ensure!(
            snapshots.len() == 3,
            "host observation needs exactly power, thermal and process roles"
        );
        let mut roles = BTreeMap::new();
        let mut paths = BTreeSet::new();
        for snapshot in snapshots {
            ensure!(
                paths.insert(snapshot.artifact.path.clone()),
                "duplicate raw host snapshot"
            );
            snapshot.artifact.verify()?;
            ensure!(
                roles.insert(snapshot.role, snapshot.artifact).is_none(),
                "duplicate raw host artifact role"
            );
        }
        let power = fs::read_to_string(
            &roles
                .get(&HostRole::Power)
                .context("missing raw power role")?
                .path,
        )?;
        let thermal: Thermal = serde_json::from_slice(&fs::read(
            &roles
                .get(&HostRole::Thermal)
                .context("missing raw thermal role")?
                .path,
        )?)?;
        ensure!(
            thermal.source == "NSProcessInfo.thermalState",
            "unsupported raw thermal observation source"
        );
        let processes = fs::read_to_string(
            &roles
                .get(&HostRole::Processes)
                .context("missing raw process role")?
                .path,
        )?;
        let derived = crate::host::snapshot_values(
            &power,
            thermal.value,
            &processes,
            observer,
            observed_child,
        )?;
        let derived: serde_json::Value = serde_json::from_slice(&serde_json::to_vec(&derived)?)?;
        ensure!(
            derived["thermal_state"] == thermal.state,
            "raw thermal state contradicts its native numeric value"
        );
        for field in [
            "power_source",
            "thermal_state",
            "competing_cpu_percent",
            "competing_cpu_scope",
            "observer_pid",
            "child_pid",
            "child_present",
        ] {
            ensure!(
                record.get(field) == derived.get(field),
                "host summary {field} contradicts raw snapshots"
            );
        }
        ensure!(
            derived["power_source"] == self.power_source
                && derived["thermal_state"] == self.thermal_state
                && derived["competing_cpu_percent"]
                    .as_f64()
                    .is_some_and(|value| value <= self.max_competing_cpu_percent),
            "host power, thermal or concurrent-load policy was violated"
        );
        derived["child_present"]
            .as_bool()
            .context("derived child presence unavailable")
    }
}

#[derive(Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum HostRole {
    Power,
    Thermal,
    Processes,
}

#[derive(Deserialize)]
struct HostArtifact {
    role: HostRole,
    #[serde(flatten)]
    artifact: Artifact,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Thermal {
    source: String,
    value: i64,
    state: String,
}

pub(super) struct ValidatedPilot {
    pub(super) identities: BTreeSet<ProcessIdentity>,
    pub(super) os_digests: BTreeSet<String>,
    pub(super) timing_paths: BTreeSet<PathBuf>,
    pub(super) timing_digests: BTreeSet<String>,
}

pub(super) fn validate(plan: &Plan) -> Result<()> {
    validated_pilot(plan).map(|_| ())
}

pub(super) fn validated_pilot(plan: &Plan) -> Result<ValidatedPilot> {
    plan.verify_pilot_inputs()?;
    let artifact = plan.pilot.as_ref().context("missing System pilot")?;
    artifact.verify()?;
    let pilot: Pilot = serde_json::from_slice(&fs::read(&artifact.path)?)
        .context("parse System pilot receipts")?;
    ensure!(pilot.schema_version == 1, "unsupported System pilot format");
    pilot.plan.verify()?;
    let original: Plan = serde_json::from_slice(&fs::read(&pilot.plan.path)?)
        .context("parse original frozen System pilot plan")?;
    original.validate_pilot()?;
    original.verify_pilot_inputs()?;
    ensure!(
        original.pilot.is_none(),
        "System pilot plan must not inherit another pilot"
    );
    ensure!(
        original.experiment_fingerprint()? == plan.experiment_fingerprint()?,
        "paired experiment changes frozen System pilot source/build/fixture/clock/window factors"
    );
    ensure!(
        pilot.invocations.len() == original.pilot_runs,
        "System pilot invocation inventory differs from requested count"
    );
    let mut identities = BTreeSet::new();
    let mut os_digests = BTreeSet::new();
    let mut timing_paths = BTreeSet::new();
    let mut timing_digests = BTreeSet::new();
    let mut executable = None;
    let mut costs = BTreeMap::<String, Vec<f64>>::new();
    for (ordinal, receipt) in pilot.invocations.iter().enumerate() {
        ensure!(
            receipt.ordinal == ordinal
                && receipt.pair == ordinal
                && receipt.allocator == AllocatorPolicy::System
                && receipt.source_commit == original.source_commit
                && receipt.scope == original.scope
                && receipt.plan_sha256 == pilot.plan.sha256,
            "pilot source/scope/order/plan differs or contains a non-System invocation"
        );
        let invocation = raw::revalidate(&original, receipt)?;
        ensure!(
            identities.insert(invocation.identity) && os_digests.insert(invocation.os_sha256),
            "System pilot replays a native process invocation"
        );
        for sample in invocation.timing_samples {
            ensure!(
                timing_paths.insert(sample.path.canonicalize()?)
                    && timing_digests.insert(sample.sha256),
                "System pilot replays timing samples from another invocation"
            );
        }
        if let Some(previous) = executable {
            ensure!(
                previous == &receipt.executable.sha256,
                "System pilot executable changed between processes"
            );
        }
        executable = Some(&receipt.executable.sha256);
        for sample in invocation.cases {
            let value = sample
                .metrics
                .get(&plan.primary_metric)
                .context("pilot primary metric is missing")?;
            ensure!(value.is_finite() && *value > 0.0, "pilot cost is invalid");
            costs.entry(sample.case.id).or_default().push(*value);
        }
    }
    for values in costs.values() {
        let count = f64::from(u32::try_from(values.len())?);
        let mean = values.iter().sum::<f64>() / count;
        let variance = values
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / (count - 1.0);
        let measured_noise = 100.0 * variance.sqrt() / mean;
        ensure!(
            measured_noise.is_finite() && plan.noise_floor_percent >= measured_noise,
            "declared noise floor understates the retained System pilot"
        );
    }
    Ok(ValidatedPilot {
        identities,
        os_digests,
        timing_paths,
        timing_digests,
    })
}
