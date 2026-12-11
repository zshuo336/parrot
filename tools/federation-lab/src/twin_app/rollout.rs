// SPDX-License-Identifier: AGPL-3.0-only
use parrot_app::orchestrator::rollout::{
    RolloutAction as Action, RolloutError, RolloutEvent as Event, RolloutPhase as Phase,
    RolloutTracker,
};

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Success,
    VerifyFail,
    NodeLost(Phase),
}

fn step(
    tracker: &mut RolloutTracker,
    event: Event,
    action: Action,
    phase: Phase,
) -> Result<(), String> {
    let before = tracker.phase;
    let actual = tracker
        .advance(event.clone())
        .map_err(|e| format!("{before} {event:?}: {e}"))?;
    if actual != action || tracker.phase != phase {
        return Err(format!(
            "{before} {event:?}: expected {action:?} / {phase}, got {actual:?} / {}",
            tracker.phase
        ));
    }
    Ok(())
}

fn rollback(tracker: &mut RolloutTracker, event: Event, reason: String) -> Result<(), String> {
    let aborted = tracker.aborted_total;
    step(
        tracker,
        event,
        Action::Rollback {
            comp: tracker.comp.clone(),
            reason: reason.clone(),
        },
        Phase::RollingBack,
    )?;
    step(
        tracker,
        Event::NodeLost("duplicate".into()),
        Action::None,
        Phase::RollingBack,
    )?;
    if !matches!(
        tracker.advance(Event::Drained { aborted: 7 }),
        Err(RolloutError::InvalidTransition {
            phase: Phase::RollingBack,
            ..
        })
    ) {
        return Err("a forward drain receipt must be rejected during rollback".into());
    }
    step(
        tracker,
        Event::RollbackComplete { aborted: 3 },
        Action::Finished,
        Phase::Done,
    )?;
    if tracker.rollback_reason.as_ref() != Some(&reason) || tracker.aborted_total != aborted + 3 {
        return Err("rollback changed the original cause or miscounted aborted instances".into());
    }
    Ok(())
}

fn run(comp: &str, node: &str, scenario: Scenario) -> Result<(), String> {
    let mut tracker = RolloutTracker::new(comp);
    let steps = [
        (
            Event::PlanReady,
            Action::StartDrain {
                comp: comp.into(),
                timeout_ms: 5_000,
            },
            Phase::Draining,
        ),
        (
            Event::Drained { aborted: 2 },
            Action::StartDeploy { comp: comp.into() },
            Phase::Deploying,
        ),
        (
            Event::DeployOk,
            Action::StartVerify { comp: comp.into() },
            Phase::Verifying,
        ),
        (
            Event::VerifyOk,
            Action::SwitchRoutes { comp: comp.into() },
            Phase::Switching,
        ),
        (Event::SwitchDone, Action::None, Phase::Running),
        (Event::SwitchDone, Action::None, Phase::Running),
        (Event::ObservationComplete, Action::Finished, Phase::Done),
    ];
    for (event, action, next) in steps {
        match scenario {
            Scenario::VerifyFail if tracker.phase == Phase::Verifying => {
                let reason = "health probe failed".to_string();
                rollback(&mut tracker, Event::VerifyFail(reason.clone()), reason)?;
                break;
            }
            Scenario::NodeLost(phase) if tracker.phase == phase => {
                rollback(
                    &mut tracker,
                    Event::NodeLost(node.into()),
                    format!("node lost: {node}"),
                )?;
                break;
            }
            _ => step(&mut tracker, event, action, next)?,
        }
        if next == Phase::Deploying && tracker.aborted_total != 2 {
            return Err("drain receipt missing from the aborted instance count".into());
        }
    }
    if tracker.phase != Phase::Done
        || tracker.rollback_reason.is_none() != matches!(scenario, Scenario::Success)
        || tracker.advance(Event::ObservationComplete) != Err(RolloutError::AlreadyTerminal)
    {
        return Err("incorrect terminal rollout receipt".into());
    }
    Ok(())
}

pub(super) fn exercise(comp: &str, node: &str) -> Result<(usize, usize), String> {
    // Planning is entered and left within PlanReady. The other six phases can receive node loss.
    let phases = [
        Phase::Pending,
        Phase::Draining,
        Phase::Deploying,
        Phase::Verifying,
        Phase::Switching,
        Phase::Running,
    ];
    let mut completed = 0;
    let mut rolled_back = 0;
    for scenario in [Scenario::Success, Scenario::VerifyFail]
        .into_iter()
        .chain(phases.map(Scenario::NodeLost))
    {
        run(comp, node, scenario).map_err(|e| format!("{comp} {scenario:?}: {e}"))?;
        completed += 1;
        if !matches!(scenario, Scenario::Success) {
            rolled_back += 1;
        }
    }
    Ok((completed, rolled_back))
}
