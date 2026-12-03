use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use super::{
    decision::{self, Verdict},
    inputs::Pilot,
    model::{Artifact, Receipt},
    raw,
    test_support::{fixture, fixture_with_iterations, retain},
};

#[test]
fn fewer_criterion_actions_cannot_grant_a_raw_cpu_winner() {
    let fixture =
        fixture_with_iterations(100.0, 100.0, 10, 2, 1).with_primary("benchmark_tree_cpu_ns");
    let decision = decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts);
    assert!(
        decision.is_err(),
        "raw CPU compares different work amounts: {decision:?}"
    );
}

#[test]
fn cpu_efficiency_uses_all_rendered_work_and_never_credits_fewer_iterations() {
    for metric in [
        "benchmark_tree_cpu_ns_per_rendered_frame",
        "benchmark_tree_cpu_ns_per_audio_second",
    ] {
        let fixture = fixture_with_iterations(100.0, 100.0, 10, 2, 1).with_primary(metric);
        let system = &fixture.receipts[0].cases[0].metrics;
        let candidate = &fixture.receipts[1].cases[0].metrics;
        assert_eq!(system["benchmark_rendered_frames"], 11.0 * 2.0 * 512.0);
        assert_eq!(candidate["benchmark_rendered_frames"], 11.0 * 512.0);
        assert_eq!(system[metric], candidate[metric]);
        let decision = decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).unwrap();
        assert_ne!(decision.cases[0].verdict, Verdict::Candidate);
    }
}

#[test]
fn overflowing_rendered_work_cannot_become_a_cpu_efficiency_observation() {
    let mut fixture = fixture(100.0, 100.0, 10);
    rewrite_timing(&mut fixture.receipts[0], |records| {
        for record in records
            .iter_mut()
            .filter(|record| record["kind"] == "action")
        {
            record["report"]["frames"] = u64::MAX.into();
        }
    });
    assert!(
        raw::read(
            &fixture.plan,
            fixture.receipts[0].allocator,
            &fixture.receipts[0].artifacts
        )
        .is_err()
    );
}

#[test]
fn persisted_fractional_cpu_metrics_preserve_exact_receipt_values() {
    let fixture = fixture(100.0, 100.0, 10);
    let receipt = &fixture.receipts[0];
    let retained = serde_json::to_vec(receipt).unwrap();
    let loaded: Receipt = serde_json::from_slice(&retained).unwrap();
    assert_eq!(loaded.cases, receipt.cases);
    raw::revalidate(&fixture.plan, &loaded).unwrap();
}

#[test]
fn paired_decision_requires_a_useful_gain_and_all_resource_guards() {
    let fixture = fixture(80.0, 100.0, 10);
    let audio_digests: BTreeSet<_> = fixture
        .receipts
        .iter()
        .flat_map(|receipt| &receipt.artifacts)
        .filter(|artifact| {
            artifact
                .path
                .extension()
                .is_some_and(|name| name == "f32le")
        })
        .map(|artifact| &artifact.sha256)
        .collect();
    assert_eq!(audio_digests.len(), 1);
    let decision = decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).unwrap();
    assert_eq!(decision.cases[0].verdict, Verdict::Candidate);
    assert!(decision.cases[0].intervals["criterion_mean_ns"].upper_percent < -19.0);
    let value = serde_json::to_value(decision).unwrap();
    assert_eq!(value["scope"]["surface"], "engine");
    assert_eq!(value["shipping_default_changed"], false);
    assert_eq!(value["complete_surface_qualification"], false);
}

#[test]
fn regression_noise_and_insufficient_pairs_never_qualify_the_candidate() {
    for (candidate, guard, pairs, expected) in [
        (120.0, 100.0, 10, Verdict::SystemRetained),
        (80.0, 110.0, 10, Verdict::SystemRetained),
        (99.0, 100.0, 10, Verdict::Inconclusive),
        (80.0, 100.0, 4, Verdict::Inconclusive),
    ] {
        let fixture = fixture(candidate, guard, pairs);
        assert_eq!(
            decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts)
                .unwrap()
                .cases[0]
                .verdict,
            expected
        );
    }
}

