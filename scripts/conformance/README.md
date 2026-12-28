# Conformance: detangle's import resolution against the TypeScript compiler

These scripts run detangle on real public projects and compare, import by import, what it resolves with what
the TypeScript compiler resolves. They are how the first-run numbers for the resolver changes after 0.4.0 were measured, and how
to check that a resolver change does not make them worse.

## What is compared

- **The reference.** One full `ts.Program` per tsconfig in the project: an import counts as resolved when the
  compiler resolves it to a file, or when an ambient `declare module` the program includes answers it. A file in
  no program is judged by Node's own resolution.
- **Two tiers.** *Fresh clone*: nothing installed. Only imports that need no install are judged (relative
  imports, tsconfig `paths`, the project's own workspace packages, ambient declarations). Imports of declared
  packages that are not installed are counted in their own column and are not errors of detangle, also where the
  project declares the module itself (`declare module`, or a folder of the package's name in `typeRoots`).
  *Installed*: the project's own package manager has run with lifecycle scripts off, so nothing is built.
- **False error.** An import detangle reports as `not-to-unresolvable` that the reference resolves.
  `falseErrorsNode10IgnoresExports` counts, inside the false errors, those where the importing program's module
  resolution is `node10`, the package has `exports`, and the reference took a file in the package that `exports` do
  not lead to: detangle follows `exports` there by decision, so one run gives the figure with and without them.
  A name that matches a `paths` pattern whose target is not there is among them when the program went on to the
  package's folder.
  A tsconfig that is not named `tsconfig.json`, that another one extends and that has no `files`, `include` or
  `references` of its own is not a program anybody compiles, so an import that only it resolves is not a false error:
  it is counted beside them (`falseErrorsBaseOnlyTsconfig`, listed under `baseOnlyTsconfig` in the result), and the sum
  of the two is the figure without this rule. An answer of any other program comes first, and answers saved by an
  older `oracle.mjs`, which did not record this, stay among the false errors.
- **True error.** Both leave the import unresolved. One case is counted here against the reference's answer
  (`trueErrorsImportsOutsideScope`): a `#` import in a file whose nearest `package.json` has no `imports`. Node
  fails it and so does the compiler's own lookup; a whole program can still answer it from what it kept for the
  same name in a directory further up.
  Another is a missing asset (`missingAssets`): the compiler takes `styles.css.d.ts` for a `styles.css` that is not
  built, which says what the import gives, not that the file is there. The reference's answer then counts as unresolved.
- **Different file.** Both resolve, to different files. Read these before accepting a change: the compiler
  often picks a package's type declarations where detangle picks the file that runs, which is right for a
  dependency graph; anything else is a bug.
  One case is an agreement, counted apart: an `exports` entry that names a file the compiler cannot load under a
  condition the importer's tsconfig sets (`"source": "./icons/*.svg"`), then a declaration (`"types"`). The
  compiler takes the declaration, detangle the file the entry names first, which is there.
- **Redirect source.** For an import of a referenced project whose output is not built, the compiler reads the
  project's source instead, and the reference records which file. detangle is held to that file: the same file is
  an agreement, counted apart (`agreeRedirectSource`); unresolved is a false error (class `project-reference`);
  another file is a different file.
- **Detangle only.** detangle resolves, the reference does not. Expected for a workspace package whose build
  output is absent (detangle resolves to its sources); otherwise a sign of over-resolution.
- **Not linked by an install.** On a fresh clone the reference sees every workspace package as linked into the
  root `node_modules`, which is what npm, Yarn classic and Bun do. pnpm links a package only where the lockfile
  has a `link:` for it, and with public hoisting the packages whose names match (`links.mjs`). An import the
  reference resolves only through a link pnpm would not make is not a false error: when a `package.json` declares
  the package it is counted with the declared packages that are not installed (after an install it is a copy or the
  registry version in `node_modules`), otherwise in its own column. The same goes for a declared package that a
  base tsconfig, run as a program with classic resolution, finds as a same-named file beside the importer.
- **Not judged.** Programs over the size cap (`--budget-sec`, 4,000 root files) and files that are not
  JavaScript or TypeScript. Never counted as correct. A tsconfig with `references` is run up to 40,000 root files:
  its program answers for the files of the projects it references too, so leaving it out turns imports that only
  it resolves into broken ones. When one is skipped all the same, no unresolved import of a workspace package in
  the project is judged.

A change must not hide a broken import. `seed.mjs` rewrites imports that both sides resolve into names that
cannot exist and checks that every one is reported.

## Running it

```sh
cd scripts/conformance && npm install          # TypeScript, for the reference
export CONFORMANCE_DIR=/somewhere/with/space   # default: target/conformance
./clone-corpus.sh                              # corpus.tsv: 258 projects at fixed commits, about 25 GB
./run-corpus.sh ../../target/release/detangle 3      # runs the compiler once per project and saves its answers
./remeasure.sh /path/to/another/detangle             # re-joins another binary against the saved answers
node totals.mjs detangle other-detangle              # totals per tier over the projects both labels have
node seed.mjs "$CONFORMANCE_DIR/corpus/<project>" workspace-package 25 --bin ../../target/release/detangle
```

A result is labelled by the binary's file name, so give each build its own name. `installed-diff.sh <old> <new>`
lists every finding added or removed on installed copies under `$CONFORMANCE_DIR/installed/`.

## Held-out projects

`heldout.txt` lists projects that must not be cloned, run or looked at while resolver work is under way;
`lib.mjs` refuses them. They are measured once, at the end, by someone who did not do the work
(`HELDOUT_CHECK=final-check-agent-only`), and then move to `heldout-used.txt` and a new list is frozen.

All four lists frozen so far have been used and are in `heldout-used.txt`; `heldout.txt` is empty until the next
one is frozen. False errors on fresh clones, each list measured once:

| list | projects | imports | 0.4.0 | branch | planted breaks reported |
|---|---|---|---|---|---|
| first (branch at `8ad0ef1`) | 9 | 119,192 | 14,041 | 1,119 | 703 of 703 |
| second (branch at `b08cf2f`) | 10 | 80,627 | 3,295 | 33 | 529 of 529 |
| third (branch at `cbb0b90`) | 10 | 131,731 | 6,308 | 170 | 569 of 569 |
| fourth (branch at `eb96e37`) | 10 | 111,891 | 7,876 | 359 | 631 of 631 |

The first three rows were made by a checker that did not judge imports the compiler redirects to a referenced
project's source, so they are too low. The third list run again with the current checker: 11,324 with 0.4.0 and
4,715 with the branch as it was checked, 4,507 of the difference in remotion.

The fourth: 13 of the 359 are `node10`. The other 346 are all in one project, and every answer comes from a
`tsconfig.base.json` that other tsconfigs only extend; the files' own tsconfigs or Node do not resolve them (13 could
not be judged). The check also found real misses that are not in the count: path aliases inside `.vue` files, and
installed packages that name their types in `typings`. It found 56 broken or wrong imports that 0.4.0 reported and the
branch did not, 51 imports of declared, uninstalled packages answered by a local `declare module`, and a scan more
than 25% slower than 0.4.0 on 6 of the 10 projects.

Of the 33, 22 are real: JavaScript importers of a workspace package behind a tsconfig custom condition (19)
and a package importing itself by name (3). The second check also found two broken imports on an installed
copy that the branch had stopped reporting (a workspace link pointing at unbuilt output); that is fixed after
the check and covered by a test, and not measured on untouched projects.

The third check also found: a scan that took 79 s instead of 0.9 s on a monorepo whose projects reference each
other (fixed after the check), a declared scheme (`declare module "url:*"`) hiding a missing relative file
(fixed after the check), and 554 imports that resolve on a fresh clone where neither Node nor the compiler
resolves them before a build: a workspace package's subpath taken from the file of that name in its folder when
its `exports` lead nowhere, as an installed project already resolves it. Whether to follow `exports` strictly
there is open. The 170 left are all in one project (a `types` list TypeScript falls through, and the `source`
condition for files outside the tsconfig that sets it).
