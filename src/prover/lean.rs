// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! The Lean4 backend.
//!
//! Assistant model, but with a soundness subtlety Lean forces us to be
//! honest about: `lean <file>` elaborates and exits 0 *even when the file
//! contains `sorry`* (it is only a warning). A green exit therefore does NOT
//! mean "proven". Ground-truthed against Lean 4.13.0:
//! * exit non-zero → [`Verdict::Error`] (elaboration failed).
//! * exit 0, output mentions `sorry` → [`Verdict::Admitted`] (a hole rode
//!   along on a green elaboration).
//! * exit 0, clean → run the **`#print axioms` audit** and promote honestly:
//!   `Proven` only if no declaration depends on any axiom; `Postulated`
//!   (proven-with-postulates, PROOF-POLICY §5) if any does, the standard
//!   three (`propext`, `Classical.choice`, `Quot.sound`) included (owner
//!   ruling 2026-12-01), and so also when a non-standard one sneaks in (e.g.
//!   `native_decide`'s, which a bare elaboration would NOT reveal);
//!   `Admitted` on `sorryAx`. Whether a standard axiom stops a PWG leg
//!   counting is a separate axis (§8.4), decided on the receipt. If
//!   the audit can't run (no declarations, `lean` absent, or the file imports
//!   modules the bare temp-dir copy can't resolve), it stays `Verdict::Unknown`.
//!
//!   The audit asks Lean itself which constants the file defines (the
//!   oracle, `oracle_audit`), so declarations inside `namespace`,
//!   `section`, `private` and generated ones are covered. Only when the
//!   oracle cannot run does the old text scanner try, and the output then
//!   says `axiom audit: degraded`.
//! * binary absent → [`Verdict::Unavailable`].
//!
//! Import resolution: when a `lakefile.lean`/`lakefile.toml` is found at or
//! above the file, both the elaboration and the `#print axioms` audit run
//! under `lake env lean` (cwd = the lake root), which injects the project's
//! `LEAN_PATH` — so IMPORTED files elaborate and get audited too, not just
//! import-free ones. (This assumes the project is already built; arghda checks
//! proofs, it does not run `lake build`.) With no lakefile, it falls back to
//! bare `lean <file>` (core + import-free files); if `lake` is somehow absent,
//! it also falls back to bare `lean`.
//!
//! Lean modules are dotted (`Mathlib.Data.Nat` ↔ `Mathlib/Data/Nat.lean`),
//! so [`crate::graph::module_name_of`] is reused. Imports are top-level
//! `import Mod` lines; Lean `open` is a *namespace* directive, not a
//! dependency edge, so it is deliberately ignored.

use super::{Backend, BackendKind, Outcome, Verdict};
use crate::graph;
use crate::lint::{lean::LeanEscapeHatch, LintRule, RuleConfig};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

const TAIL_LINES: usize = 40;

/// The Lean4 theorem prover.
#[derive(Clone, Copy, Debug, Default)]
pub struct Lean;

impl Backend for Lean {
    fn canary(&self) -> Option<super::Canary> {
        Some(super::Canary::LEAN)
    }

