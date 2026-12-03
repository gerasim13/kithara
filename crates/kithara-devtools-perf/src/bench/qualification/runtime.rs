use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use serde_json::json;

use super::{
    super::{command::Log, executable::Binary, result::AllocatorPolicy},
    model::{Artifact, Plan, write_json},
};

pub(super) fn preflight(
    binary: &Binary,
    plan: &Plan,
    policy: AllocatorPolicy,
    directory: &Path,
    log: &mut Log,
) -> Result<(Vec<u8>, Vec<Artifact>)> {
    ensure!(
        cfg!(target_os = "macos"),
        "allocator loaded-image qualification currently requires macOS"
    );
    let directory = directory.join("runtime");
    fs::create_dir(&directory)?;
    let observations = directory.join("observations.jsonl");
    let mut command = binary.test_command(&plan.filter, &directory);
    let executable = PathBuf::from(command.get_program());
    let library_paths = command
        .get_envs()
        .find(|(name, _)| *name == "DYLD_FALLBACK_LIBRARY_PATH")
        .and_then(|(_, value)| value)
        .context("benchmark loader environment unavailable")?;
    let ordered_paths: Vec<_> = env::split_paths(library_paths).collect();
    command
        .env("DYLD_PRINT_LIBRARIES", "1")
        .env("KITHARA_BENCH_TIMING_OBSERVATIONS", &observations)
        .env_remove("KITHARA_FULL_CYCLE_PCM")
        .env_remove("KITHARA_BENCH_OBSERVATIONS");
    let output = log.output(&mut command, false)?;
    let loaded_path = directory.join("loaded-images.stderr");
    fs::write(&loaded_path, &output.stderr)?;
    let mut pids = BTreeSet::new();
    for line in fs::read_to_string(&observations)
        .context("untimed preflight worker witness unavailable")?
        .lines()
    {
        let record: serde_json::Value = serde_json::from_str(line)?;
        ensure!(
            record["identity"] == plan.cases[0].id
                && record["inner_backend"] == policy.inner_backend(),
            "untimed loader witness case/backend mismatch"
        );
        pids.insert(
            record["process_id"]
                .as_u64()
                .context("untimed worker PID unavailable")?,
        );
    }
    ensure!(
        pids.len() == 1,
        "untimed preflight did not identify exactly one benchmark worker"
    );
    let worker = *pids
        .first()
        .context("untimed benchmark worker unavailable")?;
    let loaded = loaded_images(&output.stderr, worker)?;
    let otool = log.output(Command::new("otool").arg("-L").arg(&executable), true)?;
    let otool_path = directory.join("otool-L.txt");
    fs::write(&otool_path, otool.stdout)?;
    let os = log.output(&mut Command::new("sw_vers"), true)?;
    let os_path = directory.join("os-build.txt");
    fs::write(&os_path, os.stdout)?;
    let mut artifacts = vec![
        Artifact::capture(loaded_path)?,
        Artifact::capture(otool_path)?,
        Artifact::capture(os_path)?,
        Artifact::capture(observations)?,
    ];
    let mut images = Vec::new();
    for (index, (uuid, path)) in loaded.into_iter().enumerate() {
        let system = path.starts_with("/System") || path.starts_with("/usr/lib");
        let retained = if system {
            None
        } else if path.canonicalize()? == executable.canonicalize()? {
            Some(Artifact::capture(executable.clone())?)
        } else {
            ensure!(
                fs::metadata(&path)?.is_file(),
                "observed non-system image is not a regular file"
            );
            let destination = directory.join(format!("image-{index:04}"));
            fs::create_dir(&destination)?;
            let destination = destination.join(
                path.file_name()
                    .context("loaded image filename unavailable")?,
            );
            fs::copy(&path, &destination)?;
            let retained = Artifact::capture(destination)?;
            artifacts.push(retained.clone());
            Some(retained)
        };
        images.push(json!({"uuid":uuid,"observed_path":path,"system_or_cache_image":system,"retained":retained}));
    }
    let manifest = directory.join("manifest.json");
    write_json(
        &manifest,
        &json!({"schema_version":1,"scope":"required untimed preflight worker; not the primary timing loaded-image map","worker_pid":worker,"allocator_policy":policy,"case":plan.cases[0],"library_environment":{"variable":"DYLD_FALLBACK_LIBRARY_PATH","ordered_paths":ordered_paths},"raw":artifacts,"loaded_images":images}),
    )?;
    artifacts.push(Artifact::capture(manifest)?);
    Ok((output.stdout, artifacts))
}

fn loaded_images(stderr: &[u8], worker: u64) -> Result<Vec<(String, PathBuf)>> {
    let text = std::str::from_utf8(stderr).context("dyld loaded-image map is not UTF-8")?;
    let prefix = format!("dyld[{worker}]:");
    let mut seen = BTreeSet::new();
    let mut images = Vec::new();
    for line in text.lines().filter_map(|line| line.strip_prefix(&prefix)) {
        let (uuid, path) = line
            .trim()
            .strip_prefix('<')
            .and_then(|line| line.split_once('>'))
            .context("unsupported dyld UUID/path record")?;
        ensure!(
            uuid.bytes().filter(|byte| *byte != b'-').count() == 32
                && uuid
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'),
            "dyld image UUID unavailable"
        );
        let path = PathBuf::from(path.trim_start());
        ensure!(path.is_absolute(), "dyld image path is not absolute");
        if seen.insert((uuid.to_owned(), path.clone())) {
            images.push((uuid.to_owned(), path));
        }
    }
    ensure!(
        !images.is_empty(),
        "actual benchmark worker loaded-image observation unavailable"
    );
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_map_selects_actual_worker_and_requires_native_uuid_paths() {
        let raw = b"dyld[10]: <AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE> /controller\ndyld[20]: <11111111-2222-3333-4444-555555555555> /actual/lib.dylib\n";
        let images = loaded_images(raw, 20).unwrap();
        assert_eq!(
            images,
            vec![(
                "11111111-2222-3333-4444-555555555555".to_owned(),
                PathBuf::from("/actual/lib.dylib")
            )]
        );
        assert!(loaded_images(raw, 30).is_err());
        assert!(loaded_images(b"dyld[20]: without UUID", 20).is_err());
    }
}
