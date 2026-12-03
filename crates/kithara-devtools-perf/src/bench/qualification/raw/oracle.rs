use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;

use super::{
    super::{
        super::{case::Case, result::AllocatorPolicy},
        model::{Artifact, Plan},
    },
    require_namespace,
    stages::NativeStage,
};

#[derive(Deserialize)]
struct Trace {
    #[serde(flatten)]
    artifact: Artifact,
    events: u64,
    overflowed: bool,
}

pub(super) fn check(
    stage: &NativeStage,
    plan: &Plan,
    policy: AllocatorPolicy,
    fixture: &str,
    artifacts: &[Artifact],
    namespace: &Path,
) -> Result<Vec<Artifact>> {
    let audio = &stage.audio;
    let case: Case = serde_json::from_value(audio["primary_case"].clone())?;
    ensure!(
        case == plan.cases[0]
            && audio["case"] == case.id
            && audio["fixture_sha256"] == fixture
            && audio["inner_backend"] == policy.inner_backend()
            && audio["clock"] == plan.scope.clock
            && audio["diagnostic"] == true,
        "independent oracle case/fixture/backend/clock differs from primary work"
    );
    ensure!(
        audio["role"] == "independent_audio_oracle"
            && audio["passed"] == true
            && audio["independent_audio_checks"]["passed"] == true
            && audio["underruns"] == 0
            && audio["errors"] == 0
            && audio["lost_observations"] == 0,
        "independent source/pitch/rhythm/effect oracle did not pass"
    );
    for checks in [audio, &audio["independent_audio_checks"]] {
        if let Some(missing) = checks.get("required_missing_oracles") {
            ensure!(
                missing.is_null() || missing.as_array().is_some_and(Vec::is_empty),
                "required independent oracles remain unavailable"
            );
        }
        if let Some(failures) = checks.get("failures") {
            ensure!(
                failures.as_array().is_some_and(Vec::is_empty),
                "independent oracle retained failures"
            );
        }
    }
    let (sources, channels) = references(plan, &case, fixture, audio)?;
    let mut evidence = Vec::new();
    pcm(
        &audio["diagnostic_pcm"],
        Some(stage.qualification.frames),
        channels,
        artifacts,
        namespace,
        &mut evidence,
    )?;
    trace(&audio["native_trace"], artifacts, namespace, &mut evidence)?;
    let replays = audio["declared_replays"]
        .as_array()
        .context("oracle replay declaration unavailable")?;
    let mut solo = BTreeSet::new();
    let mut dry = false;
    for replay in replays {
        ensure!(
            replay["status"] == "executed"
                && replay["parameters"]
                    .as_object()
                    .is_some_and(|values| !values.is_empty()),
            "declared independent replay was not executed with explicit controls"
        );
        match replay["kind"].as_str() {
            Some("solo") => {
                let deck =
                    usize::try_from(replay["deck"].as_u64().context("solo deck unavailable")?)?;
                ensure!(
                    solo.insert(deck)
                        && sources
                            .get(deck)
                            .is_some_and(|source| replay["source"] == source.as_str()),
                    "solo replay duplicated or changed its primary source"
                );
                ensure!(
                    replay["parameters"]["other_decks_muted"] == true
                        && replay["parameters"]["fx_mix"] == 0
                        && replay["parameters"]["eq"] == "neutral"
                        && replay["parameters"]["filter"] == "center"
                        && replay["parameters"]["solo_gain"].as_f64() == Some(0.125),
                    "solo reference changed undeclared DSP controls"
                );
            }
            Some("dry") => {
                ensure!(
                    !dry && replay["sources"] == serde_json::to_value(&sources)?
                        && replay["parameters"]["fx_mix"] == 0,
                    "dry replay changed primary media or kept active wet effects"
                );
                dry = true;
            }
            _ => anyhow::bail!("unsupported declared oracle replay"),
        }
        pcm(
            &replay["pcm"],
            None,
            channels,
            artifacts,
            namespace,
            &mut evidence,
        )?;
        trace(&replay["native_trace"], artifacts, namespace, &mut evidence)?;
    }
    if case.parameters.contains_key("source_group") {
        ensure!(
            solo.len() == sources.len(),
            "independent solo source/rhythm/pitch coverage is incomplete"
        );
    } else {
        ensure!(
            sources.len() == 1
                && case
                    .parameters
                    .get("effects")
                    .is_some_and(|value| value == "bypass")
                && case
                    .parameters
                    .get("sync")
                    .is_some_and(|value| value == "off")
                && replays.is_empty(),
            "single-deck bypass oracle unexpectedly changed its declared action schedule"
        );
    }
    Ok(evidence)
}