    fn name(&self) -> &'static str {
        "lean4"
    }

    fn kind(&self) -> BackendKind {
        BackendKind::Assistant
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["lean"]
    }

    fn build_config_files(&self) -> &'static [&'static str] {
        &["lakefile.lean"]
    }

    fn safe_mode(&self) -> Option<&'static str> {
        // Soundness is established per-declaration via `#print axioms`, not a
        // global flag.
        Some("#print axioms")
    }

    fn check_file(&self, src: &crate::prover::ProofSource, include_root: &Path) -> Result<Outcome> {
        let file = src.path();
        // Under a lake project, run via `lake env lean` so project-local
        // imports resolve; otherwise bare `lean`.
        let lake = lake_root(file, include_root);
        let output = run_lean(file, lake.as_deref());
        match output {
            Ok(out) => {
                let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
                let mut verdict = lean_verdict(&combined, out.status.success());
                // A clean elaboration is only `Unknown` on its own — run the
                // `#print axioms` audit to promote it honestly: Proven if no
                // declaration depends on any axiom, Postulated if any does
                // (the standard three included, ruling 2026-12-01),
                // Admitted on sorryAx. If the audit can't run (unbuilt imports,
                // no declarations, tool absent) it stays `Unknown`.
                //
                // The oracle asks Lean itself for every constant the file
                // defines (owner ruling 2026-11-25). Only if it cannot run
                // does the text scanner try, and the output says so.
                let mut note = String::new();
                if verdict == Verdict::Unknown {
                    match oracle_audit(file, lake.as_deref()) {
                        Ok(audited) => verdict = audited,
                        Err(why) => {
                            if let Some(audited) = axiom_audit(file, lake.as_deref()) {
                                verdict = audited;
                            }
                            note = format!(
                                "\naxiom audit: degraded (text-scanner fallback, verdict \
                                 {verdict:?}); the Lean oracle could not run: {why}"
                            );
                        }
                    }
                }
                Ok(Outcome {
                    available: true,
                    exit_code: out.status.code(),
                    ok: verdict == Verdict::Proven,
                    output_tail: tail(&combined, TAIL_LINES) + &note,
                    kind: BackendKind::Assistant,
                    verdict,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Outcome::unavailable(BackendKind::Assistant))
            }
            Err(e) => Err(e.into()),
        }
    }

    fn module_name_of(&self, file: &Path, include_root: &Path) -> Option<String> {
        graph::module_name_of(file, include_root)
    }

    fn module_to_path(&self, module: &str, include_root: &Path) -> PathBuf {
        let mut p = include_root.to_path_buf();
        for part in module.split('.') {
            p.push(part);
        }
        p.set_extension("lean");
        p
    }

    fn direct_imports(&self, file: &Path) -> Result<Vec<String>> {
        let contents =
            fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let mut out = Vec::new();
        for line in contents.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("--") {
                continue;
            }
            let code = trimmed.split(" --").next().unwrap_or(trimmed);
            let tokens: Vec<&str> = code.split_whitespace().collect();
            // Top-level `import Mod`. (`open` is a namespace directive, not
            // an edge — deliberately not matched.)
            if tokens.first() != Some(&"import") {
                continue;
            }
            if let Some(module) = tokens.get(1) {
                let cleaned =
                    module.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '_');
                if !cleaned.is_empty() {
                    out.push(cleaned.to_string());
                }
            }
        }
        Ok(out)
    }

    fn discover_roots(&self, include_root: &Path) -> Vec<PathBuf> {
        // Lean's roots are declared in a lakefile (a documented follow-on);
        // the executable convention is `Main.lean`.
        let mut roots = Vec::new();
        for entry in WalkDir::new(include_root)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("lean") {
                continue;
            }
            if path.file_name().and_then(|s| s.to_str()) == Some("Main.lean") {
                roots.push(path.to_path_buf());
            }
        }
        roots.sort();
        roots
    }

    fn lint_rules(&self, _cfg: &RuleConfig) -> Result<Vec<Box<dyn LintRule>>> {
        Ok(vec![Box::new(LeanEscapeHatch)])
    }

    fn command(&self) -> &'static str {
        "lean"
    }
}

