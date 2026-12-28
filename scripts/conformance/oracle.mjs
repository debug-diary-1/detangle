#!/usr/bin/env node
// oracle.mjs <project-dir> [--installed] [--out file.jsonl] [--max-files 4000] [--max-files-references 40000] [--budget-sec 900]
// What does TypeScript (as a full program per tsconfig), and failing that Node, say about every import specifier?
// Output: JSON lines {file, specifier, oracle, status, target, tsconfig, kind, via, reason, ...}
//   redirectSource: the import resolves to output of a referenced project, and the program reads this source file for it
//   node10IgnoresExports: the program's module resolution is node10, the package has `exports`, and they do not lead to
//     the file the program took
//   baseOnly: only a tsconfig that others extend and nobody compiles with (`baseOnlyTsconfigs`) gave this answer
//   oracle: ts | node | noconfig (TS bundler resolution with no tsconfig, for files in no program) | disk | none
//   status: file | package | ambient | builtin | unresolved | unjudged
import ts from 'typescript';
import fs from 'node:fs';
import path from 'node:path';
import { createRequire, isBuiltin } from 'node:module';
import {
  parseArgs, guardHeldOut, listFiles, workspacePackages, pkgNameOf, specKind, SRC_RE, readJson, baseOnlyTsconfigs,
  nearestPkgDir, declaredWhere, installedAbove,
} from './lib.mjs';

const { pos, flags } = parseArgs(process.argv.slice(2), ['--out', '--max-files', '--max-files-references', '--budget-sec']);
if (!pos[0]) { console.error('usage: oracle.mjs <project-dir> [--installed] [--out f] [--max-files n] [--budget-sec n]'); process.exit(2); }
const root = fs.realpathSync(path.resolve(pos[0]));
guardHeldOut(root);
const installed = !!flags.installed;
const MAX_FILES = Number(flags['max-files'] || 4000);
// A program with `references` reads the sources of the projects it references, and answers for their files too: left
// out, the imports it alone resolves would count as broken. So its size is capped far higher.
const MAX_FILES_REFERENCES = Math.max(MAX_FILES, Number(flags['max-files-references'] || 40000));
const BUDGET_MS = Number(flags['budget-sec'] || 900) * 1000;
const t0 = Date.now();
const log = (...a) => console.error('[oracle]', ...a);
const rel = p => path.relative(root, p).split(path.sep).join('/');

const files = listFiles(root);
const ws = workspacePackages(root, files);
log(`ts ${ts.version}; ${root}; tier=${installed ? 'installed' : 'install-free'}; ${files.length} files; ${ws.byName.size} workspace packages`);

// ---- install-free overlay: pretend node_modules/<workspace-package> is linked to the package directory -------------
function mapPath(p) {
  const i = p.lastIndexOf('/node_modules/');
  if (i < 0 || !p.startsWith(root)) return p;
  const rest = p.slice(i + 14);
  const name = pkgNameOf(rest);
  const dir = ws.byName.get(name);
  if (dir === undefined) return p;
  return path.join(root, dir) + rest.slice(name.length);
}
const wsScopes = new Set([...ws.byName.keys()].filter(n => n.startsWith('@')).map(n => root + '/node_modules/' + n.split('/')[0]));
function overlay(host) {
  if (installed || ws.byName.size === 0) return host;
  const { fileExists, readFile, directoryExists, realpath, getDirectories } = host;
  // TypeScript skips a node_modules folder that does not exist, so the root one (and its @scope folders) must "exist"
  const dirExists = p => { const q = p.replace(/\/$/, ''); return q === root + '/node_modules' || wsScopes.has(q) || directoryExists.call(host, mapPath(p)); };
  host.fileExists = p => fileExists.call(host, mapPath(p));
  host.readFile = (p, e) => readFile.call(host, mapPath(p), e);
  if (directoryExists) host.directoryExists = dirExists;
  if (getDirectories) host.getDirectories = p => getDirectories.call(host, mapPath(p));
  host.realpath = p => (realpath ? realpath.call(host, mapPath(p)) : mapPath(p));
  return host;
}

