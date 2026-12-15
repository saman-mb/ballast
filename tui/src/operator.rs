//! Confirmed operator kill-switch controls sent through the engine CLI.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Fixed halt reason sent when the operator confirms `halt`.
pub const DEFAULT_HALT_REASON: &str = "operator halt from ballast-tui";

/// The only two mutation actions the shell is allowed to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorAction {
    Halt,
    Clear,
}

impl OperatorAction {
    #[must_use]
    pub const fn cli_subcommand(self) -> &'static str {
        match self {
            Self::Halt => "halt",
            Self::Clear => "clear",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Halt => "HALT",
            Self::Clear => "CLEAR",
        }
    }
}

impl fmt::Display for OperatorAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A confirmed action ready to be sent to the engine CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorRequest {
    pub action: OperatorAction,
    pub reason: String,
}

/// Interactive confirmation / reason-entry state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorPrompt {
    Idle,
    ConfirmHalt { reason: String },
    ClearReason { input: String },
    ConfirmClear { reason: String },
}

/// Operator control UI state rendered in the footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorUi {
    pub prompt: OperatorPrompt,
    pub error: Option<String>,
    pub status: Option<String>,
}

impl Default for OperatorUi {
    fn default() -> Self {
        Self {
            prompt: OperatorPrompt::Idle,
            error: None,
            status: None,
        }
    }
}

impl OperatorUi {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_prompting(&self) -> bool {
        !matches!(self.prompt, OperatorPrompt::Idle)
    }

    /// Arm the halt action. No command is sent until a distinct confirm key.
    pub fn arm_halt(&mut self) {
        if self.prompt == OperatorPrompt::Idle {
            self.error = None;
            self.prompt = OperatorPrompt::ConfirmHalt {
                reason: DEFAULT_HALT_REASON.to_owned(),
            };
        }
    }

    /// Arm the clear action and start empty reason entry.
    pub fn arm_clear(&mut self) {
        if self.prompt == OperatorPrompt::Idle {
            self.error = None;
            self.prompt = OperatorPrompt::ClearReason {
                input: String::new(),
            };
        }
    }

    pub fn type_char(&mut self, ch: char) {
        if let OperatorPrompt::ClearReason { input } = &mut self.prompt {
            input.push(ch);
        }
    }

    pub fn backspace(&mut self) {
        if let OperatorPrompt::ClearReason { input } = &mut self.prompt {
            input.pop();
        }
    }

    /// Validate the typed clear reason and move to the confirm step.
    /// Empty or whitespace-only reasons stay in reason entry with an error.
    pub fn submit_clear_reason(&mut self) {
        if let OperatorPrompt::ClearReason { input } = &self.prompt {
            let trimmed = input.trim();
            if trimmed.is_empty() {
                self.error = Some("clear reason must not be empty".to_owned());
                return;
            }
            let reason = trimmed.to_owned();
            self.error = None;
            self.prompt = OperatorPrompt::ConfirmClear { reason };
        }
    }

    /// Confirm the armed action. Returns the request once; the prompt resets.
    pub fn confirm(&mut self) -> Option<OperatorRequest> {
        let (action, reason) = match &self.prompt {
            OperatorPrompt::ConfirmHalt { reason } => {
                (OperatorAction::Halt, reason.trim().to_owned())
            }
            OperatorPrompt::ConfirmClear { reason } => {
                (OperatorAction::Clear, reason.trim().to_owned())
            }
            OperatorPrompt::Idle | OperatorPrompt::ClearReason { .. } => return None,
        };
        if reason.is_empty() {
            self.error = Some("kill switch reason must not be empty".to_owned());
            return None;
        }
        self.prompt = OperatorPrompt::Idle;
        self.error = None;
        Some(OperatorRequest { action, reason })
    }

    pub fn cancel(&mut self) {
        self.prompt = OperatorPrompt::Idle;
        self.error = None;
    }

    /// Record the result of sending a confirmed request.
    pub fn record_result(
        &mut self,
        action: OperatorAction,
        reason: &str,
        result: &Result<(), String>,
    ) {
        match result {
            Ok(()) => {
                self.error = None;
                self.status = Some(format!("{} sent: {reason}", action.label()));
            }
            Err(err) => {
                self.status = None;
                self.error = Some(err.clone());
            }
        }
    }
}

/// Executes confirmed operator actions.
pub trait OperatorRunner {
    fn run(&self, action: OperatorAction, reason: &str) -> Result<(), String>;
}

/// Spawns the engine operator CLI as a subprocess so the TUI process itself
/// never opens the ledger read-write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOperator {
    engine_bin: PathBuf,
    db_path: PathBuf,
}

impl CliOperator {
    #[must_use]
    pub fn new(engine_bin: impl Into<PathBuf>, db_path: impl Into<PathBuf>) -> Self {
        Self {
            engine_bin: engine_bin.into(),
            db_path: db_path.into(),
        }
    }

    #[must_use]
    pub fn engine_bin(&self) -> &Path {
        &self.engine_bin
    }

    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Build the exact CLI arguments passed to `ballast-engine`.
    #[must_use]
    pub fn args(&self, action: OperatorAction, reason: &str) -> Vec<String> {
        vec![
            action.cli_subcommand().to_owned(),
            format!("--db={}", self.db_path.display()),
            format!("--reason={}", reason.trim()),
        ]
    }

