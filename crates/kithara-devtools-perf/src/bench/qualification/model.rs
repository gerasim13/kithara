use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::super::{case::Case, command::sha256, result::AllocatorPolicy};
use crate::evidence::component;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) platform: String,
    pub(super) architecture: String,
    pub(super) surface: String,
    pub(super) clock: String,
    pub(super) engine_backend: String,
    pub(super) profile: String,
    pub(super) features: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Artifact {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
}

impl Artifact {
    pub(super) fn capture(path: PathBuf) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "allocator evidence paths must be absolute"
        );
        let sha256 =
            sha256(&fs::read(&path).with_context(|| format!("read artifact {}", path.display()))?);
        Ok(Self { path, sha256 })
    }

    pub(super) fn verify(&self) -> Result<()> {
        ensure!(
            Self::capture(self.path.clone())?.sha256 == self.sha256,
            "artifact digest changed: {}",
            self.path.display()
        );
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    pub(super) schema_version: u32,
    pub(super) run_id: String,
    pub(super) source_commit: String,
    pub(super) toolchain_sha256: String,
    pub(super) lock_sha256: String,
    pub(super) scope: Scope,
    pub(super) system_target: String,
    pub(super) mimalloc_target: String,
    pub(super) filter: String,
    pub(super) cases: Vec<Case>,
    pub(super) fixtures: Vec<Artifact>,
    pub(super) pilot: Option<Artifact>,
    pub(super) host_policy: Artifact,
    pub(super) pair_order: Vec<[AllocatorPolicy; 2]>,
    pub(super) warmup_runs: u32,
    pub(super) pilot_runs: usize,
    pub(super) criterion_warmup_seconds: f64,
    pub(super) criterion_measurement_seconds: f64,
    pub(super) sample_size: usize,
    pub(super) sample_interval_ms: u64,
    pub(super) minimum_pairs: usize,
    pub(super) minimum_useful_gain_percent: f64,
    pub(super) noise_floor_percent: f64,
    pub(super) primary_metric: String,
    pub(super) non_regression_percent: BTreeMap<String, f64>,
    pub(super) confidence_method: String,
}

pub(super) const PROCESS_CPU_TOTAL_NS: &str = "benchmark_tree_cpu_ns";
pub(super) const PROCESS_CPU_NS_PER_FRAME: &str = "benchmark_tree_cpu_ns_per_rendered_frame";
pub(super) const PROCESS_CPU_NS_PER_AUDIO_SECOND: &str = "benchmark_tree_cpu_ns_per_audio_second";

impl Plan {
    pub(super) fn criterion_arguments(&self) -> Vec<String> {
        let mut arguments = vec![
            "--criterion".to_owned(),
            "--bench".to_owned(),
            "--criterion-arg".to_owned(),
            self.filter.clone(),
        ];
        for (name, value) in [
            ("--sample-size", self.sample_size.to_string()),
            ("--warm-up-time", self.criterion_warmup_seconds.to_string()),
            (
                "--measurement-time",
                self.criterion_measurement_seconds.to_string(),
            ),
            ("--save-baseline", "qualified".to_owned()),
        ] {
            arguments.extend([
                "--criterion-arg".to_owned(),
                name.to_owned(),
                "--criterion-arg".to_owned(),
                value,
            ]);
        }
        arguments
    }

    pub(super) fn validate(&self) -> Result<()> {
        self.validate_pilot()?;
        ensure!(
            self.pilot.is_some(),
            "paired qualification needs a retained System pilot"
        );
        Ok(())
    }

