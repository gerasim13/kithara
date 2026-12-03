use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::{
    super::{command::sha256, result::AllocatorPolicy},
    inputs,
    model::{CaseSample, Plan, Receipt, Scope},
    raw,
};

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verdict {
    Candidate,
    SystemRetained,
    Inconclusive,
}

#[derive(Debug, Serialize)]
pub(super) struct Interval {
    pub(super) lower_percent: f64,
    pub(super) upper_percent: f64,
}

#[derive(Debug, Serialize)]
pub(super) struct CaseDecision {
    pub(super) identity: String,
    pub(super) verdict: Verdict,
    pub(super) independent_pairs: usize,
    pub(super) intervals: BTreeMap<String, Interval>,
}

#[derive(Debug, Serialize)]
pub(super) struct Decision {
    schema_version: u32,
    run_id: String,
    source_commit: String,
    plan_sha256: String,
    scope: Scope,
    confidence_method: String,
    candidate_qualified_for_declared_cases: bool,
    complete_surface_qualification: bool,
    shipping_default_changed: bool,
    pub(super) cases: Vec<CaseDecision>,
}

pub(super) fn read(directory: &Path) -> Result<Decision> {
    let raw = fs::read(directory.join("plan.json")).context("read retained allocator plan")?;
    let plan: Plan = serde_json::from_slice(&raw).context("parse retained allocator plan")?;
    plan.validate()?;
    let mut receipts = Vec::new();
    for entry in fs::read_dir(directory.join("receipts")).context("read allocator invocations")? {
        let entry = entry?;
        ensure!(
            entry.file_type()?.is_file(),
            "allocator receipt directory contains a non-file"
        );
        receipts.push(
            serde_json::from_slice::<Receipt>(&fs::read(entry.path())?)
                .context("parse allocator receipt")?,
        );
    }
    receipts.sort_by_key(|receipt| receipt.ordinal);
    decide(&plan, &sha256(&raw), &receipts)
}

pub(super) fn decide(plan: &Plan, digest: &str, receipts: &[Receipt]) -> Result<Decision> {
    plan.validate()?;
    ensure!(
        plan.scope.surface == "engine",
        "Criterion benchmark receipts cannot establish ordinary desktop or Swift qualification"
    );
    let pilot = inputs::validated_pilot(plan)?;
    let mut identities = pilot.identities;
    let mut os_digests = pilot.os_digests;
    let mut timing_paths = pilot.timing_paths;
    let mut timing_digests = pilot.timing_digests;
    ensure!(
        receipts.len() == plan.pair_order.len() * 2,
        "allocator invocation inventory is incomplete or contains retries"
    );
    let mut binaries = BTreeMap::new();
    let mut reconstructed = Vec::with_capacity(receipts.len());
    let expected_cases: BTreeMap<_, _> = plan
        .cases
        .iter()
        .map(|case| (case.id.as_str(), case))
        .collect();
    for (ordinal, receipt) in receipts.iter().enumerate() {
        ensure!(
            receipt.ordinal == ordinal
                && receipt.pair == ordinal / 2
                && receipt.allocator == plan.pair_order[ordinal / 2][ordinal % 2],
            "allocator invocation order, identity or repetition differs from frozen plan"
        );
        ensure!(
            receipt.source_commit == plan.source_commit
                && receipt.plan_sha256 == digest
                && receipt.scope == plan.scope,
            "allocator invocation source, scope or declaration changed"
        );
        ensure!(
            receipt.successful && receipt.error.is_none(),
            "allocator invocation failed; a retry cannot replace it"
        );
        let invocation = raw::revalidate(plan, receipt)?;
        ensure!(
            identities.insert(invocation.identity) && os_digests.insert(invocation.os_sha256),
            "allocator repetition replays a retained native process invocation"
        );
        for sample in invocation.timing_samples {
            ensure!(
                timing_paths.insert(sample.path.canonicalize()?)
                    && timing_digests.insert(sample.sha256),
                "allocator repetition replays timing samples from another invocation"
            );
        }
        reconstructed.push(invocation.cases);
        let backend = receipt.allocator.as_str();
        if let Some(previous) = binaries.insert(backend, &receipt.executable.sha256) {
            ensure!(
                previous == &receipt.executable.sha256,
                "allocator executable changed between repetitions"
            );
        }
        ensure!(
            !receipt.artifacts.is_empty(),
            "allocator invocation has no retained raw artifacts"
        );
        for artifact in &receipt.artifacts {
            artifact.verify()?;
        }
        ensure!(
            receipt.cases.len() == expected_cases.len(),
            "allocator case inventory differs from declaration"
        );
        let mut seen = BTreeSet::new();
        for sample in &receipt.cases {
            ensure!(
                seen.insert(&sample.case.id),
                "duplicate allocator case sample"
            );
            ensure!(
                expected_cases.get(sample.case.id.as_str()) == Some(&&sample.case),
                "allocator case parameters or boundaries changed"
            );
            ensure!(
                !sample.evidence.is_empty(),
                "allocator case has no audio/phase evidence"
            );
            for artifact in &sample.evidence {
                artifact.verify()?;
            }
            for name in
                std::iter::once(&plan.primary_metric).chain(plan.non_regression_percent.keys())
            {
                ensure!(
                    sample
                        .metrics
                        .get(name)
                        .is_some_and(|value| value.is_finite() && *value > 0.0),
                    "allocator case {:?} has missing or invalid metric {name}",
                    sample.case.id
                );
            }
        }
    }
    ensure!(
        binaries.get("system") != binaries.get("mimalloc"),
        "allocator arms used the same executable"
    );
    let mut cases = Vec::new();
    for case in &plan.cases {
        let mut paired = BTreeMap::<String, Vec<(f64, f64)>>::new();
        for (pair, metadata) in reconstructed
            .as_chunks::<2>()
            .0
            .iter()
            .zip(receipts.as_chunks::<2>().0)
        {
            let (system, mimalloc) = if metadata[0].allocator == AllocatorPolicy::System {
                (&pair[0], &pair[1])
            } else {
                (&pair[1], &pair[0])
            };
            let sample = |cases: &[CaseSample], name: &str| -> Result<f64> {
                cases
                    .iter()
                    .find(|sample| sample.case.id == case.id)
                    .and_then(|sample| sample.metrics.get(name).copied())
                    .context("missing paired metric")
            };
            for name in
                std::iter::once(&plan.primary_metric).chain(plan.non_regression_percent.keys())
            {
                paired
                    .entry(name.clone())
                    .or_default()
                    .push((sample(system, name)?, sample(mimalloc, name)?));
            }
        }
        cases.push(compare(plan, &case.id, &paired)?);
    }
    let candidate_qualified_for_declared_cases =
        cases.iter().all(|case| case.verdict == Verdict::Candidate);
    Ok(Decision {
        schema_version: 1,
        run_id: plan.run_id.clone(),
        source_commit: plan.source_commit.clone(),
        plan_sha256: digest.to_owned(),
        scope: plan.scope.clone(),
        confidence_method: plan.confidence_method.clone(),
        candidate_qualified_for_declared_cases,
        complete_surface_qualification: false,
        shipping_default_changed: false,
        cases,
    })
}