    /// Run the engine CLI and convert a non-zero exit into an error string.
    pub fn run_cli(&self, action: OperatorAction, reason: &str) -> Result<(), String> {
        let trimmed = reason.trim();
        if trimmed.is_empty() {
            return Err("kill switch reason must not be empty".to_owned());
        }
        let output = Command::new(&self.engine_bin)
            .args(self.args(action, trimmed))
            .output()
            .map_err(|e| {
                format!(
                    "failed to run {} {}: {e}",
                    self.engine_bin.display(),
                    action.cli_subcommand()
                )
            })?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        Err(format!(
            "{} {} failed: {detail}",
            self.engine_bin.display(),
            action.cli_subcommand()
        ))
    }
}

impl OperatorRunner for CliOperator {
    fn run(&self, action: OperatorAction, reason: &str) -> Result<(), String> {
        self.run_cli(action, reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halt_arms_then_confirms_with_default_reason() {
        let mut ui = OperatorUi::new();
        ui.arm_halt();
        assert!(ui.is_prompting());
        assert!(matches!(ui.prompt, OperatorPrompt::ConfirmHalt { .. }));
        let req = ui.confirm().expect("confirm returns request");
        assert_eq!(req.action, OperatorAction::Halt);
        assert_eq!(req.reason, DEFAULT_HALT_REASON);
        assert!(!ui.is_prompting());
        assert!(ui.confirm().is_none());
    }

    #[test]
    fn clear_requires_non_empty_trimmed_reason() {
        let mut ui = OperatorUi::new();
        ui.arm_clear();
        ui.submit_clear_reason();
        assert!(ui
            .error
            .as_deref()
            .unwrap_or("")
            .contains("must not be empty"));
        assert!(ui.confirm().is_none());

        ui.type_char(' ');
        ui.type_char(' ');
        ui.submit_clear_reason();
        assert!(ui.error.is_some());
        assert!(matches!(ui.prompt, OperatorPrompt::ClearReason { .. }));

        ui.type_char('o');
        ui.type_char('k');
        ui.backspace();
        ui.type_char('p');
        ui.submit_clear_reason();
        assert!(ui.error.is_none());
        assert!(matches!(
            &ui.prompt,
            OperatorPrompt::ConfirmClear { reason } if reason == "op"
        ));
    }

    #[test]
    fn clear_input_is_trimmed_before_request() {
        let mut ui = OperatorUi::new();
        ui.arm_clear();
        for ch in "  manual clear  ".chars() {
            ui.type_char(ch);
        }
        ui.submit_clear_reason();
        assert_eq!(
            ui.prompt,
            OperatorPrompt::ConfirmClear {
                reason: "manual clear".to_owned()
            }
        );
        let req = ui.confirm().unwrap();
        assert_eq!(req.action, OperatorAction::Clear);
        assert_eq!(req.reason, "manual clear");
    }

    #[test]
    fn cancel_clears_prompt_and_error() {
        let mut ui = OperatorUi::new();
        ui.arm_clear();
        ui.submit_clear_reason();
        assert!(ui.error.is_some());
        ui.cancel();
        assert!(!ui.is_prompting());
        assert!(ui.error.is_none());
        assert!(ui.confirm().is_none());
    }

    #[test]
    fn cli_operator_builds_expected_arguments() {
        let op = CliOperator::new("/opt/bin/ballast-engine", "/var/lib/ballast/audit.sqlite");
        assert_eq!(
            op.args(OperatorAction::Halt, "  manual stop  "),
            vec![
                "halt".to_owned(),
                "--db=/var/lib/ballast/audit.sqlite".to_owned(),
                "--reason=manual stop".to_owned(),
            ]
        );
        assert_eq!(
            op.args(OperatorAction::Clear, "soak start"),
            vec![
                "clear".to_owned(),
                "--db=/var/lib/ballast/audit.sqlite".to_owned(),
                "--reason=soak start".to_owned(),
            ]
        );
    }

    #[test]
    fn cli_operator_rejects_empty_reason_before_spawning() {
        let op = CliOperator::new("/definitely/not/a/binary", "/tmp/never.sqlite");
        let err = op.run_cli(OperatorAction::Clear, "   ").unwrap_err();
        assert!(err.contains("must not be empty"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn cli_operator_spawns_executable_and_surfaces_failures() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("args.txt");
        let ok_script = dir.path().join("fake-engine-ok.sh");
        std::fs::write(
            &ok_script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
                record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ok_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let op = CliOperator::new(&ok_script, dir.path().join("audit.sqlite"));
        op.run_cli(OperatorAction::Clear, "soak start").unwrap();
        let recorded = std::fs::read_to_string(&record).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines.len(), 3, "{recorded}");
        assert_eq!(lines[0], "clear");
        assert!(lines[1].starts_with("--db="));
        assert_eq!(lines[2], "--reason=soak start");

        let fail_script = dir.path().join("fake-engine-fail.sh");
        std::fs::write(
            &fail_script,
            "#!/bin/sh\necho 'database is locked' >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let failing = CliOperator::new(&fail_script, dir.path().join("audit.sqlite"));
        let err = failing
            .run_cli(OperatorAction::Halt, "manual stop")
            .unwrap_err();
        assert!(err.contains("failed"), "{err}");
        assert!(err.contains("database is locked"), "{err}");

        let missing = CliOperator::new(dir.path().join("missing-bin"), dir.path().join("a.sqlite"));
        let err = missing
            .run_cli(OperatorAction::Halt, "manual stop")
            .unwrap_err();
        assert!(err.contains("failed to run"), "{err}");
    }
}
