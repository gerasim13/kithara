use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, ensure};

use super::{
    super::{inputs::HostPolicy, model::PROCESS_CPU_TOTAL_NS},
    Descendant, NativeReport, ProcessIdentity,
};

pub(super) fn read(path: &Path, policy: &HostPolicy, interval_ms: u64) -> Result<NativeReport> {
    let raw = fs::read_to_string(path).context("read native process observations")?;
    let interval_ns = interval_ms
        .checked_mul(1_000_000)
        .context("native sampling interval overflow")?;
    let mut started = false;
    let mut pid = None;
    let mut observer = None;
    let mut command = None;
    let mut process_start = None;
    let mut exit = None;
    let mut sample_count = 0_u64;
    let mut rss = 0.0_f64;
    let mut footprint = 0.0_f64;
    let mut elapsed = 0_u64;
    let mut host_observations = 0_u32;
    let mut first_host = None;
    let mut last_host = None;
    let mut first_sample = None;
    let mut last_sample = None;
    let mut live_host = None;
    let mut absent_hosts = Vec::new();
    let mut descendants = BTreeMap::<u64, Descendant>::new();
    let mut descendant_samples = 0_u64;
    let mut direct_sequence = None;
    let mut final_peak = None;
    for line in raw.lines() {
        let record: serde_json::Value = serde_json::from_str(line)?;
        let timestamp = record["elapsed_ns"]
            .as_u64()
            .context("OS observation needs a monotonic timestamp")?;
        ensure!(
            timestamp >= elapsed && exit.is_none(),
            "OS observations are reordered or follow exit"
        );
        elapsed = timestamp;
        match record["kind"].as_str() {
            Some("start") => {
                ensure!(!started, "invalid native process start observation");
                let (child, owner, arguments) = parse_start(&record, interval_ns)?;
                pid = Some(child);
                observer = Some(owner);
                command = Some(arguments);
                started = true;
            }
            Some("host") => {
                let present = host(&record, policy, observer, pid)?;
                if present {
                    live_host.get_or_insert(timestamp);
                } else {
                    absent_hosts.push(timestamp);
                }
                host_observations += 1;
                first_host.get_or_insert(timestamp);
                last_host = Some(timestamp);
            }
            Some("sample") => {
                ensure!(started, "OS sample precedes child start");
                ensure!(
                    final_peak.is_none(),
                    "OS sample follows final process observation"
                );
                final_peak = sample_phase(&record, timestamp)?;
                memory_sample(
                    &record,
                    &mut process_start,
                    &mut rss,
                    &mut footprint,
                    &mut sample_count,
                    &mut direct_sequence,
                )?;
                first_sample.get_or_insert(timestamp);
                last_sample = Some(timestamp);
            }
            Some("descendant_sample") => {
                ensure!(
                    final_peak.is_none(),
                    "descendant sample follows final root observation"
                );
                descendant_sample(
                    &record,
                    pid,
                    process_start,
                    direct_sequence,
                    &mut descendants,
                )?;
                descendant_samples += 1;
                last_sample = Some(timestamp);
            }
            Some("descendant_unavailable") => {
                ensure!(
                    final_peak.is_none(),
                    "descendant inventory follows final root observation"
                );
                descendant_unavailable(&record, pid, process_start, direct_sequence, &descendants)?;
            }
            Some("exit") => {
                validate_exit(&record, started, sample_count, descendant_samples)?;
                exit = Some(record);
            }
            _ => anyhow::bail!("native process observation failed or has an unsupported record"),
        }
    }
    let exit = exit.context("missing native process exit observation")?;
    ensure!(
        sample_count > 0 && rss > 0.0 && footprint > 0.0 && host_observations >= 2,
        "required OS memory or before/after host observations unavailable"
    );
    ensure!(
        first_host <= first_sample && last_host >= last_sample,
        "host snapshots do not bracket process sampling"
    );
    ensure!(
        live_host.is_some() && live_host <= first_sample,
        "host snapshot did not observe the actual live child before memory sampling"
    );
    let child_wall = exit["child_wall_ns"]
        .as_u64()
        .context("native child exit window unavailable")?;
    let (final_at, lifetime_peak) =
        final_peak.context("final unreaped process observation unavailable")?;
    ensure!(
        final_at >= child_wall && last_sample == Some(final_at),
        "final process observation precedes exit or later sampling"
    );
    ensure!(
        absent_hosts
            .iter()
            .all(|timestamp| *timestamp >= child_wall && Some(*timestamp) >= last_sample),
        "host child absence contradicts the live sampling/exit window"
    );
    let metrics = metrics(&exit, lifetime_peak, rss, footprint)?;
    Ok(NativeReport {
        identity: ProcessIdentity {
            pid: pid.context("native PID unavailable")?,
            start_abstime: process_start.context("native start identity unavailable")?,
        },
        command: command.context("observed command unavailable")?,
        observer_pid: observer.context("native observer PID unavailable")?,
        descendants,
        child_wall_ns: child_wall,
        metrics,
    })
}