/// Map Lean output + exit status to a [`Verdict`], honestly: a green exit is
/// only `Unknown` (elaborated, un-audited) unless `sorry` is present, which
/// makes it `Admitted`. Never `Proven` without a `#print axioms` audit.
fn lean_verdict(output: &str, exit_ok: bool) -> Verdict {
    if !exit_ok {
        return Verdict::Error;
    }
    // Lean prints `declaration uses 'sorry'` (and `#print axioms` shows
    // `sorryAx`) — parse the tool's own diagnostic, not the source.
    if output.contains("sorry") {
        return Verdict::Admitted;
    }
    Verdict::Unknown
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// The declaration names in a Lean source that can depend on axioms
/// (`theorem`/`lemma`/`def`/`abbrev`/`instance`), skipping leading
/// attributes/modifiers and anonymous decls. Deliberately conservative: a
/// missed name just isn't audited; a mis-parsed name makes `lean` error and
/// the audit falls back to `Unknown` — it never yields a wrong verdict.
fn decl_names(src: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &["theorem", "lemma", "def", "abbrev", "instance"];
    const MODIFIERS: &[&str] = &[
        "private",
        "protected",
        "noncomputable",
        "partial",
        "unsafe",
        "scoped",
        "local",
        "mutual",
    ];
    let mut names = Vec::new();
    for line in src.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let mut i = 0;
        // Skip leading `@[..]` attributes and declaration modifiers.
        while let Some(tk) = tokens.get(i) {
            if tk.starts_with("@[") || MODIFIERS.contains(tk) {
                i += 1;
            } else {
                break;
            }
        }
        if tokens.get(i).is_some_and(|tk| KEYWORDS.contains(tk)) {
            if let Some(name_tok) = tokens.get(i + 1) {
                let name: String = name_tok
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '\'')
                    .collect();
                if !name.is_empty() {
                    names.push(name);
                }
            }
        }
    }
    names.dedup();
    names
}

/// Classify the combined output of a batch of `#print axioms` commands:
/// any `sorryAx` ⇒ Admitted; else any axiom at all, the standard three
/// included ⇒ Postulated (proven-with-postulates, §5); else ⇒ Proven.
fn classify_axioms(output: &str) -> Verdict {
    let mut saw_axiom = false;
    for line in output.lines() {
        let Some(open) = line.find("depends on axioms: [") else {
            continue; // "does not depend on any axioms" ⇒ clean, skip
        };
        let rest = &line[open + "depends on axioms: [".len()..];
        let list = rest.split(']').next().unwrap_or(rest);
        for ax in list.split(',') {
            let ax = ax.trim();
            if ax == "sorryAx" {
                return Verdict::Admitted;
            }
            if !ax.is_empty() {
                saw_axiom = true;
            }
        }
    }
    if saw_axiom {
        Verdict::Postulated
    } else {
        Verdict::Proven
    }
}

/// Run a `#print axioms` audit on `file`'s declarations. Copies the source
/// into a fresh temp dir, appends `#print axioms <name>` per declaration, and
/// elaborates it — under `lake env lean` when `lake_root` is `Some` (so the
/// project's `LEAN_PATH` resolves imported modules), else bare `lean`. Because
/// `LEAN_PATH` entries are absolute, the audit copy can stay in a clean temp
/// dir even for imported files. Returns the classified verdict, or `None` when
/// the audit can't be trusted — no declarations, `lean` absent, or the copy
/// fails to elaborate (e.g. an import whose `.olean` isn't built). `None` ⇒
/// the caller keeps the honest `Unknown`.
fn axiom_audit(file: &Path, lake_root: Option<&Path>) -> Option<Verdict> {
    let src = fs::read_to_string(file).ok()?;
    let names = decl_names(&src);
    if names.is_empty() {
        return None;
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("arghda-audit-{}-{}", std::process::id(), nanos));
    fs::create_dir_all(&dir).ok()?;

    let mut body = src;
    body.push('\n');
    for n in &names {
        body.push_str(&format!("#print axioms {n}\n"));
    }
    let audit_file = dir.join("Audit.lean");

    let verdict = match fs::write(&audit_file, &body) {
        Ok(()) => match run_lean(&audit_file, lake_root) {
            // Only trust the audit if the copy elaborated cleanly; otherwise
            // (an import whose .olean isn't built, etc.) stay Unknown.
            Ok(out) if out.status.success() => {
                let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
                Some(classify_axioms(&combined))
            }
            _ => None,
        },
        Err(_) => None,
    };

    let _ = fs::remove_dir_all(&dir);
    verdict
}

/// The module name the oracle compiles the file under. Distinct enough that
/// a project module is unlikely to share it.
const ORACLE_TARGET: &str = "ArghdaAuditTarget";

