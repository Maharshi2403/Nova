//! Rust-owned Bash parsing and bounded merged output. Shell syntax is represented as
//! an explicit shell argv, so ordinary command-prefix grants cannot authorize it.
use super::command::{CommandOutput, ENV_ALLOWLIST, kill_tree};
use std::{
    collections::VecDeque,
    io::Read,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::process::{Child, Command};

pub(super) const OUTPUT_LIMIT: usize = 30_000;

pub(super) fn parse(command: &str) -> Result<Vec<String>, &'static str> {
    if command.len() > 64 * 1024 || command.contains('\0') {
        return Err("command is too long or contains NUL");
    }
    let words = shlex::split(command).ok_or("invalid command quoting")?;
    if words.is_empty() {
        return Err("empty command");
    }
    let mut quote = None;
    let mut escaped = false;
    let mut shell = false;
    for c in command.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        match (quote, c) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (Some('\''), _) => {}
            (_, '$' | '`')
            | (None, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '\n' | '*' | '?' | '[' | '~') => {
                shell = true
            }
            _ => {}
        }
    }
    shell |= words[0].contains('=');
    if shell {
        #[cfg(unix)]
        {
            Ok(vec!["sh".into(), "-c".into(), command.into()])
        }
        #[cfg(not(unix))]
        {
            Err("shell syntax is unavailable on this platform; use a simple command")
        }
    } else {
        Ok(words)
    }
}

/// Retains the beginning and the most recent tail while always draining the pipe.
#[derive(Default)]
pub(super) struct Output {
    first: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
}
impl Output {
    fn push(&mut self, bytes: &[u8]) {
        const HALF: usize = (OUTPUT_LIMIT - 100) / 2;
        self.total = self.total.saturating_add(bytes.len());
        let first = bytes.len().min(HALF.saturating_sub(self.first.len()));
        self.first.extend_from_slice(&bytes[..first]);
        self.tail.extend(&bytes[first..]);
        while self.tail.len() > HALF {
            self.tail.pop_front();
        }
    }
    pub fn render(&self) -> (String, bool) {
        let missing = self
            .total
            .saturating_sub(self.first.len() + self.tail.len());
        let mut text = String::from_utf8_lossy(&self.first).into_owned();
        if missing > 0 {
            text.push_str(&format!("\n... [{missing} bytes omitted] ...\n"));
        }
        text.push_str(&String::from_utf8_lossy(
            &self.tail.iter().copied().collect::<Vec<_>>(),
        ));
        (harness_core::redaction::redact(&text), missing > 0)
    }
}

pub(super) struct ManagedChild(pub Child, Option<u32>);
impl Drop for ManagedChild {
    fn drop(&mut self) {
        // Drop also runs when a foreground tool future is cancelled. kill_on_drop by
        // itself would kill only the shell and leave its grandchildren running.
        if let Some(pid) = self.1 {
            #[cfg(unix)]
            let _ = std::process::Command::new("/bin/kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            #[cfg(windows)]
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.0.start_kill();
    }
}

pub(super) struct Process {
    pub child: ManagedChild,
    pub output: Arc<Mutex<Output>>,
    pub started: Instant,
    pub done: tokio::sync::oneshot::Receiver<bool>,
}

impl Process {
    pub fn spawn(cwd: &Path, argv: &[String]) -> std::io::Result<Self> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| std::io::Error::other("empty argv"))?;
        let (mut reader, writer) = std::io::pipe()?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer.try_clone()?))
            .stderr(Stdio::from(writer))
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        for name in ENV_ALLOWLIST {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.env("PYTHONUTF8", "1");
        let child = cmd.spawn()?;
        let pid = child.id();
        let child = ManagedChild(child, pid);
        drop(cmd); // Close the parent's copies of both pipe writers.
        let output = Arc::new(Mutex::new(Output::default()));
        let captured = output.clone();
        let (done_tx, done) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("nova-shell-output".into())
            .spawn(move || {
                let mut bytes = [0; 8192];
                loop {
                    match reader.read(&mut bytes) {
                        Ok(0) => {
                            let _ = done_tx.send(true);
                            return;
                        }
                        Err(_) => {
                            let _ = done_tx.send(false);
                            return;
                        }
                        Ok(n) => {
                            if let Ok(mut output) = captured.lock() {
                                output.push(&bytes[..n]);
                            }
                        }
                    }
                }
            })?;
        Ok(Self {
            child,
            output,
            started: Instant::now(),
            done,
        })
    }

    pub async fn finish(mut self, timeout: Duration) -> std::io::Result<CommandOutput> {
        let (code, timed_out) = match tokio::time::timeout(timeout, self.child.0.wait()).await {
            Ok(status) => (status?.code(), false),
            Err(_) => {
                kill_tree(&mut self.child.0).await;
                (None, true)
            }
        };
        // Descendants may still hold the output pipe after their direct parent exits.
        drop(self.child);
        // The reader is bounded and owns no process privileges. Allow it to drain the
        // closed pipe without blocking a Tokio worker thread.
        if !matches!(
            tokio::time::timeout(Duration::from_secs(1), self.done).await,
            Ok(Ok(true))
        ) {
            return Err(std::io::Error::other(
                "merged output capture did not finish",
            ));
        }
        let (text, truncated) = self
            .output
            .lock()
            .map_err(|_| std::io::Error::other("output capture poisoned"))?
            .render();
        Ok(CommandOutput {
            exit_code: code,
            timed_out,
            duration: self.started.elapsed(),
            stdout: text,
            stderr: String::new(),
            truncated,
        })
    }
}
