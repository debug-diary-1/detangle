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
/// On Windows a job does this work (`Job`).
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

/// The Windows way of ending a check with `fix`: the check's process is
/// put in a job that kills its processes when the last handle to it
/// closes. Only `fix` holds one, and the system closes it however `fix`
/// ends. What the check had started in the instant before it joined the
/// job is not in it.
#[cfg(windows)]
struct Job(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
mod job {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
        pub fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, len: u32) -> i32;
        pub fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }

    pub const EXTENDED_LIMIT_INFORMATION: i32 = 9;
    pub const KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[repr(C)]
    #[derive(Default)]
    pub struct BasicLimits {
        pub per_process_user_time: i64,
        pub per_job_user_time: i64,
        pub limit_flags: u32,
        pub minimum_working_set: usize,
        pub maximum_working_set: usize,
        pub active_processes: u32,
        pub affinity: usize,
        pub priority_class: u32,
        pub scheduling_class: u32,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    pub struct ExtendedLimits {
        pub basic: BasicLimits,
        pub io_counters: [u64; 6],
        pub process_memory: usize,
        pub job_memory: usize,
        pub peak_process_memory: usize,
        pub peak_job_memory: usize,
    }
}

#[cfg(windows)]
impl Job {
    /// A job holding `check`. Without one the check runs as it did before
    /// there were jobs here.
    fn over(check: &std::process::Child) -> Option<Job> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        // SAFETY: no attributes and no name are asked for; the handle that
        // comes back, when one does, is this process's alone to close.
        let job = unsafe {
            let raw = job::CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if raw.is_null() {
                return None;
            }
            Job(OwnedHandle::from_raw_handle(raw.cast()))
        };
        // SAFETY: both handles are open for the length of the call.
        let joined = job.limit(job::KILL_ON_JOB_CLOSE) && unsafe { job::AssignProcessToJobObject(job.0.as_raw_handle().cast(), check.as_raw_handle().cast()) } != 0;
        if !joined {
            job.limit(0);
            return None;
        }
        Some(job)
    }

    fn limit(&self, flags: u32) -> bool {
        use std::os::windows::io::AsRawHandle;
        let info = job::ExtendedLimits { basic: job::BasicLimits { limit_flags: flags, ..Default::default() }, ..Default::default() };
        // SAFETY: the handle is open, and `info` is a whole structure of
        // the kind and size the call is told it gets.
        unsafe {
            job::SetInformationJobObject(
                self.0.as_raw_handle().cast(),
                job::EXTENDED_LIMIT_INFORMATION,
                (&raw const info).cast(),
                std::mem::size_of::<job::ExtendedLimits>() as u32,
            ) != 0
        }
    }

    /// The check is over: what it left running is left running, as on
    /// other systems, when the handle closes.
    fn release(self) {
        self.limit(0);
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
        #[cfg(windows)]
        let job = Job::over(&child);
        let out = child.wait_with_output().with_context(|| format!("running {}", self.command));
        #[cfg(windows)]
        if let Some(job) = job {
            job.release();
        }
        let out = out?;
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::io::Read;

    /// The handle closing without a release is what `fix` dying looks like
    /// to the system: the check and what it started end.
    #[test]
    fn a_job_that_closes_ends_the_check_and_what_it_started() {
        // `cmd` idles until the flag file is there, which is written once
        // `cmd` is in its job: the long `ping` it then starts is in the job
        // for certain. That `ping` has started when it is heard from; the
        // idling ones before it write nowhere and don't hold the pipe.
        let flag = |n: u32| std::env::temp_dir().join(format!("detangle-job-flag-{}-{n}", std::process::id()));
        let run = |seconds: u32, flag: &Path| {
            let _ = std::fs::remove_file(flag);
            let wait = format!("(for /L %i in (1,1,60) do @if not exist \"{}\" ping -n 2 127.0.0.1 >NUL)", flag.display());
            // Without the flag by then, no long `ping` at all: the test fails
            // waiting to hear from it rather than pass on one outside the job.
            let mut cmd = shell(&format!("{wait} & if exist \"{}\" ping -n {seconds} 127.0.0.1", flag.display()));
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
            cmd.spawn().unwrap()
        };
        let hear = |check: &mut std::process::Child| {
            let mut first = [0u8; 1];
            check.stdout.as_mut().unwrap().read_exact(&mut first).unwrap();
        };

        let at = flag(0);
        let mut check = run(30, &at);
        let job = Job::over(&check).expect("a job");
        std::fs::write(&at, "").unwrap();
        hear(&mut check);
        let t = Instant::now();
        drop(job);
        // The pipe ends when `cmd` and its `ping` are both gone: long
        // before the half minute the pings would take. (How the processes
        // ended says nothing: a job ends them with the code of a success.)
        let mut said = Vec::new();
        check.stdout.take().unwrap().read_to_end(&mut said).unwrap();
        let _ = check.wait();
        assert!(t.elapsed() < std::time::Duration::from_secs(15), "took {:?}", t.elapsed());
        let _ = std::fs::remove_file(&at);

        // Released, the job ends nothing.
        let at = flag(1);
        let mut check = run(8, &at);
        Job::over(&check).expect("a job").release();
        std::fs::write(&at, "").unwrap();
        hear(&mut check);
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(check.try_wait().unwrap().is_none(), "the check was ended");
        check.kill().unwrap();
        let _ = check.wait();
        let _ = std::fs::remove_file(&at);
    }
}
