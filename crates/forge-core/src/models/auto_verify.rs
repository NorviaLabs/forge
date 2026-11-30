//! Bounded exhaustive verification of Auto's controller.
//!
//! The property: for every advisor answer and every Auto state within the
//! bounds below, Auto's decision logic never fails. A turn's start always
//! yields a model to run, the model comes from the ladder, every step of the
//! ladder runs something different, and turns move along the ladder exactly
//! as documented: a failure steps up unless at the top, two successes in a
//! row step down, and a neutral turn moves nothing.
//!
//! This runs the real `AutoController` (`on_turn_start`, `on_turn_end`) and
//! the real `ladder`, not a model of them. "Every input" is bounded:
//!
//! - efforts come from `low < high`. A model lists any ordered subset of
//!   them, names any one or none as its default, and the start can name
//!   any of them, none, or one the model does not list;
//! - the strong model is absent, the start model itself, or another model
//!   with the same choices;
//! - Auto's position goes past the longest ladder (the journal can restore
//!   a position from a longer one), and successes and the last move cover
//!   every value that changes behavior.
//!
//! Out of scope: the advisor's ranking, the session's journaling, and
//! whether the provider answers. A provider error is a neutral turn here.
//! See `scripts/verify-auto-model.md`.

use std::sync::Arc;

use crate::models::auto::{AutoController, AutoTurnStart};
use crate::{
    ladder, AutoFallback, AutoModel, AutoModelAdvisor, AutoSource, AutoStart, ChildModel,
    LadderMove, ModelEfforts, ModelExecutionSelection, TurnEnd, SUCCESSES_TO_STEP_DOWN,
};

const EFFORTS: [&str; 2] = ["low", "high"];
/// An effort no model lists.
const UNLISTED: &str = "bogus";

#[derive(Clone)]
struct Model {
    id: &'static str,
    options: Vec<String>,
    default: Option<String>,
    effort: Option<String>,
}

impl Model {
    fn child(&self) -> ChildModel {
        ChildModel {
            model: self.id.into(),
            profile_id: "p".into(),
            reasoning_effort: self.effort.clone(),
            context_window: None,
            output_reserve: None,
            image_input: None,
        }
    }

    fn efforts(&self) -> ModelEfforts {
        ModelEfforts {
            options: self.options.clone(),
            default: self.default.clone(),
        }
    }
}

/// Every model named `id` within the bounds.
fn models(id: &'static str) -> Vec<Model> {
    let mut all = Vec::new();
    for mask in 0..(1u32 << EFFORTS.len()) {
        let options: Vec<String> = EFFORTS
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, e)| e.to_string())
            .collect();
        let named = std::iter::once(None).chain(EFFORTS.iter().map(|e| Some(e.to_string())));
        for default in named.clone() {
            for effort in named.clone().chain([Some(UNLISTED.to_string())]) {
                all.push(Model {
                    id,
                    options: options.clone(),
                    default: default.clone(),
                    effort,
                });
            }
        }
    }
    all
}

struct Advisor {
    start: Model,
    strong: Option<Model>,
    ranked: bool,
}

impl AutoModelAdvisor for Advisor {
    fn start(&self, _fallback: &AutoFallback) -> AutoStart {
        AutoStart {
            model: self.start.child(),
            ranked: self.ranked,
            reason: "start".into(),
            evidence: None,
        }
    }

    fn efforts(&self, model: &str, _profile_id: &str) -> ModelEfforts {
        if model == self.start.id {
            return self.start.efforts();
        }
        match &self.strong {
            Some(strong) if strong.id == model => strong.efforts(),
            _ => ModelEfforts::default(),
        }
    }
}

fn fallback() -> AutoFallback {
    AutoFallback {
        model: "fallback".into(),
        profile_id: "p".into(),
        reasoning_effort: None,
    }
}

fn rung_of(model: &ChildModel) -> (String, String, Option<String>) {
    (
        model.model.clone(),
        model.profile_id.clone(),
        model.reasoning_effort.clone(),
    )
}

