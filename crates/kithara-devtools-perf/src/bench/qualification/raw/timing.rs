use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{BufRead, BufReader},
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{
    super::{
        super::{case::Case, result::AllocatorPolicy},
        model::{Artifact, Plan},
    },
    criterion::Series,
};

pub(super) struct Timing {
    pub(super) worker_pid: u64,
    pub(super) fixture_sha256: String,
    pub(super) metrics: BTreeMap<String, f64>,
    pub(super) total_action_ns: u64,
    pub(super) total_rendered_frames: u64,
}

struct Action {
    metrics: BTreeMap<String, f64>,
    bridge_ns: Vec<u64>,
    deadline: Option<bool>,
    elapsed_ns: u64,
    frames: u64,
}

impl Action {
    fn read(record: &Value, plan: &Plan) -> Result<Self> {
        let elapsed_ns = record["elapsed_ns"]
            .as_u64()
            .filter(|value| *value > 0)
            .context("timing action elapsed unavailable")?;
        health(&record["health"])?;
        let frames = report(&record["report"], plan)?;
        let metrics: BTreeMap<String, f64> =
            serde_json::from_value(record["report"]["metrics"].clone())?;
        ensure!(
            metrics
                .values()
                .all(|value| value.is_finite() && *value >= 0.0),
            "invalid primary action metric"
        );
        let bridge_ns: Vec<u64> =
            serde_json::from_value(record["report"]["render_call_duration_ns"].clone())?;
        let deadline = deadline(&record["render_deadline"], &bridge_ns, plan)?;
        let bridge_elapsed = bridge_ns.iter().try_fold(0_u64, |total, value| {
            total
                .checked_add(*value)
                .context("bridge duration sum overflow")
        })?;
        ensure!(
            bridge_elapsed <= elapsed_ns,
            "primary bridge observations exceed their actual action duration"
        );
        Ok(Self {
            metrics,
            bridge_ns,
            deadline,
            elapsed_ns,
            frames,
        })
    }
}

struct Batch {
    index: u64,
    requested: u64,
    first: u64,
    elapsed: u64,
    actions: Vec<Action>,
}

pub(super) fn read(
    path: &Artifact,
    plan: &Plan,
    policy: AllocatorPolicy,
    series: &Series,
) -> Result<Timing> {
    let mut active: Option<Batch> = None;
    let mut measured = VecDeque::new();
    let mut next_batch = 0_u64;
    let mut next_action = 0_u64;
    let mut worker = None;
    let mut fixture = None;
    let mut warmup_batches = 0_u64;
    let mut warmup_actions = 0_u64;
    let mut total_action_ns = 0_u64;
    let mut total_rendered_frames = 0_u64;
    for line in BufReader::new(File::open(&path.path)?).lines() {
        let record: Value = serde_json::from_str(&line?)?;
        let (pid, digest) = context(&record, plan, policy)?;
        ensure!(
            worker.is_none_or(|expected| expected == pid),
            "timing rows cross worker processes"
        );
        ensure!(
            fixture.as_ref().is_none_or(|expected| expected == &digest),
            "timing rows changed immutable fixture manifest"
        );
        worker = Some(pid);
        fixture = Some(digest);
        match record["kind"].as_str() {
            Some("batch_begin") => {
                ensure!(
                    active.is_none()
                        && record["batch_index"] == next_batch
                        && record["first_invocation"] == next_action
                        && record["phase"] == "criterion_unclassified",
                    "timing batch begin is reordered or ambiguous"
                );
                let requested = record["requested_iterations"]
                    .as_u64()
                    .filter(|value| *value > 0 && *value <= 9_007_199_254_740_992)
                    .context("invalid Criterion batch iteration count")?;
                active = Some(Batch {
                    index: next_batch,
                    requested,
                    first: next_action,
                    elapsed: 0,
                    actions: Vec::new(),
                });
            }
            Some("action") => {
                let batch = active
                    .as_mut()
                    .context("timing action has no active batch")?;
                ensure!(
                    record["batch_index"] == batch.index
                        && record["iteration_in_batch"].as_u64()
                            == Some(u64::try_from(batch.actions.len())?)
                        && record["invocation"] == next_action
                        && batch.actions.len() < usize::try_from(batch.requested)?,
                    "timing action iteration/index differs from requested batch"
                );
                let action = Action::read(&record, plan)?;
                batch.elapsed = batch
                    .elapsed
                    .checked_add(action.elapsed_ns)
                    .context("timing batch duration overflow")?;
                total_rendered_frames = total_rendered_frames
                    .checked_add(action.frames)
                    .context("total rendered frame count overflow")?;
                batch.actions.push(action);
                next_action += 1;
            }
            Some("batch") => {
                let batch = active
                    .take()
                    .context("timing batch has no matching begin")?;
                ensure!(
                    record["batch_index"] == batch.index
                        && record["first_invocation"] == batch.first
                        && record["requested_iterations"] == batch.requested
                        && record["completed_iterations"] == batch.requested
                        && u64::try_from(batch.actions.len())? == batch.requested
                        && record["returned_elapsed_ns"] == batch.elapsed
                        && record["phase"] == "criterion_unclassified",
                    "completed timing batch is incomplete or has a different measured duration"
                );
                total_action_ns = total_action_ns
                    .checked_add(batch.elapsed)
                    .context("total primary timing duration overflow")?;
                measured.push_back(batch);
                if measured.len() > series.samples.len() {
                    let calibration = measured.pop_front().context("timing calibration batch")?;
                    warmup_batches += 1;
                    warmup_actions += calibration.requested;
                }
                next_batch += 1;
            }
            _ => anyhow::bail!("unsupported primary timing record"),
        }
    }
    ensure!(
        active.is_none() && measured.len() == series.samples.len() && warmup_batches > 0,
        "timing sidecar has an incomplete measurement/warmup inventory"
    );
    for (batch, (iterations, elapsed)) in measured.iter().zip(&series.samples) {
        ensure!(
            serde_json::to_value(batch.requested)?.as_f64() == Some(*iterations)
                && serde_json::to_value(batch.elapsed)?.as_f64() == Some(*elapsed),
            "final timing batches differ from raw Criterion iteration/time samples"
        );
    }
    let metrics = summarize(
        measured,
        plan,
        series.samples.len(),
        warmup_batches,
        warmup_actions,
    )?;
    Ok(Timing {
        worker_pid: worker.context("timing worker unavailable")?,
        fixture_sha256: fixture.context("timing fixture unavailable")?,
        metrics,
        total_action_ns,
        total_rendered_frames,
    })
}