fn parse_start(record: &serde_json::Value, interval_ns: u64) -> Result<(u64, u32, Vec<String>)> {
    ensure!(
        record["schema_version"] == 2
            && record["clock"] == "observer_monotonic_since_before_spawn"
            && record["child_pid"].as_u64().is_some_and(|pid| pid > 0),
        "invalid native process start observation"
    );
    ensure!(
        record["sample_interval_ns"].as_u64() == Some(interval_ns),
        "native sampling interval differs from frozen plan"
    );
    let child = record["child_pid"]
        .as_u64()
        .context("native child PID unavailable")?;
    let owner = u32::try_from(
        record["observer_pid"]
            .as_u64()
            .filter(|value| *value > 0)
            .context("native observer PID unavailable")?,
    )?;
    let arguments = serde_json::from_value(record["command"].clone())?;
    Ok((child, owner, arguments))
}

fn sample_phase(record: &serde_json::Value, timestamp: u64) -> Result<Option<(u64, u64)>> {
    match record["phase"].as_str() {
        Some("periodic") => Ok(None),
        Some("final_after_exit_before_reap") => {
            let peak = record["lifetime_peak_physical_footprint_bytes"]
                .as_u64()
                .filter(|value| *value > 0)
                .context("final kernel lifetime footprint unavailable")?;
            Ok(Some((timestamp, peak)))
        }
        _ => anyhow::bail!("unknown native sampling phase"),
    }
}

fn metrics(
    exit: &serde_json::Value,
    lifetime_peak: u64,
    rss: f64,
    footprint: f64,
) -> Result<BTreeMap<String, f64>> {
    Ok(BTreeMap::from([
        (PROCESS_CPU_TOTAL_NS.to_owned(), cpu_time(exit)?),
        (
            "metabench_controller_lifetime_physical_footprint_peak_bytes".to_owned(),
            serde_json::to_value(lifetime_peak)?
                .as_f64()
                .context("lifetime footprint metric")?,
        ),
        (
            "metabench_controller_sampled_rss_peak_bytes".to_owned(),
            rss,
        ),
        (
            "metabench_controller_sampled_physical_footprint_peak_bytes".to_owned(),
            footprint,
        ),
    ]))
}

fn host(
    record: &serde_json::Value,
    policy: &HostPolicy,
    observer: Option<u32>,
    pid: Option<u64>,
) -> Result<bool> {
    policy.check(
        record,
        observer.context("host observation precedes native observer identity")?,
        u32::try_from(pid.context("host observation precedes child identity")?)?,
    )
}

fn validate_exit(
    record: &serde_json::Value,
    started: bool,
    sample_count: u64,
    descendant_samples: u64,
) -> Result<()> {
    ensure!(
        started
            && record["exit_code"] == 0
            && record["signal"].is_null()
            && record["observations_complete"] == true
            && record["observation_error"].is_null()
            && record["samples"] == sample_count,
        "child process failed or lost OS observations"
    );
    ensure!(
        record["descendant_samples"] == descendant_samples,
        "owned descendant observations were lost"
    );
    Ok(())
}