fn references(
    plan: &Plan,
    case: &Case,
    fixture: &str,
    audio: &Value,
) -> Result<(Vec<String>, u64)> {
    let manifest = plan
        .fixtures
        .iter()
        .find(|artifact| artifact.sha256 == fixture)
        .context("oracle fixture manifest was not frozen")?;
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest.path)?)?;
    let names = if let Some(source) = case.parameters.get("source") {
        vec![source.as_str()]
    } else {
        let group = case
            .parameters
            .get("source_group")
            .context("oracle source group unavailable")?;
        let decks = case
            .parameters
            .get("decks")
            .context("oracle deck count unavailable")?
            .parse::<usize>()?;
        let values = manifest["sessions"][group]
            .as_array()
            .context("frozen source group unavailable")?;
        ensure!(
            values.len() >= decks,
            "oracle source group has too few sources"
        );
        values
            .iter()
            .take(decks)
            .map(|value| value.as_str().context("frozen source name"))
            .collect::<Result<Vec<_>>>()?
    };
    let references = audio["references"]
        .as_array()
        .context("ordered independent references unavailable")?;
    ensure!(
        references.len() == names.len(),
        "independent reference inventory differs from primary sources"
    );
    let mut sources = Vec::new();
    let mut channels = None;
    for (name, actual) in names.iter().zip(references) {
        let source = &manifest["sources"][name];
        let expected = &source["reference"];
        let uri = expected["uri"]
            .as_str()
            .context("frozen reference URI unavailable")?;
        ensure!(
            actual["uri"] == uri && actual["sha256"] == source["assets"][uri],
            "independent reference source/digest differs from frozen media"
        );
        for field in ["sample_rate", "channels", "tone_hz"] {
            ensure!(
                actual[field] == expected[field],
                "independent reference geometry/pitch differs from frozen input"
            );
        }
        let count = expected["channels"]
            .as_u64()
            .filter(|value| *value > 0)
            .context("reference channel geometry unavailable")?;
        ensure!(
            channels.is_none_or(|previous| previous == count),
            "oracle reference output channel geometry differs"
        );
        channels = Some(count);
        sources.push(
            source["uri"]
                .as_str()
                .context("frozen primary source URI unavailable")?
                .to_owned(),
        );
    }
    let channels = channels.context("oracle channel geometry unavailable")?;
    Ok((sources, channels))
}

fn pcm(
    value: &Value,
    frames: Option<u64>,
    channels: u64,
    artifacts: &[Artifact],
    namespace: &Path,
    evidence: &mut Vec<Artifact>,
) -> Result<()> {
    let artifact: Artifact = serde_json::from_value(value.clone())?;
    require_namespace(&artifact, namespace)?;
    ensure!(
        artifacts.contains(&artifact),
        "oracle PCM was not retained in its execution inventory"
    );
    let bytes = fs::read(&artifact.path)?;
    ensure!(
        !bytes.is_empty() && bytes.len().is_multiple_of(4),
        "oracle PCM has invalid sample geometry"
    );
    if let Some(frames) = frames {
        ensure!(
            u64::try_from(bytes.len())?
                == frames
                    .checked_mul(channels)
                    .and_then(|samples| samples.checked_mul(4))
                    .context("oracle PCM geometry overflow")?,
            "oracle PCM length differs from actual captured frame geometry"
        );
    }
    let mut nonzero = false;
    for sample in bytes.as_chunks::<4>().0 {
        let value = f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]);
        ensure!(
            value.is_finite() && value.abs() <= 1.0 + f32::EPSILON,
            "oracle retained invalid/clipped samples"
        );
        nonzero |= value != 0.0;
    }
    ensure!(nonzero, "oracle PCM contains no signal");
    evidence.push(artifact);
    Ok(())
}

fn trace(
    value: &Value,
    artifacts: &[Artifact],
    namespace: &Path,
    evidence: &mut Vec<Artifact>,
) -> Result<()> {
    let trace: Trace = serde_json::from_value(value.clone())?;
    require_namespace(&trace.artifact, namespace)?;
    ensure!(
        !trace.overflowed && trace.events > 0 && artifacts.contains(&trace.artifact),
        "native oracle trace is missing or incomplete"
    );
    let mut count = 0_u64;
    for line in BufReader::new(fs::File::open(&trace.artifact.path)?).lines() {
        let event: Value = serde_json::from_str(&line?)?;
        ensure!(
            event["index"] == count
                && event["probe"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty()),
            "native oracle trace event inventory is incomplete"
        );
        count += 1;
    }
    ensure!(count == trace.events, "native oracle trace lost events");
    evidence.push(trace.artifact);
    Ok(())
}
