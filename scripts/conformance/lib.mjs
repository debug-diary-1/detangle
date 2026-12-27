// Shared helpers for the job3 measurement harness.
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

export const HARNESS_DIR = path.dirname(fileURLToPath(import.meta.url));
// Work directory: clones, saved compiler answers and results. Not in the repository.
export const JOB_DIR = process.env.CONFORMANCE_DIR || path.join(HARNESS_DIR, '..', '..', 'target', 'conformance');
export const SRC_RE = /\.(?:[cm]?[jt]sx?)$/;

export function parseArgs(argv, valued = []) {
  const pos = [], flags = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a.startsWith('--')) {
      if (valued.includes(a)) flags[a.slice(2)] = argv[++i];
      else flags[a.slice(2)] = true;
    } else pos.push(a);
  }
  return { pos, flags };
}

// Refuse to touch a held-out project (DEFINITIONS.md).
export function guardHeldOut(dir) {
  if (process.env.HELDOUT_CHECK === 'final-check-agent-only') return; // the one final checking run of a held-out list
  let slugs = [];
  try {
    slugs = fs.readFileSync(path.join(HARNESS_DIR, 'heldout.txt'), 'utf8').split('\n')
      .map(l => l.trim().split(/\s+/)[0]).filter(Boolean).map(s => s.toLowerCase());
  } catch { /* no list */ }
  let origin = '';
  try { origin = execFileSync('git', ['-C', dir, 'remote', 'get-url', 'origin'], { stdio: ['ignore', 'pipe', 'ignore'] }).toString().trim().toLowerCase(); } catch { /* not git */ }
  const base = path.basename(dir).toLowerCase();
  for (const s of slugs) {
    const name = s.split('/')[1];
    const flat = s.replace('/', '__'), flat2 = s.replace('/', '-'), flat3 = s.replace('/', '_');
    if ((origin && (origin.endsWith('/' + s) || origin.endsWith('/' + s + '.git') || origin.endsWith(':' + s + '.git') || origin.endsWith(':' + s)))
      || base === flat || base === flat2 || base === flat3) {
      console.error(`REFUSED: ${dir} is a held-out project (${s})`);
      process.exit(3);
    }
    if (base === name && !origin) {
      console.error(`REFUSED: ${dir} is named like held-out project ${s} and has no git origin to tell otherwise`);
      process.exit(3);
    }
  }
}

const SKIP_DIRS = new Set(['node_modules', '.git', 'dist', 'build', 'out', '.next', '.turbo', 'coverage', '.output', '.nuxt', '.svelte-kit', '.cache']);

// Tracked files when the directory is a git checkout (so build output and node_modules are excluded by definition),
// otherwise a walk that skips node_modules and the usual build-output folders.
export function listFiles(root) {
  try {
    const top = execFileSync('git', ['-C', root, 'rev-parse', '--show-toplevel'], { stdio: ['ignore', 'pipe', 'ignore'] }).toString().trim();
    if (fs.realpathSync(top) === fs.realpathSync(root)) {
      const out = execFileSync('git', ['-C', root, 'ls-files', '-z'], { maxBuffer: 1 << 30 }).toString();
      return out.split('\0').filter(Boolean).filter(f => !f.split('/').includes('node_modules'));
    }
  } catch { /* fall through */ }
  const res = [];
  const walk = (d, rel) => {
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      if (e.isDirectory()) { if (!SKIP_DIRS.has(e.name)) walk(path.join(d, e.name), rel ? rel + '/' + e.name : e.name); }
      else if (e.isFile()) res.push(rel ? rel + '/' + e.name : e.name);
    }
  };
  walk(root, '');
  return res;
}

export function readJson(p) {
  try { return JSON.parse(fs.readFileSync(p, 'utf8')); } catch { return null; }
}

export function pkgNameOf(spec) {
  if (spec.startsWith('@')) { const s = spec.split('/'); return s.length >= 2 ? s[0] + '/' + s[1] : spec; }
  return spec.split('/')[0];
}

export function specKind(spec) {
  if (spec === '.' || spec === '..' || spec.startsWith('./') || spec.startsWith('../')) return 'relative';
  if (spec.startsWith('/')) return 'absolute';
  if (/^(?:https?|data|npm|jsr|file|blob):/.test(spec)) return 'url';
  return 'bare';
}

function globToRe(g) {
  let s = g.replace(/^\.\//, '').replace(/\/$/, '');
  let re = '';
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (c === '*') { if (s[i + 1] === '*') { re += '.*'; i++; if (s[i + 1] === '/') i++; } else re += '[^/]*'; }
    else if ('.+^$()|[]{}\\?'.includes(c)) re += '\\' + c;
    else re += c;
  }
  return new RegExp('^' + re + '$');
}