fn cpu_time(exit: &serde_json::Value) -> Result<f64> {
    ensure!(
        exit["wait4_user_ns"].as_u64().is_some()
            && exit["wait4_system_ns"].as_u64().is_some()
            && exit["wait4_cpu_scope"] == "direct child and descendants reaped by it",
        "OS CPU observations must be nonnegative nanosecond counts"
    );
    let cpu = exit["wait4_user_ns"]
        .as_f64()
        .context("user CPU observation unavailable")?
        + exit["wait4_system_ns"]
            .as_f64()
            .context("system CPU observation unavailable")?;
    Ok(cpu)
}

fn memory_sample(
    record: &serde_json::Value,
    process_start: &mut Option<u64>,
    rss: &mut f64,
    footprint: &mut f64,
    sample_count: &mut u64,
    direct_sequence: &mut Option<u64>,
) -> Result<()> {
    let identity = record["process_start_abstime"]
        .as_u64()
        .filter(|value| *value > 0)
        .context("native process start identity unavailable")?;
    ensure!(
        (*process_start).is_none_or(|previous| previous == identity),
        "OS observations cross native process identities"
    );
    *process_start = Some(identity);
    ensure!(
        record["rss_bytes"].as_u64().is_some()
            && record["physical_footprint_bytes"].as_u64().is_some()
            && record["process_user_ns"].as_u64().is_some()
            && record["process_system_ns"].as_u64().is_some()
            && record["cpu_scope"] == "sampled process only",
        "OS memory observations must be nonnegative byte counts"
    );
    *rss = (*rss).max(
        record["rss_bytes"]
            .as_f64()
            .context("RSS observation unavailable")?,
    );
    *footprint = (*footprint).max(
        record["physical_footprint_bytes"]
            .as_f64()
            .context("physical footprint unavailable")?,
    );
    ensure!(
        record["sample_sequence"] == *sample_count,
        "direct sample sequence is incomplete or duplicated"
    );
    *direct_sequence = Some(*sample_count);
    *sample_count += 1;
    Ok(())
}

fn descendant_sample(
    record: &serde_json::Value,
    pid: Option<u64>,
    process_start: Option<u64>,
    direct_sequence: Option<u64>,
    descendants: &mut BTreeMap<u64, Descendant>,
) -> Result<()> {
    let root = pid.context("descendant observation precedes controller identity")?;
    let root_start =
        process_start.context("descendant observation precedes controller kernel identity")?;
    ensure!(
        record["root_pid"] == root && record["root_start_abstime"] == root_start,
        "descendant observation belongs to another controller"
    );
    let child = record["pid"]
        .as_u64()
        .filter(|pid| *pid > 0 && *pid != root)
        .context("descendant PID unavailable")?;
    let start = record["process_start_abstime"]
        .as_u64()
        .filter(|value| *value > 0)
        .context("descendant kernel start unavailable")?;
    let parent = record["parent_pid"]
        .as_u64()
        .context("descendant parent unavailable")?;
    let parent_start = record["parent_start_abstime"]
        .as_u64()
        .context("descendant parent kernel identity unavailable")?;
    let sequence = record["sample_sequence"]
        .as_u64()
        .context("descendant sample sequence unavailable")?;
    ensure!(
        Some(sequence) == direct_sequence,
        "descendant sample belongs to another capture period"
    );
    if parent == root {
        ensure!(
            parent_start == root_start,
            "descendant root parent identity changed"
        );
    } else {
        let parent = descendants
            .get(&parent)
            .context("descendant parent chain was not sampled")?;
        ensure!(
            parent.identity.start_abstime == parent_start && parent.last_sequence == sequence,
            "descendant parent identity/period changed"
        );
    }
    let resident = record["rss_bytes"]
        .as_u64()
        .context("descendant RSS unavailable")?;
    let footprint = record["physical_footprint_bytes"]
        .as_u64()
        .context("descendant physical footprint unavailable")?;
    let identity = ProcessIdentity {
        pid: child,
        start_abstime: start,
    };
    let entry = descendants.entry(child).or_insert_with(|| Descendant {
        identity: identity.clone(),
        last_sequence: sequence,
        samples: 0,
        rss_peak_bytes: 0.0,
        footprint_peak_bytes: 0.0,
    });
    ensure!(
        entry.identity == identity && (entry.samples == 0 || entry.last_sequence < sequence),
        "descendant PID was reused or duplicated during this invocation"
    );
    entry.samples += 1;
    entry.last_sequence = sequence;
    entry.rss_peak_bytes = entry.rss_peak_bytes.max(
        serde_json::to_value(resident)?
            .as_f64()
            .context("descendant RSS metric")?,
    );
    entry.footprint_peak_bytes = entry.footprint_peak_bytes.max(
        serde_json::to_value(footprint)?
            .as_f64()
            .context("descendant footprint metric")?,
    );
    Ok(())
}