/// Every Auto state that behaves differently on a ladder of at most
/// `max_steps` steps, including positions a longer ladder left behind.
fn states(max_steps: usize) -> Vec<AutoModel> {
    let mut all = Vec::new();
    for position in (0..=max_steps).chain([usize::MAX]) {
        for successes in (0..=SUCCESSES_TO_STEP_DOWN).chain([usize::MAX]) {
            for last_move in [None, Some(LadderMove::Up), Some(LadderMove::Down)] {
                all.push(AutoModel {
                    fallback: fallback(),
                    position,
                    successes,
                    last_move,
                });
            }
        }
    }
    all
}

/// What Auto ran a turn on, from `state`: `(step, steps, rung)`.
fn start_turn(
    controller: &mut AutoController,
    state: &AutoModel,
    strong: &dyn Fn(&ModelExecutionSelection) -> Option<ChildModel>,
    expected: &[ChildModel],
    ranked: bool,
    case: &str,
) -> (usize, usize, ChildModel) {
    controller.set_state(Some(state.clone()));
    let turn = controller
        .on_turn_start(AutoTurnStart {
            task_id: 1,
            user_message: 1,
            thinking_enabled: true,
            strong,
        })
        .unwrap_or_else(|| panic!("{case}: Auto is on but chose no model"));
    let decision = &turn.decision;
    let top = expected.len() - 1;
    assert_eq!(decision.steps, expected.len(), "{case}: ladder length");
    assert_eq!(decision.step, state.position.min(top), "{case}: step");
    assert!(
        decision.step < decision.steps,
        "{case}: step past the ladder"
    );
    assert_eq!(
        rung_of(&turn.rung),
        rung_of(&expected[decision.step]),
        "{case}: the rung run is not the ladder's step"
    );
    assert_eq!(
        (
            decision.model.clone(),
            decision.profile_id.clone(),
            decision.reasoning_effort.clone()
        ),
        rung_of(&turn.rung),
        "{case}: the decision names another model than the one run"
    );
    let source = match (decision.step, state.last_move) {
        (0, _) if ranked => AutoSource::Ranked,
        (0, _) => AutoSource::Fallback,
        (_, Some(LadderMove::Down)) => AutoSource::SteppedDown,
        _ => AutoSource::SteppedUp,
    };
    assert_eq!(decision.source, source, "{case}: source");
    controller.decided(turn.decision.clone());
    (turn.decision.step, turn.decision.steps, turn.rung)
}

/// The ladder is well formed: every step runs something different, each
/// model's efforts only rise, and nothing outside the two models (and the
/// efforts they list, or the start's own) is ever run.
fn check_ladder(rungs: &[ChildModel], start: &Model, strong: Option<&Model>, case: &str) {
    assert!(!rungs.is_empty(), "{case}: an empty ladder");
    assert_eq!(
        rung_of(&rungs[0]),
        rung_of(&start.child()),
        "{case}: step 0"
    );
    for (i, a) in rungs.iter().enumerate() {
        for b in &rungs[i + 1..] {
            assert_ne!(
                rung_of(a),
                rung_of(b),
                "{case}: two steps run the same thing"
            );
        }
    }
    for (i, rung) in rungs.iter().enumerate().skip(1) {
        let owner = if rung.model == start.id {
            start
        } else {
            match strong {
                Some(strong) if strong.id == rung.model => strong,
                _ => panic!(
                    "{case}: step {i} runs {} which is neither model",
                    rung.model
                ),
            }
        };
        let effort = rung.reasoning_effort.as_ref();
        let is_owners_own = effort == owner.effort.as_ref() && rung.model != start.id;
        assert!(
            is_owners_own || effort.is_some_and(|e| owner.options.contains(e)),
            "{case}: step {i} runs an effort {effort:?} {} does not list",
            owner.id
        );
        let previous = &rungs[i - 1];
        if previous.model == rung.model {
            let index =
                |e: Option<&String>| e.and_then(|e| owner.options.iter().position(|o| o == e));
            if let (Some(before), Some(after)) =
                (index(previous.reasoning_effort.as_ref()), index(effort))
            {
                assert!(
                    after > before,
                    "{case}: effort falls from step {} to {i}",
                    i - 1
                );
            }
        }
    }
}

