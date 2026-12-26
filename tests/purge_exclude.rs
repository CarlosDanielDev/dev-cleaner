//! `--exclude` and the config's `exclude` key: what leaves a `purge` plan.
//!
//! Every run here is a dry run against a `HOME` overridden to a scratch
//! directory, with the plan read from stdout. Nothing in this suite is
//! capable of deleting anything: `--execute` is never passed.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use common::Fixture;

/// A corpus with three artifacts: two under `app1` (one nested a level down),
/// one under `app2`. Same shape as the reference sandbox, so a plan of three
/// items is the unfiltered baseline.
fn corpus() -> Fixture {
    let fx = Fixture::new();
    fx.file("projects/app1/src/index.js", b"console.log(1)");
    fx.file(
        "projects/app1/frontend/node_modules/react/index.js",
        &[0x42u8; 8192],
    );
    fx.file("projects/app1/target/debug/blob", &[0x42u8; 8192]);
    fx.file(
        "projects/app2/node_modules/express/index.js",
        &[0x42u8; 8192],
    );
    fx
}

/// A home whose config scans `projects`, with `extra` appended as TOML lines.
fn home_with(projects: &Path, extra: &str) -> Fixture {
    let fx = Fixture::new();
    let cfg = fx.root().join(".config/dev-cleaner/config.toml");
    fs::create_dir_all(cfg.parent().expect("parent")).expect("mkdir");
    fs::write(
        &cfg,
        format!(
            "roots = [\"{}\"]\ncaches = []\ndenylist = []\n{extra}",
            projects.display()
        ),
    )
    .expect("write config");
    fx
}

/// A dry run of `purge` in the given home, stdout as text.
fn dry_run(home: &Path, args: &[&str]) -> String {
    dry_run_err(home, args).0
}

/// A dry run of `purge` in the given home, stdout and stderr as text. The
/// stderr carries the run's warnings, which are part of the contract here.
fn dry_run_err(home: &Path, args: &[&str]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_dev-cleaner"))
        .arg("purge")
        .args(args)
        .env("HOME", home)
        .output()
        .expect("run purge");
    assert!(
        out.status.success(),
        "purge failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        String::from_utf8(out.stdout).expect("utf8"),
        String::from_utf8(out.stderr).expect("utf8"),
    )
}

/// The `purge N items M bytes` line of a run.
fn phrase_of(stdout: &str) -> String {
    stdout
        .lines()
        .find(|l| l.contains("--confirm \"purge "))
        .and_then(|l| {
            l.split("\"purge ")
                .nth(1)
                .map(|rest| format!("purge {}", rest.trim_end_matches('"')))
        })
        .expect("a dry run prints the phrase to confirm with")
}

fn items(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|l| l.contains("node_modules") || l.contains("target"))
        .map(str::to_string)
        .collect()
}

#[test]
fn without_the_flag_or_the_key_the_plan_is_the_full_one() {
    let fx = corpus();
    let home = home_with(&fx.root().join("projects"), "");

    let out = dry_run(home.root(), &[]);

    assert!(
        out.contains("Plan: 3 item(s)"),
        "the unfiltered baseline is three items:\n{out}"
    );
    for path in [
        "app1/frontend/node_modules",
        "app1/target",
        "app2/node_modules",
    ] {
        assert!(
            out.contains(path),
            "every artifact stays in the plan: missing {path}\n{out}"
        );
    }
    assert_eq!(phrase_of(&out), "purge 3 items 24576 bytes");
}

#[test]
fn excluding_a_parent_drops_its_whole_subtree_from_the_plan() {
    let fx = corpus();
    let home = home_with(&fx.root().join("projects"), "");
    let app1 = fx.root().join("projects/app1");

    let out = dry_run(home.root(), &["--exclude", app1.to_str().expect("utf8")]);

    assert_eq!(items(&out).len(), 1, "only app2 survives:\n{out}");
    assert!(
        out.contains("app2/node_modules"),
        "the untouched subtree stays:\n{out}"
    );
    assert!(
        !out.contains("app1/frontend/node_modules") && !out.contains("app1/target"),
        "the parent and everything beneath it leave the plan:\n{out}"
    );
}

#[test]
fn the_phrase_describes_the_filtered_plan_not_the_whole_one() {
    let fx = corpus();
    let home = home_with(&fx.root().join("projects"), "");
    let app1 = fx.root().join("projects/app1");

    let unfiltered = phrase_of(&dry_run(home.root(), &[]));
    let filtered = phrase_of(&dry_run(
        home.root(),
        &["--exclude", app1.to_str().expect("utf8")],
    ));

    assert_eq!(
        filtered, "purge 1 items 8192 bytes",
        "count and bytes both come from the filtered plan"
    );
    let byte_total = |phrase: &str| -> u64 {
        phrase
            .split_whitespace()
            .nth_back(1)
            .and_then(|b| b.parse().ok())
            .expect("the phrase ends in `N bytes`")
    };
    let unfiltered_bytes = byte_total(&unfiltered);
    let filtered_bytes = byte_total(&filtered);
    assert!(
        filtered_bytes < unfiltered_bytes,
        "the excluded bytes are gone from the total: {filtered} vs {unfiltered}"
    );
}

