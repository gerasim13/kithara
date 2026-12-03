use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};

use super::{
    super::{
        super::result::AllocatorPolicy,
        inputs::HostPolicy,
        model::{
            Artifact, CaseSample, Execution, PROCESS_CPU_NS_PER_AUDIO_SECOND,
            PROCESS_CPU_NS_PER_FRAME, PROCESS_CPU_TOTAL_NS, Plan, Receipt,
        },
    },
    criterion, native, oracle, stages, timing,
};
use crate::bench::case::Case;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(in crate::bench::qualification) struct ProcessIdentity {
    pub(in crate::bench::qualification) pid: u64,
    pub(in crate::bench::qualification) start_abstime: u64,
}

pub(super) struct NativeReport {
    pub(super) identity: ProcessIdentity,
    pub(super) metrics: BTreeMap<String, f64>,
    pub(super) command: Vec<String>,
    pub(super) observer_pid: u32,
    pub(super) descendants: BTreeMap<u64, Descendant>,
    pub(super) child_wall_ns: u64,
}

pub(super) struct Descendant {
    pub(super) identity: ProcessIdentity,
    pub(super) last_sequence: u64,
    pub(super) samples: u64,
    pub(super) rss_peak_bytes: f64,
    pub(super) footprint_peak_bytes: f64,
}

pub(in crate::bench::qualification) struct Invocation {
    pub(in crate::bench::qualification) identity: ProcessIdentity,
    pub(in crate::bench::qualification) os_sha256: String,
    pub(in crate::bench::qualification) timing_samples: Vec<Artifact>,
    pub(in crate::bench::qualification) cases: Vec<CaseSample>,
    pub(in crate::bench::qualification) executable: Artifact,
}

pub(in crate::bench::qualification) fn revalidate(
    plan: &Plan,
    receipt: &Receipt,
) -> Result<Invocation> {
    ensure!(
        receipt.successful && receipt.error.is_none(),
        "allocator invocation failed; a retry cannot replace it"
    );
    receipt.executable.verify()?;
    let raw = read(plan, receipt.allocator, &receipt.artifacts)?;
    ensure!(
        raw.executable == receipt.executable,
        "retained execution binary differs from receipt"
    );
    let normalized: Vec<CaseSample> = serde_json::from_slice(&serde_json::to_vec(&raw.cases)?)?;
    ensure!(
        normalized == receipt.cases,
        "normalized allocator metrics, observations or evidence differ from retained raw invocation"
    );
    Ok(raw)
}

