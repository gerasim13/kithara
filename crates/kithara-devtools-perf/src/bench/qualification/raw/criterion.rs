use std::{collections::BTreeMap, fs};

use anyhow::{Context, Result, ensure};

use super::super::model::Artifact;

pub(super) struct Series {
    pub(super) mean_ns: f64,
    pub(super) samples: Vec<(f64, f64)>,
}

pub(super) fn series(
    artifacts: &[Artifact],
    sample_size: usize,
) -> Result<BTreeMap<String, Series>> {
    let mut means = BTreeMap::new();
    for artifact in artifacts.iter().filter(|artifact| {
        artifact
            .path
            .file_name()
            .is_some_and(|name| name == "sample.json")
            && artifact
                .path
                .parent()
                .and_then(|path| path.file_name())
                .is_some_and(|name| name == "qualified")
    }) {
        let directory = artifact
            .path
            .parent()
            .context("Criterion sample directory")?;
        let identity = artifacts
            .iter()
            .find(|candidate| candidate.path == directory.join("benchmark.json"))
            .context("Criterion identity is absent from retained raw inventory")?;
        let sample: serde_json::Value = serde_json::from_slice(&fs::read(&artifact.path)?)?;
        let identity: serde_json::Value = serde_json::from_slice(&fs::read(&identity.path)?)?;
        let id = identity["full_id"]
            .as_str()
            .context("Criterion sample has no case identity")?;
        let iterations = sample["iters"]
            .as_array()
            .context("Criterion sample has no iteration counts")?;
        let times = sample["times"]
            .as_array()
            .context("Criterion sample has no elapsed times")?;
        ensure!(
            iterations.len() == times.len() && iterations.len() == sample_size,
            "Criterion sample count differs from frozen plan"
        );
        let mut total = 0.0;
        let mut samples = Vec::new();
        for (iterations, elapsed) in iterations.iter().zip(times) {
            let iterations = iterations
                .as_f64()
                .context("invalid Criterion iteration count")?;
            let elapsed = elapsed.as_f64().context("invalid Criterion sample time")?;
            ensure!(
                iterations.is_finite()
                    && iterations > 0.0
                    && iterations.fract() == 0.0
                    && elapsed.is_finite()
                    && elapsed > 0.0,
                "invalid Criterion sample"
            );
            total += elapsed / iterations;
            samples.push((iterations, elapsed));
        }
        let mean = total / f64::from(u32::try_from(times.len())?);
        ensure!(
            mean.is_finite()
                && means
                    .insert(
                        id.to_owned(),
                        Series {
                            mean_ns: mean,
                            samples
                        }
                    )
                    .is_none(),
            "invalid or duplicate Criterion case samples"
        );
    }
    Ok(means)
}