#[test]
fn auto_never_fails_to_choose_and_moves_as_documented() {
    let starts = models("start");
    let mut stronger: Vec<Option<Model>> = vec![None];
    stronger.extend(starts.iter().cloned().map(Some));
    stronger.extend(models("strong").into_iter().map(Some));
    // Two steps per model at most past its start, one model past the start.
    let max_steps = 2 * (1 + EFFORTS.len());
    let states = states(max_steps);
    let mut cases = 0usize;

    for (s, start) in starts.iter().enumerate() {
        for (t, strong) in stronger.iter().enumerate() {
            let ranked = (s + t) % 2 == 0;
            let case = format!(
                "start {:?}/{:?}@{:?}, strong {}, ranked {ranked}",
                start.options,
                start.default,
                start.effort,
                strong.as_ref().map_or("none".to_string(), |m| format!(
                    "{} {:?}/{:?}@{:?}",
                    m.id, m.options, m.default, m.effort
                )),
            );
            let strong_child = strong.as_ref().map(Model::child);
            let strong_fn = |_: &ModelExecutionSelection| strong_child.clone();
            let strong_efforts = strong.as_ref().map(Model::efforts);
            let expected = ladder(
                &start.child(),
                &start.efforts(),
                strong_child.as_ref().zip(strong_efforts.as_ref()),
            );
            check_ladder(&expected, start, strong.as_ref(), &case);
            let top = expected.len() - 1;
            assert!(
                top <= max_steps,
                "{case}: the bound on positions is too low"
            );

            let mut controller = AutoController::default();
            controller.advisor = Some(Arc::new(Advisor {
                start: start.clone(),
                strong: strong.clone(),
                ranked,
            }));

            for state in &states {
                let (step, _, rung) =
                    start_turn(&mut controller, state, &strong_fn, &expected, ranked, &case);

                for end in [TurnEnd::Failed, TurnEnd::Succeeded, TurnEnd::Neutral] {
                    cases += 1;
                    let case = format!("{case}, from {state:?}, turn {end:?}");
                    start_turn(&mut controller, state, &strong_fn, &expected, ranked, &case);
                    controller.on_turn_end(end);
                    let after = controller.state().expect("Auto stays on").clone();
                    assert!(after.position <= top, "{case}: position past the top");

                    let (next, _, next_rung) = start_turn(
                        &mut controller,
                        &after,
                        &strong_fn,
                        &expected,
                        ranked,
                        &case,
                    );
                    match end {
                        TurnEnd::Failed => {
                            assert_eq!(next, (step + 1).min(top), "{case}: a failure steps up");
                            assert_eq!(after.successes, 0, "{case}: a failure resets successes");
                            if step < top {
                                assert_ne!(
                                    rung_of(&next_rung),
                                    rung_of(&rung),
                                    "{case}: a step up runs the same thing"
                                );
                            }
                        }
                        TurnEnd::Succeeded => {
                            let down = step > 0
                                && state.successes.saturating_add(1) >= SUCCESSES_TO_STEP_DOWN;
                            let want = if down { step - 1 } else { step };
                            assert_eq!(next, want, "{case}: a success steps down only after a run");
                        }
                        TurnEnd::Neutral => {
                            assert_eq!(next, step, "{case}: a neutral turn moves nothing");
                            assert_eq!(after.successes, state.successes, "{case}: successes");
                            assert_eq!(after.last_move, state.last_move, "{case}: last move");
                        }
                    }
                }
            }
        }
    }

    // A turn end Auto did not start, and Auto off, change nothing.
    let mut controller = AutoController::default();
    controller.set_state(Some(AutoModel::new(fallback())));
    assert_eq!(controller.on_turn_end(TurnEnd::Failed), None);
    assert_eq!(controller.state(), Some(&AutoModel::new(fallback())));
    controller.set_state(None);
    let none = |_: &ModelExecutionSelection| None;
    assert!(controller
        .on_turn_start(AutoTurnStart {
            task_id: 1,
            user_message: 1,
            thinking_enabled: true,
            strong: &none,
        })
        .is_none());

    eprintln!("auto_verify: {cases} turn ends checked");
}
