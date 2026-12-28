#!/usr/bin/env node
// compare.mjs <project-dir> <detangle-binary> [--installed] [--name project] [--reuse-oracle] [--oracle-args "..."]
// Runs detangle (check -f json, graph -f json --externals), joins its edges with the oracle by (file, specifier),
// writes results/<project>.<tier>.<binary-label>.json and prints a one-line summary.
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import ts from 'typescript';
import { parseArgs, guardHeldOut, JOB_DIR, HARNESS_DIR, pkgNameOf, specKind, declaredWhere, listFiles, workspacePackages, readJson } from './lib.mjs';
import { installLinks } from './links.mjs';

const { pos, flags } = parseArgs(process.argv.slice(2), ['--name', '--oracle-args', '--results']);
if (pos.length < 2) { console.error('usage: compare.mjs <project-dir> <detangle-binary> [--installed] [--name n] [--reuse-oracle]'); process.exit(2); }
const root = fs.realpathSync(path.resolve(pos[0]));
guardHeldOut(root);
const bin = path.resolve(pos[1]);
const tier = flags.installed ? 'installed' : 'install-free';
const project = flags.name || path.basename(root);
const label = path.basename(bin);
const resDir = path.resolve(flags.results || path.join(JOB_DIR, 'results'));
fs.mkdirSync(path.join(resDir, 'oracle'), { recursive: true });
const oracleFile = path.join(resDir, 'oracle', `${project}.${tier}.jsonl`);

// ---- oracle ------------------------------------------------------------------------------------------------------------
if (!(flags['reuse-oracle'] && fs.existsSync(oracleFile))) {
  const a = [path.join(HARNESS_DIR, 'oracle.mjs'), root, '--out', oracleFile];
  if (flags.installed) a.push('--installed');
  if (flags['oracle-args']) a.push(...flags['oracle-args'].split(/\s+/).filter(Boolean));
  const r = spawnSync(process.execPath, ['--max-old-space-size=' + (process.env.ORACLE_HEAP_MB || 6000), ...a], { stdio: ['ignore', 'inherit', 'inherit'] });
  if (r.status !== 0) { console.error('oracle failed'); process.exit(1); }
}
const lines = fs.readFileSync(oracleFile, 'utf8').split('\n').filter(Boolean).map(l => JSON.parse(l));
const meta = lines.find(l => l.meta) || {};
const oracle = new Map(lines.filter(l => !l.meta).map(r => [r.file + '\0' + r.specifier, r]));

// ---- detangle ----------------------------------------------------------------------------------------------------------
function run(args) {
  const r = spawnSync(bin, args, { cwd: root, maxBuffer: 1 << 30, encoding: 'utf8' });
  return { code: r.status, out: r.stdout, err: r.stderr };
}
const chk = run(['check', '-f', 'json']);
const violations = JSON.parse(chk.out);
const gr = run(['graph', '-f', 'json', '--externals']);
const graph = JSON.parse(gr.out);
const rules = {};
for (const v of violations) { const k = `${v.rule} (${v.severity})`; rules[k] = (rules[k] || 0) + 1; }
const checkUnres = violations.filter(v => v.rule === 'not-to-unresolvable' && v.severity === 'error').length;
// One id can be in the graph twice, resolved from some files and unresolved from others: an edge that isn't
// typed unresolvable is the resolved one, so on a collision the resolved kind wins.
const kindOf = new Map();
for (const m of graph.modules) if (!kindOf.has(m.id) || kindOf.get(m.id) === 'unresolved') kindOf.set(m.id, m.kind);
const edges = new Map(); // file\0spec -> {file, specifier, det: 'unresolved'|'local'|'npm'|'builtin', target, n}
let unresEdges = 0, rawEdges = 0;
for (const m of graph.modules) {
  if (m.kind !== 'local') continue;
  for (const d of m.dependencies) {
    rawEdges++;
    const unres = d.types.includes('unresolvable');
    if (unres) unresEdges++;
    const k = m.id + '\0' + d.specifier;
    const det = unres ? 'unresolved' : (kindOf.get(d.module) === 'unresolved' ? 'unresolved' : kindOf.get(d.module) || 'local');
    const e = edges.get(k);
    if (e) { e.n++; if (e.det === 'unresolved' && det !== 'unresolved') { e.det = det; e.target = d.module; } }
    else edges.set(k, { file: m.id, specifier: d.specifier, det, target: det === 'unresolved' ? null : d.module, types: d.types, n: 1 });
  }
}

