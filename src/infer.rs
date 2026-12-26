//! `detangle init --infer`: starter rules from the layers the code already
//! follows.
//!
//! The units are sibling folders: the children of one directory (`src/*`,
//! `packages/*`, `src/features/*`). For each directory, the imports between
//! its children say one of two things:
//!
//! * **peers**: the children (almost) never import each other, although
//!   they do import other code — feature folders, apps, plugins;
//! * **layers**: the children import each other in one direction. Folders
//!   that import each other both ways are one unit (a cycle), and a folder
//!   is placed below another only when the other reaches it through imports
//!   that exist today, so no order is invented between unrelated folders.
//!
//! Only resolved imports between local files count. An import that can't be
//! resolved has no target folder, so it neither supports nor breaks a rule.
//! Every rule is an ordinary `[[forbidden]]` rule, and the result is checked
//! against the graph before it is returned: a rule the project breaks in
//! under 2% of the imports it is about keeps those imports in a baseline,
//! and a rule it breaks more often is dropped.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};

use crate::config::{self, Config};
use crate::graph::{Graph, ModuleKind};
use crate::rules::{self, BaselineEntry};

/// Every inferred rule's name starts with this.
pub const PREFIX: &str = "inferred-";
pub const BASELINE_FILE: &str = ".detangle-baseline.json";

/// Fewest folders that make a set of peers.
const MIN_PEERS: usize = 3;
/// Fewest imports leaving a set of peers for "they don't import each other"
/// to mean something.
const MIN_PEER_IMPORTS: u32 = 30;
/// Fewest imports going down across a layer boundary.
const MIN_LAYER_IMPORTS: u32 = 20;
/// Most directories to write rules for, and most layer boundaries in one.
const MAX_DIRS: usize = 6;
const MAX_BOUNDARIES: usize = 3;
/// Largest directory looked at (children).
const MAX_CHILDREN: usize = 1500;
/// Most folder names spelled out in a comment.
const MAX_NAMES: usize = 8;
/// Most directories listed as not decided.
const MAX_NOTES: usize = 6;

pub struct Inferred {
    /// The detangle.toml.
    pub text: String,
    /// Existing violations of the inferred rules.
    pub baseline: Vec<BaselineEntry>,
    /// (name, comment) of each inferred rule.
    pub rules: Vec<(String, String)>,
}

struct Rule {
    name: String,
    comment: String,
    from: String,
    to: String,
    /// The imports the rule is about: its existing violations are tolerated
    /// below 2% of these.
    about: u32,
}

/// What was found in one directory.
struct Dir {
    parent: String,
    /// Imports behind the finding, to rank directories.
    weight: u32,
    lines: Vec<String>,
    rules: Vec<Rule>,
}

#[derive(Default)]
struct Siblings {
    children: BTreeSet<String>,
    /// Imports between two children: (from, to) → file-to-file imports.
    between: BTreeMap<(String, String), u32>,
}

fn under_2_percent(part: u32, whole: u32) -> bool {
    u64::from(part) * 50 < u64::from(whole)
}

fn lit(s: &str) -> String {
    if s.contains('\'') || s.chars().any(char::is_control) { toml::Value::String(s.to_string()).to_string() } else { format!("'{s}'") }
}

