---
name: verify-auto-model
description: Check Forge Auto's model ladder and turn transitions after changes to model selection or task lifecycle.
---

## TLA+ model check

From the repository root, with Java 21 available:

```sh
sh scripts/verify-auto-model-tla.sh
```

The runner downloads and checksum-verifies the TLA+ v1.8.0 release jar. Set
`TLA2TOOLS_JAR` to reuse the same jar offline, or `JAVA` to select a Java binary.

[AutoModel.tla](../verification/auto-model/AutoModel.tla) checks all reachable
states for up to four fresh tasks and ladders of one to six rungs. TLC found
2061 distinct states. It checks valid rung selection, movement after success
and work failure, no escalation on neutral outcomes, progress preservation
across interruption, and that recovery leaves the ladder and the task alone.
A later start must use a fresh task ID in the model.

`Start` abstracts `transition_to_new_task` in `session/tasks.rs` and
`AutoController::on_turn_start` in `models/auto.rs`. `Finish` abstracts
`TurnEnd::of` and `AutoModel::after_turn`; `Restart` abstracts reopening the
persisted Auto state without an in-flight selection; `Recover` abstracts
`recover_auto_model` and the `run_model_step_with_stream` retry in `stream.rs`
(at most one recovery per task, only before any stream event, only for an
eligible rejection). Paths are relative to `crates/forge-core/src`.

The model assumes Auto remains enabled and persistence succeeds. `eligible`
and `streamed` are free choices in the model, so the checks cover the guards,
not the HTTP status list, cancellation, manual-tier and fallback-selection
checks: those live in `stream.rs` and `auto.rs` and are covered by the Rust
tests below (`auto_recovers_from_rate_limits_and_rejections_but_not_outages`,
`auto_does_not_retry_after_a_streamed_delta`, `auto_stops_after_one_failed_fallback`).
The model does not verify provider availability or equivalence to Rust.

## Rust implementation check

Run from the repository root:

```sh
cargo test -p forge-core --locked --lib models::auto -- --nocapture
```

The exhaustive check in `crates/forge-core/src/models/auto_verify.rs` runs the production `ladder`, `AutoController::on_turn_start`, and `AutoController::on_turn_end` in `auto.rs`. It checks 1,340,928 turn outcomes across bounded effort lists, strong-tier choices, and restored state (including `usize::MAX` for both counters). Auto must pick an in-bounds rung, report the model it picked, and step up, step down, or hold according to the turn outcome.

This is bounded verification of the Rust decision logic, not a proof that a provider will accept or complete a request. Ranking, provider availability, and journal writes are outside the check. The workspace test suite runs this check automatically.

To confirm the assertions catch regressions, run `sh scripts/verify-auto-model-mutants.sh` in a disposable checkout. It temporarily edits `auto.rs`. A compiler or infrastructure failure does not count as a caught mutation.

Coverage baseline: `9d216bf4` plus the success-counter saturation change shipped with this check. When those production functions or their inputs change, compare the new behavior against the model and Rust assertions, rerun the checks, and update the scope and baseline here. Check whether a counterexample describes the Rust code or a modeling error before changing either.