#[test]
fn malformed_or_replaced_invocations_reject_instead_of_awarding_a_winner() {
    for fault in 0..10 {
        let mut fixture = fixture(80.0, 100.0, 10);
        let receipts = &mut fixture.receipts;
        match fault {
            0 => {
                receipts.pop();
            }
            1 => receipts[1].ordinal = 0,
            2 => receipts[1].successful = false,
            3 => receipts[1].source_commit = "e".repeat(40),
            4 => receipts[1].plan_sha256 = "e".repeat(64),
            5 => {
                receipts[1].cases[0]
                    .case
                    .parameters
                    .insert("sync".to_owned(), "on".to_owned());
            }
            6 => receipts[1].cases[0].case.boundary.drop = "outside action".to_owned(),
            7 => {
                receipts[1].cases[0]
                    .metrics
                    .remove("timing_render_bridge_worst_ns");
            }
            8 => receipts[1].artifacts.clear(),
            9 => receipts[1].scope.surface = "desktop".to_owned(),
            _ => unreachable!(),
        }
        assert!(
            decision::decide(&fixture.plan, &fixture.digest, receipts).is_err(),
            "accepted fault {fault}"
        );
    }
}

#[test]
fn changed_binaries_or_raw_evidence_are_rejected() {
    let mut fixture = fixture(80.0, 100.0, 10);
    fs::write(&fixture.receipts[0].executable.path, "changed executable").unwrap();
    assert!(decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).is_err());
    fixture.receipts[0].executable =
        Artifact::capture(fixture.receipts[0].executable.path.clone()).unwrap();
    fs::write(
        &fixture.plan.pilot.as_ref().unwrap().path,
        "changed raw pilot",
    )
    .unwrap();
    assert!(decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).is_err());
}

#[test]
fn normalized_costs_cannot_override_retained_raw_samples() {
    let mut fixture = fixture(80.0, 100.0, 10);
    fixture.receipts[1].cases[0]
        .metrics
        .insert("criterion_mean_ns".to_owned(), 1.0);
    let error = decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).unwrap_err();
    assert!(error.to_string().contains("normalized allocator"));
}

#[test]
fn renamed_repetition_cannot_replay_the_same_native_process() {
    let mut fixture = fixture(80.0, 100.0, 10);
    let mut cloned: Receipt =
        serde_json::from_slice(&serde_json::to_vec(&fixture.receipts[0]).unwrap()).unwrap();
    cloned.ordinal = 3;
    cloned.pair = 1;
    fixture.receipts[3] = cloned;
    let error = decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).unwrap_err();
    assert!(error.to_string().contains("replays"));
}

#[test]
fn successful_flag_cannot_hide_a_failed_raw_process_exit() {
    let mut fixture = fixture(80.0, 100.0, 10);
    let os = fixture.receipts[1]
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "os.jsonl")
        })
        .unwrap();
    let mut records: Vec<serde_json::Value> = fs::read_to_string(&os.path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    records.last_mut().unwrap()["exit_code"] = 1.into();
    fs::write(
        &os.path,
        records
            .iter()
            .map(|value| serde_json::to_string(value).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    *os = Artifact::capture(os.path.clone()).unwrap();
    assert!(raw::revalidate(&fixture.plan, &fixture.receipts[1]).is_err());
}

#[test]
fn frozen_plan_rejects_unbalanced_order_and_gains_below_pilot_noise() {
    let mut fixture = fixture(80.0, 100.0, 10);
    fixture.plan.pair_order[1].swap(0, 1);
    assert!(fixture.plan.validate().is_err());
    fixture.plan.pair_order[1].swap(0, 1);
    fixture.plan.noise_floor_percent = 3.0;
    assert!(fixture.plan.validate().is_err());
}

#[test]
fn engine_receipts_cannot_be_relabelled_as_ordinary_surface_evidence() {
    let mut fixture = fixture(80.0, 100.0, 10);
    fixture.plan.scope.surface = "desktop".to_owned();
    for receipt in &mut fixture.receipts {
        receipt.scope.surface = "desktop".to_owned();
    }
    let error = decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("cannot establish ordinary desktop")
    );
}

#[test]
fn nonfinite_or_zero_metrics_cannot_form_a_confidence_interval() {
    let fixture = fixture(80.0, 100.0, 10);
    for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let paired = BTreeMap::from([
            ("criterion_mean_ns".to_owned(), vec![(100.0, invalid); 10]),
            (
                "timing_render_bridge_worst_ns".to_owned(),
                vec![(100.0, 100.0); 10],
            ),
        ]);
        assert!(decision::compare(&fixture.plan, "case", &paired).is_err());
    }
}