// Workspace packages declared by the root (package.json workspaces, pnpm-workspace.yaml, lerna.json): name -> dir (relative).
export function workspacePackages(root, files) {
  const globs = [];
  const pj = readJson(path.join(root, 'package.json'));
  const ws = pj && pj.workspaces;
  if (Array.isArray(ws)) globs.push(...ws); else if (ws && Array.isArray(ws.packages)) globs.push(...ws.packages);
  try {
    const y = fs.readFileSync(path.join(root, 'pnpm-workspace.yaml'), 'utf8').split('\n');
    let inPk = false;
    for (const l of y) {
      if (/^packages\s*:/.test(l)) { inPk = true; continue; }
      if (inPk) {
        const m = l.match(/^\s+-\s*['"]?([^'"#]+?)['"]?\s*(?:#.*)?$/);
        if (m) globs.push(m[1].trim()); else if (/^\S/.test(l)) inPk = false;
      }
    }
  } catch { /* none */ }
  const lerna = readJson(path.join(root, 'lerna.json'));
  if (lerna && Array.isArray(lerna.packages)) globs.push(...lerna.packages);
  const pos = globs.filter(g => !g.startsWith('!')).map(globToRe);
  const neg = globs.filter(g => g.startsWith('!')).map(g => globToRe(g.slice(1)));
  const map = new Map(), dirs = new Set();
  for (const f of files) {
    if (!f.endsWith('/package.json')) continue;
    const dir = f.slice(0, -'/package.json'.length);
    if (!pos.some(r => r.test(dir)) || neg.some(r => r.test(dir))) continue;
    const j = readJson(path.join(root, f));
    dirs.add(dir);
    if (j && typeof j.name === 'string' && !map.has(j.name)) map.set(j.name, dir);
  }
  return { byName: map, dirs, globs };
}

// The tsconfigs that are only a base for others (root-relative): not named `tsconfig.json`, extended by another one, and
// without `files`, `include` or `references` of their own. Nobody compiles with such a file; run as a program it takes
// in everything below it. `configs` are root-relative paths, `parse` reads a tsconfig (comments and all).
export function baseOnlyTsconfigs(root, configs, ws, parse) {
  const json = new Map(configs.map(c => [c, parse(path.join(root, c)) || {}]));
  const extended = new Set();
  for (const [c, j] of json) for (const e of [].concat(j.extends || [])) {
    if (typeof e !== 'string') continue;
    const pkg = ws.byName.get(pkgNameOf(e));
    const p = e.startsWith('.') ? path.join(root, path.dirname(c), e) : pkg === undefined ? null : path.join(root, pkg, e.slice(pkgNameOf(e).length));
    if (p) for (const f of [p, p + '.json']) extended.add(path.relative(root, f).split(path.sep).join('/'));
  }
  return new Set(configs.filter(c => { const j = json.get(c); return path.posix.basename(c) !== 'tsconfig.json' && extended.has(c) && !j.files && !j.include && !j.references; }));
}

const DEP_FIELDS = ['dependencies', 'devDependencies', 'peerDependencies', 'optionalDependencies'];
const pjCache = new Map();
function pkgJsonAt(dir) {
  if (!pjCache.has(dir)) pjCache.set(dir, readJson(path.join(dir, 'package.json')));
  return pjCache.get(dir);
}
// Nearest package.json directory (absolute) at or above the file, not above root.
export function nearestPkgDir(root, absFile) {
  let d = path.dirname(absFile);
  for (;;) {
    if (pkgJsonAt(d)) return d;
    if (d === root || !d.startsWith(root)) return null;
    d = path.dirname(d);
  }
}
// Is `pkg` declared in the nearest package.json (where = 'nearest') or one further up (where = 'ancestor')?
export function declaredWhere(root, absFile, pkg) {
  let d = path.dirname(absFile), first = true;
  for (;;) {
    const j = pkgJsonAt(d);
    if (j) {
      if (DEP_FIELDS.some(f => j[f] && Object.prototype.hasOwnProperty.call(j[f], pkg))) return first ? 'nearest' : 'ancestor';
      first = false;
    }
    if (d === root || !d.startsWith(root)) return null;
    d = path.dirname(d);
  }
}
export function installedAbove(root, absFile, pkg) {
  let d = path.dirname(absFile);
  for (;;) {
    if (fs.existsSync(path.join(d, 'node_modules', pkg))) return true;
    if (d === root || !d.startsWith(root)) return false;
    d = path.dirname(d);
  }
}