    pub(super) fn validate_pilot(&self) -> Result<()> {
        component(&self.run_id)?;
        ensure!(
            self.schema_version == 1,
            "unsupported allocator plan version"
        );
        ensure!(
            hex_digest(&self.source_commit, 40)
                && hex_digest(&self.toolchain_sha256, 64)
                && hex_digest(&self.lock_sha256, 64),
            "allocator plan needs exact source, toolchain and lock identities"
        );
        ensure!(
            !self.scope.platform.is_empty()
                && !self.scope.architecture.is_empty()
                && !self.scope.engine_backend.is_empty()
                && !self.scope.profile.is_empty(),
            "allocator scope is incomplete"
        );
        ensure!(
            matches!(self.scope.surface.as_str(), "engine" | "desktop" | "swift"),
            "unsupported allocator surface"
        );
        ensure!(
            matches!(
                self.scope.clock.as_str(),
                "paced_real_time" | "offline_throughput"
            ),
            "allocator plan needs an explicit clock mode"
        );
        ensure!(
            self.system_target != self.mimalloc_target,
            "allocator arms need distinct final targets"
        );
        super::super::source::target_parts(&self.system_target)?;
        super::super::source::target_parts(&self.mimalloc_target)?;
        ensure!(
            !self.filter.is_empty()
                && !self.filter.starts_with('-')
                && !self.filter.chars().any(char::is_control),
            "allocator plan needs one valid case filter"
        );
        ensure!(!self.cases.is_empty(), "allocator plan has no cases");
        let mut ids = BTreeSet::new();
        for case in &self.cases {
            case.validate()?;
            ensure!(ids.insert(&case.id), "duplicate allocator case");
        }
        ensure!(
            !self.fixtures.is_empty(),
            "allocator fixtures were not frozen"
        );
        for artifact in self
            .fixtures
            .iter()
            .chain(self.pilot.iter())
            .chain([&self.host_policy])
        {
            ensure!(
                artifact.path.is_absolute() && hex_digest(&artifact.sha256, 64),
                "allocator artifact needs an absolute path and exact digest"
            );
        }
        ensure!(
            self.pair_order.len() >= 2 && self.pair_order.len().is_multiple_of(2),
            "allocator pair order must be nonempty and balanced"
        );
        for (index, pair) in self.pair_order.iter().enumerate() {
            let expected = if index.is_multiple_of(2) {
                [AllocatorPolicy::System, AllocatorPolicy::Mimalloc]
            } else {
                [AllocatorPolicy::Mimalloc, AllocatorPolicy::System]
            };
            ensure!(
                *pair == expected,
                "allocator pairs must alternate the frozen balanced order"
            );
        }
        ensure!(
            self.warmup_runs > 0
                && self.pilot_runs >= 3
                && self.sample_size >= 10
                && self.sample_interval_ms > 0
                && self.minimum_pairs >= 10,
            "allocator warmup, sampling or independent-pair budget is invalid"
        );
        ensure!(
            [
                self.criterion_warmup_seconds,
                self.criterion_measurement_seconds
            ]
            .into_iter()
            .all(|value| value.is_finite() && value > 0.0),
            "allocator timing windows must be positive and frozen"
        );
        ensure!(
            self.confidence_method == "paired-log-student-t-95",
            "unsupported paired confidence method"
        );
        ensure!(
            self.noise_floor_percent.is_finite()
                && self.noise_floor_percent >= 0.0
                && self.minimum_useful_gain_percent.is_finite()
                && self.minimum_useful_gain_percent > 0.0
                && self.minimum_useful_gain_percent < 100.0
                && self.minimum_useful_gain_percent >= 2.0 * self.noise_floor_percent,
            "useful gain must exceed the declared pilot noise"
        );
        ensure!(
            !self.primary_metric.is_empty()
                && primary_metric(&self.primary_metric)
                && !self.non_regression_percent.is_empty()
                && !self
                    .non_regression_percent
                    .contains_key(&self.primary_metric)
                && self
                    .non_regression_percent
                    .iter()
                    .all(|(name, bound)| primary_metric(name)
                        && bound.is_finite()
                        && *bound >= 0.0),
            "allocator decision metrics are incomplete"
        );
        Ok(())
    }

    pub(super) fn verify_inputs(&self) -> Result<()> {
        for artifact in self
            .fixtures
            .iter()
            .chain(self.pilot.iter())
            .chain([&self.host_policy])
        {
            artifact.verify()?;
        }
        super::inputs::validate(self)
    }

    pub(super) fn verify_pilot_inputs(&self) -> Result<()> {
        for artifact in self.fixtures.iter().chain([&self.host_policy]) {
            artifact.verify()?;
        }
        super::inputs::HostPolicy::load(self)?;
        Ok(())
    }

    pub(super) fn experiment_fingerprint(&self) -> Result<String> {
        let mut value = serde_json::to_value(self)?;
        let fields = value
            .as_object_mut()
            .context("allocator experiment declaration")?;
        for name in [
            "run_id",
            "pilot",
            "pair_order",
            "minimum_pairs",
            "minimum_useful_gain_percent",
            "noise_floor_percent",
            "primary_metric",
            "non_regression_percent",
            "confidence_method",
        ] {
            fields.remove(name);
        }
        Ok(sha256(&serde_json::to_vec(&value)?))
    }
}

fn primary_metric(name: &str) -> bool {
    name == "criterion_mean_ns"
        || name == PROCESS_CPU_NS_PER_FRAME
        || name == PROCESS_CPU_NS_PER_AUDIO_SECOND
        || (name.starts_with("timing_") && name.ends_with("_ns"))
        || (name.starts_with("worker_sampled_") && name.ends_with("_bytes"))
}

fn hex_digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) ordinal: usize,
    pub(super) pair: usize,
    pub(super) allocator: AllocatorPolicy,
    pub(super) source_commit: String,
    pub(super) plan_sha256: String,
    pub(super) executable: Artifact,
    pub(super) scope: Scope,
    pub(super) successful: bool,
    pub(super) error: Option<String>,
    pub(super) cases: Vec<CaseSample>,
    pub(super) artifacts: Vec<Artifact>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Execution {
    pub(super) schema_version: u32,
    pub(super) role: String,
    pub(super) launcher_pid: u32,
    pub(super) executable: Artifact,
    pub(super) namespace: PathBuf,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CaseSample {
    pub(super) case: Case,
    pub(super) metrics: BTreeMap<String, f64>,
    pub(super) evidence: Vec<Artifact>,
}

pub(super) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut file = fs::File::create_new(path)
        .with_context(|| format!("create immutable evidence {}", path.display()))?;
    std::io::Write::write_all(&mut file, &bytes).context("write allocator evidence")
}
