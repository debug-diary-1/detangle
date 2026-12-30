# detangle reference

Everything detangle does, in detail. For installation and a quick start, see the [README](../README.md) or the [website](https://debug-diary-1.github.io/detangle/).

## Usage

```sh
detangle                        # interactive explorer; rebuilds live as you edit
detangle watch                  # re-run the rules on every change
detangle check                  # run the rules; exit 1 on errors (CI)
detangle check -f github        # GitHub Actions annotations on the PR, on the import's line
detangle check -f markdown      # summary + details for a PR comment or job summary
detangle check -f teamcity      # TeamCity inspections (also: -f azure for Azure DevOps)
detangle check --strict         # also fail on warnings
detangle report --open          # self-contained HTML report
detangle stats                  # overview + hotspots
detangle why src/app.ts lodash  # shortest import chain from A to B
detangle affected --since origin/main --filter '\.test\.ts$'   # tests to run
detangle affected --since origin/main --why                    # shortest import explanations
detangle affected --since origin/main -f json                  # versioned evidence report
detangle graph -f mermaid --collapse 2 > deps.mmd               # architecture diagram
detangle graph -f dot --focus 'features/cart' | dot -Tsvg > cart.svg
detangle graph --focus 'cart' --focus-depth 2 --highlight 'api/'   # two steps out, api modules marked
detangle graph --reaches 'src/db/' -f mermaid                       # everything that depends on db
detangle graph --collapse '^packages/[^/]+/' -f mermaid             # one node per package
detangle graph --from 'src/main\.ts$' --max-depth 2                 # what the entry imports, 2 steps deep
detangle graph -f d2 > deps.d2; detangle graph -f csv > matrix.csv    # D2 diagram, adjacency matrix
detangle fix                    # rewrite imports to remove cycles; kept only if type-check and tests pass
detangle fix --dry-run --diff   # show what it would change; the project's files are only read
detangle init                   # write a starter detangle.toml
detangle init --infer           # the starter, plus rules for the layers the code already follows
```

The project root is the nearest ancestor containing `detangle.toml`, or else `package.json`. Pointing detangle at a subdirectory scans only that subdirectory, and paths are still reported relative to the root.

`affected --since <ref>` takes the changes since the branch left `<ref>` (their merge-base), so commits that landed on `<ref>` afterwards don't count, up to the working tree: committed, staged and unstaged changes, and untracked files git doesn't ignore. It prints the changed modules and everything that imports them, directly or not. Deleted files and changed config files (package.json, lockfiles, tsconfigs, bundler configs, detangle.toml) are listed on stderr but not followed: files that still import a deleted one, and modules a config change affects, aren't found. In CI, the merge-base needs history: with actions/checkout, set `fetch-depth: 0`.

`affected --why` prints one shortest import chain from each affected module to a changed input, for example `src/app.test.ts → src/app.ts → src/date.ts (changed)`. Arrows mean imports; a changed module has a zero-hop explanation. Ties are deterministic, duplicate inputs share a seed, and `--filter` selects the displayed results after traversal, keeping intermediate modules in their explanations. Represented type-only imports, literal dynamic imports, and imported resources such as CSS and ordinary JSON participate. Paths containing whitespace, control characters or arrow separators are quoted and escaped.

With `--why`, stderr also identifies the analysis root, output filter, active graph restrictions, and applicable limitations with stable codes. Restrictions include nonempty `exclude_path`, `include_only`, and `do_not_follow` patterns, and enabled `ignore_type_only` and `exclude_dynamic` options; these can hide dependency chains. This is current-graph static dependency reachability: deleted historical edges, configuration-wide effects and runtime-computed relationships are not reconstructed. Unmatched inputs, unresolved imports and parse errors are reported when known. Empty results with limitations still exit successfully; invalid filters, Git references or analysis failures exit nonzero. Git paths that are not UTF-8 produce an actionable error in explanation mode. The default command keeps its path-only output and existing diagnostics.

`affected --format json` (or `-f json`) writes exactly one version-1 JSON document to stdout. JSON always includes explanations; adding `--why` produces the same report. `--format text` is the default. Human diagnostics stay on stderr. Successful empty reports include empty `inputs` and `affected` arrays and zero counts where appropriate. Fatal errors exit nonzero without a successful JSON report; non-UTF-8 Git paths are rejected in JSON and explanation modes.

The JSON fields are:

| Field | Contents |
| --- | --- |
| `schemaVersion` | `1` |
| `comparison` | `mode` (`explicit` or `merge-base-to-worktree`), `requestedReference`, `resolvedBase`, and `head`; Git values are null in explicit mode. The base and HEAD identify the comparison used during input discovery. |
| `scope` | Absolute analysis `root`, `basis: "current-graph"`, active `graphRestrictions` by option name, and `outputFilter` (null when absent). Restriction values are regex strings for `exclude_path`, `include_only`, and `do_not_follow`, or boolean `true` for enabled `ignore_type_only` and `exclude_dynamic`. Empty patterns and disabled booleans are omitted. |
| `inputs` | Sorted, distinct reported `path` records with boolean `origins.explicit` and `origins.git`, `classification` (`module`, `deleted`, `configuration`, or `unmatched`), matched `module` or null, and `deleted` (true only when Git reports deletion). Configuration classification takes precedence; a deleted configuration still has `deleted: true`. |
| `counts` | `inputs` counts distinct reported paths; `seeds` counts unique matched modules; `affected` counts reachable local modules before filtering; `displayed` counts the returned records. Existing lookup aliases may map different input paths to one seed. |
| `affected` | Sorted records with `module`, `reason` (`changed` or `dependent`), originating `seed`, import-direction `path`, and `edges`. Each edge gives `from`, `to`, sorted distinct `specifiers`, and sorted recorded `dependencyTypes`. These are graph evidence, without source call-site locations. |
| `limitations` | Records with stable `code`, readable `message`, relevant sorted `paths` (possibly empty), and available `count` (otherwise null). |

Limitation codes are `historical-edges-not-analyzed`, `deleted-inputs-not-followed`, `configuration-impact-not-expanded`, `unmatched-inputs`, `graph-restrictions`, `unresolved-imports`, `parse-errors`, and `dynamic-relationships-not-guaranteed`. Only applicable codes appear; dynamic relationships are always qualified. A report is evidence of represented static reachability, not a completeness or safe-to-merge verdict. Paths and edge evidence are streamed from one shared traversal, so large reports do not retain a separate explanation buffer per result.



### Explorer keys

| key | action |
|---|---|
| `1`–`4` / `Tab` | Modules · Violations · Cycles · Hotspots |
| `↑↓` `j k`, `PgUp/PgDn`, `g G` | move |
| `←→` `h l` | switch pane: modules / imports / imported by |
| `Enter` | follow the selected dependency |
| `Backspace` `b` | go back |
| `/` | filter (space-separated terms) |
| `s` | sort by path, fan-in, fan-out or instability |
| `e` | show npm packages, builtins and unresolved imports |
| `c` / `v` | jump to this module's cycle or violations |
| `r` | rebuild now (it rebuilds automatically on changes; `--no-watch` turns that off) |

## Incremental rebuilds

`detangle watch` and the explorer keep the parsed project in memory. What gets redone depends on the change:

| Change | Work redone | VS Code `src/` |
|---|---|---|
| Edit a file without changing its imports | re-parse and re-resolve only that file; the analysis is kept, since the graph can't have changed | ~5 ms |
| Edit a file's imports | re-parse and re-resolve only that file, then rebuild the graph and rerun the rules | ~50 ms |
| Add, remove or rename a file or folder | walk the tree again and re-resolve every import (the new file can change what `./foo` points to); only new or changed files are re-parsed | ~170 ms |
| Change `tsconfig`, `package.json` or `detangle.toml`, or press `r` | full rebuild | ~300 ms |

Set `DETANGLE_TIMINGS=1` to print how long each phase (config, scan, graph, rules) took to stderr.

detangle checks the filesystem itself to decide whether files were added or removed, because watchers (notably macOS FSEvents) often report an ordinary save as a new file. Atomic saves from editors like vim and JetBrains therefore count as plain edits.

### Parse cache

`--cache` (or `options.cache = true`) keeps each file's parsed imports in `node_modules/.cache/detangle` and re-parses only files that changed. On VS Code's `src/` a warm `check` takes about 110 ms instead of 205 ms. Resolution always runs fresh, so installing packages or adding files is never missed. By default, files count as changed when their modification time or size changes. With `--cache-strategy content` (`options.cache_strategy = "content"`), a file whose timestamp changed but whose contents didn't is still reused. That helps fresh CI checkouts once the cache is restored: the first run hashes and rewrites the cache, and later runs are fast again.

## What it understands

- **React**: JSX/TSX, including JSX in plain `.js` files as Create React App, Vite and Babel setups allow. `React.lazy(() => import(...))` shows up as a dynamic import.
- **Vue and Svelte** single-file components. It reads the `<script>` and `<script setup>` blocks, uses the `lang="ts"` or `lang="tsx"` setting, and treats `<script src>` as an import. Template content and `<svelte:head>` browser scripts are ignored.
- **Angular**: `templateUrl`, `styleUrl` and `styleUrls` in decorators become dependencies of type `resource`, so a missing template or stylesheet is reported. Lazy `loadComponent` and `loadChildren` routes are picked up as dynamic imports.
- **Lit and other web components**: a component file is an ordinary module, so `import './my-button.js'` (resolved to `my-button.ts`), a stylesheet imported `with { type: 'css' }` and an `import()` inside an `html` template are all dependencies. Tag names are not: `<my-button>` in a template doesn't connect the file to `my-button.ts`, so a component that is used but never imported isn't reported as missing. For the same reason `no-orphans` (severity `info`) can list a component that registers itself with `customElements.define`, imports nothing, and is loaded only by its tag or from a `<script>` in an HTML file, which detangle doesn't read.
- If a tsconfig can't be loaded (for example, it `extends` a package that isn't installed), detangle says so in a note and resolves with that tsconfig's own `paths` and `baseUrl`, as TypeScript does, so a single broken tsconfig doesn't make every import unresolvable. The bases it can't load are found through `extends` chains and through `references`, so a solution-style `tsconfig.json` that keeps `paths` for tools works too. When the base that isn't installed is a package of the project's own workspaces (`"extends": "@acme/tsconfig/base.json"` in a fresh clone), detangle reads it from that package's directory, so the `paths` and `baseUrl` it declares apply as they do after an install (`${configDir}` included), and the note says where the base was read from. Its `customConditions` apply too, to imports of the workspace packages an install links for the importer, from the files the tsconfig's `files`, `include` and `exclude` cover, and to a package's import of itself by name. The rest of such a tsconfig (`include`, `references`, `rootDirs`) still isn't applied until dependencies are installed.
- An import that fails with the nearest `tsconfig.json` is tried with the other tsconfigs that govern the importing file, the way the TypeScript import resolver for ESLint tries each project it is given: a `tsconfig.*.json` next to it or in a directory further up (`tsconfig.spec.json`, `tsconfig.build.json`, `tsconfig.web.json`), a `tsconfig.json` further up that has an alias the nearer one lacks, and the projects any of these list under `references`. One counts only for the files its `files`, `include` and `exclude` name (following `extends`; a JavaScript file needs `allowJs` or `checkJs`, so the nearest `tsconfig.json` is tried this way for a JavaScript file it takes in with `checkJs` alone), and a file not called `tsconfig.json` only when it sets `files` or `include`: a `tsconfig.base.json` with neither is a set of options to extend, not a project. Each applies its `paths`, `baseUrl` and `moduleSuffixes` (`./Button` is `Button.web.ts` under `"moduleSuffixes": [".web", ""]`), and its `customConditions` to the `exports` and `imports` of a package, nearest directory first, and the first that finds an existing file wins. Where a `paths` pattern of one matches the import and none of its targets is there, its `baseUrl` isn't tried, as in TypeScript. This happens only after the import has failed to find a file, so no import that finds one without it changes. One with `node16` or `nodenext` resolution gives an ES module its names in full only, as below: a folder `vite/` under its `baseUrl` isn't the declared package `vite`. It comes before `declare module` declarations are consulted, so an import that only such a declaration answered takes the file these `paths` name instead. `.json` is never added to a name, and no file gets it under an explicit `options.tsconfig`. A Vue or Svelte component is named by the same patterns, also by a folder (`include: ["src"]`), as `vue-tsc` and `svelte-check` read them, so its aliases can come from the `tsconfig.app.json` that the `tsconfig.json` beside it only `references`. A file that such a tsconfig reaches only through imports is covered by the next point. `include` patterns are read as TypeScript reads them here: `apps/*` names the files in `apps`, not the ones below its folders.
- A TypeScript program holds more than the files its tsconfig names: it compiles what those import too, with its own options. So an import that still fails is tried with every `tsconfig*.json` of the project (and the projects those list under `references`) whose program holds the importing file, wherever that tsconfig is: a test project that imports a package's sources and has aliases the package's own tsconfig lacks (a `test/tsconfig.json` with `paths` to the sources of the other packages), or a tsconfig in another folder whose `include` names the file. A `tsconfig.json` whose `files` (or a narrow `include`) names only entry points, as Angular and Stencil projects write it, holds the rest of its project this way. A file that no program holds gets nothing from a tsconfig that is merely above it: an alias in an excluded script, or in a file nothing imports, is reported, and an example app that declares an npm package isn't given the source that the root's `paths` have for the name. detangle follows the imports from the files the tsconfig names: a relative import to its file, any other only where that tsconfig's own `paths`, `baseUrl` and `moduleSuffixes` take it (an import that resolved another way for the importing file, by its own tsconfig's alias or as a workspace package, isn't followed: that says nothing about this program). A `*` that matches nothing isn't put into a `paths` target here, as in TypeScript: under `"@kit*": ["./kit*"]`, `@kit/util` is `./kit/util`, and `@kit` stays `./kit*` as written, which names no file. It goes through TypeScript files (JavaScript with `allowJs`), also ones the scan leaves out (a folder `build`, git-ignored sources), and stops at a file that a project the tsconfig `references` names, where that project's options apply. A Vue or Svelte component that such a file imports has the program's `paths` too, and so have the components it imports in turn, as `vue-tsc` and `svelte-check` compile them; a TypeScript file that only a component imports isn't in the program. When two programs that hold the file name different files for the import, it stays unresolved, and so it does when the import is a folder to one and, by `node16` or `nodenext` resolution, the declared package to another. A `tsconfig.*.json` that sets neither `files` nor `include` counts here when no tsconfig of the project extends it: it is then no set of options for others, and TypeScript's default applies, a project of every file below it (a `tsconfig.test.json` that a framework is pointed at by name). One that another tsconfig does extend, that none lists under `references` and that has no `references` itself, is no program for the points below either: its `customConditions`, its output and the `declare module` declarations below it answer no import of a file that only it would name. As above, this happens only after the import has failed, before `declare module` declarations are consulted (and before the `customConditions` of a program that reaches the file are tried: one program takes its `paths` first, as TypeScript does, and the order is kept when the two are different programs), and not under an explicit `options.tsconfig`.
- Every import form: `import`, `import type`, `export … from`, `import()`, `require()`, `import x = require()`, `import("x").T`, AMD `define([...])` / `require([...])`, and `/// <reference path|types>` and `/// <amd-dependency>` directives
- Opt-in, as in other tools: JSDoc type imports (`@import … from "x"`, `{import("x").T}`) with `options.jsdoc_imports = true`, `process.getBuiltinModule("fs")` with `options.builtin_module_calls = true`, and require-like functions with `options.exotic_require = ["module.require"]`
- **Aliases** from Vite (`resolve.alias` in object or array form, including RegExp `find` and `/src`-style root-relative replacements), from webpack (`resolve.alias`, including `name$` and `false`, plus `resolve.modules` and `resolve.extensions`), from Babel's `babel-plugin-module-resolver` (`alias`, including `^regex` keys with `\1`, and `root`), or declared directly in `detangle.toml` (see below)
- tsconfig `compilerOptions.customConditions` (following `extends`, per file) are added to the conditions matched against `exports` and `imports`, so workspace packages that map a custom condition to `.ts` sources resolve unbuilt. A file that no tsconfig names gets the conditions of a tsconfig above it when a file that tsconfig names imports it, directly or through other files (a JavaScript file only with `allowJs`): TypeScript compiles what its named files import with the same options. So does a file that a tsconfig of its own names without the condition, for an import that fails there (an example app's `src/Button.tsx`, which a story in the workspace imports through the root tsconfig's `paths`): every program that holds a file resolves its imports. The tsconfig need not be above the file: one anywhere in the project whose files import it counts (a command-line tool beside the application it starts). A file that nothing in a program imports keeps Node's conditions. An explicit `condition_names` in `[options.resolve]` is used as written and disables this.
- tsconfig `paths` (per-file discovery or an explicit tsconfig), `package.json` `exports` and `imports`, and `.js`→`.ts` extension aliasing. Under `node16` or `nodenext` resolution TypeScript takes a `paths` or `baseUrl` name in an ES module (`"type": "module"`, `.mts`) as a file by its full name only, so where the name of a package that a `package.json` declares matches only a folder or an extensionless file that way (`vite`, next to a folder `vite/` under `baseUrl: "."`), the import is the package: what `node_modules` has for it, or a declared package that isn't installed. `vite/index.js` is still the folder's `index.ts`, and a CommonJS file still opens the folder; a file that a later target of the same `paths` pattern names in full stands, and so does one in a workspace package that an install links. A relative import written with an extension whose file isn't there takes the file TypeScript takes, in its order: `./types.ts` is `types.tsx`, `types.d.ts`, `types.js` or `types.jsx`; `./dom.d.ts` is tried the same way, so it is `dom.ts`; `./view.tsx` and `./view.jsx` are `view.tsx`, `view.ts`, `view.d.ts`, `view.jsx` or `view.js`; `.mts` and `.cts` names stay in their own family (`./a.mts` is `a.d.mts` or `a.mjs`, never `a.d.ts`). When the first matching `exports` condition points at a file that doesn't exist (a `types` pattern that maps `types.js` to `types.js.d.ts`, say), the next matching condition is tried, as TypeScript does. A `package.json` that isn't strict JSON (comments, a trailing comma) doesn't stop the relative imports of the files beside it, as it doesn't for TypeScript.
- **Workspace packages follow their `exports`**: a package of the project's own workspaces that has `exports` resolves through them and nothing else, with the importing file's conditions, as it does for Node and the compiler, whether it is linked into `node_modules` or not yet installed. A subpath it doesn't export is unresolvable, and so is an entry whose file isn't there: build output before a build stays an error. Every entry the conditions match is tried in the order `exports` has them, however many aren't there, as TypeScript does: under `{ "types": "./dist/index.d.ts", "require": "./dist/index.js", "import": "./src/index.ts" }` an unbuilt package is `src/index.ts`, and under `"./icons/*": { "types": ["./icons/*.d.ts", "./icon.d.ts"] }` an icon without a declaration of its own is `icon.d.ts`. Such a target without the `*`, one file for every name the pattern matches, counts for a name that another target of the pattern, under any condition, has a file for (the icon's `.svg`). TypeScript takes it for any name at all; a misspelt icon is reported here. A list of targets is read the same way in a package installed in `node_modules`: the first one whose file is there, past a `null`, where Node takes the first one, there or not. A subpath is matched as written when `exports` have it so, a `?` or `#` included (`"./queried?q=1"`), as Node does; otherwise a query is taken off first, as bundlers do. Node's reading stays for an import in a JavaScript file that no tsconfig takes in (`allowJs`, `checkJs`), which only Node reads: there the import fails as it does in Node. In such a file Node's `module-sync` condition counts as well, for an import that fails without it: Node matches it for `import` and for `require` from 22.12 on, and TypeScript has no such condition. A file of that name in the package's folder doesn't stand in for it: not a checked-in `no-react.js` that only re-exports `dist/no-react`, not a folder with an index file, not a deep path into `src/`. (Up to 0.4.0 such an import resolved to that file.) A declaration doesn't stand in for an asset either: under `"./styles.css": { "types": "./styles.css.d.ts", "default": "./styles.css" }` a stylesheet that isn't built is unresolvable, though TypeScript is content with the declaration, and so is `./logo.svg` where only `logo.svg.d.ts` is there. An import that names the declaration itself (`./logo.svg.d.ts`) resolves to it. The two exceptions are the ones TypeScript makes itself, below: a package's own build output, and build output of a referenced project. A workspace package without `exports` is as Node has it: its `main`, when that file isn't there its index file (so a fresh clone whose `main` is build output resolves to an `index.ts` beside the `package.json`), and a subpath as a file in the package. Installed packages are never resolved into their sources.
- **Workspace packages before an install**: in a fresh clone, where nothing is linked into `node_modules` yet, an import of one of the project's own workspace packages (root `package.json` `workspaces`, `pnpm-workspace.yaml`; in a workspace root at, above or below the project root) resolves to the file it resolves to after an install: through the package's `exports` when it has them, and by `main`, index file and subpath when it doesn't (the point above). An `imports` entry that names such a package (`"#lib/*": "@acme/lib/*"`) is an import of it from the package.json's folder, as in Node and TypeScript, and resolves the same way before an install. Which packages a file can import follows the project's package manager: pnpm links a workspace package where a `package.json` declares it (read from the `link:` entries of `pnpm-lock.yaml`, or from the `package.json` files when there is no lockfile), and so do Yarn Plug'n'Play and Yarn's pnpm linker; npm, Yarn's `node_modules` linker, Yarn classic and Bun link every workspace package into the root. pnpm does that too for the packages whose names match its public hoisting (`publicHoistPattern` or `shamefullyHoist` in `pnpm-workspace.yaml`, `public-hoist-pattern[]` or `shamefully-hoist` in `.npmrc`), from pnpm 9 on and unless `hoistWorkspacePackages` is false; a name the root declares, or that the lockfile has an npm package for, is that one instead. So an import that fails after `pnpm install` because the package isn't declared is reported before it too. A package that lists itself among its dependencies is linked into its own `node_modules` (the lockfile's `link:` entry with no path), so its files can import it by name. A package that nothing links into itself still imports itself by name when its `package.json` has `exports` (Node's self-reference, which takes the nearest `package.json`): through those `exports` only, with the importing file's conditions. A package that is linked or installed in `node_modules` resolves from there, as before. A package below the workspace root that isn't one of its workspaces (an example app with a lockfile of its own) finds the root's links as Node does from below an installed root. Declared npm packages that aren't installed are still unresolvable, with a note saying so; workspace packages aren't counted in it. Not read: `lerna.json` without `workspaces`, Rush, Yarn `nohoist`, and pnpm `file:` or injected dependencies (copied into `node_modules` by an install). A link that an install made and that points at a directory that isn't there (pnpm with `publishConfig.directory`, before the build) is not a missing link: the import stays unresolvable. A link that a lockfile records to a directory that isn't there (a nested project that links a package to a folder a build step makes) is passed over for a link further up, as Node passes over it. A package found that way that has no `exports` gives an ES module under `node16` or `nodenext` resolution a file by its full name only. A tsconfig `paths` target that names such a link (`"vue": ["./node_modules/@acme/vendors/vue"]`, an alias to a copy that another workspace package keeps) is followed the same way where detangle applies `paths` itself: to the package's directory, when an install puts the link in that very `node_modules` and nothing is there yet. Not in a file that its nearest `tsconfig.json` doesn't name and no program is found to hold (an excluded `*.spec.ts`): there the name may as well be the npm package, once it is installed.
- **A package's own build output**: when a package imports itself by name, or through its `imports`, and the entry is output of the importing file's own tsconfig that isn't built (`"types": "./development/index.d.ts"` with `outDir: "development"`), the import resolves to the source file that output is built from, as in TypeScript: the path below `outDir` or `declarationDir` is taken below `rootDir` (with `composite` and no `rootDir`, below the tsconfig's directory), with the source's extension, so it is `src/index.ts`. The tsconfig is one in the package that names the importing file and whose module resolution reads `exports` (`node16`, `nodenext`, `bundler`); a CommonJS file takes the `require` entries. Another package's import of that entry is still build output that isn't there, unless its program references the package's project (the next point).
- **Build output of a referenced project**: when the `exports` entry for an import of a workspace package isn't there because it is output, not built yet, of a TypeScript project that a program holding the importing file lists under `references` (directly, or through the `references` of a project it lists, such as a solution tsconfig), the import resolves to the source file that output is built from, as it does in an editor: TypeScript's source of project reference redirect. `@acme/core/no-react`, whose `types` entry is `./dist/cjs/no-react.d.ts`, is `packages/core/src/no-react.ts` for a file of a package whose tsconfig has `"references": [{ "path": "../core" }]`. A program holds the files its tsconfig names and the files those import, wherever its tsconfig is: when `packages/cli` references `core` and `api`, and imports `api`, the files of `api` it comes to that way take `@acme/core` to its source too, though `api`'s own tsconfig references nothing. What resolves this way can bring more files into a program, so it is repeated until nothing more resolves. A file that no program with the reference comes to (a file of `api` that nothing imports) keeps the answer of its own tsconfig: unresolvable. As in TypeScript, a declaration file stands for its source, and nothing else does: the entry itself (`.d.ts`, `.d.mts`, `.d.cts`), or the one TypeScript looks for beside a JavaScript entry (`./dist/index.js` has `dist/index.d.ts`). It has to lie where the referenced project writes its declarations (`declarationDir`, else `outDir`, else beside the sources), its path from there is the source's path from `rootDir` (with `composite` and no `rootDir`, from the tsconfig's directory; a project with neither isn't mapped), and the source has to be a file that project's `files`, `include` and `exclude` name. `composite` itself isn't required, as it isn't for TypeScript's redirect. A relative import that ends in a referenced project's output folder is redirected as well (`../core/dist/util.js` from a test, for `core/src/util.ts`): a name without an extension is `name.d.ts` or `name/index.d.ts`, except in an ES module under `node16` or `nodenext`, which names the file in full. So is a package's import of itself by name, in a file of a program that references the package's own build (tests with a tsconfig of their own that lists the package's under `references`). A package without `exports` is redirected the same way, from the declaration file TypeScript reads for the import: for the package what `typings`, `types` or else `main` names (`dist/index` is `dist/index.d.ts`, `dist/index.js` has one beside it), and for a subpath the file of that name (`@acme/core/dist/util` is `dist/util.d.ts`, or `dist/util/index.d.ts`). Not when the program sets `disableSourceOfProjectReferenceRedirect`, not in a file that no program with `references` holds (a test the tsconfig excludes and nothing imports), and not for a `require()` call in a TypeScript file, which TypeScript doesn't resolve. The entries tried are the ones that the conditions of the file's own tsconfig match (TypeScript reads a referenced project's file with that project's options; for a file no tsconfig names, the program's), in the order `exports` has them, also for a program whose module resolution (`node10`) doesn't read `exports` itself. Under `node16` and `nodenext` an `import` in a CommonJS file takes the `require` entries and its `import()` the `import` ones, as in TypeScript. `tsc -p` without `--build` reports such an import as output that has not been built; the same answer on a fresh clone and on an installed copy.
- **Cycles through build output**: an import that resolves to git-ignored `packages/core/dist/index.js` ends there, as that file isn't scanned, but a cycle goes on in the source file it is built from, when a tsconfig says which that is. See [Cycles between packages](#cycles-between-packages).
- **Build output that isn't built**: an import of the project's own build output, before a build, is unresolvable, as it is for a compiler or a bundler, and stays an error. `detangle check` adds one note saying how many there are and what is missing: `note: 40 imports point at build output that isn't there (libesm/, libcjs/): build the project and run again`. The note is on stderr for every format, a `::warning` line with `-f github`, and a warning block with `-f markdown`; it is not in the findings or the JSON, and the exit code doesn't change. When dependencies aren't installed either, the two notes share the line. An import counts when it is a relative import into a directory that isn't there and that a `.gitignore` ignores (`../libesm/index.js`), or of a file that isn't there and that a `.gitignore` names (`src/typegen.d.ts`; a pattern for every file of a kind, like `*.js`, doesn't count); a relative import into a directory that isn't there and that holds an entry point of its package (`main`, `module`, `types`, `exports`); or an import by name of the file's own package (through `exports`, as in Node) or of another package of the project, linked in `node_modules` or a workspace package, whose entry point for that import isn't there (an entry written `./index.js` whose `index.ts` is there, under a condition the import doesn't match, is not what is missing). Every entry that isn't there has to be build output, in a directory that holds an entry point of the package or under a `.gitignore`: an import that a pattern takes to a source file the package doesn't have (`./exports/*.ts`, `./icons/*.svg`) names something no build makes, and isn't counted. Folder names alone (`dist`, `build`) decide nothing, except to leave something out: what is missing inside a test, fixture, template or example folder (a fixture's own `.next/`) is not this project's build output and isn't counted.
- Type-only and dynamic imports. By default type-only imports don't count toward cycles, because they're erased at runtime.
- Node's own modules, with the `node:` prefix or without: what `module.builtinModules` lists, the names Node keeps under an underscore (`_http_common`, `_stream_readable`) and `inspector/promises` included. `sqlite`, `test` and `sea` are Node's only with the prefix.
- **Ambient module declarations**: when nothing else resolves a bare import and TypeScript would take a `declare module "name" { … }` for it, so does detangle. The import resolves to the file that declares the module (the `vscode` module of a VS Code extension, SvelteKit's `$app/…`, a `virtual:…` module of a bundler plugin), or to the npm package when the declaration is in an installed package that one of your files reaches through `/// <reference types="…" />` (and that file's own `/// <reference>` directives) or that the tsconfig's `types` name, so `virtual:pwa-register` counts as a use of `vite-plugin-pwa`. The dependency has the type `ambient`: like a type-only import it doesn't count toward cycles by default and isn't a runtime use of a devDependency (`type_only = false` doesn't match it). Not for a package that a `package.json` at or above the file declares: until it is installed the import stays unresolvable, with the note to install it, whatever shim the project has for its types; and a pattern (`declare module "graphql-upload/*.mjs"`) never answers for a package that any `package.json` of the project declares, installed or not, as it would for a misspelt file too. What counts as a declaration: A pattern in front of a relative path (`declare module "url:*"` for `url:./logo.png`) answers only when that file is there, as written or as a relative import finds it: a bundler fails on a missing one, so it stays unresolvable. A glob behind the scheme names no one file and is left to the declaration.
  - It's at the top level of a file with no top-level `import` or `export`. With one, TypeScript reads the same syntax as an augmentation of a module that must already exist.
  - The declaring file (or the one with the `/// <reference>`) is in the importing file's TypeScript program. The programs looked at are the tsconfigs (any `tsconfig*.json`) in the nearest directory above the importing file where one names it in `files` and `include`, minus `exclude` (`${configDir}` included), together with the projects those tsconfigs list in `references`, so a solution tsconfig hands the file to the project that names it. A JavaScript file is only named with `allowJs` or `checkJs`; a tsconfig further up isn't consulted. When those don't answer, a tsconfig above the file that doesn't name it but whose files import it does, for a name the project declares that isn't a package an install brings (a JavaScript helper beside a test file), and a file's own declaration answers its own import in any case. Such a program has the declaring file when its tsconfig names it too, or when the files it names reach it, as the compiler does:
    - through their imports and `/// <reference path|types>` directives, and those of the files reached, as far as they resolve to files of the project. That includes the types file of a workspace package, installed or not: a site whose config imports `@docusaurus/plugin-content-docs` has `@docusaurus/Link`, which that package's types file brings in with `/// <reference types="@docusaurus/module-type-aliases" />`. `require` is followed from JavaScript files only, and JavaScript files only with `allowJs`.
    - through `compilerOptions.types`: each name is looked up in `typeRoots`, in `@types`, then as a package (`"types": ["vite/client"]`), and can be a workspace package, or a path from the tsconfig to a declaration file (`"./worker-configuration.d.ts"`), read like the ones the tsconfig names when detangle doesn't scan it. With `typeRoots` and no `types`, every package folder in those directories counts.
    - as a declaration file (`.d.ts`, `.d.mts`, `.d.cts`) the tsconfig names that detangle doesn't scan, because `.gitignore` lists it: TypeScript has every file a tsconfig names, whatever git ignores. So an `env.d.ts` that a framework writes and the project ignores still brings in what its `/// <reference types="astro/client" />` declares. Such a file is looked for where the tsconfig names it itself (`"include": [".astro/types.d.ts", "**/*"]`) and in the directories that hold scanned files; an ignored directory isn't read.
  
    Of several declarations of one name, one in a file the tsconfig names is taken before one in a file it reaches, and that before one that `types` bring in. Not followed: the files of an installed package that an `import` (rather than a `/// <reference>` or `types`) resolves to, the `@types` packages TypeScript adds by itself when `types` isn't set, and a program that only has the importing file because another file imports it.
  - Patterns take one `*` and need a prefix (`virtual:*`, `~icons/*`); the longest matching prefix wins, after exact names. A pattern without a prefix (`*.svg`, `*?raw`) describes a kind of file and is no evidence that the file an import names exists, so such an import is still reported, as is any relative import.
  - An import that resolves to a file or a package keeps that answer.
- npm dependency classification by walking every enclosing `package.json`, so monorepo roots work: `npm`, `npm-dev`, `npm-peer`, `npm-optional`, `npm-undeclared`. `@types/*` packages count as declared for type-only packages. A package installed under an npm alias (`"slash3": "npm:slash@^3.0.0"`, imported as `slash3`) is declared; it is reported under its own name, `slash`. So is one whose alias comes from a pnpm catalog: `"typescript": "catalog:"` in `package.json` with `typescript: npm:@typescript/typescript6@6.0.2` under `catalog` in `pnpm-workspace.yaml`, or `"typescript": "catalog:<name>"` with that entry under `catalogs.<name>`. The catalog is read as plain `key: value` lines; one written in braces, or with YAML anchors, isn't understood.
- `.gitignore` files are respected.
- **Yarn Plug'n'Play**: when the root has a `.pnp.cjs`, packages resolve through it (from Yarn's zip cache), with PnP's strictness: undeclared transitive packages are unresolvable.
- Resolution can be tuned in `[options.resolve]`, where each key replaces detangle's default:

  ```toml
  [options.resolve]
  condition_names = ["browser", "import"]   # package.json exports conditions
  main_fields = ["browser", "module", "main"]
  main_files = ["index", "main"]
  exports_fields = ["exports"]
  alias_fields = ["browser"]                # browser-field remapping
  extensions = [".ts", ".js"]
  preserve_symlinks = true
  builtins_add = ["electron", "vscode"]     # or builtins = [...] to replace Node's list
  yarn_pnp = false                          # default: on when .pnp.cjs exists
  ```

## Rules

`detangle.toml` (run `detangle init` for a commented starter). Paths are regular expressions matched against root-relative paths. Lookarounds work, and a list of patterns means "any of these".

```toml
allowed_severity = "error"    # for [[allowed]] below; top-level keys go before any table

[options]
exclude = ["**/node_modules/**", "**/dist/**"]   # globs of files to skip
include_only = '^src/'        # regex: keep only these modules (sources and targets)
exclude_path = '^src/generated/'
do_not_follow = '^src/vendor/'   # keep these modules, but not their own imports
exclude_dynamic = true           # leave import() dependencies out
cycles_ignore_type_only = true

[[forbidden]]
name = "no-circular"
severity = "warn"             # error | warn | info | off
to = { circular = true }

# cycles that pass through a module in shared/ (considers every cycle, not one arbitrary one)
[[forbidden]]
name = "no-cycles-via-shared"
to = { circular = true, via = '^src/shared/' }

# cycles made of runtime imports only (via / via_only also take dependency_types(_not))
[[forbidden]]
name = "no-runtime-cycles"
to = { circular = true, via_only = { dependency_types_not = ["type-only"] } }

# only tight loops: the shortest cycle through the dependency has at most 3 modules
[[forbidden]]
name = "no-short-cycles"
to = { circular = true, max_cycle_length = 3 }

# $1 refers to capture groups of from.path
[[forbidden]]
name = "no-cross-feature"
severity = "error"
from = { path = '^src/features/([^/]+)/' }
to = { path = '^src/features/', path_not = '^src/features/$1/' }

# dead-file detection: everything must be reachable from the entry point
[[forbidden]]
name = "no-dead-files"
from = { path = '^src/index\.ts$' }
to = { path = '^src/', reachable = false }

[[forbidden]]
name = "no-copyleft"
severity = "error"
to = { license = 'GPL|AGPL' }

# rules about modules themselves: "shared" code must have 2+ dependents
[[forbidden]]
name = "utils-must-be-shared"
module = { path = '^src/utils/', number_of_dependents_less_than = 2 }

# allow-list: anything not matching an allowed rule is reported as not-in-allowed
# (with `allowed_severity`, set at the top of the file)
[[allowed]]
from = { path = '^src/ui/' }
to = { path = ['^src/ui/', '^src/domain/'] }

# modules matching `module` must depend on something matching `to`
[[required]]
name = "controllers-extend-base"
severity = "error"
module = { path = '\.controller\.ts$' }
to = { path = 'base-controller' }
```

### Aliases

```toml
[options]
vite_config = "vite.config.ts"         # or .js / .mjs / .mts; defineConfig and functions work
webpack_config = "webpack.config.js"   # or .ts; functions and arrays of configs work
babel_config = "babel.config.js"       # or .babelrc / package.json
aliases = { "@" = "./src", "@lib" = "./packages/lib/src" }
```

Vite, webpack and Babel configs are evaluated with Node, so their dependencies must be installed. By default they're evaluated as a development server would evaluate them. To choose what they see:

```toml
[options.config_env]
mode = "production"                  # Vite `mode`, webpack `argv.mode` (default "development")
command = "build"                    # Vite `command`: "serve" (default) or "build"
webpack_env = { production = true }  # webpack `env`, as with `webpack --env production`
vars = { API_TARGET = "staging" }    # environment variables while evaluating configs
env_files = [".env", ".env.{mode}"]  # default: .env, .env.local, .env.{mode}, .env.{mode}.local; false = off
env_dir = "config"                   # where .env files live (default: project root)
```

`.env` files are loaded into the environment the configs are evaluated in, so a webpack config that reads `process.env.X` from a `.env` file works. The rules:

- **Precedence:** later files override earlier ones; `vars` beat your shell, which beats `.env` files.
- **Syntax:** as `dotenv` + `dotenv-expand`: `export`, `#` comments, single, double or backtick quotes, multi-line quoted values, `\n` escapes in double quotes, and `${VAR}`, `${VAR:-default}` and `$VAR` expansion (`\$` for a literal `$`).
- **Expansion order:** expansion runs after merging, with the same precedence, so `.env.production` can change a value that `.env` builds on.
- **Watch mode:** editing a `.env*` file triggers a rebuild.

- **`--mode`:** `detangle check --mode staging` (and every other command) overrides `mode` for one run.
- **`NODE_ENV`:** defaults to `production` for a production mode or a `build`, otherwise `development`, as in Vite. A value in `vars` or your shell wins.
- **webpack:** as with webpack-cli, `env` also gets `WEBPACK_SERVE`, or `WEBPACK_BUILD` and `WEBPACK_BUNDLE`.
- **Babel:** `api.env()` follows `BABEL_ENV`, then `NODE_ENV`. They only run when named here, never by auto-detection. Aliases rewrite the import before resolution, so tsconfig `paths`, package `exports` and the other resolution rules still apply to the result. Editing any of these config files triggers a full rebuild in watch mode.

### Cycles between packages

In a monorepo whose packages import each other through a built, git-ignored `dist/`, two things make cycles between packages visible.

1. A rule about cycles in `detangle.toml`. The starter config has the first one; the second also reports folders that depend on each other without a cycle of single files:

   ```toml
   [[forbidden]]
   name = "no-circular"
   severity = "error"
   to = { circular = true }

   [[forbidden]]
   name = "no-folder-cycles"
   severity = "error"
   scope = "folder"
   to = { circular = true }
   ```

2. `outDir` and `rootDir` in each package's tsconfig, which say what the output is built from. A package that `tsc` builds has them already. For one that a bundler builds (tsup, Rollup, Vite), add them; with `noEmit` they change nothing for TypeScript itself:

   ```json
   {
     "compilerOptions": { "noEmit": true, "outDir": "dist", "rootDir": "src" },
     "include": ["src"]
   }
   ```

A cycle is then reported with the sources it goes through, while the dependency stays the one written:

```text
packages/app/src/index.ts → packages/core/dist/index.js
  cycle: packages/app/src/index.ts → packages/core/src/index.ts → packages/app/src/index.ts
```

Rules match `packages/core/dist/index.js`, so one against importing another package's `src/` isn't broken by an import through its `exports`. Pointing an alias at `packages/core/src/index.ts` also shows the cycle, but then every rule sees an import of `src/`.

**When the source isn't known.** `check` prints a note when an import ends at output it can't trace and the other package leads back to the importing file, so that a cycle could go unseen:

```text
note: 2 imports end at build output whose source isn't known (packages/a/dist/, packages/b/dist/), so a cycle between packages could go unseen: set `outDir` and `rootDir` in the package's tsconfig, …
```

It appears where the note on missing dependencies does, only with an active rule on `circular`, and doesn't change the findings or the exit code. The names have to correspond: `dist/index.js`, `.mjs`, `.cjs` and their declaration files come from `src/index.ts` (or `.tsx`, `.js`, `.jsx`), `dist/cli/run.js` from `src/cli/run.ts`. Output under another name (`dist/bundle.js` from `src/index.ts`) can't be traced. To accept that and silence the note, match the output with `do_not_follow`, which also stops cycles from being followed through it:

```toml
[options]
do_not_follow = '^packages/legacy/dist/'
```

Details:

- The tsconfigs are those in the directories above the output, nearest first. The output's path below `outDir` or `declarationDir` is the source's path below `rootDir`. Without `rootDir` that is the tsconfig's directory with `composite`, and otherwise the directory the project's files have in common, or the tsconfig's. Without `outDir`, the source is beside the output.
- The source has to be a scanned file that the tsconfig's `files`, `include` and `exclude` name.
- Only cycles look behind the output. `why`, `affected`, `reachable` rules and the graph exports end at it, and `fix` leaves such an import alone.

### Groups, tags and Nx projects

Groups name parts of the codebase: features, layers, packages. Each distinct match of a group's `path` regex (at the start of a module path) is one group instance, and a module belongs to the first group that matches it. With `options.group_match = "deepest"`, it belongs to the one matching the longest path instead, so a component folder nested in a module folder is its own group. Modules inherit their group's tags. `scope = "group"` rules run on the group graph, where dependencies inside one group instance don't count and cycles are computed between groups.

```toml
[[groups]]
name = "feature"                       # the group's type, also a tag
path = '^src/features/[^/]+'           # one group per feature folder
tags = ["layer:domain"]

[[groups]]
name = "ui"
path = '^src/ui/[^/]+'

# features may only use ui and each other
[[forbidden]]
name = "feature-deps"
scope = "group"
from = { tags = ["feature"] }
to = { tags_not = ["feature", "ui"] }
```

With `options.nx_projects = true`, every Nx project is a group, rediscovered on each run with its `tags`. Projects are found the way Nx finds them without plugins: every `project.json`, and every `package.json` in the package manager's workspaces (`workspaces`, `pnpm-workspace.yaml`, `lerna.json`). Those also get Nx's `npm:public`/`npm:private` and keyword tags. Each project also gets `projectType:application` or `projectType:library` (inferred as Nx does when unset) and `target:<name>` for each of its targets. Nested projects take precedence over their parents. Tag conditions (`tags`, `tags_not`, `reaches_tags`, and `tags_all` on `from`) accept Nx patterns: exact tags, `*` globs and `/regex/`. On the module scope, `to.cross_group = true` / `false` matches dependencies between different groups / within one group. The `relative` dependency type matches imports written as a relative or absolute path.

A group dependency stands for the imports behind it. At group scope, `specifier`, `specifier_not`, `dependency_types` and `dependency_types_not` are checked against those imports: the rule matches when at least one import satisfies them. The same goes for a module that imports one target several times (`import` and `export … from`, or `lodash` and `lodash/fp`). Violations list those imports, so `detangle check` shows the files to fix, and GitHub annotations land on them.

```toml
# no feature may pull in the server layer, even indirectly
[[forbidden]]
name = "features-stay-client-side"
scope = "group"
from = { tags = ["type:feature"] }
to = { reaches_tags = ["type:server"] }

# a lib loaded with import() somewhere must not also be imported statically
[[forbidden]]
name = "keep-lazy-libs-lazy"
scope = "group"
to = { lazy_loaded = true, dependency_types_not = ["dynamic", "type-only"] }
```

### Folder scope

Add `scope = "folder"` to evaluate a rule on the folder graph instead of the module graph. Every directory stands for its whole subtree, so `src/features/cart` includes `src/features/cart/ui/…`. Folder names have no trailing slash, and root-level files belong to no folder.

```toml
# features may not depend on each other (as whole subtrees)
[[forbidden]]
name = "no-cross-feature"
scope = "folder"
from = { path = '^src/features/([^/]+)$' }
to = { path = '^src/features/', path_not = '^src/features/$1(/|$)' }

# no cycles between folders, even when there are none between modules
[[forbidden]]
name = "no-folder-cycles"
scope = "folder"
to = { circular = true }

# stable dependencies principle, per folder
[[forbidden]]
name = "depend-on-stable-folders"
scope = "folder"
from = { path = '^src/' }
to = { path = '^src/', more_unstable = true }
```

At folder scope, a module edge `a → b` makes every folder containing `a` but not `b` depend on `b`'s folder. Instability uses module-level coupling across the folder boundary, and cycles are found exactly. `module` rules count dependent folders. `orphan` and `reachable` apply only to modules.

| | conditions |
|---|---|
| `from` | `path`, `path_not`, `orphan`, `tags`, `tags_not`, `tags_all` |
| `to` | `path`, `path_not`, `specifier`, `specifier_not`, `circular`, `via`, `via_only`, `max_cycle_length`, `tags`, `tags_not`, `reaches_tags`, `cross_group`, `lazy_loaded`, `ancestor`, `exotically_required`, `exotic_require`, `exotic_require_not`, `dependency_types`, `dependency_types_not`, `could_not_resolve`, `type_only`, `dynamic`, `reachable`, `more_unstable`, `more_than_one_dependency_type`, `license`, `license_not` |
| `module` | `path`, `path_not`, `number_of_dependents_less_than`, `number_of_dependents_more_than` (with `from` restricting which dependents count) |

Dependency types: `local`, `npm`, `npm-dev`, `npm-peer`, `npm-optional`, `npm-undeclared`, `npm-bundled`, `core`, `unresolvable`, `type-only`, `dynamic`, `require`, `reexport`, `resource`, `amd`, `triple-slash`, `jsdoc`, `exotic-require`, `process-get-builtin-module`, `ambient` (resolved through a `declare module`), `import` (a plain `import`/`export`), `aliased` (a tsconfig-paths, `#imports` or workspace import of a local file), `deprecated` (the installed package is marked deprecated). A package declared in several `package.json` sections has all of the matching types, for example `npm` and `npm-dev`. npm packages can also be matched as `node_modules/<name>/`.

### Starting from the layers the code already has

`detangle init --infer` writes the starter `detangle.toml` and adds rules that the project's imports already follow, so that the next import that breaks the existing structure is reported. `detangle init --infer --dry-run` prints the file instead of writing it. In a project that already has dependency rules (an ESLint config with import rules, say), `init` writes nothing and names the file they are in: `detangle migrate` converts them, and `--force` infers rules all the same. The dry run says so in a note. Without `--infer`, `init` writes the starter file as before.

It looks at sibling folders, the children of one directory (`src/*`, `packages/*`, `src/features/*`), and at the imports between them:

- **Peers.** The folders import other code but (almost) never each other, like feature folders or apps. One rule with a capture group keeps them apart, and applies to folders added later.
- **Layers.** The folders import each other in one direction. Folders that import each other both ways count as one unit. A folder's layer is the longest chain of imports below it, and each boundary between layers is one rule: the lower side must not import the upper side. A folder that could sit on either side of a boundary, or that no chain of imports ties to the other side, is left out of that rule. Within the two sides the rule covers every pair, including a lower and an upper folder that don't import each other today.

```toml
# src/: layers, lowest first; a folder imports only from the layers listed before its own.
#   1. utils
#   2. hooks
#   3. components, pages

[[forbidden]]
name = "inferred-layers-src-1"
severity = "error"
comment = "In src/, the lower layer (utils) doesn't import the upper one (components, hooks, pages): 0 of the 214 imports between them go upward."
from = { path = '^src/utils/', path_not = '(^|/)(__)?(tests?|testing|e2e|fixtures?|mocks?|examples?|stories)(__)?/' }
to = { path = '^src/(?:components|hooks|pages)/', path_not = '(^|/)(__)?(tests?|testing|e2e|fixtures?|mocks?|examples?|stories)(__)?/' }
```

What it decides, and what it leaves to you:

- The rules are ordinary `[[forbidden]]` rules named `inferred-…`, with the count they rest on in the comment. The imports the comment says break the rule today are the ones `detangle check` finds for it, which are the ones in the baseline. They describe what the imports do today, which is not always what was intended: delete the ones that describe an accident.
- The rules are about production code. Folders named `test`, `tests`, `testing`, `e2e`, `fixture`, `fixtures`, `mock`, `mocks`, `example`, `examples` or `stories`, with or without double underscores around the name (`__tests__`, `__mocks__`, `__fixtures__`), are left out at any depth: they are not layers or peers, no rule is written for the folders inside them, the imports from and to their files aren't counted (the file says how many there were), and every rule's `path_not` exempts them on both sides, so a test may import any layer. These are the folders the starter `not-to-test` rule lets import tests, plus fixtures, mocks, examples and stories. Test files that sit beside the code (`cart.test.ts`) are not left out: they belong to their folder. To hold tests to the rules as well, delete the `path_not`.
- A rule needs evidence: at least 20 imports across a layer boundary, or 30 imports leaving a set of at least three peers. Directories with less are listed under "Not decided" at the end of the file, and so are folders that import each other in a cycle.
- A rule that under 2% of the imports it is about already break is still written. Those imports go to `.detangle-baseline.json`, which the file sets as `options.baseline`, so only new ones fail (one entry per rule and import). A rule broken more often is not written. The tolerance can misread a small shared folder among large peers as a peer: check any peers rule that comes with baseline entries.
- At most six directories get rules (the ones with the most imports behind them) and at most three boundaries each; the rest are named in the file.
- Only resolved imports between the project's own files count. An import that can't be resolved is left out, except an import of one of the project's own workspace packages, which counts as an import of that package's folder (in a fresh clone these are unresolved only because nothing is installed or built). The file says how many of each there were. Run it after installing dependencies for the most complete picture: an import that only resolves once dependencies are installed can break a rule inferred before, and is not in the baseline.
- It never changes `exclude`: no folder of the project is left out by default. But when a folder named `template(s)`, `fixture(s)` or `example(s)` (with or without double underscores) holds at least 10 of the project's unresolvable imports and at least a tenth of them, the file says so under the `exclude` option, commented out, for up to three such folders: `# 133 of 133 unresolvable imports are under cli/template/ (placeholder imports?). To leave it out: exclude = [..., "cli/template/**"]`. Files in such folders are often copied somewhere else before they run, and their imports only resolve there. Plain `detangle init` doesn't read the project and writes no such line.
- It reads the project with the built-in options, from the project root, and apart from the test folders above doesn't look at folder names, tags or existing configs. If the project already has rules for another tool, `detangle migrate` converts those instead.

## Node.js API

The `detangle` npm package also has an API that runs the binary and returns plain JavaScript values, with TypeScript types for both ESM and CommonJS. It uses `options.bin`, then `$DETANGLE_BIN`, then the binary installed for your platform, then `detangle` on `PATH`.

```js
import { analyze, check, report, graph, migrate } from "detangle";

const { modules, cycles, violations } = await analyze("src", { cache: true });
const { errors, exitCode } = await check(".", { strict: true });
const { output } = await report(".", { format: "markdown" });        // text, markdown, github, teamcity, azure
const svgSource = await graph(".", { format: "dot", focus: /cart/, focusDepth: 2 });
const { config } = await migrate(".");                               // the detangle.toml migrate would write
```

## ESLint rules (experimental)

`detangle/eslint` puts detangle's violations in your editor, on the import that causes them, while you type. It's an ESLint plugin backed by a native add-on that keeps the project's scan in memory. The first lint scans the project (about 0.2 s for VS Code's `src/`); after that, a lint adds under a millisecond for a typical file, or about 20 ms on VS Code when an edit changes the file's imports. It needs ESLint 9 or 10 with a flat config.

```js
// eslint.config.js
import detangle from "detangle/eslint";

export default [
  // ...your existing config: TypeScript, Vue and Svelte files need their usual parser setup
  detangle.configs.recommended,
];
```

The rules are the ones in your `detangle.toml` (or rules config), as for `detangle check`:

| ESLint rule | Reports | In `recommended` |
| --- | --- | --- |
| `detangle/errors` | detangle `error` violations | `"error"` |
| `detangle/warnings` | detangle `warn` and `info` violations | `"warn"` |

Both take the same options as `detangle check <dir> --config <file> --mode <mode>`, with paths relative to ESLint's working directory. Give both rules the same options, so they share one project:

```js
{
  rules: {
    "detangle/errors": ["error", { dir: "packages/web", config: "packages/web/detangle.toml" }],
    "detangle/warnings": ["warn", { dir: "packages/web", config: "packages/web/detangle.toml" }],
  },
}
```

**Which project.** By default `dir` is ESLint's working directory, so linting behaves like `detangle check .` run where ESLint runs. Editors usually run ESLint in each workspace folder. Set `dir` when the project to check isn't there: a package in a monorepo with its own `detangle.toml`, or a repository opened from a parent folder. detangle refuses to scan your home directory or the filesystem root, and says so at line 1; `dir` is the way out.

**Where violations appear.**

- A violation between two modules shows on every import of the target in the importing file: `import`/`export … from`, `import()`, `require()`, `import x = require()`, `import("…")` types, AMD `define`/`require` arrays, configured exotic requires, `process.getBuiltinModule()` and Angular `templateUrl`/`styleUrl(s)`.
- A cycle shows in every file on it, each on its import of the next file, as `detangle check` lists them.
- A folder violation (`scope = "folder"`) shows in every file under the folder, on the imports that leave it for the target folder. A group violation shows on each import behind it, in that import's file.
- Violations about a module itself (orphans, `required`, dependents counts) show at line 1. So do imports that have no node in the code (`/// <reference>`, JSDoc imports, Vue/Svelte template imports), with `[import "…"]` added to the message.
- Folder and group violations with no import behind them (dependents counts) aren't shown; `detangle check` lists them.

**Staying current.** One project per `(dir, config, mode)` is kept for each ESLint process or worker thread:

- The file being linted is read from the editor's buffer, so unsaved changes count.
- Other files' saved changes arrive through a file watcher, and a new file is picked up when it's first linted.
- Changes to `detangle.toml`, `package.json`, tsconfig files (including their `extends` chain), bundler and `.env` configs re-open the project. A lockfile change (an install) re-resolves imports.
- If the config stops loading, the last good results stay and the error shows at line 1 until it's fixed.
- A project unused for 15 minutes is closed, and opened again when next linted.

Problems with the project itself (a config that doesn't load, an add-on that can't load on this platform) are reported once per file, at line 1, by whichever detangle rule runs first.

**In CI, run `detangle check`.** The ESLint rules are for editor feedback. A file's result depends on other files, which `eslint --cache` doesn't know about, so a cached ESLint run can miss violations caused by changes elsewhere. `detangle check` (with `-f github` for annotations) is the authoritative gate for CI and pre-commit.

**Known limits.**

- One folder violation can show in many files: every import that creates it.
- Changes inside `node_modules` that don't touch a lockfile (`npm link`, editing a package by hand) aren't seen until a re-open, which a config or lockfile change, or restarting ESLint, causes.
- Files imported by a JavaScript rules config aren't watched; edit the config itself, or restart ESLint.
- With `eslint --concurrency N`, each worker scans the project and keeps its own copy.

## Fixing cycles

`detangle fix` removes import cycles and rule violations by rewriting the code, and keeps a change only when the project's own checks still pass.

```sh
detangle fix                                        # the project's type-check and `test` script judge every change
detangle fix --dry-run --diff                       # what would change; nothing is written, no check runs
detangle fix --typecheck 'pnpm check' --test 'pnpm vitest run'   # name the commands yourself
detangle fix --only type-only                       # one kind of rewrite
detangle fix -f json                                # the report as JSON
```

It works in rounds. Each rewrite is written, the dependency graph is rebuilt, and the rewrite stays only if the graph got better: no new violation of any rule, no import that stopped resolving, no more imports in cycles than before, and fewer of something. When no rewrite is left, the type-check and the tests run. If one fails, the change that broke it is found by bisection, undone and not tried again, and the rounds go on. The checks also run once on the untouched code first: `fix` refuses to start when they already fail, because then they can't judge anything.

The rewrites, from the safest on:

| `--only` | What it does |
| --- | --- |
| `type-only` | `import { T } from './x'` becomes `import type { T } from './x'` when the file only uses the names as types, and `export { T } from './x'` becomes `export type { T } from './x'` when the names are types where they are declared (`export * from` too, with TypeScript 5). TypeScript erases such an import anyway; saying so takes it out of the runtime graph. |
| `direct-import` | An import from an index file that merely passes names on (`export * from`, `export { x } from`, an import exported again) is rewritten to the modules that define the names: `import { a, b } from './index'` becomes `import { a } from './a'` and `import { b } from './b'`. |
| `move` | Declarations that a circular import needs are moved, text unchanged, out of the cycle: into the importing module when it is their only user, otherwise into a new sibling module below the cycle (`b.ts` → `bCore.ts`) that the old module imports and re-exports from. Declarations that need each other across files go into one new module (400 lines at most). When the imported side cannot move, the code that needs the cycle is lifted into a new module above it and its importers are redirected. |

What the rewrites leave alone:

- `type-only` and `direct-import` change import and export statements and nothing else. `move` also takes declarations out of a file and can create a file for them; their text is unchanged. Read the whole diff.
- Side-effect imports (`import './x'`), namespace imports, `require` and `import()`.
- A name the file uses as a value, and an unused name (it may be a JSX factory, or there for the module's side effects). A statement with some names used as types and some as values stays as it is: splitting it wouldn't remove the dependency.
- A type annotation inside a class that uses decorators. With `emitDecoratorMetadata` the compiler emits it as a value, and dependency injection reads it.
- Projects whose tsconfig keeps unused imports (`verbatimModuleSyntax`, `importsNotUsedAsValues`, `preserveValueImports`, set in the nearest `tsconfig.json` or one it extends): there the import still loads the module, so no rewrite turns it into a type import.
- `.vue` and `.svelte` files, declaration files, and files that don't parse.
- `direct-import` never reaches into another package: the importing file, the index file and the defining module share their nearest `package.json`. What the index file itself takes from another package (`export * from '@scope/utils'`) is imported the same way, by that name. It only passes over a module that loads without doing anything: imports, re-exports, types, functions, classes and variables set to plain values, with no call, no assignment and no side-effect import. The other modules that index file re-exports are not looked into: if one of them does something when it loads (registers itself, say) and nothing else loads it, only your checks will notice that the import no longer does. It skips an import with a comment inside it or a suppression (`@ts-ignore`, `eslint-disable`, …) on it.
- `move` only moves what loads without doing anything: functions, types, interfaces, enums, classes without decorators or static blocks, and variables set to plain values. It leaves a name that is exported under another name or as the default, anything assigned or used at load time by the code left behind, and files with decorators, dynamic relative imports or a namespace import of the module.

The new import is written the way the file writes its imports: quotes, semicolons, `{a}` or `{ a }`, line endings, `./x`, `./x.js` or `./x.ts`, `./dir` or `./dir/index`, and a path alias (`@/ui` → `@/ui/Button`) when other imports show the prefix stands for a directory. Names for a module the file already imports join that import.

Importing past an index file changes which modules a file loads and in what order. That is why the tests run: a project without a test command gets `fix` only with `--no-test`, and then only the type-check and the rules vouch for the result.

| Flag | |
| --- | --- |
| `--typecheck <command>` | The type-check. Default: a package.json script named `typecheck`, `type-check`, `check-types`, `check:types`, `types:check`, `test:typecheck`, `test:types`, `lint:types` or `tsc`, else the installed `tsc --noEmit -p .` |
| `--no-typecheck` | Keep changes without a type-check |
| `--test <command>` | The tests. Default: the package.json `test` script |
| `--no-test` | Keep changes without running tests |
| `--dry-run` | Report what would change, planning in a private copy; the project's files are only read, and no check runs |
| `--only <rewrite>` | Use only this rewrite (repeatable) |
| `--restart` | Discard the progress of an interrupted run: put its files back as they were and start over |
| `--diff` | Print the unified diff of what was changed (with `--dry-run`: would be) |
| `-f json` | The report as one JSON document on stdout |

Commands run from the project root through the shell, with `CI=true` so that test runners run once instead of watching. With neither a command nor `--no-…`, a check that can't be found is an error.

The JSON report:

| Field | Contents |
| --- | --- |
| `root` | The project root |
| `dry_run` | Whether this was a dry run (nothing was written) |
| `before`, `after` | `cycle_groups` (groups of modules that all reach each other), `modules_in_cycles`, `circular_edges` (imports that are part of a cycle) and `violations` (other rule violations between two local modules) |
| `cycle_groups_removed` | Groups of `before` none of whose modules is in a cycle any more |
| `checks` | Per check: `name` (`typecheck` or `test`), `command`, `runs` and `baseline_ms` (its time on the untouched code) |
| `changes` | Per rewrite: `kind`, `summary`, `files`, `status` (`kept`, `proposed` in a dry run, or `rejected`) and, when rejected, the `reason`: the graph didn't improve, or the end of the failing check's output |
| `diff` | Unified diff of everything kept (in a dry run: proposed) |

An index file in a cycle is taken out of it in one step, all its importers at once, when that leaves fewer imports in cycles; otherwise each importer is tried on its own. When the modules behind the index file import each other for real, going direct would only trade one import through the index file for several between them, and nothing is changed.

**Dry runs.** `--dry-run` never writes to the project. It plans in a copy kept in the cache directory below while it runs: the repository the project is in (up to the directory with `.git`; the project directory when there is none), with files hard-linked where the file system allows it and copied otherwise, and with each entry of a `node_modules` directory linked to the original rather than copied. What the project reads from outside that repository isn't in the copy, so for such a project a dry run can propose something else than a run would do. With `--restart` after an interrupted run, the files that run changed are put back first: that is the one case in which a dry run writes.

**Interrupted runs.** `fix` records its progress as it goes (in your cache directory: `$XDG_CACHE_HOME/detangle` or `~/.cache/detangle`, `%LOCALAPPDATA%\detangle` on Windows; not in `node_modules`, which an install replaces). If it is killed or times out, the checks it was running are stopped with it (as far as the system allows: on Windows, a process a check started in its very first moment can be missed, and where the system won't put the check in a job, the check runs on), and the tree may hold changes the checks have not passed yet; run `detangle fix` again with the same options and it continues: it puts the files back in a known state, runs the checks on the untouched tree and on what had passed once more (what they read may have changed), and picks up a search for a failing change where it stopped. While it plans for more than ten minutes with unchecked changes it runs the checks on what it has, so a long run always has checked work to return to. It refuses to continue over a file edited since the interruption. The changes it had made are judged by the dependency graph once more, as it is now: one that no longer improves it (the rules or other code changed in between) is undone and reported as rejected, with the changes planned after it. `--restart` puts every file back and starts from nothing; it does that before it looks for the check commands, so it works without them. One `fix` runs on a project at a time: a second one started meanwhile stops with a message (it holds a lock on a `.lock` file beside the progress file, which the system releases when the run ends).

The progress file says which files the next run writes, so `fix` only reads one it can trust. On Linux and macOS the directory in the cache directory is made for you alone (mode 700), and `fix` stops with a message when that directory, or the progress file, belongs to another user or can be written by others, or when the progress file is a symbolic link: delete the file, or make the directory yours alone. On Windows nothing is checked: `%LOCALAPPDATA%` is inside your profile, which other users can't write to unless its permissions were changed. Without a cache directory (neither `XDG_CACHE_HOME` nor `HOME` is set) the progress file is `.detangle-fix-progress.jsonl` in the project root, and only the file is checked: whoever can write to the project can change the code the checks run anyway.

`fix` exits 0 when it ran, whether or not cycles remain; run `detangle check` afterwards for the verdict. Run it on a clean working tree: it edits files in place, and `git diff` is the review.

## HTML report

`detangle report` writes one self-contained HTML file with no external requests, so it can be attached to CI runs or shared as a file. It has:

- **Violations**, grouped by rule, with a filter, severity toggles and the cycle behind every circular dependency.
- **Modules**, a sortable table (fan-in, fan-out, instability, cycle, violations). Selecting a module shows its imports, its importers, violations in both directions, and the shortest loop through it.
- **Cycles**, each strongly connected component with its shortest loop.
- **Folder graph**, an interactive map of folders. It picks a readable depth automatically, colours folder cycles red, and lets you zoom, pan and drag. Double-click a folder to open it, and use the breadcrumbs to go back up.

It follows the system light or dark theme. VS Code's 113k dependencies produce a 3.3 MB report.

### Adopting rules in a legacy codebase

```sh
detangle check --write-baseline .detangle-baseline.json   # record today's violations
detangle check --baseline .detangle-baseline.json         # fail only on new ones
detangle check --write-baseline --baseline-mode shrink-only   # drop fixed entries, never add new ones
```

With `options.baseline_stale = "warn"` (or `"info"`, `"error"`), entries that no longer occur are reported as `stale-baseline-entry`, so the baseline doesn't silently keep permission for violations that were fixed.

## Migrating to detangle

```sh
detangle migrate --dry-run   # preview the generated detangle.toml
detangle migrate             # write detangle.toml (+ .detangle-baseline.json)
detangle check               # same checks as before, much faster
```

`detangle migrate` looks at the project root, converts every dependency-rule setup it finds into one `detangle.toml`, and tells you what to change:

| Source | What's converted |
|---|---|
| **JavaScript rules configs** (`.js`, `.cjs`, `.mjs` or `.json` files declaring `forbidden`, `allowed` or `required` rules). These are recognised by content, not file name. | Every rule, `extends` presets, options, and the known-violations file they point at |
| **ESLint** (`eslint.config.*`, `.eslintrc.{js,cjs,json,yaml,yml}`, `package.json` `eslintConfig`) | `import/no-cycle` (with `maxDepth`), `import/no-restricted-paths` (zones, `except`, `basePath`, messages) and `import/no-extraneous-dependencies` (dev/optional/peer globs), also under `import-x`. `files`, `ignores` and `overrides` scoping carry over (an `"off"` for test files becomes a `path_not`), and so do the `import/resolver` webpack and TypeScript settings. Legacy `extends` chains are followed: relative files, shareable `eslint-config-*` packages and `plugin:…` configs. As in ESLint, a later severity-only setting keeps the rule's earlier options. |
| **Nx** (`@nx/enforce-module-boundaries` in an ESLint config) | Project discovery (`nx_projects`) and every depConstraint: `sourceTag` or `allSourceTags`, `onlyDependOnLibsWithTags` (including `[]`), `notDependOnLibsWithTags` (transitively, as Nx checks it), and `bannedExternalImports` / `allowedExternalImports` (matched against the import as Nx does). Options: `allow`, `enforceBuildableLibDependency` with `buildTargets`, `banTransitiveDependencies`, `allowCircularSelfDependency` and `checkDynamicDependenciesExceptions`. Nx's built-in checks: project cycles, imports of apps and e2e projects, relative imports across projects or outside every project, self-imports through the project's own alias, static imports of lazy-loaded libraries, and "a project without tags matching a constraint can't depend on libraries". Like Nx, `require()` calls aren't checked. |
| **eslint-plugin-boundaries** (`boundaries/dependencies`, `element-types`, `entry-point`, `external`, `no-unknown`) | `boundaries/elements` become `[[groups]]`: folder, file and full modes, `partialMatch`, `basePattern`, and captures. As in the plugin, a file belongs to its innermost element. `boundaries/ignore`, `boundaries/include` and `boundaries/dependency-nodes` carry over. Policies are replayed with the plugin's semantics: the last match wins, `disallow` beats `allow` within a policy, and a missing `default` means disallow. This works in the v6+ `{ to: { element: { type, types, captured } } }` format and the legacy `["type", { captured }]` format. Captured-value conditions (literal, glob, or comparing with the source through `{{ from.element.captured.x }}` / `${from.x}` templates) become `$1`-style rules. `entry-point` (allowed file paths inside elements), `external` (module names and paths) and `no-unknown` convert too. Not converted, with a warning: `no-private`, `no-unknown-files`, file descriptors, and selectors on `parent`, `path` or imported names. |
| **madge** (`.madgerc`, `package.json` `madge`, or `madge --circular` in a script) | A circular-dependency rule, `excludeRegExp`, `tsConfig`, `webpackConfig`, `skipTypeImports` |
| **Known-violation files** (JSON arrays of `{ from, to, rule: { name } }`) | `.detangle-baseline.json`, applied automatically through `options.baseline` |

Rules found in several places (for example a madge cycle check and a cycle rule) are merged, keeping the stricter severity. Anything that can't be converted exactly is listed at the top of `detangle.toml` for review instead of being silently loosened. `package.json` scripts that ran the old tools get a suggested `detangle check` replacement.

**Switching CI without surprises:** detangle finds cycles that other tools miss, so the first run may report more than before. `detangle check --write-baseline` records today's findings. From then on, `detangle check` fails only on new violations.

You can also run a JavaScript rules config directly without converting it: `detangle check -c rules.config.js`.

### Verified against the tools themselves

- **ESLint 9 + eslint-plugin-import 2.32**, on a project using all three rules with zones, `except`, file-scoped overrides and dev-dependency globs: detangle's migrated config reports **exactly the same 7 violations**, rule for rule, file for file, import for import.
- **ESLint 9 legacy configs with `extends`**: a zone from a relative config, `no-cycle` with `maxDepth: 1` from a shareable config (kept when the root sets `"warn"`), and a directory the shared config turned off but the root re-enabled. Detangle reports **exactly the same 7 findings**. `maxDepth` 1, 2 and 3 on a project with cycles of 2, 3 and 4 modules match the plugin exactly.
- **Nx 21** (`@nx/enforce-module-boundaries`), on a workspace with scope and type tags, an application, an untagged lib, a banned external, a relative cross-project import and project cycles: detangle flags **exactly the same 10 imports**. Adding a new tagged project afterwards is enforced without migrating again, because projects are rediscovered on every run.
- **Nx 21 options**, on a second workspace with `allow`, buildable libraries (executor and command targets), `banTransitiveDependencies` (a package declared only by another project, one not installed), a transitive `notDependOnLibsWithTags`, an empty `onlyDependOnLibsWithTags`, a `workspaces` package without an `nx` section, a project typed only by its `tsconfig.app.json`, an e2e project, a self-import through the project's alias, a relative import outside every project, a lazy-loaded library also imported statically, and `require()` and `import()` calls: **exactly the same 13 imports**. (Nx 21's `checkNestedExternalImports` compares the imported project's name with the nested package's name, so it never reports anything; detangle converts it to nothing.)
- **eslint-plugin-boundaries 7.2**, using both the legacy `rules` and v6+ `policies` formats, with a later `disallow` overriding an `allow` and a negated `!app` selector: **exactly the same 4 violations**.
- **eslint-plugin-boundaries 7.2 with captures**: modules and nested components compared through captured values, a literal captured value in a later `disallow`, a policy set without `default`, an ignored test file, `entry-point`, `external` (including a banned subpath) and `no-unknown`: **exactly the same 10 imports**. The legacy format with `basePattern`/`baseCapture`, a literal source condition, `boundaries/include` and `dependency-nodes: ["import"]` also matches exactly.
- **madge 8 on excalidraw** (873 modules): madge's own dependency graph puts 168 files on cycles. `madge --circular` lists 128 of them; detangle reports all 168, with no extras, in 0.03 s against madge's 2.5 s.
- **A JavaScript rules config with known violations:** all 14 known violations were carried into the baseline. The only findings left were genuine cycle dependencies the original setup never reported, each shown with its cycle.

## Cycle detection

On VS Code, checked against an independently computed ground truth, detangle finds all 1,945 dependencies that sit on a cycle, with no false positives. Each one is reported with a concrete cycle as evidence. `via` and `viaOnly` consider every simple cycle through a dependency, not just one arbitrary cycle.
