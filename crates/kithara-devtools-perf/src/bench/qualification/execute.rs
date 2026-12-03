use std::{collections::BTreeSet, fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use kithara_devtools_context::Ctx;
use tempfile::Builder;

use super::{
    super::{
        command::{Log, sha256},
        executable::{Binary, build, callback_ids},
        result::AllocatorPolicy,
        source::{Target, checkout, metadata, select},
    },
    decision,
    inputs::Pilot,
    model::{Artifact, CaseSample, Execution, Plan, Receipt, write_json},
    runtime,
};

struct BuiltArm {
    allocator: AllocatorPolicy,
    binary: Binary,
    artifact: Artifact,
    target: Target,
    runtime_artifacts: Vec<Artifact>,
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    SystemPilot,
    Paired,
}

impl Mode {
    fn verify_inputs(self, plan: &Plan) -> Result<()> {
        match self {
            Self::SystemPilot => plan.verify_pilot_inputs(),
            Self::Paired => plan.verify_inputs(),
        }
    }
}

pub(super) fn run(
    ctx: &Ctx,
    plan: &Plan,
    raw: &[u8],
    directory: &Path,
    observer: &Path,
    mode: Mode,
) -> Result<()> {
    verify_host(plan)?;
    mode.verify_inputs(plan)?;
    fs::create_dir(directory).context("allocator evidence directory must be new")?;
    let directory = directory.canonicalize()?;
    fs::write(directory.join("plan.json"), raw)?;
    fs::create_dir(directory.join("receipts"))?;
    let mut log = Log::create_new(&directory.join("build.log"))?;
    check_source(ctx, plan, &mut log)?;
    let source = checkout(
        directory.join("source"),
        ctx.root
            .to_str()
            .context("qualification repository path is not UTF-8")?,
        &plan.source_commit,
        &mut log,
    )?;
    let rustc = log.output(
        Command::new(ctx.config.tools.program("rustc"))
            .arg("-vV")
            .current_dir(&ctx.root),
        true,
    )?;
    ensure!(
        sha256(&rustc.stdout) == plan.toolchain_sha256,
        "allocator compiler identity differs from frozen plan"
    );
    ensure!(
        sha256(&fs::read(ctx.root.join("Cargo.lock"))?) == plan.lock_sha256,
        "allocator lockfile identity differs from frozen plan"
    );
    fs::write(directory.join("rustc-vv.txt"), rustc.stdout)?;
    let observer = Artifact::capture(observer.canonicalize()?)?;
    write_json(&directory.join("observer.json"), &observer)?;
    let target_root = ctx.metadata()?.target_directory.as_std_path();
    fs::create_dir_all(target_root)?;
    let build_scratch = Builder::new()
        .prefix("allocator-build-")
        .tempdir_in(target_root)?;
    let binaries = build_arms(
        ctx,
        plan,
        mode,
        &source,
        &directory,
        build_scratch.path(),
        &mut log,
    )?;
    let digest = sha256(raw);
    let orders = match mode {
        Mode::SystemPilot => vec![vec![AllocatorPolicy::System]; plan.pilot_runs],
        Mode::Paired => plan.pair_order.iter().map(|pair| pair.to_vec()).collect(),
    };
    let mut pilot_receipts = Vec::new();
    for (pair, order) in orders.iter().enumerate() {
        for (position, allocator) in order.iter().enumerate() {
            check_source(ctx, plan, &mut log)?;
            mode.verify_inputs(plan)?;
            observer.verify()?;
            let BuiltArm {
                binary,
                artifact,
                target,
                runtime_artifacts,
                ..
            } = binaries
                .iter()
                .find(|arm| arm.allocator == *allocator)
                .context("missing allocator binary")?;
            ensure!(
                binary.digest()? == artifact.sha256,
                "executed allocator binary differs from retained artifact"
            );
            let ordinal = match mode {
                Mode::SystemPilot => pair,
                Mode::Paired => pair * 2 + position,
            };
            let invocation = directory.join(format!("invocation-{ordinal:04}"));
            fs::create_dir(&invocation)?;
            let mut invocation_log = Log::create_new(&invocation.join("output.log"))?;
            let mut receipt = Receipt {
                ordinal,
                pair,
                allocator: *allocator,
                source_commit: plan.source_commit.clone(),
                plan_sha256: digest.clone(),
                executable: artifact.clone(),
                scope: plan.scope.clone(),
                successful: false,
                error: None,
                cases: Vec::new(),
                artifacts: Vec::new(),
            };
            let result = collect(
                binary,
                plan,
                &observer.path,
                *allocator,
                &invocation,
                &mut invocation_log,
            )
            .and_then(|cases| {
                artifact.verify()?;
                ensure!(
                    binary.digest()? == artifact.sha256,
                    "executed allocator binary changed during measurement"
                );
                check_source(ctx, plan, &mut invocation_log)?;
                mode.verify_inputs(plan)?;
                receipt.cases = cases;
                Ok(())
            });
            invocation_log.finish()?;
            receipt.successful = result.is_ok();
            receipt.error = result.as_ref().err().map(|error| format!("{error:#}"));
            receipt.artifacts = artifacts(&invocation)?;
            receipt.artifacts.push(Artifact::capture(
                directory.join(allocator.as_str()).join("cargo.json"),
            )?);
            receipt.artifacts.extend(runtime_artifacts.iter().cloned());
            write_json(
                &directory
                    .join("receipts")
                    .join(format!("{ordinal:04}.json")),
                &receipt,
            )?;
            result.with_context(|| {
                format!(
                    "allocator pair {pair} {} failed; retained {}",
                    allocator.as_str(),
                    invocation.display()
                )
            })?;
            log.line(&format!(
                "Completed pair {pair} {} ({})",
                allocator.as_str(),
                target.id()
            ))?;
            if matches!(mode, Mode::SystemPilot) {
                pilot_receipts.push(receipt);
            }
        }
    }
    finish(&directory, mode, pilot_receipts, &mut log)
}

fn verify_host(plan: &Plan) -> Result<()> {
    ensure!(
        plan.scope.surface == "engine",
        "benchmark execution only establishes engine scope; ordinary app/Swift evidence requires its actual surface driver"
    );
    ensure!(
        plan.cases.len() == 1,
        "OS process costs require one individually selected case per allocator plan"
    );
    ensure!(
        plan.scope.platform == std::env::consts::OS
            && plan.scope.architecture == std::env::consts::ARCH
            && plan.scope.profile == "bench_strip_none",
        "allocator plan does not describe this benchmark host/profile"
    );
    ensure!(
        [
            "KITHARA_BENCH_OBSERVATIONS",
            "KITHARA_BENCH_TIMING_OBSERVATIONS",
            "KITHARA_FULL_CYCLE_PCM",
            "CRITERION_DEBUG",
            "DYLD_PRINT_LIBRARIES"
        ]
        .into_iter()
        .all(|name| std::env::var_os(name).is_none()),
        "qualification must not inherit diagnostic capture"
    );
    Ok(())
}

fn build_arms(
    ctx: &Ctx,
    plan: &Plan,
    mode: Mode,
    source: &Path,
    directory: &Path,
    scratch: &Path,
    log: &mut Log,
) -> Result<Vec<BuiltArm>> {
    let source_metadata = metadata(source, ctx.config.tools.program("cargo"))?;
    let mut binaries = Vec::new();
    let mut common_features = None;
    let mut common_package = None;
    let mut arms = vec![(AllocatorPolicy::System, &plan.system_target)];
    if matches!(mode, Mode::Paired) {
        arms.push((AllocatorPolicy::Mimalloc, &plan.mimalloc_target));
    }
    for (allocator, selector) in arms {
        let mut targets = select(&source_metadata, selector)?;
        let target = targets.pop().context("allocator target was not found")?;
        ensure!(
            target.features == plan.scope.features,
            "allocator build features differ from frozen plan"
        );
        if let Some(expected) = &common_package {
            ensure!(
                &target.package == expected,
                "allocator variants must use the same owning benchmark package"
            );
        } else {
            common_package = Some(target.package.clone());
        }
        if let Some(expected) = &common_features {
            ensure!(
                &target.features == expected,
                "allocator arms have different non-allocator features"
            );
        } else {
            common_features = Some(target.features.clone());
        }
        let root = directory.join(allocator.as_str());
        fs::create_dir(&root)?;
        let binary = build(
            source,
            &target,
            scratch,
            ctx,
            Some(&root.join("cargo.json")),
            log,
        )?;
        let retained = root.join("executable");
        binary.retain(&retained)?;
        let binary = binary.relocated(&retained)?;
        let artifact = Artifact::capture(retained)?;
        let preflight = root.join("preflight");
        fs::create_dir(&preflight)?;
        let (ids, listing) = binary.ids(&plan.filter, &preflight, log)?;
        let expected: BTreeSet<_> = plan.cases.iter().map(|case| case.id.clone()).collect();
        ensure!(
            ids.iter().cloned().collect::<BTreeSet<_>>() == expected,
            "allocator target inventory differs from frozen cases"
        );
        fs::write(preflight.join("list.txt"), listing)?;
        let mut runtime_artifacts = Vec::new();
        for warmup in 0..plan.warmup_runs {
            let output = if warmup == 0 {
                let (output, artifacts) =
                    runtime::preflight(&binary, plan, allocator, &preflight, log)?;
                runtime_artifacts = artifacts;
                output
            } else {
                binary.test(&plan.filter, &preflight, log)?
            };
            ensure!(
                callback_ids(&output)? == ids,
                "allocator warmup did not execute the declared cases"
            );
            fs::write(preflight.join(format!("warmup-{warmup}.txt")), output)?;
        }
        binaries.push(BuiltArm {
            allocator,
            binary,
            artifact,
            target,
            runtime_artifacts,
        });
    }
    Ok(binaries)
}

fn finish(directory: &Path, mode: Mode, pilot_receipts: Vec<Receipt>, log: &mut Log) -> Result<()> {
    match mode {
        Mode::SystemPilot => {
            write_json(
                &directory.join("pilot.json"),
                &Pilot {
                    schema_version: 1,
                    plan: Artifact::capture(directory.join("plan.json"))?,
                    invocations: pilot_receipts,
                },
            )?;
            log.line(&format!(
                "System pilot: {}; freeze paired decision settings before candidate execution",
                directory.join("pilot.json").display()
            ))
        }
        Mode::Paired => {
            let decision = decision::read(directory)?;
            write_json(&directory.join("decision.json"), &decision)?;
            log.line(&format!(
                "Allocator decisions: {}",
                directory.join("decision.json").display()
            ))
        }
    }
}

fn check_source(ctx: &Ctx, plan: &Plan, log: &mut Log) -> Result<()> {
    let head = log.output(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&ctx.root),
        true,
    )?;
    ensure!(
        std::str::from_utf8(&head.stdout)?.trim() == plan.source_commit,
        "allocator source changed"
    );
    let status = log.output(
        Command::new("git")
            .args(["status", "--porcelain", "--untracked-files=no"])
            .current_dir(&ctx.root),
        true,
    )?;
    ensure!(
        status.stdout.is_empty(),
        "allocator qualification requires an unchanged committed source tree"
    );
    Ok(())
}

