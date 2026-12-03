<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-perf.svg)](https://crates.io/crates/kithara-devtools-perf)
[![docs.rs](https://docs.rs/kithara-devtools-perf/badge.svg)](https://docs.rs/kithara-devtools-perf)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-perf

Performance suite execution, benchmark dispatch/pre-flight, slow-test ranking, and baseline comparison.

## Usage

Consumed by `kithara-devtools` (`just perf` and `just perf compare`).

```sh
just perf run
just perf suite
just perf compare
```

Runs perf targets and prints suite timings, slow-test rankings, or allocation baseline deltas.

Select the underlying allocator explicitly when collecting a candidate report:

```sh
just perf bench run --bench-target kithara-effects:feedback_delay_mimalloc \
  --bench-mode allocation --bench-allocator-policy mimalloc
```

Candidate reports require a matching selection observation for every case.
`alloc-disabler` and `counting` retain their System backend; their guard and
live/peak observations cannot be attributed to mimalloc. Observation payloads
must be JSON objects, with unique keys at every depth. Repeated owner fields
across records also reject rather than replacing an earlier observation.

Run a frozen allocator experiment through the same benchmark entrypoint:

```sh
just perf bench qualify pilot --plan /absolute/pilot-plan.json \
  --data-dir /absolute/new-pilot-directory --observer /absolute/xtask
just perf bench qualify run --plan /absolute/frozen-plan.json \
  --data-dir /absolute/new-evidence-directory --observer /absolute/xtask
just perf bench qualify report --data-dir /absolute/new-evidence-directory
```

Plans bind one engine case, exact source/build/fixture identities, an independent
System-only pilot, balanced pair order, sampling, confidence and host policy.
The observer is the existing `xtask measure-child` binary. Evidence directories
must be new. Raw Criterion, allocation, independent audio, native CPU/memory and
host records remain separate and are revalidated when reporting. Changed,
missing, failed, duplicated or replayed evidence prevents qualification.

CPU decisions use all verified rendered work, including warmup and calibration;
raw process CPU totals cannot rank different iteration counts. Logical heap and
OS footprint retain their distinct meanings. Untimed preflight retains the real
worker's loaded-image evidence. The current runner requires engine scope and
the symbol-preserving `bench_strip_none` profile. A case verdict grants no
ordinary desktop/Swift acceptance or shipping-default change; those require
their corresponding surface evidence.

## Key Types

- `PerfArgs` and `run`: CLI arguments and execution entry point for performance suites.
- `compare::PerfCompareArgs`: Arguments for allocation-regression comparisons.
