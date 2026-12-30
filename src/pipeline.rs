//! Pipelines: a list of steps that the person saves, each with its own AI and
//! task. A run takes one piece of work through those steps in a room.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

const MAX_STEPS: usize = 12;
const MAX_TASK: usize = 8_000;
pub const MAX_PIPELINES: usize = 50;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub agent: String,
    pub task: String,
    /// Wait after this step until the person has had a look.
    #[serde(default)]
    pub check: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pipeline {
    pub name: String,
    pub steps: Vec<Step>,
}

impl Pipeline {
    /// Tidies what the person filled in, or says what is wrong with it.
    pub fn clean(mut self) -> Result<Self> {
        self.name = self.name.split_whitespace().collect::<Vec<_>>().join(" ");
        if self.name.is_empty() || self.name.chars().count() > 60 {
            bail!("a pipeline needs a name of 1 to 60 characters");
        }
        if self.steps.is_empty() || self.steps.len() > MAX_STEPS {
            bail!("a pipeline needs 1 to {MAX_STEPS} steps");
        }
        for (n, step) in self.steps.iter_mut().enumerate() {
            step.agent = step.agent.trim().to_lowercase();
            step.task = step.task.trim().to_string();
            if step.task.is_empty() {
                bail!("step {} has no task yet", n + 1);
            }
            if step.task.len() > MAX_TASK {
                bail!("the task of step {} is too long", n + 1);
            }
        }
        Ok(self)
    }

    pub fn is_called(&self, name: &str) -> bool {
        self.name.to_lowercase() == name.trim().to_lowercase()
    }
}

/// What a new installation starts with, so that there is something to try.
pub fn examples() -> Vec<Pipeline> {
    let step = |agent: &str, task: &str| Step {
        agent: agent.into(),
        task: task.into(),
        check: false,
    };
    vec![Pipeline {
        name: "Draft, review, finish".into(),
        steps: vec![
            step("chatgpt", "Write a first draft of what is asked for."),
            step(
                "claude",
                "Review the draft. List what is wrong, unclear or missing, most important first. Do not rewrite it.",
            ),
            step(
                "chatgpt",
                "Write the final version, using the points of the review that you agree with. Give only the final version.",
            ),
        ],
    }]
}

/// Shows on a message which step it belongs to. Steps count from 1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mark {
    pub pipeline: String,
    pub step: usize,
    pub of: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Working,
    /// The step is done and the person is to look at it.
    Check,
    /// The AI could not do the step. It can be tried again.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub name: String,
    pub steps: Vec<Step>,
    /// The step it is at, counted from 0.
    pub at: usize,
    pub state: RunState,
    /// The message with the work that goes through the steps.
    pub started: u64,
    /// The message that the AI is answering now.
    pub after: u64,
}

impl Run {
    pub fn new(pipeline: Pipeline, started: u64) -> Self {
        Run {
            name: pipeline.name,
            steps: pipeline.steps,
            at: 0,
            state: RunState::Working,
            started,
            after: started,
        }
    }

    pub fn step(&self) -> &Step {
        &self.steps[self.at]
    }

    pub fn is_last(&self) -> bool {
        self.at + 1 >= self.steps.len()
    }

    pub fn mark(&self) -> Mark {
        Mark {
            pipeline: self.name.clone(),
            step: self.at + 1,
            of: self.steps.len(),
        }
    }

    /// Whether an answer is the one that the current step waits for, and not
    /// one to an earlier question in the same room.
    pub fn waits_for(&self, agent: &str, reply_to: u64) -> bool {
        self.state == RunState::Working && self.step().agent == agent && reply_to >= self.after
    }

    /// A run that was read back from disk has nobody working on it any more.
    pub fn is_sound(&self) -> bool {
        self.at < self.steps.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pipeline_is_tidied_or_refused() {
        let make = |name: &str, tasks: &[&str]| Pipeline {
            name: name.into(),
            steps: tasks
                .iter()
                .map(|t| Step {
                    agent: " Claude ".into(),
                    task: t.to_string(),
                    check: false,
                })
                .collect(),
        };
        let good = make("  My \n steps ", &[" do it "]).clean().unwrap();
        assert_eq!(good.name, "My steps");
        assert_eq!(good.steps[0].agent, "claude");
        assert_eq!(good.steps[0].task, "do it");
        assert!(good.is_called(" my STEPS"));
        assert!(make("", &["x"]).clean().is_err());
        assert!(make("x", &[]).clean().is_err());
        assert!(make("x", &["a", " "]).clean().is_err());
        assert!(make("x", &["a"; 13]).clean().is_err());
        for example in examples() {
            assert_eq!(example.clone().clean().unwrap(), example);
        }
    }
}