fn collect(
    binary: &Binary,
    plan: &Plan,
    observer: &Path,
    policy: AllocatorPolicy,
    directory: &Path,
    log: &mut Log,
) -> Result<Vec<CaseSample>> {
    let timing = directory.join("timing");
    fs::create_dir(&timing)?;
    let pid = measure(binary, plan, observer, &timing, log)?;
    retain_execution(binary, "primary_timing", &timing, pid)?;
    for (role, name, pcm) in [
        ("primary_allocation", "allocation", false),
        ("independent_audio_oracle", "oracle", true),
    ] {
        let namespace = directory.join(name);
        fs::create_dir(&namespace)?;
        let mut command = binary.allocation_command(
            &plan.filter,
            &namespace.join("allocation.json"),
            &namespace.join("allocation.md"),
            &namespace.join("observations.jsonl"),
            &namespace,
        );
        command
            .env_remove("KITHARA_BENCH_TIMING_OBSERVATIONS")
            .env_remove("DYLD_PRINT_LIBRARIES");
        if pcm {
            let output = namespace.join("pcm");
            fs::create_dir(&output)?;
            command.env("KITHARA_FULL_CYCLE_PCM", output);
        } else {
            command.env_remove("KITHARA_FULL_CYCLE_PCM");
        }
        let (pid, _) = log.output_observed(&mut command, false)?;
        retain_execution(binary, role, &namespace, pid)?;
    }
    Ok(super::raw::read(plan, policy, &artifacts(directory)?)?.cases)
}