#[test]
fn original_pilot_plan_binds_common_build_fixture_and_timing_factors() {
    for factor in 0..6 {
        let mut fixture = fixture(80.0, 100.0, 10);
        match factor {
            0 => fixture.plan.toolchain_sha256 = "e".repeat(64),
            1 => fixture.plan.lock_sha256 = "e".repeat(64),
            2 => fixture.plan.criterion_warmup_seconds = 2.0,
            3 => fixture.plan.sample_size = 20,
            4 => fixture.plan.sample_interval_ms = 20,
            5 => {
                fixture.plan.fixtures = vec![retain(
                    &fixture.directory.path().join("different-fixture.json"),
                    &serde_json::json!({"fixture":"other PCM"}),
                )];
            }
            _ => unreachable!(),
        }
        assert!(
            fixture.plan.verify_inputs().is_err(),
            "accepted changed pilot factor {factor}"
        );
    }
}

#[test]
fn pilot_plan_hash_count_and_independent_raw_runs_cannot_be_rewritten() {
    for fault in 0..4 {
        let mut fixture = fixture(80.0, 100.0, 10);
        let path = fixture.plan.pilot.as_ref().unwrap().path.clone();
        let mut pilot: Pilot = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        match fault {
            0 => pilot.invocations[1].plan_sha256 = "f".repeat(64),
            1 => {
                pilot.invocations.pop();
            }
            2 => {
                let mut clone: Receipt =
                    serde_json::from_slice(&serde_json::to_vec(&pilot.invocations[0]).unwrap())
                        .unwrap();
                clone.ordinal = 1;
                clone.pair = 1;
                pilot.invocations[1] = clone;
            }
            3 => {
                pilot.invocations[1].cases[0]
                    .metrics
                    .insert("criterion_mean_ns".to_owned(), 1.0);
            }
            _ => unreachable!(),
        }
        fixture.plan.pilot = Some(retain(&path, &pilot));
        assert!(
            fixture.plan.verify_inputs().is_err(),
            "accepted rewritten pilot fault {fault}"
        );
    }
}

#[test]
fn bootstrap_pilot_needs_no_preexisting_pilot_and_paired_plan_requires_one() {
    let mut fixture = fixture(80.0, 100.0, 10);
    assert!(fixture.plan.verify_inputs().is_ok());
    fixture.plan.pilot = None;
    assert!(fixture.plan.validate_pilot().is_ok());
    assert!(fixture.plan.verify_pilot_inputs().is_ok());
    assert!(fixture.plan.validate().is_err());
}

#[test]
fn unique_os_records_cannot_reuse_favorable_timing_samples() {
    let mut fixture = fixture(80.0, 100.0, 10);
    let source = fixture.receipts[1]
        .artifacts
        .iter()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "sample.json")
        })
        .unwrap();
    let bytes = fs::read(&source.path).unwrap();
    let source_rows = fixture.receipts[1]
        .artifacts
        .iter()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "observations.jsonl")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "timing")
        })
        .unwrap();
    let mut rows: Vec<serde_json::Value> = fs::read_to_string(&source_rows.path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let target_rows = fixture.receipts[2]
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "observations.jsonl")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "timing")
        })
        .unwrap();
    let actual: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&target_rows.path)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    for row in &mut rows {
        row["process_id"] = actual["process_id"].clone();
    }
    fs::write(
        &target_rows.path,
        rows.iter()
            .map(|row| serde_json::to_string(row).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    *target_rows = Artifact::capture(target_rows.path.clone()).unwrap();
    let target = fixture.receipts[2]
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "sample.json")
        })
        .unwrap();
    fs::write(&target.path, bytes).unwrap();
    *target = Artifact::capture(target.path.clone()).unwrap();
    fixture.receipts[2].cases = raw::read(
        &fixture.plan,
        fixture.receipts[2].allocator,
        &fixture.receipts[2].artifacts,
    )
    .unwrap()
    .cases;
    assert!(raw::revalidate(&fixture.plan, &fixture.receipts[2]).is_ok());
    assert!(
        decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts)
            .unwrap_err()
            .to_string()
            .contains("replays timing samples")
    );
}

