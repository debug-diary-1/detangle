//! `detangle fix`: rewrites source to remove import cycles and rule
//! violations, and keeps a change only when the dependency graph improves
//! and the project's own type-check and tests still pass.
//!
//! A strategy (`type_only`, ...) looks at the graph and proposes
//! `Candidate`s: complete new contents for the files it touches. The driver
//! writes one, rebuilds the graph and keeps it only if nothing got worse and
//! something got better. When no strategy has anything left, the project's
//! checks run; if one fails, the first change that breaks it is found by
//! bisection, undone and never proposed again.
//!
//! Progress is journalled (`journal`), so an interrupted run continues
//! where it stopped the next time `detangle fix` runs. A dry run plans in a
//! copy of the project (`mirror`) and writes nothing to the project.

pub mod barrel;
pub mod decls;
pub mod exports;
pub mod journal;
pub mod mirror;
pub mod model;
pub mod move_decl;
pub mod type_only;
pub mod verify;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::graph::Graph;
use crate::rules::Violation;
use crate::{Analysis, CacheArgs, Project};
use verify::{Check, Wanted};

/// One proposed rewrite: all of it is kept, or none.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The strategy's name.
    pub kind: &'static str,
    /// Identifies the rewrite across rounds, so a rejected one isn't tried again.
    pub key: String,
    /// One line for the report.
    pub summary: String,
    /// Files to write (their complete new contents) or, with `None`, delete.
    pub writes: Vec<(PathBuf, Option<String>)>,
}

/// What a strategy sees.
pub struct Ctx<'a> {
    pub graph: &'a Graph,
    pub violations: &'a [Violation],
    /// Edges worth removing: those in a cycle and those a rule forbids.
    pub targets: Vec<usize>,
}

impl Ctx<'_> {
    pub fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
}

type Strategy = fn(&Ctx) -> Vec<Candidate>;

/// Cheapest and safest first.
const STRATEGIES: &[(&str, Strategy)] =
    &[(type_only::KIND, type_only::propose), (barrel::KIND, barrel::propose), (move_decl::KIND, move_decl::propose)];

pub struct Options {
    pub path: PathBuf,
    pub config: Option<PathBuf>,
    pub mode: Option<String>,
    pub cache: CacheArgs,
    pub typecheck: Wanted,
    pub test: Wanted,
    /// Report what would change, planning in a copy: the project is only read.
    pub dry_run: bool,
    /// Strategies to use (empty: all).
    pub only: Vec<String>,
    /// Throw away the progress of an interrupted run and start over.
    pub restart: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Metrics {
    /// Strongly connected groups of modules.
    pub cycle_groups: usize,
    pub modules_in_cycles: usize,
    /// Imports that are part of a cycle.
    pub circular_edges: usize,
    /// Rule violations between two local modules that aren't cycles (a
    /// missing package or an unresolved import is not something a rewrite
    /// of imports fixes).
    pub violations: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub kind: &'static str,
    pub summary: String,
    pub files: Vec<String>,
    /// "kept", "proposed" (dry run) or "rejected".
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub root: String,
    pub dry_run: bool,
    pub before: Metrics,
    pub after: Metrics,
    /// Cycle groups of `before` none of whose modules is in a cycle any more.
    pub cycle_groups_removed: usize,
    pub checks: Vec<Check>,
    pub changes: Vec<Change>,
    /// Unified diff of everything kept (or, in a dry run, proposed).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub diff: String,
}

/// The state of the graph a rewrite is judged by.
#[derive(Clone)]
struct State {
    metrics: Metrics,
    /// (rule, from, to) of every violation that isn't a cycle.
    keys: BTreeSet<(String, String, String)>,
    /// The cycle groups, as module ids.
    groups: Vec<BTreeSet<String>>,
    /// Imports that resolve to nothing: a rewrite must not add one.
    unresolved: BTreeSet<String>,
    /// The project's own modules.
    local: BTreeSet<String>,
}

impl State {
    fn of(a: &Analysis) -> State {
        let g = &a.graph;
        let keys: BTreeSet<_> = a
            .violations
            .iter()
            .filter(|v| v.cycle.is_empty())
            .map(|v| (v.rule.clone(), v.source_id(g).to_string(), v.target_id(g).unwrap_or("").to_string()))
            .collect();
        State {
            metrics: Metrics {
                cycle_groups: g.cycles.len(),
                modules_in_cycles: g.cycles.iter().map(Vec::len).sum(),
                circular_edges: g.edges.iter().filter(|e| e.circular).count(),
                violations: a
                    .violations
                    .iter()
                    .filter(|v| v.cycle.is_empty() && v.to.is_some_and(|t| v.graph(g).modules[t].kind == crate::graph::ModuleKind::Local))
                    .count(),
            },
            groups: g.cycles.iter().map(|c| c.iter().map(|&m| g.modules[m].id.clone()).collect()).collect(),
            unresolved: g.modules.iter().filter(|m| m.kind == crate::graph::ModuleKind::Unresolved).map(|m| m.id.clone()).collect(),
            local: g.modules.iter().filter(|m| m.kind == crate::graph::ModuleKind::Local).map(|m| m.id.clone()).collect(),
            keys,
        }
    }