const resolveHost = overlay({ ...ts.sys });
const realCache = new Map();
function real(p) {
  let r = realCache.get(p);
  if (r === undefined) { try { r = fs.realpathSync(p); } catch { r = p; } realCache.set(p, r); }
  return r;
}
function typesToPkg(name) {
  if (!name.startsWith('@types/')) return name;
  const n = name.slice(7);
  return n.includes('__') ? '@' + n.replace('__', '/') : n;
}
function describeResolved(fileName, packageIdName) {
  const r = real(mapPath(fileName));
  const i = r.lastIndexOf('/node_modules/');
  if (i >= 0) {
    const raw = pkgNameOf(r.slice(i + 14));
    return { status: 'package', target: typesToPkg(packageIdName && !r.includes('/node_modules/@types/') ? pkgNameOf(packageIdName) : raw), resolvedFile: r.startsWith(root) ? rel(r) : r, typesOnly: raw.startsWith('@types/') };
  }
  if (!r.startsWith(root + '/')) return { status: 'package', target: '(outside project) ' + r, resolvedFile: r };
  return { status: 'file', target: rel(r) };
}
// The source file a program reads in place of `fileName`, output of a project it references ("source of project
// reference redirect"): the program's own answer, never worked out here. Null when the file is not such output.
const DTS_RE = /\.d\.[cm]?ts$/;
const canonical = f => (ts.sys.useCaseSensitiveFileNames ? f : f.toLowerCase());
function redirectSource(program, fileName) {
  if (!DTS_RE.test(fileName)) return null;
  let sf;
  try { sf = program.getSourceFile(fileName); } catch { sf = undefined; }
  // a declaration file standing for another declaration file is a package met twice, not a project reference
  if (!sf || sf.fileName === fileName || DTS_RE.test(sf.fileName)) return null;
  if (typeof program.getRedirectFromOutput === 'function' && typeof ts.toPath === 'function') {
    let r;
    try { r = program.getRedirectFromOutput(ts.toPath(fileName, program.getCurrentDirectory(), canonical)); } catch { r = undefined; }
    if (!r || !r.source || real(r.source) !== real(sf.fileName)) return null;
  }
  const src = real(sf.fileName);
  return src.startsWith(root + '/') ? rel(src) : null;
}
// Does the package `spec` names, found above the file `resolved`, have `exports`?
const exportsCache = new Map();
function packageHasExports(resolved, spec) {
  const pkg = pkgNameOf(spec);
  for (let d = path.dirname(resolved); d.startsWith(root); d = path.dirname(d)) {
    let v = exportsCache.get(d);
    if (v === undefined) { const j = readJson(path.join(d, 'package.json')); v = j ? { name: j.name, exports: j.exports != null } : null; exportsCache.set(d, v); }
    if (v && v.name === pkg) return v.exports;
    if (d === root) break;
  }
  return false;
}
// A node10 program does not read `exports`. True when the file it took for `spec` is one the package's `exports` do not
// lead to: the same import resolved with the program's options under a resolution that reads `exports`, as an
// `import` and as a `require`, comes to another file or to none.
// A name that matches a `paths` pattern is tested like any other: the pattern's target may not be there, and the
// program then goes on to the package's folder. The other resolution has the same `paths`, so an answer that did
// come through them is the same under both and is not marked.
function ignoresExports(spec, containingFile, options, resolved) {
  if (!packageHasExports(resolved, spec)) return false;
  const alt = { ...options, moduleResolution: ts.ModuleResolutionKind.Bundler };
  for (const mode of [ts.ModuleKind.ESNext, ts.ModuleKind.CommonJS]) {
    let rm;
    try { rm = ts.resolveModuleName(spec, containingFile, alt, resolveHost, undefined, undefined, mode).resolvedModule; } catch { rm = undefined; }
    if (rm && real(mapPath(rm.resolvedFileName)) === resolved) return false;
  }
  return true;
}
function pathsMatch(options, spec) {
  for (const k of Object.keys(options.paths || {})) {
    const s = k.indexOf('*');
    if (s < 0 ? k === spec : (spec.length >= k.length - 1 && spec.startsWith(k.slice(0, s)) && spec.endsWith(k.slice(s + 1)))) return k;
  }
  return null;
}

// ---- results --------------------------------------------------------------------------------------------------------
const RANK = { file: 5, package: 5, builtin: 5, ambient: 4, unresolved: 2, unjudged: 1 };
const best = new Map(); // file\0spec -> row
function offer(row) {
  const k = row.file + '\0' + row.specifier;
  const cur = best.get(k);
  // Of two answers as good, the one of a program somebody compiles stands.
  if (!cur || RANK[row.status] > RANK[cur.status] || (RANK[row.status] === RANK[cur.status] && cur.baseOnly && !row.baseOnly)) best.set(k, row);
}
const inProgram = new Set();   // files seen in some program somebody compiles
const fileCfg = new Map();     // file -> {options, cfgRel, dirty} of a program that contains it (a clean one if any)
const inSkipped = new Map();   // file -> reason, for files whose tsconfig was skipped
const skipped = [];            // {tsconfig, reason}
const configInfo = [];

