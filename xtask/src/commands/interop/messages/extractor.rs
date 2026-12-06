//! Message extraction and parsing from rsync output.

use crate::error::{TaskError, TaskResult};
use std::path::Path;
use std::process::{Command, Stdio};

/// A message extracted from rsync output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Message {
    /// The raw message text (before normalization).
    pub text: String,
    /// The severity level (Error, Warning, Info) if detected.
    pub severity: Option<Severity>,
    /// The role trailer (e.g., "sender", "receiver") if present.
    pub role: Option<String>,
}

/// Message severity levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    Error,
    Warning,
    #[allow(dead_code)]
    Info,
}

impl Message {
    /// Create a new message from raw text.
    pub fn new(text: String) -> Self {
        let (severity, role) = Self::parse_metadata(&text);
        Self {
            text,
            severity,
            role,
        }
    }

    /// Parse severity and role trailer from message text.
    fn parse_metadata(text: &str) -> (Option<Severity>, Option<String>) {
        let severity = if text.contains("error") || text.contains("ERROR") {
            Some(Severity::Error)
        } else if text.contains("warning") || text.contains("WARNING") {
            Some(Severity::Warning)
        } else {
            None
        };

        // Extract role trailer like [sender], [receiver], [generator]
        let role = if let Some(start) = text.rfind('[') {
            if let Some(end) = text[start..].find(']') {
                let trailer = &text[start + 1..start + end];
                if trailer.contains("sender")
                    || trailer.contains("receiver")
                    || trailer.contains("generator")
                    || trailer.contains("server")
                    || trailer.contains("client")
                    || trailer.contains("daemon")
                {
                    let role_part = trailer.split('=').next().unwrap_or(trailer);
                    Some(role_part.trim().to_owned())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        (severity, role)
    }
}

/// Extract messages from rsync stderr output.
pub fn extract_messages_from_output(stderr: &str) -> Vec<Message> {
    stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| Message::new(line.to_owned()))
        .collect()
}

/// Message test scenario for capturing specific messages.
#[derive(Debug, Clone)]
pub struct MessageScenario {
    /// Unique name for this scenario.
    pub name: String,
    /// Command-line arguments to pass to rsync.
    pub args: Vec<String>,
    /// Optional shell commands to run before executing the test.
    pub setup: Option<String>,
    /// Description of what messages this scenario should produce.
    #[allow(dead_code)]
    pub description: String,
}

/// Options for running message extraction.
#[derive(Debug, Clone, Default)]
pub struct ExtractorOptions {
    /// Enable verbose output.
    pub verbose: bool,
    /// Show stdout/stderr from rsync commands.
    pub show_output: bool,
    /// Directory to save rsync logs (uses --log-file).
    pub log_dir: Option<String>,
    /// Version of the binary under test: names the log file and selects
    /// its [`oracle_args`].
    pub version: Option<String>,
}

/// Arguments an upstream release needs before its output can be trusted.
///
/// upstream: log.c:rwrite() before 3.2.0 - the iconv loop reads `errno` after
/// `iconvbufs()` and treats any value but 0 and E2BIG as a bad input byte,
/// without checking that input is left. The SIGCHLD handler does not save
/// `errno`, so a child exiting at that point leaves ECHILD there: the loop
/// prints the byte past the message, takes the length below zero and writes
/// process memory to stderr. Fixed by c0c6a97c3 ("Try to fix the iconv crash
/// in bug 11338"), first released in 3.2.0. `-8` keeps `ic_chck` closed
/// (rsync.c:setup_iconv()), so that loop is never entered; it changes no
/// message made of ASCII bytes.
///
/// A `--daemon` command line gets nothing: upstream parses it with
/// `long_daemon_options` (options.c), which has no `-8` and answers
/// `-8: unknown option (in daemon mode)`.
fn oracle_args(version: Option<&str>, scenario_args: &[String]) -> &'static [&'static str] {
    if scenario_args.iter().any(|arg| arg == "--daemon") {
        return &[];
    }
    let mut parts = version
        .unwrap_or_default()
        .split('.')
        .map(|part| part.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) if (major, minor) < (3, 2) => &["-8"],
        _ => &[],
    }
}

impl MessageScenario {
    /// Build the argument vector: the binary in place of the literal `rsync`,
    /// then [`oracle_args`], the scenario's own arguments and the log file.
    fn command_line(&self, rsync_binary: &Path, options: &ExtractorOptions) -> Vec<String> {
        let mut cmd_args = self.args.clone();
        if !cmd_args.is_empty() && cmd_args[0] == "rsync" {
            cmd_args[0] = rsync_binary.to_string_lossy().to_string();
            let quirks = oracle_args(options.version.as_deref(), &self.args);
            cmd_args.splice(1..1, quirks.iter().map(|arg| (*arg).to_owned()));
        }

        if let Some(ref log_dir) = options.log_dir {
            let version_str = options.version.as_deref().unwrap_or("unknown");
            let log_file = format!("{}/{}-{}-msg.log", log_dir, self.name, version_str);
            cmd_args.push(format!("--log-file={}", log_file));
        }
        cmd_args
    }