    /// Nothing got worse and something got better. A violation that only
    /// changed files with the code it is in (the same rule about the same
    /// target, among the files the change wrote) isn't a new one. Between
    /// two modules of the project it has to be gone from where it was, so
    /// their number can't grow; an import of a package may stay there too
    /// (moved code brings the imports it needs).
    fn improves_on(&self, before: &State, written: &BTreeSet<String>) -> bool {
        let mut gone: Vec<&(String, String, String)> = before.keys.difference(&self.keys).filter(|b| written.contains(&b.1)).collect();
        let carried = self.keys.difference(&before.keys).all(|k| {
            written.contains(&k.1)
                && if self.local.contains(&k.2) {
                    gone.iter().position(|b| b.0 == k.0 && b.2 == k.2).map(|i| gone.swap_remove(i)).is_some()
                } else {
                    before.keys.iter().any(|b| b.0 == k.0 && b.2 == k.2 && written.contains(&b.1))
                }
        });
        carried
            && self.unresolved.is_subset(&before.unresolved)
            && self.metrics.circular_edges <= before.metrics.circular_edges
            && (self.metrics.circular_edges < before.metrics.circular_edges || self.keys.len() < before.keys.len())
    }
}

/// Edges a rewrite should try to remove. Not a cycle's import of built
/// output: what that holds isn't the source to work on.
fn targets(a: &Analysis) -> Vec<usize> {
    let g = &a.graph;
    let mut set: BTreeSet<usize> = g.edges.iter().enumerate().filter(|(_, e)| e.circular && e.source.is_none()).map(|(i, _)| i).collect();
    for v in a.violations.iter().filter(|v| v.cycle.is_empty() && matches!(v.scope, crate::config::Scope::Module)) {
        let Some(to) = v.to.filter(|&t| g.modules[t].kind == crate::graph::ModuleKind::Local) else { continue };
        set.extend(g.out[v.from].iter().copied().filter(|&e| g.edges[e].to == to));
    }
    set.into_iter().collect()
}

/// A change that passed the graph test, with what it replaced.
#[derive(Clone)]
struct Applied {
    candidate: Candidate,
    /// Contents before the change (`None`: the file didn't exist).
    previous: Vec<(PathBuf, Option<String>)>,
}

struct Fixer {
    project: Project,
    root: PathBuf,
    /// Every file a kept change touched, as it was before `fix` ran.
    original: HashMap<PathBuf, Option<String>>,
    /// Every file `fix` wrote at all, as it was before: what to put back
    /// when the run can't go on.
    attempted: HashMap<PathBuf, Option<String>>,
    dry_run: bool,
    /// Continuing an interrupted run: what its checks passed with has to
    /// pass once more before this run ends, in case something they read
    /// changed in between.
    unconfirmed: bool,
    /// A change of the interrupted run that the graph no longer accepts:
    /// rejected once the journal is open.
    stale: Option<Candidate>,
    applied: Vec<Applied>,
    rejected: HashSet<String>,
    changes: Vec<Change>,
    only: Vec<String>,
    journal: Option<journal::Journal>,
    /// The first `good` applied changes pass the checks together.
    good: usize,
    /// The first `bad.0` applied changes fail the check `bad.1` (its output: `bad.2`).
    bad: Option<(usize, &'static str, String)>,
    /// When the checks last ran (or the run began).
    since_check: std::time::Instant,
    /// How long planning may go on with unverified changes before the
    /// checks run on what there is, so an interrupted run has kept work.
    checkpoint: std::time::Duration,
}

fn static_kind(kind: &str) -> Option<&'static str> {
    STRATEGIES.iter().map(|(n, _)| *n).find(|n| *n == kind)
}

/// How the name of a file being written ends, until it replaces the real one.
const TMP: &str = ".detangle-tmp";

/// Writes (or, with `None`, removes) a file. The new contents replace the
/// old in one step, so a run that is killed leaves the file whole: as it
/// was or as it was meant to be.
fn write(path: &Path, contents: Option<&str>) -> Result<()> {
    match contents {
        Some(c) => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            // A sibling of its own, made only if nothing has that name.
            let (tmp, mut file) = (0u32..)
                .find_map(|n| {
                    let mut name = path.file_name().unwrap_or_default().to_os_string();
                    name.push(format!(".{}-{n}{TMP}", std::process::id()));
                    let tmp = path.with_file_name(name);
                    let mut options = std::fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    // In place of a file that exists, it is the owner's alone
                    // until it is given that file's permissions.
                    #[cfg(unix)]
                    if path.exists() {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    match options.open(&tmp) {
                        Ok(f) => Some(Ok((tmp, f))),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => None,
                        Err(e) => Some(Err(e)),
                    }
                })
                .expect("an unbounded range")
                .with_context(|| format!("writing {}", path.display()))?;
            let replaced = std::io::Write::write_all(&mut file, c.as_bytes())
                .and_then(|_| match std::fs::metadata(path) {
                    Ok(m) => std::fs::set_permissions(&tmp, m.permissions()),
                    Err(_) => Ok(()),
                })
                .and_then(|_| {
                    drop(file);
                    std::fs::rename(&tmp, path)
                });
            if replaced.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            replaced.with_context(|| format!("writing {}", path.display()))
        }
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", path.display())),
            _ => Ok(()),
        },
    }
}

