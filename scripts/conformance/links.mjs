// links.mjs: which of the project's own packages an install links for an importing file.
// The oracle's install-free overlay links every workspace package into the root node_modules, which is what npm,
// Yarn classic and Bun do. pnpm links a package only where a package.json declares it (the lockfile's `link:` entries),
// plus, with public hoisting, the packages whose names match into the root. An import the oracle resolves only through
// a link that pnpm would not make is not a false error: after an install it is a copy in node_modules (`file:`,
// injected, or the registry version) or it fails.
import fs from 'node:fs';
import path from 'node:path';

// importer directory ('.' for the root) -> Map(name -> linked directory, relative to `dir`); null without `importers`.
function pnpmLock(dir) {
  let text;
  try { text = fs.readFileSync(path.join(dir, 'pnpm-lock.yaml'), 'utf8'); } catch { return null; }
  const links = new Map();
  const add = (importer, name, version) => {
    if (typeof version !== 'string' || !version.startsWith('link:')) return;
    if (!links.has(importer)) links.set(importer, new Map());
    links.get(importer).set(name, path.posix.normalize(path.posix.join(importer, version.slice(5))));
  };
  const SECTIONS = new Set(['dependencies', 'devDependencies', 'optionalDependencies']);
  let found = false;
  for (const doc of text.split('\n---')) {
    const body = doc.replace(/^---/, '').trimStart();
    if (body.startsWith('{')) {
      let json; try { json = JSON.parse(body.replace(/,(\s*[}\]])/g, '$1')); } catch { continue; }
      const importers = json.importers || json.projects;
      if (!importers) continue;
      found = true;
      for (const [importer, sections] of Object.entries(importers)) for (const s of SECTIONS) for (const [name, dep] of Object.entries(sections[s] || {})) add(importer, name, typeof dep === 'string' ? dep : dep && dep.version);
      continue;
    }
    let inside = false, importer = null, section = false, name = null;
    const unquote = s => s.trim().replace(/^['"]|['"]$/g, '');
    for (const line of body.split('\n')) {
      const t = line.trimStart(), indent = line.length - t.length;
      if (indent === 0 && t.trim()) { inside = t.trimEnd() === 'importers:'; found ||= inside; }
      const i = t.indexOf(':');
      if (!inside || i < 0) continue;
      const key = t.slice(0, i), value = t.slice(i + 1).trim();
      if (indent === 2) importer = unquote(key);
      else if (indent === 4) section = SECTIONS.has(key);
      else if (indent === 6) { name = unquote(key); if (section) add(importer, name, value); }
      else if (indent === 8 && key === 'version' && section) add(importer, name, value);
    }
  }
  return found ? { links, text } : null;
}

// pnpm's public hoisting of workspace packages into the root (hoistWorkspacePackages, on since pnpm 9).
function publicHoist(root, lock, ws) {
  const patterns = []; let workspacePackages = null, hoistedLinker = false;
  const unquote = s => s.trim().replace(/^['"]|['"]$/g, '');
  const set = (key, value) => {
    if ((key === 'shamefully-hoist' || key === 'shamefullyHoist') && value === 'true') patterns.push('*');
    else if (['public-hoist-pattern', 'public-hoist-pattern[]', 'publicHoistPattern'].includes(key) && value) patterns.push(value);
    else if (key === 'hoist-workspace-packages' || key === 'hoistWorkspacePackages') workspacePackages = value === 'true';
    else if (key === 'node-linker' || key === 'nodeLinker') hoistedLinker = value === 'hoisted';
  };
  const read = f => { try { return fs.readFileSync(path.join(root, f), 'utf8'); } catch { return ''; } };
  for (const line of read('.npmrc').split('\n')) { const i = line.indexOf('='); if (i > 0 && !/^\s*[#;]/.test(line)) set(line.slice(0, i).trim(), unquote(line.slice(i + 1))); }
  let list = '';
  for (const line of read('pnpm-workspace.yaml').split('\n')) {
    const code = line.split(' #')[0].trimEnd();
    const item = code.trimStart().startsWith('-') && list ? code.trimStart().slice(1) : null;
    if (item !== null) set(list, unquote(item));
    else if (/^[^\s#][^:]*:/.test(code)) { const i = code.indexOf(':'), key = code.slice(0, i), value = code.slice(i + 1).trim(); list = value ? '' : key; for (const v of value.replace(/^\[|\]$/g, '').split(',')) set(key, unquote(v)); }
    else if (code.trim()) list = '';
  }
  const version = Number((lock.text.match(/lockfileVersion['"]?:\s*['"]?(\d+)/) || [])[1] || 9);
  if (!patterns.length || hoistedLinker || !(workspacePackages ?? version >= 9)) return () => false;
  const re = p => new RegExp('^' + p.split('*').map(s => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('.*') + '$');
  const take = patterns.filter(p => !p.startsWith('!')).map(re), leave = patterns.filter(p => p.startsWith('!')).map(p => re(p.slice(1)));
  let rootPkg = {}; try { rootPkg = JSON.parse(read('package.json')); } catch { /* none */ }
  const declared = n => ['dependencies', 'devDependencies', 'optionalDependencies'].some(f => rootPkg[f] && n in rootPkg[f]);
  const installed = n => [`\n  ${n}@`, `\n  '${n}@`, `\n  /${n}@`, `\n  /${n}/`, `"${n}@`].some(k => lock.text.includes(k));
  return n => ws.byName.has(n) && take.some(r => r.test(n)) && !leave.some(r => r.test(n)) && !declared(n) && !installed(n);
}

// (fileRel, pkg) -> true | false: whether an install links the package for that file; null when the root is not a pnpm
// project with a lockfile (the overlay's root links are then what the package manager makes, or it is not known).
export function installLinks(root, ws) {
  const rootLock = pnpmLock(root);
  if (!rootLock) return () => null;
  const locks = new Map([['.', rootLock]]);
  const lockAt = d => { if (!locks.has(d)) locks.set(d, pnpmLock(path.join(root, d))); return locks.get(d); };
  const hoisted = publicHoist(root, rootLock, ws);
  const up = d => (d === '.' ? null : path.posix.dirname(d));
  return (fileRel, pkg) => {
    for (let d = path.posix.dirname(fileRel); d !== null; d = up(d)) {
      // the lockfile of every project at or above this directory
      for (let l = d; l !== null; l = up(l)) {
        const lock = lockAt(l);
        const target = lock ? lock.links.get(path.posix.relative(l, d) || '.')?.get(pkg) : undefined;
        if (target !== undefined && fs.existsSync(path.join(root, l, target))) return true;
      }
    }
    return hoisted(pkg);
  };
}