    /// Execute this scenario and extract messages.
    pub fn execute(
        &self,
        rsync_binary: &Path,
        options: &ExtractorOptions,
    ) -> TaskResult<Vec<Message>> {
        let temp_dir = tempfile::tempdir().map_err(|e| {
            TaskError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "Failed to create temp dir for scenario '{}': {}",
                    self.name, e
                ),
            ))
        })?;

        let work_dir = temp_dir.path();

        if options.verbose {
            eprintln!(
                "[extractor] Executing scenario '{}' in {}",
                self.name,
                work_dir.display()
            );
        }

        if let Some(ref setup) = self.setup {
            if options.verbose {
                eprintln!("[extractor] Running setup: {}", setup);
            }

            Command::new("bash")
                .arg("-c")
                .arg(setup)
                .current_dir(work_dir)
                .status()
                .map_err(|e| {
                    TaskError::Io(std::io::Error::new(
                        e.kind(),
                        format!("Failed to run setup for '{}': {}", self.name, e),
                    ))
                })?;
        }

        let cmd_args = self.command_line(rsync_binary, options);

        if options.verbose {
            eprintln!("[extractor] Executing: {:?}", cmd_args);
        }

        let mut cmd = Command::new(rsync_binary);
        cmd.args(&cmd_args[1..])
            .current_dir(work_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let output = cmd.output().map_err(|e| {
            TaskError::Io(std::io::Error::new(
                e.kind(),
                format!("Failed to execute rsync: {}", e),
            ))
        })?;

        if options.show_output {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stdout.is_empty() {
                eprintln!("[extractor] stdout:\n{}", stdout);
            }
            if !stderr.is_empty() {
                eprintln!("[extractor] stderr:\n{}", stderr);
            }
        }

        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        Ok(extract_messages_from_output(&stderr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_error_message_with_role() {
        let msg = Message::new("rsync: error in file IO [sender=0.5.0]".to_owned());
        assert_eq!(msg.severity, Some(Severity::Error));
        assert_eq!(msg.role, Some("sender".to_owned()));
    }

    #[test]
    fn test_parse_warning_message() {
        let msg = Message::new("rsync: warning: some files vanished".to_owned());
        assert_eq!(msg.severity, Some(Severity::Warning));
    }

    /// rsync before 3.2.0 can write process memory after a message (stale
    /// errno in log.c:rwrite()). `-8` must reach exactly those releases:
    /// without it their goldens are compared against garbage, and on a fixed
    /// release it would change the command the golden was recorded from.
    #[test]
    fn oracle_args_close_the_iconv_loop_before_3_2_0_only() {
        for version in ["2.6.9", "3.0.9", "3.1.3"] {
            assert_eq!(oracle_args(Some(version), &[]), ["-8"], "{version}");
        }
        for version in ["3.2.0", "3.4.4", "3.5.2", "4.0.0", "unknown"] {
            assert!(oracle_args(Some(version), &[]).is_empty(), "{version}");
        }
        assert!(oracle_args(None, &[]).is_empty());
    }

    /// Daemon mode has its own option table without `-8`; passing it there
    /// turns every daemon scenario into an "unknown option" failure.
    #[test]
    fn oracle_args_leave_a_daemon_command_line_alone() {
        let daemon = ["rsync", "--daemon", "--server", "."].map(str::to_owned);
        assert!(oracle_args(Some("3.0.9"), &daemon).is_empty());
        let client = ["rsync", "--server", "."].map(str::to_owned);
        assert_eq!(oracle_args(Some("3.0.9"), &client), ["-8"]);
    }

    /// The oracle arguments are options, so they must precede the operands
    /// and follow the binary; the scenario's own arguments stay in order.
    #[test]
    fn command_line_puts_oracle_args_between_binary_and_scenario_args() {
        let scenario = MessageScenario {
            name: "remote_not_found".to_owned(),
            args: ["rsync", "-e", "/nonexistent/shell", "src", "remote:dest"]
                .map(str::to_owned)
                .to_vec(),
            setup: None,
            description: String::new(),
        };
        let line = |version: &str| {
            let options = ExtractorOptions {
                version: Some(version.to_owned()),
                ..ExtractorOptions::default()
            };
            scenario.command_line(Path::new("/up/rsync"), &options)
        };

        assert_eq!(
            line("3.0.9"),
            [
                "/up/rsync",
                "-8",
                "-e",
                "/nonexistent/shell",
                "src",
                "remote:dest"
            ]
        );
        assert_eq!(
            line("3.5.2"),
            [
                "/up/rsync",
                "-e",
                "/nonexistent/shell",
                "src",
                "remote:dest"
            ]
        );
    }

    #[test]
    fn test_extract_messages_from_output() {
        let stderr = "rsync: error in file IO\nrsync: warning: file vanished\n\n";
        let messages = extract_messages_from_output(stderr);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].severity, Some(Severity::Error));
        assert_eq!(messages[1].severity, Some(Severity::Warning));
    }
}