impl Fixer {
    fn analyze(&self) -> Result<Analysis> {
        self.project.analyze_with(false)
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    fn put(&mut self, writes: &[(PathBuf, Option<String>)]) -> Result<()> {
        for (p, c) in writes {
            write(p, c.as_deref())?;
        }
        let paths: Vec<PathBuf> = writes.iter().map(|(p, _)| p.clone()).collect();
        self.project.session_mut().update(&paths)
    }

    fn record(&mut self, c: &Candidate, status: &'static str, reason: Option<String>) {
        let files = c.writes.iter().map(|(p, _)| self.rel(p)).collect();
        self.changes.push(Change { kind: c.kind, summary: c.summary.clone(), files, status, reason });
    }

    /// Rejects `c` for good, with a line in the report when `reason` is given.
    fn reject(&mut self, c: &Candidate, reason: Option<String>) -> Result<()> {
        self.rejected.insert(c.key.clone());
        let shown = reason.as_ref().map(|r| journal::Rejection {
            kind: c.kind.to_string(),
            summary: c.summary.clone(),
            files: c.writes.iter().map(|(p, _)| self.rel(p)).collect(),
            reason: r.clone(),
        });
        if let Some(j) = &mut self.journal {
            j.rejected(&c.key, shown)?;
        }
        if reason.is_some() {
            self.record(c, "rejected", reason);
        }
        Ok(())
    }

    /// Whether planning should stop for the checks to run on what there is.
    fn checkpoint_due(&self) -> bool {
        !self.dry_run && self.applied.len() > self.good && self.since_check.elapsed() >= self.checkpoint
    }

    fn set_good(&mut self, n: usize) -> Result<()> {
        self.good = n;
        if let Some(j) = &mut self.journal {
            j.good(n)?;
        }
        Ok(())
    }

    /// Proposes and applies rewrites until none improves the graph (`true`)
    /// or a checkpoint is due (`false`).
    fn plan(&mut self) -> Result<bool> {
        loop {
            if self.checkpoint_due() {
                return Ok(false);
            }
            let a = self.analyze()?;
            let mut state = State::of(&a);
            let ctx = Ctx { graph: &a.graph, violations: &a.violations, targets: targets(&a) };
            let mut candidates = vec![];
            for (name, propose) in STRATEGIES {
                if self.only.is_empty() || self.only.iter().any(|o| o == name) {
                    candidates.extend(propose(&ctx));
                }
            }
            drop(a);
            let mut touched: HashSet<PathBuf> = HashSet::new();
            let mut progress = false;
            for c in candidates {
                // A candidate was computed from the files as they were when
                // the round began; one that shares a file with a change made
                // since waits for the next round.
                if self.rejected.contains(&c.key) || c.writes.iter().any(|(p, _)| touched.contains(p)) {
                    continue;
                }
                if self.checkpoint_due() {
                    return Ok(false);
                }
                let previous: Vec<(PathBuf, Option<String>)> =
                    c.writes.iter().map(|(p, _)| (p.clone(), std::fs::read_to_string(p).ok())).collect();
                for (p, old) in &previous {
                    self.attempted.entry(p.clone()).or_insert_with(|| old.clone());
                }
                if self.journal.is_some() {
                    let files: Vec<(String, Option<&str>)> = c.writes.iter().map(|(p, s)| (self.rel(p), s.as_deref())).collect();
                    let root = self.root.clone();
                    if let Some(j) = &mut self.journal {
                        j.trying(&files, |p| std::fs::read_to_string(root.join(p)).ok())?;
                    }
                }
                self.put(&c.writes)?;
                let next = State::of(&self.analyze()?);
                let written: BTreeSet<String> = c.writes.iter().map(|(p, _)| self.rel(p)).collect();
                if next.improves_on(&state, &written) {
                    for (p, old) in &previous {
                        self.original.entry(p.clone()).or_insert_with(|| old.clone());
                        touched.insert(p.clone());
                    }
                    if self.journal.is_some() {
                        let r = journal::Rewrite {
                            kind: c.kind.to_string(),
                            key: c.key.clone(),
                            summary: c.summary.clone(),
                            writes: c.writes.iter().map(|(p, s)| (self.rel(p), s.clone())).collect(),
                        };
                        if let Some(j) = &mut self.journal {
                            j.applied(r)?;
                        }
                    }
                    self.applied.push(Applied { candidate: c, previous });
                    state = next;
                    progress = true;
                } else {
                    self.put(&previous)?;
                    // A rewrite that leaves the graph exactly as it was is no
                    // longer needed (an earlier one already took its import
                    // out of the cycle): not worth a line in the report.
                    let worth = next.metrics != state.metrics || next.keys != state.keys;
                    self.reject(&c, worth.then(|| "the dependency graph didn't improve".to_string()))?;
                }
            }
            if !progress {
                return Ok(true);
            }
        }
    }

    /// Undoes applied changes from the newest back to (not including) `keep`.
    fn rewind(&mut self, keep: usize) -> Result<Vec<Applied>> {
        let undone: Vec<Applied> = self.applied.drain(keep..).collect();
        for a in undone.iter().rev() {
            let previous = a.previous.clone();
            self.put(&previous)?;
        }
        Ok(undone)
    }

    fn replay(&mut self, changes: Vec<Applied>) -> Result<()> {
        for a in changes {
            let writes = a.candidate.writes.clone();
            self.put(&writes)?;
            self.applied.push(a);
        }
        Ok(())
    }

    /// Runs the checks on the tree as it is: the first failure, if any.
    fn failing(&self, checks: &mut [Check]) -> Result<Option<(&'static str, String)>> {
        for c in checks.iter_mut() {
            let out = c.run(&self.root)?;
            if !out.ok {
                return Ok(Some((c.name, out.tail)));
            }
        }
        Ok(None)
    }

    /// Makes the applied changes pass the checks, dropping those that don't.
    fn verify(&mut self, checks: &mut [Check]) -> Result<()> {
        loop {
            if self.bad.is_none() {
                let exhausted = self.plan()?;
                if self.applied.len() == self.good && !(exhausted && self.unconfirmed && self.good > 0) {
                    if exhausted {
                        return Ok(());
                    }
                    continue;
                }
                let failed = self.failing(checks)?;
                self.since_check = std::time::Instant::now();
                let resumed_unchecked = std::mem::take(&mut self.unconfirmed);
                if failed.is_some() && resumed_unchecked && self.good > 0 {
                    // What passed before the interruption no longer does.
                    self.set_good(0)?;
                }
                match failed {
                    None => {
                        self.set_good(self.applied.len())?;
                        if exhausted {
                            // Verified, and plan() had nothing more to offer.
                            return Ok(());
                        }
                        continue;
                    }
                    Some((name, tail)) => {
                        if let Some(j) = &mut self.journal {
                            j.bad(self.applied.len(), name, &tail)?;
                        }
                        self.bad = Some((self.applied.len(), name, tail));
                    }
                }
            }
            // Find the longest prefix of the unverified changes that passes:
            // the first `good` pass, the first `bad` don't.
            let resumed_unchecked = std::mem::take(&mut self.unconfirmed);
            let mut base = self.good;
            let mut rest = self.rewind(base)?;
            if resumed_unchecked && base > 0 && self.failing(checks)?.is_some() {
                // What passed before the interruption no longer does:
                // search all of it.
                let mut all = self.rewind(0)?;
                all.append(&mut rest);
                rest = all;
                base = 0;
                self.set_good(0)?;
            }
            while let Some((bad, _, _)) = &self.bad
                && bad - self.good > 1
            {
                let mid = (self.good + bad) / 2;
                self.rewind(self.good)?;
                self.replay(rest[self.good - base..mid - base].to_vec())?;
                match self.failing(checks)? {
                    Some((name, tail)) => {
                        if let Some(j) = &mut self.journal {
                            j.bad(mid, name, &tail)?;
                        }
                        self.bad = Some((mid, name, tail));
                    }
                    None => self.set_good(mid)?,
                }
            }
            // Keep those that pass; the next one is the culprit.
            self.rewind(self.good)?;
            let culprit = rest[self.good - base].candidate.clone();
            let (_, name, tail) = self.bad.take().expect("a failing prefix");
            if let Some(j) = &mut self.journal {
                j.truncated(self.good)?;
            }
            let brief: String = tail.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            self.reject(&culprit, Some(format!("{name} failed:\n{brief}")))?;
            self.since_check = std::time::Instant::now();
            // What came after the culprit was planned on top of it: plan again.
        }
    }

    /// Puts every file `fix` wrote back as it was; the journal goes only
    /// when that worked.
    fn restore(&mut self) -> Result<()> {
        self.applied.clear();
        let originals: Vec<(PathBuf, Option<String>)> = self.attempted.iter().map(|(p, c)| (p.clone(), c.clone())).collect();
        self.put(&originals)?;
        if let Some(j) = self.journal.take() {
            j.finish();
        }
        Ok(())
    }

    fn diff(&self) -> String {
        let mut out = String::new();
        let mut paths: Vec<&PathBuf> = self.original.keys().collect();
        paths.sort();
        for p in paths {
            let old = self.original[p].clone().unwrap_or_default();
            let new = std::fs::read_to_string(p).unwrap_or_default();
            if old == new {
                continue;
            }
            let rel = self.rel(p);
            let (a, b) = (
                if self.original[p].is_some() { format!("a/{rel}") } else { "/dev/null".into() },
                if p.is_file() { format!("b/{rel}") } else { "/dev/null".into() },
            );
            let d = similar::TextDiff::from_lines(&old, &new);
            out.push_str(&d.unified_diff().context_radius(3).header(&a, &b).to_string());
        }
        out
    }
}

/// The files an interrupted run touched, as they were before it, after
/// making sure that putting them back overwrites nothing but what `fix`
/// itself wrote, and clearing away what it left half-written.
fn originals(root: &Path, l: &journal::Loaded, at: &Path) -> Result<Vec<(PathBuf, Option<String>)>> {
    let paths = l.originals.iter().map(|(p, _)| p).chain(l.applied.iter().flat_map(|r| r.writes.iter().map(|(p, _)| p)));
    if let Some(p) = paths.into_iter().find(|p| !journal::inside(p)) {
        bail!("{} names a file outside the project ({p}); delete it and run `detangle fix` again", at.display());
    }
    for (p, _) in &l.originals {
        let now = journal::hash(std::fs::read_to_string(root.join(p)).ok().as_deref());
        if !l.written.get(p).is_some_and(|known| known.contains(&now)) {
            bail!(
                "{p} changed since `detangle fix` was interrupted, so it can't continue without overwriting that edit.\n\
                 Put the file back (or delete {} to keep the tree as it is), then run `detangle fix` again",
                at.display()
            );
        }
    }
    // A run killed in the middle of a write leaves the file it was writing
    // beside the one it was to replace (`write`): no part of the project.
    for p in l.written.keys().filter(|p| journal::inside(p)) {
        let path = root.join(p);
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else { continue };
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let theirs = e.file_name();
            let left = theirs.to_str().and_then(|n| n.strip_prefix(name)).and_then(|n| n.strip_prefix('.')).and_then(|n| n.strip_suffix(TMP));
            if left.is_some_and(|id| id.split_once('-').is_some_and(|(pid, n)| [pid, n].iter().all(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())))) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    Ok(l.originals.iter().map(|(p, c)| (root.join(p), c.clone())).collect())
}

const AGAIN: &str = "run `detangle fix --restart` to put the files back as they were and start over";

/// Puts back what an interrupted run left and loads its progress into
/// `fixer`: its changes are made again, each one judged by the graph as it
/// is now.
fn resume(fixer: &mut Fixer, l: journal::Loaded, at: &Path) -> Result<State> {
    let root = fixer.root.clone();
    let originals = originals(&root, &l, at)?;
    fixer.put(&originals)?;
    fixer.attempted = originals.iter().cloned().collect();
    fixer.original = originals.into_iter().collect();
    fixer.unconfirmed = true;
    let before = State::of(&fixer.analyze()?);
    let mut state = before.clone();
    for r in l.applied {
        let kind = static_kind(&r.kind).with_context(|| format!("the interrupted run used a rewrite this version doesn't have ({}); {AGAIN}", r.kind))?;
        let writes: Vec<(PathBuf, Option<String>)> = r.writes.into_iter().map(|(p, c)| (root.join(p), c)).collect();
        let previous: Vec<(PathBuf, Option<String>)> = writes.iter().map(|(p, _)| (p.clone(), std::fs::read_to_string(p).ok())).collect();
        fixer.put(&writes)?;
        let candidate = Candidate { kind, key: r.key, summary: r.summary, writes };
        // The rules, or code the run didn't touch, may have changed since:
        // a change is kept on the same terms as a new one. One that no
        // longer passes goes, and so does what was planned on top of it.
        let next = State::of(&fixer.analyze()?);
        let written: BTreeSet<String> = candidate.writes.iter().map(|(p, _)| fixer.rel(p)).collect();
        if !next.improves_on(&state, &written) {
            fixer.put(&previous)?;
            fixer.stale = Some(candidate);
            break;
        }
        state = next;
        fixer.applied.push(Applied { candidate, previous });
    }
    for (key, shown) in l.rejected {
        fixer.rejected.insert(key);
        if let Some(s) = shown
            && let Some(kind) = static_kind(&s.kind)
        {
            fixer.changes.push(Change { kind, summary: s.summary, files: s.files, status: "rejected", reason: Some(s.reason) });
        }
    }
    fixer.good = l.good.min(fixer.applied.len());
    fixer.bad = l.bad.filter(|b| b.0 <= fixer.applied.len() && b.0 > fixer.good).map(|(n, check, tail)| (n, if check == "typecheck" { "typecheck" } else { "test" }, tail));
    Ok(before)
}

fn fixer(project: Project, opts: &Options) -> Fixer {
    let checkpoint = std::env::var("DETANGLE_FIX_CHECKPOINT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
    Fixer {
        root: project.root().to_path_buf(),
        project,
        original: HashMap::new(),
        applied: vec![],
        rejected: HashSet::new(),
        changes: vec![],
        only: opts.only.clone(),
        attempted: HashMap::new(),
        dry_run: opts.dry_run,
        unconfirmed: false,
        stale: None,
        journal: None,
        good: 0,
        bad: None,
        since_check: std::time::Instant::now(),
        checkpoint: std::time::Duration::from_secs(checkpoint),
    }
}

const INTERRUPTED: &str =
    "a `detangle fix` on this project was interrupted; run `detangle fix` to continue it, or `detangle fix --restart` to put the files back and start over";

pub fn run(opts: &Options) -> Result<Report> {
    for o in &opts.only {
        if !STRATEGIES.iter().any(|(n, _)| n == o) {
            let names: Vec<&str> = STRATEGIES.iter().map(|(n, _)| *n).collect();
            bail!("--only {o}: no such rewrite (one of: {})", names.join(", "));
        }
    }
    if opts.dry_run {
        return dry_run(opts);
    }
    let project = Project::open(&opts.path, opts.config.as_deref(), opts.mode.as_deref(), &opts.cache)?;
    let root = project.root().to_path_buf();
    let mut fixer = fixer(project, opts);
    let place = journal::location(&root);
    let at = place.path.clone();
    // One run a project at a time, from before the journal is read until
    // this one is done: two would take each other's journal and files.
    let _lock = journal::lock(&place)?;
    let mut left = journal::load(&at)?;
    // What a dry run of an earlier version left is only ever put back.
    let left_by_dry_run = left.as_ref().is_some_and(|l| l.header.as_ref().is_some_and(|h| h.dry_run));
    if (opts.restart || left_by_dry_run)
        && let Some(l) = left.take()
    {
        // Before the check commands are looked for: putting files back
        // needs none.
        let originals = originals(&root, &l, &at)?;
        fixer.put(&originals)?;
        let _ = std::fs::remove_file(&at);
    }
    let mut checks: Vec<Check> = vec![];
    checks.extend(verify::resolve("typecheck", &opts.typecheck, &root)?);
    checks.extend(verify::resolve("test", &opts.test, &root)?);
    let header = journal::Header { version: 1, dry_run: false, only: opts.only.clone(), checks: checks.iter().map(|c| c.command.clone()).collect() };
    // The checks run on the untouched tree in every run, a continued one
    // too: what they read may have changed since.
    let mut resumed = None;
    let before = match left {
        Some(l) => {
            if l.header.as_ref() != Some(&header) {
                bail!("an interrupted `detangle fix` ran with other rewrites or check commands; run it the same way to continue, or {AGAIN}");
            }
            resumed = Some(journal::Loaded { originals: l.originals.clone(), ..Default::default() });
            let before = resume(&mut fixer, l, &at)?;
            eprintln!(
                "continuing an interrupted fix: {} change(s) so far, {} of them checked (--restart starts over)",
                fixer.applied.len(),
                fixer.good
            );
            fixer.since_check = std::time::Instant::now();
            before
        }
        None => State::of(&fixer.analyze()?),
    };
    finish(fixer, before, checks, header, at, resumed)
}

/// Plans in a copy of the project (`mirror`) and reports what a run would
/// try: the project's own files are only read.
fn dry_run(opts: &Options) -> Result<Report> {
    let dir = dunce::canonicalize(&opts.path).with_context(|| format!("{} not found", opts.path.display()))?;
    if !dir.is_dir() {
        bail!("{} is not a directory", opts.path.display());
    }
    let root = crate::config::find_root(&dir);
    let place = journal::location(&root);
    // Not while a run is changing the files, nor on what one left half-done.
    let _lock = journal::lock(&place)?;
    if let Some(l) = journal::load(&place.path)? {
        if !opts.restart {
            bail!("{INTERRUPTED}");
        }
        // `--restart` is the one thing that writes: what the interrupted run changed goes back.
        for (p, c) in originals(&root, &l, &place.path)? {
            write(&p, c.as_deref())?;
        }
        let _ = std::fs::remove_file(&place.path);
    }
    let scratch = match journal::cache_dir() {
        Some(dir) => {
            journal::trusted_dir(&dir)?;
            mirror::sweep(&dir);
            dir
        }
        // Shared with other programs: nothing there is cleared away.
        None => std::env::temp_dir(),
    };
    let mirror = mirror::Mirror::of(&root, &scratch)?;
    let planned = (|| {
        let config = match &opts.config {
            Some(c) => Some(mirror.map(&std::path::absolute(c)?)),
            None => None,
        };
        // A parse cache kept in the project is the copy's to write,
        // whether the command line named it (from where the command ran)
        // or the configuration did.
        let mut cache = opts.cache.clone();
        if let Some(Some(d)) = &mut cache.cache {
            *d = std::path::absolute(&*d)?;
        }
        cache.moved = Some(mirror.moved());
        let project = Project::open(&mirror.map(&dir), config.as_deref(), opts.mode.as_deref(), &cache)?;
        let mut fixer = fixer(project, opts);
        let before = State::of(&fixer.analyze()?);
        fixer.plan()?;
        let after = State::of(&fixer.analyze()?);
        let kept: Vec<Candidate> = fixer.applied.iter().map(|a| a.candidate.clone()).collect();
        for c in &kept {
            fixer.record(c, "proposed", None);
        }
        Ok(report(&root, true, &before, &after, vec![], fixer.changes.clone(), fixer.diff()))
    })();
    // A message names the project's files, not their copies.
    planned.map_err(|e: anyhow::Error| anyhow::anyhow!("{}", mirror.unmap(&format!("{e:#}"))))
}

fn finish(
    mut fixer: Fixer,
    before: State,
    mut checks: Vec<Check>,
    header: journal::Header,
    at: PathBuf,
    resumed: Option<journal::Loaded>,
) -> Result<Report> {
    let root = fixer.root.clone();
    fixer.journal = Some(journal::Journal::open(&at, &header, resumed.as_ref())?);
    if let Some(c) = fixer.stale.take() {
        if let Some(j) = &mut fixer.journal {
            j.truncated(fixer.applied.len())?;
        }
        fixer.reject(&c, Some("the dependency graph no longer improves: the rules or the code changed since the run was interrupted".to_string()))?;
    }
    if let Err(e) = settle(&mut fixer, &mut checks) {
        // Leave the tree as it was rather than half-changed or half-checked.
        // If it can't be put back, the journal stays and says how.
        if let Err(r) = fixer.restore() {
            eprintln!("detangle: couldn't put the files back ({r:#}); `detangle fix --restart` tries again");
        }
        return Err(e);
    }
    let kept: Vec<Candidate> = fixer.applied.iter().map(|a| a.candidate.clone()).collect();
    for c in &kept {
        fixer.record(c, "kept", None);
    }
    let after = State::of(&fixer.analyze()?);
    let diff = fixer.diff();
    if let Some(j) = fixer.journal.take() {
        j.finish();
    }
    Ok(report(&root, false, &before, &after, checks, fixer.changes, diff))
}

/// Plans the changes and has the checks judge them. On an error the caller
/// puts the tree back.
fn settle(fixer: &mut Fixer, checks: &mut [Check]) -> Result<()> {
    if fixer.bad.is_none() {
        fixer.plan()?;
    }
    if fixer.applied.is_empty() {
        return Ok(());
    }
    // The checks have to pass on the code as it was, or they can't judge a change.
    let planned = fixer.rewind(0)?;
    let root = fixer.root.clone();
    for c in checks.iter_mut() {
        let out = c.run(&root)?;
        c.baseline_ms = out.ms;
        if !out.ok {
            bail!(
                "`{}` fails before any change, so it can't judge a fix:\n{}\n\nFix it first, or pass a --{} command that passes",
                c.command,
                out.tail,
                c.name
            );
        }
    }
    if let Some(j) = &mut fixer.journal {
        j.baseline(checks.iter().map(|c| c.baseline_ms).collect())?;
    }
    fixer.replay(planned)?;
    fixer.verify(checks)
}

fn report(root: &Path, dry_run: bool, before: &State, after: &State, checks: Vec<Check>, changes: Vec<Change>, diff: String) -> Report {
    let still: BTreeSet<&String> = after.groups.iter().flatten().collect();
    Report {
        root: root.to_string_lossy().into_owned(),
        dry_run,
        before: before.metrics.clone(),
        after: after.metrics.clone(),
        cycle_groups_removed: before.groups.iter().filter(|g| g.iter().all(|m| !still.contains(m))).count(),
        checks,
        changes,
        diff,
    }
}

/// The human-readable summary.
pub fn text(r: &Report) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let by_status = |st: &str| r.changes.iter().filter(|c| c.status == st).count();
    let (kept, proposed, rejected) = (by_status("kept"), by_status("proposed"), by_status("rejected"));
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for c in r.changes.iter().filter(|c| c.status != "rejected") {
        *kinds.entry(c.kind).or_default() += 1;
    }
    for c in &r.changes {
        let mark = match c.status {
            "rejected" => "✗",
            "proposed" => "•",
            _ => "✓",
        };
        let _ = writeln!(s, "{mark} {} [{}]", c.summary, c.kind);
        if let Some(reason) = &c.reason {
            for l in reason.lines() {
                let _ = writeln!(s, "    {l}");
            }
        }
    }
    if !r.changes.is_empty() {
        s.push('\n');
    }
    let (b, a) = (&r.before, &r.after);
    let _ = writeln!(
        s,
        "cycles: {} group(s), {} module(s), {} import(s)  →  {} group(s), {} module(s), {} import(s)",
        b.cycle_groups, b.modules_in_cycles, b.circular_edges, a.cycle_groups, a.modules_in_cycles, a.circular_edges
    );
    let _ = writeln!(s, "violations between local modules: {}  →  {}", b.violations, a.violations);
    if r.dry_run {
        let _ = writeln!(s, "{proposed} change(s) proposed, none written (dry run: the project's checks didn't run)");
    } else {
        let _ = writeln!(s, "{kept} change(s) kept, {rejected} rejected");
        for c in &r.checks {
            if c.runs == 0 {
                let _ = writeln!(s, "  {}: `{}` didn't run (nothing to check)", c.name, c.command);
            } else {
                let _ = writeln!(s, "  {}: `{}` passed ({} run(s))", c.name, c.command, c.runs);
            }
        }
        if r.checks.is_empty() && kept > 0 {
            let _ = writeln!(s, "  no type-check or test command ran: only the dependency rules vouch for these changes");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_write_replaces_the_file_and_touches_no_other() {
        let dir = std::env::temp_dir().join(format!("detangle-fix-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.ts");
        // A file that happens to have the name a write would try first.
        let taken = dir.join(format!("a.ts.{}-0.detangle-tmp", std::process::id()));
        std::fs::write(&file, "old").unwrap();
        std::fs::write(&taken, "mine").unwrap();
        super::write(&file, Some("new")).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "mine");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "nothing left behind");
        super::write(&file, None).unwrap();
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