fn descendant_unavailable(
    record: &serde_json::Value,
    pid: Option<u64>,
    process_start: Option<u64>,
    direct_sequence: Option<u64>,
    descendants: &BTreeMap<u64, Descendant>,
) -> Result<()> {
    let root = pid.context("unavailable descendant precedes root identity")?;
    let root_start =
        process_start.context("unavailable descendant precedes root kernel identity")?;
    ensure!(
        record["root_pid"] == root
            && record["root_start_abstime"] == root_start
            && record["sample_sequence"].as_u64() == direct_sequence
            && record["error_code"] == 3,
        "unsupported descendant unavailability or capture period"
    );
    let missing = record["pid"]
        .as_u64()
        .filter(|pid| *pid > 0)
        .context("unavailable descendant identity missing")?;
    match record["scope"].as_str() {
        Some("process_sample") => {
            let parent = record["parent_pid"]
                .as_u64()
                .context("unavailable descendant parent missing")?;
            let start = record["parent_start_abstime"]
                .as_u64()
                .context("unavailable descendant parent identity missing")?;
            ensure!(
                missing != parent && missing != root,
                "unavailable descendant fabricated a self-parent"
            );
            if parent == root {
                ensure!(
                    start == root_start,
                    "unavailable descendant root identity changed"
                );
            } else {
                let parent = descendants
                    .get(&parent)
                    .context("unavailable descendant parent was not sampled")?;
                ensure!(
                    parent.identity.start_abstime == start
                        && Some(parent.last_sequence) == direct_sequence,
                    "unavailable descendant parent period changed"
                );
            }
        }
        Some("child_inventory") => {
            ensure!(
                record.get("parent_pid").is_none() && record.get("parent_start_abstime").is_none(),
                "unavailable inventory fabricated a parent edge"
            );
            let start = record["process_start_abstime"]
                .as_u64()
                .context("inventory-owner kernel identity missing")?;
            if missing == root {
                ensure!(start == root_start, "inventory-owner root changed");
            } else {
                let owner = descendants
                    .get(&missing)
                    .context("unavailable inventory owner was not sampled")?;
                ensure!(
                    owner.identity.start_abstime == start
                        && Some(owner.last_sequence) == direct_sequence,
                    "inventory-owner identity/period changed"
                );
            }
        }
        _ => anyhow::bail!("unknown descendant unavailability scope"),
    }
    Ok(())
}

pub(super) fn worker(
    report: &NativeReport,
    pid: u64,
) -> Result<(ProcessIdentity, BTreeMap<String, f64>)> {
    let worker = report
        .descendants
        .get(&pid)
        .context("actual Criterion worker has no owned kernel memory observations")?;
    ensure!(
        worker.samples > 0 && worker.rss_peak_bytes > 0.0 && worker.footprint_peak_bytes > 0.0,
        "actual worker memory observations are unavailable"
    );
    Ok((
        worker.identity.clone(),
        BTreeMap::from([
            (
                "worker_sampled_rss_peak_bytes".to_owned(),
                worker.rss_peak_bytes,
            ),
            (
                "worker_sampled_physical_footprint_peak_bytes".to_owned(),
                worker.footprint_peak_bytes,
            ),
        ]),
    ))
}