fn quoted(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// `^src/(?:a|b)/` for the children `a` and `b` of `src`.
fn any_of(parent: &str, names: &[&str]) -> String {
    let prefix = if parent.is_empty() { String::new() } else { format!("{}/", fancy_regex::escape(parent)) };
    let names: Vec<String> = names.iter().map(|n| fancy_regex::escape(n).into_owned()).collect();
    match names.as_slice() {
        [one] => format!("^{prefix}{one}/"),
        _ => format!("^{prefix}(?:{})/", names.join("|")),
    }
}

fn list(names: &[&str]) -> String {
    if names.len() <= MAX_NAMES {
        names.join(", ")
    } else {
        format!("{} and {} more", names[..MAX_NAMES - 2].join(", "), names.len() - (MAX_NAMES - 2))
    }
}

fn show(parent: &str) -> String {
    if parent.is_empty() { "the project root".to_string() } else { format!("{parent}/") }
}

fn slug(parent: &str) -> String {
    if parent.is_empty() {
        return "root".to_string();
    }
    let s: String = parent.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    s.trim_matches('-').to_string()
}

/// Reads the sibling sets off the module graph. Also returns, per folder,
/// the imports leaving its subtree for another local file, and the number
/// of imports counted, of unresolved imports of the project's own packages
/// among them, and of unresolved imports left out.
///
/// An unresolved import of one of the project's own packages (`packages`:
/// name and folder) counts as an import of that folder: in a fresh clone
/// those are unresolved only because the package isn't built, and leaving
/// them out would make packages that depend on each other look like peers.
fn siblings(g: &Graph, packages: &[(String, String)]) -> (BTreeMap<String, Siblings>, BTreeMap<String, u32>, [u32; 3]) {
    let mut sets: BTreeMap<String, Siblings> = BTreeMap::new();
    let mut leaving: BTreeMap<String, u32> = BTreeMap::new();
    for m in g.modules.iter().filter(|m| m.kind == ModuleKind::Local && m.scanned) {
        let mut at = 0;
        while let Some(i) = m.id[at..].find('/') {
            let (parent, name) = (&m.id[..at.saturating_sub(1)], &m.id[at..at + i]);
            sets.entry(parent.to_string()).or_default().children.insert(name.to_string());
            at += i + 1;
        }
    }
    let (mut local, mut own, mut unresolved) = (0, 0, 0);
    for e in &g.edges {
        let (a, b) = (&g.modules[e.from], &g.modules[e.to]);
        if a.kind != ModuleKind::Local || e.from == e.to {
            continue;
        }
        let da: Vec<&str> = a.id.split('/').collect();
        // The last segment is the file.
        let da = &da[..da.len() - 1];
        let db: Vec<&str> = match b.kind {
            ModuleKind::Local => {
                let db: Vec<&str> = b.id.split('/').collect();
                db[..db.len() - 1].to_vec()
            }
            ModuleKind::Unresolved => {
                let package = packages.iter().find(|(name, _)| b.id.strip_prefix(name.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')));
                match package {
                    Some((_, folder)) => {
                        own += 1;
                        folder.split('/').collect()
                    }
                    None => {
                        unresolved += 1;
                        continue;
                    }
                }
            }
            _ => continue,
        };
        local += 1;
        let common = da.iter().zip(&db).take_while(|(x, y)| x == y).count();
        if da.len() > common && db.len() > common {
            let set = sets.entry(da[..common].join("/")).or_default();
            *set.between.entry((da[common].to_string(), db[common].to_string())).or_default() += 1;
        }
        for depth in common..da.len() {
            *leaving.entry(da[..=depth].join("/")).or_default() += 1;
        }
    }
    (sets, leaving, [local, own, unresolved])
}

/// Looks at one directory's children. Returns rules, or a note about why
/// there are none, or nothing when there is nothing to say.
fn look(parent: &str, set: &Siblings, leaving: &BTreeMap<String, u32>) -> Option<Result<Dir, String>> {
    let kids: Vec<&str> = set.children.iter().map(String::as_str).collect();
    let n = kids.len();
    if !(2..=MAX_CHILDREN).contains(&n) {
        return None;
    }
    let index: BTreeMap<&str, usize> = kids.iter().enumerate().map(|(i, k)| (*k, i)).collect();
    let path = |k: &str| if parent.is_empty() { k.to_string() } else { format!("{parent}/{k}") };
    let out: Vec<u32> = kids.iter().map(|k| leaving.get(&path(k)).copied().unwrap_or(0)).collect();
    let mut w: BTreeMap<(usize, usize), u32> = BTreeMap::new();
    for ((a, b), c) in &set.between {
        // An imported folder with no source files of its own (assets) isn't a child.
        if let (Some(&a), Some(&b)) = (index.get(a.as_str()), index.get(b.as_str())) {
            w.insert((a, b), *c);
        }
    }
    let w = &w;
    let cross: u32 = w.values().sum();
    let outward: u32 = out.iter().sum();
    let here = show(parent);
    let prefix = if parent.is_empty() { String::new() } else { format!("{}/", fancy_regex::escape(parent)) };

    // Peers: all the children, when they (almost) never import each other.
    if n >= MIN_PEERS && under_2_percent(cross, outward) {
        if outward < MIN_PEER_IMPORTS {
            return (cross == 0 && outward > 0).then(|| {
                Err(format!("{here}: no imports between its {n} folders, but only {} them: too few to call it a rule", if outward == 1 { "1 import leaves".to_string() } else { format!("{outward} imports leave") }))
            });
        }
        let comment = format!("Folders in {here} don't import each other: {cross} of the {outward} imports that leave one go to another.");
        return Some(Ok(Dir {
            parent: parent.to_string(),
            weight: outward,
            lines: vec![format!("{here}: {n} folders that don't import each other ({cross} of {outward} imports that leave one).")],
            rules: vec![Rule {
                name: format!("{PREFIX}peers-{}", slug(parent)),
                comment,
                from: format!("{{ path = {} }}", lit(&format!("^{prefix}([^/]+)/"))),
                to: format!("{{ path = {}, path_not = {} }}", lit(&format!("^{prefix}[^/]+/")), lit(&format!("^{prefix}$1/"))),
                about: outward,
            }],
        }));
    }
    if cross < MIN_LAYER_IMPORTS {
        return None;
    }

    // Layers. A direction that under 2% of a pair's imports take is an
    // existing violation of the other direction, not a cycle.
    let mut against: BTreeMap<(usize, usize), u32> = BTreeMap::new();
    for (&(a, b), &c) in w {
        if let Some(&back) = w.get(&(b, a))
            && under_2_percent(c, c + back)
        {
            against.insert((a, b), c);
        }
    }
    let mut next = vec![vec![]; n];
    for &(a, b) in w.keys().filter(|k| !against.contains_key(k)) {
        next[a].push(b);
    }
    // reach[a][b]: a imports b, directly or not.
    let reach: Vec<Vec<bool>> = (0..n)
        .map(|a| {
            let mut seen = vec![false; n];
            let mut stack = next[a].clone();
            while let Some(x) = stack.pop() {
                if !std::mem::replace(&mut seen[x], true) {
                    stack.extend(&next[x]);
                }
            }
            seen
        })
        .collect();
    // Folders that reach each other are one unit, named by its first member.
    let unit: Vec<usize> = (0..n).map(|a| (0..=a).find(|&b| b == a || (reach[a][b] && reach[b][a])).unwrap_or(a)).collect();
    let units: Vec<usize> = (0..n).filter(|&a| unit[a] == a).collect();
    let unit = &unit;
    let members = move |u: usize| (0..n).filter(move |&a| unit[a] == u);
    let cycles: Vec<Vec<&str>> = units.iter().map(|&u| members(u).map(|a| kids[a]).collect::<Vec<_>>()).filter(|m| m.len() > 1).collect();
    // lo: the longest chain of imports below a unit; top: the longest above it.
    let below = |u: usize| units.iter().filter(|&&v| v != u && reach[u][v]).count();
    let mut order = units.clone();
    order.sort_by_cached_key(|&u| (below(u), u));
    let mut lo = vec![0usize; n];
    for &u in &order {
        lo[u] = units.iter().filter(|&&v| v != u && reach[u][v]).map(|&v| lo[v] + 1).max().unwrap_or(0);
    }
    let mut top = vec![0usize; n];
    for &u in order.iter().rev() {
        top[u] = units.iter().filter(|&&v| v != u && reach[v][u]).map(|&v| top[v] + 1).max().unwrap_or(0);
    }
    let depth = units.iter().map(|&u| lo[u]).max().unwrap_or(0);
    if depth == 0 {
        return (!cycles.is_empty()).then(|| {
            Err(format!("{here}: {} import each other in a cycle, so there is no order to keep", list(&cycles[0])))
        });
    }
    let hi = |u: usize| depth - top[u];
    let connected = |u: usize| lo[u] > 0 || top[u] > 0;

    let mut lines = vec![format!("{here}: layers, lowest first; a folder imports only from the layers listed before its own.")];
    for level in 0..=depth {
        let names: Vec<&str> = units.iter().filter(|&&u| connected(u) && lo[u] == level).flat_map(|&u| members(u)).map(|a| kids[a]).collect();
        if !names.is_empty() {
            lines.push(format!("  {}. {}", level + 1, list(&names)));
        }
    }
    for c in &cycles {
        lines.push(format!("  one unit, because they import each other: {}", list(c)));
    }
    let apart: Vec<&str> = units.iter().filter(|&&u| !connected(u)).map(|&u| kids[u]).collect();
    if !apart.is_empty() {
        lines.push(format!("  not placed (no imports to or from the others): {}", list(&apart)));
    }

    // A boundary after `level`: units that can only be at or below it must
    // not import units that can only be above it. Units that could be on
    // either side are left out, and so are those no import chain ties to
    // the other side.
    struct Boundary {
        lower: Vec<usize>,
        upper: Vec<usize>,
        down: u32,
        up: u32,
    }
    let mut boundaries: Vec<Boundary> = vec![];
    for level in 0..depth {
        let lower: Vec<usize> = units.iter().copied().filter(|&u| connected(u) && hi(u) <= level).collect();
        let upper: Vec<usize> = units.iter().copied().filter(|&u| lo[u] > level).collect();
        let lower: Vec<usize> = lower.into_iter().filter(|&a| upper.iter().any(|&b| reach[b][a])).collect();
        let upper: Vec<usize> = upper.into_iter().filter(|&b| lower.iter().any(|&a| reach[b][a])).collect();
        let expand = |us: &[usize]| us.iter().flat_map(|&u| members(u)).collect::<Vec<usize>>();
        let (lower, upper) = (expand(&lower), expand(&upper));
        let sum = |from: &[usize], to: &[usize]| -> u32 { from.iter().flat_map(|&a| to.iter().filter_map(move |&b| w.get(&(a, b)))).sum() };
        let (down, up) = (sum(&upper, &lower), sum(&lower, &upper));
        if down >= MIN_LAYER_IMPORTS && !boundaries.iter().any(|b| b.lower == lower && b.upper == upper) {
            boundaries.push(Boundary { lower, upper, down, up });
        }
    }
    if boundaries.len() > MAX_BOUNDARIES {
        let total = boundaries.len();
        let keep: BTreeSet<usize> = (1..=MAX_BOUNDARIES).map(|k| k * total / (MAX_BOUNDARIES + 1)).collect();
        lines.push(format!("  {} of the {total} boundaries between layers are written as rules, to keep this short.", keep.len()));
        boundaries = boundaries.into_iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|(_, b)| b).collect();
    }
    let mut found: Vec<Rule> = vec![];
    for (i, b) in boundaries.iter().enumerate() {
        let (lower, upper): (Vec<&str>, Vec<&str>) = (b.lower.iter().map(|&a| kids[a]).collect(), b.upper.iter().map(|&a| kids[a]).collect());
        found.push(Rule {
            name: format!("{PREFIX}layers-{}-{}", slug(parent), i + 1),
            comment: format!(
                "In {here}, the lower layer ({}) doesn't import the upper one ({}): {} of the {} imports between them go upward.",
                list(&lower),
                list(&upper),
                b.up,
                b.up + b.down
            ),
            from: format!("{{ path = {} }}", lit(&any_of(parent, &lower))),
            to: format!("{{ path = {} }}", lit(&any_of(parent, &upper))),
            about: b.up + b.down,
        });
    }

    // Peers inside a layer: the largest level whose folders have enough
    // imports leaving them, none of which go to each other.
    let peers = (0..=depth)
        .map(|level| units.iter().copied().filter(|&u| connected(u) && lo[u] == level && members(u).count() == 1).collect::<Vec<usize>>())
        .filter(|s| s.len() >= MIN_PEERS)
        .map(|s| (s.iter().map(|&a| out[a]).sum::<u32>(), s))
        .filter(|(leave, _)| *leave >= MIN_PEER_IMPORTS)
        .max_by_key(|(leave, s)| (s.len(), *leave));
    if let Some((leave, s)) = peers {
        let names: Vec<&str> = s.iter().map(|&a| kids[a]).collect();
        let others: Vec<&str> = (0..n).filter(|a| !s.contains(a)).map(|a| kids[a]).collect();
        let among: u32 = s.iter().flat_map(|&a| s.iter().filter_map(move |&b| w.get(&(a, b)))).sum();
        let (from, to, who) = if others.len() < names.len() {
            // Written so that a new folder is a peer too.
            let rest = any_of(parent, &others);
            (
                format!("{{ path = {}, path_not = {} }}", lit(&format!("^{prefix}([^/]+)/")), lit(&rest)),
                format!("{{ path = {}, path_not = [{}, {}] }}", lit(&format!("^{prefix}[^/]+/")), lit(&format!("^{prefix}$1/")), lit(&rest)),
                format!("Folders in {here} other than {}", list(&others)),
            )
        } else {
            let these = any_of(parent, &names).replacen("(?:", "(", 1);
            (
                format!("{{ path = {} }}", lit(&these)),
                format!("{{ path = {}, path_not = {} }}", lit(&any_of(parent, &names)), lit(&format!("^{prefix}$1/"))),
                format!("In {here}, {}", list(&names)),
            )
        };
        found.push(Rule {
            name: format!("{PREFIX}peers-{}", slug(parent)),
            comment: format!("{who} don't import each other: {among} of the {leave} imports that leave one go to another."),
            from,
            to,
            about: leave,
        });
    }
    if found.is_empty() {
        return Some(Err(format!("{here}: its folders import each other in one direction, but too few imports cross any one boundary to call it a rule")));
    }
    Some(Ok(Dir { parent: parent.to_string(), weight: cross, lines, rules: found }))
}

fn render(dirs: &[Dir], notes: &[String], header: &[String], baseline: usize) -> Result<String> {
    let mut text = config::DEFAULT_CONFIG.to_string();
    if baseline > 0 {
        const TABLE: &str = "[options]\n";
        if !text.contains(TABLE) {
            bail!("internal error: the starter config has no [options] table");
        }
        text = text.replacen(
            TABLE,
            &format!("{TABLE}# Imports that already break an inferred rule (see the end of this file); new ones still fail.\nbaseline = \"{BASELINE_FILE}\"\n"),
            1,
        );
    }
    text += "\n# ── Inferred by `detangle init --infer` from the imports as they are today ──\n#\n";
    for l in header {
        text += &format!("# {l}\n");
    }
    for d in dirs {
        text += "\n";
        for l in &d.lines {
            text += &format!("# {l}\n");
        }
        for r in &d.rules {
            text += &format!(
                "\n[[forbidden]]\nname = {}\nseverity = \"error\"\ncomment = {}\nfrom = {}\nto = {}\n",
                quoted(&r.name),
                quoted(&r.comment),
                r.from,
                r.to
            );
        }
    }
    if !notes.is_empty() {
        text += "\n# Not decided:\n";
        for n in notes {
            text += &format!("#   {n}\n");
        }
    }
    Ok(text)
}

/// The starter config for the project behind `g` (built with the default
/// options), with the rules its imports already follow. `packages` are the
/// project's own workspace packages: (name, root-relative folder).
pub fn infer(g: &Graph, packages: &[(String, String)]) -> Result<Inferred> {
    let (sets, leaving, [local, own, unresolved]) = siblings(g, packages);
    let (mut dirs, mut notes): (Vec<Dir>, Vec<String>) = (vec![], vec![]);
    for (parent, set) in &sets {
        match look(parent, set, &leaving) {
            Some(Ok(d)) => dirs.push(d),
            Some(Err(n)) => notes.push(n),
            None => {}
        }
    }
    // The directories with the most imports behind them; written in path order.
    dirs.sort_by(|a, b| b.weight.cmp(&a.weight).then_with(|| a.parent.cmp(&b.parent)));
    if dirs.len() > MAX_DIRS {
        let rest: Vec<String> = dirs.split_off(MAX_DIRS).iter().map(|d| show(&d.parent)).collect();
        let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
        notes.push(format!("{} more directories have layers or peers, with fewer imports behind them, and were left out to keep this short: {}", rest.len(), list(&rest)));
    }
    dirs.sort_by(|a, b| a.parent.cmp(&b.parent));
    let mut names = BTreeSet::new();
    for r in dirs.iter_mut().flat_map(|d| &mut d.rules) {
        while !names.insert(r.name.clone()) {
            r.name += "-b";
        }
    }
    if notes.len() > MAX_NOTES {
        let more = notes.len() - MAX_NOTES;
        notes.truncate(MAX_NOTES);
        notes.push(format!("and {more} more directories like these"));
    }

    // Check the rules against the graph they came from.
    let draft = render(&dirs, &notes, &[], 0)?;
    let cfg: Config = toml::from_str(&draft).context("internal error: the inferred detangle.toml doesn't parse")?;
    rules::validate(&cfg).context("internal error: the inferred rules are invalid")?;
    let violations: Vec<rules::Violation> = rules::evaluate(g, &cfg)?.into_iter().filter(|v| v.rule.starts_with(PREFIX)).collect();
    let mut broken: BTreeMap<String, u32> = BTreeMap::new();
    for v in &violations {
        *broken.entry(v.rule.clone()).or_default() += 1;
    }
    for d in &mut dirs {
        let here = show(&d.parent);
        d.rules.retain(|r| {
            let b = broken.get(&r.name).copied().unwrap_or(0);
            let keep = b == 0 || under_2_percent(b, r.about);
            if !keep {
                notes.push(format!("{here}: a rule was dropped because {b} of the {} imports it is about already break it", r.about));
            }
            keep
        });
    }
    dirs.retain(|d| !d.rules.is_empty());
    let kept: BTreeSet<&str> = dirs.iter().flat_map(|d| &d.rules).map(|r| r.name.as_str()).collect();
    let violations: Vec<rules::Violation> = violations.into_iter().filter(|v| kept.contains(v.rule.as_str())).collect();
    let baseline = rules::baseline_entries(g, &violations);

    let count = dirs.iter().map(|d| d.rules.len()).sum::<usize>();
    let mut header = vec![format!("Read {local} imports between this project's own files.")];
    if own > 0 {
        header.push(format!("{own} of them are unresolved imports of this project's own packages (not built yet),"));
        header.push("counted as imports of the package's folder.".to_string());
    }
    if unresolved > 0 {
        header.push(format!("{unresolved} other imports could not be resolved (install the dependencies and run this again)"));
        header.push("and were left out: an import with no known target neither supports nor breaks a rule.".to_string());
    }
    if count == 0 {
        header.push("No rules were inferred: no directory's folders import each other in one direction,".to_string());
        header.push("or stay apart, with enough imports to call it a rule.".to_string());
    } else {
        header.push(format!("The {count} rules below pass on the project as it stands{}", if baseline.is_empty() { "." } else { ", except for" }));
        if !baseline.is_empty() {
            header.push(format!("{} already there, recorded in {BASELINE_FILE}.", crate::report::plural(baseline.len(), "import")));
        }
        header.push("They are ordinary rules: rename them, edit the folder lists, or delete the ones".to_string());
        header.push("that describe an accident rather than a decision.".to_string());
    }
    let text = render(&dirs, &notes, &header, baseline.len())?;
    let cfg: Config = toml::from_str(&text).context("internal error: the inferred detangle.toml doesn't parse")?;
    rules::validate(&cfg).context("internal error: the inferred rules are invalid")?;
    let rules = dirs.iter().flat_map(|d| &d.rules).map(|r| (r.name.clone(), r.comment.clone())).collect();
    Ok(Inferred { text, baseline, rules })
}