/// The oracle program. `@NONCE@` marks every line it prints, so output the
/// audited file prints itself cannot pass for an audit line.
///
/// It lists every constant whose home module is the audited file and runs
/// `collectAxioms` on each, so it finds declarations inside `namespace`,
/// `section`, `private` and generated ones, which the text scanner misses.
/// It skips the compiler's own stage constants (`_cstage1`, `_cstage2`, the
/// `_at`/`_spec_` specialisations and their closures): those are compiler
/// IR, not kernel declarations, and Lean 4.13.0 reports `lcProof`,
/// `lcUnreachable` and the specialisations themselves as their "axioms".
/// A declaration that uses one still shows its axioms through
/// `collectAxioms`, so nothing a theorem depends on is skipped.
const ORACLE_SOURCE: &str = r#"import Lean
import @TARGET@

namespace ArghdaOracle
open Lean

def compilerStage (n : Name) : Bool :=
  n.components.any fun c => match c with
    | .str _ s =>
      s == "_cstage1" || s == "_cstage2" || s == "_at" || s == "_rarg" ||
      s == "_boxed" || s == "_redArg" || s.startsWith "_spec_" ||
      s.startsWith "_closed_" || s.startsWith "_lambda_" ||
      s.startsWith "_elambda_"
    | _ => false

