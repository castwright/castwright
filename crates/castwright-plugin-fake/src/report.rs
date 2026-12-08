// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the suite found: one line per check, printed as it happens.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    /// Worth knowing, not a conformance failure.
    Warn,
    Fail,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Outcome::Pass => "ok  ",
            Outcome::Warn => "warn",
            Outcome::Fail => "FAIL",
        })
    }
}

#[derive(Debug, Clone)]
pub struct Check {
    pub step: String,
    pub outcome: Outcome,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub checks: Vec<Check>,
    quiet: bool,
    github: bool,
}

impl Report {
    pub fn new(quiet: bool) -> Report {
        Report {
            checks: Vec::new(),
            quiet,
            github: std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true"),
        }
    }

    pub fn pass(&mut self, step: &str, detail: impl Into<String>) {
        self.add(step, Outcome::Pass, detail.into());
    }

    pub fn warn(&mut self, step: &str, detail: impl Into<String>) {
        self.add(step, Outcome::Warn, detail.into());
    }

    pub fn fail(&mut self, step: &str, detail: impl Into<String>) {
        self.add(step, Outcome::Fail, detail.into());
    }

    fn add(&mut self, step: &str, outcome: Outcome, detail: String) {
        if !self.quiet {
            println!("{outcome} {step}: {detail}");
        }
        if self.github && outcome != Outcome::Pass {
            let level = if outcome == Outcome::Fail {
                "error"
            } else {
                "warning"
            };
            // Workflow commands end at a newline; keep the detail on one line.
            println!(
                "::{level} title=plugin conformance ({step})::{}",
                detail.replace('\n', " ")
            );
        }
        self.checks.push(Check {
            step: step.to_owned(),
            outcome,
            detail,
        });
    }

    pub fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.outcome == Outcome::Fail)
    }

    pub fn count(&self, outcome: Outcome) -> usize {
        self.checks.iter().filter(|c| c.outcome == outcome).count()
    }

    /// The failures, one per line, for a test's panic message.
    pub fn failures(&self) -> String {
        self.checks
            .iter()
            .filter(|c| c.outcome == Outcome::Fail)
            .map(|c| format!("{}: {}", c.step, c.detail))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn summary(&self) -> String {
        format!(
            "{}: {} passed, {} warnings, {} failed",
            if self.failed() { "FAILED" } else { "PASSED" },
            self.count(Outcome::Pass),
            self.count(Outcome::Warn),
            self.count(Outcome::Fail),
        )
    }
}
