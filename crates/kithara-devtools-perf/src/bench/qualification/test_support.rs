use std::{fs, path::Path};

use serde_json::json;
use tempfile::TempDir;

use super::{
    super::{command::sha256, result::AllocatorPolicy},
    inputs::Pilot,
    model::{Artifact, Plan, Receipt},
    raw,
};

pub(super) struct Fixture {
    pub(super) directory: TempDir,
    pub(super) plan: Plan,
    pub(super) digest: String,
    pub(super) receipts: Vec<Receipt>,
}

impl Fixture {
    pub(super) fn with_primary(mut self, metric: &str) -> Self {
        self.plan.primary_metric = metric.to_owned();
        self.digest = sha256(&serde_json::to_vec(&self.plan).unwrap());
        for receipt in &mut self.receipts {
            receipt.plan_sha256.clone_from(&self.digest);
        }
        self
    }
}

pub(super) fn retain(path: &Path, value: &impl serde::Serialize) -> Artifact {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    Artifact::capture(path.to_path_buf()).unwrap()
}

pub(super) fn fixture(candidate: f64, guard: f64, pairs: usize) -> Fixture {
    fixture_with_iterations(candidate, guard, pairs, 1, 1)
}

pub(super) fn fixture_with_iterations(
    candidate: f64,
    guard: f64,
    pairs: usize,
    system_iterations: u64,
    candidate_iterations: u64,
) -> Fixture {
    assert!(system_iterations > 0 && candidate_iterations > 0);
    let directory = tempfile::tempdir().unwrap();
    let reference = directory.path().join("reference.f32le");
    fs::write(&reference, [0.25_f32.to_le_bytes(); 1024].concat()).unwrap();
    let reference = Artifact::capture(reference).unwrap();
    let input = retain(
        &directory.path().join("input.json"),
        &json!({"server_pid":99,"server_started":"frozen fixture","sources":{"file_flac":{"uri":"http://127.0.0.1/media.flac","reference":{"uri":"http://127.0.0.1/reference.f32le","sample_rate":48000,"channels":2,"tone_hz":440.0},"assets":{"http://127.0.0.1/reference.f32le":reference.sha256},"media":["http://127.0.0.1/media.flac"]}},"sessions":{}}),
    );
    let policy = retain(
        &directory.path().join("host-policy.json"),
        &json!({"schema_version":1,"power_source":"ac","thermal_state":"nominal","max_competing_cpu_percent":10.0}),
    );
    for allocator in [AllocatorPolicy::System, AllocatorPolicy::Mimalloc] {
        fs::write(
            directory.path().join(allocator.as_str()),
            allocator.as_str(),
        )
        .unwrap();
    }
    let mut plan: Plan = serde_json::from_value(json!({
        "schema_version":1,"run_id":"pilot","source_commit":"a".repeat(40),"toolchain_sha256":"b".repeat(64),"lock_sha256":"c".repeat(64),
        "scope":{"platform":"macos","architecture":"aarch64","surface":"engine","clock":"paced_real_time","engine_backend":"signalsmith","profile":"bench_strip_none","features":[]},
        "system_target":"fixture:system","mimalloc_target":"fixture:mimalloc","filter":"group/session",
        "cases":[{"id":"group/session","parameters":{"source":"file_flac","decks":"1","sync":"off","effects":"bypass","sample_rate":"48000","block_frames":"512","clock":"paced_real_time"},"boundary":{"setup":"immutable fixture","action":"create;play;seek;release","drop":"inside action","async_completion":"all owned work joined"}}],
        "fixtures":[input,reference],"pilot":null,"host_policy":policy,
        "pair_order":(0..pairs).map(|index| if index % 2 == 0 {["system","mimalloc"]} else {["mimalloc","system"]}).collect::<Vec<_>>(),
        "pilot_runs":3,"warmup_runs":1,"criterion_warmup_seconds":1.0,"criterion_measurement_seconds":1.0,"sample_size":10,"sample_interval_ms":10,
        "minimum_pairs":10,"minimum_useful_gain_percent":5.0,"noise_floor_percent":1.0,"primary_metric":"criterion_mean_ns","non_regression_percent":{"timing_render_bridge_worst_ns":2.0},"confidence_method":"paired-log-student-t-95"
    })).unwrap();
    let original = retain(&directory.path().join("pilot-plan.json"), &plan);
    let pilot_invocations = (0..plan.pilot_runs)
        .map(|ordinal| {
            receipt(
                &directory.path().join(format!("pilot-{ordinal}")),
                &plan,
                &original.sha256,
                ordinal,
                ordinal,
                AllocatorPolicy::System,
                (
                    100.0,
                    100.0,
                    100 + u64::try_from(ordinal).unwrap(),
                    system_iterations,
                ),
            )
        })
        .collect();
    let pilot = Pilot {
        schema_version: 1,
        plan: original,
        invocations: pilot_invocations,
    };
    plan.pilot = Some(retain(&directory.path().join("pilot.json"), &pilot));
    plan.run_id = "paired".to_owned();
    let digest = sha256(&serde_json::to_vec(&plan).unwrap());
    let mut receipts = Vec::new();
    for (pair, order) in plan.pair_order.iter().enumerate() {
        for (position, allocator) in order.iter().enumerate() {
            let ordinal = pair * 2 + position;
            let is_candidate = *allocator == AllocatorPolicy::Mimalloc;
            receipts.push(receipt(
                &directory.path().join(format!("pair-{ordinal}")),
                &plan,
                &digest,
                ordinal,
                pair,
                *allocator,
                (
                    if is_candidate { candidate } else { 100.0 },
                    if is_candidate { guard } else { 100.0 },
                    1_000 + u64::try_from(ordinal).unwrap(),
                    if is_candidate {
                        candidate_iterations
                    } else {
                        system_iterations
                    },
                ),
            ));
        }
    }
    Fixture {
        directory,
        plan,
        digest,
        receipts,
    }
}

