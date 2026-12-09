//! Process evidence only. No records, locks, OS calls, or authority decisions.
use std::fmt;

#[derive(Debug, PartialEq)]
pub(in crate::native) enum ProcessObservation {
    Live(Attested),
    Gone(Gone),
    Unknown(String),
}

#[derive(Debug, PartialEq)]
pub(in crate::native) enum Attested {
    Incarnation,
    /// PID-only compatibility, never an attestation.
    PidOnly,
}

#[derive(Debug, PartialEq)]
pub(in crate::native) enum Gone {
    Exited,
    Reused(String),
}

/// What the live identity of a recorded PID says about the recorded incarnation.
#[derive(Debug)]
pub(in crate::native) enum Comparison {
    Same,
    /// Another incarnation holds the PID: the recorded one is gone.
    Another,
    /// The identities contradict each other, so they prove neither life nor death.
    /// Only a Windows identity (creation time and image) can.
    #[cfg_attr(not(windows), allow(dead_code))]
    Contradictory(&'static str),
}

/// A recorded process identity, compared with the live identity of the same PID.
pub(in crate::native) trait Incarnation: fmt::Debug {
    fn compare(&self, live: &Self) -> Comparison;
}

/// An identity compared by equality names one incarnation: any difference is another one.
/// An identity whose fields can contradict each other implements `Incarnation` itself and
/// not `PartialEq` (`WindowsIncarnation`).
impl<I: PartialEq + fmt::Debug> Incarnation for I {
    fn compare(&self, live: &Self) -> Comparison {
        if self == live {
            Comparison::Same
        } else {
            Comparison::Another
        }
    }
}

pub(in crate::native) fn classify<I: Incarnation>(
    pid: u32,
    recorded: Option<&I>,
    pid_alive: impl FnOnce() -> bool,
    live: impl FnOnce() -> anyhow::Result<Option<I>>,
) -> ProcessObservation {
    let Some(recorded) = recorded else {
        return if pid_alive() {
            ProcessObservation::Live(Attested::PidOnly)
        } else {
            ProcessObservation::Gone(Gone::Exited)
        };
    };
    match live() {
        Ok(None) => ProcessObservation::Gone(Gone::Exited),
        Ok(Some(live)) => match recorded.compare(&live) {
            Comparison::Same => ProcessObservation::Live(Attested::Incarnation),
            Comparison::Another => ProcessObservation::Gone(Gone::Reused(format!(
                "process {pid} was reused: recorded {recorded:?}, live {live:?}"
            ))),
            Comparison::Contradictory(conflict) => ProcessObservation::Unknown(format!(
                "process {pid} cannot be judged: {conflict}: recorded {recorded:?}, live {live:?}"
            )),
        },
        Err(error) => ProcessObservation::Unknown(format!("{error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classification_preserves_evidence_and_calls_only_the_required_observer() {
        for alive in [false, true] {
            let result = classify::<u64>(42, None, || alive, || panic!("legacy identity"));
            assert_eq!(
                result,
                if alive {
                    ProcessObservation::Live(Attested::PidOnly)
                } else {
                    ProcessObservation::Gone(Gone::Exited)
                }
            );
        }
        for (live, expected) in [
            (Ok(None), ProcessObservation::Gone(Gone::Exited)),
            (Ok(Some(1)), ProcessObservation::Live(Attested::Incarnation)),
            (
                Ok(Some(2)),
                ProcessObservation::Gone(Gone::Reused(
                    "process 42 was reused: recorded 1, live 2".into(),
                )),
            ),
            (
                Err(anyhow::anyhow!("denied")),
                ProcessObservation::Unknown("denied".into()),
            ),
            (
                Err(anyhow::anyhow!("denied").context("inspection")),
                ProcessObservation::Unknown("inspection: denied".into()),
            ),
        ] {
            assert_eq!(
                classify(
                    42,
                    Some(&1),
                    || panic!("identity must not use PID fallback"),
                    || live
                ),
                expected
            );
        }
    }

    #[derive(Debug)]
    struct SelfContradicting(u8);

    impl Incarnation for SelfContradicting {
        fn compare(&self, live: &Self) -> Comparison {
            match live.0 {
                0 => Comparison::Same,
                1 => Comparison::Another,
                _ => Comparison::Contradictory("conflict"),
            }
        }
    }

    #[test]
    fn an_identity_that_contradicts_its_record_is_unknown_not_gone() {
        for (live, expected) in [
            (0, ProcessObservation::Live(Attested::Incarnation)),
            (
                1,
                ProcessObservation::Gone(Gone::Reused(
                    "process 42 was reused: recorded SelfContradicting(0), live SelfContradicting(1)"
                        .into(),
                )),
            ),
            (
                2,
                ProcessObservation::Unknown(
                    "process 42 cannot be judged: conflict: recorded SelfContradicting(0), live SelfContradicting(2)"
                        .into(),
                ),
            ),
        ] {
            assert_eq!(
                classify(
                    42,
                    Some(&SelfContradicting(0)),
                    || panic!("identity must not use PID fallback"),
                    || Ok(Some(SelfContradicting(live)))
                ),
                expected
            );
        }
    }
}
