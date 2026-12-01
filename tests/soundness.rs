// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! Soundness regressions from the 2026-11-30 audit
//! (`docs/recon/ARGHDA-AUDIT-2026-11-30.adoc` §1.3 and §2.2).
//!
//! Each test failed on `claude/receipt-reader` at `5c4451a` and passes after
//! the fix. The un-ignored tests hold whether or not a prover is installed:
//! with no prover, every gate must still fail closed.

use arghda_core::{State, Workspace};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

/// Lint-clean (pragma, no postulate, no escape hatch) but ill-typed.
const WRONG: &str = "{-# OPTIONS --safe --without-K #-}\nmodule Wrong where\n\
                     data N : Set where\n  z : N\nx : N\nx = Set\n";
const GOOD: &str = "{-# OPTIONS --safe --without-K #-}\nmodule Good where\n\
                    data N : Set where\n  z : N\nx : N\nx = z\n";

fn arghda(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arghda"))
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .output()
        .unwrap()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn workspace_with(name: &str, body: &str) -> (tempfile::TempDir, Workspace) {
    let tmp = tempfile::tempdir().unwrap();
    let ws = Workspace::init(tmp.path()).unwrap();
    fs::write(ws.state_dir(State::Inbox).join(name), body).unwrap();
    (tmp, ws)
}

fn agda_available() -> bool {
    Command::new("agda").arg("--version").output().is_ok()
}

/// Audit §1.3: `promote` was a plain file move, so a file Agda rejects
/// landed in `proven/`. It must be refused, and the file must stay put.
#[test]
fn an_ill_typed_lint_clean_file_is_never_promoted() {
    let (tmp, ws) = workspace_with("Wrong.agda", WRONG);
    let root = s(tmp.path());
    assert!(arghda(&["claim", root, "Wrong.agda"]).status.success());
    let out = arghda(&["promote", root, "Wrong.agda"]);
    assert!(
        !out.status.success(),
        "promote accepted an ill-typed file:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(ws.state_of("Wrong.agda"), Some(State::Working));
}

/// Audit §1.3: a file sitting in `proven/` (moved there by hand, or by an
/// older arghda) read `proven` with evidence `prover: proven`, although no
/// prover ran. Location is never evidence (owner ruling 2026-11-24).
#[test]
fn reason_never_reads_the_proven_directory_as_proof() {
    let (tmp, ws) = workspace_with("Wrong.agda", WRONG);
    ws.transition("Wrong.agda", State::Inbox, State::Working, None)
        .unwrap();
    ws.transition("Wrong.agda", State::Working, State::Proven, None)
        .unwrap();
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("Wrong.agda"), WRONG).unwrap();

    let out = arghda(&["reason", s(src.path()), "--workspace", s(tmp.path())]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let node = doc["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "Wrong")
        .unwrap();
    assert_eq!(node["self_verdict"], "unknown", "{node}");
    assert_ne!(node["soundness"], "sound", "{node}");
    let ev = node["verdict_evidence"].as_str().unwrap();
    assert!(ev.starts_with("no prover ran"), "no prover ran, yet: {ev}");
    assert!(ev.contains("location is not evidence"), "{ev}");
}

/// Audit §2.2 item 4: `check foo.smt2` with the default (Agda) backend ran
/// Agda and reported a proof failure (`error`). It is an environment
/// failure: the tool was never able to judge the file.
#[test]
fn a_file_the_backend_cannot_read_is_an_environment_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("goal.smt2");
    fs::write(&f, "(assert false)\n(check-sat)\n").unwrap();
    let out = arghda(&["check", s(&f), "--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["backend"]["verdict"], "environment", "{doc}");
    assert_ne!(doc["verdict"], "rejected", "{doc}");
}

/// Positive control for the promote gate: a well-typed file still promotes.
/// Needs Agda; run with `cargo test --test soundness -- --ignored`.
#[test]
#[ignore = "needs agda on PATH"]
fn a_well_typed_file_still_promotes() {
    assert!(agda_available(), "agda not on PATH");
    let (tmp, ws) = workspace_with("Good.agda", GOOD);
    let root = s(tmp.path());
    assert!(arghda(&["claim", root, "Good.agda"]).status.success());
    let out = arghda(&["promote", root, "Good.agda"]);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(ws.state_of("Good.agda"), Some(State::Proven));
}

/// With Agda run, the evidence names the backend that ran.
#[test]
#[ignore = "needs agda on PATH"]
fn evidence_names_the_prover_that_ran() {
    assert!(agda_available(), "agda not on PATH");
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("Good.agda"), GOOD).unwrap();
    let out = arghda(&["reason", s(src.path()), "--check"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ev = doc["nodes"][0]["verdict_evidence"].as_str().unwrap();
    assert!(ev.starts_with("prover agda ran: proven"), "{ev}");
}

/// Audit §2.2 item 4: an import the run cannot resolve (here, the standard
/// library, which this run was not given) stops Agda before it judges the
/// proof. That is an environment failure, not a rejected proof. (The design
/// note's locale case does not reproduce with the Ubuntu Agda 2.6.3 build,
/// which reads Unicode under `LC_ALL=C`; and arghda's `-i <root>` run
/// bypasses `.agda-lib`, so a missing `depend:` library is not seen at all,
/// a separate finding.)
#[test]
#[ignore = "needs agda on PATH"]
fn an_unresolvable_import_is_an_environment_failure() {
    assert!(agda_available(), "agda not on PATH");
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("M.agda");
    fs::write(
        &f,
        "{-# OPTIONS --safe --without-K #-}\nmodule M where\nopen import Data.Nat\n",
    )
    .unwrap();
    let out = arghda(&["check", s(&f), "--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["backend"]["verdict"], "environment", "{doc}");
}
