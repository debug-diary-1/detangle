//! The project's own checks: its type-check and its tests, run as shell
//! commands from the project root.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result};
use serde::Serialize;

/// What the user asked for a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    /// Find the project's own command.
    Auto,
    /// Explicitly none.
    Off,
    Command(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub command: String,
    /// Times the command ran.
    pub runs: usize,
    /// Wall time of the run on the unchanged tree.
    pub baseline_ms: u64,
}

pub struct Outcome {
    pub ok: bool,
    /// The end of the command's output, for the message when it fails.
    pub tail: String,
    pub ms: u64,
}

/// The command as the platform's shell runs it.
#[cfg(windows)]
fn shell(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    // The command goes to cmd as written: quoted the way Rust quotes an
    // argument, cmd would pass `\"` on to the program. With /S, cmd drops
    // the outer pair of quotes and runs what is between them.
    let mut c = Command::new("cmd");
    c.raw_arg("/S").raw_arg("/C").raw_arg(format!("\"{command}\""));
    c
}

#[cfg(not(windows))]
fn shell(command: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", command]);
    c
}

/// Ends the check's processes if this one dies before the check is over.
///
/// A killed `fix` can't stop what it started, so a second process waits on
/// a pipe only `fix` holds the other end of. However `fix` ends, the pipe
/// closes, and the watcher ends its own process group, which the check
/// was started in: the shell, the test runner and its workers. It asks
/// first and kills a second later; the second round also reaches a process
/// that was being started while the first went out, which macOS can miss.
/// Unix only; on Windows a check outlives a killed `fix`.
#[cfg(unix)]
struct Watch {
    watcher: std::process::Child,
    _held: std::io::PipeWriter,
}

#[cfg(unix)]
impl Watch {
    /// Started before the check, so that there is no moment at which the
    /// check runs unwatched.
    fn start() -> Option<Watch> {
        use std::os::unix::process::CommandExt;
        let (read, held) = std::io::pipe().ok()?;
        // A group of its own: Ctrl-C in the terminal must not end the
        // watcher before it has done its work.
        let watcher = Command::new("sh")
            .args(["-c", "read _; trap '' TERM; kill -s TERM 0; sleep 1; kill -s KILL 0"])
            .stdin(read)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .ok()?;
        Some(Watch { watcher, _held: held })
    }
}

#[cfg(unix)]
impl Drop for Watch {
    fn drop(&mut self) {
        // The check is over: the watcher goes first, so that the pipe
        // closing after it finds nobody to act on it.
        let _ = self.watcher.kill();
        let _ = self.watcher.wait();
    }
}

impl Check {
    pub fn run(&mut self, root: &Path) -> Result<Outcome> {
        let t = Instant::now();
        let mut cmd = shell(&self.command);
        // CI=true makes test runners run once instead of watching.
        cmd.current_dir(root).env("CI", "true").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Without a watcher the check stays in this process's group, where
        // at least what the terminal sends reaches both.
        #[cfg(unix)]
        let _watch = Watch::start().inspect(|w| {
            use std::os::unix::process::CommandExt;
            cmd.process_group(w.watcher.id() as i32);
        });
        let child = cmd.spawn().with_context(|| format!("running {}", self.command))?;
        let out = child.wait_with_output().with_context(|| format!("running {}", self.command))?;
        self.runs += 1;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        let lines: Vec<&str> = text.lines().collect();
        let tail = lines[lines.len().saturating_sub(30)..].join("\n");
        Ok(Outcome { ok: out.status.success(), tail, ms: t.elapsed().as_millis() as u64 })
    }
}

fn package_manager(root: &Path) -> &'static str {
    let mut dir = Some(root);
    while let Some(d) = dir {
        for (lock, pm) in [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lockb", "bun"),
            ("bun.lock", "bun"),
            ("package-lock.json", "npm"),
        ] {
            if d.join(lock).is_file() {
                return pm;
            }
        }
        dir = d.parent();
    }
    "npm"
}

fn scripts(root: &Path) -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("scripts").and_then(|s| s.as_object().cloned()))
        .unwrap_or_default()
}

const TYPECHECK_SCRIPTS: &[&str] =
    &["typecheck", "type-check", "check-types", "check:types", "types:check", "test:typecheck", "test:types", "lint:types", "tsc"];

/// The project's type-check: a package.json script with a conventional
/// name, else the installed `tsc` on the root tsconfig.
pub fn detect_typecheck(root: &Path) -> Option<String> {
    let s = scripts(root);
    let pm = package_manager(root);
    if let Some(name) = TYPECHECK_SCRIPTS.iter().find(|n| s.contains_key(**n)) {
        return Some(format!("{pm} run {name}"));
    }
    let tsc = root.join("node_modules/.bin").join(if cfg!(windows) { "tsc.cmd" } else { "tsc" });
    (root.join("tsconfig.json").is_file() && tsc.is_file()).then(|| {
        if cfg!(windows) { r"node_modules\.bin\tsc --noEmit -p .".to_string() } else { "node_modules/.bin/tsc --noEmit -p .".to_string() }
    })
}

/// The project's tests: its `test` script, unless that is npm's placeholder.
pub fn detect_test(root: &Path) -> Option<String> {
    let s = scripts(root);
    let test = s.get("test")?.as_str()?;
    // `bun test` is bun's own runner, not the script.
    (!test.contains("no test specified")).then(|| match package_manager(root) {
        "bun" => "bun run test".to_string(),
        pm => format!("{pm} test"),
    })
}

pub fn resolve(name: &'static str, wanted: &Wanted, root: &Path) -> Result<Option<Check>> {
    let command = match wanted {
        Wanted::Off => return Ok(None),
        Wanted::Command(c) => c.clone(),
        Wanted::Auto => {
            let found = if name == "typecheck" { detect_typecheck(root) } else { detect_test(root) };
            match found {
                Some(c) => c,
                None => anyhow::bail!(
                    "no {name} command found for this project; a fix is only kept when the project's own checks pass. \
                     Pass --{name} '<command>', or --no-{name} to go without it"
                ),
            }
        }
    };
    Ok(Some(Check { name, command, runs: 0, baseline_ms: 0 }))
}