#[test]
fn diagnostic_owner_records_cannot_borrow_another_invocations_audio() {
    let mut fixture = fixture(80.0, 100.0, 10);
    let source = fixture.receipts[1]
        .artifacts
        .iter()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "observations.jsonl")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "oracle")
        })
        .unwrap();
    let bytes = fs::read(&source.path).unwrap();
    let audio = fixture.receipts[1]
        .artifacts
        .iter()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "audio.json")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "oracle")
        })
        .unwrap()
        .clone();
    let target = fixture.receipts[2]
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "observations.jsonl")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "oracle")
        })
        .unwrap();
    fs::write(&target.path, bytes).unwrap();
    *target = Artifact::capture(target.path.clone()).unwrap();
    fixture.receipts[2].artifacts.push(audio);
    let error = raw::revalidate(&fixture.plan, &fixture.receipts[2])
        .err()
        .unwrap();
    assert!(error.to_string().contains("namespace"));
}

#[test]
fn permissive_host_summaries_cannot_hide_battery_thermal_or_competing_cpu() {
    for fault in 0..3 {
        let mut fixture = fixture(80.0, 100.0, 10);
        let name = ["0-power.txt", "0-thermal.json", "0-processes.txt"][fault];
        let raw = fixture.receipts[0]
            .artifacts
            .iter_mut()
            .find(|artifact| artifact.path.file_name().is_some_and(|file| file == name))
            .unwrap();
        let bytes = match fault {
            0 => b"Now drawing from 'Battery Power'\n".to_vec(),
            1 => serde_json::to_vec(&serde_json::json!({"source":"NSProcessInfo.thermalState","value":2,"state":"serious"})).unwrap(),
            2 => b"10 1 1.0 observer\n1000 10 90.0 player\n999999 1 500.0 compiler\n".to_vec(),
            _ => unreachable!(),
        };
        fs::write(&raw.path, bytes).unwrap();
        *raw = Artifact::capture(raw.path.clone()).unwrap();
        let changed = raw.clone();
        rewrite_os(&mut fixture.receipts[0], |records| {
            for record in records.iter_mut().filter(|record| record["kind"] == "host") {
                for role in record["artifacts"].as_array_mut().unwrap() {
                    if role["path"] == serde_json::to_value(&changed.path).unwrap() {
                        role["sha256"] = changed.sha256.clone().into();
                    }
                }
            }
        });
        assert!(
            raw::revalidate(&fixture.plan, &fixture.receipts[0]).is_err(),
            "accepted false host summary {fault}"
        );
    }
}

#[test]
fn raw_host_artifact_roles_must_be_complete_and_unique() {
    for duplicate in [false, true] {
        let mut fixture = fixture(80.0, 100.0, 10);
        rewrite_os(&mut fixture.receipts[0], |records| {
            let roles = records[1]["artifacts"].as_array_mut().unwrap();
            if duplicate {
                roles[1]["role"] = "power".into();
            } else {
                roles.pop();
            }
        });
        assert!(raw::revalidate(&fixture.plan, &fixture.receipts[0]).is_err());
    }
}