#eval show Elab.Command.CommandElabM Unit from do
  let env ← getEnv
  let some idx := env.getModuleIdx? `@TARGET@
    | throwError "@NONCE@ no module"
  let mut n := 0
  for (c, _) in env.constants.map₁.toList do
    if env.getModuleIdxFor? c == some idx && !compilerStage c then
      let axs ← collectAxioms c
      logInfo m!"@NONCE@ '{c}' depends on axioms: {axs.toList}"
      n := n + 1
  logInfo m!"@NONCE@ count {n}"

end ArghdaOracle
"#;

/// Audit `file` by asking Lean for its constants and their axioms.
///
/// The file is copied to a fresh directory, compiled to an `.olean` under
/// [`ORACLE_TARGET`], and imported by [`ORACLE_SOURCE`]; the file itself is
/// never edited. Returns the classified verdict, or why the oracle could not
/// give one (the caller then falls back to the text scanner, marked
/// degraded). A file with no constants of its own is never `Proven` here.
fn oracle_audit(file: &Path, lake_root: Option<&Path>) -> std::result::Result<Verdict, String> {
    let src = fs::read_to_string(file).map_err(|e| format!("cannot read the file: {e}"))?;
    let nonce = format!(
        "ARGHDA-ORACLE-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let dir = std::env::temp_dir().join(nonce.to_lowercase());
    fs::create_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let result = run_oracle(&src, &dir, &nonce, lake_root);
    // Only the directory created above is removed.
    let _ = fs::remove_dir_all(&dir);
    result
}

fn run_oracle(
    src: &str,
    dir: &Path,
    nonce: &str,
    lake_root: Option<&Path>,
) -> std::result::Result<Verdict, String> {
    let out_dir = dir.join("out");
    fs::create_dir(&out_dir).map_err(|e| e.to_string())?;
    let target = dir.join(format!("{ORACLE_TARGET}.lean"));
    fs::write(&target, src).map_err(|e| e.to_string())?;

    // 1. Compile the copy, in the file's own environment.
    let olean = out_dir.join(format!("{ORACLE_TARGET}.olean"));
    let compiled = lean_command(lake_root)
        .arg(format!("--root={}", dir.display()))
        .arg("-o")
        .arg(&olean)
        .arg(&target)
        .output()
        .map_err(|e| format!("lean could not run: {e}"))?;
    if !compiled.status.success() {
        return Err(format!(
            "the copy did not compile: {}",
            tail(&String::from_utf8_lossy(&compiled.stderr), 3)
        ));
    }

    // 2. Run the oracle with the compiled copy on LEAN_PATH, ahead of the
    //    project's own path when there is one.
    let mut lean_path = out_dir.as_os_str().to_owned();
    if let Some(root) = lake_root {
        if let Ok(o) = Command::new("lake")
            .args(["env", "printenv", "LEAN_PATH"])
            .current_dir(root)
            .output()
        {
            let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if o.status.success() && !p.is_empty() {
                lean_path.push(":");
                lean_path.push(p);
            }
        }
    }
    let oracle = dir.join("ArghdaOracle.lean");
    let program = ORACLE_SOURCE
        .replace("@TARGET@", ORACLE_TARGET)
        .replace("@NONCE@", nonce);
    fs::write(&oracle, program).map_err(|e| e.to_string())?;
    let ran = Command::new("lean")
        .arg(&oracle)
        .current_dir(dir)
        .env("LEAN_PATH", &lean_path)
        .output()
        .map_err(|e| format!("lean could not run the oracle: {e}"))?;
    let mut output = String::from_utf8_lossy(&ran.stdout).into_owned();
    output.push_str(&String::from_utf8_lossy(&ran.stderr));
    if !ran.status.success() {
        return Err(format!("the oracle failed: {}", tail(&output, 3)));
    }
    classify_oracle(&output, nonce)
}

/// Read the oracle's output: only lines carrying `nonce` count. Fails when
/// the count line is missing or zero, so silence is never read as clean.
fn classify_oracle(output: &str, nonce: &str) -> std::result::Result<Verdict, String> {
    let ours: Vec<&str> = output.lines().filter(|l| l.contains(nonce)).collect();
    let count_tag = format!("{nonce} count ");
    let count = ours
        .iter()
        .find_map(|l| {
            l.split_once(&count_tag)
                .map(|(_, n)| n.trim().parse::<usize>())
        })
        .ok_or("the oracle printed no count")?
        .map_err(|e| format!("unreadable count: {e}"))?;
    if count == 0 {
        return Err("the file defines no constants of its own".into());
    }
    let audited = ours
        .iter()
        .filter(|l| l.contains("depends on axioms: ["))
        .count();
    if audited != count {
        return Err(format!(
            "the oracle reported {audited} of {count} constants"
        ));
    }
    Ok(classify_axioms(&ours.join("\n")))
}

/// `lean`, or `lake env lean` under a lake project (cwd = its root); bare
/// `lean` when `lake` is absent.
fn lean_command(lake_root: Option<&Path>) -> Command {
    if let Some(root) = lake_root {
        let lake_present = Command::new("lake").arg("--version").output().is_ok();
        if lake_present {
            let mut c = Command::new("lake");
            c.args(["env", "lean"]).current_dir(root);
            return c;
        }
    }
    Command::new("lean")
}

/// Find the lake project root at or above `file` (or `include_root`): the
/// nearest ancestor directory containing a `lakefile.lean` or `lakefile.toml`.
/// `None` ⇒ not a lake project (bare-`lean` fallback).
fn lake_root(file: &Path, include_root: &Path) -> Option<PathBuf> {
    let start = file.parent().unwrap_or(include_root);
    for dir in start.ancestors().chain(include_root.ancestors()) {
        if dir.join("lakefile.lean").is_file() || dir.join("lakefile.toml").is_file() {
            return Some(dir.to_path_buf());
        }
    }
    None
}

/// Elaborate `file` with Lean. Under a lake project (`lake_root` = `Some`), run
/// `lake env lean <file>` with cwd = the lake root so `LEAN_PATH` resolves
/// project imports; if `lake` itself is absent, fall back to bare `lean`. With
/// no lake project, run bare `lean <file>`.
fn run_lean(file: &Path, lake_root: Option<&Path>) -> std::io::Result<std::process::Output> {
    if let Some(root) = lake_root {
        match Command::new("lake")
            .arg("env")
            .arg("lean")
            .arg(file)
            .current_dir(root)
            .output()
        {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // fall back to bare lean
            other => return other,
        }
    }
    Command::new("lean").arg(file).output()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lean_backend_identity() {
        assert_eq!(Lean.name(), "lean4");
        assert_eq!(Lean.kind(), BackendKind::Assistant);
        assert_eq!(Lean.extensions(), &["lean"]);
        assert_eq!(Lean.command(), "lean");
    }

    #[test]
    fn module_to_path_uses_lean_extension() {
        assert_eq!(
            Lean.module_to_path("Mathlib.Data.Nat", Path::new("/r")),
            PathBuf::from("/r/Mathlib/Data/Nat.lean")
        );
    }

    #[test]
    fn imports_parsed_open_ignored() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            tmp.path(),
            "import Mathlib.Data.Nat\n\
             open Nat\n\
             import Std.Data.List\n\
             -- import Ignored\n",
        )
        .unwrap();
        let imports = Lean.direct_imports(tmp.path()).unwrap();
        assert!(imports.contains(&"Mathlib.Data.Nat".to_string()));
        assert!(imports.contains(&"Std.Data.List".to_string()));
        assert!(!imports.iter().any(|i| i == "Nat"), "`open` is not an edge");
        assert!(!imports.iter().any(|i| i.contains("Ignored")));
    }

    #[test]
    fn oracle_output_counts_only_nonce_lines_and_never_reads_silence_as_clean() {
        let n = "ARGHDA-ORACLE-1-2";
        let line = |c: &str, axs: &str| format!("info: {n} '{c}' depends on axioms: [{axs}]");
        let ok = [
            line("A.t", "propext"),
            line("A.u", "propext, Quot.sound"),
            format!("info: {n} count 2"),
        ]
        .join("\n");
        // Standard axioms only: proven-with-postulates (ruling 2026-12-01;
        // this expectation was `Proven` before it).
        assert_eq!(classify_oracle(&ok, n), Ok(Verdict::Postulated));
        // No axioms at all: Proven.
        let clean = [
            line("A.t", ""),
            line("A.u", ""),
            format!("info: {n} count 2"),
        ]
        .join("\n");
        assert_eq!(classify_oracle(&clean, n), Ok(Verdict::Proven));

        // The file's own output cannot pass for an audit line: without the
        // nonce, a spoofed "clean" line is ignored and the real one stands.
        let spoof = format!(
            "'A.t' depends on axioms: []\n{}\n{n} count 1",
            line("A.t", "sorryAx")
        );
        assert_eq!(classify_oracle(&spoof, n), Ok(Verdict::Admitted));

        let axiom = format!("{}\n{n} count 1", line("A.t", "A.myAxiom"));
        assert_eq!(classify_oracle(&axiom, n), Ok(Verdict::Postulated));

        // No count, a zero count, or fewer audit lines than the count: never
        // a verdict.
        assert!(classify_oracle(&line("A.t", ""), n).is_err());
        assert!(classify_oracle(&format!("{n} count 0"), n).is_err());
        let short = format!("{}\n{n} count 2", line("A.t", ""));
        assert!(classify_oracle(&short, n).is_err());
        assert!(classify_oracle("", n).is_err());
    }

    #[test]
    fn decl_names_parses_keywords_modifiers_attributes() {
        let src = "\
@[simp] theorem foo : True := trivial\n\
private def bar : Nat := 0\n\
lemma baz.qux : 1 = 1 := rfl\n\
noncomputable def qq : Nat := 0\n\
example : True := trivial\n\
-- theorem commented : ...\n\
#eval 1\n";
        let names = decl_names(src);
        assert!(names.contains(&"foo".to_string()));
        assert!(names.contains(&"bar".to_string()));
        assert!(names.contains(&"baz.qux".to_string()), "dotted names kept");
        assert!(names.contains(&"qq".to_string()), "modifier skipped");
        // `example` is anonymous → not audited; `#eval` is not a decl.
        assert!(!names.iter().any(|n| n == "example" || n == "1"));
    }

    #[test]
    fn a_standard_axiom_caps_the_status_token_at_postulated() {
        // Owner ruling 2026-12-01 (audit decision 8): a proof resting on any
        // named axiom, the standard three included, is proven-with-postulates
        // under PROOF-POLICY §5. Whether the leg counts toward a PWG grade
        // (§8.4) is a separate axis, recorded on the receipt.
        for ax in ["propext", "Classical.choice", "Quot.sound"] {
            assert_eq!(
                classify_axioms(&format!("'c' depends on axioms: [{ax}]")),
                Verdict::Postulated,
                "{ax}"
            );
        }
    }

    #[test]
    fn classify_axioms_maps_the_ground_truthed_output() {
        // The three shapes ground-truthed against Lean 4.13.0.
        assert_eq!(
            classify_axioms("'t' does not depend on any axioms"),
            Verdict::Proven
        );
        assert_eq!(
            classify_axioms("'c' depends on axioms: [propext, Classical.choice, Quot.sound]"),
            Verdict::Postulated,
            "standard axioms: proven-with-postulates (ruling 2026-12-01)",
        );
        assert_eq!(
            classify_axioms("'g' depends on axioms: [sorryAx]"),
            Verdict::Admitted
        );
        assert_eq!(
            classify_axioms("'n' depends on axioms: [Lean.ofReduceBool]"),
            Verdict::Postulated,
            "native_decide's axiom is non-standard ⇒ amber",
        );
        // Mixed: any sorryAx dominates.
        assert_eq!(
            classify_axioms("'a' depends on axioms: [propext]\n'b' depends on axioms: [sorryAx]"),
            Verdict::Admitted
        );
    }

    #[test]
    fn verdict_is_honest_about_sorry_and_the_missing_audit() {
        // A green elaboration is only Unknown without a #print axioms audit;
        // a sorry warning makes it Admitted; a failure is Error.
        assert_eq!(lean_verdict("", true), Verdict::Unknown);
        assert_eq!(
            lean_verdict("Foo.lean:1:8: warning: declaration uses 'sorry'", true),
            Verdict::Admitted
        );
        assert_eq!(lean_verdict("error: type mismatch", false), Verdict::Error);
    }

    #[test]
    fn lake_root_found_at_ancestor() {
        // A file two dirs below a lakefile resolves to the lake root; a tree
        // with no lakefile resolves to None (bare-lean fallback).
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("lakefile.toml"), "name = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("Demo")).unwrap();
        let deep = root.join("Demo/Basic.lean");
        std::fs::write(&deep, "def x : Nat := 0\n").unwrap();
        assert_eq!(lake_root(&deep, root).as_deref(), Some(root));

        let bare = tempfile::tempdir().unwrap();
        let f = bare.path().join("T.lean");
        std::fs::write(&f, "theorem t : True := trivial\n").unwrap();
        assert_eq!(lake_root(&f, bare.path()), None);
    }

    #[test]
    fn check_file_is_honest_about_availability() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("T.lean");
        std::fs::write(&f, "theorem t : 1 = 1 := rfl\n").unwrap();
        let src = crate::prover::ProofSource::new(&Lean, &f).unwrap();
        let out = Lean.check_file(&src, tmp.path()).unwrap();
        if out.available {
            // Honest verdict invariant: never fabricated. With the axioms
            // audit a clean `rfl` proof is promoted to Proven; `ok` iff
            // Proven; and the value is always one of the real states.
            assert!(matches!(
                out.verdict,
                Verdict::Proven | Verdict::Unknown | Verdict::Admitted | Verdict::Error
            ));
            assert_eq!(out.ok, out.verdict == Verdict::Proven);
        } else {
            assert_eq!(out.verdict, Verdict::Unavailable);
        }
    }
}

#[cfg(test)]
mod build_config_tests {
    use super::*;
    use crate::prover::is_proof_source;
    use std::path::Path;

    #[test]
    fn lakefile_is_build_config_not_a_proof_source() {
        assert!(is_proof_source(&Lean, Path::new("src/Demo.lean")));
        assert!(!is_proof_source(&Lean, Path::new("lakefile.lean")));
        assert!(!is_proof_source(&Lean, Path::new("sub/lakefile.lean")));
        // A module that merely contains the word is still a module.
        assert!(is_proof_source(&Lean, Path::new("Lakefile/Util.lean")));
        assert!(!is_proof_source(&Lean, Path::new("lakefile.toml")));
    }
}
