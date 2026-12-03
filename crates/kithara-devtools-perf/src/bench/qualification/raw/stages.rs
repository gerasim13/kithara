use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;

use super::{
    super::{
        super::{
            case::Case,
            result::{AllocatorPolicy, Observation, read_allocation, read_observations},
        },
        model::{Artifact, Execution, Plan},
    },
    require_namespace, required_in, timing,
};

pub(super) struct NativeStage {
    pub(super) execution: Execution,
    pub(super) owner: Observation,
    pub(super) qualification: Workload,
    pub(super) audio: Value,
    pub(super) evidence: Vec<Artifact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Workload {
    pub(super) frames: u64,
    pub(super) clock: String,
    pub(super) nonblocking: bool,
    pub(super) workers_completed: bool,
    pub(super) metrics: BTreeMap<String, f64>,
    pub(super) audio_evidence: Artifact,
}

pub(super) fn execution(artifacts: &[Artifact], namespace: &Path, role: &str) -> Result<Execution> {
    let artifact = required_in(artifacts, namespace, "execution.json")?;
    let execution: Execution = serde_json::from_slice(&fs::read(&artifact.path)?)?;
    ensure!(
        execution.schema_version == 1
            && execution.role == role
            && execution.launcher_pid > 0
            && execution.namespace.is_absolute()
            && execution.namespace.canonicalize()? == namespace.canonicalize()?,
        "execution role/namespace/PID differs from its retained stage"
    );
    execution.executable.verify()?;
    Ok(execution)
}

pub(super) fn native(
    plan: &Plan,
    policy: AllocatorPolicy,
    artifacts: &[Artifact],
    namespace: &Path,
    oracle: bool,
) -> Result<NativeStage> {
    let role = if oracle {
        "independent_audio_oracle"
    } else {
        "primary_allocation"
    };
    let execution = execution(artifacts, namespace, role)?;
    let allocation_path = required_in(artifacts, namespace, "allocation.json")?;
    let observations_path = required_in(artifacts, namespace, "observations.jsonl")?;
    let allocation = read_allocation(&allocation_path.path)?;
    ensure!(
        allocation.ids() == plan.cases.iter().map(|case| case.id.clone()).collect(),
        "native case inventory differs from primary declaration"
    );
    tracking(allocation_path, namespace, artifacts)?;
    let mut observations = read_observations(&observations_path.path, policy)?;
    let target = match policy {
        AllocatorPolicy::System => &plan.system_target,
        AllocatorPolicy::Mimalloc => &plan.mimalloc_target,
        _ => anyhow::bail!("native qualification needs an ordinary allocator"),
    };
    let _canonical = allocation.canonical(target, &plan.scope.features, policy, &observations)?;
    let owner = observations
        .remove(&plan.cases[0].id)
        .context("native owner observation unavailable")?;
    ensure!(
        observations.is_empty(),
        "native observation inventory contains extra cases"
    );
    let case: Case = serde_json::from_value(
        owner
            .other
            .get("case")
            .context("native effective case unavailable")?
            .clone(),
    )?;
    ensure!(
        case == plan.cases[0]
            && owner.other.get("diagnostic").and_then(Value::as_bool) == Some(oracle),
        "native effective case or diagnostic role differs"
    );
    let actual = PathBuf::from(
        owner
            .other
            .get("observation_namespace")
            .and_then(Value::as_str)
            .context("native observation namespace unavailable")?,
    );
    ensure!(
        actual.is_absolute() && actual.canonicalize()? == namespace.canonicalize()?,
        "native worker wrote a different observation namespace"
    );
    ensure!(
        owner
            .other
            .get("process_id")
            .and_then(Value::as_u64)
            .is_some_and(|pid| pid > 0)
            && owner
                .other
                .get("process_started")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty()),
        "native worker launch identity unavailable"
    );
    timing::health(
        owner
            .other
            .get("health")
            .context("native owner health unavailable")?,
    )?;
    let report = owner
        .other
        .get("lifecycle")
        .context("native lifecycle unavailable")?;
    timing::report(report, plan)?;
    let qualification: Workload = serde_json::from_value(
        owner
            .other
            .get("qualification")
            .context("native qualification observations unavailable")?
            .clone(),
    )?;
    let metrics: BTreeMap<String, f64> = serde_json::from_value(report["metrics"].clone())?;
    ensure!(
        metrics
            .values()
            .all(|value| value.is_finite() && *value >= 0.0),
        "invalid native lifecycle metrics"
    );
    ensure!(
        qualification.frames
            == report["frames"]
                .as_u64()
                .context("native frames unavailable")?
            && qualification.clock == plan.scope.clock
            && qualification.nonblocking
                == report["nonblocking"]
                    .as_bool()
                    .context("native render policy unavailable")?
            && qualification.workers_completed
            && qualification.metrics == metrics,
        "native qualification projection contradicts actual lifecycle"
    );
    require_namespace(&qualification.audio_evidence, namespace)?;
    ensure!(
        artifacts.contains(&qualification.audio_evidence),
        "native audio result is outside retained artifact inventory"
    );
    let audio: Value = serde_json::from_slice(&fs::read(&qualification.audio_evidence.path)?)?;
    let evidence = vec![
        allocation_path.clone(),
        observations_path.clone(),
        qualification.audio_evidence.clone(),
    ];
    Ok(NativeStage {
        execution,
        owner,
        qualification,
        audio,
        evidence,
    })
}

fn tracking(report: &Artifact, namespace: &Path, artifacts: &[Artifact]) -> Result<()> {
    let report: Value = serde_json::from_slice(&fs::read(&report.path)?)?;
    for entry in report["entries"]
        .as_array()
        .context("native allocation entries unavailable")?
    {
        let tracker = &entry["results"]["alloc_tracker"];
        let paths = tracker["raw_artifacts"]
            .as_array()
            .context("native tracker raw references unavailable")?;
        ensure!(
            paths.len() == 1,
            "one native case must retain its single generated allocation probe"
        );
        let reference = Path::new(
            paths[0]
                .as_str()
                .context("native tracker path unavailable")?,
        );
        ensure!(
            !reference.is_absolute()
                && reference
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "native tracker path must be a retained relative artifact"
        );
        let mut found = None;
        for artifact in artifacts
            .iter()
            .filter(|artifact| artifact.path.ends_with(reference))
        {
            if artifact
                .path
                .canonicalize()?
                .starts_with(namespace.canonicalize()?)
            {
                ensure!(found.is_none(), "duplicate native tracker raw probe");
                found = Some(artifact);
            }
        }
        let artifact = found.context("native tracker raw probe was not retained")?;
        let raw: Value = serde_json::from_slice(&fs::read(&artifact.path)?)?;
        ensure!(
            raw["identity"] == entry["identity"]
                && raw["allocation_count"] == tracker["metrics"]["Allocations"]["value"]
                && raw["allocated_bytes"] == tracker["metrics"]["Allocated bytes"]["value"],
            "native allocation summary contradicts its actual probe artifact"
        );
    }
    Ok(())
}