#[test]
fn reaped_child_during_host_snapshot_is_admitted_only_after_live_sampling() {
    let mut fixture = fixture(80.0, 100.0, 10);
    rewrite_os(&mut fixture.receipts[0], |records| {
        records
            .iter_mut()
            .rev()
            .find(|record| record["kind"] == "host")
            .unwrap()["child_pid"] = 1000.into();
    });
    assert!(raw::revalidate(&fixture.plan, &fixture.receipts[0]).is_ok());
    rewrite_os(&mut fixture.receipts[0], |records| {
        records.last_mut().unwrap()["child_wall_ns"] = 180_000_000.into();
    });
    assert!(raw::revalidate(&fixture.plan, &fixture.receipts[0]).is_err());
}

#[test]
fn allocation_and_oracle_processing_costs_cannot_replace_primary_timing() {
    let mut fixture = fixture(80.0, 100.0, 10);
    for role in ["allocation", "oracle"] {
        rewrite_owner(&mut fixture.receipts[1], role, |owner| {
            owner["lifecycle"]["metrics"]["render_bridge_worst_ns"] = 999_999.into();
            owner["qualification"]["metrics"]["render_bridge_worst_ns"] = 999_999.into();
            owner["lifecycle"]["render_call_duration_ns"] = serde_json::json!([999_999]);
        });
    }
    fixture.receipts[1].cases = raw::read(
        &fixture.plan,
        fixture.receipts[1].allocator,
        &fixture.receipts[1].artifacts,
    )
    .unwrap()
    .cases;
    assert_eq!(
        fixture.receipts[1].cases[0].metrics["timing_render_bridge_worst_ns"],
        100.0
    );
    assert!(decision::decide(&fixture.plan, &fixture.digest, &fixture.receipts).is_ok());
}

#[test]
fn batch_and_action_records_must_match_actual_criterion_samples() {
    let mut fixture = fixture(80.0, 100.0, 10);
    rewrite_timing(&mut fixture.receipts[1], |rows| {
        rows.iter_mut()
            .find(|row| row["kind"] == "action" && row["batch_index"] == 1)
            .unwrap()["elapsed_ns"] = 1.into();
    });
    assert!(raw::revalidate(&fixture.plan, &fixture.receipts[1]).is_err());
}

#[test]
fn warmup_costs_are_retained_but_do_not_become_measured_guard_values() {
    let mut fixture = fixture(80.0, 100.0, 10);
    rewrite_timing(&mut fixture.receipts[1], |rows| {
        for row in rows.iter_mut().filter(|row| row["batch_index"] == 0) {
            if row["kind"] == "action" {
                row["elapsed_ns"] = 20_000_000.into();
                row["report"]["metrics"]["render_bridge_worst_ns"] = 11_000_000.into();
                row["report"]["render_call_duration_ns"] = serde_json::json!([11_000_000]);
                row["render_deadline"]["worst_ns"] = 11_000_000.into();
                row["render_deadline"]["passed"] = false.into();
            } else if row["kind"] == "batch" {
                row["returned_elapsed_ns"] = 20_000_000.into();
            }
        }
    });
    fixture.receipts[1].cases = raw::read(
        &fixture.plan,
        fixture.receipts[1].allocator,
        &fixture.receipts[1].artifacts,
    )
    .unwrap()
    .cases;
    assert_eq!(
        fixture.receipts[1].cases[0].metrics["timing_render_bridge_worst_ns"],
        100.0
    );
    assert_eq!(
        fixture.receipts[1].cases[0].metrics["timing_warmup_batches"],
        1.0
    );
}

#[test]
fn missing_or_failed_independent_pcm_oracle_prevents_a_verdict() {
    let mut fixture = fixture(80.0, 100.0, 10);
    let audio = fixture.receipts[1]
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "audio.json")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "oracle")
        })
        .unwrap();
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(&audio.path).unwrap()).unwrap();
    value["passed"] = false.into();
    *audio = retain(&audio.path, &value);
    let changed = audio.clone();
    rewrite_owner(&mut fixture.receipts[1], "oracle", |owner| {
        owner["qualification"]["audio_evidence"] = serde_json::to_value(changed).unwrap();
    });
    assert!(
        raw::read(
            &fixture.plan,
            fixture.receipts[1].allocator,
            &fixture.receipts[1].artifacts
        )
        .is_err()
    );
}