pub(in crate::bench::qualification) fn read(
    plan: &Plan,
    policy: AllocatorPolicy,
    artifacts: &[Artifact],
) -> Result<Invocation> {
    ensure!(
        plan.scope.surface == "engine" && plan.cases.len() == 1,
        "raw benchmark observations establish one declared engine case only"
    );
    let mut paths = BTreeSet::new();
    for artifact in artifacts {
        ensure!(
            paths.insert(&artifact.path),
            "duplicate raw invocation artifact"
        );
        artifact.verify()?;
    }
    let os = required(artifacts, "os.jsonl")?;
    let native = native::read(&os.path, &HostPolicy::load(plan)?, plan.sample_interval_ms)?;
    let namespace = os
        .path
        .parent()
        .and_then(Path::parent)
        .context("invocation namespace")?
        .canonicalize()?;
    let timing_root = namespace.join("timing");
    let timing_execution = stages::execution(artifacts, &timing_root, "primary_timing")?;
    let (program, arguments) = native
        .command
        .split_first()
        .context("native command unavailable")?;
    ensure!(
        Path::new(program) == timing_execution.executable.path.as_path()
            && arguments == plan.criterion_arguments().as_slice(),
        "observed native command differs from the frozen Criterion invocation"
    );
    ensure!(
        timing_execution.launcher_pid == native.observer_pid,
        "timing launcher differs from actual native observer"
    );
    let timing_samples: Vec<_> = artifacts
        .iter()
        .filter(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "sample.json")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "qualified")
        })
        .cloned()
        .collect();
    for sample in &timing_samples {
        require_namespace(sample, &timing_root)?;
        let identity = sample
            .path
            .parent()
            .context("timing sample directory")?
            .join("benchmark.json");
        require_namespace(
            artifacts
                .iter()
                .find(|artifact| artifact.path == identity)
                .context("missing timing identity")?,
            &timing_root,
        )?;
    }
    let mut series = criterion::series(artifacts, plan.sample_size)?;
    ensure!(
        series.len() == 1,
        "primary Criterion inventory contains extra cases"
    );
    let series = series
        .remove(&plan.cases[0].id)
        .context("primary Criterion case samples unavailable")?;
    ensure!(
        series.samples.len() == plan.sample_size,
        "primary sample inventory differs"
    );
    let timing_path = required_in(artifacts, &timing_root, "observations.jsonl")?;
    let observed = timing::read(timing_path, plan, policy, &series)?;
    ensure!(
        observed.total_action_ns <= native.child_wall_ns,
        "timing actions exceed the actual observed benchmark lifetime"
    );
    ensure!(
        observed.worker_pid != native.identity.pid
            && observed.worker_pid != u64::from(native.observer_pid),
        "timing action was attributed to the controller/observer instead of its owned worker"
    );
    let (identity, worker_metrics) = native::worker(&native, observed.worker_pid)?;
    let allocation = stages::native(
        plan,
        policy,
        artifacts,
        &namespace.join("allocation"),
        false,
    )?;
    let oracle = stages::native(plan, policy, artifacts, &namespace.join("oracle"), true)?;
    stage_bindings(
        plan,
        policy,
        &timing_execution,
        &observed,
        &allocation,
        &oracle,
    )?;
    let mut evidence = oracle::check(
        &oracle,
        plan,
        policy,
        &observed.fixture_sha256,
        artifacts,
        &namespace.join("oracle"),
    )?;
    evidence.extend(allocation.evidence);
    evidence.extend(oracle.evidence);
    evidence.push(timing_path.clone());
    evidence.extend(timing_samples.iter().cloned());
    let cpu_metrics = cpu_per_output(&native, observed.total_rendered_frames, plan)?;
    let mut metrics = observed.metrics;
    metrics.insert("criterion_mean_ns".to_owned(), series.mean_ns);
    for (name, value) in native
        .metrics
        .into_iter()
        .chain(worker_metrics)
        .chain(cpu_metrics)
    {
        ensure!(
            metrics.insert(name, value).is_none(),
            "execution owner metric collision"
        );
    }
    Ok(Invocation {
        identity,
        os_sha256: os.sha256.clone(),
        timing_samples,
        cases: vec![CaseSample {
            case: plan.cases[0].clone(),
            metrics,
            evidence,
        }],
        executable: timing_execution.executable,
    })
}

fn cpu_per_output(
    native: &NativeReport,
    frames: u64,
    plan: &Plan,
) -> Result<BTreeMap<String, f64>> {
    let frames = serde_json::to_value(frames)?
        .as_f64()
        .filter(|value| *value > 0.0)
        .context("whole-process CPU needs complete rendered work observations")?;
    let rate = serde_json::to_value(timing::output_rate(plan)?)?
        .as_f64()
        .context("output sample rate metric unavailable")?;
    let cpu = native
        .metrics
        .get(PROCESS_CPU_TOTAL_NS)
        .context("whole-process CPU total unavailable")?;
    let per_frame = cpu / frames;
    Ok(BTreeMap::from([
        (PROCESS_CPU_NS_PER_FRAME.to_owned(), per_frame),
        (PROCESS_CPU_NS_PER_AUDIO_SECOND.to_owned(), per_frame * rate),
        ("benchmark_rendered_frames".to_owned(), frames),
        ("benchmark_rendered_audio_seconds".to_owned(), frames / rate),
    ]))
}