// ---- classification ----------------------------------------------------------------------------------------------------
const ASSET_RE = /\.(?:css|scss|sass|less|styl|svg|png|jpe?g|gif|webp|avif|ico|woff2?|ttf|eot|otf|mp[34]|wav|webm|wasm|txt|md|mdx|html|ya?ml|graphql|gql|glsl|vue|svelte|astro)$/i;
const FRAMEWORK_RE = /^(?:@site\/|@theme\/|@theme-original\/|@theme-init\/|@docusaurus\/|@generated\/|\$app\/|\$env\/|\$lib(?:\/|$)|\$service-worker$|~icons\/|#imports$|#app(?:\/|$)|#build\/|#components$|astro:|next\/|~~?\/|@@?\/)/;
function falseErrorClass(e, o) {
  const s = e.specifier;
  if (/^(?:virtual:|\0)/.test(s) || /^~icons\//.test(s)) return 'virtual-module';
  if (s.includes('?') || ASSET_RE.test(s.replace(/[?#].*$/, ''))) return 'asset-or-query';
  if (o.paths && (o.via === 'paths' || o.status === 'file')) return 'tsconfig-paths';
  if (o.via === 'baseUrl') return 'tsconfig-paths';
  if (o.redirectedFrom) return 'project-reference';
  if (o.workspace && (o.status === 'file' || o.via === 'workspace')) return 'workspace-package';
  if (FRAMEWORK_RE.test(s) && o.status === 'ambient') return 'framework-alias';
  if (o.status === 'ambient') return 'ambient-module';
  if (o.status === 'package' && o.typesOnly) return 'types-only-package';
  if (o.status === 'package') {
    const sub = s !== pkgNameOf(s);
    return sub || /\.d\.[cm]?ts$/.test(o.resolvedFile || '') ? 'exports-condition' : 'other';
  }
  return 'other';
}
const dirList = new Map();
function wrongCase(file, spec) {
  if (specKind(spec) !== 'relative') return false;
  const p = path.resolve(path.dirname(path.join(root, file)), spec.replace(/[?#].*$/, ''));
  const dir = path.dirname(p), base = path.basename(p).toLowerCase();
  let names = dirList.get(dir);
  if (names === undefined) { try { names = fs.readdirSync(dir); } catch { names = null; } dirList.set(dir, names); }
  if (!names) return false;
  return names.some(n => { const l = n.toLowerCase(); return l !== path.basename(p) && (l === base || l.replace(/\.(?:d\.)?[cm]?[jt]sx?$/, '') === base) && n.replace(/\.(?:d\.)?[cm]?[jt]sx?$/, '') !== path.basename(p); });
}
function trueErrorClass(e, o) {
  const s = e.specifier, f = e.file;
  if (wrongCase(f, s)) return 'wrong-case';
  if (/(^|\/)(?:dist|build|out|lib|esm|cjs|\.output)(\/|$)/.test(s) || (o && o.workspace)) return 'build-output';
  if (/generated|__generated__|\.gen(\.|$)|\.next\/|\/\$types$|\.svelte-kit|\.nuxt|\.astro\/|routeTree/.test(s)) return 'generated';
  if (/(^|\/)(?:fixtures?|__fixtures__|testdata|test-data|__mocks__|__testfixtures__|test-cases|testcases|snapshots?|__snapshots__)(\/|$)/i.test(f)) return 'dangling-fixture';
  return 'other';
}
const stripExt = p => p.replace(/\.d\.([cm]?)ts$/, '.$1ts').replace(/\.[cm]?[jt]sx?$/, '');
function agree(e, o) {
  if (o.status === 'ambient') return e.det === 'local' && o.disk ? (o.disk === e.target ? 'agree' : 'disagree') : 'agree-ambient';
  if (o.status === 'builtin') return e.det === 'builtin' || (e.det === 'npm' && pkgNameOf(e.target) === pkgNameOf(o.target.replace(/^node:/, ''))) ? 'agree' : 'disagree';
  if (e.det === 'builtin') return o.status === 'package' && (o.target === 'node' || o.target === pkgNameOf(e.specifier)) ? 'agree' : 'disagree';
  if (o.status === 'file') {
    // detangle names a linked local package (workspace / file: dependency) by its package name
    if (e.det === 'npm') return ownerPkg(o.target) === pkgNameOf(e.target.replace(/^node_modules\//, '')) ? 'agree-linked' : 'disagree';
    if (e.det !== 'local') return 'disagree';
    if (e.target === o.target || (o.altTarget && e.target === o.altTarget)) return 'agree';
    if (/\.d\.[cm]?ts$/.test(o.target) && stripExt(o.target) === stripExt(e.target)) return 'agree';
    // detangle answered with the declaration file next to the source the oracle found: same module by DEFINITIONS.md
    if (/\.d\.[cm]?ts$/.test(e.target) && stripExt(o.target) === stripExt(e.target)) return 'agree-dts';
    // Node's createRequire cannot be the oracle for an extensionless import written in a TypeScript file: it only
    // tries .js/.json/.node, a TypeScript-aware resolver tries .ts first. Same basename = same answer.
    if (o.oracle === 'node' && /\.[cm]?tsx?$/.test(e.file) && stripAll(o.target) === stripAll(e.target)) return 'agree-ts-importer';
    if (earlierEntryTarget(e, o)) return 'agree-entry';
    return 'disagree';
  }
  if (o.status === 'package') return e.det === 'npm' && pkgNameOf(e.target.replace(/^node_modules\//, '')) === o.target ? 'agree' : 'disagree';
  return 'disagree';
}
const existsCache = new Map();
function existsRel(t) { let v = existsCache.get(t); if (v === undefined) { v = fs.existsSync(path.join(root, t)); existsCache.set(t, v); } return v; }
const stripAll = p => p.replace(/\.d\.[cm]?ts$/, '').replace(/\.(?:[cm]?[jt]sx?|json)$/, '');
const ownerCache = new Map();
function ownerPkg(relFile) {
  let d = path.dirname(path.join(root, relFile));
  for (;;) {
    if (!ownerCache.has(d)) { let n = null; try { n = JSON.parse(fs.readFileSync(path.join(d, 'package.json'), 'utf8')).name || null; } catch { n = null; } ownerCache.set(d, n); }
    if (ownerCache.get(d)) return ownerCache.get(d);
    if (d === root || !d.startsWith(root)) return null;
    d = path.dirname(d);
  }
}
function ownerDir(relFile) {
  for (let d = path.dirname(path.join(root, relFile)); d.startsWith(root); d = path.dirname(d)) {
    ownerPkg(path.relative(root, path.join(d, 'x')));
    if (ownerCache.get(d)) return d;
    if (d === root) break;
  }
  return null;
}
// `customConditions` of a tsconfig, following relative `extends` (the nearest one that sets them wins).
const conditionsCache = new Map();
function customConditions(cfgAbs, depth = 0) {
  if (conditionsCache.has(cfgAbs)) return conditionsCache.get(cfgAbs);
  let found = [];
  const json = ts.readConfigFile(cfgAbs, p => { try { return fs.readFileSync(p, 'utf8'); } catch { return undefined; } }).config;
  const own = json && json.compilerOptions && json.compilerOptions.customConditions;
  if (Array.isArray(own)) found = own;
  else if (json && depth < 8) {
    for (const base of [].concat(json.extends || []).filter(b => typeof b === 'string' && b.startsWith('.'))) {
      const p = path.resolve(path.dirname(cfgAbs), base);
      const inherited = customConditions(fs.existsSync(p) ? p : p + '.json', depth + 1);
      if (inherited.length) found = inherited;
    }
  }
  conditionsCache.set(cfgAbs, found);
  return found;
}
// An `exports` entry that names a file the compiler cannot load (the `.svg` behind an icon, under a condition the
// importer's tsconfig sets) and, further down, a declaration: the compiler takes the declaration, detangle the file
// the entry names first, which is there and is what a bundler with that condition loads. Same entry, read in the same
// order under the same conditions: an agreement, counted apart.
function earlierEntryTarget(e, o) {
  if (!o.tsconfig || !/\.d\.[cm]?ts$/.test(o.target) || /\.(?:[cm]?[jt]sx?|json)$/.test(e.target)) return false;
  const pkg = pkgNameOf(e.specifier), dir = ownerDir(o.target);
  if (!dir || ownerCache.get(dir) !== pkg || ownerDir(e.target) !== dir) return false;
  const exportsMap = (readJson(path.join(dir, 'package.json')) || {}).exports;
  if (!exportsMap || typeof exportsMap !== 'object') return false;
  const sub = '.' + e.specifier.slice(pkg.length);
  let target = exportsMap[sub], star = null;
  if (target === undefined) {
    let best = -1;
    for (const [key, value] of Object.entries(exportsMap)) {
      const i = key.indexOf('*');
      if (i < 0 || !sub.startsWith(key.slice(0, i)) || !sub.endsWith(key.slice(i + 1)) || sub.length <= key.length - 1 || i <= best) continue;
      best = i; target = value; star = sub.slice(i, sub.length - (key.length - i - 1));
    }
  }
  const conditions = new Set([...customConditions(path.join(root, o.tsconfig)), 'types', 'import', 'default']);
  const named = [];
  const walk = t => {
    if (typeof t === 'string') named.push(path.relative(root, path.join(dir, star === null ? t : t.split('*').join(star))).split(path.sep).join('/'));
    else if (Array.isArray(t)) t.forEach(walk);
    else if (t && typeof t === 'object') for (const [condition, value] of Object.entries(t)) if (conditions.has(condition)) walk(value);
  };
  walk(target);
  const mine = named.indexOf(e.target), theirs = named.indexOf(o.target);
  return mine >= 0 && theirs > mine && named.slice(0, mine).every(t => !existsRel(t));
}
// A declaration says what importing a stylesheet or an image gives, not that the file is there: the compiler takes
// `styles.css.d.ts` for a `styles.css` that a build has yet to make, a bundler fails. True when the answer `target` is a
// declaration, and what it stands for is an asset that is missing: what the package's `exports` name for the import
// besides declarations, else the file the declaration is beside.
const isDts = t => /\.d\.[cm]?ts$/.test(t);
const isAsset = t => ASSET_RE.test(t) && !/\.(?:vue|svelte|astro)$/i.test(t);
function missingAsset(spec, target) {
  if (!isDts(target)) return false;
  let names = [];
  const pkg = pkgNameOf(spec), dir = specKind(spec) === 'bare' ? ownerDir(target) : null;
  const map = dir && ownerCache.get(dir) === pkg ? (readJson(path.join(dir, 'package.json')) || {}).exports : null;
  const entry = map && typeof map === 'object' ? map['.' + spec.slice(pkg.length)] : undefined;
  const walk = t => { if (typeof t === 'string') names.push(path.relative(root, path.join(dir, t)).split(path.sep).join('/')); else if (t && typeof t === 'object') Object.values(t).forEach(walk); };
  walk(entry);
  names = names.filter(t => !isDts(t));
  if (!names.length) names = [target.replace(/\.d\.[cm]?ts$/, '')];
  return names.every(t => isAsset(t) && !existsRel(t));
}
const RESOLVED = new Set(['file', 'package', 'ambient', 'builtin']);
// Install-free tier: the oracle links every workspace package into the root node_modules. Under pnpm that link exists
// only where the lockfile (or public hoisting) makes it; an answer that needs any other link is not what an install gives.
const ws = tier === 'install-free' ? workspacePackages(root, listFiles(root)) : null;
const linkedFor = ws ? installLinks(root, ws) : () => null;
function overlayOnly(e, o) {
  if (!ws || o.status !== 'file' || o.via !== 'workspace') return false;
  const pkg = pkgNameOf(e.specifier);
  // a package importing itself by name needs no link
  if (!ws.byName.has(pkg) || ownerPkg(e.file) === pkg) return false;
  return linkedFor(e.file, pkg) === false;
}
// A base tsconfig run as a program resolves `react` to a `react.tsx` beside the importer (classic resolution).
function classicSibling(e, o) {
  if (!ws || o.status !== 'file' || o.kind !== 'bare' || o.via !== 'other' || ws.byName.has(pkgNameOf(e.specifier))) return false;
  for (let d = path.posix.dirname(e.file); ; d = path.posix.dirname(d)) {
    if (stripAll(o.target) === path.posix.join(d, e.specifier)) return true;
    if (d === '.') return false;
  }
}

// The compiler looks for a bare name in `typeRoots` too when nothing else has it, and names the declaration file of that
// folder: the project's own shim for the package, like an ambient declaration the program has.
function typeRootShim(e, o) {
  return o.status === 'file' && o.via === 'other' && isDts(o.target) && path.posix.dirname(o.target).endsWith('/' + e.specifier);
}

const res = {
  project, tier, binary: label, root, detangleExit: chk.code, detangleRules: rules,
  detangleSummary: graph.summary, oracleMeta: { ts: meta.ts, programs: meta.programs, skipped: meta.skipped, fallbackFiles: meta.fallbackFiles, seconds: meta.seconds },
  counts: {}, falseErrorClasses: {}, trueErrorClasses: {}, unjudgedReasons: {}, disagreeKinds: {},
  falseErrors: [], baseOnlyTsconfig: [], disagreements: [], detangleOnly: [], trueErrors: [], bothUnresolvedNoProgram: [], declaredNotInstalled: [], notLinkedByInstall: [], unjudged: [], agreeSample: [], agreeRedirectSource: [],
};
const c = { importsTotal: edges.size, rawEdges, detangleUnresolvedEdges: unresEdges, checkNotToUnresolvable: checkUnres,
  agree: 0, agreeAmbient: 0, agreeRedirectSource: 0, agreeLinkedPackage: 0, agreeDetangleDtsOracleSource: 0, agreeTsImporterNodeOracle: 0, agreeEarlierEntryTarget: 0, detangleOnlyNoProgram: 0, disagree: 0, falseErrors: 0, falseErrorsNode10IgnoresExports: 0, falseErrorsBaseOnlyTsconfig: 0, agreeBaseOnlyTsconfig: 0, detangleOnly: 0, trueErrors: 0, trueErrorsSideEffectOnly: 0, trueErrorsImportsOutsideScope: 0, missingAssets: 0, bothUnresolvedNoProgram: 0,
  declaredNotInstalled: 0, declaredNotInstalledDetUnresolved: 0, declaredNotInstalledButAmbient: 0, declaredNotLinked: 0, notLinkedByInstall: 0, unjudged: 0, unjudgedDetUnresolved: 0, oracleOnly: 0 };
const bump = (o, k) => { o[k] = (o[k] || 0) + 1; };
// Whether the nearest package.json above `file` (the package scope Node and TypeScript read `imports` from) has none.
// False when there is no package.json up to the root, or it cannot be read: then nothing is claimed.
function scopeWithoutImports(file) {
  for (let dir = path.dirname(path.join(root, file)); dir.startsWith(root); dir = path.dirname(dir)) {
    const pj = path.join(dir, 'package.json');
    if (fs.existsSync(pj)) { try { return JSON.parse(fs.readFileSync(pj, 'utf8')).imports === undefined; } catch { return false; } }
    if (dir === root) break;
  }
  return false;
}
// A false error. Those where a node10 program took a file the package's `exports` do not lead to are counted a second
// time, inside the false errors: detangle follows `exports` there by decision, and both readings come from one run.
// Only a tsconfig nobody compiles with resolves it: not among the false errors, and counted beside them.
function falseError(item, e, o) {
  if (o.baseOnly) { c.falseErrorsBaseOnlyTsconfig++; item.class = falseErrorClass(e, o); item.via = o.via; res.baseOnlyTsconfig.push(item); return; }
  c.falseErrors++; item.class = falseErrorClass(e, o); item.via = o.via; bump(res.falseErrorClasses, item.class);
  if (o.node10IgnoresExports) { c.falseErrorsNode10IgnoresExports++; item.node10IgnoresExports = true; }
  res.falseErrors.push(item);
}
const agreeAll = [];
for (const [k, e] of edges) {
  let o = oracle.get(k);
  // A wildcard ambient declaration (declare module "*.svg", "*?raw") matches any specifier of that shape, so it is not
  // evidence that this particular file exists. Relative: the file must be on disk. Anything else: not judged.
  if (o && o.status === 'ambient' && /declare module "[^"]*\*[^"]*"$/.test(o.target || '')) {
    if (o.kind === 'relative') o = o.disk ? { ...o, status: 'file', target: o.disk, via: 'wildcard-ambient+file-on-disk' } : { ...o, status: 'unresolved', reason: 'wildcard ambient declaration matches, but no such file on disk', wildcardOnly: true };
    else if (e.det === 'unresolved' || e.det === 'local') o = { ...o, status: 'unjudged', reason: 'wildcard-ambient-only (pattern declaration is not evidence the target exists)' };
  }
  // TypeScript reads the source of a referenced project in place of its output, so it "resolves" a file that is not
  // built. Where the oracle names that source (`redirectSource`), the source is the answer detangle is held to: the
  // same file is an agreement counted apart, unresolved is a false error, another file a disagreement. An answer that
  // is not there and has no such source (an oracle saved before it was recorded) is not judged.
  if (o && o.status === 'file' && !existsRel(o.target)) {
    if (o.redirectSource && existsRel(o.redirectSource)) o = { ...o, target: o.redirectSource, redirectedFrom: o.target };
    else o = { ...o, status: 'unjudged', target: null, phantom: o.target, reason: 'project-reference redirect to unbuilt output (the editor resolves it to source; tsc -p reports TS6305, not TS2307)' };
  }
  if (o && o.status === 'file' && missingAsset(e.specifier, o.target) && !(e.det === 'unresolved' && overlayOnly(e, o))) o = { ...o, status: 'unresolved', target: null, missingAsset: true, reason: `an asset that is not there (the compiler took ${o.target})` };
  // A bare specifier with a ?query that the compiler cannot resolve is a bundler-loader import: not judged.
  if (o && o.status === 'unresolved' && o.kind === 'bare' && e.specifier.includes('?')) o = { ...o, status: 'unjudged', reason: 'bare specifier with ?query (bundler loader)' };
  const item = { file: e.file, specifier: e.specifier, detangle: e.det === 'unresolved' ? 'unresolved' : `${e.det}:${e.target}` };
  if (o) Object.assign(item, { oracle: o.oracle, status: o.status, target: o.target, tsconfig: o.tsconfig, reason: o.reason });
  if (o && o.redirectedFrom) item.redirectedFrom = o.redirectedFrom;
  if (!o || o.status === 'unjudged') {
    const reason = o ? o.reason : (/\.(?:vue|svelte|astro|mdx?|css|scss|html)$/.test(e.file) ? 'no-oracle-row (not a TS/JS file)' : 'no-oracle-row');
    item.reason = reason;
    if (reason === 'declared-not-installed') {
      c.declaredNotInstalled++; if (e.det === 'unresolved') c.declaredNotInstalledDetUnresolved++;
      if (res.declaredNotInstalled.length < 200) res.declaredNotInstalled.push(item);
    } else {
      c.unjudged++; if (e.det === 'unresolved') c.unjudgedDetUnresolved++;
      bump(res.unjudgedReasons, reason + (e.det === 'unresolved' ? ' / detangle unresolved' : ' / detangle resolved'));
      if (e.det === 'unresolved' || res.unjudged.length < 300) res.unjudged.push(item);
    }
    continue;
  }
  const oRes = RESOLVED.has(o.status);
  if (e.det !== 'unresolved' && oRes) {
    const a = agree(e, o);
    if (o.baseOnly) c.agreeBaseOnlyTsconfig++;
    if (o.redirectedFrom && (a === 'agree' || a === 'agree-dts')) { c.agreeRedirectSource++; if (res.agreeRedirectSource.length < 50) res.agreeRedirectSource.push(item); }
    else if (a === 'agree') { c.agree++; agreeAll.push(item); }
    else if (a === 'agree-ambient') { c.agreeAmbient++; }
    else if (a === 'agree-linked') { c.agree++; c.agreeLinkedPackage++; }
    else if (a === 'agree-dts') { c.agree++; c.agreeDetangleDtsOracleSource++; }
    else if (a === 'agree-ts-importer') { c.agree++; c.agreeTsImporterNodeOracle++; }
    else if (a === 'agree-entry') { c.agree++; c.agreeEarlierEntryTarget++; }
    else { c.disagree++; const dk = `${e.det} vs ${o.status}` + (o.status === 'file' && e.det === 'local' ? (stripAll(o.target) === stripAll(e.target) ? ` (same name, detangle ${path.extname(e.target)} / ${o.oracle} oracle ${path.extname(o.target)})` : /(^|\/)(dist|build|lib|out)\//.test(o.target) ? ' (oracle in build output)' : ' (different file)') : '') + (o.redirectedFrom ? ' [oracle: source of a project-reference redirect]' : ''); item.kind = dk; bump(res.disagreeKinds, dk); res.disagreements.push(item); }
  } else if (e.det === 'unresolved' && oRes && tier === 'install-free' && (o.status === 'ambient' || typeRootShim(e, o)) && o.kind === 'bare' && declaredWhere(root, path.join(root, e.file), pkgNameOf(e.specifier))) {
    // A declared npm package that is not installed, which the project also declares as an ambient module: detangle's
    // install hint applies (owner's 0.2.5 decision), so it goes in the declared-not-installed column, not false errors.
    c.declaredNotInstalled++; c.declaredNotInstalledDetUnresolved++; c.declaredNotInstalledButAmbient++;
    item.reason = 'declared-not-installed (also an ambient module declaration)';
    if (res.declaredNotInstalled.length < 200) res.declaredNotInstalled.push(item);
  } else if (e.det === 'unresolved' && oRes && (overlayOnly(e, o) || classicSibling(e, o))) {
    // Resolved by the oracle only through a link the package manager does not make, or by a same-named file found by
    // classic resolution. Declared: an install brings it (a copy, or the registry version), detangle's install hint
    // applies. Not declared: it fails after an install too; counted apart, never as correct.
    const overlay = o.via === 'workspace';
    if (declaredWhere(root, path.join(root, e.file), pkgNameOf(e.specifier))) {
      c.declaredNotInstalled++; c.declaredNotInstalledDetUnresolved++; c.declaredNotLinked++;
      item.reason = overlay ? 'declared-not-installed (a workspace package the package manager does not link here)' : 'declared-not-installed (the oracle found a same-named file by classic resolution)';
      if (res.declaredNotInstalled.length < 200) res.declaredNotInstalled.push(item);
    } else if (overlay) {
      c.notLinkedByInstall++; item.reason = 'workspace package not linked for this file by the package manager'; res.notLinkedByInstall.push(item);
    } else {
      falseError(item, e, o);
    }
  } else if (e.det === 'unresolved' && oRes && o.oracle === 'ts' && e.specifier.startsWith('#') && !o.paths && scopeWithoutImports(e.file)) {
    // A `#` import in a file whose nearest package.json has no `imports`: Node fails it, and so does the compiler's own
    // lookup ("package.json scope has no imports defined"). The program's answer is one it kept for the same name from
    // a directory further up, where another package.json has the entry: no rule resolves it from this file.
    item.class = 'imports-outside-scope'; c.trueErrors++; c.trueErrorsImportsOutsideScope++; bump(res.trueErrorClasses, item.class); res.trueErrors.push(item);
  } else if (e.det === 'unresolved' && oRes) {
    falseError(item, e, o);
  } else if (e.det !== 'unresolved' && !oRes) {
    c.detangleOnly++; if (o.oracle !== 'ts') c.detangleOnlyNoProgram++; res.detangleOnly.push(item);
  } else {
    item.class = trueErrorClass(e, o);
    if (o.missingAsset) { item.class = 'missing-asset'; c.missingAssets++; }
    if (o.sideEffectOnly) { item.sideEffectOnly = true; c.trueErrorsSideEffectOnly++; }
    if (o.oracle === 'ts') { c.trueErrors++; bump(res.trueErrorClasses, item.class); res.trueErrors.push(item); }
    else { c.bothUnresolvedNoProgram++; bump(res.trueErrorClasses, item.class + ' (file in no program)'); res.bothUnresolvedNoProgram.push(item); }
  }
}
for (const k of oracle.keys()) if (!edges.has(k)) c.oracleOnly++;
// deterministic sample of agreements for hand checks
let seed = 12345;
const rnd = () => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff;
for (let i = 0; i < 20 && agreeAll.length; i++) res.agreeSample.push(agreeAll[Math.floor(rnd() * agreeAll.length)]);
res.counts = c;
if (unresEdges !== checkUnres) res.warning = `graph has ${unresEdges} unresolvable edges but check reports ${checkUnres} not-to-unresolvable errors`;
const outFile = path.join(resDir, `${project}.${tier}.${label}.json`);
fs.writeFileSync(outFile, JSON.stringify(res, null, 1));
const fe = Object.entries(res.falseErrorClasses).sort((a, b) => b[1] - a[1]).map(([k, v]) => `${k}=${v}`).join(',') || '-';
console.log(`${project} [${tier}, ${label}] imports=${c.importsTotal} agree=${c.agree}(+${c.agreeAmbient} ambient, +${c.agreeRedirectSource} redirect source; ${c.agreeEarlierEntryTarget} earlier target of the entry) disagree=${c.disagree} FALSE_ERRORS=${c.falseErrors} (node10 ignoring exports ${c.falseErrorsNode10IgnoresExports}; besides them, base-only tsconfig ${c.falseErrorsBaseOnlyTsconfig}) {${fe}} detangle-only=${c.detangleOnly} true-errors=${c.trueErrors} both-unresolved-no-program=${c.bothUnresolvedNoProgram} declared-not-installed=${c.declaredNotInstalled} not-linked-by-install=${c.notLinkedByInstall} unjudged=${c.unjudged} (of which detangle-unresolved ${c.unjudgedDetUnresolved}) oracle-only=${c.oracleOnly} | check exit=${chk.code} not-to-unresolvable=${checkUnres}${res.warning ? ' WARNING ' + res.warning : ''} -> ${outFile}`);
