//! What a resumed session finds out about the background work of its past:
//! what was still running when axon closed, and what the model has yet to
//! hear.

use std::collections::BTreeMap;

use axon_protocol::{Event, Past};

use crate::{background, subagents};

/// The background commands and subagents in a session's past.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Restart {
    /// The events saying which were still running when axon closed, and so
    /// were stopped by it.
    pub(crate) lost: Vec<Event>,
    /// The highest number a command was given, and a subagent; 0 for none.
    pub(crate) last_command: u64,
    pub(crate) last_subagent: u64,
}

impl Restart {
    pub(crate) fn of(past: &[Past]) -> Self {
        let mut commands = BTreeMap::new();
        let mut subagents = BTreeMap::new();
        let mut found = Self::default();
        for event in events(past) {
            match event {
                Event::CommandStarted { id, command, .. } => {
                    commands.insert(*id, command);
                    found.last_command = found.last_command.max(*id);
                }
                Event::SubagentStarted {
                    id, task, worktree, ..
                } => {
                    subagents.insert(*id, (task, worktree));
                    found.last_subagent = found.last_subagent.max(*id);
                }
                Event::CommandFinished { id, .. } | Event::CommandLost { id, .. } => {
                    commands.remove(id);
                }
                Event::SubagentFinished { id, .. } | Event::SubagentLost { id, .. } => {
                    subagents.remove(id);
                }
                _ => {}
            }
        }
        let commands = commands.into_iter().map(|(id, command)| {
            let command = command.clone();
            Event::CommandLost { id, command }
        });
        let subagents = subagents.into_iter().map(|(id, (task, worktree))| {
            let (task, worktree) = (task.clone(), worktree.clone());
            Event::SubagentLost { id, task, worktree }
        });
        found.lost = commands.chain(subagents).collect();
        found
    }
}

/// The notices of the background work that ended after the last prompt the
/// model answered, to go with the next one.
pub(crate) fn unheard(past: &[Past]) -> Vec<String> {
    let mut notices = Vec::new();
    // Those that went with the prompt being read. A turn that failed before
    // any reply leaves them for the next one.
    let mut told = Vec::new();
    let (mut failed, mut replied) = (false, false);
    for item in past {
        match item {
            Past::Prompt(_) => {
                told = std::mem::take(&mut notices);
                (failed, replied) = (false, false);
            }
            Past::Event(Event::Error { .. }) => failed = true,
            Past::Event(Event::TextDelta { .. } | Event::ToolCallStarted { .. }) => replied = true,
            Past::Event(Event::TurnEnded { .. }) => {
                let told = std::mem::take(&mut told);
                if failed && !replied {
                    notices.splice(0..0, told);
                }
            }
            Past::Event(event) => {
                notices.extend(background::past_notice(event));
                notices.extend(subagents::past_notice(event));
            }
        }
    }
    notices
}

fn events(past: &[Past]) -> impl Iterator<Item = &Event> {
    past.iter().filter_map(|item| match item {
        Past::Event(event) => Some(event),
        Past::Prompt(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_protocol::{Exit, StopReason};

    fn prompt() -> Past {
        Past::Prompt("hi".into())
    }

    fn end() -> Past {
        Past::Event(Event::TurnEnded {
            stop: StopReason::EndTurn,
        })
    }

    fn reply() -> Past {
        Past::Event(Event::TextDelta { text: "Ok.".into() })
    }

    fn error() -> Past {
        let message = "server down".into();
        Past::Event(Event::Error { message })
    }

    fn command_started(id: u64) -> Past {
        Past::Event(Event::CommandStarted {
            id,
            call: id,
            command: "make".into(),
        })
    }

    fn command_finished(id: u64, exit: Exit) -> Past {
        Past::Event(Event::CommandFinished {
            id,
            call: id,
            command: "make".into(),
            exit,
            output: "built".into(),
        })
    }

    fn subagent_started(id: u64) -> Past {
        Past::Event(Event::SubagentStarted {
            id,
            call: id,
            task: "check".into(),
            agent: None,
            worktree: None,
        })
    }

    fn subagent_finished(id: u64, stopped: bool) -> Past {
        Past::Event(Event::SubagentFinished {
            id,
            call: id,
            task: "check".into(),
            result: "fine".into(),
            failed: stopped,
            stopped,
        })
    }

    const COMMAND: &str = "[Background command 1 (`make`) exited with code 0. Its last lines:\n\
        built]";
    const SUBAGENT: &str = "[Background subagent 1 (\"check\") finished: fine]";

    #[test]
    fn what_started_and_never_ended_is_lost_and_numbers_go_on() {
        assert_eq!(Restart::of(&[]), Restart::default());

        let mut past = vec![
            prompt(),
            command_started(1),
            command_started(2),
            subagent_started(1),
            subagent_started(3),
            end(),
            command_finished(2, Exit::Code(0)),
            subagent_finished(1, true),
        ];
        let found = Restart::of(&past);
        assert_eq!(
            found.lost,
            [
                Event::CommandLost {
                    id: 1,
                    command: "make".into()
                },
                Event::SubagentLost {
                    id: 3,
                    task: "check".into(),
                    worktree: None,
                },
            ]
        );
        assert_eq!((found.last_command, found.last_subagent), (2, 3));

        // Once saved, they aren't found again.
        past.extend(found.lost.into_iter().map(Past::Event));
        assert_eq!(Restart::of(&past).lost, []);
    }

    #[test]
    fn what_ended_after_the_last_answered_prompt_is_unheard() {
        let mut past = vec![
            prompt(),
            command_started(1),
            subagent_started(1),
            reply(),
            end(),
            command_finished(1, Exit::Code(0)),
            subagent_finished(1, false),
        ];
        assert_eq!(unheard(&past), [COMMAND, SUBAGENT]);

        // A turn that failed before a reply didn't tell the model.
        past.extend([prompt(), error(), end()]);
        assert_eq!(unheard(&past), [COMMAND, SUBAGENT]);

        past.extend([prompt(), reply(), error(), end()]);
        assert_eq!(unheard(&past), [""; 0]);

        past.push(Past::Event(Event::SubagentLost {
            id: 2,
            task: "flash".into(),
            worktree: None,
        }));
        past.push(Past::Event(Event::CommandLost {
            id: 2,
            command: "make".into(),
        }));
        assert_eq!(
            unheard(&past),
            [
                "[Background subagent 2 (\"flash\") was still running when axon closed, which \
                 stopped it. It may have done part of its work.]",
                "[Background command 2 (`make`) was still running when axon closed, which \
                 stopped it. It may have done part of its work.]"
            ]
        );
    }

    #[test]
    fn what_the_model_stopped_isnt_told() {
        let past = [
            command_finished(1, Exit::Cancelled),
            subagent_finished(1, true),
        ];
        assert_eq!(unheard(&past), [""; 0]);
    }
}