fn stage_bindings(
    plan: &Plan,
    policy: AllocatorPolicy,
    timing_execution: &Execution,
    observed: &timing::Timing,
    allocation: &stages::NativeStage,
    oracle: &stages::NativeStage,
) -> Result<()> {
    let mut launchers = BTreeSet::new();
    for execution in [timing_execution, &allocation.execution, &oracle.execution] {
        ensure!(
            execution.executable == timing_execution.executable
                && launchers.insert(execution.launcher_pid),
            "timing/allocation/oracle reused a launcher or changed binary"
        );
    }
    let mut workers = BTreeSet::from([observed.worker_pid]);
    for (stage, diagnostic) in [(allocation, false), (oracle, true)] {
        ensure!(
            stage
                .owner
                .other
                .get("fixture_sha256")
                .and_then(serde_json::Value::as_str)
                == Some(observed.fixture_sha256.as_str()),
            "native diagnostic fixture differs from primary timing"
        );
        let primary: Case = serde_json::from_value(stage.audio["primary_case"].clone())?;
        ensure!(
            primary == plan.cases[0]
                && stage.audio["case"] == primary.id
                && stage.audio["fixture_sha256"] == observed.fixture_sha256
                && stage.audio["inner_backend"] == policy.inner_backend()
                && stage.audio["clock"] == plan.scope.clock
                && stage.audio["diagnostic"] == diagnostic
                && stage.audio["errors"] == 0
                && stage.audio["underruns"] == 0
                && stage.audio["lost_observations"] == 0,
            "native audio evidence disagrees with its primary case/fixture/clock/backend"
        );
        let pid = stage
            .owner
            .other
            .get("process_id")
            .and_then(serde_json::Value::as_u64)
            .context("native worker PID unavailable")?;
        ensure!(
            workers.insert(pid) && pid != u64::from(stage.execution.launcher_pid),
            "primary/oracle did not execute in independent native workers"
        );
    }
    ensure!(
        allocation.audio["role"] == "allocation_owner_unavailable_audio"
            && allocation.audio["passed"] == false
            && allocation.audio["diagnostic"] == false
            && allocation.audio["diagnostic_pcm"].is_null()
            && allocation.audio["native_trace"].is_null(),
        "primary allocation was contaminated with PCM/oracle collection"
    );
    Ok(())
}

pub(super) fn require_namespace(artifact: &Artifact, namespace: &Path) -> Result<()> {
    ensure!(
        artifact
            .path
            .canonicalize()?
            .starts_with(namespace.canonicalize()?),
        "raw artifact is outside its observed invocation namespace"
    );
    Ok(())
}

fn required<'a>(artifacts: &'a [Artifact], name: &str) -> Result<&'a Artifact> {
    let mut found = artifacts
        .iter()
        .filter(|artifact| artifact.path.file_name().is_some_and(|file| file == name));
    let artifact = found
        .next()
        .with_context(|| format!("raw invocation has no {name}"))?;
    ensure!(found.next().is_none(), "duplicate raw {name} artifact");
    Ok(artifact)
}

pub(super) fn required_in<'a>(
    artifacts: &'a [Artifact],
    namespace: &Path,
    name: &str,
) -> Result<&'a Artifact> {
    let expected = namespace
        .join(name)
        .canonicalize()
        .with_context(|| format!("required stage artifact {}", namespace.join(name).display()))?;
    let mut found = None;
    for artifact in artifacts
        .iter()
        .filter(|artifact| artifact.path.file_name().is_some_and(|file| file == name))
    {
        if artifact.path.canonicalize()? == expected {
            ensure!(found.is_none(), "duplicate retained stage artifact");
            found = Some(artifact);
        }
    }
    found.context("required stage artifact absent from inventory")
}
