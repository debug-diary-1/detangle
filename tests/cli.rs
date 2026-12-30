use std::process::Command;

fn detangle(args: &[&str]) -> (String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("NO_COLOR", "1")
        // Configs see NODE_ENV/BABEL_ENV; keep the caller's shell out of it.
        .env_remove("NODE_ENV")
        .env_remove("BABEL_ENV")
        .output()
        .unwrap();
    (String::from_utf8(out.stdout).unwrap(), out.status.code().unwrap())
}

const FIXTURE: &str = "tests/fixtures/basic";

#[test]
fn check_reports_every_rule() {
    let (out, code) = detangle(&["check", FIXTURE, "-f", "json"]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let hits: Vec<(String, String, String)> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["rule"].as_str().unwrap().into(),
                x["from"].as_str().unwrap().into(),
                x["to"].as_str().unwrap_or("").into(),
            )
        })
        .collect();
    let has = |rule: &str, from: &str, to: &str| {
        assert!(
            hits.iter().any(|h| h.0 == rule && h.1 == from && h.2 == to),
            "missing {rule}: {from} → {to} in {hits:#?}"
        )
    };
    has("no-undeclared-deps", "src/features/cart/price.ts", "lodash");
    has("not-to-dev-dep", "src/features/cart/price.ts", "vitest");
    has("not-to-test", "src/features/user/profile.ts", "src/utils/helper.test.ts");
    has("not-to-unresolvable", "src/features/user/profile.ts", "./does-not-exist");
    has("no-circular", "src/features/cart/cart.ts", "src/features/cart/price.ts");
    has("no-orphans", "src/utils/orphan.ts", "");
    // Type-only cycle user ↔ profile must not be reported; @types/estree is declared.
    assert!(!hits.iter().any(|h| h.0 == "no-circular" && h.1.contains("user/")));
    assert!(!hits.iter().any(|h| h.2 == "estree"));
    assert_eq!(hits.len(), 7);
}