fn retain_execution(binary: &Binary, role: &str, namespace: &Path, pid: u32) -> Result<()> {
    let command = binary.command(namespace);
    let executable = Artifact::capture(Path::new(command.get_program()).to_path_buf())?;
    write_json(
        &namespace.join("execution.json"),
        &Execution {
            schema_version: 1,
            role: role.to_owned(),
            launcher_pid: pid,
            executable,
            namespace: namespace.canonicalize()?,
        },
    )
}

fn measure(
    binary: &Binary,
    plan: &Plan,
    observer: &Path,
    directory: &Path,
    log: &mut Log,
) -> Result<u32> {
    let benchmark = binary.command(directory);
    let mut command = Command::new(observer);
    command
        .args(["measure-child", "--memory-samples"])
        .arg(directory.join("os.jsonl"))
        .arg("--sample-interval-ms")
        .arg(plan.sample_interval_ms.to_string())
        .arg("--")
        .arg(benchmark.get_program())
        .args(plan.criterion_arguments());
    command.current_dir(
        benchmark
            .get_current_dir()
            .context("benchmark working directory")?,
    );
    for (name, value) in benchmark.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    command
        .env_remove("KITHARA_BENCH_OBSERVATIONS")
        .env_remove("KITHARA_FULL_CYCLE_PCM")
        .env_remove("DYLD_PRINT_LIBRARIES")
        .env(
            "KITHARA_BENCH_TIMING_OBSERVATIONS",
            directory.join("observations.jsonl"),
        );
    let (pid, _) = log.output_observed(&mut command, false)?;
    Ok(pid)
}

fn artifacts(directory: &Path) -> Result<Vec<Artifact>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        ensure!(!kind.is_symlink(), "allocator evidence contains a symlink");
        if kind.is_dir() {
            found.extend(artifacts(&entry.path())?);
        } else if kind.is_file() {
            found.push(Artifact::capture(entry.path())?);
        }
    }
    found.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(found)
}