#[test]
fn flag_and_config_exclude_together_into_one_plan() {
    let fx = corpus();
    let node_modules = fx.root().join("projects/app2/node_modules");
    let target = fx.root().join("projects/app1/target");
    let home = home_with(
        &fx.root().join("projects"),
        &format!("exclude = [\"{}\"]\n", node_modules.display()),
    );

    let out = dry_run(home.root(), &["--exclude", target.to_str().expect("utf8")]);

    assert_eq!(
        items(&out).len(),
        1,
        "one plan, filtered by both mechanisms:\n{out}"
    );
    assert!(
        out.contains("app1/frontend/node_modules"),
        "only what neither entry covers survives:\n{out}"
    );
    assert!(
        !out.contains("app1/target"),
        "the flag's exclusion applied:\n{out}"
    );
    assert!(
        !out.contains("app2/node_modules"),
        "the config's exclusion applied:\n{out}"
    );
}

#[test]
fn the_config_key_excludes_without_any_flag() {
    let fx = corpus();
    let app1 = fx.root().join("projects/app1");
    let home = home_with(
        &fx.root().join("projects"),
        &format!("exclude = [\"{}\"]\n", app1.display()),
    );

    let out = dry_run(home.root(), &[]);

    assert_eq!(items(&out).len(), 1, "the key alone filters:\n{out}");
    assert!(
        out.contains("app2/node_modules") && !out.contains("app1"),
        "the excluded subtree is gone, the rest is intact:\n{out}"
    );
}

#[test]
fn the_flag_is_repeatable_and_each_path_excludes() {
    use clap::Parser;
    use dev_cleaner::cli::{Cli, Command};

    let cli = Cli::parse_from(["dev-cleaner", "purge", "--exclude", "/a", "--exclude", "/b"]);
    match cli.command {
        Command::Purge { exclude, .. } => {
            assert_eq!(exclude.len(), 2, "repeatable: {exclude:?}");
        }
        other => panic!("expected Purge, got {other:?}"),
    }
}

/// An exclusion inside a plan item: purging the item would take the excluded
/// path with it, so the item has to leave the plan, and the run says why.
#[test]
fn excluding_a_path_inside_an_item_drops_the_item() {
    let fx = corpus();
    let react = fx.root().join("projects/app1/frontend/node_modules/react");
    let home = home_with(&fx.root().join("projects"), "");

    let (out, err) = dry_run_err(home.root(), &["--exclude", react.to_str().expect("utf8")]);

    assert!(
        !out.contains("app1/frontend/node_modules"),
        "the item holding the excluded path leaves the plan:\n{out}"
    );
    assert!(
        out.contains("app1/target") && out.contains("app2/node_modules"),
        "the items without an excluded path stay:\n{out}"
    );
    assert!(
        err.contains("overlaps an exclusion"),
        "the plan names the dropped item instead of hiding it:\n{err}"
    );
}

/// The config key reaches the same place the flag does: an item holding an
/// excluded path leaves the plan either way.
#[test]
fn the_config_key_drops_the_item_holding_an_excluded_path_too() {
    let fx = corpus();
    let react = fx.root().join("projects/app1/frontend/node_modules/react");
    let home = home_with(
        &fx.root().join("projects"),
        &format!("exclude = [\"{}\"]\n", react.display()),
    );

    let out = dry_run(home.root(), &[]);

    assert!(
        !out.contains("app1/frontend/node_modules"),
        "the config key behaves like the flag:\n{out}"
    );
    assert!(
        out.contains("app1/target") && out.contains("app2/node_modules"),
        "the rest of the plan survives:\n{out}"
    );
}

/// A path that exists nowhere matches nothing, which is correct, but a typo
/// that reads as protection while protecting nothing is not. Name it.
#[test]
fn an_exclusion_that_does_not_exist_warns_and_excludes_nothing() {
    let fx = corpus();
    let home = home_with(&fx.root().join("projects"), "");

    let (out, err) = dry_run_err(home.root(), &["--exclude", "/no/such/path/here"]);

    assert!(
        out.contains("Plan: 3 item(s)"),
        "a path that exists nowhere excludes nothing:\n{out}"
    );
    assert!(
        err.contains("does not exist"),
        "the typo is named, not swallowed:\n{err}"
    );
}
