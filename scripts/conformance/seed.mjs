#!/usr/bin/env node
// seed.mjs <project-dir> <class> <n> [--bin detangle] [--keep] [--reuse-oracle] [--name project]
//   class: relative | tsconfig-paths | workspace-package | ambient
//   ambient: imports the oracle answers with an exact (non-wildcard) `declare module "name"` and the binary resolves
//   through one (dependency type `ambient`); each is rewritten to a name nothing declares.
//   --reuse-oracle: take results/oracle/<project>.install-free.jsonl (same commit) instead of re-running the oracle.
// Seeded-break check: copy the project's tracked files to a scratch directory (the original is never edited),
// pick n imports of the class that BOTH the oracle and the given detangle binary resolve there, rewrite each to a
// specifier that cannot exist, re-run detangle, and report how many of the n it reports as not-to-unresolvable.
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync, execSync } from 'node:child_process';
import { parseArgs, guardHeldOut, JOB_DIR, HARNESS_DIR } from './lib.mjs';

const { pos, flags } = parseArgs(process.argv.slice(2), ['--bin', '--name']);
if (pos.length < 3) { console.error('usage: seed.mjs <project-dir> <relative|tsconfig-paths|workspace-package> <n> [--bin detangle] [--keep]'); process.exit(2); }
const src = fs.realpathSync(path.resolve(pos[0]));
guardHeldOut(src);
const cls = pos[1], n = Number(pos[2]);
const bin = path.resolve(flags.bin || path.join(HARNESS_DIR, '..', '..', 'target', 'release', 'detangle'));
const MARK = '__detangle_seeded_missing__';
const project = flags.name || path.basename(src);
const scratch = path.join(JOB_DIR, 'tmp', 'seed', `${project}.${cls}.${process.pid}`);
fs.mkdirSync(scratch, { recursive: true });
// tracked files only: no node_modules, no .git; the source checkout is only read
execSync(`git -C ${JSON.stringify(src)} archive HEAD | tar -x -C ${JSON.stringify(scratch)}`, { stdio: ['ignore', 'ignore', 'inherit'], shell: '/bin/bash' });