fn receipt(
    directory: &Path,
    plan: &Plan,
    digest: &str,
    ordinal: usize,
    pair: usize,
    allocator: AllocatorPolicy,
    observation: (f64, f64, u64, u64),
) -> Receipt {
    let (timing_ns, guard, pid, iterations) = observation;
    let guard = guard.to_string().parse::<u64>().unwrap();
    let worker = pid + 100_000;
    let (before, mut artifacts) = host_snapshot(directory, 0, Some(u32::try_from(pid).unwrap()), 0);
    let (after, snapshots) = host_snapshot(directory, 1, None, 150_000_000);
    artifacts.extend(snapshots);
    let timing = directory.join("timing");
    let mut command = vec![
        directory
            .parent()
            .unwrap()
            .join(allocator.as_str())
            .to_str()
            .unwrap()
            .to_owned(),
    ];
    command.extend(plan.criterion_arguments());
    let os = [
        json!({"kind":"start","schema_version":2,"elapsed_ns":0,"child_pid":pid,"observer_pid":10,"command":command,"sample_interval_ns":10_000_000,"clock":"observer_monotonic_since_before_spawn"}),
        before,
        json!({"kind":"sample","phase":"periodic","elapsed_ns":10_000_000,"sample_sequence":0,"process_start_abstime":10_000+pid,"process_user_ns":80,"process_system_ns":10,"cpu_scope":"sampled process only","rss_bytes":1024,"physical_footprint_bytes":2048}),
        json!({"kind":"descendant_sample","elapsed_ns":11_000_000,"sample_sequence":0,"root_pid":pid,"root_start_abstime":10_000+pid,"pid":worker,"process_start_abstime":10_000+worker,"parent_pid":pid,"parent_start_abstime":10_000+pid,"process_user_ns":90,"process_system_ns":10,"cpu_scope":"sampled process only","rss_bytes":4096,"physical_footprint_bytes":8192}),
        json!({"kind":"sample","phase":"final_after_exit_before_reap","elapsed_ns":125_000_000,"sample_sequence":1,"process_start_abstime":10_000+pid,"process_user_ns":100,"process_system_ns":20,"cpu_scope":"sampled process only","rss_bytes":0,"physical_footprint_bytes":0,"lifetime_peak_physical_footprint_bytes":3072}),
        after,
        json!({"kind":"exit","elapsed_ns":200_000_000,"child_wall_ns":120_000_000,"samples":2,"descendant_samples":1,"exit_code":0,"signal":null,"wait4_user_ns":100*iterations,"wait4_system_ns":20*iterations,"wait4_cpu_scope":"direct child and descendants reaped by it","observations_complete":true,"observation_error":null}),
    ];
    let os_path = timing.join("os.jsonl");
    fs::create_dir_all(&timing).unwrap();
    fs::write(
        &os_path,
        os.iter()
            .map(|value| serde_json::to_string(value).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    artifacts.push(Artifact::capture(os_path).unwrap());
    artifacts.push(execution(&timing, allocator, "primary_timing", 10));
    let base = timing_ns.to_string().parse::<u64>().unwrap() * 10_000;
    let offset = pid % 64 + 1;
    let mut times = vec![base; plan.sample_size];
    times[0] += offset;
    times[1] -= offset;
    let times: Vec<_> = times.into_iter().map(|time| time * iterations).collect();
    artifacts.push(retain(
        &timing.join("group/session/qualified/sample.json"),
        &json!({"iters":vec![iterations;plan.sample_size],"times":times}),
    ));
    artifacts.push(retain(
        &timing.join("group/session/qualified/benchmark.json"),
        &json!({"full_id":plan.cases[0].id}),
    ));
    artifacts.push(timing_rows(
        &timing, plan, allocator, worker, guard, &times, iterations,
    ));
    artifacts.extend(native_stage(
        &directory.join("allocation"),
        plan,
        allocator,
        pid + 200_000,
        guard,
        false,
    ));
    artifacts.extend(native_stage(
        &directory.join("oracle"),
        plan,
        allocator,
        pid + 300_000,
        guard,
        true,
    ));
    let normalized = raw::read(plan, allocator, &artifacts).unwrap();
    Receipt {
        ordinal,
        pair,
        allocator,
        source_commit: plan.source_commit.clone(),
        plan_sha256: digest.to_owned(),
        executable: normalized.executable,
        scope: plan.scope.clone(),
        successful: true,
        error: None,
        cases: normalized.cases,
        artifacts,
    }
}

fn execution(directory: &Path, allocator: AllocatorPolicy, role: &str, pid: u64) -> Artifact {
    fs::create_dir_all(directory).unwrap();
    let executable = Artifact::capture(
        directory
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(allocator.as_str()),
    )
    .unwrap();
    retain(
        &directory.join("execution.json"),
        &json!({"schema_version":1,"role":role,"launcher_pid":pid,"executable":executable,"namespace":directory.canonicalize().unwrap()}),
    )
}

fn report(plan: &Plan, guard: u64) -> serde_json::Value {
    json!({"frames":512,"nonzero_samples":1024,"peak":0.25,"clock":plan.scope.clock,"nonblocking":plan.scope.clock=="paced_real_time","playback_worker_joined":true,"runtime_joined":true,"metrics":{"render_bridge_worst_ns":guard,"underruns":0.0,"first_consumed_output_ns":10.0},"render_call_duration_ns":[guard]})
}

fn health() -> serde_json::Value {
    json!({"errors":0,"lost_observations":0,"underruns":0,"workers_completed":true,"rt_snapshot_count":1})
}

fn timing_rows(
    directory: &Path,
    plan: &Plan,
    allocator: AllocatorPolicy,
    pid: u64,
    guard: u64,
    times: &[u64],
    iterations: u64,
) -> Artifact {
    let mut rows = Vec::new();
    for (batch, elapsed) in std::iter::once(1_000_000_u64 * iterations)
        .chain(times.iter().copied())
        .enumerate()
    {
        let common = json!({"schema_version":1,"identity":plan.cases[0].id,"case":plan.cases[0],"fixture_sha256":plan.fixtures[0].sha256,"process_id":pid,"inner_backend":allocator.inner_backend(),"clock":plan.scope.clock,"batch_index":batch});
        let mut begin = common.clone();
        begin["kind"] = json!("batch_begin");
        let first = u64::try_from(batch).unwrap() * iterations;
        begin["first_invocation"] = json!(first);
        begin["phase"] = json!("criterion_unclassified");
        begin["requested_iterations"] = json!(iterations);
        rows.push(begin);
        for iteration in 0..iterations {
            let mut action = common.clone();
            action["kind"] = json!("action");
            action["iteration_in_batch"] = json!(iteration);
            action["invocation"] = json!(first + iteration);
            action["elapsed_ns"] = json!(elapsed / iterations);
            action["health"] = health();
            action["report"] = report(plan, guard);
            action["render_deadline"] = json!({"required":plan.scope.clock=="paced_real_time","passed":if plan.scope.clock=="paced_real_time" {Some(true)} else {None},"evidence":"inclusive_render_request_owner_graph_tick_upper_bound","budget_ns":512_u64*1_000_000_000/48000,"samples":1,"worst_ns":guard,"p95_ns":null,"p99_ns":null,"clock":plan.scope.clock});
            rows.push(action);
        }
        let mut end = common;
        end["kind"] = json!("batch");
        end["first_invocation"] = json!(first);
        end["phase"] = json!("criterion_unclassified");
        end["requested_iterations"] = json!(iterations);
        end["completed_iterations"] = json!(iterations);
        end["returned_elapsed_ns"] = json!(elapsed);
        rows.push(end);
    }
    let path = directory.join("observations.jsonl");
    fs::write(
        &path,
        rows.iter()
            .map(|value| serde_json::to_string(value).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    Artifact::capture(path).unwrap()
}

fn native_stage(
    directory: &Path,
    plan: &Plan,
    allocator: AllocatorPolicy,
    pid: u64,
    guard: u64,
    oracle: bool,
) -> Vec<Artifact> {
    fs::create_dir_all(directory).unwrap();
    let role = if oracle {
        "independent_audio_oracle"
    } else {
        "primary_allocation"
    };
    let mut artifacts = vec![execution(directory, allocator, role, pid)];
    let probe = retain(
        &directory.join(format!(
            "metabench/fixture/runs/1-{pid}-0/allocations/0.json"
        )),
        &json!({"identity":plan.cases[0].id,"allocation_count":2,"allocated_bytes":128}),
    );
    artifacts.push(probe);
    artifacts.push(retain(&directory.join("allocation.json"),&json!({"entries":[{"identity":plan.cases[0].id,"results":{"alloc_tracker":{"metrics":{"Allocations":{"value":2},"Allocated bytes":{"value":128}},"raw_artifacts":[format!("runs/1-{pid}-0/allocations/0.json")]}}}]})));
    let (pcm, trace) = if oracle {
        let pcm = directory.join("pcm/output.f32le");
        fs::create_dir_all(pcm.parent().unwrap()).unwrap();
        fs::write(&pcm, [0.25_f32.to_le_bytes(); 1024].concat()).unwrap();
        let pcm = Artifact::capture(pcm).unwrap();
        artifacts.push(pcm.clone());
        let trace = retain(
            &directory.join("pcm/native.jsonl"),
            &json!({"index":0,"probe":"render_graph_tick","fields":[]}),
        );
        artifacts.push(trace.clone());
        let mut trace = serde_json::to_value(trace).unwrap();
        trace["events"] = json!(1);
        trace["overflowed"] = json!(false);
        (serde_json::to_value(pcm).unwrap(), trace)
    } else {
        (serde_json::Value::Null, serde_json::Value::Null)
    };
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&plan.fixtures[0].path).unwrap()).unwrap();
    let source = &manifest["sources"]["file_flac"];
    let mut reference = source["reference"].clone();
    reference["sha256"] = source["assets"][reference["uri"].as_str().unwrap()].clone();
    let audio = retain(
        &directory.join("audio.json"),
        &json!({"case":plan.cases[0].id,"primary_case":plan.cases[0],"fixture_sha256":plan.fixtures[0].sha256,"inner_backend":allocator.inner_backend(),"clock":plan.scope.clock,"diagnostic":oracle,"role":if oracle {"independent_audio_oracle"} else {"allocation_owner_unavailable_audio"},"passed":oracle,"lifecycle_checks_passed":true,"independent_audio_checks":{"passed":oracle,"failures":[],"required_missing_oracles":if oracle {vec![]} else {vec!["separate_pcm_diagnostic_execution"]}},"required_missing_oracles":if oracle {vec![]} else {vec!["separate_pcm_diagnostic_execution"]},"references":[reference],"declared_replays":[],"frames":512,"underruns":0,"errors":0,"lost_observations":0,"diagnostic_pcm":pcm,"native_trace":trace}),
    );
    artifacts.push(audio.clone());
    let report = report(plan, guard);
    artifacts.push(retain(&directory.join("observations.jsonl"),&json!({"identity":plan.cases[0].id,"observation":{"process_id":pid+1,"process_started":format!("native-worker-{pid}"),"observation_namespace":directory.canonicalize().unwrap(),"diagnostic":oracle,"health":health(),"timing":{"policy":allocator.as_str(),"inner_backend":allocator.inner_backend()},"case":plan.cases[0],"fixture_sha256":plan.fixtures[0].sha256,"lifecycle":report,"qualification":{"frames":512,"clock":plan.scope.clock,"nonblocking":plan.scope.clock=="paced_real_time","workers_completed":true,"metrics":report["metrics"],"audio_evidence":audio}}})));
    artifacts
}

fn host_snapshot(
    directory: &Path,
    index: usize,
    child: Option<u32>,
    elapsed_ns: u64,
) -> (serde_json::Value, Vec<Artifact>) {
    fs::create_dir_all(directory).unwrap();
    let power = "Now drawing from 'AC Power'\n";
    let mut processes = "10 1 1.0 observer\n11 10 3.0 ps\n999999 1 1.0 fixture-server\n".to_owned();
    if let Some(child) = child {
        processes.push_str(&format!(
            "{child} 10 90.0 player\n{} {child} 50.0 decoder\n",
            child + 100_000
        ));
    }
    let thermal = serde_json::to_vec(
        &json!({"source":"NSProcessInfo.thermalState","value":0,"state":"nominal"}),
    )
    .unwrap();
    let mut artifacts = Vec::new();
    let mut roles = Vec::new();
    for (role, name, bytes) in [
        ("power", "power.txt", power.as_bytes()),
        ("thermal", "thermal.json", thermal.as_slice()),
        ("processes", "processes.txt", processes.as_bytes()),
    ] {
        let path = directory.join(format!("{index}-{name}"));
        fs::write(&path, bytes).unwrap();
        let artifact = Artifact::capture(path).unwrap();
        roles.push(json!({"role":role,"path":artifact.path,"sha256":artifact.sha256}));
        artifacts.push(artifact);
    }
    let mut observation = crate::host::snapshot_values(power, 0, &processes, 10, child).unwrap();
    observation["kind"] = json!("host");
    observation["elapsed_ns"] = json!(elapsed_ns);
    observation["artifacts"] = json!(roles);
    (observation, artifacts)
}