#[test]
fn resolves_tsconfig_paths_and_js_extensions() {
    let (out, _) = detangle(&["graph", FIXTURE, "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let index = v["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "src/index.ts")
        .unwrap();
    let deps: Vec<&str> = index["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["module"].as_str().unwrap())
        .collect();
    assert!(deps.contains(&"src/features/cart/cart.ts"), "{deps:?}"); // "@/features/cart/cart"
    assert!(deps.contains(&"src/features/user/user.ts"), "{deps:?}"); // "./features/user/user.js"
    assert!(deps.contains(&"react") && deps.contains(&"fs"), "{deps:?}");
}

/// Unresolvable imports `check` reports, as (from, to).
fn unresolvable(fixture: &str) -> Vec<(String, String)> {
    let (out, _) = detangle(&["check", fixture, "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .filter(|x| x["rule"] == "not-to-unresolvable")
        .map(|x| (x["from"].as_str().unwrap().into(), x["to"].as_str().unwrap().into()))
        .collect()
}

/// When the first matching `exports` condition points at a file that doesn't
/// exist, the next matching condition is tried, as TypeScript does (#18).
#[test]
fn exports_fall_through_to_the_next_condition() {
    let found = unresolvable("tests/fixtures/exports-fallthrough");
    assert!(!found.iter().any(|(from, _)| from == "src/a.ts"), "{found:?}");
}

/// Node matches the `module-sync` condition of `exports` for `import` and
/// for `require` (since 22.12): a package that has only that entry loads
/// in a JavaScript file that Node alone reads. TypeScript has no such
/// condition, so a file a tsconfig takes in keeps the compiler's answer,
/// and a condition Node doesn't know matches nothing.
#[test]
fn the_module_sync_condition_matches() {
    let files = [
        ("node_modules/sync/package.json", r#"{ "name": "sync", "version": "1.0.0", "type": "module", "exports": { ".": { "module-sync": "./index.js" } } }"#),
        ("node_modules/sync/index.js", "export default 1;\n"),
        ("node_modules/other/package.json", r#"{ "name": "other", "version": "1.0.0", "exports": { ".": { "module-async": "./index.js" } } }"#),
        ("node_modules/other/index.js", "export default 1;\n"),
        ("main.js", "import a from 'sync';\nimport b from 'other';\nexport default [a, b];\n"),
        ("checked/tsconfig.json", r#"{ "compilerOptions": { "moduleResolution": "bundler", "allowJs": true }, "include": ["*"] }"#),
        ("checked/a.ts", "import a from 'sync';\nexport default a;\n"),
        ("checked/b.js", "import a from 'sync';\nexport default a;\n"),
    ];
    let dir = std::env::temp_dir().join(format!("detangle-module-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{ "name": "m", "dependencies": { "sync": "1.0.0", "other": "1.0.0" } }"#).unwrap();
    for (path, contents) in files {
        std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        std::fs::write(dir.join(path), contents).unwrap();
    }
    let found = [targets_of(&dir, "main.js"), targets_of(&dir, "checked/a.ts"), targets_of(&dir, "checked/b.js")];
    std::fs::remove_dir_all(&dir).unwrap();
    let pair = |spec: &str, to: &str| (spec.to_string(), to.to_string());
    assert_eq!(found, [vec![pair("sync", "sync"), pair("other", "unresolvable")], vec![pair("sync", "unresolvable")], vec![pair("sync", "unresolvable")]]);
}

/// Node matches a package subpath against `exports` as it is written, a
/// `?` or `#` in it included: `require("pkg/queried?q=1")` is the entry
/// `"./queried?q=1"`. A subpath that `exports` only have without the query
/// isn't exported with it.
#[test]
fn an_exports_key_with_a_query_matches_the_subpath_as_written() {
    let dir = std::env::temp_dir().join(format!("detangle-exports-query-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
    std::fs::write(dir.join("package.json"), r#"{ "name": "q", "dependencies": { "pkg": "1.0.0" } }"#).unwrap();
    std::fs::write(dir.join("node_modules/pkg/package.json"), r##"{ "name": "pkg", "version": "1.0.0", "exports": { "./sub": "./index.js", "./queried?q=1": "./index.js", "./both?q=1#h": "./index.js", "./gone?q=1": "./gone.js" } }"##).unwrap();
    std::fs::write(dir.join("node_modules/pkg/index.js"), "module.exports = 1;\n").unwrap();
    std::fs::write(dir.join("main.js"), "require('pkg/queried?q=1');\nrequire('pkg/both?q=1#h');\nrequire('pkg/queried?q=2');\nrequire('pkg/gone?q=1');\n").unwrap();
    let found = targets_of(&dir, "main.js");
    std::fs::remove_dir_all(&dir).unwrap();
    let pair = |spec: &str, to: &str| (spec.to_string(), to.to_string());
    assert_eq!(found, [pair("pkg/queried?q=1", "pkg"), pair("pkg/queried?q=2", "unresolvable"), pair("pkg/gone?q=1", "unresolvable")]);
}

/// With no condition's file on disk, the import is still unresolvable.
#[test]
fn exports_with_no_existing_target_stay_unresolvable() {
    let found = unresolvable("tests/fixtures/exports-fallthrough");
    assert!(found.contains(&("src/b.ts".into(), "sdk/missing.js".into())), "{found:?}");
}

#[test]
fn a_list_of_exports_targets_gives_the_first_file_that_is_there_in_an_installed_package_too() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exports-array");
    let targets = |dir: &std::path::Path| {
        // `arr` is installed, and its `exports` have a list: TypeScript takes
        // the first target whose file is there, past a `null` in the list;
        // the resolver, as Node, stops at the first one. With no file of the
        // list there, the import stays unresolved.
        //
        // As for a package of the project's own: without the `source`
        // condition, the declaration that stands for every icon, for a name
        // the entry has a file for.
        assert_eq!(
            targets_of(dir, "packages/app/src/a.ts"),
            resolved(&[
                ("@w/icons/icons/Add", "packages/icons/icon.d.ts"),
                ("@w/icons/icons/Remove", "unresolvable"),
                ("@w/icons/none/Add", "unresolvable"),
                ("arr/x", "arr"),
                ("arr/gone", "unresolvable"),
            ])
        );
        // With the tsconfig's `source` condition: the file that one names.
        assert_eq!(
            targets_of(dir, "packages/parcel/src/a.ts"),
            resolved(&[("@w/icons/icons/Add", "packages/icons/svg/Add.svg"), ("@w/icons/icons/Remove", "unresolvable")])
        );
    };
    targets(&fixture);
    // The same through the link an install makes.
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-exports-array-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        std::fs::create_dir_all(dir.join("node_modules/@w")).unwrap();
        std::os::unix::fs::symlink("../../packages/icons", dir.join("node_modules/@w/icons")).unwrap();
        let dir = dir.canonicalize().unwrap();
        targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A declaration for an asset (`styles.css.d.ts`, or the `types` beside a
/// stylesheet in `exports`) says what importing it gives, not that the file
/// is there: a stylesheet that isn't built is reported, on a fresh clone and
/// once the package is linked, and resolves when it is built. A declaration
/// of anything else stands for its module, as for TypeScript.
#[test]
fn a_declaration_does_not_stand_for_a_missing_asset() {
    let dir = std::env::temp_dir().join(format!("detangle-asset-declarations-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/asset-declarations"), &dir);
    let targets = |styles: &str, theme: &str| {
        let expected = [
            ("./a.css", "unresolvable"),
            ("./c.svg", "unresolvable"),
            ("./foo.types", "src/foo.types.d.ts"),
            ("@x/ui/styles.css", styles),
            ("@x/ui/plain.css", "unresolvable"),
            ("@x/ui/theme", theme),
            ("@x/ui/js", "packages/ui/types/js.d.ts"),
            ("@x/ui/ok.css", "packages/ui/ok.css.d.ts"),
        ];
        assert_eq!(targets_of(&dir, "src/m.ts"), resolved(&expected));
    };
    targets("unresolvable", "unresolvable");
    #[cfg(unix)]
    {
        std::fs::create_dir_all(dir.join("node_modules/@x")).unwrap();
        std::os::unix::fs::symlink("../../packages/ui", dir.join("node_modules/@x/ui")).unwrap();
        targets("unresolvable", "unresolvable");
    }
    std::fs::create_dir_all(dir.join("packages/ui/dist")).unwrap();
    std::fs::write(dir.join("packages/ui/dist/theme.css"), "").unwrap();
    std::fs::write(dir.join("packages/ui/styles.css"), "").unwrap();
    targets("packages/ui/styles.css.d.cts", "packages/ui/types/theme.d.ts");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_list_of_exports_targets_stays_nodes_in_javascript_that_no_tsconfig_takes_in() {
    // A JavaScript file that a tsconfig takes in (`allowJs`) has its imports
    // resolved by TypeScript: the first target of a list whose file is
    // there. One that no tsconfig takes in is Node's alone, and Node takes
    // the first target of a list, there or not: the import fails, in a
    // package of the project's own as in an installed one.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exports-array");
    assert_eq!(targets_of(&dir, "scripts/checked/run.js"), resolved(&[("@w/icons/icons/Add", "packages/icons/icon.d.ts"), ("arr/x", "arr")]));
    assert_eq!(targets_of(&dir, "scripts/run.js"), resolved(&[("@w/icons/icons/Add", "unresolvable"), ("arr/x", "unresolvable")]));
}

/// Node's own modules include the ones it keeps under an underscore name
/// (`_http_common`, `_stream_readable`) and `inspector/promises`:
/// `require("_http_common")` loads in Node, so it isn't reported. A name
/// Node doesn't have still is.
#[test]
fn nodes_underscore_modules_are_builtin() {
    let dir = affected_project("underscore-builtins", &[("package.json", "{ \"name\": \"u\" }"), ("a.js", "require('_http_common');\nrequire('_stream_readable');\nrequire('inspector/promises');\nrequire('_http_uncommon');\n")]);
    let found = targets_of(&dir, "a.js");
    std::fs::remove_dir_all(&dir).unwrap();
    let pair = |spec: &str, to: &str| (spec.to_string(), to.to_string());
    assert_eq!(found, [pair("_http_common", "_http_common"), pair("_stream_readable", "_stream_readable"), pair("inspector/promises", "inspector/promises"), pair("_http_uncommon", "unresolvable")]);
}

#[test]
fn why_prints_shortest_chain() {
    let (out, code) = detangle(&["why", "src/index.ts", "helper.test.ts", "-C", FIXTURE]);
    assert_eq!(code, 0);
    let modules: Vec<&str> = out.lines().filter(|l| !l.starts_with(' ') && l.contains('/')).collect();
    assert_eq!(
        modules,
        [
            "src/index.ts",
            "src/features/cart/cart.ts",
            "src/features/user/profile.ts",
            "src/utils/helper.test.ts"
        ]
    );
}

#[test]
fn affected_lists_transitive_dependents() {
    let (out, _) = detangle(&["affected", "-C", FIXTURE, "src/features/user/user.ts"]);
    let got: Vec<&str> = out.lines().collect();
    assert_eq!(
        got,
        [
            "src/features/cart/cart.ts",
            "src/features/cart/price.ts",
            "src/features/user/profile.ts",
            "src/features/user/user.ts",
            "src/index.ts"
        ]
    );
}

#[test]
fn affected_why_explains_shortest_import_paths_and_changed_roots() {
    let (out, code) = detangle(&["affected", "-C", FIXTURE, "--why", "src/features/user/user.ts"]);
    assert_eq!(code, 0);
    assert_eq!(out, concat!(
        "src/features/cart/cart.ts → src/features/user/profile.ts → src/features/user/user.ts (changed)\n",
        "src/features/cart/price.ts → src/features/cart/cart.ts → src/features/user/profile.ts → src/features/user/user.ts (changed)\n",
        "src/features/user/profile.ts → src/features/user/user.ts (changed)\n",
        "src/features/user/user.ts (changed)\n",
        "src/index.ts → src/features/user/user.ts (changed)\n",
    ));
}

fn affected_project(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("detangle-affected-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"affected-fixture","private":true}"#).unwrap();
    for (path, contents) in files {
        std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        std::fs::write(dir.join(path), contents).unwrap();
    }
    dir
}

fn affected_run(dir: &std::path::Path, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .arg("affected").args(args).current_dir(dir).env("NO_COLOR", "1")
        .env_remove("NODE_ENV").env_remove("BABEL_ENV").output().unwrap();
    (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.code().unwrap())
}

#[test]
fn affected_json_filters_after_resource_traversal_and_retains_merged_edge_evidence() {
    let dir = affected_project("json-resources", &[
        ("src/data.json", "{}"),
        ("src/site.css", "body {}"),
        ("src/app.ts", "import './data.json'; import './site.css';"),
        ("src/app.test.ts", "import './app'; void import('./app.ts');"),
    ]);
    for seed in ["src/data.json", "src/site.css"] {
        let (out, err, code) = affected_run(&dir, &["-f", "json", seed, "--filter", r"\.test\.ts$"]);
        assert_eq!(code, 0, "{err}");
        let report: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["counts"], serde_json::json!({"inputs":1,"seeds":1,"affected":3,"displayed":1}));
        assert_eq!(report["scope"]["outputFilter"], r"\.test\.ts$");
        assert_eq!(report["affected"][0]["path"], serde_json::json!(["src/app.test.ts","src/app.ts",seed]));
        assert_eq!(report["affected"][0]["edges"][0], serde_json::json!({"from":"src/app.test.ts","to":"src/app.ts","specifiers":["./app","./app.ts"],"dependencyTypes":["local"]}));
    }
    let (out, err, code) = affected_run(&dir, &["--format", "text", "src/site.css"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "src/app.test.ts\nsrc/app.ts\nsrc/site.css\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_json_reports_empty_results_restrictions_and_analysis_gaps() {
    let dir = affected_project("json-limits", &[
        ("src/a.ts", "import './missing';"),
        ("src/b.ts", "export const b = ;"),
        ("detangle.toml", "[options]\nexclude_path = '^excluded/'\ninclude_only = '^(src/|[.]/)'\ndo_not_follow = 'opaque'\n"),
    ]);
    for args in [vec!["-f", "json"], vec!["-f", "json", "package.json", "unknown.ts"]] {
        let (out, err, code) = affected_run(&dir, &args);
        assert_eq!(code, 0, "{err}");
        let report: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["affected"], serde_json::json!([]));
        assert_eq!(report["counts"], serde_json::json!({"inputs":args.len()-2,"seeds":0,"affected":0,"displayed":0}));
        assert_eq!(report["scope"]["graphRestrictions"], serde_json::json!({"exclude_path":"^excluded/","include_only":"^(src/|[.]/)","do_not_follow":"opaque"}));
        let limits = report["limitations"].as_array().unwrap();
        for code in ["graph-restrictions", "unresolved-imports", "parse-errors", "dynamic-relationships-not-guaranteed"] {
            assert!(limits.iter().any(|l| l["code"] == code), "{report}");
        }
        let unresolved = limits.iter().find(|l| l["code"] == "unresolved-imports").unwrap();
        assert_eq!(unresolved["paths"], serde_json::json!(["src/a.ts"]));
        assert_eq!(unresolved["count"], 1);
        let errors = limits.iter().find(|l| l["code"] == "parse-errors").unwrap();
        assert_eq!(errors["paths"], serde_json::json!(["src/b.ts"]));
        assert!(errors["count"].as_u64().unwrap() > 0);
        if args.len() == 2 { assert_eq!(report["inputs"], serde_json::json!([])); }
        else {
            assert_eq!(report["inputs"][0]["classification"], "configuration");
            assert_eq!(report["inputs"][1]["classification"], "unmatched");
        }
    }
    for args in [vec!["-f", "json", "--filter", "["], vec!["-f", "json", "--since", "absent"]] {
        let (out, err, code) = affected_run(&dir, &args);
        assert_ne!(code, 0, "{err}");
        assert!(out.is_empty(), "{out}");
    }
    std::fs::write(dir.join("detangle.toml"), "[invalid").unwrap();
    let (out, err, code) = affected_run(&dir, &["-f", "json"]);
    assert_ne!(code, 0, "{err}");
    assert!(out.is_empty(), "{out}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_json_preserves_git_comparison_origins_and_deleted_configuration() {
    let dir = affected_project("json-git", &[
        ("src/root.ts", "export const root = 1;"),
        ("src/gone.ts", "export const gone = 1;"),
        ("src/app.ts", "import './root';"),
        ("tsconfig.json", "{}"),
    ]);
    let git = |args: &[&str]| {
        let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args).current_dir(&dir).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]); git(&["add", "-A"]); git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-qb", "feature"]);
    std::fs::write(dir.join("src/root.ts"), "export const root = 2;").unwrap();
    std::fs::remove_file(dir.join("src/gone.ts")).unwrap();
    std::fs::remove_file(dir.join("tsconfig.json")).unwrap();
    git(&["commit", "-qam", "feature"]);
    let head = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-q", "main"]);
    std::fs::write(dir.join("src/app.ts"), "import './root'; // main only").unwrap();
    git(&["commit", "-qam", "main moves"]); git(&["checkout", "-q", "feature"]);
    std::fs::write(dir.join("src/new.ts"), "export const n = 1;").unwrap();
    let (out, err, code) = affected_run(&dir, &["--format", "json", "--since", "main", "src/root.ts", "unknown.ts"]);
    assert_eq!(code, 0, "{err}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["comparison"], serde_json::json!({"mode":"merge-base-to-worktree","requestedReference":"main","resolvedBase":base,"head":head}));
    assert_eq!(report["counts"], serde_json::json!({"inputs":5,"seeds":2,"affected":3,"displayed":3}));
    assert_eq!(report["inputs"], serde_json::json!([
        {"path":"src/gone.ts","origins":{"explicit":false,"git":true},"classification":"deleted","module":null,"deleted":true},
        {"path":"src/new.ts","origins":{"explicit":false,"git":true},"classification":"module","module":"src/new.ts","deleted":false},
        {"path":"src/root.ts","origins":{"explicit":true,"git":true},"classification":"module","module":"src/root.ts","deleted":false},
        {"path":"tsconfig.json","origins":{"explicit":false,"git":true},"classification":"configuration","module":null,"deleted":true},
        {"path":"unknown.ts","origins":{"explicit":true,"git":false},"classification":"unmatched","module":null,"deleted":false}
    ]));
    let limitations = report["limitations"].as_array().unwrap();
    assert_eq!(limitations.iter().map(|l| l["code"].as_str().unwrap()).collect::<Vec<_>>(), ["historical-edges-not-analyzed","deleted-inputs-not-followed","configuration-impact-not-expanded","unmatched-inputs","dynamic-relationships-not-guaranteed"]);
    assert_eq!(limitations[1]["paths"], serde_json::json!(["src/gone.ts","tsconfig.json"]));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_json_reports_explicit_evidence_and_unique_seeds() {
    let dir = affected_project("json-explicit", &[
        ("src/root.ts", "export type Root = string;"),
        ("src/app.ts", "import type { Root } from './root'; export type App = Root;"),
        ("src/app.test.ts", "import './app';"),
    ]);
    let args = ["-f", "json", "src/root.ts", "./src/root.ts", "src/root.ts"];
    let (out, err, code) = affected_run(&dir, &args);
    assert_eq!(code, 0, "{err}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["schemaVersion"], 1);
    assert_eq!(report["comparison"], serde_json::json!({"mode":"explicit", "requestedReference":null,"resolvedBase":null,"head":null}));
    assert_eq!(report["scope"], serde_json::json!({"root":dunce::canonicalize(&dir).unwrap(),"basis":"current-graph","graphRestrictions":{},"outputFilter":null}));
    assert_eq!(report["counts"], serde_json::json!({"inputs":2,"seeds":1,"affected":3,"displayed":3}));
    assert_eq!(report["inputs"], serde_json::json!([
        {"path":"./src/root.ts","origins":{"explicit":true,"git":false},"classification":"module","module":"src/root.ts","deleted":false},
        {"path":"src/root.ts","origins":{"explicit":true,"git":false},"classification":"module","module":"src/root.ts","deleted":false}
    ]));
    assert_eq!(report["affected"][0], serde_json::json!({"module":"src/app.test.ts","reason":"dependent","seed":"src/root.ts",
        "path":["src/app.test.ts","src/app.ts","src/root.ts"],"edges":[
            {"from":"src/app.test.ts","to":"src/app.ts","specifiers":["./app"],"dependencyTypes":["local"]},
            {"from":"src/app.ts","to":"src/root.ts","specifiers":["./root"],"dependencyTypes":["local","type-only"]}
        ]}));
    assert_eq!(report["affected"][2], serde_json::json!({"module":"src/root.ts","reason":"changed","seed":"src/root.ts","path":["src/root.ts"],"edges":[]}));
    assert_eq!(report["limitations"][0]["code"], "dynamic-relationships-not-guaranteed");
    let (with_why, err, code) = affected_run(&dir, &["--format", "json", "--why", "src/root.ts", "./src/root.ts"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&with_why).unwrap(), report);
    let (out, err, code) = affected_run(&dir, &["-f", "json", "src/root.ts", "--filter", "no-match"]);
    assert_eq!(code, 0, "{err}");
    let filtered: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(filtered["affected"], serde_json::json!([]));
    assert_eq!(filtered["counts"], serde_json::json!({"inputs":1,"seeds":1,"affected":3,"displayed":0}));
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn affected_why_quotes_unusual_paths_without_splitting_explanations() {
    let dir = affected_project("escaped", &[
        ("src/a test.ts", "import './line\\nfeed';"),
        ("src/line\nfeed.ts", "export const n = 1;"),
    ]);
    let (out, err, code) = affected_run(&dir, &["--why", "src/line\nfeed.ts"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "\"src/a test.ts\" → \"src/line\\nfeed.ts\" (changed)\n\"src/line\\nfeed.ts\" (changed)\n");
    let (out, err, code) = affected_run(&dir, &["-f", "json", "src/line\nfeed.ts"]);
    assert_eq!(code, 0, "{err}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["affected"][0]["path"], serde_json::json!(["src/a test.ts", "src/line\nfeed.ts"]));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_why_reports_current_graph_scope_and_available_limitations() {
    let dir = affected_project("limits", &[
        ("src/a.ts", "import './missing';"),
        ("src/b.ts", "export const n = ;"),
        ("detangle.toml", "[options]\nexclude_path = '^excluded/'\ninclude_only = '^(src/|[.]/)'\ndo_not_follow = 'opaque'\n"),
    ]);
    let (out, err, code) = affected_run(&dir, &["--why", "package.json", "unknown.ts", "--filter", "test"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.is_empty(), "{out}");
    for expected in ["current-graph static dependency reachability", "filter=\"test\"", "exclude_path", "include_only", "do_not_follow",
        "configuration-impact-not-expanded", "package.json", "unmatched-inputs", "unknown.ts", "graph-restrictions",
        "unresolved-imports", "parse-errors", "src/a.ts", "dynamic-relationships-not-guaranteed"] {
        assert!(err.contains(expected), "missing {expected}: {err}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn affected_why_rejects_unsupported_git_path_encoding() {
    use std::io::Write;
    let dir = affected_project("encoding", &[("src/a.ts", "export const a = 1;")]);
    for args in [vec!["init", "-q"], vec!["add", "-A"], vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-qm", "base"]] {
        assert!(Command::new("git").args(args).current_dir(&dir).output().unwrap().status.success());
    }
    // Put the raw pathname in Git's index: some filesystems cannot create it.
    let blob = Command::new("git").args(["rev-parse", "HEAD:src/a.ts"]).current_dir(&dir).output().unwrap();
    let mut entry = format!("100644 {}\t", String::from_utf8(blob.stdout).unwrap().trim()).into_bytes();
    entry.extend_from_slice(b"bad-\xff.txt\0");
    let mut index = Command::new("git").args(["update-index", "-z", "--index-info"]).current_dir(&dir)
        .stdin(std::process::Stdio::piped()).spawn().unwrap();
    index.stdin.take().unwrap().write_all(&entry).unwrap();
    assert!(index.wait().unwrap().success());
    assert!(Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-qm", "raw path"])
        .current_dir(&dir).output().unwrap().status.success());
    let (out, err, code) = affected_run(&dir, &["--why", "--since", "HEAD"]);
    assert_ne!(code, 0, "{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("unsupported Git path encoding") && err.contains("UTF-8"), "{err}");
    let (out, err, code) = affected_run(&dir, &["--format", "json", "--since", "HEAD"]);
    assert_ne!(code, 0, "{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("unsupported Git path encoding"), "{err}");
    let (_, err, code) = affected_run(&dir, &["--since", "HEAD"]);
    assert_eq!(code, 0, "{err}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_why_chooses_stable_shortest_paths_with_diamonds_cycles_and_multiple_roots() {
    let dir = affected_project("ties", &[
        ("src/root-a.ts", "import './root-z'; export const a = 1;"),
        ("src/root-z.ts", "export const z = 1;"),
        ("src/a.ts", "import './root-a'; import './b';"),
        ("src/b.ts", "import './root-a'; import './a';"),
        ("src/diamond.ts", "import './b'; import './a';"),
        ("src/both.ts", "import './root-z'; import './root-a';"),
    ]);
    let expected = concat!(
        "src/a.ts → src/root-a.ts (changed)\n",
        "src/b.ts → src/root-a.ts (changed)\n",
        "src/both.ts → src/root-a.ts (changed)\n",
        "src/diamond.ts → src/a.ts → src/root-a.ts (changed)\n",
        "src/root-a.ts (changed)\nsrc/root-z.ts (changed)\n",
    );
    for roots in [["src/root-z.ts", "src/root-a.ts", "./src/root-a.ts"], ["src/root-a.ts", "src/root-a.ts", "src/root-z.ts"]] {
        let (out, err, code) = affected_run(&dir, &["--why", roots[0], roots[1], roots[2]]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, expected);
        assert!(err.contains("2 changed modules → 6 affected"), "{err}");
        let (out, err, code) = affected_run(&dir, &["-f", "json", roots[0], roots[1], roots[2]]);
        assert_eq!(code, 0, "{err}");
        let report: serde_json::Value = serde_json::from_str(&out).unwrap();
        let records = report["affected"].as_array().unwrap();
        assert_eq!(records.iter().map(|r| &r["path"]).collect::<Vec<_>>(), vec![
            &serde_json::json!(["src/a.ts", "src/root-a.ts"]),
            &serde_json::json!(["src/b.ts", "src/root-a.ts"]),
            &serde_json::json!(["src/both.ts", "src/root-a.ts"]),
            &serde_json::json!(["src/diamond.ts", "src/a.ts", "src/root-a.ts"]),
            &serde_json::json!(["src/root-a.ts"]),
            &serde_json::json!(["src/root-z.ts"]),
        ]);
        assert_eq!(report["counts"]["seeds"], 2);
        assert_eq!(records[4]["seed"], "src/root-a.ts");
        assert_eq!(records[5]["seed"], "src/root-z.ts");
        assert_eq!(records[5]["edges"], serde_json::json!([]));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_why_filters_results_after_following_resources_and_type_only_edges() {
    let dir = affected_project("resources", &[
        ("src/style.css", "body {}"),
        ("src/data.json", "{}"),
        ("src/types.ts", "export type A = string;"),
        ("src/app.ts", "import './style.css'; import data from './data.json'; import type { A } from './types'; export type B = A;"),
        ("src/app.test.ts", "import type { B } from './app';"),
    ]);
    for root in ["src/style.css", "src/data.json", "src/types.ts"] {
        let (out, err, code) = affected_run(&dir, &["--why", root, "--filter", r"\.test\.ts$"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, format!("src/app.test.ts → src/app.ts → {root} (changed)\n"));
        let (out, err, code) = affected_run(&dir, &[root]);
        assert_eq!(code, 0, "{err}");
        let mut expected = vec!["src/app.test.ts", "src/app.ts", root];
        expected.sort();
        assert_eq!(out.lines().collect::<Vec<_>>(), expected);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_why_respects_restrictions_without_inventing_edges() {
    let dir = affected_project("restricted", &[
        ("src/root.ts", "export const a = 1;"),
        ("src/middle.ts", "import './root';"),
        ("src/test.ts", "import './middle';"),
    ]);
    for setting in ["exclude_path = 'middle'", "include_only = '(root|test)'", "do_not_follow = 'middle'"] {
        std::fs::write(dir.join("detangle.toml"), format!("[options]\n{setting}\n")).unwrap();
        let (out, err, code) = affected_run(&dir, &["--why", "src/root.ts"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "src/root.ts (changed)\n", "{setting}: {err}");
        assert!(err.contains("graph-restrictions"), "{err}");
    }
    // A retained do-not-follow node can itself be a seed through incoming edges.
    let (out, err, code) = affected_run(&dir, &["--why", "src/middle.ts"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "src/middle.ts (changed)\nsrc/test.ts → src/middle.ts (changed)\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_reports_type_only_restrictions_without_changing_selection() {
    let dir = affected_project("type-only-restriction", &[
        ("src/types.ts", "export type Value = string;"),
        ("src/app.ts", "import type { Value } from './types'; export const value: Value = 'a';"),
    ]);
    for enabled in [false, true] {
        std::fs::write(dir.join("detangle.toml"), format!("[options]\nignore_type_only = {enabled}\n")).unwrap();
        let expected = if enabled { "src/types.ts\n" } else { "src/app.ts\nsrc/types.ts\n" };
        let (plain, err, code) = affected_run(&dir, &["src/types.ts"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(plain, expected);
        let (out, err, code) = affected_run(&dir, &["--why", "src/types.ts"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, if enabled { "src/types.ts (changed)\n" } else { "src/app.ts → src/types.ts (changed)\nsrc/types.ts (changed)\n" });
        assert_eq!(err.contains("graph restriction: ignore_type_only=true"), enabled, "{err}");
        assert_eq!(err.contains("limitation [graph-restrictions]"), enabled, "{err}");
        let (out, err, code) = affected_run(&dir, &["-f", "json", "src/types.ts"]);
        assert_eq!(code, 0, "{err}");
        let report: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["scope"]["graphRestrictions"], if enabled { serde_json::json!({"ignore_type_only":true}) } else { serde_json::json!({}) });
        assert_eq!(report["affected"].as_array().unwrap().iter().map(|m| m["module"].as_str().unwrap()).collect::<Vec<_>>(), expected.lines().collect::<Vec<_>>());
        assert_eq!(report["limitations"].as_array().unwrap().iter().any(|l| l["code"] == "graph-restrictions"), enabled);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_reports_dynamic_import_restrictions_without_changing_selection() {
    let dir = affected_project("dynamic-restriction", &[
        ("src/lazy.ts", "export const value = 'a';"),
        ("src/app.ts", "export const load = () => import('./lazy');"),
    ]);
    for enabled in [false, true] {
        std::fs::write(dir.join("detangle.toml"), format!("[options]\nexclude_dynamic = {enabled}\n")).unwrap();
        let expected = if enabled { "src/lazy.ts\n" } else { "src/app.ts\nsrc/lazy.ts\n" };
        let (plain, err, code) = affected_run(&dir, &["src/lazy.ts"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(plain, expected);
        let (out, err, code) = affected_run(&dir, &["--why", "src/lazy.ts"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, if enabled { "src/lazy.ts (changed)\n" } else { "src/app.ts → src/lazy.ts (changed)\nsrc/lazy.ts (changed)\n" });
        assert_eq!(err.contains("graph restriction: exclude_dynamic=true"), enabled, "{err}");
        assert_eq!(err.contains("limitation [graph-restrictions]"), enabled, "{err}");
        let (out, err, code) = affected_run(&dir, &["-f", "json", "src/lazy.ts"]);
        assert_eq!(code, 0, "{err}");
        let report: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["scope"]["graphRestrictions"], if enabled { serde_json::json!({"exclude_dynamic":true}) } else { serde_json::json!({}) });
        assert_eq!(report["affected"].as_array().unwrap().iter().map(|m| m["module"].as_str().unwrap()).collect::<Vec<_>>(), expected.lines().collect::<Vec<_>>());
        assert_eq!(report["limitations"].as_array().unwrap().iter().any(|l| l["code"] == "graph-restrictions"), enabled);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_why_empty_results_and_fatal_inputs_are_distinct() {
    let dir = affected_project("failures", &[("src/a.ts", "export const a = 1;")]);
    for args in [vec!["--why"], vec!["--why", "src/a.ts", "--filter", "no-matches"], vec!["--why", "absent.ts"]] {
        let (out, err, code) = affected_run(&dir, &args);
        assert_eq!(code, 0, "{err}");
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("current-graph"), "{err}");
    }
    for args in [vec!["--why", "src/a.ts", "--filter", "["], vec!["--why", "--since", "HEAD"], vec!["--why", "-C", "nonexistent-directory"]] {
        let (out, err, code) = affected_run(&dir, &args);
        assert_ne!(code, 0, "{err}");
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("error:"), "{err}");
    }
    std::fs::write(dir.join("detangle.toml"), "[broken config").unwrap();
    let (out, err, code) = affected_run(&dir, &["--why", "src/a.ts"]);
    assert_ne!(code, 0, "{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("error:"), "{err}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_does_not_report_empty_patterns_or_disabled_graph_restrictions() {
    let dir = affected_project("empty-restrictions", &[
        ("src/a.ts", "export const a = 1;"),
        ("detangle.toml", "[options]\nexclude_path = ''\ninclude_only = ''\ndo_not_follow = ''\nignore_type_only = false\nexclude_dynamic = false\n"),
    ]);
    let (out, err, code) = affected_run(&dir, &["--why", "src/a.ts"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "src/a.ts (changed)\n");
    assert!(!err.contains("graph-restrictions") && !err.contains("graph restriction:"), "{err}");
    let (out, err, code) = affected_run(&dir, &["-f", "json", "src/a.ts"]);
    assert_eq!(code, 0, "{err}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["scope"]["graphRestrictions"], serde_json::json!({}));
    assert!(!report["limitations"].as_array().unwrap().iter().any(|l| l["code"] == "graph-restrictions"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn affected_since_compares_from_the_merge_base() {
    let dir = std::env::temp_dir().join(format!("detangle-affected-git-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let write = |p: &str, s: &str| std::fs::write(dir.join(p), s).unwrap();
    write("package.json", r#"{"name":"r","private":true}"#);
    write("src/a.ts", "import { b } from './b';\nexport const a = b;\n");
    write("src/b.ts", "export const b = 1;\n");
    write("src/c.ts", "export const c = 1;\n");
    write("src/d.ts", "import { c } from './c';\nexport const d = c;\n");
    write("src/gone.ts", "export const gone = 1;\n");
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "base"]);
    git(&["checkout", "-qb", "feature"]);
    // The branch: b.ts edited and gone.ts deleted (committed), package.json
    // edited (unstaged), new.ts added (untracked).
    write("src/b.ts", "export const b = 2;\n");
    std::fs::remove_file(dir.join("src/gone.ts")).unwrap();
    git(&["commit", "-qam", "feature"]);
    write("package.json", r#"{"name":"r","private":true,"version":"1.0.0"}"#);
    write("src/new.ts", "export const n = 1;\n"); // imports nothing that changed
    // main moves on after the branch: c.ts changes there.
    git(&["checkout", "-q", "main"]);
    write("src/c.ts", "export const c = 2;\n");
    git(&["commit", "-qm", "main moves on", "src/c.ts"]);
    git(&["checkout", "-q", "feature"]);

    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.code().unwrap())
    };
    let (out, err, code) = run(&["affected", "--since", "main"]);
    assert_eq!(code, 0, "{err}");
    // c.ts changed only on main, so neither it nor d.ts is affected.
    assert_eq!(out.lines().collect::<Vec<_>>(), ["src/a.ts", "src/b.ts", "src/new.ts"], "{err}");
    assert!(err.contains("2 changed modules, 1 deleted, 1 config → 3 affected"), "{err}");
    assert!(err.contains("deleted: src/gone.ts"), "{err}");
    assert!(err.contains("config changed: package.json"), "{err}");

    let (out, err, code) = run(&["affected", "--since", "main", "--why"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "src/a.ts → src/b.ts (changed)\nsrc/b.ts (changed)\nsrc/new.ts (changed)\n");
    for expected in ["historical-edges-not-analyzed", "deleted-inputs-not-followed", "configuration-impact-not-expanded", "src/gone.ts", "package.json"] {
        assert!(err.contains(expected), "{err}");
    }
    let (_, err, code) = run(&["affected", "--why", "--since", "no-such-ref"]);
    assert_ne!(code, 0);
    assert!(err.contains("no-such-ref"), "{err}");

    let (_, err, code) = run(&["affected", "--since", "no-such-ref"]);
    assert_ne!(code, 0);
    assert!(err.contains("no-such-ref"), "{err}");
    write("tsconfig.json", "{}");
    git(&["add", "tsconfig.json"]);
    git(&["commit", "-qm", "tracked config"]);
    std::fs::remove_file(dir.join("tsconfig.json")).unwrap();
    let (_, err, code) = run(&["affected", "--why", "--since", "HEAD"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.lines().any(|line| line.contains("deleted-inputs-not-followed") && line.contains("tsconfig.json")), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn backreference_rules() {
    let dir = std::env::temp_dir().join(format!("detangle-cfg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("detangle.toml");
    std::fs::write(
        &cfg,
        r#"
[[forbidden]]
name = "no-cross-feature"
severity = "error"
from = { path = '^src/features/([^/]+)/' }
to = { path = '^src/features/', path_not = '^src/features/$1/' }
"#,
    )
    .unwrap();
    let (out, code) = detangle(&["check", FIXTURE, "-c", cfg.to_str().unwrap(), "-f", "json"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let pairs: Vec<(&str, &str)> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["from"].as_str().unwrap(), x["to"].as_str().unwrap()))
        .collect();
    assert_eq!(pairs, [("src/features/cart/cart.ts", "src/features/user/profile.ts")]);
}

/// An `options` path filter that fails while matching can't say which files
/// and dependencies belong to the graph, so the run fails; one that isn't a
/// regex fails too, where it used to be dropped.
#[test]
fn a_path_filter_that_fails_fails_the_run() {
    let dir = std::env::temp_dir().join(format!("detangle-pf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/legacy")).unwrap();
    let long = "a".repeat(40);
    std::fs::write(dir.join("package.json"), r#"{ "name": "pf", "private": true }"#).unwrap();
    std::fs::write(dir.join("src/x.ts"), format!("import './legacy/{long}b';\n")).unwrap();
    std::fs::write(dir.join(format!("src/legacy/{long}b.ts")), "export {};\n").unwrap();
    let check = |option: &str| {
        let rule = "[[forbidden]]\nname = \"no-legacy\"\nseverity = \"error\"\nfrom = { path = '^src/x' }\nto = { path = 'legacy' }\n";
        std::fs::write(dir.join("detangle.toml"), format!("[options]\n{option}\n{rule}")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", dir.to_str().unwrap()]).env("NO_COLOR", "1").output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    assert_eq!(check("").0, Some(1));
    // The last alternative matches; the first backtracks exponentially
    // before the engine gets there.
    let slow = r"(?:(a+)(?!z))+c$|b\.ts$";
    for option in ["include_only", "exclude_path", "do_not_follow"] {
        let (code, stderr) = check(&format!("{option} = '{slow}|x'"));
        assert_eq!(code, Some(2), "{option}: {stderr}");
        assert!(stderr.contains(&format!("options.{option}: regex")) && stderr.contains("failed on"), "{option}: {stderr}");
        let (code, stderr) = check(&format!("{option} = '('"));
        assert_eq!(code, Some(2), "{option}: {stderr}");
        assert!(stderr.contains(&format!("options.{option}: invalid regex")), "{option}: {stderr}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A pattern that exhausts the regex engine's backtracking budget can't say
/// whether it matches; the run must fail rather than pass the rule.
#[test]
fn a_regex_that_fails_while_matching_fails_the_run() {
    let dir = std::env::temp_dir().join(format!("detangle-rx-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let long = "a".repeat(40);
    std::fs::write(dir.join("package.json"), r#"{ "name": "rx", "private": true }"#).unwrap();
    std::fs::write(dir.join("src/x.ts"), format!("import './{long}b';\n")).unwrap();
    std::fs::write(dir.join(format!("src/{long}b.ts")), "export {};\n").unwrap();
    // The second alternative matches the import; the first backtracks
    // exponentially before the engine gets there.
    std::fs::write(
        dir.join("detangle.toml"),
        r#"
[[forbidden]]
name = "backtracks"
severity = "error"
from = { path = '^src/x' }
to = { path = '^src/(?:(a+)(?!z))+c$|b\.ts$' }
"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", dir.to_str().unwrap()]).env("NO_COLOR", "1").output().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("rule 'backtracks'"), "{stderr}");
    assert!(stderr.contains("(?:(a+)(?!z))+c$"), "{stderr}");
    assert!(stderr.contains(&format!("src/{long}b.ts")), "{stderr}");
}

/// An alias key that exhausts the backtracking budget can't say whether it
/// applies; the import must not be resolved as if there were no alias.
#[test]
fn an_alias_regex_that_fails_while_matching_fails_the_run() {
    let dir = std::env::temp_dir().join(format!("detangle-alias-rx-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let long = "a".repeat(40);
    std::fs::write(dir.join("package.json"), r#"{ "name": "rx", "private": true }"#).unwrap();
    std::fs::write(dir.join("src/x.ts"), format!("import '@x/{long}b';\n")).unwrap();
    std::fs::write(dir.join(format!("src/{long}b.ts")), "export {};\n").unwrap();
    // The second alternative matches the import; the first backtracks
    // exponentially before the engine gets there. Without the alias the
    // import is an unknown package, and the rule has nothing to forbid.
    std::fs::write(
        dir.join("detangle.toml"),
        r#"
[options]
cache = true

[options.aliases]
'^@x/(?:(a+)(?!z))+c$|^@x/' = "./src/"

[[forbidden]]
name = "no-a"
severity = "error"
from = { path = '^src/x' }
to = { path = '^src/a' }
"#,
    )
    .unwrap();
    // Twice: the second run reads the parse cache, which must not hide the failure.
    for run in 1..=2 {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", dir.to_str().unwrap()]).env("NO_COLOR", "1").output().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "run {run}: {stderr}");
        assert!(stderr.contains("alias"), "run {run}: {stderr}");
        assert!(stderr.contains("(?:(a+)(?!z))+c$"), "run {run}: {stderr}");
        assert!(stderr.contains(&format!("@x/{long}b")), "run {run}: {stderr}");
        assert!(dir.join("node_modules/.cache/detangle").is_dir(), "run {run}: no cache was written");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn baseline_suppresses_known_violations() {
    let bl = std::env::temp_dir().join(format!("detangle-bl-{}.json", std::process::id()));
    let bl = bl.to_str().unwrap();
    assert_eq!(detangle(&["check", FIXTURE, "--write-baseline", bl]).1, 0);
    let (_, code) = detangle(&["check", FIXTURE, "--baseline", bl]);
    std::fs::remove_file(bl).unwrap();
    assert_eq!(code, 0);
}

#[test]
fn vue_svelte_angular() {
    let (out, _) = detangle(&["graph", "tests/fixtures/frameworks", "-f", "json", "--externals"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mut edges: Vec<String> = vec![];
    for m in v["modules"].as_array().unwrap() {
        for d in m["dependencies"].as_array().unwrap() {
            let types: Vec<&str> = d["types"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect();
            edges.push(format!("{} -> {} [{}]", m["id"].as_str().unwrap(), d["module"].as_str().unwrap(), types.join(",")));
        }
    }
    for want in [
        "src/main.ts -> src/App.vue [local]",
        "src/main.ts -> src/components/Button.svelte [local]",
        "src/App.vue -> src/components/Hello.vue [local]",
        "src/App.vue -> src/types.ts [local,type-only]",
        "src/components/Hello.vue -> src/util.ts [local]",
        "src/components/Button.svelte -> src/util.ts [local]",
        "src/components/Button.svelte -> svelte [npm]",
        "src/app/app.component.ts -> @angular/core [npm]",
        "src/app/app.component.ts -> src/app/app.component.html [local,resource]",
        "src/app/app.component.ts -> ./missing.component.css [unresolvable,resource]",
        "src/app/app.component.ts -> src/util.ts [local,dynamic]",
    ] {
        assert!(edges.iter().any(|e| e == want), "missing {want}\n{edges:#?}");
    }
    // `<script>` inside the template and the CDN script in <svelte:head> are not imports.
    assert!(!edges.iter().any(|e| e.contains("cdn.example") || e.contains("not code")), "{edges:#?}");
}

#[test]
fn runs_javascript_rule_configs() {
    let (out, code) = detangle(&["check", FIXTURE, "-c", "tests/fixtures/rules.config.json", "-f", "json"]);
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mut got: Vec<String> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|x| format!("{} {} -> {}", x["rule"].as_str().unwrap(), x["from"].as_str().unwrap(), x["to"].as_str().unwrap_or("-")))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            "no-circular src/features/cart/cart.ts -> src/features/cart/price.ts",
            "no-circular src/features/cart/price.ts -> src/features/cart/cart.ts",
            "no-cross-feature src/features/cart/cart.ts -> src/features/user/profile.ts",
            // `node_modules/react/` also matches the npm package.
            "no-non-package-json src/features/cart/price.ts -> lodash",
            "not-to-unresolvable src/features/user/profile.ts -> ./does-not-exist",
            // helper.test.ts has one dependent; orphan.ts has none.
            "utils-must-be-shared src/utils/helper.test.ts -> -",
            "utils-must-be-shared src/utils/orphan.ts -> -",
        ]
    );
}

#[test]
fn init_converts_javascript_rule_configs() {
    let dir = std::env::temp_dir().join(format!("detangle-init-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(["init", dir.to_str().unwrap(), "--from", "tests/fixtures/rules.config.json"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("6 forbidden, 0 allowed, 1 required"), "{stdout}");
    assert!(toml.contains("\"npm-bundled\""), "{toml}");
    assert!(toml.contains("path_not = \"^src/features/$1/\""), "{toml}");
}

#[test]
fn html_report_embeds_the_analysis() {
    let file = std::env::temp_dir().join(format!("detangle-report-{}.html", std::process::id()));
    let (out, code) = detangle(&["report", FIXTURE, "-o", file.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}");
    let html = std::fs::read_to_string(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    let start = html.find(r#"<script id="data" type="application/json">"#).unwrap();
    let body = &html[start..];
    let json = &body[body.find('>').unwrap() + 1..body.find("</script>").unwrap()];
    // Nothing inside the data block may close the script tag early.
    assert!(!json.contains("</"));
    let d: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(d["project"], "basic");
    assert_eq!(d["v"].as_array().unwrap().len(), 7);
    assert_eq!(d["e"].as_array().unwrap().len() % 3, 0);
    assert!(d["m"].as_array().unwrap().iter().any(|m| m == "src/features/cart/cart.ts"));
    // Self-contained: no external resources.
    assert!(!html.contains("http://") && !html.contains("https://"));
}

#[test]
fn webpack_babel_and_native_aliases() {
    let (out, _) = detangle(&["graph", "tests/fixtures/aliases", "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let index = v["modules"].as_array().unwrap().iter().find(|m| m["id"] == "src/index.js").unwrap();
    let mut got: Vec<String> = index["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| format!("{} -> {}", d["specifier"].as_str().unwrap(), d["module"].as_str().unwrap()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            "@components/Button -> src/components/Button.jsx", // webpack alias
            "@feature/cart -> src/features/cart/index.js",     // babel regex alias
            "@lib/strings -> src/lib/strings.js",              // detangle.toml alias
            "rootmod -> src/roots/rootmod.js",                 // babel root
            "theme -> src/shared/theme.js",                    // webpack resolve.modules
            "utils -> src/utils/index.js",                     // webpack `utils$`
            "utils/other -> utils/other",                      // `$` is exact: unresolved
            "~/components/Card -> src/components/Card.jsx",    // babel alias
            // "legacy-lib" is aliased to `false`: no dependency at all.
        ]
    );
}

#[test]
fn vite_aliases() {
    let (out, _) = detangle(&["graph", "tests/fixtures/vite", "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mut got: Vec<String> = vec![];
    for m in v["modules"].as_array().unwrap().iter().filter(|m| m["id"].as_str().unwrap().starts_with("src/")) {
        for d in m["dependencies"].as_array().unwrap() {
            got.push(format!("{}: {} -> {}", m["id"].as_str().unwrap(), d["specifier"].as_str().unwrap(), d["module"].as_str().unwrap()));
        }
    }
    got.sort();
    assert_eq!(
        got,
        [
            "src/App.vue: @/components/Card.vue -> src/components/Card.vue", // inside <script setup>
            "src/main.ts: #utils/format -> src/utils/format.ts",             // root-relative "/src/utils"
            "src/main.ts: @/App.vue -> src/App.vue",                         // fileURLToPath(new URL(...))
            "src/main.ts: rel/thing -> src/local/thing.ts",                  // relative: from the importer
            "src/main.ts: ~/theme -> src/shared/theme.ts",                   // RegExp find with $1
        ]
    );
}

/// What each alias in tests/fixtures/config-env resolved to, e.g. "mode/production".
fn config_env_targets(extra: &[&str]) -> Vec<String> {
    let mut args = vec!["graph", "tests/fixtures/config-env", "-f", "json"];
    args.extend(extra);
    let (out, code) = detangle(&args);
    assert_eq!(code, 0, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let index = v["modules"].as_array().unwrap().iter().find(|m| m["id"] == "src/index.js").unwrap();
    index["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            let m = d["module"].as_str().unwrap();
            m.trim_start_matches("src/").trim_end_matches("/index.js").to_string()
        })
        .collect()
}

#[test]
fn config_env_defaults() {
    assert_eq!(
        config_env_targets(&[]),
        ["api/dev", "mode/development", "node-env/development", "var/none", "cli/serve", "cmd/serve", "vmode/development", "benv/development", "dotenv/base", "expanded/base-x"]
    );
}

#[test]
fn config_env_from_detangle_toml() {
    let cfg = std::env::temp_dir().join(format!("detangle-config-env-{}.toml", std::process::id()));
    std::fs::write(
        &cfg,
        r#"
[options]
webpack_config = "webpack.config.js"
vite_config = "vite.config.mjs"
babel_config = "babel.config.js"

[options.config_env]
mode = "production"
command = "build"
webpack_env = { production = true }
vars = { API_TARGET = "staging" }
"#,
    )
    .unwrap();
    let got = config_env_targets(&["-c", cfg.to_str().unwrap()]);
    std::fs::remove_file(&cfg).unwrap();
    assert_eq!(
        got,
        // NODE_ENV follows mode/command; Babel's api.env() follows NODE_ENV.
        ["api/prod", "mode/production", "node-env/production", "var/staging", "cli/build", "cmd/build", "vmode/production", "benv/production", "dotenv/prod", "expanded/prod-x"]
    );
}

#[test]
fn config_env_mode_flag() {
    let got = config_env_targets(&["--mode", "staging"]);
    assert_eq!(got[1], "mode/staging");
    assert_eq!(got[6], "vmode/staging");
}

/// Like `config_env_targets`, with extra environment variables for detangle.
fn config_env_targets_with(extra: &[&str], vars: &[(&str, &str)]) -> Vec<String> {
    let mut args = vec!["graph", "tests/fixtures/config-env", "-f", "json"];
    args.extend(extra);
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(&args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env_remove("NODE_ENV")
        .env_remove("BABEL_ENV")
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let index = v["modules"].as_array().unwrap().iter().find(|m| m["id"] == "src/index.js").unwrap();
    index["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["module"].as_str().unwrap().trim_start_matches("src/").trim_end_matches("/index.js").to_string())
        .filter(|m| m.starts_with("dotenv/") || m.starts_with("expanded/"))
        .collect()
}

#[test]
fn dotenv_precedence() {
    // Shell environment beats .env files (and feeds their expansions).
    assert_eq!(config_env_targets_with(&[], &[("DOTENV_TARGET", "shell")]), ["dotenv/shell", "expanded/shell-x"]);
    // detangle.toml `vars` beat the shell.
    let cfg = std::env::temp_dir().join(format!("detangle-dotenv-vars-{}.toml", std::process::id()));
    std::fs::write(
        &cfg,
        "[options]\nwebpack_config = \"webpack.config.js\"\n[options.config_env]\nvars = { DOTENV_TARGET = \"vars\" }\n",
    )
    .unwrap();
    let with_vars = config_env_targets_with(&["-c", cfg.to_str().unwrap()], &[("DOTENV_TARGET", "shell")]);
    // `env_files = false` turns loading off.
    std::fs::write(&cfg, "[options]\nwebpack_config = \"webpack.config.js\"\n[options.config_env]\nenv_files = false\n").unwrap();
    let disabled = config_env_targets_with(&["-c", cfg.to_str().unwrap()], &[]);
    std::fs::remove_file(&cfg).unwrap();
    // Expansion inside .env uses the same precedence, so `vars` win there too.
    assert_eq!(with_vars, ["dotenv/vars", "expanded/vars-x"]);
    assert_eq!(disabled, ["dotenv/none", "expanded/none"]);
}

#[test]
fn migrate_dry_run_merges_every_source() {
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(["migrate", "tests/fixtures/migrate", "--dry-run"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let toml_text = String::from_utf8(out.stdout).unwrap();
    let summary = String::from_utf8(out.stderr).unwrap();
    // Nothing is written in a dry run.
    assert!(!std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/migrate/detangle.toml").exists());

    let cfg: toml::Value = toml::from_str(&toml_text).unwrap();
    let names: Vec<&str> = cfg["forbidden"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["no-circular", "app-not-to-test", "import/no-cycle", "import/no-restricted-paths"]);
    // madge's and the rules config's circular rules merged at the stricter severity.
    assert_eq!(cfg["forbidden"][0]["severity"].as_str(), Some("error"));
    // ESLint: the test-file override turned into path_not; the zone kept its message.
    assert_eq!(cfg["forbidden"][2]["from"]["path_not"].as_str(), Some(r"^(?:.*/)?[^/]*\.test\.ts$"));
    assert_eq!(cfg["forbidden"][3]["comment"].as_str(), Some("lib must not depend on app"));
    // maxDepth 3: cycles of up to 4 modules.
    assert_eq!(cfg["forbidden"][2]["to"]["max_cycle_length"].as_integer(), Some(4));
    let options = &cfg["options"];
    assert_eq!(options["exclude_path"].as_str(), Some(r"\.stories\.ts$")); // madge
    assert!(options["exclude"].as_array().unwrap().iter().any(|g| g.as_str() == Some("generated/**"))); // ESLint ignorePatterns
    assert_eq!(options["baseline"].as_str(), Some(".detangle-baseline.json"));

    for expected in [
        "known.json  1 known violations",
        "\"deps\": \"some-dep-checker --config .deps-rules.json src\"",
        "\"cycles\": \"madge --circular --extensions ts src\"",
        "\"cycles\": \"detangle check\"",
    ] {
        assert!(summary.contains(expected), "missing {expected:?} in:\n{summary}");
    }
}

#[test]
fn migrate_writes_config_and_baseline() {
    let dir = std::env::temp_dir().join(format!("detangle-migrate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/migrate"), &dir);
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), out.status.code().unwrap())
    };
    let (out, code) = run(&["migrate"]);
    assert_eq!(code, 0, "{out}");
    assert!(dir.join("detangle.toml").is_file() && dir.join(".detangle-baseline.json").is_file());
    // A second run refuses to overwrite.
    assert_ne!(run(&["migrate"]).1, 0);
    // The known violation is baselined; the lib ⇄ app cycle is new.
    let (out, _) = run(&["check", "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let rules: Vec<&str> = v.as_array().unwrap().iter().map(|x| x["rule"].as_str().unwrap()).collect();
    assert!(!rules.contains(&"app-not-to-test"), "{rules:?}");
    assert!(rules.contains(&"no-circular") && rules.contains(&"import/no-restricted-paths"), "{rules:?}");
    // Accept today's findings; check is then clean.
    assert_eq!(run(&["check", "--write-baseline"]).1, 0);
    assert_eq!(run(&["check"]).1, 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn empty_exclude_keeps_the_project() {
    // The rules config the JavaScript rules tool generates has `exclude: []`.
    // Migrated, it must not exclude every file; nor may an empty pattern
    // written in detangle.toml.
    let dir = std::env::temp_dir().join(format!("detangle-empty-exclude-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"r","private":true}"#).unwrap();
    std::fs::write(dir.join("src/a.ts"), "import { b } from './b';\nexport const a = 1;\n").unwrap();
    std::fs::write(dir.join("src/b.ts"), "import { a } from './a';\nexport const b = a;\n").unwrap();
    std::fs::write(
        dir.join(".rules.cjs"),
        "module.exports = { forbidden: [{ name: 'no-circular', severity: 'error', from: {}, to: { circular: true } }], options: { exclude: [], doNotFollow: [] } };\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), out.status.code().unwrap())
    };
    let cycles = |out: &str| {
        let v: serde_json::Value = serde_json::from_str(out).unwrap();
        v.as_array().unwrap().iter().filter(|x| x["rule"] == "no-circular").count()
    };
    assert_eq!(run(&["migrate"]).1, 0);
    let (out, code) = run(&["check", "-f", "json"]);
    assert_eq!((cycles(&out), code), (2, 1), "{out}");

    std::fs::write(
        dir.join("detangle.toml"),
        "[options]\nexclude_path = \"\"\ndo_not_follow = \"\"\n\n[[forbidden]]\nname = \"no-circular\"\nseverity = \"error\"\nto = { circular = true }\n",
    )
    .unwrap();
    let (out, _) = run(&["check", "-f", "json"]);
    assert_eq!(cycles(&out), 2, "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn says_when_declared_packages_are_not_installed() {
    // A fresh CI checkout without `npm ci`: every import of a declared
    // package is unresolvable. `check` says why, once.
    let dir = std::env::temp_dir().join(format!("detangle-not-installed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"r","private":true,"dependencies":{"dayjs":"1","@s/ui":"1"}}"#).unwrap();
    std::fs::write(dir.join("src/a.ts"), "import d from 'dayjs';\nimport { b } from '@s/ui/button';\nimport x from 'undeclared';\nexport const a = [d, b, x];\n").unwrap();
    std::fs::write(dir.join("src/b.ts"), "import d from 'dayjs';\nexport const c = d;\n").unwrap();
    let run = |format: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", format]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
    };
    let note = "3 imports of 2 declared packages don't resolve because they aren't installed (@s/ui, dayjs)";
    let (_, err) = run("text");
    assert!(err.contains(note), "{err}");
    let (out, _) = run("github");
    assert!(out.lines().any(|l| l.starts_with("::warning title=detangle::") && l.contains(note)), "{out}");
    let (out, _) = run("markdown");
    assert!(out.contains(note), "{out}");
    let (out, err) = run("json");
    assert!(err.contains(note) && serde_json::from_str::<serde_json::Value>(&out).is_ok(), "{err}");

    // Installed, though not completely: no note. `@s/ui` and `undeclared`
    // are ordinary unresolvable imports then.
    std::fs::create_dir_all(dir.join("node_modules/dayjs")).unwrap();
    let (_, err) = run("text");
    assert!(!err.contains("installed"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn says_when_imports_point_at_build_output_that_is_not_built() {
    // A fresh clone, installed but not built. Tests import the git-ignored
    // output folder, an example imports the package by name (its `exports`
    // point into a folder that isn't there), the bin script imports that folder, and
    // a source file imports a generated file that .gitignore names. They
    // stay errors; `check` says the one thing to do, once.
    let dir = std::env::temp_dir().join(format!("detangle-not-built-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["src", "test", "examples", "bin", "node_modules/left-pad"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("package.json"), r#"{"name":"diffy","main":"./libcjs/index.js","exports":"./libcjs/index.js","dependencies":{"dayjs":"1"}}"#).unwrap();
    std::fs::write(dir.join(".gitignore"), "node_modules\nlibesm/\nsrc/typegen.d.ts\n*.gen.js\n").unwrap();
    std::fs::write(dir.join("test/a.js"), "import '../libesm/a.js';\nimport '../libesm/patch/b.js';\n").unwrap();
    std::fs::write(dir.join("examples/e.js"), "import 'diffy';\n").unwrap();
    std::fs::write(dir.join("bin/cli.js"), "import '../libcjs/cli.js';\n").unwrap();
    std::fs::write(dir.join("src/types.ts"), "import './typegen';\n").unwrap();
    // Not build output: a file that isn't there, a file only `*.gen.js`
    // covers, and a package that isn't installed.
    // Nor is what a fixture would generate for itself (also git-ignored).
    std::fs::write(dir.join("src/x.js"), "import './gone.js';\nimport './y.gen.js';\nimport 'dayjs';\nimport '../test/fixtures/app/libesm/out.js';\n").unwrap();
    std::fs::create_dir_all(dir.join("test/fixtures/app")).unwrap();
    let run = |format: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", format]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.code().unwrap())
    };
    let note = "5 imports point at build output that isn't there (libcjs/, libesm/, src/typegen.d.ts): build the project and run again";
    let (_, err, code) = run("text");
    assert!(err.contains(&format!("note: {note}\n")), "{err}");
    assert_eq!(code, 1, "the imports are still errors");
    let (out, _, _) = run("github");
    assert!(out.lines().any(|l| l == format!("::warning title=detangle::{note}")), "{out}");
    let (out, _, _) = run("markdown");
    assert!(out.contains(&format!("> {note}\n")), "{out}");
    let (out, err, code) = run("json");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(err.contains(note) && code == 1, "{err}");
    assert_eq!(v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-unresolvable").count(), 9, "{v:#}");

    // Nothing installed either: each import is in one of the two notes.
    std::fs::remove_dir_all(dir.join("node_modules")).unwrap();
    let (_, err, _) = run("text");
    let both = format!("note: 1 import of 1 declared package doesn't resolve because it isn't installed (dayjs); install dependencies (for example `npm ci`) before `detangle check`. Also, {note}\n");
    assert!(err.contains(&both), "{err}");

    // Built: no note, and the four that were never build output remain.
    for (file, body) in [("libesm/a.js", ""), ("libesm/patch/b.js", ""), ("libcjs/index.js", ""), ("libcjs/cli.js", ""), ("src/typegen.d.ts", "export {};\n")] {
        std::fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
        std::fs::write(dir.join(file), body).unwrap();
    }
    let (out, err, _) = run("json");
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!err.contains("build output"), "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-unresolvable").count(), 4, "{v:#}");
}

#[test]
fn the_note_on_build_output_asks_each_folder_for_itself() {
    // The same import from two files of a folder, and the same text from
    // another folder where it names something else: `./typegen` is build
    // output (git-ignored) from src/ only.
    let dir = std::env::temp_dir().join(format!("detangle-not-built-folders-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["src", "test"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("package.json"), r#"{"name":"diffy"}"#).unwrap();
    std::fs::write(dir.join(".gitignore"), "libesm/\nsrc/typegen.d.ts\n").unwrap();
    std::fs::write(dir.join("src/more.ts"), "import './typegen';\n").unwrap();
    std::fs::write(dir.join("src/types.ts"), "import './typegen';\n").unwrap();
    std::fs::write(dir.join("test/a.js"), "import '../libesm/a.js';\n").unwrap();
    std::fs::write(dir.join("test/b.js"), "import '../libesm/a.js';\nimport './typegen';\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let (out, err) = (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap());
    assert!(err.contains("4 imports point at build output that isn't there (libesm/, src/typegen.d.ts): build the project and run again"), "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-unresolvable").count(), 5, "{v:#}");
}

#[test]
fn tsconfig_with_a_missing_extends_keeps_its_own_paths() {
    // `extends` names a package that isn't installed: TypeScript reports it
    // and still applies the file's own `paths` and `baseUrl`. So does detangle.
    let extending = |options: &str| {
        format!("{{\n  // a comment, as tsconfigs have\n  \"extends\": \"some-missing-pkg/tsconfig.base\",\n  \"compilerOptions\": {options},\n}}\n")
    };
    for (name, files, spec) in [
        ("paths", vec![("tsconfig.json", extending(r#"{"paths": {"@src/*": ["./src/*"]}}"#))], "@src/"),
        ("base-url", vec![("tsconfig.json", extending(r#"{"baseUrl": "src"}"#))], ""),
        // A solution-style tsconfig: its own `paths`, and `references` to a
        // project whose `extends` chain reaches the missing package.
        (
            "references",
            vec![
                ("tsconfig.json", r#"{"compilerOptions": {"paths": {"@src/*": ["./src/*"]}}, "files": [], "references": [{"path": "./tsconfig.app.json"}]}"#.to_string()),
                ("tsconfig.app.json", r#"{"extends": "./tsconfig.base.json", "include": ["src"]}"#.to_string()),
                ("tsconfig.base.json", extending(r#"{"paths": {"@src/*": ["./src/*"]}}"#)),
            ],
            "@src/",
        ),
    ] {
        let dir = std::env::temp_dir().join(format!("detangle-ts-extends-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"r","private":true}"#).unwrap();
        for (file, body) in &files {
            std::fs::write(dir.join(file), body).unwrap();
        }
        std::fs::write(dir.join("src/a.ts"), format!("import {{ b }} from '{spec}b';\nexport const a = 1;\n")).unwrap();
        std::fs::write(dir.join("src/b.ts"), format!("import {{ a }} from '{spec}a';\nexport const b = a;\n")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        let (stdout, stderr) = (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap());
        let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let rules: Vec<&str> = v.as_array().unwrap().iter().map(|x| x["rule"].as_str().unwrap()).collect();
        assert_eq!(rules, ["no-circular", "no-circular"], "{name}: {stdout}");
        assert!(stderr.contains("tsconfig.json") && stderr.contains("some-missing-pkg/tsconfig.base"), "{name}: {stderr}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn tsconfig_extends_is_read_from_a_workspace_package_that_is_not_installed() {
    // A fresh clone: packages/*/tsconfig.json extend "@acme/tsconfig/base.json",
    // a package of this workspace that nothing has linked into node_modules.
    // Its `paths` still apply, relative to the base (and to `${configDir}`).
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(["check", "tests/fixtures/tsconfig-workspace-extends", "-f", "json"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let (stdout, stderr) = (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap());
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let unresolvable: Vec<(&str, &str)> = v
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["rule"] == "not-to-unresolvable")
        .map(|x| (x["from"].as_str().unwrap(), x["to"].as_str().unwrap()))
        .collect();
    // What's left is truly broken: a file that isn't there, and the base's
    // alias in a tsconfig whose own `paths` replace the base's.
    assert_eq!(unresolvable, [("packages/app/src/main.ts", "@lib/gone"), ("packages/web/src/index.ts", "@lib/util")], "{stdout}");
    assert!(stderr.contains("\"@acme/tsconfig/base.json\" isn't installed") && stderr.contains("packages/tsconfig"), "{stderr}");
    assert!(!stderr.contains("can't be found"), "{stderr}");
}

/// A tsconfig whose `files` name only the entry points: TypeScript compiles
/// what they import too, with the same `paths`, so an alias in a file the
/// tsconfig doesn't list resolves through it (here inherited by `extends`).
#[test]
fn tsconfig_paths_apply_to_files_its_entry_points_import() {
    let fixture = "tests/fixtures/tsconfig-entry-files";
    let (out, _) = detangle(&["graph", fixture, "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let modules = v["modules"].as_array().unwrap();
    let deps_of = |id: &str| -> Vec<&str> {
        let module = modules.iter().find(|m| m["id"] == id).unwrap();
        module["dependencies"].as_array().unwrap().iter().map(|d| d["module"].as_str().unwrap()).collect()
    };
    let deps = deps_of("src/app.ts");
    assert!(deps.contains(&"src/routes.ts"), "{deps:?}"); // "@/routes"
    // A Vue component that an entry file imports.
    assert_eq!(deps_of("src/App.vue"), ["src/routes.ts"]);
    // An import that resolves without the tsconfig keeps its target: the
    // installed package, also where `paths` has an entry for the name.
    assert!(deps.contains(&"lib") && !deps.contains(&"src/local-lib.ts"), "{deps:?}");
    // Still reported: the alias of a tsconfig that doesn't list the file,
    // when one further up includes it; the alias in a file that another
    // tsconfig, without it, includes; in a JavaScript file, which a tsconfig
    // without `allowJs` never compiles; in a component and a file that no
    // entry file leads to; an alias to a file that isn't there; and a name
    // that only matches a file by adding `.json`, which TypeScript never adds.
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    let expected = [s("other/pkg/test.ts", "~/entry"), s("other/x.ts", "@/routes"), s("scripts/tool.mjs", "@/routes"), s("src/Unused.vue", "@/routes"), s("src/app.ts", "@/gone"), s("src/app.ts", "@/settings"), s("src/unused.ts", "@/routes")];
    assert_eq!(unresolvable(fixture), expected);
}

/// A tsconfig's `paths` are for the files its program holds: the ones it
/// names and the ones those import, also by way of a file the scan leaves
/// out. Any other file below it has nothing from it: a showcase that
/// declares an npm package isn't given the source that `paths` has for the
/// name, and an alias in a script or an unused file is reported.
#[test]
fn tsconfig_paths_stay_with_the_files_of_the_program() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tsconfig-outside-program");
    for file in ["shared/used.ts", "shared/behind.ts"] {
        assert_eq!(targets_of(&dir, file), resolved(&[("@lib/util", "src/util.ts")]), "{file}");
    }
    for file in ["shared/unused.ts", "bench/run.js"] {
        assert_eq!(targets_of(&dir, file), resolved(&[("@lib/util", "unresolvable")]), "{file}");
    }
    assert_eq!(targets_of(&dir, "showcase/app/app.js"), resolved(&[("deck", "unresolvable")]));
}

/// A component's imports have the `paths` of the project that includes it,
/// as `vue-tsc` and `svelte-check` compile it: a project the nearest
/// tsconfig.json only `references`, whether its `include` names the folder
/// or the extension, and also when its `extends` isn't installed.
#[test]
fn components_have_the_paths_of_the_referenced_project_that_includes_them() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tsconfig-components");
    for project in ["dir", "named", "base"] {
        let util = format!("{project}/src/util.ts");
        let expected = resolved(&[("@/util", util.as_str()), ("@/gone", "unresolvable")]);
        assert_eq!(targets_of(&dir, &format!("{project}/src/App.vue")), expected, "{project}");
    }
    assert_eq!(targets_of(&dir, "dir/src/Page.svelte"), resolved(&[("@/util", "dir/src/util.ts"), ("@/gone", "unresolvable")]));
    assert_eq!(targets_of(&dir, "base/scripts/Outside.vue"), resolved(&[("@/util", "unresolvable")]));
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

/// Migrates a fixture copy and returns the imports flagged by `detangle check`
/// as (file, specifier) — group-scope violations expanded to their imports.
fn migrated_flagged_imports(fixture: &str) -> std::collections::BTreeSet<(String, String)> {
    let dir = std::env::temp_dir().join(format!("detangle-{fixture}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture), &dir);
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["migrate"]);
    let violations: serde_json::Value = serde_json::from_str(&run(&["check", "-f", "json"])).unwrap();
    let graph: serde_json::Value = serde_json::from_str(&run(&["graph", "-f", "json", "--externals"])).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let mut out = std::collections::BTreeSet::new();
    for v in violations.as_array().unwrap() {
        if v["scope"] == "group" {
            // Group violations list the imports behind them.
            for i in v["imports"].as_array().unwrap() {
                out.insert((i["from"].as_str().unwrap().to_string(), i["specifier"].as_str().unwrap().to_string()));
            }
            continue;
        }
        let (from, to) = (v["from"].as_str().unwrap(), v["to"].as_str());
        for m in graph["modules"].as_array().unwrap() {
            if m["id"] != from {
                continue;
            }
            for d in m["dependencies"].as_array().unwrap() {
                if to == d["module"].as_str() {
                    out.insert((from.to_string(), d["specifier"].as_str().unwrap().to_string()));
                }
            }
        }
    }
    out
}

#[test]
fn nx_boundaries_match_nx() {
    // Exactly the imports real Nx 21 (@nx/enforce-module-boundaries) flags on this workspace.
    let expected: std::collections::BTreeSet<(String, String)> = [
        ("apps/shop/src/index.js", "@org/shop-feature"),
        ("libs/admin/feature/src/index.js", "../../../shared/util/src/index.js"),
        ("libs/legacy/src/index.js", "@org/shared-util"),
        ("libs/shared/data/src/index.js", "@org/shared-util"),
        ("libs/shared/util/src/index.js", "@org/shared-data"),
        ("libs/shop/feature/src/index.js", "@org/admin-feature"),
        ("libs/shop/feature/src/index.js", "@org/shop-ui"),
        ("libs/shop/feature/src/index.js", "@org/shop-app"),
        ("libs/shop/ui/src/index.js", "@org/shop-feature"),
        ("libs/shop/ui/src/index.js", "lodash"),
    ]
    .into_iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(migrated_flagged_imports("nx-workspace"), expected);
}

#[test]
fn element_boundaries_match_eslint_plugin_boundaries() {
    // Exactly the imports real eslint-plugin-boundaries 7.2 flags on this project.
    let expected: std::collections::BTreeSet<(String, String)> = [
        ("src/features/cart/index.js", "../user/index.js"),
        ("src/features/cart/index.js", "../../utils/fmt.js"),
        ("src/ui/button/index.js", "../../features/cart/index.js"),
        ("src/utils/fmt.js", "../app/main.js"),
    ]
    .into_iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(migrated_flagged_imports("boundaries"), expected);
}

/// (file, specifier) pairs from a list of `("file", "specifier")`.
fn pairs(list: &[(&str, &str)]) -> std::collections::BTreeSet<(String, String)> {
    list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

#[test]
fn no_cycle_max_depth_matches_eslint_plugin_import() {
    // Exactly the imports eslint-plugin-import 2.32 no-cycle flags with maxDepth 2:
    // cycles of up to 3 modules (a↔b, c→d→e, j↔k, j→l→m), not f→g→h→i.
    let expected = pairs(&[
        ("src/a.js", "./b.js"),
        ("src/b.js", "./a.js"),
        ("src/c.js", "./d.js"),
        ("src/d.js", "./e.js"),
        ("src/e.js", "./c.js"),
        ("src/j.js", "./k.js"),
        ("src/j.js", "./l.js"),
        ("src/k.js", "./j.js"),
        ("src/l.js", "./m.js"),
        ("src/m.js", "./j.js"),
    ]);
    assert_eq!(migrated_flagged_imports("cycle-depth"), expected);
}

#[test]
fn eslint_extends_match_eslint() {
    // Exactly what ESLint 9 (legacy config mode) reports: no-restricted-paths
    // from a relative extends, no-cycle's maxDepth 1 from a shareable config
    // kept by the root's severity-only "warn", and src/core re-enabled by it.
    let expected = pairs(&[
        ("src/app/a.js", "./b.js"),
        ("src/app/a.js", "../lib/l.js"),
        ("src/app/b.js", "./a.js"),
        ("src/core/x.js", "./y.js"),
        ("src/core/y.js", "./x.js"),
        ("src/lib/l.js", "../app/a.js"),
    ]);
    assert_eq!(migrated_flagged_imports("eslint-extends"), expected);
}

#[test]
fn nx_options_match_nx() {
    // Exactly the imports real Nx 21 flags with allow, enforceBuildableLibDependency,
    // banTransitiveDependencies and checkNestedExternalImports on, including the
    // transitive notDependOnLibsWithTags, an empty onlyDependOnLibsWithTags, a
    // workspaces package without an `nx` section, projectType inferred from
    // tsconfig.app.json, a self-import through the project's alias, a relative
    // import outside every project and a static import of a lazy-loaded lib.
    // `allow` exempts @org/legacy; require() isn't checked.
    let expected = pairs(&[
        ("apps/app/src/static.js", "@org/ui"),
        ("libs/bridge/src/index.js", "@org/server"),
        ("libs/bridge/src/index.js", "chalk"),
        ("libs/empty/src/index.js", "@org/feat"),
        ("libs/feat/src/index.js", "@org/bridge"),
        ("libs/feat/src/index.js", "@org/ui"),
        ("libs/feat/src/index.js", "left-pad"),
        ("libs/ui/src/index.js", "not-installed-pkg"),
        ("libs/ui/src/more.js", "@org/app-e2e"),
        ("libs/ui/src/more.js", "@org/notype"),
        ("libs/ui/src/more.js", "@org/plain"),
        ("libs/ui/src/self.js", "@org/ui"),
        ("libs/util/src/index.js", "../../../tools/helper.js"),
    ]);
    assert_eq!(migrated_flagged_imports("nx-options"), expected);
}

#[test]
fn boundaries_captures_match_eslint_plugin_boundaries() {
    // Exactly what real eslint-plugin-boundaries 7.2 reports: captured values
    // compared through `{{ from.element.captured.x }}`, `{{ from.x }}` and legacy
    // `${from.x}` templates, a literal captured value in a later disallow,
    // components nested in modules (the innermost element wins), no policy
    // matching component → module (no `default`, so disallowed), ignored test
    // files, entry-point, external (a banned subpath too) and no-unknown.
    let expected = pairs(&[
        ("src/app/main.js", "../misc/stuff.js"),
        ("src/helpers/format/index.js", "../internal/index.js"),
        ("src/helpers/format/index.js", "fs"),
        ("src/helpers/format/index.js", "lodash/fp"),
        ("src/modules/auth/components/login/index.js", "../../../cart/components/list/index.js"),
        ("src/modules/auth/components/login/index.js", "../../index.js"),
        ("src/modules/auth/components/login/index.js", "lodash"),
        ("src/modules/auth/index.js", "../../helpers/format/util.js"),
        ("src/modules/auth/index.js", "../../helpers/internal/index.js"),
        ("src/modules/auth/index.js", "../cart/components/list/index.js"),
    ]);
    assert_eq!(migrated_flagged_imports("boundaries-captures"), expected);
}

#[test]
fn boundaries_legacy_syntax_matches_eslint_plugin_boundaries() {
    // Exactly what real eslint-plugin-boundaries 7.2 reports for the legacy
    // `element-types` format: `["type", { captured }]` selectors on both sides
    // (`${from.domain}` and a literal source condition), basePattern +
    // baseCapture, boundaries/include (scripts/ is left out) and
    // dependency-nodes ["import"] (require(), import() and re-exports unchecked).
    let expected = pairs(&[
        ("src/domains/shop/features/list/index.js", "../../../billing/features/pay/index.js"),
        ("src/shared/util/index.js", "../../domains/shop/features/cart/index.js"),
    ]);
    assert_eq!(migrated_flagged_imports("boundaries-legacy"), expected);
}

#[test]
fn rule_conditions_match_the_js_rules_tool() {
    // What the JavaScript rules tool flags per dependency with these rules:
    // ancestor (true/false), exoticallyRequired / exoticRequire(Not),
    // npm-bundled, and viaOnly / via with dependency types (a type-only
    // cycle is left out, the cycle through import() is caught).
    let (out, _) = detangle(&["check", "tests/fixtures/conditions", "-c", "tests/fixtures/conditions/rules.config.cjs", "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let got: std::collections::BTreeSet<String> =
        v.as_array().unwrap().iter().map(|x| format!("{} {} -> {}", x["rule"].as_str().unwrap(), x["from"].as_str().unwrap(), x["to"].as_str().unwrap())).collect();
    let want: std::collections::BTreeSet<String> = [
        "bundled src/a/b/deep.ts -> lodash",
        "exotic src/a/b/deep.ts -> src/a/b/ex1.ts",
        "exotic src/a/b/deep.ts -> src/a/b/ex2.ts",
        "lazy-cycles src/c6.ts -> src/c7.ts",
        "lazy-cycles src/c7.ts -> src/c6.ts",
        "need src/a/b/deep.ts -> src/a/b/ex2.ts",
        "not-need src/a/b/deep.ts -> src/a/b/ex1.ts",
        "not-up src/a/b/deep.ts -> left",
        "not-up src/a/b/deep.ts -> lodash",
        "not-up src/a/b/deep.ts -> src/a/b/ex1.ts",
        "not-up src/a/b/deep.ts -> src/a/b/ex2.ts",
        "not-up src/a/b/deep.ts -> src/a/b/sib.ts",
        "up src/a/b/deep.ts -> src/a/mid.ts",
        "up src/a/b/deep.ts -> src/top.ts",
        "value-cycles src/c3.ts -> src/c4.ts",
        "value-cycles src/c4.ts -> src/c5.ts",
        "value-cycles src/c5.ts -> src/c3.ts",
        "value-cycles src/c6.ts -> src/c7.ts",
        "value-cycles src/c7.ts -> src/c6.ts",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(got, want);
}

#[test]
fn ci_formats_and_baseline_maintenance() {
    let dir = std::env::temp_dir().join(format!("detangle-ci-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nx-options"), &dir);
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        (String::from_utf8(out.stdout).unwrap(), out.status.code().unwrap())
    };
    run(&["migrate"]);
    let (md, code) = run(&["check", "-f", "markdown"]);
    assert_eq!(code, 1);
    assert!(md.contains("❌ **13 errors, 0 warnings, 0 info**"), "{md}");
    assert!(md.contains("| `@nx/enforce-module-boundaries` | error | 13 |"), "{md}");
    assert!(md.contains("  - via `libs/ui/src/more.js` importing `@org/plain`"), "{md}");
    let (tc, _) = run(&["check", "-f", "teamcity"]);
    assert_eq!(tc.lines().filter(|l| l.starts_with("##teamcity[inspectionType ")).count(), 1);
    assert!(tc.contains("file='apps/app/src/static.js' SEVERITY='ERROR'"), "{tc}");
    let (az, _) = run(&["check", "-f", "azure"]);
    assert!(az.contains("##vso[task.logissue type=error;sourcepath=libs/ui/src/self.js;code=@nx/enforce-module-boundaries;]"), "{az}");
    assert!(az.ends_with("##vso[task.complete result=Failed;]13 errors, 0 warnings, 0 info\n"), "{az}");

    // Baseline: fix some violations, add a new one.
    run(&["check", "--write-baseline", "b.json"]);
    std::fs::write(dir.join("libs/feat/src/index.js"), "export const feat = 1;\n").unwrap();
    std::fs::write(dir.join("libs/util/src/new.js"), "import { ui } from \"@org/ui\";\nexport const n = ui;\n").unwrap();
    let cfg = std::fs::read_to_string(dir.join("detangle.toml")).unwrap().replace("[options]", "[options]\nbaseline_stale = \"warn\"");
    std::fs::write(dir.join("detangle.toml"), cfg).unwrap();
    let (json, _) = run(&["check", "--baseline", "b.json", "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let stale = v.as_array().unwrap().iter().filter(|x| x["rule"] == "stale-baseline-entry").count();
    assert_eq!(stale, 3, "{json}");
    run(&["check", "--write-baseline", "b.json", "--baseline-mode", "shrink-only"]);
    let kept: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(dir.join("b.json")).unwrap()).unwrap();
    // Fixed entries dropped; the new violation isn't added.
    assert_eq!(kept.len(), 10);
    let (text, code) = run(&["check", "--baseline", "b.json"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 1);
    assert!(text.contains("libs/util/src/new.js") && !text.contains("stale-baseline-entry"), "{text}");
}

#[test]
fn graph_filters_select_like_the_js_rules_tool() {
    // Module sets the JavaScript rules tool selects on this fixture.
    let ids = |args: &[&str]| -> Vec<String> {
        let mut all = vec!["graph", "tests/fixtures/conditions", "-c", "tests/fixtures/empty.toml", "-f", "json"];
        all.extend(args);
        let (out, _) = detangle(&all);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let mut ids: Vec<String> =
            v["modules"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).filter(|id| id.starts_with("src/")).map(String::from).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&["--focus", "src/c4"]), ["src/c3.ts", "src/c4.ts", "src/c5.ts"]);
    assert_eq!(ids(&["--focus", "mid"]), ["src/a/b/deep.ts", "src/a/mid.ts"]);
    assert_eq!(ids(&["--reaches", "top"]), ["src/a/b/deep.ts", "src/top.ts"]);
    assert_eq!(ids(&["--focus", "c6", "--reaches", "c7"]), ["src/c6.ts", "src/c7.ts"]);
    let (json, _) = detangle(&["graph", "tests/fixtures/conditions", "-c", "tests/fixtures/empty.toml", "-f", "json", "--highlight", "c[12]"]);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let lit: Vec<&str> = v["modules"].as_array().unwrap().iter().filter(|m| m["highlighted"] == true).filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(lit, ["src/c1.ts", "src/c2.ts"]);
    let (mmd, _) = detangle(&["graph", "tests/fixtures/conditions", "-c", "tests/fixtures/empty.toml", "-f", "mermaid", "--collapse", "^src/[^/]+/", "--highlight", "deep"]);
    // src/a/ collapses a/mid.ts and a/b/*; it's highlighted because deep.ts is in it.
    assert!(mmd.contains("[\"src/a/\"]:::highlight"), "{mmd}");
    assert!(!mmd.contains("src/a/mid.ts"), "{mmd}");
}

#[test]
fn graph_csv_matrix_and_d2() {
    let (csv, _) = detangle(&["graph", "tests/fixtures/conditions", "-c", "tests/fixtures/empty.toml", "-f", "csv", "--focus", "c6"]);
    // Same matrix layout as the JavaScript rules tool: header, "true"/"false" cells, trailing empty column.
    assert_eq!(
        csv,
        "\"\",\"src/c6.ts\",\"src/c7.ts\",\"\"\n\"src/c6.ts\",\"false\",\"true\",\"\"\n\"src/c7.ts\",\"true\",\"false\",\"\"\n"
    );
    let (d2, _) = detangle(&["graph", "tests/fixtures/conditions", "-c", "tests/fixtures/empty.toml", "-f", "d2", "--focus", "c6"]);
    assert!(d2.contains("\"src\".\"c6.ts\": {class: cycle; link: \"src/c6.ts\"}"), "{d2}");
    assert!(d2.contains("\"src\".\"c6.ts\" -> \"src\".\"c7.ts\": {style.stroke: \"#dd3333\"; style.stroke-dash: 3}"), "{d2}");
}

#[test]
fn do_not_follow_exclude_dynamic_and_max_depth() {
    // Same results as the JavaScript rules tool on the cycle-depth fixture
    // (c → d → e → c, j → k/l, …).
    let dir = std::env::temp_dir().join(format!("detangle-follow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cycle-depth"), &dir);
    std::fs::remove_file(dir.join(".eslintrc.json")).unwrap();
    std::fs::write(dir.join("src/lazy.js"), "export const lazy = () => import(\"./a.js\");\n").unwrap();
    std::fs::write(dir.join("detangle.toml"), "[options]\ndo_not_follow = 'src/d\\.js'\nexclude_dynamic = true\n").unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let deps = |v: &serde_json::Value, id: &str| -> Vec<String> {
        v["modules"].as_array().unwrap().iter().find(|m| m["id"] == id).unwrap()["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["module"].as_str().unwrap().to_string())
            .collect()
    };
    let all = run(&["graph", "-f", "json"]);
    assert!(deps(&all, "src/d.js").is_empty()); // not followed, but still a module
    assert_eq!(deps(&all, "src/c.js"), ["src/d.js"]);
    assert!(deps(&all, "src/lazy.js").is_empty()); // dynamic import excluded
    let ids = |v: serde_json::Value| -> Vec<String> {
        let mut ids: Vec<String> = v["modules"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(run(&["graph", "-f", "json", "--from", "^src/j", "--max-depth", "1"])), ["src/j.js", "src/k.js", "src/l.js"]);
    assert_eq!(ids(run(&["graph", "-f", "json", "--from", "^src/j", "--max-depth", "2"])), ["src/j.js", "src/k.js", "src/l.js", "src/m.js"]);
    // From c: d isn't followed, so e is never reached.
    assert_eq!(ids(run(&["graph", "-f", "json", "--from", "^src/c"])), ["src/c.js", "src/d.js"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn parse_cache_reuses_and_notices_edits() {
    for strategy in ["metadata", "content"] {
        let dir = std::env::temp_dir().join(format!("detangle-cache-{strategy}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cycle-depth"), &dir);
        std::fs::remove_file(dir.join(".eslintrc.json")).unwrap();
        let deps_of_a = || {
            let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
                .args(["graph", "-f", "json", "--cache", "--cache-strategy", strategy])
                .current_dir(&dir)
                .output()
                .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            let a = v["modules"].as_array().unwrap().iter().find(|m| m["id"] == "src/a.js").unwrap().clone();
            a["dependencies"].as_array().unwrap().iter().map(|d| d["module"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        assert_eq!(deps_of_a(), ["src/b.js"]);
        assert!(dir.join("node_modules/.cache/detangle/parse-cache.bin").is_file());
        assert_eq!(deps_of_a(), ["src/b.js"]); // from the cache
        // Same size, new content: the edit must still be seen.
        std::fs::write(dir.join("src/a.js"), "import { c } from \"./c.js\";\nexport const a = () => [c];\n").unwrap();
        assert_eq!(deps_of_a(), ["src/c.js"], "{strategy}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn node_api() {
    // The npm package's own tests, against this build.
    let Ok(out) = Command::new("node")
        .args(["--test", "npm/test.mjs"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DETANGLE_BIN", env!("CARGO_BIN_EXE_detangle"))
        .env_remove("NODE_ENV")
        .output()
    else {
        eprintln!("node not installed; skipping");
        return;
    };
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}

/// The pre-commit hook installs detangle from npm; it must install the
/// version being released, and the README must tell users to pin that
/// version's tag (docs/releasing.md).
#[test]
fn pre_commit_hook_installs_this_version() {
    let read = |file: &str| std::fs::read_to_string(format!("{}/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let want = format!("\"detangle@{}\"", env!("CARGO_PKG_VERSION"));
    assert!(read(".pre-commit-hooks.yaml").contains(&want), "{want} not in .pre-commit-hooks.yaml");
    let want = format!("    rev: v{}\n", env!("CARGO_PKG_VERSION"));
    assert!(read("README.md").replace("\r\n", "\n").contains(&want), "{want:?} not in README.md");
}

/// `check -f github` annotations as (file, line, rule).
fn github_annotations(fixture: &str) -> Vec<(String, Option<u32>, String)> {
    let (out, _) = detangle(&["check", fixture, "-f", "github"]);
    out.lines()
        .filter_map(|l| l.strip_prefix("::"))
        .map(|l| {
            let props = l.split_once(' ').unwrap().1.split("::").next().unwrap();
            let get = |k: &str| props.split(',').find_map(|p| p.strip_prefix(&format!("{k}=")).map(String::from));
            (get("file").unwrap(), get("line").map(|n| n.parse().unwrap()), get("title").unwrap())
        })
        .collect()
}

/// A GitHub annotation lands on the line of the import that causes it.
#[test]
fn github_annotations_point_at_the_import_line() {
    let found = github_annotations("tests/fixtures/github-lines");
    assert!(found.contains(&("src/a.ts".into(), Some(3), "not-to-unresolvable".into())), "{found:?}");
}

/// Each import on a cycle is annotated at its own line, whatever its quotes.
#[test]
fn github_cycle_annotations_point_at_each_import() {
    let found = github_annotations("tests/fixtures/github-lines");
    assert!(found.contains(&("src/a.ts".into(), Some(2), "no-circular".into())), "{found:?}");
    assert!(found.contains(&("src/b.ts".into(), Some(3), "no-circular".into())), "{found:?}");
}

/// The same string in a comment above the import doesn't take the annotation.
#[test]
fn github_annotations_skip_comments() {
    let found = github_annotations("tests/fixtures/github-lines");
    assert!(found.contains(&("src/c.ts".into(), Some(3), "not-to-unresolvable".into())), "{found:?}");
}

/// A package whose `exports` map the `custom` condition to sources (build
/// output absent), a tsconfig declaring it through `extends`, and the
/// unresolvable imports `check` reports with `toml` as detangle.toml.
fn custom_condition_unresolvable(name: &str, toml: Option<&str>) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("detangle-custom-conditions-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"r","private":true}"#).unwrap();
    std::fs::write(dir.join("tsconfig.base.json"), r#"{"compilerOptions": {"customConditions": ["custom"]}}"#).unwrap();
    std::fs::write(dir.join("tsconfig.json"), r#"{"extends": "./tsconfig.base.json"}"#).unwrap();
    std::fs::write(
        dir.join("node_modules/pkg/package.json"),
        r#"{"name":"pkg","exports":{"./*":{"custom":"./*.ts","default":"./out/*.js"}}}"#,
    )
    .unwrap();
    std::fs::write(dir.join("node_modules/pkg/util.ts"), "export const u = 1;\n").unwrap();
    std::fs::write(dir.join("src/a.ts"), "import { u } from 'pkg/util';\nexport const a = u;\n").unwrap();
    if let Some(t) = toml {
        std::fs::write(dir.join("detangle.toml"), t).unwrap();
    }
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8(out.stdout).unwrap()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-unresolvable").map(|x| x["to"].as_str().unwrap().to_string()).collect()
}

#[test]
fn tsconfig_custom_conditions_resolve_exports() {
    let found = custom_condition_unresolvable("on", None);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn explicit_condition_names_win_over_tsconfig_custom_conditions() {
    let toml = "[options.resolve]\ncondition_names = [\"import\", \"default\"]\n\n[[forbidden]]\nname = \"not-to-unresolvable\"\nseverity = \"error\"\nto = { could_not_resolve = true }\n";
    let found = custom_condition_unresolvable("explicit", Some(toml));
    assert_eq!(found, ["pkg/util"], "{found:?}");
}

#[test]
fn custom_conditions_are_per_tsconfig() {
    let dir = std::env::temp_dir().join(format!("detangle-custom-conditions-two-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let f = dir.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    };
    write("package.json", r#"{"name":"r","private":true}"#);
    for (pkg, cond) in [("pa", "ca"), ("pb", "cb")] {
        write(&format!("node_modules/{pkg}/package.json"), &format!(r#"{{"name":"{pkg}","exports":{{"./*":{{"{cond}":"./*.ts","default":"./out/*.js"}}}}}}"#));
        write(&format!("node_modules/{pkg}/x.ts"), "export const x = 1;\n");
        write(&format!("{cond}/tsconfig.json"), &format!(r#"{{"compilerOptions":{{"customConditions":["{cond}"]}}}}"#));
        write(&format!("{cond}/f.ts"), "import { x } from 'pa/x';\nimport { x as y } from 'pb/x';\nexport const f = [x, y];\n");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8(out.stdout).unwrap()).unwrap();
    let found: Vec<(String, String)> = v
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["rule"] == "not-to-unresolvable")
        .map(|x| (x["from"].as_str().unwrap().into(), x["to"].as_str().unwrap().into()))
        .collect();
    std::fs::remove_dir_all(&dir).unwrap();
    // Each tsconfig's condition resolves its own package and not the other's.
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.contains(&("ca/f.ts".into(), "pb/x".into())), "{found:?}");
    assert!(found.contains(&("cb/f.ts".into(), "pa/x".into())), "{found:?}");
}

#[cfg(unix)]
#[test]
fn a_closed_pipe_ends_the_run_quietly() {
    // `detangle check | head -0`: the reader is gone before the first line.
    // Like any Unix filter, the process ends on SIGPIPE, with no panic.
    use std::os::unix::process::ExitStatusExt;
    for args in [&["check", FIXTURE][..], &["graph", FIXTURE, "-f", "json"], &["affected", "-C", FIXTURE, "src/utils/helper.test.ts", "-f", "json"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("NO_COLOR", "1")
            .stdout(writer)
            .output()
            .unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(!err.contains("panicked") && !err.contains("Broken pipe"), "{args:?}: {err}");
        assert_eq!(out.status.signal(), Some(13), "{args:?}: {:?}", out.status);
    }
}

#[test]
fn commonjs_may_return_at_the_top_level() {
    // Node wraps a CommonJS module in a function, so `return` may end it
    // early. ES modules and TypeScript files have no such wrapper.
    let dir = std::env::temp_dir().join(format!("detangle-top-level-return-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let f = dir.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    };
    let early = "if (!process.argv[2]) {\n\tconsole.error('usage');\n\treturn;\n}\n";
    // A CommonJS folder in an ES module package.
    write("package.json", r#"{"name":"r","private":true,"type":"module"}"#);
    write("scripts/package.json", r#"{"type":"commonjs"}"#);
    write("scripts/update.js", &format!("const dep = require('./dep');\n{early}dep(require('./late'));\n"));
    write("scripts/dep.js", "module.exports = () => {};\n");
    write("scripts/late.cjs", &format!("{early}module.exports = 1;\n"));
    // Not CommonJS: by extension, by `import`, by the package's type, or TypeScript.
    write("scripts/esm.mjs", early);
    write("scripts/mixed.js", &format!("import './dep.js';\n{early}"));
    write("tools/plain.js", early);
    write("scripts/typed.ts", &format!("{early}export {{}};\n"));
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        serde_json::from_str::<serde_json::Value>(&String::from_utf8(out.stdout).unwrap()).unwrap()
    };
    let affected = run(&["affected", "scripts/dep.js", "-f", "json"]);
    let graph = run(&["graph", "-f", "json"]);
    std::fs::remove_dir_all(&dir).unwrap();
    let failed: Vec<&str> = affected["limitations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["code"] == "parse-errors")
        .flat_map(|l| l["paths"].as_array().unwrap())
        .map(|p| p.as_str().unwrap())
        .collect();
    assert_eq!(failed, ["scripts/esm.mjs", "scripts/mixed.js", "scripts/typed.ts", "tools/plain.js"]);
    let update = graph["modules"].as_array().unwrap().iter().find(|m| m["id"] == "scripts/update.js").unwrap();
    let deps: Vec<&str> = update["dependencies"].as_array().unwrap().iter().map(|d| d["module"].as_str().unwrap()).collect();
    assert_eq!(deps, ["scripts/dep.js", "scripts/late.cjs"]);
}

/// With a pnpm catalog the alias's target is in pnpm-workspace.yaml: the
/// package.json only says `catalog:`. It is declared all the same.
#[cfg(unix)]
#[test]
fn an_npm_alias_from_a_pnpm_catalog_is_a_declared_dependency() {
    let dir = std::env::temp_dir().join(format!("detangle-npm-alias-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let f = dir.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    };
    let link = |at: &str, store: &str| {
        let f = dir.join(at);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.join("node_modules/.pnpm").join(store), f).unwrap();
    };
    write(
        "pnpm-workspace.yaml",
        "packages:\n  - 'packages/*'\ncatalog:\n  typescript: npm:@typescript/typescript6@6.0.2 # the next one\n  \"pad\": 'npm:left-pad@1.3.0'\n  plain: ^1.0.0\ncatalogs:\n  old:\n    typescript: npm:@typescript/typescript5@5.9.0\n    other: npm:left-pad@1.3.0\n",
    );
    write("package.json", r#"{"name":"r","private":true,"devDependencies":{"typescript":"catalog:","pad":"catalog:default","other":"catalog:","plain":"catalog:"}}"#);
    write("packages/app/package.json", r#"{"name":"app","dependencies":{"typescript":"catalog:old"}}"#);
    for (store, name) in [("@typescript+typescript6@6.0.2", "@typescript/typescript6"), ("@typescript+typescript5@5.9.0", "@typescript/typescript5"), ("left-pad@1.3.0", "left-pad")] {
        write(&format!("node_modules/.pnpm/{store}/node_modules/{name}/package.json"), &format!(r#"{{"name":"{name}","version":"1.0.0","main":"index.js"}}"#));
        write(&format!("node_modules/.pnpm/{store}/node_modules/{name}/index.js"), "module.exports = {};\n");
    }
    link("node_modules/typescript", "@typescript+typescript6@6.0.2/node_modules/@typescript/typescript6");
    link("node_modules/pad", "left-pad@1.3.0/node_modules/left-pad");
    // `other` is in the catalog `old` only: the default one doesn't declare it.
    link("node_modules/other", "left-pad@1.3.0/node_modules/left-pad");
    link("packages/app/node_modules/typescript", "@typescript+typescript5@5.9.0/node_modules/@typescript/typescript5");
    write("scripts/a.mjs", "import ts from 'typescript';\nimport pad from 'pad';\nexport default [ts, pad];\n");
    write("scripts/other.mjs", "import pad from 'other';\nexport default pad;\n");
    write("packages/app/index.js", "import ts from 'typescript';\nexport default ts;\n");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        serde_json::from_str::<serde_json::Value>(&String::from_utf8(out.stdout).unwrap()).unwrap()
    };
    let check = run(&["check", "-f", "json"]);
    let graph = run(&["graph", "-f", "json"]);
    std::fs::remove_dir_all(&dir).unwrap();
    let undeclared: Vec<(&str, &str)> = check
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["rule"] == "no-undeclared-deps")
        .map(|x| (x["from"].as_str().unwrap(), x["to"].as_str().unwrap()))
        .collect();
    assert_eq!(undeclared, [("scripts/other.mjs", "left-pad")]);
    let types = |module: &str, dep: &str| -> Vec<String> {
        let m = graph["modules"].as_array().unwrap().iter().find(|m| m["id"] == module).unwrap();
        let d = m["dependencies"].as_array().unwrap().iter().find(|d| d["module"] == dep).unwrap();
        d["types"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect()
    };
    assert_eq!(types("scripts/a.mjs", "@typescript/typescript6"), ["npm-dev"]);
    assert_eq!(types("scripts/a.mjs", "left-pad"), ["npm-dev"]);
    // The named catalog, from the package that asks for it.
    assert_eq!(types("packages/app/index.js", "@typescript/typescript5"), ["npm"]);
}

#[cfg(unix)]
#[test]
fn an_npm_alias_is_a_declared_dependency() {
    // `"slash3": "npm:slash@^3.0.0"` installs `slash` under the name
    // `slash3`. pnpm links node_modules/slash3 to the real package, so the
    // import resolves into a folder named `slash`; it is declared all the same.
    let dir = std::env::temp_dir().join(format!("detangle-npm-alias-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let f = dir.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    };
    let link = |name: &str, store: &str| {
        let f = dir.join("node_modules").join(name);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.join("node_modules/.pnpm").join(store), f).unwrap();
    };
    write(
        "package.json",
        r#"{"name":"r","private":true,
            "dependencies":{"slash3":"npm:slash@^3.0.0","elsewhere":"npm:something-else@1.0.0"},
            "devDependencies":{"@my/ui":"npm:@scope/ui@2.0.0"}}"#,
    );
    write("node_modules/.pnpm/slash@3.0.0/node_modules/slash/package.json", r#"{"name":"slash","version":"3.0.0","main":"index.js"}"#);
    write("node_modules/.pnpm/slash@3.0.0/node_modules/slash/index.js", "module.exports = (p) => p;\n");
    write("node_modules/.pnpm/@scope+ui@2.0.0/node_modules/@scope/ui/package.json", r#"{"name":"@scope/ui","version":"2.0.0","main":"index.js"}"#);
    write("node_modules/.pnpm/@scope+ui@2.0.0/node_modules/@scope/ui/index.js", "module.exports = {};\n");
    link("slash3", "slash@3.0.0/node_modules/slash");
    link("@my/ui", "@scope+ui@2.0.0/node_modules/@scope/ui");
    // Hoisted, linked under a name nothing declares, or under a name declared for another package.
    link("slash", "slash@3.0.0/node_modules/slash");
    link("stray", "slash@3.0.0/node_modules/slash");
    link("elsewhere", "slash@3.0.0/node_modules/slash");
    write("src/aliased.js", "import slash3 from 'slash3';\nimport ui from '@my/ui/index.js';\nexport default [slash3, ui];\n");
    write("src/hoisted.js", "import slash from 'slash';\nexport default slash;\n");
    write("src/stray.js", "import slash from 'stray';\nexport default slash;\n");
    write("src/elsewhere.js", "import slash from 'elsewhere';\nexport default slash;\n");
    // The alias doesn't declare the package's own name, in either order.
    write("src/both.js", "import slash3 from 'slash3';\nimport slash from 'slash';\nexport default [slash3, slash];\n");
    write("src/both-reversed.js", "import slash from 'slash';\nimport slash3 from 'slash3';\nexport default [slash3, slash];\n");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        serde_json::from_str::<serde_json::Value>(&String::from_utf8(out.stdout).unwrap()).unwrap()
    };
    let check = run(&["check", "-f", "json"]);
    let graph = run(&["graph", "-f", "json"]);
    std::fs::remove_dir_all(&dir).unwrap();
    let undeclared: Vec<(&str, &str)> = check
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["rule"] == "no-undeclared-deps")
        .map(|x| (x["from"].as_str().unwrap(), x["to"].as_str().unwrap()))
        .collect();
    assert_eq!(
        undeclared,
        [("src/both-reversed.js", "slash"), ("src/both.js", "slash"), ("src/elsewhere.js", "slash"), ("src/hoisted.js", "slash"), ("src/stray.js", "slash")]
    );
    // The package keeps its real name, with the alias's section as its type.
    let aliased = graph["modules"].as_array().unwrap().iter().find(|m| m["id"] == "src/aliased.js").unwrap();
    let deps: Vec<(&str, Vec<&str>)> = aliased["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["module"].as_str().unwrap(), d["types"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect()))
        .collect();
    assert_eq!(deps, [("slash", vec!["npm"]), ("@scope/ui", vec!["npm-dev"])]);
}

#[test]
fn test_support_code_may_import_test_files() {
    // `not-to-test` is about production code. Stories, test utilities,
    // integration tests, runner setup files and `__test__` / `testing`
    // folders are test code too, each as found in a real project.
    let dir = std::env::temp_dir().join(format!("detangle-test-support-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let f = dir.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    };
    write("package.json", r#"{"name":"r","private":true}"#);
    write("src/__tests__/mocks.ts", "export const mock = 1;\n");
    let support = [
        "src/Table.stories.ts",
        "src/Mapper.test.utils.ts",
        "src/Mapper.spec-utils.tsx",
        "src/byId.integration-test.ts",
        "src/lib/testUtils.ts",
        "src/lib/test-utils.ts",
        "src/logs/__test__/data.ts",
        "packages/testing/src/setup.ts",
        "src/skills/testing/index.ts",
        "vitest.integration.setup.ts",
        "scripts/vitest-global-setup.ts",
    ];
    // Production code, some of it named almost like the above.
    let production = [
        "scripts/extract.ts",
        "src/app.ts",
        "src/attestUtils.ts",
        "src/contesting/index.ts",
        "src/lib/protest.utils.ts",
        "src/stories.ts",
        "src/testing.ts",
        "src/vitestlike.ts",
    ];
    for file in support.iter().chain(&production) {
        let up = "../".repeat(file.matches('/').count());
        write(file, &format!("import {{ mock }} from './{up}src/__tests__/mocks';\nexport const used = mock;\n"));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8(out.stdout).unwrap()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let mut reported: Vec<&str> = v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-test").map(|x| x["from"].as_str().unwrap()).collect();
    reported.sort();
    assert_eq!(reported, production);
    assert!(v.as_array().unwrap().iter().all(|x| x["rule"] != "not-to-unresolvable"), "{v:#}");
}
#[test]
fn a_peer_dependency_also_installed_for_development_is_not_a_dev_dep() {
    // A library lists what its users must bring under peerDependencies and
    // repeats it under devDependencies so its own checkout can build: the
    // import is a peer dependency, and `not-to-dev-dep` is about packages
    // that are development-only.
    let dir = std::env::temp_dir().join(format!("detangle-peer-and-dev-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let f = dir.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    };
    write(
        "package.json",
        r#"{"name":"lib","peerDependencies":{"react":"*","sass":"*"},"peerDependenciesMeta":{"sass":{"optional":true}},"devDependencies":{"react":"*","sass":"*","vitest":"*"}}"#,
    );
    for pkg in ["react", "sass", "vitest"] {
        write(&format!("node_modules/{pkg}/package.json"), &format!(r#"{{"name":"{pkg}","version":"1.0.0","main":"index.js"}}"#));
        write(&format!("node_modules/{pkg}/index.js"), "module.exports = {};\n");
    }
    write("src/index.ts", "import react from 'react';\nimport sass from 'sass';\nimport vitest from 'vitest';\nexport const used = [react, sass, vitest];\n");
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8(out.stdout).unwrap()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let reported: Vec<&str> = v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-dev-dep").map(|x| x["to"].as_str().unwrap()).collect();
    assert_eq!(reported, ["vitest"], "{v:#}");
}

/// A project in a temporary directory for `init --infer`.
fn infer_project(name: &str, files: &[(String, String)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("detangle-infer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"infer-fixture","private":true,"workspaces":["packages/*"]}"#).unwrap();
    for (path, contents) in files {
        std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        std::fs::write(dir.join(path), contents).unwrap();
    }
    dir
}

fn run_in(dir: &std::path::Path, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(args).current_dir(dir).env("NO_COLOR", "1")
        .env_remove("NODE_ENV").env_remove("BABEL_ENV").output().unwrap();
    (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.status.code().unwrap())
}

/// `count` files in `folder`, each importing every file of each `(folder, count)` in `imports`.
fn infer_files(folder: &str, count: usize, imports: &[(&str, usize)]) -> Vec<(String, String)> {
    let up = "../".repeat(folder.matches('/').count() + 1);
    let up = up.as_str();
    (0..count)
        .map(|i| {
            let body: String = imports.iter().flat_map(|(to, n)| (0..*n).map(move |j| format!("import '{up}{to}/f{j}';\n"))).collect();
            (format!("{folder}/f{i}.ts"), format!("{body}export const x{i} = {i};\n"))
        })
        .collect()
}

/// utils ← hooks ← components ← pages, under src/.
fn layered_files() -> Vec<(String, String)> {
    [
        infer_files("src/utils", 5, &[]),
        infer_files("src/hooks", 5, &[("src/utils", 5)]),
        infer_files("src/components", 5, &[("src/hooks", 5), ("src/utils", 5)]),
        infer_files("src/pages", 5, &[("src/components", 5)]),
    ]
    .concat()
}

/// What every inferred rule has on both sides: it leaves test, fixture,
/// mock, end-to-end, example and story folders alone.
const NOT_TESTS: &str = r"path_not = '(^|/)(__)?(tests?|testing|e2e|fixtures?|mocks?|examples?|stories)(__)?/'";

#[test]
fn init_without_infer_writes_the_starter_config_unchanged() {
    let dir = infer_project("plain", &layered_files());
    let (out, _, code) = run_in(&dir, &["init"]);
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 0, "{out}");
    assert_eq!(toml, detangle::config::DEFAULT_CONFIG);
}

#[test]
fn init_infer_writes_the_layers_a_project_follows() {
    let dir = infer_project("layered", &layered_files());
    let (dry, _, code) = run_in(&dir, &["init", "--infer", "--dry-run"]);
    assert_eq!(code, 0, "{dry}");
    assert!(!dir.join("detangle.toml").exists(), "--dry-run writes nothing");
    let (out, _, code) = run_in(&dir, &["init", "--infer"]);
    assert_eq!(code, 0, "{out}");
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    assert_eq!(toml, dry, "the same project gives the same file");
    assert!(toml.starts_with(detangle::config::DEFAULT_CONFIG), "{toml}");
    assert!(toml.contains("#   1. utils\n#   2. hooks\n#   3. components\n#   4. pages\n"), "{toml}");
    assert!(toml.contains(&format!("from = {{ path = '^src/utils/', {NOT_TESTS} }}\nto = {{ path = '^src/(?:components|hooks|pages)/', {NOT_TESTS} }}")), "{toml}");
    assert!(toml.contains(&format!("from = {{ path = '^src/(?:components|hooks|utils)/', {NOT_TESTS} }}\nto = {{ path = '^src/pages/', {NOT_TESTS} }}")), "{toml}");
    assert!(!dir.join(".detangle-baseline.json").exists(), "nothing to baseline");
    // The rules pass as the project stands, and report the next import that goes up a layer.
    let (out, _, code) = run_in(&dir, &["check"]);
    assert_eq!(code, 0, "{out}");
    std::fs::write(dir.join("src/utils/back.ts"), "import '../pages/f0';\n").unwrap();
    std::fs::write(dir.join("src/hooks/back.ts"), "import '../components/f0';\n").unwrap();
    let (out, _, code) = run_in(&dir, &["check"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("inferred-layers-src-1") && out.contains("src/utils/back.ts"), "{out}");
    assert!(out.contains("inferred-layers-src-2") && out.contains("src/hooks/back.ts"), "{out}");
}

#[test]
fn init_infer_keeps_feature_folders_apart() {
    let files = [
        infer_files("src/shared", 6, &[]),
        infer_files("src/features/cart", 3, &[("src/shared", 6)]),
        infer_files("src/features/search", 3, &[("src/shared", 6)]),
        infer_files("src/features/profile", 3, &[("src/shared", 6)]),
    ]
    .concat();
    let dir = infer_project("features", &files);
    let (out, _, code) = run_in(&dir, &["init", "--infer"]);
    assert_eq!(code, 0, "{out}");
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    assert!(toml.contains("name = \"inferred-peers-src-features\""), "{toml}");
    assert!(toml.contains("0 of the 54 imports that leave one go to another"), "{toml}");
    let tests = NOT_TESTS.strip_prefix("path_not = ").unwrap();
    assert!(
        toml.contains(&format!("from = {{ path = '^src/features/([^/]+)/', {NOT_TESTS} }}\nto = {{ path = '^src/features/[^/]+/', path_not = ['^src/features/$1/', {tests}] }}")),
        "{toml}"
    );
    assert!(toml.contains(&format!("from = {{ path = '^src/shared/', {NOT_TESTS} }}\nto = {{ path = '^src/features/', {NOT_TESTS} }}")), "{toml}");
    let (out, _, code) = run_in(&dir, &["check"]);
    assert_eq!(code, 0, "{out}");
    // A feature added later is a peer too.
    std::fs::create_dir_all(dir.join("src/features/orders")).unwrap();
    std::fs::write(dir.join("src/features/orders/o.ts"), "import '../cart/f0';\nimport '../../shared/f0';\n").unwrap();
    let (out, _, code) = run_in(&dir, &["check"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("inferred-peers-src-features") && out.contains("src/features/orders/o.ts"), "{out}");
}

#[test]
fn init_infer_orders_the_packages_of_a_monorepo() {
    // Packages import each other by name and nothing is installed (a fresh
    // clone). The imports of `@acme/core` resolve to its sources; those of
    // `@acme/ui` name build output that isn't there, so they are unresolved
    // and still count as imports of the package's folder.
    let by_name = |folder: &str, count: usize, names: &[&str]| -> Vec<(String, String)> {
        (0..count)
            .map(|i| (format!("{folder}/src/f{i}.ts"), names.iter().map(|n| format!("import '{n}';\n")).collect::<String>() + "export {};\n"))
            .collect()
    };
    let mut files = [by_name("packages/core", 4, &[]), by_name("packages/ui", 12, &["@acme/core"]), by_name("packages/app", 12, &["@acme/ui", "@acme/core"])].concat();
    files.push(("packages/core/package.json".into(), r#"{"name":"@acme/core","main":"src/f0.ts"}"#.into()));
    files.push(("packages/ui/package.json".into(), r#"{"name":"@acme/ui","main":"dist/index.js"}"#.into()));
    files.push(("packages/app/package.json".into(), r#"{"name":"@acme/app","main":"src/f0.ts"}"#.into()));
    let dir = infer_project("monorepo", &files);
    let (out, _, code) = run_in(&dir, &["init", "--infer"]);
    assert_eq!(code, 0, "{out}");
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    assert!(toml.contains("#   1. core\n#   2. ui\n#   3. app\n"), "{toml}");
    assert!(toml.contains("12 of them are unresolved imports of this project's own packages"), "{toml}");
    assert!(toml.contains(&format!("from = {{ path = '^packages/core/', {NOT_TESTS} }}\nto = {{ path = '^packages/(?:app|ui)/', {NOT_TESTS} }}")), "{toml}");
    assert!(toml.contains(&format!("from = {{ path = '^packages/(?:core|ui)/', {NOT_TESTS} }}\nto = {{ path = '^packages/app/', {NOT_TESTS} }}")), "{toml}");
    std::fs::write(dir.join("packages/core/src/back.ts"), "import '../../app/src/f0';\n").unwrap();
    let (out, _, code) = run_in(&dir, &["check"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("inferred-layers-packages-1") && out.contains("packages/core/src/back.ts"), "{out}");
}

#[test]
fn init_infer_baselines_a_rule_the_project_breaks_a_little() {
    // 60 imports go down from hooks to utils, and one goes up.
    let mut files = [infer_files("src/utils", 6, &[]), infer_files("src/hooks", 10, &[("src/utils", 6)])].concat();
    files.push(("src/utils/legacy.ts".into(), "import '../hooks/f0';\n".into()));
    let dir = infer_project("baseline", &files);
    let (out, _, code) = run_in(&dir, &["init", "--infer"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Already against these rules today: 1 import, recorded in"), "{out}");
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    assert!(toml.contains("baseline = \".detangle-baseline.json\""), "{toml}");
    assert!(toml.contains("1 of the 61 imports between them go upward"), "{toml}");
    let baseline = std::fs::read_to_string(dir.join(".detangle-baseline.json")).unwrap();
    assert!(baseline.contains("\"rule\": \"inferred-layers-src-1\"") && baseline.contains("\"from\": \"src/utils/legacy.ts\""), "{baseline}");
    assert_eq!(baseline.matches("\"rule\"").count(), 1, "only the inferred rule's violations: {baseline}");
    let (out, _, code) = run_in(&dir, &["check"]);
    assert_eq!(code, 0, "{out}");
    // The recorded import stays accepted; a new one fails.
    std::fs::write(dir.join("src/utils/new.ts"), "import '../hooks/f1';\n").unwrap();
    let (out, _, code) = run_in(&dir, &["check"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("src/utils/new.ts") && !out.contains("src/utils/legacy.ts"), "{out}");
    // A second run doesn't overwrite either file unasked.
    let (_, err, code) = run_in(&dir, &["init", "--infer"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_ne!(code, 0, "{err}");
    assert!(err.contains("already exists"), "{err}");
}

#[test]
fn init_infer_leaves_test_folders_out_of_the_layers() {
    // The four layers, a test folder beside them that imports the top and
    // the bottom one, and tests of the bottom layer that import the top one.
    // Counted, `test` would be a fifth layer and utils would import pages.
    let mut files = [layered_files(), infer_files("src/test", 5, &[("src/pages", 5), ("src/utils", 5)])].concat();
    files.push(("src/utils/__tests__/u.test.ts".into(), (0..5).map(|j| format!("import '../../pages/f{j}';\n")).collect()));
    let dir = infer_project("tests-left-out", &files);
    let (out, _, code) = run_in(&dir, &["init", "--infer"]);
    assert_eq!(code, 0, "{out}");
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    assert!(toml.contains("#   1. utils\n#   2. hooks\n#   3. components\n#   4. pages\n\n"), "{toml}");
    assert!(toml.contains(&format!("from = {{ path = '^src/utils/', {NOT_TESTS} }}\nto = {{ path = '^src/(?:components|hooks|pages)/', {NOT_TESTS} }}")), "{toml}");
    assert!(toml.contains("0 of the 50 imports between them go upward"), "{toml}");
    assert!(toml.contains("# were left out, with the 55 imports from or to them: every rule's path_not exempts them."), "{toml}");
    assert!(!dir.join(".detangle-baseline.json").exists(), "the tests' imports break no rule");
    // Tests may go on importing any layer; production code may not.
    std::fs::write(dir.join("src/utils/__tests__/more.test.ts"), "import '../../pages/f1';\n").unwrap();
    let (out, _, code) = run_in(&dir, &["check"]);
    assert_eq!(code, 0, "{out}");
    std::fs::write(dir.join("src/utils/back.ts"), "import '../pages/f0';\n").unwrap();
    let (out, _, code) = run_in(&dir, &["check"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("inferred-layers-src-1") && out.contains("src/utils/back.ts") && !out.contains("more.test.ts"), "{out}");
}

#[test]
fn init_infer_counts_the_imports_that_check_reports() {
    // Three features and a folder of icons with no source file in it, which
    // one feature imports. The peers rule is about every folder of
    // src/features/, so the comment counts that import, as the baseline does.
    let mut files = [
        infer_files("src/shared", 6, &[]),
        infer_files("src/features/cart", 3, &[("src/shared", 6)]),
        infer_files("src/features/search", 3, &[("src/shared", 6)]),
        infer_files("src/features/profile", 3, &[("src/shared", 6)]),
    ]
    .concat();
    files.push(("src/features/icons/logo.svg".into(), "<svg/>\n".into()));
    files.push(("src/features/cart/logo.ts".into(), "import '../icons/logo.svg';\n".into()));
    let dir = infer_project("tally", &files);
    let (out, _, code) = run_in(&dir, &["init", "--infer"]);
    assert_eq!(code, 0, "{out}");
    let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    assert!(toml.contains("1 of the 55 imports that leave one go to another"), "{toml}");
    let baseline = std::fs::read_to_string(dir.join(".detangle-baseline.json")).unwrap();
    assert_eq!(baseline.matches("\"rule\": \"inferred-peers-src-features\"").count(), 1, "{baseline}");
    let (out, _, code) = run_in(&dir, &["check"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 0, "{out}");
}

#[test]
fn init_infer_suggests_excluding_a_template_folder_full_of_unresolvable_imports() {
    // A project generator: the files under cli/template/ are copied into a
    // new project, and their imports only resolve there.
    let template = |i: usize| (format!("cli/template/extras/src/page{i}.tsx"), "import '~/env';\nimport './index.module.css';\n".to_string());
    let mut files = layered_files();
    files.extend((0..6).map(template));
    files.push(("src/utils/broken.ts".into(), "import './gone';\n".into()));
    let dir = infer_project("template", &files);
    let (toml, err, code) = run_in(&dir, &["init", "--infer", "--dry-run"]);
    assert_eq!(code, 0, "{err}");
    let line = "# 12 of 13 unresolvable imports are under cli/template/ (placeholder imports?). To leave it out: exclude = [..., \"cli/template/**\"]\n";
    assert!(toml.contains(&format!("\"**/.next/**\"]\n{line}")), "{toml}");
    assert!(err.contains("suggests an `exclude` for cli/template/**"), "{err}");
    // Nothing is excluded until the suggestion is taken.
    let unresolvable = |dir: &std::path::Path| {
        let (out, _, _) = run_in(dir, &["check", "-f", "json"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-unresolvable").count()
    };
    assert_eq!(unresolvable(&dir), 13);
    std::fs::write(dir.join("detangle.toml"), toml.replace("\"**/.next/**\"]", "\"**/.next/**\", \"cli/template/**\"]")).unwrap();
    assert_eq!(unresolvable(&dir), 1);
    // A few unresolvable imports in such a folder are not worth a suggestion.
    std::fs::remove_file(dir.join("detangle.toml")).unwrap();
    for i in 1..6 {
        std::fs::remove_file(dir.join(template(i).0)).unwrap();
    }
    let (toml, err, code) = run_in(&dir, &["init", "--infer", "--dry-run"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(code, 0, "{err}");
    assert!(!toml.contains("unresolvable imports are under") && toml.contains("inferred-layers-src-1"), "{toml}");
}

#[test]
fn init_infer_writes_no_rules_for_a_project_without_layers() {
    // Flat: one folder. Tangled: two folders that import each other freely.
    let flat: Vec<(String, String)> = (0..8).map(|i| (format!("src/f{i}.ts"), format!("import './f{}';\n", (i + 1) % 8))).collect();
    let tangled = [infer_files("src/a", 5, &[("src/b", 5)]), infer_files("src/b", 5, &[("src/a", 5)])].concat();
    for (name, files) in [("flat", flat), ("tangled", tangled)] {
        let dir = infer_project(name, &files);
        let (out, _, code) = run_in(&dir, &["init", "--infer"]);
        let toml = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("No layers inferred"), "{out}");
        assert!(toml.starts_with(detangle::config::DEFAULT_CONFIG) && toml.contains("# No rules were inferred"), "{toml}");
        assert!(!toml.contains("inferred-"), "{name}: {toml}");
    }
}

/// What each import of `file` resolves to in `graph -f json --externals`:
/// (specifier, module id, or "unresolvable").
fn targets_of(project: &std::path::Path, file: &str) -> Vec<(String, String)> {
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["graph", "-f", "json", "--externals"]).current_dir(project).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let module = v["modules"].as_array().unwrap().iter().find(|m| m["id"] == file).unwrap_or_else(|| panic!("no {file} in {v:#}"));
    module["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            let unresolvable = d["types"].as_array().unwrap().iter().any(|t| t == "unresolvable");
            (d["specifier"].as_str().unwrap().to_string(), if unresolvable { "unresolvable".to_string() } else { d["module"].as_str().unwrap().to_string() })
        })
        .collect()
}

fn resolved(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

#[test]
fn workspace_packages_resolve_before_an_install() {
    // A fresh clone of an npm workspace: nothing is linked into node_modules
    // yet. Imports of the workspace's own packages resolve as they would
    // through the links `npm install` makes: `exports` (with the importer's
    // tsconfig customConditions), and without them `main`, subpaths, and the
    // index file of a package whose `main` is build output.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/npm");
    assert_eq!(
        targets_of(&dir, "packages/app/src/a.ts"),
        resolved(&[
            ("@w/lib", "packages/lib/src/index.ts"),
            ("@w/lib/feature", "packages/lib/src/feature.ts"),
            ("@w/lib/cond", "packages/lib/src/cond.ts"),
            ("plain", "packages/plain/lib/main.js"),
            ("plain/extra", "packages/plain/extra.js"),
            ("@w/main-only", "packages/main-only/index.ts"),
            // Still reported: `exports` that name build output (whatever
            // lies beside them), a subpath that isn't there, and a package
            // that isn't.
            ("@w/unbuilt", "unresolvable"),
            ("@w/lib/missing", "unresolvable"),
            ("plain/missing", "unresolvable"),
            ("@w/gone", "unresolvable"),
        ])
    );
    let (out, code) = detangle(&["check", "tests/fixtures/workspaces-fresh/npm", "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let unresolvable: Vec<&str> = v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-unresolvable").map(|x| x["to"].as_str().unwrap()).collect();
    assert_eq!((unresolvable, code), (vec!["@w/gone", "@w/lib/missing", "@w/unbuilt", "plain/missing"], 1), "{out}");
}

#[test]
fn workspace_packages_resolve_with_custom_conditions_from_a_workspace_tsconfig_base() {
    // A fresh clone where packages/*/tsconfig.json extend "@w/tsconfig/base.json",
    // a package of this workspace, which sets `customConditions`. Nothing is
    // linked yet, so the tsconfig can't be loaded as a whole; its conditions
    // still pick the `exports` entries they pick once the project is installed.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/conditions-extends");
    let want = resolved(&[("@w/lib", "packages/lib/src/index.ts"), ("@w/lib/sub", "packages/lib/src/sub.ts")]);
    // A file outside the tsconfig's `include` gets no conditions from it:
    // the other entries are build output, and the index.js beside the
    // package.json is no entry of a package with `exports`.
    let want_outside = resolved(&[("@w/lib", "unresolvable"), ("@w/lib/sub", "unresolvable")]);
    let targets = |dir: &std::path::Path| (targets_of(dir, "packages/app/src/a.ts"), targets_of(dir, "packages/app/scripts/b.ts"));
    assert_eq!(targets(&fixture), (want.clone(), want_outside.clone()));
    // The same as with the links an install makes.
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-conditions-extends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        std::fs::create_dir_all(dir.join("node_modules/@w")).unwrap();
        for name in ["app", "lib", "tsconfig"] {
            std::os::unix::fs::symlink(format!("../../packages/{name}"), dir.join("node_modules/@w").join(name)).unwrap();
        }
        let linked = targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(linked, (want, want_outside));
    }
}

#[cfg(unix)]
#[test]
fn a_package_outside_the_workspace_finds_the_root_link_before_an_install_as_after_it() {
    // examples/own is not one of the root's workspaces, has a lockfile of its
    // own and declares `@w/lib` with a version range. Once the root is
    // installed, Node finds the root's link from below it, so a fresh clone
    // answers the workspace package too, as for a package of the workspace.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/outside");
    let targets = |dir: &std::path::Path| (targets_of(dir, "examples/own/src/a.ts"), targets_of(dir, "packages/app/src/a.ts"));
    let linked = resolved(&[("@w/lib", "packages/lib/index.ts")]);
    assert_eq!(targets(&fixture), (linked.clone(), linked.clone()));
    let dir = std::env::temp_dir().join(format!("detangle-outside-root-install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&fixture, &dir);
    std::fs::create_dir_all(dir.join("node_modules/@w")).unwrap();
    std::os::unix::fs::symlink("../../packages/lib", dir.join("node_modules/@w/lib")).unwrap();
    let dir = dir.canonicalize().unwrap();
    let installed = targets(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(installed, (linked.clone(), linked));
}

#[test]
fn pnpm_links_a_workspace_package_only_where_it_is_declared() {
    // pnpm links a workspace package into the node_modules of the packages
    // that declare it (the lockfile's `link:` entries), so an undeclared
    // import fails after `pnpm install` and is reported before it too.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/pnpm");
    assert_eq!(
        targets_of(&dir, "packages/app/src/a.ts"),
        resolved(&[
            ("@p/lib", "packages/lib/index.ts"),
            // Declared by the root: found in the root's node_modules.
            ("@p/other", "packages/other/index.ts"),
            ("@p/undeclared", "unresolvable"),
        ])
    );
    // A file outside every package sees what the root declares.
    assert_eq!(targets_of(&dir, "tools/t.ts"), resolved(&[("@p/other", "packages/other/index.ts"), ("@p/lib", "unresolvable")]));
    // Lockfile 13 is JSON, and names a workspace package by its name.
    let dir = dir.with_file_name("pnpm-13");
    assert_eq!(
        targets_of(&dir, "packages/app/src/a.ts"),
        resolved(&[("@p/lib", "packages/lib/index.ts"), ("@p/other", "packages/other/index.ts"), ("@p/undeclared", "unresolvable")])
    );
}

#[test]
fn workspace_packages_without_a_lockfile_follow_the_package_manager() {
    let dir = std::env::temp_dir().join(format!("detangle-ws-managers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |rel: &str, body: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("package.json", r#"{ "name": "root", "private": true, "main": "root.ts", "workspaces": { "packages": ["packages/**", "!packages/skipped"] } }"#);
    write("root.ts", "");
    write("packages/a/package.json", r#"{ "name": "a", "dependencies": { "b": "workspace:*", "dayjs": "1", "root": "*" } }"#);
    write("packages/a/a.ts", "import 'b'; import 'c'; import 'skipped'; import 'b/missing'; import 'dayjs';");
    // npm links the root package as well when a workspace package depends on it.
    write("packages/a/r.ts", "import 'root';");
    write("packages/b/package.json", r#"{ "name": "b" }"#);
    write("packages/b/index.ts", "");
    write("packages/group/c/package.json", r#"{ "name": "c" }"#);
    write("packages/group/c/index.ts", "");
    write("packages/skipped/package.json", r#"{ "name": "skipped" }"#);
    write("packages/skipped/index.ts", "");
    let b = ("b", "packages/b/index.ts");
    let rest = [("skipped", "unresolvable"), ("b/missing", "unresolvable"), ("dayjs", "unresolvable")];
    // npm, Yarn classic, Bun: every workspace package is linked into the root.
    assert_eq!(targets_of(&dir, "packages/a/a.ts"), resolved(&[&[b, ("c", "packages/group/c/index.ts")], &rest[..]].concat()));
    assert_eq!(targets_of(&dir, "packages/a/r.ts"), resolved(&[("root", "root.ts")]));
    // Yarn Plug'n'Play (Yarn 2+ without `nodeLinker: node-modules`) and pnpm: only where declared.
    write(".yarnrc.yml", "enableTelemetry: false\n");
    assert_eq!(targets_of(&dir, "packages/a/a.ts"), resolved(&[&[b, ("c", "unresolvable")], &rest[..]].concat()));
    write(".yarnrc.yml", "nodeLinker: node-modules\n");
    assert_eq!(targets_of(&dir, "packages/a/a.ts"), resolved(&[&[b, ("c", "packages/group/c/index.ts")], &rest[..]].concat()));
    std::fs::remove_file(dir.join(".yarnrc.yml")).unwrap();
    write("pnpm-workspace.yaml", "packages:\n  - 'packages/**'\n  - '!packages/skipped'\n");
    assert_eq!(targets_of(&dir, "packages/a/a.ts"), resolved(&[&[b, ("c", "unresolvable")], &rest[..]].concat()));
    // Once the package is linked, the link decides, as before.
    std::fs::create_dir_all(dir.join("node_modules/b")).unwrap();
    write("node_modules/b/package.json", r#"{ "name": "b", "main": "main.js" }"#);
    write("node_modules/b/main.js", "");
    assert_eq!(targets_of(&dir, "packages/a/a.ts")[0], ("b".to_string(), "b".to_string()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_install_hint_leaves_out_workspace_packages() {
    // The hint names the npm package that isn't installed, not the workspace
    // package whose subpath is missing: installing wouldn't bring that.
    let dir = std::env::temp_dir().join(format!("detangle-ws-hint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |rel: &str, body: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("package.json", r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#);
    write("packages/a/package.json", r#"{ "name": "a", "dependencies": { "b": "*", "dayjs": "1" } }"#);
    write("packages/a/a.ts", "import 'b'; import 'b/missing'; import 'dayjs';");
    write("packages/b/package.json", r#"{ "name": "b" }"#);
    write("packages/b/index.ts", "");
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("1 import of 1 declared package doesn't resolve because it isn't installed (dayjs)"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `check` and `graph` on a copy of the ambient fixture: the unresolvable
/// specifiers, the `no-circular` and `not-to-dev-dep` hits, and where each
/// import of src/main.ts goes, as (specifier, module, types).
type AmbientRun = (Vec<String>, usize, Vec<(String, String, Vec<String>)>);

fn ambient_run(dir: &std::path::Path, cache: bool) -> AmbientRun {
    let run = |args: &[&str]| {
        let mut args = args.to_vec();
        if cache {
            args.push("--cache");
        }
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(&args).current_dir(dir).env("NO_COLOR", "1").output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let check = run(&["check", "-f", "json"]);
    let hits = check.as_array().unwrap();
    let mut unresolvable: Vec<String> =
        hits.iter().filter(|x| x["rule"] == "not-to-unresolvable").map(|x| x["to"].as_str().unwrap().to_string()).collect();
    unresolvable.sort();
    let other = hits.iter().filter(|x| x["rule"] == "no-circular" || x["rule"] == "not-to-dev-dep").count();
    let graph = run(&["graph", "-f", "json", "--externals"]);
    let main = graph["modules"].as_array().unwrap().iter().find(|m| m["id"] == "src/main.ts").unwrap().clone();
    let deps = main["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            let types = d["types"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect();
            (d["specifier"].as_str().unwrap().to_string(), d["module"].as_str().unwrap().to_string(), types)
        })
        .collect();
    (unresolvable, other, deps)
}

#[test]
fn ambient_module_declarations_resolve_imports() {
    let dir = std::env::temp_dir().join(format!("detangle-ambient-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ambient"), &dir);
    let (unresolvable, other, deps) = ambient_run(&dir, false);
    // Still reported: a misspelt name, a name only augmented (the file is a
    // module), a declaration in a package file nothing references, a file
    // that only a `*.svg` declaration matches, and a missing relative file.
    // And "host-api" twice: src/plain.js isn't in the tsconfig's program, and
    // app/src/index.ts is in the program of app/tsconfig.json, which doesn't
    // name the declaring file.
    assert_eq!(unresolvable, ["./missing.svg", "assets/missing.svg", "augmented", "host-api", "host-api", "host-apy", "virtual-hidden:x", "virtual:./gone.css"]);
    // The declaration's own import of src/main.ts makes no cycle, and the
    // dev dependency that declares a virtual module isn't a runtime import.
    assert_eq!(other, 0);
    let target = |spec: &str| deps.iter().find(|d| d.0 == spec).map(|d| (d.1.as_str(), d.2.iter().map(String::as_str).collect::<Vec<_>>())).unwrap();
    // One dependency per target: "~icons/mdi/home" and "virtual:other" are
    // behind the first, with "host-api".
    assert_eq!(target("host-api"), ("types/host.d.ts", vec!["local", "ambient"]));
    assert_eq!(target("virtual:pages/a"), ("types/pages.d.ts", vec!["local", "ambient"]));
    // Declared in an installed package, reached through `/// <reference types>`
    // (and from there `/// <reference path>`): a use of that package.
    assert_eq!(target("virtual:pwa-register"), ("pwa-plugin", vec!["npm-dev", "ambient"]));

    // The same from a warm parse cache, which keeps each file's declarations.
    let cold = ambient_run(&dir, true);
    assert!(dir.join("node_modules/.cache/detangle/parse-cache.bin").is_file());
    assert_eq!(ambient_run(&dir, true), cold);
    assert_eq!(cold, (unresolvable.clone(), other, deps));

    // Without the reference the package's declarations aren't in view, and
    // its modules fall to "virtual:*", as "virtual:pages/a" does without
    // its own pattern.
    std::fs::write(dir.join("types/pages.d.ts"), "export {};\n").unwrap();
    std::fs::remove_file(dir.join("types/env.d.ts")).unwrap();
    let (still, _, deps) = ambient_run(&dir, true);
    assert_eq!(still, unresolvable);
    assert!(deps.iter().all(|d| d.1 != "pwa-plugin" && d.1 != "types/pages.d.ts"), "{deps:?}");
    // With the patterns gone, each import they answered is reported again.
    std::fs::write(dir.join("types/host.d.ts"), "declare module \"host-api\";\n").unwrap();
    let (unresolvable, _, _) = ambient_run(&dir, true);
    assert_eq!(
        unresolvable,
        ["./missing.svg", "assets/missing.svg", "augmented", "host-api", "host-api", "host-apy", "virtual-hidden:x", "virtual:./gone.css", "virtual:./plain", "virtual:./plain.js", "virtual:other", "virtual:pages/a", "virtual:pwa-info", "virtual:pwa-register", "~icons/mdi/home"]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `init --infer` leaves a project that has dependency rules already to
/// `migrate`: it says that it wrote nothing and why, and so does the dry
/// run, which prints what `--force` would write.
#[test]
fn init_infer_says_why_it_writes_nothing() {
    let dir = affected_project(
        "infer-existing",
        &[
            (".eslintrc.json", r#"{ "plugins": ["import"], "rules": { "import/no-extraneous-dependencies": "error" } }"#),
            ("src/a.ts", "import \"./b\";\n"),
            ("src/b.ts", "export {};\n"),
        ],
    );
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        assert!(out.status.success(), "{args:?}");
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
    };
    for args in [&["init", "--infer"][..], &["init"]] {
        let (stdout, _) = run(args);
        assert!(stdout.contains("Nothing written") && stdout.contains(".eslintrc.json") && stdout.contains("--force"), "{stdout}");
        assert!(!dir.join("detangle.toml").exists());
    }
    let (stdout, stderr) = run(&["init", "--infer", "--dry-run"]);
    assert!(stdout.starts_with("# detangle.toml"), "{stdout}");
    assert!(stderr.contains(".eslintrc.json") && stderr.contains("--force"), "{stderr}");
    let (_, _) = run(&["init", "--infer", "--force"]);
    assert_eq!(std::fs::read_to_string(dir.join("detangle.toml")).unwrap(), stdout);
    let (_, stderr) = run(&["init", "--infer", "--force", "--dry-run"]);
    assert!(!stderr.contains(".eslintrc.json"), "{stderr}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An installed package that only names its declarations resolves by the
/// older `typings` field as by `types`; TypeScript reads both.
#[test]
fn typings_is_read_as_types() {
    let package = |field: &str| format!(r#"{{ "name": "{field}-only", "version": "1.0.0", "main": "", "{field}": "lib/core.d.ts" }}"#);
    let dir = affected_project(
        "typings",
        &[
            ("package.json", r#"{ "name": "t", "dependencies": { "types-only": "1.0.0", "typings-only": "1.0.0", "typings-gone": "1.0.0" } }"#),
            ("node_modules/types-only/package.json", &package("types")),
            ("node_modules/types-only/lib/core.d.ts", "export {};\n"),
            ("node_modules/typings-only/package.json", &package("typings")),
            ("node_modules/typings-only/lib/core.d.ts", "export {};\n"),
            ("node_modules/typings-gone/package.json", r#"{ "name": "typings-gone", "version": "1.0.0", "typings": "gone.d.ts" }"#),
            ("src/a.ts", "import type { A } from \"types-only\";\nimport { B } from \"typings-only\";\nimport type { C } from \"typings-gone\";\n"),
        ],
    );
    let found = targets_of(&dir, "src/a.ts");
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(found, resolved(&[("types-only", "types-only"), ("typings-only", "typings-only"), ("typings-gone", "unresolvable")]));
}

/// A package that a package.json declares and that isn't installed is what
/// an import of it is missing, also where the project has a `declare module`
/// for it: it is reported until the install. A pattern for a package's files
/// says nothing about a misspelt one, installed or not, and also where only
/// another package of the project declares it. A name nobody declares (a
/// virtual module) is the declaration's.
#[test]
fn a_declare_module_does_not_stand_for_a_declared_package() {
    let dir = affected_project(
        "declared-ambient",
        &[
            ("package.json", r#"{ "name": "d", "dependencies": { "shimmed": "1.0.0", "uploads": "1.0.0", "there": "1.0.0" } }"#),
            ("tsconfig.json", "{}"),
            (
                "types/shims.d.ts",
                "declare module \"shimmed\";\ndeclare module \"uploads/*.mjs\";\ndeclare module \"virtual:x\";\ndeclare module \"loose/*\";\ndeclare module \"there/untyped\";\ndeclare module \"there/*.mjs\";\ndeclare module \"sibling/*\";\n",
            ),
            ("lib/package.json", r#"{ "name": "lib", "devDependencies": { "sibling": "1.0.0" } }"#),
            ("lib/c.ts", "export {};\n"),
            ("src/a.ts", "import \"sibling/nope\";\nimport \"shimmed\";\nimport \"uploads/Upload.mjs\";\nimport \"uploads/Nope.mjs\";\nimport \"virtual:x\";\nimport \"loose/b\";\nimport \"there/untyped\";\nimport \"there/Nope.mjs\";\n"),
            ("app/package.json", r#"{ "name": "app" }"#),
            ("app/b.ts", "import \"shimmed\";\n"),
            ("node_modules/there/package.json", r#"{ "name": "there", "version": "1.0.0" }"#),
        ],
    );
    let shims = "types/shims.d.ts";
    let targets = |shimmed: &str, upload: &str| {
        let expected = [("shimmed", shimmed), ("uploads/Upload.mjs", upload), ("uploads/Nope.mjs", "unresolvable"), ("virtual:x", shims), ("there/Nope.mjs", "unresolvable"), ("sibling/nope", "unresolvable")];
        let found = targets_of(&dir, "src/a.ts");
        for (spec, to) in expected {
            assert!(found.contains(&(spec.to_string(), to.to_string())), "{spec} {to}: {found:?}");
        }
        // One edge for the names a file declares: `virtual:x` has the others.
        assert!(!found.iter().any(|(spec, to)| to == "unresolvable" && (spec == "loose/b" || spec == "there/untyped")), "{found:?}");
    };
    targets("unresolvable", "unresolvable");
    assert_eq!(targets_of(&dir, "app/b.ts"), resolved(&[("shimmed", "unresolvable")]));
    for pkg in ["shimmed", "uploads"] {
        std::fs::create_dir_all(dir.join("node_modules").join(pkg)).unwrap();
        std::fs::write(dir.join("node_modules").join(pkg).join("package.json"), format!(r#"{{ "name": "{pkg}", "version": "1.0.0" }}"#)).unwrap();
        std::fs::write(dir.join("node_modules").join(pkg).join("index.js"), "").unwrap();
    }
    std::fs::write(dir.join("node_modules/uploads/Upload.mjs"), "").unwrap();
    targets("shimmed", "uploads");
    assert_eq!(targets_of(&dir, "app/b.ts"), resolved(&[("shimmed", "shimmed")]));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A declaration counts when TypeScript has its file in the importing file's
/// program, however it got there: through the imports and `/// <reference>`
/// directives of the files the tsconfig names, through `compilerOptions.types`
/// and `typeRoots`, into a workspace package that isn't installed, and in a
/// project that a solution tsconfig references.
#[test]
fn ambient_declarations_follow_the_program() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ambient-program");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(args).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let check = run(&["check", "-f", "json"]);
    let mut unresolvable: Vec<(&str, &str)> = check
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["rule"] == "not-to-unresolvable")
        .map(|x| (x["from"].as_str().unwrap(), x["to"].as_str().unwrap()))
        .collect();
    unresolvable.sort();
    // Still reported: a file the tsconfig doesn't name, a program that
    // reaches neither package, a misspelt name, a referenced project that
    // doesn't have the declaring file, and a tsconfig without the `types`.
    assert_eq!(
        unresolvable,
        [
            ("fixtures/cases/1/output.js", "components"),
            ("other/src/page.ts", "@x/Link"),
            ("site/src/page.ts", "@x/Lonk"),
            ("solution/lib/main.ts", "virtual:app-env"),
            ("untyped/src/main.ts", "virtual:pwa-register"),
        ]
    );
    let graph = run(&["graph", "-f", "json", "--externals"]);
    let mut ambient: Vec<(&str, &str, &str)> = vec![];
    for m in graph["modules"].as_array().unwrap() {
        for d in m["dependencies"].as_array().unwrap() {
            if d["types"].as_array().unwrap().iter().any(|t| t == "ambient") {
                ambient.push((m["id"].as_str().unwrap(), d["specifier"].as_str().unwrap(), d["module"].as_str().unwrap()));
            }
        }
    }
    ambient.sort();
    assert_eq!(
        ambient,
        [
            // `files` names index.ts, whose `/// <reference types="./modules" />` loads it.
            ("fixtures/cases/1/input.js", "components", "fixtures/modules.d.ts"),
            // `typeRoots`: each package folder in it.
            ("roots/src/main.ts", "host-api", "roots/typings/host/index.d.ts"),
            // config.ts imports @x/plugin, whose types file references @x/aliases.
            ("site/src/page.ts", "@x/Link", "packages/aliases/src/index.d.ts"),
            // `include` is `${configDir}/src` in a base; tsconfig.json is a solution file.
            ("solid/src/server.ts", "virtual:solid-handler", "solid/src/virtual.d.ts"),
            // The project a solution tsconfig references, in another directory.
            ("solution/app/main.ts", "virtual:app-env", "solution/app/env.d.ts"),
            // `compilerOptions.types`: a workspace package and an installed one.
            ("typed/src/main.ts", "@x/Link", "packages/aliases/src/index.d.ts"),
            ("typed/src/main.ts", "virtual:pwa-register", "pwa-plugin"),
        ]
    );
}

/// A relative import written with an extension whose file isn't there, where
/// TypeScript takes another file of that name: `./types.ts` is `types.d.ts`,
/// `./dom.d.ts` is `dom.ts`, each in the order TypeScript tries them.
#[test]
fn relative_imports_take_the_extension_typescript_substitutes() {
    let fixture = "tests/fixtures/ts-extension-substitution";
    let (out, _) = detangle(&["graph", fixture, "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let main = v["modules"].as_array().unwrap().iter().find(|m| m["id"] == "src/main.ts").unwrap();
    let target = |spec: &str| {
        let dep = main["dependencies"].as_array().unwrap().iter().find(|d| d["specifier"] == spec).unwrap();
        dep["module"].as_str().unwrap().to_string()
    };
    // `.ts`: `.ts`, `.tsx`, `.d.ts`, `.js`, `.jsx`. The declaration file comes
    // before the JavaScript one next to it.
    assert_eq!(target("./schema.ts"), "src/schema.d.ts");
    assert_eq!(target("./types.ts"), "src/types.d.ts");
    assert_eq!(target("./panel.ts"), "src/panel.tsx");
    // `.d.ts` is tried as `.ts` is.
    assert_eq!(target("./dom.d.ts"), "src/dom.ts");
    // `.tsx` and `.jsx`: `.tsx`, `.ts`, `.d.ts`, `.jsx`, `.js`.
    assert_eq!(target("./view.tsx"), "src/view.ts");
    assert_eq!(target("./widget.jsx"), "src/widget.ts");
    // `.mts` and `.cts` stay in their own family.
    assert_eq!(target("./mod.mts"), "src/mod.d.mts");
    assert_eq!(target("./legacy.d.cts"), "src/legacy.cts");
    // Still reported: no file of that name, and one only in another family
    // (`cross.d.ts` doesn't answer `./cross.mts`).
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    assert_eq!(unresolvable(fixture), [s("src/main.ts", "./cross.mts"), s("src/main.ts", "./gone.ts")]);
}

/// An import that fails with the nearest tsconfig.json is tried with the
/// other tsconfigs that govern the file: a `tsconfig.*.json` next to it or
/// further up, a tsconfig.json above it, a project it `references`, each
/// only for the files its `files`, `include` and `exclude` name.
#[test]
fn failed_imports_try_the_other_tsconfigs_that_govern_the_file() {
    let fixture = "tests/fixtures/tsconfig-other-projects";
    let (out, _) = detangle(&["graph", fixture, "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let modules = v["modules"].as_array().unwrap();
    let target = |id: &str, spec: &str| {
        let module = modules.iter().find(|m| m["id"] == id).unwrap();
        let dep = module["dependencies"].as_array().unwrap().iter().find(|d| d["specifier"] == spec).unwrap();
        dep["module"].as_str().unwrap().to_string()
    };
    // tsconfig.spec.json at the root names the tests, and has the alias.
    assert_eq!(target("packages/app/src/main.spec.ts", "@acme/ui"), "packages/ui/src/index.ts");
    // tsconfig.web.json next to the nearest tsconfig.json: `paths`, and
    // `moduleSuffixes` for relative imports, index files and `paths` targets.
    let main = "packages/app/src/main.ts";
    assert_eq!(target(main, "~/util"), "packages/app/src/util.ts");
    assert_eq!(target(main, "./Button"), "packages/app/src/Button.web.ts");
    assert_eq!(target(main, "./Icon.js"), "packages/app/src/Icon.web.tsx");
    assert_eq!(target(main, "./menu"), "packages/app/src/menu/index.web.ts");
    assert_eq!(target(main, "~/Label"), "packages/app/src/Label.web.ts");
    // The root tsconfig.json has an alias the nearer one lacks.
    assert_eq!(target(main, "@root/ui/src/index"), "packages/ui/src/index.ts");
    assert_eq!(target("apps/tool.ts", "@root/ui/src/index"), "packages/ui/src/index.ts");
    // A project the nearest tsconfig.json references (the resolver finds a
    // direct reference by itself; kept here as part of the same rule).
    assert_eq!(target("packages/lib/src/a.ts", "#lib/b"), "packages/lib/src/b.ts");
    // Still reported: an alias of a tsconfig that doesn't name the file (in
    // `include`, or by `exclude`), or that names no files at all and is only
    // there to be extended (tsconfig.aliases.json); a file that isn't there; and
    // a name that only matches a file by adding `.json`.
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    let expected = [
        // `include: ["apps/*"]` names the files in apps, not below its folders.
        s("apps/site/src/page.ts", "@root/ui/src/index"),
        s("packages/app/src/main.spec.ts", "./Button"),
        s("packages/app/src/main.spec.ts", "@acme/gone"),
        s("packages/app/src/main.spec.ts", "@acme/settings"),
        s("packages/app/src/main.spec.ts", "~/util"),
        s("packages/app/src/main.ts", "./Gone"),
        s("packages/app/src/main.ts", "@acme/ui"),
        s("packages/app/src/native/n.ts", "@base/ui/src/index"),
        s("packages/app/src/native/n.ts", "@root/ui/src/index"),
        s("packages/app/src/native/n.ts", "~/util"),
        s("packages/lib/src/c.ts", "#lib/b"),
    ];
    assert_eq!(unresolvable(fixture), expected);
}

#[test]
fn an_es_module_under_node_resolution_names_a_base_url_file_in_full() {
    // The tsconfig.json at the root governs src/ with `nodenext` resolution
    // and `baseUrl: "."`, in a package with `"type": "module"`. TypeScript
    // takes a `baseUrl` name in an ES module as a file by its full name only:
    // `vite` is not the folder vite/ there, it is the declared package;
    // `vite/index.js` is the folder's file. A CommonJS file opens the folder.
    //
    // vite/tests has a tsconfig.json of its own, without `baseUrl`, where the
    // import fails for want of an install. The one at the root names that
    // file too and is tried then: it gives an ES module no folder either,
    // and a `paths` name in full (`tiny`, `@lib/util.js`) as before.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tsconfig-declared-package");
    let targets = |dir: &std::path::Path| (targets_of(dir, "src/main.ts"), targets_of(dir, "src/legacy.cts"), targets_of(dir, "vite/tests/a.spec.ts"));
    let commonjs = resolved(&[("vite", "vite/index.ts")]);
    let fresh = (
        resolved(&[("vite", "unresolvable"), ("vite/index.js", "vite/index.ts")]),
        commonjs.clone(),
        resolved(&[("vite", "unresolvable"), ("@lib/util.js", "lib/util.ts"), ("tiny", "lib/tiny.ts")]),
    );
    assert_eq!(targets(&fixture), fresh);
    let dir = std::env::temp_dir().join(format!("detangle-base-url-in-full-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&fixture, &dir);
    std::fs::create_dir_all(dir.join("node_modules/vite")).unwrap();
    std::fs::write(dir.join("node_modules/vite/package.json"), r#"{ "name": "vite", "version": "7.0.0", "main": "index.js" }"#).unwrap();
    std::fs::write(dir.join("node_modules/vite/index.js"), "exports.build = 1;\n").unwrap();
    let installed = targets(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    let package = (
        resolved(&[("vite", "vite"), ("vite/index.js", "vite/index.ts")]),
        commonjs,
        resolved(&[("vite", "vite"), ("@lib/util.js", "lib/util.ts"), ("tiny", "lib/tiny.ts")]),
    );
    assert_eq!(installed, package);
}

#[test]
fn a_file_that_a_later_name_gives_in_full_or_an_install_links_stands() {
    // Under the same tsconfig, `twice` has two names in `paths`: a folder,
    // which an ES module doesn't open, then the folder's file in full, which
    // it takes. `linked` is a workspace package that `paths` name by its
    // folder: an install links it, and its `exports` give the same file, so
    // it isn't a declared package that is missing.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tsconfig-declared-package");
    assert_eq!(targets_of(&fixture, "src/more.ts"), resolved(&[("twice", "lib/twice/index.ts"), ("linked", "packages/linked/src/index.ts")]));
}

#[cfg(unix)]
#[test]
fn a_dangling_workspace_link_stays_unresolvable() {
    // An installed project whose link for a workspace package points at build
    // output that isn't built (pnpm with `publishConfig.directory`): Node
    // fails there until the build, so the import stays reported. Only a
    // package with no link at all resolves as an install would link it.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/npm");
    let dir = std::env::temp_dir().join(format!("detangle-dangling-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&fixture, &dir);
    std::fs::create_dir_all(dir.join("node_modules/@w")).unwrap();
    std::os::unix::fs::symlink("../../packages/lib/build", dir.join("node_modules/@w/lib")).unwrap();
    let got = targets_of(&dir, "packages/app/src/a.ts");
    std::fs::remove_dir_all(&dir).unwrap();
    let of = |spec: &str| got.iter().find(|(s, _)| s == spec).map(|(_, t)| t.clone());
    assert_eq!(
        (of("@w/lib"), of("@w/lib/feature"), of("plain")),
        (Some("unresolvable".to_string()), Some("unresolvable".to_string()), Some("packages/plain/lib/main.js".to_string())),
        "{got:?}"
    );
}

#[test]
fn pnpm_links_a_package_that_depends_on_itself() {
    // A package that lists itself in its devDependencies (`workspace:^`):
    // pnpm links it into its own node_modules, and the lockfile records the
    // link to the importer's own directory as a quoted `'link:'`. The tests
    // have a package.json of their own, so Node's self-reference isn't it.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/pnpm-self");
    // The directive resolves through `exports`, and brings the module it
    // declares into the program of test/tsconfig.json.
    let ambient = targets_of(&dir, "test/a.test.ts");
    assert_eq!(ambient, resolved(&[("virtual:self", "src/client.d.ts"), ("selfpkg", "unresolvable")]));
    // Still reported: the entry point that a build makes.
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    assert_eq!(unresolvable("tests/fixtures/workspaces-fresh/pnpm-self"), [s("test/a.test.ts", "selfpkg")]);
}

#[test]
fn a_package_imports_itself_by_name_through_its_exports() {
    // Node's self-reference: in a file of a package that has a `name` and
    // `exports`, the package's own name resolves through those `exports`.
    // pnpm links no package into itself, and here the tsconfig extends a
    // workspace package that isn't installed, so its `customConditions` come
    // from the tsconfig that failed to load.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/self-reference");
    let targets = |dir: &std::path::Path| {
        ["packages/lib/test/self.test.ts", "packages/lib/test/nested/n.test.ts", "packages/plain/test/self.test.ts"].map(|f| targets_of(dir, f))
    };
    let want = [
        resolved(&[("@w/lib", "packages/lib/src/index.ts"), ("@w/lib/sub", "packages/lib/src/sub.ts"), ("@w/lib/src/internal", "unresolvable")]),
        // Still reported: a file under a nearer package.json, and a package without `exports`.
        resolved(&[("@w/lib", "unresolvable")]),
        resolved(&[("plain", "unresolvable")]),
    ];
    assert_eq!(targets(&fixture), want);
    // The same once the tsconfig's base is linked and the tsconfig loads.
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-self-reference-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        for name in ["lib", "plain"] {
            let scope = dir.join("packages").join(name).join("node_modules/@w");
            std::fs::create_dir_all(&scope).unwrap();
            std::os::unix::fs::symlink("../../../tsconfig", scope.join("tsconfig")).unwrap();
        }
        let linked = targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(linked, want);
    }
}

/// An `imports` entry that names a package (`"#lib/*": "@i/lib/*"`) is an
/// import of that package, in Node as in TypeScript: of a workspace package
/// before an install links it as after. The package's `exports` decide, an
/// npm package that isn't installed stays reported, and a file whose
/// nearest package.json has no `imports` has none.
#[test]
fn an_imports_entry_that_names_a_workspace_package_is_an_import_of_it() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/imports-package");
    let targets = |dir: &std::path::Path| (targets_of(dir, "packages/app/src/main.ts"), targets_of(dir, "packages/app/src/deep/inner.ts"));
    let pair = |spec: &str, to: &str| (spec.to_string(), to.to_string());
    let want = (
        vec![
            pair("#lib", "packages/lib/src/index.ts"),
            pair("#lib/util", "packages/lib/src/util.ts"),
            pair("#by-condition", "packages/lib/src/third.ts"),
            pair("#lib/gone", "unresolvable"),
            pair("#npm", "unresolvable"),
            pair("#local", "packages/app/src/local.ts"),
        ],
        vec![pair("#lib", "unresolvable")],
    );
    assert_eq!(targets(&fixture), want);
    // The same with the link an install makes.
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-imports-package-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        std::fs::create_dir_all(dir.join("node_modules/@i")).unwrap();
        std::os::unix::fs::symlink("../../packages/lib", dir.join("node_modules/@i/lib")).unwrap();
        let linked = targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(linked, want);
    }
}

/// A file is in a TypeScript program when the tsconfig names it or a file
/// the tsconfig names imports it (a JavaScript file only with `allowJs`),
/// and then resolves with that tsconfig's `customConditions`, wherever in
/// the project the tsconfig is.
#[test]
fn custom_conditions_apply_to_the_files_a_program_reaches() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/conditions-reached");
    let source = "packages/lib/src/index.ts";
    let targets = |dir: &std::path::Path| {
        let of = |file: &str| targets_of(dir, file).into_iter().find(|(spec, _)| spec == "@c/lib").map(|(_, to)| to).unwrap();
        let through = |file: &str| targets_of(dir, file).into_iter().find(|(spec, _)| spec == "#lib").map(|(_, to)| to).unwrap();
        [
            // `include` is `src/**/*.ts`: index.ts imports author.js, which imports deep.js.
            of("apps/studio/src/schema/author.js"),
            of("apps/studio/src/schema/deep.js"),
            // A TypeScript file outside `include` that main.ts imports.
            of("apps/studio/lib/extra.ts"),
            // `include` is `src`, which with `allowJs` names the JavaScript file.
            of("apps/named/src/x.js"),
            // A file that a tsconfig of its own names, without the condition,
            // and that main.ts imports: the studio's program has it too.
            of("apps/studio/starter/src/button.ts"),
            // A file that a program elsewhere in the project has: tools/cli,
            // with the condition, imports it; its own tsconfig has none.
            of("apps/far/src/index.ts"),
            // Still reported, as the package's other entry is build output:
            // a script nothing in the program imports, and a JavaScript file
            // imported in a program without `allowJs`.
            of("apps/studio/scripts/build.js"),
            of("apps/plain/src/page.js"),
            // Beside it, a file only its own tsconfig has.
            of("apps/studio/starter/src/alone.ts"),
            of("apps/far/src/alone.ts"),
            // Through the `imports` of the file's package, which name the
            // workspace package: with the condition where tools/cli has the
            // file, without it where only its own tsconfig does.
            through("apps/far/src/index.ts"),
            through("apps/far/src/alone.ts"),
        ]
    };
    let want = [source, source, source, source, source, source, "unresolvable", "unresolvable", "unresolvable", "unresolvable", "packages/lib/src/other.ts", "unresolvable"].map(String::from);
    assert_eq!(targets(&fixture), want);
    // The same with the links an install makes.
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-conditions-reached-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        std::fs::create_dir_all(dir.join("node_modules/@c")).unwrap();
        std::os::unix::fs::symlink("../../packages/lib", dir.join("node_modules/@c/lib")).unwrap();
        let linked = targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(linked, want);
    }
}

/// A `declare module` answers an import in every file of a program that has
/// the declaration: also in a file the tsconfig above it doesn't name and a
/// named file imports (a JavaScript helper beside a test, with `allowJs`),
/// and in the declaring file itself, whatever program has it. A file that
/// nothing in the program imports gets none.
#[test]
fn a_declared_module_answers_in_a_file_the_program_reaches() {
    let dir = std::env::temp_dir().join(format!("detangle-ambient-reached-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |rel: &str, body: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("package.json", r#"{ "name": "site", "dependencies": { "untyped": "1.0.0" } }"#);
    write("tsconfig.json", r#"{ "compilerOptions": { "allowJs": true }, "include": ["test/**/*.test.ts", "types"] }"#);
    write("types/global.d.ts", "declare module 'server-only' {}\ndeclare module 'untyped' {}\n");
    write("test/lib/utils.test.ts", "import { PI } from './utils';\nexport const p = PI;\n");
    write("test/lib/utils.js", "import 'server-only';\nimport 'untyped';\nexport const PI = 3;\n");
    write("test/lib/alone.js", "import 'server-only';\n");
    write("misc/own.d.ts", "declare module 'virtual:own' {\n  export type T = number;\n}\ndeclare module 'virtual:user' {\n  export type U = import('virtual:own').T;\n  export type V = import('virtual:other').T;\n}\n");
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut hits: Vec<(String, String)> =
        v.as_array().unwrap().iter().filter(|x| x["rule"] == "not-to-unresolvable").map(|x| (x["from"].as_str().unwrap().to_string(), x["to"].as_str().unwrap().to_string())).collect();
    hits.sort();
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    // And a package that an install brings, not installed yet, stays
    // reported in the reached file though the project declares its types.
    assert_eq!(hits, [s("misc/own.d.ts", "virtual:other"), s("test/lib/alone.js", "server-only"), s("test/lib/utils.js", "untyped")]);
}

/// TypeScript has every file a tsconfig names, whatever git ignores. A
/// declaration file that a framework writes and the project's .gitignore
/// lists (env.d.ts, with `/// <reference types="framework/client" />`) still
/// brings the modules that the framework's types declare into the program.
#[test]
fn ignored_declaration_files_a_tsconfig_names_are_in_its_program() {
    let dir = std::env::temp_dir().join(format!("detangle-ignored-declarations-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |rel: &str, body: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("package.json", r#"{ "name": "site", "devDependencies": { "framework": "1.0.0" } }"#);
    write("node_modules/framework/package.json", r#"{ "name": "framework", "version": "1.0.0", "exports": { "./client": "./client.d.ts" } }"#);
    write("node_modules/framework/client.d.ts", "/// <reference path=\"./types/content.d.ts\" />\ndeclare module 'framework:middleware' {}\n");
    write("node_modules/framework/types/content.d.ts", "declare module 'framework:content' {}\n");
    write("tsconfig.json", r#"{ "include": [".gen/types.d.ts", "src"] }"#);
    write("src/env.d.ts", "/// <reference types=\"framework/client\" />\n/// <reference path=\"./more.d.ts\" />\n");
    write("src/more.d.ts", "declare module 'virtual:more' {}\n");
    write(".gen/types.d.ts", "declare module 'virtual:generated' {}\n");
    write("build/stale.d.ts", "declare module 'virtual:stale' {}\n");
    write("src/a.ts", "import 'framework:content';\nimport 'framework:middleware';\nimport 'virtual:more';\nimport 'virtual:generated';\nimport 'framework:missing';\nimport 'virtual:stale';\n");
    // Another program, which names none of those files.
    write("other/tsconfig.json", r#"{ "include": ["src"] }"#);
    write("other/src/b.ts", "import 'framework:content';\n");
    // A third, whose `types` name a declaration file of the project by its
    // path (a file a tool writes beside the tsconfig), outside `include`.
    write("worker/tsconfig.json", r#"{ "compilerOptions": { "types": ["./runtime.d.ts"] }, "include": ["src"] }"#);
    write("worker/runtime.d.ts", "declare module 'platform:workers' {}\n");
    write("worker/src/w.ts", "import 'platform:workers';\nimport 'platform:missing';\n");
    let run = || {
        let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut hits: Vec<(String, String)> = v
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["rule"] == "not-to-unresolvable")
            .map(|x| (x["from"].as_str().unwrap().to_string(), x["to"].as_str().unwrap().to_string()))
            .collect();
        hits.sort();
        hits
    };
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    // Still reported: a name nothing declares, a declaration in a folder the
    // tsconfig doesn't name, and an import in a program without the files.
    let want = [s("other/src/b.ts", "framework:content"), s("src/a.ts", "framework:missing"), s("src/a.ts", "virtual:stale"), s("worker/src/w.ts", "platform:missing")];
    assert_eq!(run(), want);
    // The same when git ignores the files the framework writes.
    write(".gitignore", "env.d.ts\nmore.d.ts\nruntime.d.ts\n.gen/\nbuild/\n");
    let ignored = run();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(ignored, want);
}

/// A package that imports itself by name (or through `imports`) where
/// `exports` names output of the package's own tsconfig (`outDir`,
/// `declarationDir`): TypeScript takes the source file the output is built
/// from, so nothing has to be built first.
#[test]
fn a_package_importing_its_own_output_gets_the_source() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/own-output");
    // `rootDir` and `outDir`, with a `.js` name whose source is `.tsx`.
    let elements = "packages/elements/src/test/index_test.ts";
    let mut got = targets_of(&fixture, elements);
    got.sort();
    assert_eq!(
        got,
        resolved(&[
            ("#gone", "unresolvable"),
            ("#internal", "packages/elements/src/internal.ts"),
            ("elements", "packages/elements/src/index.ts"),
            ("elements/decorators.js", "packages/elements/src/decorators.tsx"),
            // No source file of that name, and an entry that isn't in `outDir`.
            ("elements/gone.js", "unresolvable"),
            ("elements/plain.js", "unresolvable"),
        ])
    );
    // `declarationDir`, set over a base's options; a subpath pattern. The
    // package is CommonJS, so the `require` entry counts: `lib/index.js` is
    // built from `src/index.ts`, not from the `src/index.mjs` beside it.
    let mut got = targets_of(&fixture, "packages/core/src/index.test.ts");
    got.sort();
    assert_eq!(
        got,
        resolved(&[
            ("@own/core", "packages/core/src/index.ts"),
            ("@own/core/utils/join", "packages/core/src/utils/join.ts"),
            ("@own/core/utils/split", "unresolvable"),
        ])
    );
    // `composite` without `rootDir`: laid out from the tsconfig's directory.
    assert_eq!(targets_of(&fixture, "packages/comp/test/comp.test.ts"), resolved(&[("comp", "packages/comp/src/index.ts")]));
    // Still reported: a tsconfig without `outDir`, one whose module
    // resolution doesn't read `exports`, and another package's import of the
    // unbuilt package.
    assert_eq!(targets_of(&fixture, "packages/bare/src/bare.test.ts"), resolved(&[("bare", "unresolvable")]));
    assert_eq!(targets_of(&fixture, "packages/old/src/old.test.ts"), resolved(&[("old", "unresolvable")]));
    let mut got = targets_of(&fixture, "packages/app/src/main.ts");
    got.sort();
    assert_eq!(got, resolved(&[("@own/core", "unresolvable"), ("elements", "unresolvable")]));
}

/// Built and git-ignored output isn't scanned, so an import of a workspace
/// package ends there, and a cycle between two packages would go unseen
/// (#95). It goes on in the source file the package's own tsconfig builds
/// that output from. The import itself stays at the output, which is what
/// rules are about: one against deep imports into another package's `src/`
/// has nothing to say about an import through its `exports`.
#[test]
fn a_cycle_through_built_output_that_is_ignored_is_found() {
    let dir = std::env::temp_dir().join(format!("detangle-built-output-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let write = |path: &str, text: &str| {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    write("package.json", r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#);
    write(".gitignore", "dist/\ntypes/\nnode_modules/\n");
    write(
        "detangle.toml",
        r#"
[[forbidden]]
name = "no-circular"
severity = "error"
to = { circular = true }

[[forbidden]]
name = "no-folder-cycles"
severity = "error"
scope = "folder"
to = { circular = true }

[[forbidden]]
name = "cycles-through-b"
severity = "error"
to = { circular = true, via = '^packages/b/src/' }

[[forbidden]]
name = "cycles-in-sources"
severity = "error"
to = { circular = true, via_only = '/src/' }

[[forbidden]]
name = "no-package-internals"
severity = "error"
from = { path = '^packages/([^/]+)/' }
to = { path = '^packages/[^/]+/src/', path_not = '^packages/$1/' }
"#,
    );
    let import = |spec: &str| format!("import {{ x }} from \"{spec}\";\nexport const y = () => x;\n");
    // A package with `exports`, `compilerOptions`, and what it imports; it is
    // built, and a test imports the package by its own name.
    let package = |name: &str, exports: &str, options: &str, imports: &str| {
        write(&format!("packages/{name}/package.json"), &format!(r#"{{ "name": "@v/{name}", "type": "module", "dependencies": {{ "{imports}": "*" }}, "exports": {exports} }}"#));
        write(&format!("packages/{name}/tsconfig.json"), &format!(r#"{{ "compilerOptions": {options}, "include": ["src"], "exclude": ["src/left-out.ts"] }}"#));
        write(&format!("packages/{name}/src/index.ts"), &import(imports));
        write(&format!("packages/{name}/src/index.test.ts"), &import(&format!("@v/{name}")));
        for output in ["dist/index.js", "dist/index.d.ts", "dist/index.mjs", "types/index.d.ts"] {
            write(&format!("packages/{name}/{output}"), &import(imports));
        }
    };
    let dist = r#"{ "import": "./dist/index.js", "types": "./dist/index.d.ts" }"#;
    let options = r#"{ "outDir": "dist", "rootDir": "src", "declaration": true }"#;
    // The issue's two packages.
    package("a", dist, options, "@v/b");
    package("b", dist, options, "@v/a");
    // Without `rootDir` TypeScript takes the directory the files have in
    // common; `declarationDir`, and the `types` entry first.
    package("c", r#"{ "types": "./types/index.d.ts", "default": "./dist/index.js" }"#, r#"{ "outDir": "dist", "declarationDir": "types" }"#, "@v/d");
    // A bundler writes `index.mjs` for `index.ts`, where TypeScript wouldn't.
    package("d", r#""./dist/index.mjs""#, r#"{ "noEmit": true, "outDir": "dist" }"#, "@v/c");
    // No cycle: nothing says what a bundler's file is made of, nor a file
    // the tsconfig leaves out.
    package("e", r#""./dist/bundle.js""#, options, "@v/f");
    package("f", r#""./dist/left-out.js""#, options, "@v/e");
    write("packages/e/dist/bundle.js", "");
    write("packages/f/dist/left-out.js", "");
    write("packages/f/src/left-out.ts", &import("@v/e"));

    let check = |how: &str| {
        // The dependencies are the ones written.
        let index = |p: &str| targets_of(&dir, &format!("packages/{p}/src/index.ts"));
        assert_eq!(index("a"), resolved(&[("@v/b", "packages/b/dist/index.js")]), "{how}");
        assert_eq!(index("d"), resolved(&[("@v/c", "packages/c/types/index.d.ts")]), "{how}");
        let (out, err, code) = run_in(&dir, &["check", "-f", "json"]);
        assert_eq!(code, 1, "{how}: {out}{err}");
        let found: serde_json::Value = serde_json::from_str(&out).unwrap();
        let text = |v: &serde_json::Value| v.as_str().unwrap().trim_start_matches("packages/").to_string();
        let of = |rule: &str| -> Vec<String> {
            let of_rule = found.as_array().unwrap().iter().filter(|v| v["rule"] == rule);
            of_rule.map(|v| format!("{} -> {}: {}", text(&v["from"]), text(&v["to"]), v["cycle"].as_array().unwrap().iter().map(text).collect::<Vec<_>>().join(" "))).collect()
        };
        let ab = ["a/src/index.ts -> b/dist/index.js: a/src/index.ts b/src/index.ts a/src/index.ts", "b/src/index.ts -> a/dist/index.js: b/src/index.ts a/src/index.ts b/src/index.ts"];
        let cd = ["c/src/index.ts -> d/dist/index.mjs: c/src/index.ts d/src/index.ts c/src/index.ts", "d/src/index.ts -> c/types/index.d.ts: d/src/index.ts c/src/index.ts d/src/index.ts"];
        assert_eq!(of("no-circular"), [ab, cd].concat(), "{how}");
        assert_eq!(of("cycles-in-sources"), [ab, cd].concat(), "{how}");
        assert_eq!(of("cycles-through-b"), ab, "{how}");
        // A test's import of its own package isn't a cycle of the folder.
        let folders = ["a/src -> b/dist: a/src b/src a/src", "b/src -> a/dist: b/src a/src b/src", "c/src -> d/dist: c/src d/src c/src", "d/src -> c/types: d/src c/src d/src"];
        assert_eq!(of("no-folder-cycles"), folders, "{how}");
        assert_eq!(of("no-package-internals"), [""; 0], "{how}");
        // What isn't traced could be a cycle, and `check` says so (f has two files);
        // the tests' imports of their own package couldn't.
        let note = "3 imports end at build output whose source isn't known (packages/e/dist/, packages/f/dist/), so a cycle between packages could go unseen: set `outDir` and `rootDir` in the package's tsconfig, see https://github.com/debug-diary-1/detangle/blob/main/docs/reference.md#cycles-between-packages";
        assert_eq!(err, format!("note: {note}\n"), "{how}");
        assert!(run_in(&dir, &["check", "-f", "github"]).0.contains(&format!("::warning title=detangle::{note}\n")), "{how}");
        assert!(run_in(&dir, &["check", "-f", "markdown"]).0.contains(&format!("> [!WARNING]\n> {note}\n")), "{how}");
        // `why` follows the imports as written.
        let (out, _, code) = run_in(&dir, &["why", "packages/a/src/index.ts", "packages/b/dist/index.js"]);
        assert!(code == 0 && out.contains("1 hops"), "{how}: {out}");
    };
    check("not linked");
    #[cfg(unix)]
    {
        std::fs::create_dir_all(dir.join("node_modules/@v")).unwrap();
        for name in ["a", "b", "c", "d", "e", "f"] {
            std::os::unix::fs::symlink(format!("../../packages/{name}"), dir.join("node_modules/@v").join(name)).unwrap();
        }
        check("linked");
    }
    // A source that a rule doesn't follow the output into.
    let config = std::fs::read_to_string(dir.join("detangle.toml")).unwrap();
    write("detangle.toml", &format!("[options]\ndo_not_follow = '/dist/'\n{config}"));
    let (out, err, _) = run_in(&dir, &["check", "-f", "json"]);
    assert!(!out.contains("no-circular") && err.is_empty(), "{out}{err}");
    // No rule about cycles: nothing to say either.
    write("detangle.toml", "[[forbidden]]\nname = \"unresolved\"\nto = { could_not_resolve = true }\n");
    assert_eq!(run_in(&dir, &["check"]).1, "");
    // One of the two no longer leads back to the other: no cycle to miss.
    write("detangle.toml", &config);
    write("packages/f/src/index.ts", "");
    write("packages/f/src/left-out.ts", "");
    assert_eq!(run_in(&dir, &["check"]).1, "");
    // Nor is a file that is left out of the scan, and no build made, output.
    write("packages/f/src/index.ts", "import '../../e/vendor/lib.js';");
    write("packages/e/vendor/lib.js", "");
    write("detangle.toml", &format!("[options]\nexclude = ['**/vendor/**']\n{config}"));
    assert_eq!(run_in(&dir, &["check"]).1, "");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// pnpm with `publicHoistPattern` or `shamefullyHoist` also links the
/// workspace packages whose names match into the root's `node_modules`
/// (`hoistWorkspacePackages`, on since pnpm 9), for every file below it.
#[test]
fn pnpm_public_hoisting_links_workspace_packages_into_the_root() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/pnpm-hoist");
    let targets = |dir: &std::path::Path| {
        [
            targets_of(dir, "packages/app/src/a.js"),
            targets_of(dir, "packages/themes/src/presets/aura/index.js"),
            targets_of(dir, "examples/site/main.js"),
        ]
        .concat()
    };
    let themes = ("@h/themes", "packages/themes/src/index.js");
    let button = ("@h/themes/aura/button", "packages/themes/src/presets/aura/button/index.js");
    // `publicHoistPattern: ['@h/*', 'left-*']`: no package declares
    // @h/themes, and it resolves from a package, from under a nested
    // package.json and from a folder that isn't a workspace package. `plain`
    // matches no pattern. `left-pad` matches one, but the lockfile has an npm
    // package of that name, which is what the root's node_modules gets.
    let unhoisted = [("plain", "unresolvable"), ("left-pad", "unresolvable")];
    assert_eq!(targets(&fixture), resolved(&[themes, unhoisted[0], unhoisted[1], button, unhoisted[0], themes]));
    let dir = std::env::temp_dir().join(format!("detangle-pnpm-hoist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&fixture, &dir);
    let workspace = "packages:\n  - 'packages/*'\n";
    // `shamefully-hoist` in .npmrc: every workspace package.
    std::fs::write(dir.join("pnpm-workspace.yaml"), workspace).unwrap();
    std::fs::write(dir.join(".npmrc"), "registry=https://registry.npmjs.org/\nshamefully-hoist = true\n").unwrap();
    let plain = ("plain", "packages/plain/index.js");
    let shamefully = targets(&dir);
    // Switched off, and without any pattern: only where declared.
    std::fs::write(dir.join("pnpm-workspace.yaml"), format!("{workspace}shamefullyHoist: true\nhoistWorkspacePackages: false\n")).unwrap();
    std::fs::remove_file(dir.join(".npmrc")).unwrap();
    let off = targets(&dir);
    std::fs::write(dir.join("pnpm-workspace.yaml"), workspace).unwrap();
    let none = targets(&dir);
    // Before pnpm 9 (lockfile 6) workspace packages weren't hoisted.
    std::fs::write(dir.join("pnpm-workspace.yaml"), format!("{workspace}shamefullyHoist: true\n")).unwrap();
    let lock = std::fs::read_to_string(dir.join("pnpm-lock.yaml")).unwrap();
    std::fs::write(dir.join("pnpm-lock.yaml"), lock.replace("lockfileVersion: '9.0'", "lockfileVersion: '6.0'")).unwrap();
    let pnpm_8 = targets(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(shamefully, resolved(&[themes, plain, unhoisted[1], button, plain, themes]));
    let nothing = [("@h/themes", "unresolvable"), unhoisted[0], unhoisted[1], ("@h/themes/aura/button", "unresolvable"), unhoisted[0], ("@h/themes", "unresolvable")];
    assert_eq!((off, none, pnpm_8), (resolved(&nothing), resolved(&nothing), resolved(&nothing)));
}

/// A link to a directory that isn't there (a nested project whose lockfile
/// links a package to a folder a build step makes) is no package for Node
/// or TypeScript: they go on to the next `node_modules` up, where the
/// workspace around it links the package.
#[test]
fn a_link_to_a_missing_directory_gives_way_to_one_further_up() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/pnpm-nested");
    assert_eq!(
        targets_of(&dir, "integration/app/src/main.ts"),
        // @n/core has `exports` without an entry for the package itself,
        // and nothing further up links @n/gone: still reported.
        resolved(&[
            ("@n/router", "packages/router/index.ts"),
            ("@n/router/testing", "packages/router/testing/index.ts"),
            ("@n/core", "unresolvable"),
            ("@n/gone", "unresolvable"),
        ])
    );
    // An ES module under `nodenext` can't import a directory of a package.
    assert_eq!(targets_of(&dir, "integration/esm/all.ts"), resolved(&[("@n/router", "packages/router/index.ts"), ("@n/router/testing", "unresolvable")]));
    // `check` reports the three, and its note on build output copes with
    // `exports` that have no entry for the package itself.
    assert_eq!(unresolvable("tests/fixtures/workspaces-fresh/pnpm-nested").len(), 3);
}

/// The `customConditions` of every tsconfig that names a file count for its
/// imports, not only those of the nearest tsconfig.json when it lists the
/// file: a JavaScript file that a tsconfig takes in with `checkJs` alone,
/// and a file that a tsconfig further up names too.
#[test]
fn custom_conditions_come_from_every_tsconfig_that_names_the_file() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspaces-fresh/conditions-governing");
    let lib = resolved(&[("lib", "packages/lib/dev/index.js")]);
    // `checkJs` without `allowJs`, in a tsconfig the package's own extends.
    assert_eq!(targets_of(&dir, "packages/app/dev/main.js"), lib);
    assert_eq!(targets_of(&dir, "test/all.js"), lib);
    // The nearest tsconfig.json has no conditions; the root one names the file too.
    assert_eq!(targets_of(&dir, "packages/strict/src/index.ts"), lib);
    // No tsconfig names the file: the entry without the condition, which isn't built.
    assert_eq!(targets_of(&dir, "scripts/build.js"), resolved(&[("lib", "unresolvable")]));
}

/// A `package.json` that isn't strict JSON (comments, a trailing comma)
/// doesn't stop the relative imports of the files beside it: TypeScript
/// reads it leniently. A file that isn't there is still reported.
#[test]
fn relative_imports_beside_a_package_json_with_comments_resolve() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/manifest-comments");
    assert_eq!(
        targets_of(&dir, "src/public_api.ts"),
        resolved(&[
            ("./lib/service", "src/lib/service.ts"),
            ("./lib/component.js", "src/lib/component.ts"),
            ("./dir", "src/dir/index.ts"),
            ("./lib/gone", "unresolvable"),
        ])
    );
    // A directory with such a `package.json` of its own: TypeScript takes its
    // `main`, which isn't read here, and the index beside it isn't guessed.
    assert_eq!(targets_of(&dir, "src/inner.ts"), resolved(&[("./pkg", "unresolvable"), ("./pkg/entry", "src/pkg/entry.ts")]));
}

/// An import that fails with the tsconfigs above its file is tried with the
/// TypeScript programs that hold the file, wherever their tsconfig is: the
/// ones that name it, and the ones that reach it through imports.
#[test]
fn failed_imports_try_the_programs_that_hold_the_file() {
    let fixture = "tests/fixtures/tsconfig-program-reach";
    let (out, _) = detangle(&["graph", fixture, "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let modules = v["modules"].as_array().unwrap();
    let target = |id: &str, spec: &str| {
        let module = modules.iter().find(|m| m["id"] == id).unwrap();
        let dep = module["dependencies"].as_array().unwrap().iter().find(|d| d["specifier"] == spec).unwrap();
        dep["module"].as_str().unwrap().to_string()
    };
    // The test project names kit.test.ts, which imports the package: its
    // program holds the package's files, and has the alias they lack.
    assert_eq!(target("packages/kit/src/a.ts", "@acme/core"), "packages/core/src/index.ts");
    // A file it reaches only through an import that its own alias resolves.
    assert_eq!(target("packages/core/src/index.ts", "@acme/leaf"), "packages/leaf/src/index.ts");
    // A tsconfig in another folder names the file.
    assert_eq!(target("packages/kit/src/named.ts", "@acme/core"), "packages/core/src/index.ts");
    // "@acme/more/index" under `"@acme/more*": ["./packages/leaf/src*"]`.
    assert_eq!(target("packages/kit/src/a.ts", "@acme/more/index"), "packages/leaf/src/index.ts");
    // A `tsconfig.app.json` with neither `files` nor `include` that no
    // tsconfig extends is a project of everything in its folder.
    assert_eq!(target("apps/site/src/page.ts", "~/util"), "apps/site/src/util.ts");
    // Still reported: an alias to a file that isn't there; "@acme/more",
    // where the `*` matches nothing and TypeScript leaves the target as
    // written; a file no program with the alias holds (nothing imports it,
    // only an alias of another tsconfig leads to it, only a component
    // imports it, it is JavaScript without `allowJs`, or a referenced
    // project names it); an alias that two programs holding the file take
    // to different files; and a file under a tsconfig without `files` and
    // `include` that others extend, which is their options and no project.
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    let expected = [
        s("packages/kit/side/index.ts", "@acme/core"),
        s("packages/kit/src/a.ts", "@acme/gone"),
        s("packages/kit/src/a.ts", "@acme/more"),
        s("packages/kit/src/alone.ts", "@acme/core"),
        s("packages/kit/src/script.js", "@acme/core"),
        s("packages/kit/src/split.ts", "@acme/split"),
        s("packages/kit/src/viaVue.ts", "@acme/core"),
        s("packages/ref/src/index.ts", "@acme/core"),
        s("scripts/build.ts", "@acme/core"),
    ];
    assert_eq!(unresolvable(fixture), expected);
}

/// A `paths` target that goes through `node_modules/<package>` (an alias to
/// a vendored copy in another workspace package) resolves before an install
/// through the link the install makes there, and only there.
#[test]
fn paths_targets_follow_a_workspace_link_before_an_install() {
    let fixture = "tests/fixtures/tsconfig-paths-workspace-link";
    let (out, _) = detangle(&["graph", fixture, "-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let modules = v["modules"].as_array().unwrap();
    let target = |id: &str, spec: &str| {
        let module = modules.iter().find(|m| m["id"] == id).unwrap();
        let dep = module["dependencies"].as_array().unwrap().iter().find(|d| d["specifier"] == spec).unwrap();
        dep["module"].as_str().unwrap().to_string()
    };
    assert_eq!(target("packages/app/src/main.ts", "vue"), "packages/vendors/vue.d.ts");
    // The same link, named from another package's tsconfig.
    assert_eq!(target("packages/tool/src/tool.ts", "vue"), "packages/vendors/vue.d.ts");
    // A component that `include` takes in with its folder.
    assert_eq!(target("packages/app/src/App.vue", "vue"), "packages/vendors/vue.d.ts");
    // Still reported: a file the tsconfig doesn't name (it excludes the
    // test), where the name may as well be a package from node_modules; a file the package doesn't have; and a
    // package that an install doesn't link into that node_modules (not a
    // dependency there).
    let s = |from: &str, to: &str| (from.to_string(), to.to_string());
    let expected = [
        s("packages/app/src/App.spec.ts", "vue"),
        s("packages/app/src/main.ts", "gone"),
        s("packages/app/src/main.ts", "other"),
    ];
    assert_eq!(unresolvable(fixture), expected);
}

/// TypeScript takes the source of a referenced project's unbuilt output in
/// every file a program with `references` holds: the ones its tsconfig
/// names and the ones those import, whatever tsconfig is nearest to them.
/// `reach` references `mid`, `deep`, `leaf` and `core`; `mid` and `deep`
/// reference nothing. So `mid`'s import of `@x/deep` is the source because
/// `reach` imports `mid`, and `deep`'s import of `@x/leaf` because `mid`'s
/// resolved. A file `reach` doesn't come to, and a package it doesn't
/// reference, stay unresolvable. The same on a fresh clone and once the
/// packages are linked.
#[test]
fn a_program_takes_its_references_to_every_file_it_reaches() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace-exports");
    const FILES: [&str; 5] = ["packages/reach/src/r.ts", "packages/mid/src/index.ts", "packages/mid/src/inner.ts", "packages/mid/src/alone.ts", "packages/deep/src/index.ts"];
    let targets = |dir: &std::path::Path| FILES.map(|f| targets_of(dir, f));
    let want = [
        resolved(&[("@x/mid", "packages/mid/src/index.ts")]),
        // The entries are those of the file's own tsconfig: `mid` is an ES
        // module under `bundler`, and the `import` entry of `by-kind` is no
        // output of `core`'s project.
        resolved(&[("@x/deep", "packages/deep/src/index.ts"), ("@x/core/by-kind", "unresolvable"), ("./inner", "packages/mid/src/inner.ts")]),
        resolved(&[("@x/leaf", "packages/leaf/src/index.ts")]),
        resolved(&[("@x/deep", "unresolvable")]),
        resolved(&[("@x/leaf", "packages/leaf/src/index.ts"), ("@x/typed", "unresolvable")]),
    ];
    assert_eq!(targets(&fixture), want);
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-workspace-reach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        std::fs::create_dir_all(dir.join("node_modules/@x")).unwrap();
        for name in ["core", "typed", "mid", "deep", "leaf"] {
            std::os::unix::fs::symlink(format!("../../packages/{name}"), dir.join("node_modules/@x").join(name)).unwrap();
        }
        let linked = targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(linked, want);
    }
}

/// A package without `exports` is redirected the same way, from what
/// TypeScript reads for it: `types` (or `main`) for the package, the file
/// of that name for a subpath. `reach` references `mainly`, whose `types`
/// is `dist/index.d.ts`; `noref` references nothing. TypeScript 5.9's
/// answers, fresh and linked.
#[test]
fn a_referenced_package_without_exports_resolves_to_its_source() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace-exports");
    const FILES: [&str; 2] = ["packages/reach/src/m.ts", "packages/noref/src/m.ts"];
    let targets = |dir: &std::path::Path| FILES.map(|f| targets_of(dir, f));
    let want = [
        resolved(&[
            ("@x/mainly", "packages/mainly/src/index.ts"),
            ("@x/mainly/dist/one", "packages/mainly/src/one.ts"),
            ("@x/mainly/dist/two.js", "packages/mainly/src/two.ts"),
            ("@x/mainly/dist/part", "packages/mainly/src/part/index.ts"),
            ("@x/mainly/dist/gone", "unresolvable"),
        ]),
        resolved(&[("@x/mainly", "unresolvable"), ("@x/mainly/dist/one", "unresolvable")]),
    ];
    assert_eq!(targets(&fixture), want);
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-workspace-mainly-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        std::fs::create_dir_all(dir.join("node_modules/@x")).unwrap();
        std::os::unix::fs::symlink("../../packages/mainly", dir.join("node_modules/@x/mainly")).unwrap();
        let linked = targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(linked, want);
    }
}

/// A package's import of itself by name is redirected like any other, where
/// a program that references the package's build holds the file: the tests
/// of `selfy` have their own tsconfig, which references the package's. Its
/// `types` entry is a rolled-up declaration nothing is built from, so the
/// `default` entry's declaration stands for `src/index.ts`. An entry with no
/// source behind it stays unresolvable. pnpm links a package only where it
/// is declared, so nothing links `selfy` to itself. TypeScript 5.9's answers.
#[test]
fn a_package_importing_itself_takes_its_referenced_build_to_the_source() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace-self");
    let want = resolved(&[("@x/selfy", "packages/selfy/src/index.ts"), ("@x/selfy/gone", "unresolvable")]);
    assert_eq!(targets_of(&fixture, "packages/selfy/src/test/t.ts"), want);
}

/// A relative import into the output folder of a referenced project is
/// redirected to the source too: `rel` references `mainly`, which builds
/// `src` into `dist`. An ES module names the file in full; a name nothing
/// is built from, and a file of a project that references nothing, stay
/// unresolvable. TypeScript 5.9's answers.
#[test]
fn a_relative_import_into_a_referenced_projects_output_resolves_to_the_source() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace-exports");
    const FILES: [&str; 3] = ["packages/rel/src/c.ts", "packages/rel/src/e.mts", "packages/noref/src/rel.ts"];
    let want = [
        resolved(&[
            ("../../mainly/dist/one.js", "packages/mainly/src/one.ts"),
            ("../../mainly/dist/part", "packages/mainly/src/part/index.ts"),
            ("../../mainly/dist/two", "packages/mainly/src/two.ts"),
            ("../../mainly/dist/gone.js", "unresolvable"),
        ]),
        resolved(&[
            ("../../mainly/dist/one.js", "packages/mainly/src/one.ts"),
            ("../../mainly/dist/two", "unresolvable"),
            ("../../mainly/dist/part/index.js", "packages/mainly/src/part/index.ts"),
        ]),
        resolved(&[("../../mainly/dist/one.js", "unresolvable")]),
    ];
    assert_eq!(FILES.map(|f| targets_of(&fixture, f)), want);
}

/// A workspace package with `exports` resolves through them and nothing
/// else, as it does for Node and the compiler: a subpath it doesn't export
/// and an entry that isn't built are unresolvable, also where a file of that
/// name lies in the package's folder (a stub that re-exports `dist/`, a
/// folder, a deep source file). The one exception is TypeScript's own: an
/// entry that is unbuilt output of a project the importing file's program
/// lists under `references` is the source file it is built from. And as
/// TypeScript does, every entry the conditions match is tried in turn for
/// a file that is there. The same on a fresh clone and once the packages
/// are linked.
#[test]
fn a_workspace_package_with_exports_resolves_only_through_them() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace-exports");
    const FILES: [&str; 8] = [
        "packages/app/src/a.ts",
        "packages/app/src/a.spec.ts",
        "packages/app/test/t.ts",
        "packages/far/src/f.ts",
        "packages/far/src/dynamic.ts",
        "packages/cjs/src/c.ts",
        "packages/noref/src/n.ts",
        "packages/off/src/o.ts",
    ];
    let targets = |dir: &std::path::Path| FILES.map(|f| targets_of(dir, f));
    let want = [
        resolved(&[
            // Output of a referenced project: `outDir` to `rootDir`, a `.js`
            // entry by the declaration file beside it, and `declarationDir`.
            ("@x/core", "packages/core/src/index.ts"),
            ("@x/core/no-react", "packages/core/src/no-react.ts"),
            ("@x/core/plain-js", "packages/core/src/plain-js.ts"),
            ("@x/core/built", "packages/core/built.js"),
            ("@x/typed", "packages/typed/src/index.ts"),
            // Not that project's output, a source it leaves out, a folder
            // and files that `exports` don't name, `outDir` where the
            // declarations go to `declarationDir`.
            ("@x/core/esm", "unresolvable"),
            ("@x/core/left-out", "unresolvable"),
            ("@x/core/folder", "unresolvable"),
            ("@x/core/deep/constants", "unresolvable"),
            ("@x/core/src/index", "unresolvable"),
            ("@x/typed/js", "unresolvable"),
            // Without `exports`: `main`, a file of the package, its index.
            ("plain", "packages/plain/lib/main.js"),
            ("plain/extra", "packages/plain/extra.js"),
            ("unbuilt-main", "packages/unbuilt-main/index.ts"),
        ]),
        // Files the tsconfig with the references doesn't name.
        resolved(&[("@x/core", "unresolvable"), ("@x/core/built", "packages/core/built.js")]),
        resolved(&[("@x/core/no-react", "unresolvable")]),
        // A reference through a solution tsconfig, under `node16`: an
        // `import` in a CommonJS file takes the `require` entry, the
        // declaration beside `dist/by-kind.js`; an `import()` the `import`
        // one, which is no output of that project.
        resolved(&[("@x/core", "packages/core/src/index.ts"), ("@x/core/no-react", "packages/core/src/no-react.ts"), ("@x/core/by-kind", "packages/core/src/by-kind.ts")]),
        resolved(&[("@x/core/by-kind", "unresolvable")]),
        // A program whose module resolution doesn't read `exports` itself.
        resolved(&[("@x/core", "packages/core/src/index.ts"), ("@x/core/no-react", "packages/core/src/no-react.ts")]),
        // No reference: the entries are build output, until one that is
        // there (`types` and `require` aren't, `import` is a source file).
        // Nor is the entry of a condition the import doesn't match.
        resolved(&[
            ("@x/core", "unresolvable"),
            ("@x/core/no-react", "unresolvable"),
            ("@x/core/next-entry", "packages/core/src/next-entry.ts"),
            ("@x/core/aliased", "unresolvable"),
            // `"types": ["./icons/*.d.ts", "./icon.d.ts"]`: the one file for
            // every icon, for a name that has its `.svg`. The compiler takes
            // it for any name; one without the `.svg` stays reported.
            ("@x/core/icons/Add", "packages/core/icon.d.ts"),
            ("@x/core/icons/Gone", "unresolvable"),
        ]),
        // `disableSourceOfProjectReferenceRedirect`.
        resolved(&[("@x/core", "unresolvable")]),
    ];
    assert_eq!(targets(&fixture), want);
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("detangle-workspace-exports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&fixture, &dir);
        std::fs::create_dir_all(dir.join("node_modules/@x")).unwrap();
        for name in ["core", "typed"] {
            std::os::unix::fs::symlink(format!("../../packages/{name}"), dir.join("node_modules/@x").join(name)).unwrap();
        }
        for name in ["plain", "unbuilt-main"] {
            std::os::unix::fs::symlink(format!("../packages/{name}"), dir.join("node_modules").join(name)).unwrap();
        }
        let linked = targets(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(linked, want);
    }
    // The note names what a build would make: `dist/`. Not the files that
    // `exports` don't name, not `src/index.js`, the entry of another
    // condition, whose source is there, and not the `.svg` of an icon the
    // package doesn't have.
    let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["check", "-f", "json"]).current_dir(&fixture).output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    let note = "note: 21 imports point at build output that isn't there (packages/core/dist/, packages/mainly/dist/, packages/deep/dist/, packages/typed/dist/, packages/typed/types/): build the project and run again\n";
    assert!(err.contains(note), "{err}");
}

/// Two files of one directory with the same import, one that TypeScript
/// reads and one that only Node does: each has the answer of its reader,
/// whichever of them a run comes to first.
#[test]
fn files_of_one_directory_resolve_an_import_each_for_itself() {
    let imports = "import 'list/x';\nimport 'sync';\n";
    let dir = affected_project(
        "one-directory",
        &[
            ("package.json", r#"{ "name": "o", "dependencies": { "list": "1.0.0", "sync": "1.0.0" } }"#),
            ("node_modules/list/package.json", r#"{ "name": "list", "version": "1.0.0", "exports": { "./*": ["./gone/*.js", "./there/*.js"] } }"#),
            ("node_modules/list/there/x.js", ""),
            ("node_modules/sync/package.json", r#"{ "name": "sync", "version": "1.0.0", "exports": { ".": { "module-sync": "./index.js" } } }"#),
            ("node_modules/sync/index.js", ""),
            ("src/a.ts", imports),
            ("src/b.js", imports),
        ],
    );
    let found = [targets_of(&dir, "src/a.ts"), targets_of(&dir, "src/b.js")];
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(found, [resolved(&[("list/x", "list"), ("sync", "unresolvable")]), resolved(&[("list/x", "unresolvable"), ("sync", "sync")])]);
}

/// A directory's name can hold what a glob reads as more than itself
/// (`[id]`, `{a}`, on Unix `*`). The `files`, `include`, `exclude`
/// and `references` of a tsconfig below one name the same files as
/// anywhere else.
#[test]
fn a_tsconfig_below_a_directory_with_glob_characters_names_its_files() {
    let mut names = vec!["[id]", "{a,b}", "x[1]{y}"];
    if cfg!(unix) {
        names.extend(["st*r", "[*]"]);
    }
    let import = "import \"virtual:x\";\n";
    let declare = "declare module \"virtual:x\";\n";
    for name in names {
        let at = |path: &str| format!("{name}/{path}");
        let files = [
            // `files` alone names both.
            (at("files/tsconfig.json"), r#"{ "files": ["main.ts", "../types/files.d.ts"] }"#),
            (at("files/main.ts"), import),
            (at("types/files.d.ts"), declare),
            // `references` leads to the project that has them, with an alias.
            (at("solution/tsconfig.json"), r#"{ "files": [], "references": [{ "path": "../config" }] }"#),
            (at("config/tsconfig.json"), r#"{ "compilerOptions": { "paths": { "~/*": ["../solution/lib/*"] } }, "include": ["../solution/src"] }"#),
            (at("solution/src/main.ts"), "import \"virtual:x\";\nimport \"~/util\";\n"),
            (at("solution/src/env.d.ts"), declare),
            (at("solution/lib/util.ts"), "export {};\n"),
            // `include` and `exclude`.
            (at("include/tsconfig.json"), r#"{ "include": ["src"], "exclude": ["src/gen"] }"#),
            (at("include/src/main.ts"), import),
            (at("include/src/gen/main.ts"), import),
            (at("include/src/env.d.ts"), declare),
        ];
        let files: Vec<(&str, &str)> = files.iter().map(|(path, text)| (path.as_str(), *text)).collect();
        let dir = affected_project("glob-names", &files);
        let to = |file: &str, declared: &str| (file.to_string(), targets_of(&dir, &at(file)), vec![("virtual:x".to_string(), if declared == "unresolvable" { declared.to_string() } else { at(declared) })]);
        let mut found = vec![
            to("files/main.ts", "types/files.d.ts"),
            to("include/src/main.ts", "include/src/env.d.ts"),
            to("include/src/gen/main.ts", "unresolvable"),
        ];
        let (file, targets, mut want) = to("solution/src/main.ts", "solution/src/env.d.ts");
        want.push(("~/util".to_string(), at("solution/lib/util.ts")));
        found.push((file, targets, want));
        std::fs::remove_dir_all(&dir).unwrap();
        let wrong: Vec<_> = found.iter().filter(|(_, targets, want)| targets != want).collect();
        assert!(wrong.is_empty(), "{name}: {wrong:#?}");
    }
}

/// A version of `catalog:` in a package.json is one from the registry, kept
/// in the workspace's catalog: an ES module under `nodenext` takes such a
/// package for the package, not for a folder of its name under `baseUrl`.
#[test]
fn a_catalog_version_is_one_from_the_registry() {
    let dir = std::env::temp_dir().join(format!("detangle-catalog-{}", std::process::id()));
    for version in ["^7.0.0", "catalog:", "catalog:build"] {
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tsconfig-declared-package"), &dir);
        let package = std::fs::read_to_string(dir.join("package.json")).unwrap();
        std::fs::write(dir.join("package.json"), package.replace("^7.0.0", version)).unwrap();
        let found = (targets_of(&dir, "src/main.ts"), targets_of(&dir, "vite/tests/a.spec.ts").remove(0));
        let missing = ("vite".to_string(), "unresolvable".to_string());
        assert_eq!(found, (vec![missing.clone(), ("vite/index.js".to_string(), "vite/index.ts".to_string())], missing), "{version}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Where a `paths` pattern matches an import and none of its targets is
/// there, TypeScript goes on to `node_modules`, not to `baseUrl`. So do the
/// other tsconfigs that name the file, and the programs that hold it.
#[test]
fn base_url_does_not_stand_in_for_a_paths_pattern_that_matched() {
    let options = r#""compilerOptions": { "baseUrl": "../app", "paths": { "@app/*": ["gone/*"] } }"#;
    let dir = affected_project(
        "paths-then-base-url",
        &[
            ("app/tsconfig.json", r#"{ "include": ["src"] }"#),
            ("app/tsconfig.web.json", &format!(r#"{{ {options}, "include": ["src/a.ts"] }}"#)),
            ("app/src/a.ts", "import \"@app/x\";\nimport \"lib/y\";\n"),
            ("app/@app/x.ts", "export {};\n"),
            ("app/lib/y.ts", "export {};\n"),
            // Elsewhere: this program holds b.ts because its file imports it.
            ("app/src/b.ts", "import \"@app/x\";\nimport \"lib/y\";\n"),
            ("checks/tsconfig.json", &format!(r#"{{ {options}, "include": ["*.ts"] }}"#)),
            ("checks/b.test.ts", "import \"../app/src/b\";\n"),
        ],
    );
    let found = [targets_of(&dir, "app/src/a.ts"), targets_of(&dir, "app/src/b.ts")];
    std::fs::remove_dir_all(&dir).unwrap();
    let want = resolved(&[("@app/x", "unresolvable"), ("lib/y", "app/lib/y.ts")]);
    assert_eq!(found, [want.clone(), want]);
}

/// A tsconfig that others extend, that isn't named `tsconfig.json` and has
/// no `files`, `include` or `references`, is their options and no program:
/// what it would name below it is in no program for that. One that a
/// tsconfig lists under `references` is built, and is one.
#[test]
fn a_tsconfig_only_there_to_be_extended_is_no_program() {
    let lib = r#"{ "name": "lib", "exports": { ".": { "source": "./src/index.ts", "default": "./dist/index.js" } } }"#;
    let own = r#"{ "name": "own", "type": "module", "exports": "./dist/index.js" }"#;
    let dir = affected_project(
        "base-only",
        &[
            ("package.json", r#"{ "name": "b", "workspaces": ["packages/*"] }"#),
            // Declarations.
            ("tsconfig.base.json", r#"{ "compilerOptions": { "strict": true } }"#),
            ("app/tsconfig.json", r#"{ "extends": "../tsconfig.base.json", "include": ["src"] }"#),
            ("app/src/a.ts", "import \"virtual:app\";\nimport \"virtual:misc\";\n"),
            ("app/src/env.d.ts", "declare module \"virtual:app\";\n"),
            ("misc/env.d.ts", "declare module \"virtual:misc\";\n"),
            ("scripts/run.ts", "import \"virtual:app\";\nimport \"virtual:misc\";\n"),
            // `customConditions`.
            ("packages/lib/package.json", lib),
            ("packages/lib/src/index.ts", "export {};\n"),
            ("tools/tsconfig.base.json", r#"{ "compilerOptions": { "customConditions": ["source"] } }"#),
            ("tools/one/tsconfig.json", r#"{ "extends": "../tsconfig.base.json", "include": ["*.ts"] }"#),
            ("tools/one/main.ts", "import \"../../shared/one\";\n"),
            ("tools/two/main.ts", "import \"../../shared/two\";\n"),
            ("shared/one.ts", "import \"lib\";\n"),
            ("shared/two.ts", "import \"lib\";\n"),
            // A package's own output.
            ("packages/own/package.json", own),
            ("packages/own/tsconfig.base.json", r#"{ "compilerOptions": { "module": "nodenext", "rootDir": "src", "outDir": "dist" } }"#),
            ("packages/own/tsconfig.json", r#"{ "extends": "./tsconfig.base.json", "include": ["src"] }"#),
            ("packages/own/src/index.ts", "export {};\n"),
            ("packages/own/src/use.ts", "import \"own\";\n"),
            ("packages/own/bench/use.ts", "import \"own\";\n"),
            // Extended and referenced.
            ("built/tsconfig.json", r#"{ "files": [], "references": [{ "path": "./tsconfig.lib.json" }] }"#),
            ("built/tsconfig.lib.json", r#"{ "compilerOptions": { "composite": true } }"#),
            ("built/tsconfig.prod.json", r#"{ "extends": "./tsconfig.lib.json", "include": ["prod"] }"#),
            ("built/a.ts", "import \"virtual:built\";\n"),
            ("built/env.d.ts", "declare module \"virtual:built\";\n"),
        ],
    );
    let files = ["app/src/a.ts", "scripts/run.ts", "shared/one.ts", "shared/two.ts", "packages/own/src/use.ts", "packages/own/bench/use.ts", "built/a.ts"];
    let found = files.map(|file| (file, targets_of(&dir, file)));
    std::fs::remove_dir_all(&dir).unwrap();
    let want = [
        resolved(&[("virtual:app", "app/src/env.d.ts"), ("virtual:misc", "unresolvable")]),
        resolved(&[("virtual:app", "unresolvable"), ("virtual:misc", "unresolvable")]),
        resolved(&[("lib", "packages/lib/src/index.ts")]),
        resolved(&[("lib", "unresolvable")]),
        resolved(&[("own", "packages/own/src/index.ts")]),
        resolved(&[("own", "unresolvable")]),
        resolved(&[("virtual:built", "built/env.d.ts")]),
    ];
    let wrong: Vec<_> = found.iter().zip(&want).filter(|((_, targets), want)| targets != *want).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A declaration file named by its own name is what the import wants,
/// whether or not the asset it is beside is there.
#[test]
fn a_declaration_beside_a_missing_asset_can_be_named_itself() {
    let dir = affected_project(
        "declaration-by-name",
        &[
            ("package.json", r#"{ "name": "d", "workspaces": ["packages/*"] }"#),
            ("packages/ui/package.json", r#"{ "name": "ui" }"#),
            ("packages/ui/icon.svg.d.ts", "export {};\n"),
            ("src/logo.svg.d.ts", "export {};\n"),
            ("src/style.css.d.ts", "export {};\n"),
            ("src/a.ts", "import type L from \"./logo.svg.d.ts\";\n/// <reference path=\"style.css.d.ts\" />\nimport type I from \"ui/icon.svg.d.ts\";\n"),
            // The assets themselves aren't there.
            ("src/b.ts", "import \"./logo.svg\";\nimport \"./style.css\";\nimport \"ui/icon.svg\";\n"),
        ],
    );
    let mut found = [targets_of(&dir, "src/a.ts"), targets_of(&dir, "src/b.ts")];
    std::fs::remove_dir_all(&dir).unwrap();
    found[0].sort();
    assert_eq!(
        found,
        [
            resolved(&[("./logo.svg.d.ts", "src/logo.svg.d.ts"), ("./style.css.d.ts", "src/style.css.d.ts"), ("ui/icon.svg.d.ts", "packages/ui/icon.svg.d.ts")]),
            resolved(&[("./logo.svg", "unresolvable"), ("./style.css", "unresolvable"), ("ui/icon.svg", "unresolvable")]),
        ]
    );
}

/// Two programs with the same `paths` and `baseUrl`, one with Node's module
/// resolution and one without: an ES module takes a `baseUrl` name in full
/// only in the first, whichever of the two comes first. In a file that both
/// hold the two disagree, and the declared package is still what is missing.
#[test]
fn programs_with_the_same_paths_keep_their_own_module_resolution() {
    let node = r#"{ "extends": "../options.json", "compilerOptions": { "module": "nodenext" }, "files": ["../pkg/node.ts", "../pkg/both.ts"] }"#;
    let bundler = r#"{ "extends": "../options.json", "compilerOptions": { "module": "esnext", "moduleResolution": "bundler" }, "files": ["../pkg/bundler.ts", "../pkg/both.ts"] }"#;
    for [first, second] in [[node, bundler], [bundler, node]] {
        let dir = affected_project(
            "same-paths",
            &[
                ("options.json", r#"{ "compilerOptions": { "baseUrl": "." } }"#),
                ("vite/index.ts", "export {};\n"),
                ("a/tsconfig.json", first),
                ("b/tsconfig.json", second),
                ("pkg/package.json", r#"{ "name": "pkg", "type": "module", "dependencies": { "vite": "^7.0.0" } }"#),
                ("pkg/node.ts", "import \"vite\";\n"),
                ("pkg/bundler.ts", "import \"vite\";\n"),
                ("pkg/both.ts", "import \"vite\";\n"),
            ],
        );
        let found = ["pkg/node.ts", "pkg/bundler.ts", "pkg/both.ts"].map(|file| targets_of(&dir, file));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, [resolved(&[("vite", "unresolvable")]), resolved(&[("vite", "vite/index.ts")]), resolved(&[("vite", "unresolvable")])], "{first}");
    }
}

/// A declared package can be installed elsewhere than in `node_modules`:
/// where Yarn's Plug'n'Play manifest has it, or in one of webpack's
/// `resolve.modules`. A `declare module` for a file of it then answers as
/// for any installed package. A declared package that isn't there either
/// is still what the import lacks.
#[test]
fn a_package_installed_outside_node_modules_is_installed() {
    let files = [
        ("package.json", r#"{ "name": "root", "dependencies": { "typed": "1.0.0", "closed": "1.0.0", "gone": "1.0.0", "unlisted": "1.0.0" } }"#),
        ("tsconfig.json", "{}"),
        ("src/shims.d.ts", "declare module \"typed/untyped\";\n"),
        ("src/shims2.d.ts", "declare module \"closed/untyped\";\n"),
        ("src/shims3.d.ts", "declare module \"gone/untyped\";\ndeclare module \"unlisted/untyped\";\n"),
        ("src/a.ts", "import \"typed/untyped\";\nimport \"closed/untyped\";\nimport \"gone/untyped\";\nimport \"unlisted/untyped\";\n"),
        ("store/typed/package.json", r#"{ "name": "typed", "version": "1.0.0" }"#),
        // `exports` keep its package.json to itself.
        ("store/closed/package.json", r#"{ "name": "closed", "version": "1.0.0", "exports": { "./other": "./other.js" } }"#),
        // A directory that is no package.
        ("store/unlisted/README", ""),
    ];
    let package = |name: &str| format!(r#"["{name}", [["npm:1.0.0", {{ "packageLocation": "./store/{name}/", "packageDependencies": [["{name}", "npm:1.0.0"]], "linkType": "HARD" }}]]]"#);
    let root = r#"[["workspace:.", { "packageLocation": "./", "packageDependencies": [["root", "workspace:."], ["typed", "npm:1.0.0"], ["closed", "npm:1.0.0"], ["gone", "npm:1.0.0"]], "linkType": "SOFT" }]]"#;
    let state = format!(
        r#"{{ "__info": [], "dependencyTreeRoots": [{{ "name": "root", "reference": "workspace:." }}], "enableTopLevelFallback": true, "ignorePatternData": null, "fallbackExclusionList": [], "fallbackPool": [], "packageRegistryData": [[null, [[null, {}]]], ["root", {root}], {}, {}, {}] }}"#,
        r#"{ "packageLocation": "./", "packageDependencies": [["typed", "npm:1.0.0"], ["closed", "npm:1.0.0"], ["gone", "npm:1.0.0"]], "linkType": "SOFT" }"#,
        package("typed"),
        package("closed"),
        package("gone"),
    );
    let pnp = format!("const RAW_RUNTIME_STATE =\n'{state}';\n");
    let elsewhere: [&[(&str, &str)]; 2] = [
        &[(".pnp.cjs", &pnp)],
        &[("webpack.config.js", "module.exports = { resolve: { modules: ['store', 'node_modules'] } };\n"), ("detangle.toml", "[options]\nwebpack_config = \"webpack.config.js\"\n")],
    ];
    for more in elsewhere {
        let dir = affected_project("installed-elsewhere", &[&files, more].concat());
        let found = targets_of(&dir, "src/a.ts");
        // From another directory too: the manifest is the project's.
        let modules = |cwd: &std::path::Path| {
            let out = Command::new(env!("CARGO_BIN_EXE_detangle")).args(["graph", "-f", "json", "--externals"]).arg(&dir).current_dir(cwd).output().unwrap();
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["modules"].take()
        };
        assert_eq!(modules(&std::env::temp_dir()), modules(&dir), "{}", more[0].0);
        std::fs::remove_dir_all(&dir).unwrap();
        let want = [("typed/untyped", "src/shims.d.ts"), ("closed/untyped", "src/shims2.d.ts"), ("gone/untyped", "unresolvable"), ("unlisted/untyped", "unresolvable")];
        assert_eq!(found, resolved(&want), "{}", more[0].0);
    }
}

/// A project in a temporary directory, for `fix` to rewrite.
fn fix_project(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("detangle-fix-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"name":"fix-fixture","private":true}"#).unwrap();
    for (path, contents) in files {
        std::fs::write(dir.join(path), contents).unwrap();
    }
    dir
}

fn fix_run(dir: &std::path::Path, args: &[&str]) -> (serde_json::Value, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .arg("fix").args(args).args(["-f", "json"]).current_dir(dir).env("NO_COLOR", "1")
        .env_remove("NODE_ENV").env_remove("BABEL_ENV").output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let json = serde_json::from_str(&stdout).unwrap_or(serde_json::Value::Null);
    (json, String::from_utf8(out.stderr).unwrap(), out.status.code().unwrap())
}

const TYPE_CYCLE: &[(&str, &str)] = &[
    ("src/a.ts", "import { B } from './b';\nexport interface A { b: B }\nexport const a = 1;\n"),
    ("src/b.ts", "import { a } from './a';\nexport interface B { n: number }\nexport const b = a + 1;\n"),
];

#[test]
fn fix_marks_an_import_type_only_and_removes_the_cycle() {
    let dir = fix_project("type-only", TYPE_CYCLE);
    let (r, err, code) = fix_run(&dir, &["--typecheck", "node -e 0", "--test", "node -e 0"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["before"]["cycle_groups"], 1);
    assert_eq!(r["after"]["cycle_groups"], 0);
    assert_eq!(r["cycle_groups_removed"], 1);
    assert_eq!(r["changes"][0]["status"], "kept");
    assert_eq!(r["checks"][0]["runs"], 2, "once before any change, once after");
    let a = std::fs::read_to_string(dir.join("src/a.ts")).unwrap();
    assert_eq!(a, "import type { B } from './b';\nexport interface A { b: B }\nexport const a = 1;\n");
    // The value import is what it was.
    assert!(std::fs::read_to_string(dir.join("src/b.ts")).unwrap().starts_with("import { a } from './a';"));
    let (out, code) = detangle(&["check", dir.to_str().unwrap(), "--strict"]);
    assert!(!out.contains("no-circular"), "{out}");
    let _ = code;
}

#[test]
fn fix_undoes_a_change_the_projects_checks_reject() {
    let dir = fix_project("rejected", TYPE_CYCLE);
    // A "test suite" that fails once a.ts has a type-only import.
    std::fs::write(
        dir.join("check.js"),
        "process.exit(require('fs').readFileSync('src/a.ts', 'utf8').includes('import type') ? 1 : 0)",
    ).unwrap();
    let (r, err, code) = fix_run(&dir, &["--only", "type-only", "--no-typecheck", "--test", "node check.js"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 1);
    assert_eq!(r["changes"][0]["status"], "rejected");
    assert!(r["changes"][0]["reason"].as_str().unwrap().starts_with("test failed"));
    assert_eq!(std::fs::read_to_string(dir.join("src/a.ts")).unwrap(), TYPE_CYCLE[0].1);
}

/// Every file and directory under `dir` with what tells a write: contents
/// and modification time.
fn fix_snapshot(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Option<Vec<u8>>, std::time::SystemTime)> {
    let mut found = vec![];
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            // Asked of the file, not of the directory's entry for it: on
            // Windows the entry's times lag behind the file's.
            let m = std::fs::metadata(e.path()).unwrap();
            if m.is_dir() {
                todo.push(e.path());
            }
            found.push((e.path(), m.is_file().then(|| std::fs::read(e.path()).unwrap()), m.modified().unwrap()));
        }
    }
    found.sort();
    found
}

/// A dry run plans in a copy: it reports the type-only change and the move,
/// and the project is byte for byte and timestamp for timestamp what it
/// was, even with every file read-only.
#[test]
fn fix_dry_run_writes_nothing_and_shows_the_diff() {
    let dir = fix_tree(
        "dry-run",
        &[
            ("src/a.ts", TYPE_CYCLE[0].1),
            ("src/b.ts", TYPE_CYCLE[1].1),
            ("lib/a.ts", MOVE_A),
            ("lib/b.ts", "import { a } from './a';\nimport { pad } from 'pad';\n\nexport const LIMIT = 3;\nexport type Opts = { n: number };\nexport function helper() {\n  return LIMIT;\n}\nexport const b = () => a({ n: pad });\n"),
            ("node_modules/pad/package.json", r#"{"name":"pad","version":"1.0.0","main":"index.js"}"#),
            ("node_modules/pad/index.js", "exports.pad = 1;\n"),
            (".gitignore", "node_modules\n"),
        ],
    );
    let cache = std::env::temp_dir().join(format!("detangle-fix-dry-run-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    #[cfg(unix)]
    let lock_down = |on: bool| {
        use std::os::unix::fs::PermissionsExt;
        for (p, contents, _) in fix_snapshot(&dir) {
            let mode = match (on, contents.is_some()) {
                (true, true) => 0o444,
                (true, false) => 0o555,
                (false, true) => 0o644,
                (false, false) => 0o755,
            };
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    #[cfg(unix)]
    lock_down(true);
    let before = fix_snapshot(&dir);
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        // A parse cache asked for in the project is the copy's to write.
        .args(["fix", "--dry-run", "-f", "json", "--cache", ".cache"]).current_dir(&dir).env("NO_COLOR", "1")
        .env("XDG_CACHE_HOME", &cache).env("LOCALAPPDATA", &cache)
        .env_remove("NODE_ENV").env_remove("BABEL_ENV").output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{err}");
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let after = fix_snapshot(&dir);
    let changed: Vec<_> = before.iter().filter(|e| !after.contains(e)).chain(after.iter().filter(|e| !before.contains(e))).map(|e| (&e.0, e.2)).collect();
    assert!(changed.is_empty(), "the dry run changed the project: {changed:?}");
    #[cfg(unix)]
    lock_down(false);
    let changes = r["changes"].as_array().unwrap();
    assert!(changes.iter().all(|c| c["status"] == "proposed"), "{r}");
    let kinds: Vec<&str> = changes.iter().map(|c| c["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"type-only") && kinds.contains(&"move"), "{r}");
    assert_eq!((r["before"]["cycle_groups"].as_u64(), r["after"]["cycle_groups"].as_u64()), (Some(2), Some(0)), "{r}");
    let diff = r["diff"].as_str().unwrap();
    assert!(diff.contains("+import type { B } from './b';"), "{diff}");
    assert!(diff.contains("+++ b/lib/a.ts") && diff.contains("+export const LIMIT = 3;"), "{diff}");
    // The report is about the project, not about the copy, and the copy is gone.
    assert_eq!(std::path::Path::new(r["root"].as_str().unwrap()), dunce::canonicalize(&dir).unwrap());
    let left: Vec<_> = std::fs::read_dir(cache.join("detangle")).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n.to_string_lossy().starts_with("dry-run-")).collect();
    assert!(left.is_empty(), "{left:?}");
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn fix_refuses_to_run_without_checks_or_on_a_failing_baseline() {
    let dir = fix_project("no-checks", TYPE_CYCLE);
    let (_, err, code) = fix_run(&dir, &[]);
    assert_ne!(code, 0);
    assert!(err.contains("no typecheck command found"), "{err}");
    let (_, err, code) = fix_run(&dir, &["--no-typecheck", "--test", "node -e \"process.exit(1)\""]);
    assert_ne!(code, 0);
    assert!(err.contains("fails before any change"), "{err}");
    assert_eq!(std::fs::read_to_string(dir.join("src/a.ts")).unwrap(), TYPE_CYCLE[0].1);
}

/// Like `fix_project`, with files in any directory.
/// A parse cache the configuration keeps in the project, by an absolute
/// path, is written in the dry run's copy and not in the project.
#[test]
fn fix_dry_run_keeps_a_configured_cache_out_of_the_project() {
    // Named by another spelling of the project's path than the canonical
    // one: through a link, or as the temporary directory spells it.
    let spelled = fix_tree("dry-run-configured-cache", TYPE_CYCLE);
    let dir = dunce::canonicalize(&spelled).unwrap();
    #[cfg(unix)]
    let spelled = {
        let link = std::env::temp_dir().join(format!("detangle-fix-link-to-configured-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        link
    };
    let cache = std::env::temp_dir().join(format!("detangle-fix-cache-for-configured-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    std::fs::write(dir.join("detangle.toml"), format!("[options]\ncache = '{}'\n", spelled.join("parse").display())).unwrap();
    let before = fix_snapshot(&dir);
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(["fix", "--dry-run", "-f", "json"]).current_dir(&dir).env("NO_COLOR", "1")
        .env("XDG_CACHE_HOME", &cache).env("LOCALAPPDATA", &cache)
        .env_remove("NODE_ENV").env_remove("BABEL_ENV").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["changes"][0]["status"], "proposed");
    assert!(!dir.join("parse").exists(), "the cache was written in the project");
    assert!(before == fix_snapshot(&dir), "the dry run changed the project");
    let _ = std::fs::remove_dir_all(&cache);
    #[cfg(unix)]
    let _ = std::fs::remove_file(&spelled);
}

fn fix_tree(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = fix_project(name, &[]);
    for (path, contents) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }
    dir
}

fn read(dir: &std::path::Path, path: &str) -> String {
    std::fs::read_to_string(dir.join(path)).unwrap()
}

const NO_CHECKS: &[&str] = &["--no-typecheck", "--no-test"];

#[test]
fn fix_imports_past_an_index_file() {
    let dir = fix_tree("barrel", &[
        ("src/index.ts", "export * from './a';\nexport { b as bee, default as Cee } from './b';\nexport * as deep from './deep/index';\n"),
        ("src/a.ts", "import { bee, Cee, deep } from './index';\nexport const a = () => [bee, Cee, deep];\n"),
        ("src/b.ts", "export const b = 1;\nexport default class C {}\n"),
        ("src/deep/index.ts", "export const d = 1;\n"),
    ]);
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["before"]["cycle_groups"], 1);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(r["changes"][0]["kind"], "direct-import");
    assert_eq!(
        read(&dir, "src/a.ts"),
        "import Cee, { b as bee } from './b';\nimport * as deep from './deep/index';\nexport const a = () => [bee, Cee, deep];\n"
    );
}

#[test]
fn fix_takes_an_index_file_out_of_a_cycle_all_importers_at_once() {
    // a and b reach each other through the index file; neither going direct
    // alone removes an import from the cycle, both together leave a → b.
    let dir = fix_tree("barrel-group", &[
        ("src/index.ts", "export * from './a';\nexport * from './b';\nexport * from './c';\n"),
        ("src/a.ts", "import {b} from './index';\nexport const a = () => b;\n"),
        ("src/b.ts", "import {c} from './index';\nexport const b = () => c;\n"),
        ("src/c.ts", "import type { T } from './index';\nimport {a} from './index';\nexport const c = (): T => a;\nexport type U = 1;\n"),
        ("src/t.ts", "export type T = unknown;\n"),
    ]);
    std::fs::write(dir.join("src/index.ts"), read(&dir, "src/index.ts") + "export * from './t';\n").unwrap();
    let (r, err, code) = fix_run(&dir, &["--no-typecheck", "--no-test", "--only", "direct-import"]);
    assert_eq!(code, 0, "{err}");
    // The real cycle a → b → c → a is what is left.
    assert_eq!(r["after"]["modules_in_cycles"], 3, "{r}");
    assert_eq!(read(&dir, "src/a.ts"), "import {b} from './b';\nexport const a = () => b;\n");
    assert_eq!(read(&dir, "src/c.ts"), "import type { T } from './t';\nimport {a} from './a';\nexport const c = (): T => a;\nexport type U = 1;\n");
}

#[test]
fn fix_writes_the_new_import_the_way_the_file_writes_imports() {
    let dir = fix_tree("barrel-style", &[
        ("src/lib/index.ts", "export * from \"./one.js\";\r\nexport { two, type Two } from \"./two.js\";\r\n"),
        ("src/lib/one.ts", "import { helper } from \"../helper.js\";\r\nimport { two, Two, type Two as Deux } from \"./index.js\";\r\nexport const one = (t: Two, d: Deux) => [two, helper, t, d];\r\n"),
        ("src/lib/two.ts", "export const two = 2;\r\nexport type Two = 2;\r\n"),
        ("src/helper.ts", "export const helper = 0;\r\n"),
    ]);
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(
        read(&dir, "src/lib/one.ts"),
        "import { helper } from \"../helper.js\";\r\nimport { two, Two, type Two as Deux } from \"./two.js\";\r\nexport const one = (t: Two, d: Deux) => [two, helper, t, d];\r\n"
    );
}

#[test]
fn fix_adds_names_to_an_import_the_file_already_has() {
    let dir = fix_tree("barrel-merge", &[
        ("src/index.ts", "export * from './a';\nexport * from './b';\nexport * from './types';\n"),
        ("src/a.ts", "import { b1 } from './b';\nimport { b2, T } from './index';\nexport const a = (t: T) => [b1, b2, t];\n"),
        ("src/b.ts", "export const b1 = 1;\nexport const b2 = 2;\nexport default 3;\n"),
        ("src/types.ts", "export type T = 1;\n"),
        // A default import joins a named one, and the other way round.
        ("src/sub/index.ts", "export * from './c';\nexport { default as B, b1 } from '../b';\nexport { default as E, e1 } from './e';\nexport * from './d';\n"),
        ("src/sub/c.ts", "import {b2} from '../b';\nimport E from './e';\nimport {B, b1, e1} from './index';\nexport const c = [B, b1, b2, E, e1];\n"),
        ("src/sub/d.ts", "import {c} from './c';\nexport const d = c;\n"),
        ("src/sub/e.ts", "export const e1 = 1;\nexport default 2;\n"),
    ]);
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    // T is only a type in a.ts: its import says so, and costs nothing at run time.
    assert_eq!(read(&dir, "src/a.ts"), "import { b1, b2 } from './b';\nimport type { T } from './types';\nexport const a = (t: T) => [b1, b2, t];\n");
    assert_eq!(read(&dir, "src/sub/c.ts"), "import B, {b2, b1} from '../b';\nimport E, {e1} from './e';\nexport const c = [B, b1, b2, E, e1];\n");
}

#[test]
fn fix_keeps_a_path_alias_and_re_exports() {
    let dir = fix_tree("barrel-alias", &[
        ("tsconfig.json", r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#),
        ("src/ui/index.ts", "export { Button } from './Button';\nexport { Card } from './Card';\n"),
        ("src/ui/Button.tsx", "import { Card } from '@/ui';\nexport { theme } from '@/theme/colors';\nexport const Button = () => Card;\n"),
        ("src/ui/Card.tsx", "export const Card = 1;\n"),
        ("src/theme/colors.ts", "export const theme = 1;\n"),
        ("src/pub.ts", "export { Card as PublicCard } from './ui';\nimport { Button } from './ui/Button';\nexport const x = Button;\n"),
        ("src/ui/extra.ts", "import { x } from '../pub';\nexport const extra = x;\n"),
    ]);
    std::fs::write(dir.join("src/ui/index.ts"), read(&dir, "src/ui/index.ts") + "export * from './extra';\n").unwrap();
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert!(read(&dir, "src/ui/Button.tsx").starts_with("import { Card } from '@/ui/Card';\n"), "{}", read(&dir, "src/ui/Button.tsx"));
    assert!(read(&dir, "src/pub.ts").starts_with("export { Card as PublicCard } from './ui/Card';\n"), "{}", read(&dir, "src/pub.ts"));
}

#[test]
fn fix_leaves_imports_it_cannot_take_past_an_index_file_safely() {
    let cases: &[(&str, &str, &str)] = &[
        // (name, the index file, the importer)
        ("effect", "import './setup';\nexport * from './b';\n", "import { b } from './index';\nexport const a = b;\n"),
        ("code", "export * from './b';\nconsole.log('loaded');\n", "import { b } from './index';\nexport const a = b;\n"),
        ("namespace", "export * from './b';\n", "import * as all from './index';\nexport const a = all.b;\n"),
        ("bare", "export * from './b';\n", "import './index';\nimport { b } from './index';\nexport const a = b;\n"),
        ("suppressed", "export * from './b';\n", "// @ts-ignore\nimport { b } from './index';\nexport const a = b;\n"),
        ("comment", "export * from './b';\n", "import { /* the one */ b } from './index';\nexport const a = b;\n"),
        ("dynamic", "export * from './b';\n", "import { b } from './index';\nexport const a = () => import('./index').then(() => b);\n"),
        ("own", "export * from './b';\nexport const own = 1;\n", "import { own } from './index';\nexport const a = own;\n"),
    ];
    for (name, index, importer) in cases {
        let dir = fix_tree(&format!("barrel-no-{name}"), &[
            ("src/index.ts", &format!("export * from './a';\n{index}")),
            ("src/a.ts", importer),
            ("src/b.ts", "export const b = 1;\n"),
            ("src/setup.ts", "export {};\n"),
        ]);
        let (r, err, code) = fix_run(&dir, &["--no-typecheck", "--no-test", "--only", "direct-import"]);
        assert_eq!(code, 0, "{name}: {err}");
        assert_eq!(read(&dir, "src/a.ts"), *importer, "{name}: {r}");
    }
}

#[test]
fn fix_never_reaches_into_another_package() {
    let dir = fix_tree("barrel-package", &[
        ("packages/one/package.json", r#"{"name":"one"}"#),
        ("packages/one/src/a.ts", "import { b } from '../../two/src/index';\nexport const a = b;\n"),
        ("packages/two/package.json", r#"{"name":"two"}"#),
        ("packages/two/src/index.ts", "export * from './b';\nexport * from '../../one/src/a';\n"),
        ("packages/two/src/b.ts", "export const b = 1;\n"),
    ]);
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 1, "{r}");
    assert_eq!(read(&dir, "packages/one/src/a.ts"), "import { b } from '../../two/src/index';\nexport const a = b;\n");
}

#[test]
fn fix_marks_a_re_export_of_types_type_only() {
    let dir = fix_tree("type-reexport", &[
        ("src/index.ts", "export { T, type U } from './types';\nexport { value, V } from './mixed';\nexport * from './a';\n"),
        ("src/types.ts", "import { a } from './index';\nexport interface T { n: number }\nexport type U = typeof a;\n"),
        ("src/mixed.ts", "import { a } from './index';\nexport const value = a;\nexport type V = 1;\n"),
        ("src/a.ts", "export const a = 1;\n"),
    ]);
    let (r, err, code) = fix_run(&dir, &["--no-typecheck", "--no-test", "--only", "type-only"]);
    assert_eq!(code, 0, "{err}");
    // types.ts leaves the cycle; mixed.ts passes a value on and stays.
    assert_eq!(r["after"]["modules_in_cycles"], 2, "{r}");
    assert_eq!(
        read(&dir, "src/index.ts"),
        "export type { T, U } from './types';\nexport { value, V } from './mixed';\nexport * from './a';\n"
    );
}

#[test]
fn fix_keeps_a_value_import_for_types_a_decorated_class_names() {
    // With emitDecoratorMetadata the constructor's parameter type is emitted
    // as a value: `import type` would turn the injected class into Object.
    let service = "import { Dep } from './dep';\nimport { Opts } from './dep';\n@Injectable()\nexport class Service {\n  constructor(private dep: Dep) {}\n}\nexport function plain(o: Opts) { return o; }\ndeclare const Injectable: any;\n";
    let dir = fix_tree("decorators", &[
        ("src/service.ts", service),
        ("src/dep.ts", "import { Service } from './service';\nexport class Dep { s?: Service }\nexport interface Opts { s: Service }\nexport const make = () => new Service(new Dep());\n"),
        ("src/other.ts", "import { Dep } from './dep2';\ndeclare const Log: any;\nexport class Plain { run(d: Dep) { return d; } }\nexport class Marked { @Log() m() {} }\n"),
        ("src/dep2.ts", "import { Plain } from './other';\nexport class Dep { p = Plain }\n"),
    ]);
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read(&dir, "src/service.ts"), service, "{r}");
    // A decorator elsewhere in the file doesn't make every annotation a value.
    assert!(read(&dir, "src/other.ts").starts_with("import type { Dep } from './dep2';\n"), "{r}");
}

#[test]
fn fix_takes_a_forbidden_import_past_the_index_file_the_rule_names() {
    // No cycle here: a rule keeps src/client off src/server, and all the
    // client takes from the server's index file lives in src/shared.
    let dir = fix_tree("barrel-rule", &[
        ("detangle.toml", "[[forbidden]]\nname = \"client-not-to-server-entry\"\nseverity = \"error\"\nfrom = { path = '^src/client/' }\nto = { path = '^src/server/' }\n"),
        ("src/server/index.ts", "export * from './db';\nexport { format } from '../shared/format';\n"),
        ("src/server/db.ts", "export const db = 1;\n"),
        ("src/shared/format.ts", "export const format = (s: string) => s;\n"),
        ("src/client/view.ts", "import { format } from '../server';\nexport const view = format('x');\n"),
        ("src/main.ts", "import './client/view';\n"),
    ]);
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["before"]["violations"], 1, "{r}");
    assert_eq!(r["after"]["violations"], 0, "{r}");
    assert_eq!(read(&dir, "src/client/view.ts"), "import { format } from '../shared/format';\nexport const view = format('x');\n");
}

// A workspace package is a symlink in node_modules.
#[cfg(unix)]
#[test]
fn fix_imports_what_an_index_file_takes_from_another_package_by_its_name() {
    let dir = fix_tree("barrel-outside", &[
        ("package.json", r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#),
        ("packages/app/package.json", r#"{"name":"app","dependencies":{"kit":"*","left-pad":"*"}}"#),
        ("packages/app/src/index.ts", "export * from 'kit';\nexport { default as pad } from 'left-pad';\nexport * from './a';\n"),
        ("packages/app/src/a.ts", "import { helper, pad } from './index';\nexport const a = pad(helper);\n"),
        ("packages/kit/package.json", r#"{"name":"kit","main":"src/index.ts"}"#),
        ("packages/kit/src/index.ts", "export * from './helper';\n"),
        ("packages/kit/src/helper.ts", "export const helper = 1;\n"),
        ("node_modules/left-pad/package.json", r#"{"name":"left-pad","main":"index.js"}"#),
        ("node_modules/left-pad/index.js", "module.exports = (s) => s;\n"),
    ]);
    std::fs::create_dir_all(dir.join("node_modules")).unwrap();
    std::os::unix::fs::symlink(dir.join("packages/kit"), dir.join("node_modules/kit")).unwrap();
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    // Never `../../kit/src/helper`: the other package is named the way the index file names it.
    assert_eq!(read(&dir, "packages/app/src/a.ts"), "import { helper } from 'kit';\nimport pad from 'left-pad';\nexport const a = pad(helper);\n");
}

#[test]
fn fix_formats_a_split_import_like_the_statement_it_replaces() {
    // Tabs, no space inside the braces, no comma after the last name.
    let a = "import {zero} from './zero'\nimport {\n\tb,\n\tfirstOfManyFromTheSameModule,\n\tsecondOfManyFromTheSameModule,\n\tthirdOfManyFromTheSameModule\n} from './index'\nexport const a = [zero, b, firstOfManyFromTheSameModule, secondOfManyFromTheSameModule, thirdOfManyFromTheSameModule]\n";
    let dir = fix_tree("barrel-format", &[
        ("src/index.ts", "export * from './a'\nexport * from './b'\nexport * from './many'\n"),
        ("src/a.ts", a),
        ("src/b.ts", "export const b = 1\n"),
        ("src/zero.ts", "export const zero = 0\n"),
        ("src/many.ts", "export const firstOfManyFromTheSameModule = 1\nexport const secondOfManyFromTheSameModule = 2\nexport const thirdOfManyFromTheSameModule = 3\n"),
    ]);
    let (r, err, code) = fix_run(&dir, NO_CHECKS);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(
        read(&dir, "src/a.ts"),
        "import {zero} from './zero'\nimport {b} from './b'\nimport {\n\tfirstOfManyFromTheSameModule,\n\tsecondOfManyFromTheSameModule,\n\tthirdOfManyFromTheSameModule\n} from './many'\nexport const a = [zero, b, firstOfManyFromTheSameModule, secondOfManyFromTheSameModule, thirdOfManyFromTheSameModule]\n"
    );
}

/// Writes the files of a `fix` fixture and runs `fix` without checks.
fn fix_move(name: &str, files: &[(&str, &str)]) -> (std::path::PathBuf, serde_json::Value) {
    let dir = fix_project(name, files);
    let (r, err, code) = fix_run(&dir, &["--no-typecheck", "--no-test"]);
    assert_eq!(code, 0, "{err}");
    (dir, r)
}

fn fix_file(dir: &std::path::Path, path: &str) -> String {
    std::fs::read_to_string(dir.join(path)).unwrap_or_else(|_| format!("<no {path}>"))
}

const MOVE_A: &str = "import { helper, LIMIT, type Opts } from './b';\n\nexport function a(o: Opts) {\n  return helper() + LIMIT;\n}\n";
const MOVE_DEP: &str = "export const dep = () => 1;\nexport const other = () => 2;\n";

#[test]
fn fix_moves_declarations_below_the_cycle_and_leaves_reexports() {
    let b = "import { a } from './a';\nimport { dep, other } from './dep';\n\nexport type Opts = { deep: boolean };\ntype Private = { o: Opts };\n\n/** The limit. */\nexport const LIMIT = 10;\n\nconst secret: Private | number = 2;\n\n// A helper.\nexport function helper(o?: Opts) {\n  return dep() * (secret as number);\n}\n\nexport function b() {\n  return a({ deep: true }) + helper() + other();\n}\n";
    let (dir, r) = fix_move("move-basic", &[("src/a.ts", MOVE_A), ("src/b.ts", b), ("src/dep.ts", MOVE_DEP)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(r["changes"][0]["kind"], "move");
    // The declarations, their comments and the private names they need,
    // with the imports they use; the exported type stays and is imported back.
    assert_eq!(
        fix_file(&dir, "src/bCore.ts"),
        "import { dep } from './dep';\nimport type { Opts } from './b';\n\ntype Private = { o: Opts };\n\n/** The limit. */\nexport const LIMIT = 10;\n\nconst secret: Private | number = 2;\n\n// A helper.\nexport function helper(o?: Opts) {\n  return dep() * (secret as number);\n}\n"
    );
    // The old module imports what it still uses, re-exports what it
    // exported, and drops the import only the moved code needed.
    assert_eq!(
        fix_file(&dir, "src/b.ts"),
        "import { a } from './a';\nimport { other } from './dep';\nimport { helper } from './bCore';\nexport { LIMIT, helper } from './bCore';\n\nexport type Opts = { deep: boolean };\n\nexport function b() {\n  return a({ deep: true }) + helper() + other();\n}\n"
    );
    assert_eq!(
        fix_file(&dir, "src/a.ts"),
        "import type { Opts } from './b';\nimport { helper, LIMIT } from './bCore';\n\nexport function a(o: Opts) {\n  return helper() + LIMIT;\n}\n"
    );
}

#[test]
fn fix_wont_move_code_if_that_repeats_a_violation_between_two_modules() {
    // As above, with a rule src/b* breaks by importing src/dep.ts. Moving
    // `helper` to bCore.ts would leave b.ts importing dep (for `other`) and
    // add bCore.ts importing it: two violations where there was one.
    let b = "import { a } from './a';\nimport { dep, other } from './dep';\n\nexport type Opts = { deep: boolean };\n\nexport const LIMIT = 10;\n\nexport function helper(o?: Opts) {\n  return dep();\n}\n\nexport function b() {\n  return a({ deep: true }) + helper() + other();\n}\n";
    let rule = "[[forbidden]]\nname = \"b-not-to-dep\"\nseverity = \"error\"\nfrom = { path = '^src/b' }\nto = { path = '^src/dep' }\n";
    let (dir, r) = fix_move("move-repeats-violation", &[("detangle.toml", rule), ("src/a.ts", MOVE_A), ("src/b.ts", b), ("src/dep.ts", MOVE_DEP)]);
    assert_eq!(r["before"]["violations"], 1, "{r}");
    assert_eq!(r["after"]["violations"], 1, "{r}");
    if std::path::Path::new(&dir).join("src/bCore.ts").is_file() {
        assert!(!fix_file(&dir, "src/bCore.ts").contains("./dep") || !fix_file(&dir, "src/b.ts").contains("./dep"), "{r}");
    }
}

#[test]
fn fix_leaves_declarations_whose_loading_does_something() {
    let a = "import { x } from './b';\nexport const a = () => x;\n";
    for (name, b) in [
        // Built by a function of the project.
        ("call", "import { a } from './a';\nimport { make } from './dep';\nexport const x = make();\nexport const b = () => a();\n"),
        // Changed by code that runs when the module loads.
        ("touched", "import { a } from './a';\nexport const x = { n: 1 };\nx.n = 2;\nexport const b = () => a();\n"),
        // Reassigned by code that would stay behind.
        ("written", "import { a } from './a';\nexport let x = 1;\nx = 2;\nexport const b = () => a();\n"),
        // Read from a global that code before it sets up.
        ("global", "import { a } from './a';\n(globalThis as any).x ??= 1;\nexport const x = (globalThis as any).x;\nexport const b = () => a();\n"),
        // Exported under another name as well.
        ("renamed", "import { a } from './a';\nconst x = 1;\nexport { x, x as y };\nexport const b = () => a();\n"),
        // A class with a static block.
        ("static", "import { a } from './a';\nexport class x { static { a; } }\nexport const b = () => a();\n"),
    ] {
        let (dir, r) = fix_move(&format!("move-not-{name}"), &[("src/a.ts", a), ("src/b.ts", b), ("src/dep.ts", "export const make = () => 1;\n")]);
        assert_eq!(r["after"]["cycle_groups"], 1, "{name}: {r}");
        assert_eq!(fix_file(&dir, "src/b.ts"), b, "{name}");
        assert!(!dir.join("src/bCore.ts").exists(), "{name}");
    }
}

#[test]
fn fix_follows_what_moved_code_needs_into_the_other_modules_of_the_cycle() {
    // `b` needs `low` of a.ts: both move, each next to its file, and the
    // rest of a.ts (which needs b.ts) is out of the way.
    let a = "import { b } from './b';\nexport const low = () => 1;\nexport const a = () => b();\n";
    let b = "import { a, low } from './a';\nexport const b = () => low();\nexport const top = () => a();\n";
    let (dir, r) = fix_move("move-cross", &[("src/a.ts", a), ("src/b.ts", b)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(fix_file(&dir, "src/aCore.ts"), "export const low = () => 1;\n");
    assert_eq!(fix_file(&dir, "src/bCore.ts"), "import { low } from './aCore';\n\nexport const b = () => low();\n");
    assert_eq!(fix_file(&dir, "src/b.ts"), "import { a } from './a';\nexport { b } from './bCore';\nexport const top = () => a();\n");
    assert_eq!(fix_file(&dir, "src/a.ts"), "import { b } from './bCore';\nexport { low } from './aCore';\nexport const a = () => b();\n");
}

#[test]
fn fix_names_the_new_module_like_its_neighbours_and_keeps_the_import_style() {
    let a = "import { helper } from \"./my-b.js\"\n\nexport const a = () => helper()\n";
    let b = "/* Copyright (c) Someone */\n\n\"use client\"\n\nimport { a } from \"./a.js\"\n\nexport const helper = () => 1\n\nexport const b = () => a() + helper()\n";
    let (dir, r) = fix_move("move-style", &[("src/a.ts", a), ("src/my-b.ts", b)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(fix_file(&dir, "src/my-b-core.ts"), "/* Copyright (c) Someone */\n\n\"use client\"\n\nexport const helper = () => 1\n");
    assert_eq!(fix_file(&dir, "src/a.ts"), "import { helper } from \"./my-b-core.js\"\n\nexport const a = () => helper()\n");
    assert_eq!(
        fix_file(&dir, "src/my-b.ts"),
        "/* Copyright (c) Someone */\n\n\"use client\"\n\nimport { a } from \"./a.js\"\nimport { helper } from \"./my-b-core.js\"\nexport { helper } from \"./my-b-core.js\"\n\nexport const b = () => a() + helper()\n"
    );
}

#[test]
fn fix_adds_to_the_module_it_extracted_before() {
    let a = "import { one } from './b';\nexport const a = () => one();\n";
    let c = "import { two } from './b';\nexport const c = () => two();\n";
    let b = "import { a } from './a';\nimport { c } from './c';\nexport const one = () => 1;\nexport const two = () => 2;\nexport const b = () => a() + c() + one() + two();\n";
    let (dir, r) = fix_move("move-again", &[("src/a.ts", a), ("src/b.ts", b), ("src/c.ts", c)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(fix_file(&dir, "src/bCore.ts"), "export const one = () => 1;\n\nexport const two = () => 2;\n");
    assert!(!dir.join("src/bCore2.ts").exists());
    assert_eq!(
        fix_file(&dir, "src/b.ts"),
        "import { a } from './a';\nimport { c } from './c';\nimport { one, two } from './bCore';\nexport { one, two } from './bCore';\nexport const b = () => a() + c() + one() + two();\n"
    );
}

#[test]
fn fix_moves_plain_javascript_too() {
    let a = "import { K } from './b.js';\nexport const a = () => K;\n";
    let b = "import { a } from './a.js';\nexport const K = { n: [1, 2] };\nexport function b() {\n  return a() + K.n.length;\n}\n";
    let (dir, r) = fix_move("move-js", &[("src/a.js", a), ("src/b.js", b)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(fix_file(&dir, "src/bCore.js"), "export const K = { n: [1, 2] };\n");
    assert_eq!(fix_file(&dir, "src/a.js"), "import { K } from './bCore.js';\nexport const a = () => K;\n");
}

#[test]
fn fix_puts_declarations_that_need_each_other_across_files_in_one_module() {
    let a = "import { pong } from './b';\nexport function ping(n: number): number {\n  return n > 0 ? pong(n - 1) : 0;\n}\nexport const startA = () => ping(3);\n";
    let b = "import { ping, startA } from './a';\nexport function pong(n: number): number {\n  return ping(n);\n}\nexport const startB = () => startA();\n";
    let (dir, r) = fix_move("move-together", &[("src/a.ts", a), ("src/b.ts", b)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(
        fix_file(&dir, "src/bCore.ts"),
        "export function ping(n: number): number {\n  return n > 0 ? pong(n - 1) : 0;\n}\n\nexport function pong(n: number): number {\n  return ping(n);\n}\n"
    );
    assert_eq!(fix_file(&dir, "src/a.ts"), "import { ping } from './bCore';\nexport { ping } from './bCore';\nexport const startA = () => ping(3);\n");
    assert_eq!(fix_file(&dir, "src/b.ts"), "import { startA } from './a';\nexport { pong } from './bCore';\nexport const startB = () => startA();\n");
}

#[test]
fn fix_rewrites_an_aliased_import_in_its_own_style() {
    let a = "import { helper } from '@/lib/b';\nexport const a = () => helper();\n";
    let b = "import { a } from '@/a';\nexport const helper = () => 1;\nexport const b = () => a() + helper();\n";
    let dir = fix_project("move-alias", &[]);
    std::fs::create_dir_all(dir.join("src/lib")).unwrap();
    std::fs::write(dir.join("tsconfig.json"), r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#).unwrap();
    std::fs::write(dir.join("src/a.ts"), a).unwrap();
    std::fs::write(dir.join("src/lib/b.ts"), b).unwrap();
    let (r, err, code) = fix_run(&dir, &["--no-typecheck", "--no-test"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(fix_file(&dir, "src/a.ts"), "import { helper } from '@/lib/bCore';\nexport const a = () => helper();\n");
    assert_eq!(
        fix_file(&dir, "src/lib/b.ts"),
        "import { a } from '@/a';\nimport { helper } from './bCore';\nexport { helper } from './bCore';\nexport const b = () => a() + helper();\n"
    );
}

#[test]
fn fix_moves_what_only_one_module_uses_into_that_module() {
    // `helper` (and the private `K` it needs) serve a.ts alone: they move
    // there, and no new module is made. c.ts imports something else of b.ts.
    let a = "import { dep } from './dep';\nimport { helper } from './b';\n\nexport const a = () => helper() + dep();\n";
    let b = "import { a } from './a';\nimport { other } from './dep';\n\nconst K = 2;\n\n/** Helps a. */\nexport const helper = () => K * other();\n\nexport const b = () => a();\n";
    let c = "import { b } from './b';\nexport const c = () => b();\n";
    let (dir, r) = fix_move("move-into", &[("src/a.ts", a), ("src/b.ts", b), ("src/c.ts", c), ("src/dep.ts", MOVE_DEP)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert!(!dir.join("src/bCore.ts").exists());
    assert_eq!(
        fix_file(&dir, "src/a.ts"),
        "import { dep, other } from './dep';\n\nconst K = 2;\n\n/** Helps a. */\nexport const helper = () => K * other();\n\nexport const a = () => helper() + dep();\n"
    );
    assert_eq!(fix_file(&dir, "src/b.ts"), "import { a } from './a';\n\nexport const b = () => a();\n");
}

#[test]
fn fix_keeps_a_new_module_when_someone_else_uses_the_declaration() {
    // d.ts imports `helper` too (and a barrel may pass it on): b.ts has to
    // keep exporting it.
    let a = "import { helper } from './b';\nexport const a = () => helper();\n";
    let b = "import { a } from './a';\nexport const helper = () => 1;\nexport const b = () => a();\n";
    let d = "import { helper } from './b';\nexport const d = () => helper();\n";
    let (dir, r) = fix_move("move-shared", &[("src/a.ts", a), ("src/b.ts", b), ("src/d.ts", d)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(fix_file(&dir, "src/bCore.ts"), "export const helper = () => 1;\n");
    assert_eq!(fix_file(&dir, "src/b.ts"), "import { a } from './a';\nexport { helper } from './bCore';\nexport const b = () => a();\n");
    assert_eq!(fix_file(&dir, "src/d.ts"), d);
}

#[test]
fn fix_brings_react_along_for_jsx_and_exports_a_value_and_type_of_one_name_once() {
    let a = "import { Label, Kind } from './b';\nexport const a = () => [Label, Kind.A];\n";
    let b = "import React from 'react';\nimport { a } from './a';\nexport const Label = () => <b>x</b>;\nexport const Kind = { A: 1 } as const;\nexport type Kind = (typeof Kind)[keyof typeof Kind];\nexport const B = () => <i>{a()}{Label}{Kind.A}</i>;\n";
    let (dir, r) = fix_move("move-jsx", &[("src/a.tsx", a), ("src/b.tsx", b)]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(
        fix_file(&dir, "src/bCore.tsx"),
        "import React from 'react';\n\nexport const Label = () => <b>x</b>;\n\nexport const Kind = { A: 1 } as const;\n\nexport type Kind = (typeof Kind)[keyof typeof Kind];\n"
    );
    assert_eq!(
        fix_file(&dir, "src/b.tsx"),
        "import React from 'react';\nimport { a } from './a';\nimport { Label, Kind } from './bCore';\nexport { Label, Kind } from './bCore';\nexport const B = () => <i>{a()}{Label}{Kind.A}</i>;\n"
    );
}

#[test]
fn fix_lifts_the_code_that_needs_the_cycle_above_its_module() {
    // `low` can't move (a function of the project builds it), so b.ts keeps
    // importing a.ts. But only `high` makes a.ts import b.ts: it moves to a
    // module of its own above both, and its importers and the barrel follow.
    let a = "import { b } from './b';\nimport { make } from './dep';\n\nexport const low = make();\n\n/** High. */\nexport const high = () => b() + low;\n";
    let b = "import { low } from './a';\nexport const b = () => low;\n";
    let c = "import { high, low } from './a';\nexport const c = () => high() + low;\n";
    let index = "export * from './a';\n";
    let files = [("src/a.ts", a), ("src/b.ts", b), ("src/c.ts", c), ("src/index.ts", index), ("src/dep.ts", "export const make = () => 1;\n")];
    let (dir, r) = fix_move("move-up", &files);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(fix_file(&dir, "src/high.ts"), "import { b } from './b';\nimport { low } from './a';\n\n/** High. */\nexport const high = () => b() + low;\n");
    assert_eq!(fix_file(&dir, "src/a.ts"), "import { make } from './dep';\n\nexport const low = make();\n");
    assert_eq!(fix_file(&dir, "src/c.ts"), "import { low } from './a';\nimport { high } from './high';\nexport const c = () => high() + low;\n");
    assert_eq!(fix_file(&dir, "src/index.ts"), "export * from './a';\nexport * from './high';\n");
    assert_eq!(fix_file(&dir, "src/b.ts"), b);
}

#[test]
fn fix_doesnt_lift_code_whose_importers_it_cant_all_reach() {
    let a = "import { b } from './b';\nimport { make } from './dep';\nexport const low = make();\nexport const high = () => b() + low;\n";
    let b = "import { low } from './a';\nexport const b = () => low;\n";
    // A namespace import may use anything of a.ts.
    let c = "import * as a from './a';\nexport const c = () => a.high();\n";
    let (dir, r) = fix_move("move-up-not", &[("src/a.ts", a), ("src/b.ts", b), ("src/c.ts", c), ("src/dep.ts", "export const make = () => 1;\n")]);
    assert_eq!(r["after"]["cycle_groups"], 1, "{r}");
    assert_eq!(fix_file(&dir, "src/a.ts"), a);
}

#[test]
fn fix_lifts_a_variable_with_the_code_that_assigns_to_it() {
    let a = "import { b } from './b';\nimport { make } from './dep';\nexport const low = make();\nexport let count = 0;\nexport const high = () => {\n  count++;\n  return b() + low;\n};\n";
    let b = "import { low } from './a';\nexport const b = () => low;\n";
    let c = "import { high, count } from './a';\nexport const c = () => high() + count;\n";
    let (dir, r) = fix_move("move-up-let", &[("src/a.ts", a), ("src/b.ts", b), ("src/c.ts", c), ("src/dep.ts", "export const make = () => 1;\n")]);
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert_eq!(
        fix_file(&dir, "src/aExtra.ts"),
        "import { b } from './b';\nimport { low } from './a';\n\nexport let count = 0;\n\nexport const high = () => {\n  count++;\n  return b() + low;\n};\n"
    );
    assert_eq!(fix_file(&dir, "src/a.ts"), "import { make } from './dep';\nexport const low = make();\n");
    assert_eq!(fix_file(&dir, "src/c.ts"), "import { high, count } from './aExtra';\nexport const c = () => high() + count;\n");
}

/// `fix_run` for a run that may be killed: no exit code then.
#[cfg(unix)]
fn fix_raw(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> (serde_json::Value, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .arg("fix").args(args).args(["-f", "json"]).current_dir(dir).env("NO_COLOR", "1")
        .env_remove("NODE_ENV").env_remove("BABEL_ENV").envs(env.iter().copied()).output().unwrap();
    let json = serde_json::from_str(&String::from_utf8(out.stdout).unwrap()).unwrap_or(serde_json::Value::Null);
    (json, String::from_utf8(out.stderr).unwrap(), out.status.code())
}

/// A "test suite" that counts its runs in `count`, kills the `detangle`
/// that started it on run `kill_on`, and fails while `fail_if` holds.
#[cfg(unix)]
// The check counts its runs and, on run `kill_on`, kills the detangle that
// started it: found by name among its ancestors, which `ps` gives bare on
// Linux and as a full path on macOS. Not found, the check fails rather than
// look forever.
fn fix_counting_check(dir: &std::path::Path, kill_on: u32, fail_if: &str) {
    std::fs::write(
        dir.join("check.sh"),
        format!(
            "ps -o pgid= -p $$ | tr -d ' ' > pgid\n\
             n=$(cat count 2>/dev/null || echo 0); n=$((n+1)); echo $n > count\n\
             if [ $n -eq {kill_on} ]; then\n\
               p=$PPID\n\
               while :; do\n\
                 case \"$(ps -o comm= -p $p)\" in detangle|*/detangle) break;; esac\n\
                 p=$(ps -o ppid= -p $p | tr -d ' ')\n\
                 [ \"${{p:-0}}\" -gt 1 ] || exit 3\n\
               done\n\
               kill -9 $p; sleep 5\n\
             fi\n\
             if {fail_if}; then exit 1; fi\n"
        ),
    ).unwrap();
}

#[cfg(unix)]
const CHECKED: &[&str] = &["--no-typecheck", "--test", "sh check.sh"];

#[cfg(unix)]
#[test]
fn fix_continues_an_interrupted_run_where_it_stopped() {
    let dir = fix_project("interrupted", TYPE_CYCLE);
    // Run 1 is the check on the untouched tree; run 2, on the change, is killed.
    fix_counting_check(&dir, 2, "false");
    let (_, _, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, None, "the run was killed");
    assert!(fix_file(&dir, "src/a.ts").contains("import type"), "the unchecked change is still in the tree");
    // Killed while it wrote a file, a run leaves the unfinished one beside
    // it; the next run clears that away, and nothing that only looks like it.
    std::fs::write(dir.join("src/a.ts.4242-0.detangle-tmp"), "import type { B } fr").unwrap();
    std::fs::write(dir.join("src/a.ts.mine.detangle-tmp"), "").unwrap();
    std::fs::write(dir.join("src/c.ts.4242-0.detangle-tmp"), "").unwrap();
    let (r, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!dir.join("src/a.ts.4242-0.detangle-tmp").exists());
    assert!(dir.join("src/a.ts.mine.detangle-tmp").exists() && dir.join("src/c.ts.4242-0.detangle-tmp").exists());
    assert!(err.contains("continuing an interrupted fix: 1 change(s) so far, 0 of them checked"), "{err}");
    assert_eq!(r["before"]["cycle_groups"], 1, "measured on the files as they were before the first run");
    assert_eq!(r["after"]["cycle_groups"], 0);
    assert_eq!(r["changes"][0]["status"], "kept");
    assert!(r["diff"].as_str().unwrap().contains("+import type { B } from './b';"));
    // Killed on run 2; then the untouched tree once more (what the checks
    // read may have changed) and the change.
    assert_eq!(fix_file(&dir, "count").trim(), "4");
    // Nothing is left to continue.
    let (r, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("continuing"), "{err}");
    assert_eq!(r["changes"].as_array().unwrap().len(), 0);
}

#[cfg(unix)]
#[test]
fn fix_killed_takes_its_checks_with_it() {
    let dir = fix_project("orphans", TYPE_CYCLE);
    // The check kills fix and then sleeps for five seconds.
    fix_counting_check(&dir, 2, "false");
    assert_eq!(fix_raw(&dir, CHECKED, &[]).2, None, "the run was killed");
    // The check ran in a process group of its own, which it wrote down;
    // the shell and its `sleep` are both in it.
    let group = fix_file(&dir, "pgid").trim().to_string();
    assert!(!group.is_empty() && group.bytes().all(|b| b.is_ascii_digit()), "{group:?}");
    // Its processes that still run: killed but not yet collected by their
    // new parent, one is still listed, as a zombie.
    let running = || {
        let ps = Command::new("ps").args(["-A", "-o", "pgid=,stat=,pid=,ppid=,command="]).output().unwrap();
        String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|l| {
                let mut f = l.split_whitespace();
                f.next() == Some(group.as_str()) && !f.next().unwrap_or("Z").starts_with('Z')
            })
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let t = std::time::Instant::now();
    loop {
        let left = running();
        if left.is_empty() {
            break;
        }
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "the check is still running:\n{}", left.join("\n"));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn fix_restart_puts_an_interrupted_runs_files_back() {
    let dir = fix_project("restart", TYPE_CYCLE);
    fix_counting_check(&dir, 2, "false");
    assert_eq!(fix_raw(&dir, CHECKED, &[]).2, None);
    // A dry run won't plan on top of a half-finished fix.
    let (_, err, code) = fix_raw(&dir, &["--dry-run"], &[]);
    assert_ne!(code, Some(0));
    assert!(err.contains("was interrupted"), "{err}");
    let (r, err, code) = fix_raw(&dir, &["--dry-run", "--restart"], &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(r["changes"][0]["status"], "proposed");
    assert_eq!(fix_file(&dir, "src/a.ts"), TYPE_CYCLE[0].1);
    let (_, err, code) = fix_raw(&dir, &["--dry-run"], &[]);
    assert_eq!(code, Some(0), "{err}");
}

/// Putting the files back needs no check command: `--restart` does it
/// before it looks for one.
#[cfg(unix)]
#[test]
fn fix_restart_puts_the_files_back_before_it_looks_for_the_checks() {
    let dir = fix_project("restart-no-checks", TYPE_CYCLE);
    fix_counting_check(&dir, 2, "false");
    assert_eq!(fix_raw(&dir, CHECKED, &[]).2, None);
    assert!(fix_file(&dir, "src/a.ts").contains("import type"));
    let (_, err, code) = fix_raw(&dir, &["--restart"], &[]);
    assert_ne!(code, Some(0));
    assert!(err.contains("no typecheck command found"), "{err}");
    assert_eq!(fix_file(&dir, "src/a.ts"), TYPE_CYCLE[0].1);
    // And nothing is left to continue.
    let (r, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("continuing"), "{err}");
    assert_eq!(r["changes"][0]["status"], "kept");
}

/// A continued run judges the changes it had made by the graph as it is
/// now: one that no longer improves it (here the cycle went away by hand,
/// in a file the run hadn't touched) is taken back out.
#[cfg(unix)]
#[test]
fn fix_judges_an_interrupted_runs_changes_again() {
    let dir = fix_project("rejudged", TYPE_CYCLE);
    fix_counting_check(&dir, 2, "false");
    assert_eq!(fix_raw(&dir, CHECKED, &[]).2, None);
    assert!(fix_file(&dir, "src/a.ts").contains("import type"));
    std::fs::write(dir.join("src/b.ts"), "export interface B { n: number }\nexport const b = 2;\n").unwrap();
    let (r, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("continuing an interrupted fix: 0 change(s) so far"), "{err}");
    assert_eq!(r["changes"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["changes"][0]["status"], "rejected");
    assert!(r["changes"][0]["reason"].as_str().unwrap().contains("no longer improves"), "{r}");
    assert_eq!(fix_file(&dir, "src/a.ts"), TYPE_CYCLE[0].1);
    assert_eq!(r["diff"], serde_json::Value::Null);
    let (_, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("continuing"), "{err}");
}

#[cfg(unix)]
#[test]
fn fix_wont_continue_over_an_edit_made_since_it_was_interrupted() {
    let dir = fix_project("edited-since", TYPE_CYCLE);
    fix_counting_check(&dir, 2, "false");
    assert_eq!(fix_raw(&dir, CHECKED, &[]).2, None);
    let mine = "import { B } from './b';\nexport interface A { b: B }\nexport const a = 2;\n";
    std::fs::write(dir.join("src/a.ts"), mine).unwrap();
    let (_, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_ne!(code, Some(0));
    assert!(err.contains("src/a.ts changed since `detangle fix` was interrupted"), "{err}");
    assert_eq!(fix_file(&dir, "src/a.ts"), mine);
    // Run differently, it says how to go on instead of guessing.
    std::fs::write(dir.join("src/a.ts"), TYPE_CYCLE[0].1).unwrap();
    let (_, err, code) = fix_raw(&dir, &["--no-typecheck", "--test", "sh check.sh", "--only", "type-only"], &[]);
    assert_ne!(code, Some(0));
    assert!(err.contains("--restart"), "{err}");
    let (r, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0);
}

#[cfg(unix)]
const THREE_CYCLES: &[(&str, &str)] = &[
    ("one/a.ts", "import { B } from './b';\nexport interface A { b: B }\nexport const a = 1;\n"),
    ("one/b.ts", "import { a } from './a';\nexport interface B { n: number }\nexport const b = a + 1;\n"),
    ("two/a.ts", "import { B } from './b';\nexport interface A { b: B }\nexport const a = 1;\n"),
    ("two/b.ts", "import { a } from './a';\nexport interface B { n: number }\nexport const b = a + 1;\n"),
    ("three/a.ts", "import { B } from './b';\nexport interface A { b: B }\nexport const a = 1;\n"),
    ("three/b.ts", "import { a } from './a';\nexport interface B { n: number }\nexport const b = a + 1;\n"),
];

#[cfg(unix)]
#[test]
fn fix_continues_the_search_for_a_failing_change() {
    let dir = fix_tree("interrupted-search", THREE_CYCLES);
    let args = [CHECKED, &["--only", "type-only"]].concat();
    // The suite rejects the change to two/a.ts. Run 1: untouched tree. Run 2:
    // all three changes, fails. Run 3, the first of the search, is killed.
    fix_counting_check(&dir, 3, "grep -q 'import type' two/a.ts");
    assert_eq!(fix_raw(&dir, &args, &[]).2, None);
    let (r, err, code) = fix_raw(&dir, &args, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("continuing an interrupted fix: 3 change(s) so far"), "{err}");
    assert_eq!(r["before"]["cycle_groups"], 3);
    assert_eq!(r["after"]["cycle_groups"], 1);
    let status = |s: &str| r["changes"].as_array().unwrap().iter().filter(|c| c["status"] == s).count();
    assert_eq!((status("kept"), status("rejected")), (2, 1), "{r}");
    assert_eq!(fix_file(&dir, "two/a.ts"), THREE_CYCLES[2].1);
    // All three changes together weren't checked again: after the three
    // runs before, the untouched tree, at most two runs to find the culprit
    // and one on what is kept.
    let runs: u32 = fix_file(&dir, "count").trim().parse().unwrap();
    assert!(runs <= 7, "{runs} runs");
}

#[cfg(unix)]
#[test]
fn fix_checks_what_it_has_when_planning_takes_long() {
    let dir = fix_tree("checkpoint", THREE_CYCLES);
    fix_counting_check(&dir, 0, "false");
    // With no time allowed between checks, each change is checked as it lands.
    let (r, err, code) = fix_raw(&dir, CHECKED, &[("DETANGLE_FIX_CHECKPOINT_SECS", "0")]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0);
    assert_eq!(fix_file(&dir, "count").trim(), "4", "untouched tree, then once per change");
    // Normally the checks run once on the untouched tree and once on everything.
    let dir = fix_tree("no-checkpoint", THREE_CYCLES);
    fix_counting_check(&dir, 0, "false");
    let (_, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(fix_file(&dir, "count").trim(), "2");
}

#[cfg(unix)]
#[test]
fn fix_continues_a_run_interrupted_more_than_once() {
    let dir = fix_tree("interrupted-twice", THREE_CYCLES);
    let each = [("DETANGLE_FIX_CHECKPOINT_SECS", "0")];
    // Checked one change at a time: killed on the first change, then on the
    // second, which the continued run was the first to touch (its third
    // check: the untouched tree again, the first change, the second).
    fix_counting_check(&dir, 2, "false");
    assert_eq!(fix_raw(&dir, CHECKED, &each).2, None);
    let touched = || THREE_CYCLES.iter().filter(|(p, c)| p.ends_with("a.ts") && &fix_file(&dir, p) != c).count();
    assert_eq!(touched(), 1);
    fix_counting_check(&dir, 5, "false");
    assert_eq!(fix_raw(&dir, CHECKED, &each).2, None);
    assert_eq!(touched(), 2, "killed with a second file changed");
    fix_counting_check(&dir, 0, "false");
    let (r, err, code) = fix_raw(&dir, CHECKED, &each);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("continuing an interrupted fix"), "{err}");
    assert_eq!(r["before"]["cycle_groups"], 3, "every file the earlier runs touched is known as it was");
    assert_eq!(r["after"]["cycle_groups"], 0);
    assert_eq!(r["changes"].as_array().unwrap().iter().filter(|c| c["status"] == "kept").count(), 3);
    assert_eq!(r["diff"].as_str().unwrap().matches("+import type").count(), 3);
}

#[cfg(unix)]
#[test]
fn fix_checks_again_what_passed_before_it_was_interrupted() {
    let dir = fix_tree("interrupted-recheck", THREE_CYCLES);
    let args = [CHECKED, &["--only", "type-only"]].concat();
    let each = [("DETANGLE_FIX_CHECKPOINT_SECS", "0")];
    // The first change passes; the run is killed checking the second.
    fix_counting_check(&dir, 3, "false");
    assert_eq!(fix_raw(&dir, &args, &each).2, None);
    // Meanwhile the suite has come to reject every such change.
    fix_counting_check(&dir, 0, "grep -rq 'import type' one two three");
    let (r, err, code) = fix_raw(&dir, &args, &each);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("1 of them checked"), "{err}");
    assert_eq!(r["after"]["cycle_groups"], 3, "{r}");
    assert_eq!(r["changes"].as_array().unwrap().iter().filter(|c| c["status"] == "kept").count(), 0);
    for (path, contents) in THREE_CYCLES {
        assert_eq!(&fix_file(&dir, path), contents);
    }
}

#[test]
fn fix_keeps_imports_a_tsconfig_keeps_whichever_rewrite_and_wherever_it_says_so() {
    let dir = fix_project("verbatim", TYPE_CYCLE);
    std::fs::write(dir.join("tsconfig.base.json"), "{ \"compilerOptions\": { \"verbatimModuleSyntax\": true } }").unwrap();
    std::fs::write(dir.join("tsconfig.json"), "{ // the options are inherited\n \"extends\": \"./tsconfig.base.json\" }").unwrap();
    let (r, err, code) = fix_run(&dir, &["--dry-run", "--only", "type-only"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["changes"].as_array().unwrap().len(), 0, "{r}");
    std::fs::write(dir.join("tsconfig.base.json"), "{ \"compilerOptions\": { \"verbatimModuleSyntax\": false } }").unwrap();
    let (r, err, code) = fix_run(&dir, &["--dry-run", "--only", "type-only"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["changes"][0]["status"], "proposed");
    // Inherited from a package that names its config in package.json.
    let pkg = dir.join("node_modules/strict-config");
    std::fs::create_dir_all(pkg.join("configs")).unwrap();
    std::fs::write(pkg.join("package.json"), "{ \"name\": \"strict-config\", \"tsconfig\": \"configs/base.json\" }").unwrap();
    std::fs::write(pkg.join("configs/base.json"), "{ \"compilerOptions\": { \"verbatimModuleSyntax\": true } }").unwrap();
    std::fs::write(dir.join("tsconfig.json"), "{ \"extends\": \"strict-config\" }").unwrap();
    let (r, err, code) = fix_run(&dir, &["--dry-run", "--only", "type-only"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["changes"].as_array().unwrap().len(), 0, "{r}");
}

#[test]
fn fix_says_when_the_checks_had_nothing_to_check() {
    let dir = fix_project("nothing-to-check", &[("src/a.ts", "export const a = 1;\n")]);
    let out = Command::new(env!("CARGO_BIN_EXE_detangle"))
        .args(["fix", "--no-typecheck", "--test", "node -e 0"]).current_dir(&dir).env("NO_COLOR", "1").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("test: `node -e 0` didn't run (nothing to check)"), "{text}");
}

#[test]
fn fix_moves_a_library_call_only_when_nothing_of_the_module_runs_before_it() {
    let lib = [("node_modules/lib/package.json", r#"{"name":"lib","version":"1.0.0","main":"index.js"}"#), ("node_modules/lib/index.js", "exports.make = () => 1;\n")];
    let a = ("src/a.ts", "import { schema } from './b';\nexport const a = () => schema;\n");
    // After the imports, `make()` is the first thing to run: it can go.
    let b = ("src/b.ts", "import { a } from './a';\nimport { make } from 'lib';\n\nexport const schema = make();\n\nexport const b = () => a();\n");
    let dir = fix_tree("move-library-call", &[lib[0], lib[1], a, b]);
    let (r, err, code) = fix_run(&dir, &["--no-typecheck", "--no-test"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0, "{r}");
    assert!(!fix_file(&dir, "src/b.ts").contains("make()"), "{r}");
    assert!(fix_file(&dir, "src/a.ts").contains("export const schema = make();"), "{r}");
    // After a declaration that runs the project's own code, it stays.
    let b = ("src/b.ts", "import { a } from './a';\nimport { make } from 'lib';\nimport { dep } from './dep';\n\nconst configured = dep();\nexport const schema = make();\n\nexport const b = () => a() + configured;\n");
    let dir = fix_tree("move-library-call-after", &[lib[0], lib[1], a, b, ("src/dep.ts", MOVE_DEP)]);
    let (r, err, code) = fix_run(&dir, &["--no-typecheck", "--no-test"]);
    assert_eq!(code, 0, "{err}");
    assert!(fix_file(&dir, "src/b.ts").contains("export const schema = make();"), "{r}");
}

#[cfg(unix)]
#[test]
fn fix_continues_after_a_checked_change_and_a_failed_one_and_reports_its_checks() {
    let dir = fix_tree("interrupted-after-failure", THREE_CYCLES);
    let args = [CHECKED, &["--only", "type-only"]].concat();
    let each = [("DETANGLE_FIX_CHECKPOINT_SECS", "0")];
    // Checked one change at a time: the first passes, the suite rejects the
    // next, to three/a.ts, and the run is killed checking the third.
    fix_counting_check(&dir, 4, "grep -q 'import type' three/a.ts");
    assert_eq!(fix_raw(&dir, &args, &each).2, None);
    fix_counting_check(&dir, 0, "grep -q 'import type' three/a.ts");
    let (r, err, code) = fix_raw(&dir, &args, &each);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("continuing an interrupted fix"), "{err}");
    assert!(err.contains("2 change(s) so far, 1 of them checked"), "{err}");
    let status = |s: &str| r["changes"].as_array().unwrap().iter().filter(|c| c["status"] == s).count();
    assert_eq!((status("kept"), status("rejected")), (2, 1), "{r}");
    assert_eq!(r["after"]["cycle_groups"], 1);
    assert_eq!(fix_file(&dir, "three/a.ts"), THREE_CYCLES[4].1);
    // The report counts this run's checks: the untouched tree, then what is
    // kept, which takes in the change that had passed before.
    let checks = r["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1, "{r}");
    assert_eq!(checks[0]["runs"], 2, "{r}");
    assert_eq!(fix_file(&dir, "count").trim(), "6", "four runs before, two after");
}

#[cfg(unix)]
#[test]
fn fix_continues_a_search_begun_after_a_checked_change_and_reports_its_checks() {
    let dir = fix_tree("interrupted-in-search", THREE_CYCLES);
    let args = [CHECKED, &["--only", "type-only"]].concat();
    let rejects = "grep -q 'import type' three/a.ts";
    // Checked one change at a time, the first passes and the run is killed
    // checking the second.
    fix_counting_check(&dir, 3, rejects);
    assert_eq!(fix_raw(&dir, &args, &[("DETANGLE_FIX_CHECKPOINT_SECS", "0")]).2, None);
    // Continued, the three changes fail together; that is on record, and the
    // run is killed in the search for the one to blame.
    fix_counting_check(&dir, 7, rejects);
    let (_, err, code) = fix_raw(&dir, &args, &[]);
    assert_eq!(code, None, "{err}");
    assert!(err.contains("1 of them checked"), "{err}");
    let before: u32 = fix_file(&dir, "count").trim().parse().unwrap();
    fix_counting_check(&dir, 0, rejects);
    let (r, err, code) = fix_raw(&dir, &args, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("continuing an interrupted fix: 3 change(s) so far, 1 of them checked"), "{err}");
    let status = |s: &str| r["changes"].as_array().unwrap().iter().filter(|c| c["status"] == s).count();
    assert_eq!((status("kept"), status("rejected")), (2, 1), "{r}");
    assert_eq!(r["after"]["cycle_groups"], 1);
    assert_eq!(fix_file(&dir, "three/a.ts"), THREE_CYCLES[4].1);
    // The report counts the checks this run made, the untouched tree and the
    // change that had passed among them.
    let after: u32 = fix_file(&dir, "count").trim().parse().unwrap();
    let checks = r["checks"].as_array().unwrap();
    assert_eq!(checks[0]["runs"], after - before, "{r}");
    assert!(after - before >= 3, "{} runs", after - before);
}

#[cfg(unix)]
#[test]
fn fix_refuses_a_second_run_on_a_project_while_one_is_running() {
    let dir = fix_project("two-at-once", TYPE_CYCLE);
    // The check starts another fix on the project, while the first holds it.
    std::fs::write(
        dir.join("check.sh"),
        // (with --cache, which makes a node_modules the project didn't have)
        format!("'{}' fix --dry-run --cache > nested.out 2> nested.err; echo $? > nested.code\n", env!("CARGO_BIN_EXE_detangle")),
    ).unwrap();
    let (r, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(r["after"]["cycle_groups"], 0);
    assert_ne!(fix_file(&dir, "nested.code").trim(), "0");
    assert!(fix_file(&dir, "nested.err").contains("another `detangle fix` is running on this project"), "{}", fix_file(&dir, "nested.err"));
    assert!(fix_file(&dir, "src/a.ts").contains("import type"), "the first run's change stands");
    // Done, it has let go: the next run starts.
    let (_, err, code) = fix_raw(&dir, CHECKED, &[]);
    assert_eq!(code, Some(0), "{err}");
}