// ---- source file cache (lib + node_modules declarations are shared between programs) ----------------------------------
const sfCache = new Map();
function cachingHost(options) {
  const host = ts.createCompilerHost(options, true);
  const orig = host.getSourceFile;
  host.getSourceFile = (fileName, lvo, onError, shouldCreate) => {
    if (!fileName.includes('/node_modules/')) return orig.call(host, fileName, lvo, onError, shouldCreate);
    const o = typeof lvo === 'object' ? lvo : { languageVersion: lvo };
    const key = `${fileName}|${o.languageVersion}|${o.impliedNodeFormat}|${options.moduleDetection}|${options.jsx}|${options.module}`;
    let sf = sfCache.get(key);
    if (!sf) { sf = orig.call(host, fileName, lvo, onError, shouldCreate); if (sf) sfCache.set(key, sf); }
    return sf;
  };
  host.useSourceOfProjectReferenceRedirect = () => true;
  return overlay(host);
}

// ---- 1. one program per tsconfig ---------------------------------------------------------------------------------------
const queue = files.filter(f => /(^|\/)tsconfig[^/]*\.json$/.test(f)).map(f => path.join(root, f));
const seenCfg = new Set(queue);
const baseOnly = baseOnlyTsconfigs(root, queue.map(rel), ws, f => ts.readConfigFile(f, ts.sys.readFile).config);
let nPrograms = 0;
for (let qi = 0; qi < queue.length; qi++) {
  const cfg = queue[qi];
  const cfgRel = rel(cfg);
  const fatal = [];
  let parsed;
  try {
    parsed = ts.getParsedCommandLineOfConfigFile(cfg, {}, overlay({ ...ts.sys, onUnRecoverableConfigFileDiagnostic: d => fatal.push(d) }));
  } catch (e) { skipped.push({ tsconfig: cfgRel, reason: 'config parse threw: ' + e.message }); continue; }
  if (!parsed) { skipped.push({ tsconfig: cfgRel, reason: 'unreadable config: ' + fatal.map(d => ts.flattenDiagnosticMessageText(d.messageText, ' ')).join('; ').slice(0, 200) }); continue; }
  for (const r of parsed.projectReferences || []) {
    let p = r.path;
    try { if (fs.statSync(p).isDirectory()) p = path.join(p, 'tsconfig.json'); } catch { if (!p.endsWith('.json')) p += '.json'; }
    if (p.startsWith(root + '/') && !p.includes('/node_modules/') && fs.existsSync(p) && !seenCfg.has(p)) { seenCfg.add(p); queue.push(p); }
  }
  const cfgErrors = parsed.errors.filter(e => e.code !== 18003).map(e => `TS${e.code}: ${ts.flattenDiagnosticMessageText(e.messageText, ' ').slice(0, 160)}`);
  const dirty = cfgErrors.length > 0;
  const own = parsed.fileNames.filter(f => f.startsWith(root + '/'));
  if (own.length === 0) { skipped.push({ tsconfig: cfgRel, reason: 'no files of its own' }); continue; }
  const references = (parsed.projectReferences || []).length > 0;
  const skip = reason => { skipped.push({ tsconfig: cfgRel, reason, files: own.length, ...(references && { references }) }); for (const f of own) if (!inSkipped.has(rel(f))) inSkipped.set(rel(f), reason); };
  const cap = references ? MAX_FILES_REFERENCES : MAX_FILES;
  if (parsed.fileNames.length > cap) { skip(`over the file cap: ${parsed.fileNames.length} root files > ${cap}`); continue; }
  if (Date.now() - t0 > BUDGET_MS) { skip(`time budget of ${BUDGET_MS / 1000}s used up`); continue; }
  const tp = Date.now();
  let program, checker = null;
  try {
    const options = { ...parsed.options, noEmit: true, skipLibCheck: true };
    program = ts.createProgram({ rootNames: parsed.fileNames, options, projectReferences: parsed.projectReferences, host: cachingHost(options), configFileParsingDiagnostics: parsed.errors });
  } catch (e) { skip('createProgram threw: ' + String(e.message).slice(0, 200)); continue; }
  nPrograms++;
  const options = program.getCompilerOptions();
  const hasReferences = (program.getResolvedProjectReferences() || []).length > 0;
  // the resolution in effect: unset, it follows `module`
  const resolution = ts.ModuleResolutionKind[ts.getEmitModuleResolutionKind(options)];
  let nSpec = 0, nFiles = 0;
  for (const sf of program.getSourceFiles()) {
    const fn = real(sf.fileName);
    if (!fn.startsWith(root + '/') || fn.includes('/node_modules/')) continue;
    if (program.isSourceFileDefaultLibrary(sf)) continue;
    const file = rel(fn);
    if (!baseOnly.has(cfgRel)) inProgram.add(file);
    if (!baseOnly.has(cfgRel) && (!fileCfg.has(file) || (fileCfg.get(file).dirty && !dirty))) fileCfg.set(file, { options, cfgRel, dirty });
    nFiles++;
    for (const node of sf.imports || []) {
      if (node.pos < 0 || typeof node.text !== 'string') continue; // synthesized (tslib, jsx runtime)
      const spec = node.text;
      nSpec++;
      const row = { file, specifier: spec, oracle: 'ts', status: 'unresolved', target: null, tsconfig: cfgRel, kind: specKind(spec) };
      if (dirty) row.dirtyConfig = true;
      if (baseOnly.has(cfgRel)) row.baseOnly = true;
      // `import "x"` with no bindings: TypeScript reports no TS2307 for it unless noUncheckedSideEffectImports is on
      if (node.parent && node.parent.kind === ts.SyntaxKind.ImportDeclaration && !node.parent.importClause && !options.noUncheckedSideEffectImports) row.sideEffectOnly = true;
      const pm = pathsMatch(options, spec);
      if (pm) row.paths = pm;
      let rm;
      try { rm = program.getResolvedModuleFromModuleSpecifier(node, sf)?.resolvedModule; } catch { rm = undefined; }
      if (rm) {
        Object.assign(row, describeResolved(rm.resolvedFileName, rm.packageId && rm.packageId.name));
        row.via = row.kind === 'relative' ? 'relative' : pm && row.status === 'file' ? 'paths' : row.status === 'package' ? 'node_modules'
          : ws.byName.has(pkgNameOf(spec)) ? 'workspace' : options.baseUrl ? 'baseUrl' : 'other';
        if (row.status === 'file' && hasReferences) { const src = redirectSource(program, rm.resolvedFileName); if (src) row.redirectSource = src; }
        if (row.status === 'file' && resolution === 'Node10' && row.kind === 'bare' && !row.redirectSource && ignoresExports(spec, sf.fileName, options, real(mapPath(rm.resolvedFileName)))) row.node10IgnoresExports = true;
      } else {
        let sym;
        try { checker = checker || program.getTypeChecker(); sym = checker.getSymbolAtLocation(node); } catch { sym = undefined; }
        const decl = sym && sym.declarations && sym.declarations[0];
        if (decl) {
          const df = real(decl.getSourceFile().fileName);
          row.status = 'ambient';
          row.target = (df.startsWith(root + '/') ? rel(df) : df) + ' :: declare module ' + sym.name;
          row.via = 'ambient';
        }
      }
      offer(row);
    }
  }
  configInfo.push({ tsconfig: cfgRel, resolution, files: nFiles, specifiers: nSpec, ms: Date.now() - tp, errors: cfgErrors });
  if (dirty) log(`config errors in ${cfgRel}: ${cfgErrors.slice(0, 2).join(' | ')}`);
  program = null; checker = null;
  if (sfCache.size > 60000) sfCache.clear();
}
for (const s of skipped) log(`SKIPPED ${s.tsconfig}: ${s.reason}`);
log(`${nPrograms} programs, ${skipped.length} tsconfigs skipped, ${inProgram.size} files in a program, ${best.size} (file, specifier) pairs, ${((Date.now() - t0) / 1000).toFixed(1)}s`);