fn summarize(
    measured: VecDeque<Batch>,
    plan: &Plan,
    sample_count: usize,
    warmup_batches: u64,
    warmup_actions: u64,
) -> Result<BTreeMap<String, f64>> {
    let mut columns = BTreeMap::<String, Vec<f64>>::new();
    let mut bridge = Vec::new();
    let mut actions = 0_u64;
    let mut names = None;
    for batch in measured {
        for action in batch.actions {
            if plan.scope.clock == "paced_real_time" {
                ensure!(
                    action.deadline == Some(true),
                    "measured primary render upper bound did not establish deadline admission"
                );
            }
            let keys: Vec<_> = action.metrics.keys().cloned().collect();
            ensure!(
                names.as_ref().is_none_or(|previous| previous == &keys),
                "primary action metric inventory changed between measurements"
            );
            names = Some(keys);
            for (name, value) in action.metrics {
                columns.entry(name).or_default().push(value);
            }
            bridge.extend(action.bridge_ns);
            actions += 1;
        }
    }
    let mut metrics = BTreeMap::new();
    for (name, values) in columns {
        let value = if name.ends_with("_worst_ns") {
            values
                .iter()
                .copied()
                .reduce(f64::max)
                .context("empty primary worst metric")?
        } else {
            values.iter().sum::<f64>() / f64::from(u32::try_from(values.len())?)
        };
        metrics.insert(format!("timing_{name}"), value);
    }
    bridge.sort_unstable();
    let worst = *bridge
        .last()
        .context("primary render bridge observations unavailable")?;
    metrics.insert(
        "timing_render_bridge_worst_ns".to_owned(),
        serde_json::to_value(worst)?
            .as_f64()
            .context("bridge duration")?,
    );
    for (minimum, percent, name) in [
        (20, 95, "timing_render_bridge_p95_ns"),
        (100, 99, "timing_render_bridge_p99_ns"),
    ] {
        if bridge.len() >= minimum {
            metrics.insert(
                name.to_owned(),
                serde_json::to_value(bridge[(bridge.len() - 1) * percent / 100])?
                    .as_f64()
                    .context("bridge quantile")?,
            );
        }
    }
    for (name, value) in [
        ("timing_measured_batches", u64::try_from(sample_count)?),
        ("timing_measured_actions", actions),
        ("timing_warmup_batches", warmup_batches),
        ("timing_warmup_actions", warmup_actions),
    ] {
        metrics.insert(
            name.to_owned(),
            serde_json::to_value(value)?
                .as_f64()
                .context("timing count")?,
        );
    }
    Ok(metrics)
}