pub(super) fn compare(
    plan: &Plan,
    identity: &str,
    paired: &BTreeMap<String, Vec<(f64, f64)>>,
) -> Result<CaseDecision> {
    let count = paired
        .get(&plan.primary_metric)
        .context("missing primary paired metric")?
        .len();
    let mut intervals = BTreeMap::new();
    for name in std::iter::once(&plan.primary_metric).chain(plan.non_regression_percent.keys()) {
        let pairs = paired.get(name).context("missing guard paired metric")?;
        ensure!(
            pairs.len() == count,
            "metric independent-pair counts differ"
        );
        intervals.insert(name.clone(), interval(pairs)?);
    }
    let primary = intervals
        .get(&plan.primary_metric)
        .context("missing primary interval")?;
    let regressed = primary.lower_percent > 0.0
        || plan
            .non_regression_percent
            .iter()
            .any(|(name, bound)| intervals[name].lower_percent > *bound);
    let improved = primary.upper_percent < -plan.minimum_useful_gain_percent
        && plan
            .non_regression_percent
            .iter()
            .all(|(name, bound)| intervals[name].upper_percent <= *bound);
    let verdict = if count < plan.minimum_pairs {
        Verdict::Inconclusive
    } else if regressed {
        Verdict::SystemRetained
    } else if improved {
        Verdict::Candidate
    } else {
        Verdict::Inconclusive
    };
    Ok(CaseDecision {
        identity: identity.to_owned(),
        verdict,
        independent_pairs: count,
        intervals,
    })
}

fn interval(pairs: &[(f64, f64)]) -> Result<Interval> {
    /// Rounded upward; df=30 remains conservative for every larger sample.
    const CRITICAL: [f64; 30] = [
        12.707, 4.303, 3.183, 2.777, 2.571, 2.447, 2.365, 2.307, 2.263, 2.229, 2.201, 2.179, 2.161,
        2.145, 2.132, 2.120, 2.110, 2.101, 2.094, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056,
        2.052, 2.049, 2.046, 2.043,
    ];
    ensure!(
        pairs.len() >= 2,
        "paired confidence interval needs independent pairs"
    );
    let mut ratios = Vec::with_capacity(pairs.len());
    for &(system, candidate) in pairs {
        ensure!(
            system.is_finite() && candidate.is_finite() && system > 0.0 && candidate > 0.0,
            "paired costs must be positive and finite"
        );
        let ratio = candidate.ln() - system.ln();
        ensure!(ratio.is_finite(), "paired log ratio is not finite");
        ratios.push(ratio);
    }
    let count = f64::from(u32::try_from(ratios.len()).context("paired sample count")?);
    let mean = ratios.iter().sum::<f64>() / count;
    let variance = ratios
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / (count - 1.0);

    let margin = CRITICAL[(ratios.len() - 2).min(29)] * (variance / count).sqrt();
    let lower_percent = 100.0 * ((mean - margin).exp() - 1.0);
    let upper_percent = 100.0 * ((mean + margin).exp() - 1.0);
    ensure!(
        lower_percent.is_finite() && upper_percent.is_finite(),
        "paired interval is not finite"
    );
    Ok(Interval {
        lower_percent,
        upper_percent,
    })
}