// ---- 2. files in no program: Node's resolution, then TS bundler resolution with no tsconfig ---------------------------
const noCfgOptions = { moduleResolution: ts.ModuleResolutionKind.Bundler, module: ts.ModuleKind.ESNext, allowJs: true, resolveJsonModule: true, customConditions: ['import', 'node'] };
const noCfgHost = resolveHost;
const noCfgCache = ts.createModuleResolutionCache(root, x => x, noCfgOptions);
let nFallbackFiles = 0, nRequireRows = 0;
for (const f of files) {
  if (!SRC_RE.test(f)) continue;
  const abs = path.join(root, f);
  let text;
  try { text = fs.readFileSync(abs, 'utf8'); } catch { continue; }
  const prog = inProgram.has(f);
  // A file in a program: the program's import list has no `require()` calls in TypeScript files. Pick those up here.
  if (prog && !/\brequire\s*\(/.test(text)) continue;
  if (!prog) nFallbackFiles++;
  let info;
  try { info = ts.preProcessFile(text, true, true); } catch { continue; }
  let req = null;
  const seen = new Set();
  for (const imp of info.importedFiles) {
    const spec = imp.fileName;
    if (seen.has(spec)) continue;
    seen.add(spec);
    if (prog && best.has(f + '\0' + spec)) continue;
    const row = { file: f, specifier: spec, oracle: 'none', status: 'unresolved', target: null, tsconfig: null, kind: specKind(spec) };
    if (inSkipped.has(f) && !prog) row.skippedTsconfig = inSkipped.get(f);
    if (row.kind === 'url') { offer(row); continue; }
    if (prog) {
      // No program answer exists for this call; use the compiler's resolver with the program's own options.
      const fc = fileCfg.get(f);
      nRequireRows++;
      row.oracle = 'ts'; row.tsconfig = fc.cfgRel; row.requireCall = true;
      if (fc.dirty) row.dirtyConfig = true;
      const pm = pathsMatch(fc.options, spec);
      if (pm) row.paths = pm;
      let rm;
      try { rm = ts.resolveModuleName(spec, abs, fc.options, noCfgHost).resolvedModule; } catch { rm = undefined; }
      if (rm) {
        Object.assign(row, describeResolved(rm.resolvedFileName, rm.packageId && rm.packageId.name));
        row.via = row.kind === 'relative' ? 'relative' : pm && row.status === 'file' ? 'paths' : row.status === 'package' ? 'node_modules' : ws.byName.has(pkgNameOf(spec)) ? 'workspace' : 'other';
      } else if (row.kind === 'bare') row.requireUnresolved = true;
      offer(row);
      continue;
    }
    let r = null;
    // Node cannot run an extensionless import written in a TypeScript file (it tries .js/.json/.node only), so for a
    // TypeScript importer a relative specifier goes to the TypeScript-aware resolver below first.
    const tsImporter = /\.[cm]?tsx?$/.test(f) && row.kind === 'relative';
    if (!tsImporter) { try { req = req || createRequire(abs); r = req.resolve(spec); } catch { r = null; } }
    if (r !== null) {
      row.oracle = 'node';
      if (!path.isAbsolute(r)) { row.status = 'builtin'; row.target = r; }
      else {
        Object.assign(row, describeResolved(r)); row.via = row.kind === 'relative' ? 'relative' : 'node_modules';
        if (row.kind === 'bare') {
          // createRequire answers with `require` conditions; also record the answer under `import` conditions
          let alt;
          try { alt = ts.resolveModuleName(spec, abs, noCfgOptions, noCfgHost, noCfgCache).resolvedModule; } catch { alt = undefined; }
          if (alt) { const d = describeResolved(alt.resolvedFileName); if (d.target !== row.target) row.altTarget = d.target; }
        }
      }
    } else {
      let rm;
      try { rm = ts.resolveModuleName(spec, abs, noCfgOptions, noCfgHost, noCfgCache).resolvedModule; } catch { rm = undefined; }
      if (rm) {
        row.oracle = 'noconfig';
        Object.assign(row, describeResolved(rm.resolvedFileName, rm.packageId && rm.packageId.name));
        row.via = row.kind === 'relative' ? 'relative' : row.status === 'package' ? 'node_modules' : ws.byName.has(pkgNameOf(spec)) ? 'workspace' : 'other';
      } else row.oracle = 'node';
    }
    offer(row);
  }
}
log(`${nFallbackFiles} source files in no program judged by Node / no-config resolution; ${nRequireRows} require() specifiers in program files judged by resolveModuleName`);

// ---- 3. what an unresolved answer is allowed to mean -------------------------------------------------------------------
// A skipped program with `references` could have held any file of the projects it references and taken its imports of
// a workspace package to their sources: nothing here can say such an import is broken.
const skippedReferences = skipped.filter(s => s.references).map(s => s.tsconfig);
const existsCache = new Map();
const isFile = p => { let v = existsCache.get(p); if (v === undefined) { try { v = fs.statSync(p).isFile(); } catch { v = false; } existsCache.set(p, v); } return v; };
const out = [];
const counts = {};
for (const row of best.values()) {
  const abs = path.join(root, row.file);
  const spec = row.specifier;
  if (row.kind === 'bare') {
    row.pkg = pkgNameOf(spec);
    if (ws.byName.has(row.pkg)) row.workspace = true;
  }
  if (row.status === 'unresolved' || row.status === 'ambient') {
    if (row.kind === 'relative') {
      const p = path.resolve(path.dirname(abs), spec.replace(/[?#].*$/, ''));
      if (isFile(p)) {
        if (row.status === 'unresolved') { row.status = 'file'; row.oracle = 'disk'; row.target = rel(p); row.via = 'file-on-disk'; }
        else row.disk = rel(p);
      } else if (row.status === 'unresolved' && /[?#]/.test(spec)) {
        // bundler convention (Vite, webpack): the query is not part of the path; resolve the rest as usual
        let rm;
        try { rm = ts.resolveModuleName(spec.replace(/[?#].*$/, ''), abs, noCfgOptions, noCfgHost, noCfgCache).resolvedModule; } catch { rm = undefined; }
        if (rm) { Object.assign(row, describeResolved(rm.resolvedFileName)); row.oracle = 'disk'; row.via = 'query-stripped'; }
      }
    }
  }
  if (row.status === 'unresolved') {
    if (row.kind === 'bare' && isBuiltin(spec)) { row.status = 'builtin'; row.target = spec; row.oracle = 'node'; }
    else if (row.kind === 'url') { row.status = 'unjudged'; row.reason = 'url-import'; }
    else if (row.kind === 'absolute') { row.status = 'unjudged'; row.reason = 'root-absolute (bundler root convention, not judged)'; }
    else if (row.kind === 'bare') {
      const declared = declaredWhere(root, abs, row.pkg);
      if (declared) row.declared = declared;
      if (row.requireUnresolved && !row.dirtyConfig && !row.workspace) { row.status = 'unjudged'; row.reason = declared && !installed ? 'declared-not-installed' : 'require-call-in-ts-file (no program answer; ambient declarations not consulted)'; }
      else if (row.dirtyConfig || row.skippedTsconfig) { row.status = 'unjudged'; row.reason = row.dirtyConfig ? 'tsconfig-has-errors' : 'tsconfig-skipped'; }
      else if (row.workspace && skippedReferences.length) { row.status = 'unjudged'; row.reason = 'tsconfig-with-references-skipped'; row.skippedTsconfig = skippedReferences[0]; }
      else if (row.workspace) { row.reason = 'workspace package entry not found (unbuilt output or no matching export)'; }
      else if (!installed) {
        row.status = 'unjudged';
        row.reason = declared ? 'declared-not-installed' : 'bare-undeclared-install-free';
      } else {
        const pd = nearestPkgDir(root, abs);
        const pdRel = pd ? rel(pd) : '';
        const subprojectInstalled = !pd || pd === root || ws.dirs.has(pdRel) || fs.existsSync(path.join(pd, 'node_modules'));
        if (!subprojectInstalled) { row.status = 'unjudged'; row.reason = 'subproject-not-installed'; }
        else if (declared && !installedAbove(root, abs, row.pkg)) { row.status = 'unjudged'; row.reason = 'declared-not-installed'; }
      }
    }
  }
  if (row.status === 'unresolved' && row.oracle === 'ts' && !row.requireCall) row.diagnostic = row.sideEffectOnly ? 'none (side-effect import: unresolved but not reported by tsc)' : 'TS2307';
  counts[row.oracle + '/' + row.status] = (counts[row.oracle + '/' + row.status] || 0) + 1;
  out.push(row);
}
out.sort((a, b) => (a.file < b.file ? -1 : a.file > b.file ? 1 : a.specifier < b.specifier ? -1 : a.specifier > b.specifier ? 1 : 0));
const meta = { meta: true, root, tier: installed ? 'installed' : 'install-free', ts: ts.version, programs: nPrograms, baseOnlyTsconfigs: [...baseOnly], skipped, configs: configInfo, fallbackFiles: nFallbackFiles, counts, seconds: (Date.now() - t0) / 1000 };
const lines = [JSON.stringify(meta), ...out.map(r => JSON.stringify(r))].join('\n') + '\n';
if (flags.out) { fs.mkdirSync(path.dirname(path.resolve(flags.out)), { recursive: true }); fs.writeFileSync(flags.out, lines); } else process.stdout.write(lines);
log('counts', JSON.stringify(counts), `total ${((Date.now() - t0) / 1000).toFixed(1)}s`);