fn context(record: &Value, plan: &Plan, policy: AllocatorPolicy) -> Result<(u64, String)> {
    ensure!(
        record["schema_version"] == 1
            && record["identity"] == plan.cases[0].id
            && record["inner_backend"] == policy.inner_backend()
            && record["clock"] == plan.scope.clock,
        "primary timing identity/backend/clock mismatch"
    );
    let case: Case = serde_json::from_value(record["case"].clone())?;
    ensure!(
        case == plan.cases[0],
        "primary timing effective parameters/boundaries differ"
    );
    let digest = record["fixture_sha256"]
        .as_str()
        .context("primary fixture digest unavailable")?;
    ensure!(
        plan.fixtures
            .iter()
            .any(|artifact| artifact.sha256 == digest),
        "primary timing fixture was not frozen"
    );
    Ok((
        record["process_id"]
            .as_u64()
            .filter(|pid| *pid > 0)
            .context("primary worker PID unavailable")?,
        digest.to_owned(),
    ))
}

pub(super) fn health(health: &Value) -> Result<()> {
    ensure!(
        health["errors"] == 0
            && health["lost_observations"] == 0
            && health["underruns"] == 0
            && health["workers_completed"] == true
            && health["rt_snapshot_count"]
                .as_u64()
                .is_some_and(|count| count > 0),
        "owner health lacks complete error/underrun/release observations"
    );
    Ok(())
}

pub(super) fn report(report: &Value, plan: &Plan) -> Result<u64> {
    let frames = report["frames"]
        .as_u64()
        .filter(|value| *value > 0)
        .context("primary rendered frame count unavailable")?;
    ensure!(
        report["nonzero_samples"]
            .as_u64()
            .is_some_and(|samples| samples > 0)
            && report["peak"].as_f64().is_some_and(|peak| peak.is_finite()
                && peak > 0.0
                && peak <= 1.0 + f64::from(f32::EPSILON))
            && report["clock"] == plan.scope.clock
            && report["playback_worker_joined"] == true
            && report["runtime_joined"] == true
            && (plan.scope.clock != "paced_real_time" || report["nonblocking"] == true),
        "primary lifecycle/output/clock/release report failed"
    );
    ensure!(
        report["metrics"]["underruns"].as_f64() == Some(0.0),
        "actual lifecycle metrics retained an underrun"
    );
    Ok(frames)
}

pub(super) fn output_rate(plan: &Plan) -> Result<u64> {
    let rate = plan.cases[0]
        .parameters
        .get("sample_rate")
        .context("output sample rate missing")?
        .parse::<u64>()?;
    ensure!(rate > 0, "output sample rate must be positive");
    Ok(rate)
}

fn deadline(value: &Value, bridge: &[u64], plan: &Plan) -> Result<Option<bool>> {
    let rate = output_rate(plan)?;
    let frames = plan.cases[0]
        .parameters
        .get("block_frames")
        .context("output block size missing")?
        .parse::<u64>()?;
    ensure!(
        rate > 0 && frames > 0 && !bridge.is_empty(),
        "render geometry/observations unavailable"
    );
    let budget = frames
        .checked_mul(1_000_000_000)
        .context("render budget overflow")?
        / rate;
    ensure!(
        value["evidence"] == "inclusive_render_request_owner_graph_tick_upper_bound"
            && value["clock"] == plan.scope.clock
            && value["budget_ns"] == budget
            && value["samples"].as_u64() == Some(u64::try_from(bridge.len())?)
            && value["worst_ns"].as_u64() == bridge.iter().copied().max(),
        "render bridge bound does not match actual primary observations"
    );
    if plan.scope.clock == "paced_real_time" {
        let passed = bridge.iter().all(|sample| *sample <= budget);
        ensure!(
            value["required"] == true && value["passed"].as_bool() == Some(passed),
            "paced bridge bound summary contradicts actual observations"
        );
        Ok(Some(passed))
    } else {
        ensure!(
            value["required"] == false && value["passed"].is_null(),
            "offline throughput claimed real-time deadline acceptance"
        );
        Ok(None)
    }
}
