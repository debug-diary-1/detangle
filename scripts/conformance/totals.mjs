#!/usr/bin/env node
// totals.mjs <labelA> [labelB] : per-tier totals over the projects that have a result for every label given.
import fs from 'node:fs'; import path from 'node:path';
import { JOB_DIR } from './lib.mjs';
const labels = process.argv.slice(2); const dir = path.join(JOB_DIR, 'results');
const load = l => { const m = new Map(); for (const f of fs.readdirSync(dir)) { if (!f.endsWith(`.${l}.json`)) continue; let r; try { r = JSON.parse(fs.readFileSync(path.join(dir, f), 'utf8')); } catch { continue; } if (r.counts) m.set(`${r.project}|${r.tier}`, r); } return m; };
const sets = labels.map(load);
const keys = [...sets[0].keys()].filter(k => sets.every(s => s.has(k)));
for (const tier of ['install-free', 'installed']) {
  const ks = keys.filter(k => k.endsWith('|' + tier));
  console.log(`\n== ${tier}: ${ks.length} projects in common`);
  labels.forEach((l, i) => {
    const t = {}; const cls = {}; let exit0 = 0, errs = 0, unres = 0;
    for (const k of ks) { const r = sets[i].get(k); for (const [a, b] of Object.entries(r.counts)) if (typeof b === 'number') t[a] = (t[a] || 0) + b; for (const f of r.falseErrors || []) cls[f.class] = (cls[f.class] || 0) + 1;
      if (r.detangleExit === 0) exit0++; for (const [a, b] of Object.entries(r.detangleRules || {})) if (/\(error\)/.test(a)) { errs += b; if (a.startsWith('not-to-unresolvable')) unres += b; } }
    console.log(l, JSON.stringify({ imports: t.importsTotal, agree: (t.agree || 0) + (t.agreeAmbient || 0), agreeRedirectSource: t.agreeRedirectSource || 0, disagree: t.disagree, falseErrors: t.falseErrors, falseErrorsNode10IgnoresExports: t.falseErrorsNode10IgnoresExports || 0, falseErrorsBaseOnlyTsconfig: t.falseErrorsBaseOnlyTsconfig || 0, detangleOnly: t.detangleOnly, trueErrors: t.trueErrors, missingAssets: t.missingAssets || 0, bothUnresolvedNoProgram: t.bothUnresolvedNoProgram, declaredNotInstalled: t.declaredNotInstalledDetUnresolved, notLinkedByInstall: t.notLinkedByInstall || 0, unjudged: t.unjudged, errorsAllRules: errs, unresolvableErrors: unres, exit0 }));
    console.log('  classes', JSON.stringify(Object.fromEntries(Object.entries(cls).sort((a, b) => b[1] - a[1]))));
  });
}