const det = () => {
  const g = spawnSync(bin, ['graph', '-f', 'json', '--externals'], { cwd: scratch, maxBuffer: 1 << 30, encoding: 'utf8' });
  const c = spawnSync(bin, ['check', '-f', 'json'], { cwd: scratch, maxBuffer: 1 << 30, encoding: 'utf8' });
  return { graph: JSON.parse(g.stdout), violations: JSON.parse(c.stdout), exit: c.status };
};
// oracle on the scratch copy (install-free: these classes do not need node_modules)
const savedOracle = path.join(JOB_DIR, 'results', 'oracle', `${project}.install-free.jsonl`);
const reuse = flags['reuse-oracle'] && fs.existsSync(savedOracle);
const oracleFile = reuse ? savedOracle : path.join(scratch, '..', `${project}.${cls}.${process.pid}.oracle.jsonl`);
if (!reuse) {
  const o = spawnSync(process.execPath, ['--max-old-space-size=6000', path.join(HARNESS_DIR, 'oracle.mjs'), scratch, '--out', oracleFile], { stdio: ['ignore', 'ignore', 'pipe'], encoding: 'utf8' });
  if (o.status !== 0) { console.error(o.stderr); process.exit(1); }
}
const oracle = new Map(fs.readFileSync(oracleFile, 'utf8').split('\n').filter(Boolean).map(l => JSON.parse(l)).filter(r => !r.meta).map(r => [r.file + '\0' + r.specifier, r]));
const before = det();
const kind = new Map(before.graph.modules.map(m => [m.id, m.kind]));
const want = r => cls === 'ambient' ? r.status === 'ambient' && !/declare module "[^"]*\*[^"]*"$/.test(r.target || '') : r.status === 'file' && (cls === 'relative' ? r.kind === 'relative' && r.oracle === 'ts'
  : cls === 'tsconfig-paths' ? r.via === 'paths'
  : cls === 'workspace-package' ? r.via === 'workspace' : false);
const cands = [];
for (const m of before.graph.modules) {
  if (m.kind !== 'local') continue;
  for (const d of m.dependencies) {
    if (d.types.includes('unresolvable') || (cls === 'ambient' ? !d.types.includes('ambient') : kind.get(d.module) !== 'local')) continue;
    const r = oracle.get(m.id + '\0' + d.specifier);
    if (r && want(r)) cands.push({ file: m.id, specifier: d.specifier, was: d.module });
  }
}
// deterministic shuffle, at most one seeded import per file
let seed = 20261226;
const rnd = () => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff;
for (let i = cands.length - 1; i > 0; i--) { const j = Math.floor(rnd() * (i + 1)); [cands[i], cands[j]] = [cands[j], cands[i]]; }
const seeded = [], usedFiles = new Set();
for (const cnd of cands) {
  if (seeded.length >= n) break;
  if (usedFiles.has(cnd.file)) continue;
  const p = path.join(scratch, cnd.file);
  const text = fs.readFileSync(p, 'utf8');
  const s = cnd.specifier;
  // ambient: a file that itself declares the module would have its declaration renamed too, declaring the seeded name
  if (cls === 'ambient' && new RegExp(`module\\s+['"]${s.replace(/[.*+?^${}()|[\]\\\/]/g, '\\$&')}['"]`).test(text)) continue;
  const m = s.match(/^(.*?)(\.(?:[cm]?[jt]sx?|json|css|scss|svg|vue))?([?#].*)?$/);
  const bad = m[1] + MARK + (m[2] || '') + (m[3] || '');
  let out = text, hits = 0;
  for (const q of ["'", '"', '`']) { const parts = out.split(q + s + q); hits += parts.length - 1; out = parts.join(q + bad + q); }
  if (hits === 0) continue;
  fs.writeFileSync(p, out);
  usedFiles.add(cnd.file);
  seeded.push({ file: cnd.file, original: s, seeded: bad, was: cnd.was, literalOccurrences: hits });
}
const after = det();
const reported = new Set(after.violations.filter(v => v.rule === 'not-to-unresolvable' && v.severity === 'error').map(v => v.from + '\0' + v.to));
const graphUnres = new Set();
for (const m of after.graph.modules) for (const d of m.dependencies) if (d.types.includes('unresolvable')) graphUnres.add(m.id + '\0' + d.specifier);
let ok = 0;
const missed = [];
for (const s of seeded) { if (reported.has(s.file + '\0' + s.seeded) && graphUnres.has(s.file + '\0' + s.seeded)) ok++; else missed.push(s); }
const before_n = before.violations.filter(v => v.rule === 'not-to-unresolvable').length, after_n = after.violations.filter(v => v.rule === 'not-to-unresolvable').length;
const result = { project, class: cls, binary: path.basename(bin), candidates: cands.length, requested: n, seeded: seeded.length, reported: ok, missed, unresolvableBefore: before_n, unresolvableAfter: after_n, examples: seeded.slice(0, 5) };
fs.mkdirSync(path.join(JOB_DIR, 'results', 'seed'), { recursive: true });
fs.writeFileSync(path.join(JOB_DIR, 'results', 'seed', `${project}.${cls}.${path.basename(bin)}.json`), JSON.stringify({ ...result, all: seeded }, null, 1));
console.log(`seed ${project} class=${cls} binary=${path.basename(bin)}: candidates=${cands.length} seeded=${seeded.length}/${n} reported-as-unresolvable=${ok}/${seeded.length} missed=${missed.length} (not-to-unresolvable before=${before_n} after=${after_n}, delta=${after_n - before_n})`);
for (const m of missed) console.log('  MISSED', m.file, m.seeded);
if (!flags.keep) { fs.rmSync(scratch, { recursive: true, force: true }); if (!reuse) fs.rmSync(oracleFile, { force: true }); }
process.exit(missed.length === 0 && seeded.length > 0 ? 0 : 1);