#[test]
fn controller_memory_cannot_satisfy_missing_actual_worker_samples() {
    let mut fixture = fixture(80.0, 100.0, 10);
    rewrite_os(&mut fixture.receipts[1], |records| {
        records.retain(|record| record["kind"] != "descendant_sample");
        records.last_mut().unwrap()["descendant_samples"] = 0.into();
    });
    assert!(
        raw::read(
            &fixture.plan,
            fixture.receipts[1].allocator,
            &fixture.receipts[1].artifacts
        )
        .is_err()
    );
}

#[test]
fn native_command_must_match_the_frozen_criterion_invocation() {
    let mut fixture = fixture(80.0, 100.0, 10);
    rewrite_os(&mut fixture.receipts[0], |records| {
        records[0]["command"][4] = "different/case".into();
    });
    assert!(raw::revalidate(&fixture.plan, &fixture.receipts[0]).is_err());
}

#[test]
fn native_final_observation_is_required_and_must_follow_exit() {
    for mode in [
        "missing",
        "zero_peak",
        "before_exit",
        "duplicate",
        "incomplete",
    ] {
        let mut fixture = fixture(80.0, 100.0, 10);
        rewrite_os(&mut fixture.receipts[0], |records| {
            let index = records
                .iter()
                .position(|record| record["phase"] == "final_after_exit_before_reap")
                .unwrap();
            match mode {
                "missing" => {
                    records.remove(index);
                    records.last_mut().unwrap()["samples"] = 1.into();
                }
                "zero_peak" => records[index]["lifetime_peak_physical_footprint_bytes"] = 0.into(),
                "before_exit" => records[index]["elapsed_ns"] = 119_000_000.into(),
                "duplicate" => records.insert(index, records[index].clone()),
                "incomplete" => records.last_mut().unwrap()["observations_complete"] = false.into(),
                _ => unreachable!(),
            }
        });
        assert!(
            raw::revalidate(&fixture.plan, &fixture.receipts[0]).is_err(),
            "{mode}"
        );
    }
}

#[test]
fn native_cpu_names_cannot_conflate_process_and_wait4_scopes() {
    let mut fixture = fixture(80.0, 100.0, 10);
    rewrite_os(&mut fixture.receipts[0], |records| {
        records.last_mut().unwrap()["wait4_cpu_scope"] = "sampled process only".into();
    });
    assert!(raw::revalidate(&fixture.plan, &fixture.receipts[0]).is_err());
}

fn rewrite_timing(receipt: &mut Receipt, change: impl FnOnce(&mut Vec<serde_json::Value>)) {
    let artifact = receipt
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "observations.jsonl")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == "timing")
        })
        .unwrap();
    let mut rows = fs::read_to_string(&artifact.path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    change(&mut rows);
    fs::write(
        &artifact.path,
        rows.iter()
            .map(|row| serde_json::to_string(row).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    *artifact = Artifact::capture(artifact.path.clone()).unwrap();
}

fn rewrite_owner(receipt: &mut Receipt, role: &str, change: impl FnOnce(&mut serde_json::Value)) {
    let artifact = receipt
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "observations.jsonl")
                && artifact
                    .path
                    .parent()
                    .and_then(|path| path.file_name())
                    .is_some_and(|name| name == role)
        })
        .unwrap();
    let mut row: serde_json::Value =
        serde_json::from_slice(&fs::read(&artifact.path).unwrap()).unwrap();
    change(&mut row["observation"]);
    *artifact = retain(&artifact.path, &row);
}

fn rewrite_os(receipt: &mut Receipt, change: impl FnOnce(&mut Vec<serde_json::Value>)) {
    let os = receipt
        .artifacts
        .iter_mut()
        .find(|artifact| {
            artifact
                .path
                .file_name()
                .is_some_and(|name| name == "os.jsonl")
        })
        .unwrap();
    let mut records: Vec<serde_json::Value> = fs::read_to_string(&os.path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    change(&mut records);
    fs::write(
        &os.path,
        records
            .iter()
            .map(|record| serde_json::to_string(record).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    *os = Artifact::capture(os.path.clone()).unwrap();
}
