// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! Prover/solver backend abstraction — the seam that makes arghda
//! prover-parametric.
//!
//! ArghDA never proves anything itself; a [`Backend`] is a thin, honest
//! adapter over an external tool. Two interaction models are unified here:
//! *assistants* (typecheck a file → exit code is the verdict) and *solvers*
//! (feed a query → parse `sat`/`unsat`/`unknown`). Both map their real,
//! observed result into a common [`Verdict`].
//!
//! Hard rule (owner directive + AGENTIC.a2ml): a backend NEVER reports a
//! verdict the tool did not emit. [`Backend::check_file`] derives its
//! verdict from the actual exit code / parsed output, and degrades to
//! [`Verdict::Unavailable`] when the tool is absent rather than pretending
//! success. This is the module boundary where that honesty is enforced.
//!
//! Everything backend-neutral — the four-state machine (`workspace`), the
//! DAG builder (`dag`), content-hash invalidation (`proven`), and the
//! cycle-safe reachability walk (`graph::transitive_imports`) — consumes
//! `&dyn Backend` and inherits cycle safety for free.

use crate::lint::{LintRule, RuleConfig};
use anyhow::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

pub mod agda;
pub mod canary;
pub mod idris2;
pub mod isabelle;
pub mod lean;
pub mod mizar;
pub mod rocq;
pub mod smt;

pub use canary::{check_with_canary, Canary};

pub use agda::{Agda, AgdaCubical};
pub use idris2::Idris2;
pub use isabelle::Isabelle;
pub use lean::Lean;
pub use mizar::Mizar;
pub use rocq::Coq;
pub use smt::Smt;

/// The two backend interaction models.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    /// A proof assistant: typecheck a source file; the exit code is the
    /// verdict (Agda, Idris2, Lean4, Coq/Rocq, Isabelle, Mizar).
    Assistant,
    /// A solver: feed a query and parse `sat`/`unsat`/`unknown` (Z3, CVC5).
    Solver,
}

/// The common verdict both interaction models map into.
///
/// Only [`Verdict::Proven`] is "green". `Admitted`/`Postulated` are amber —
/// a goal *stated* but not discharged — and must never be counted as proof
/// (this is exactly the silent-failure class the linter and the estate's
/// proof-drift work name). `Refuted`/`Unknown` are the solver outcomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Assistant exited 0, or solver returned `unsat` (VC discharged).
    Proven,
    /// Solver returned `sat` — a counterexample/model exists.
    Refuted,
    /// Solver returned `unknown`, or the run timed out.
    Unknown,
    /// The tool ran, but the artefact contains an admitted goal.
    Admitted,
    /// The tool ran, but the artefact contains a postulate/axiom.
    Postulated,
    /// The tool ran and errored (type error, parse error, …).
    Error,
    /// The tool was not found / could not be executed.
    Unavailable,
    /// The tool ran (or was asked to run) but could not judge the proof: the
    /// file is not one the backend reads, or the run stopped on its
    /// environment (an import or library it cannot find) before checking
    /// anything. Not a proof failure, and never evidence for one: it fails
    /// closed and never yields a receipt. Name ruled by the owner on
    /// 2026-11-30 (audit decision 4).
    Environment,
}

/// The result of a [`Backend::check_file`] invocation.
///
/// A superset of the old `AgdaOutcome`: it keeps the raw process facts
/// (`available`, `exit_code`, `ok`, `output_tail`) and adds the backend
/// `kind` plus the mapped [`Verdict`], so a caller sees both what the tool
/// literally did and how arghda classifies it.
#[derive(Clone, Debug, Serialize)]
pub struct Outcome {
    /// Whether the tool binary was found and executed.
    pub available: bool,
    /// Process exit code, if the process ran.
    pub exit_code: Option<i32>,
    /// `true` iff this raw backend [`Outcome::verdict`] is
    /// [`Verdict::Proven`]; a solver is `ok` on `unsat`. It describes the
    /// backend result only, before lint caps, and the backends classify
    /// differently:
    ///
    /// * Lean reads the tool's own output. A clean elaboration is only
    ///   `Unknown` until a `#print axioms` audit runs; if the audit cannot run
    ///   it stays `Unknown`, never `Proven`. `sorry` in the output, or
    ///   `sorryAx` in the audit, makes it `Admitted`; any other axiom outside
    ///   the standard three (`propext`, `Classical.choice`, `Quot.sound`)
    ///   makes it `Postulated`. A file whose audit shows only those three is
    ///   `Proven` and `ok`.
    /// * Coq and Isabelle scan the *source* after a successful run (for
    ///   `Admitted`, `sorry`, axioms and the like).
    /// * Agda and Idris2 read only the exit status. A file the tool accepts
    ///   despite an Idris2 `?hole`, or a postulate in a non-`--safe` Agda
    ///   file, is `Proven` and `ok` here. `arghda check` handles these through
    ///   the lint pack: an unjustified postulate is a hard block (`rejected`),
    ///   and a hole is capped at `admitted` (`reason::cap_by_lints`).
    pub ok: bool,
    /// Last few lines of combined stdout+stderr (for surfacing errors).
    pub output_tail: String,
    /// Which interaction model produced this outcome.
    pub kind: BackendKind,
    /// The verdict derived *only* from the tool's actual output.
    pub verdict: Verdict,
}

impl Outcome {
    /// The tool was not found on `PATH`; the graceful-degradation form.
    pub fn unavailable(kind: BackendKind) -> Self {
        Self {
            available: false,
            exit_code: None,
            ok: false,
            output_tail: String::new(),
            kind,
            verdict: Verdict::Unavailable,
        }
    }

    /// The tool could not judge the file (see [`Verdict::Environment`]).
    pub fn environment(kind: BackendKind, why: impl Into<String>) -> Self {
        Self {
            available: true,
            exit_code: None,
            ok: false,
            output_tail: why.into(),
            kind,
            verdict: Verdict::Environment,
        }
    }
}

/// The result of probing whether a backend's tool is actually runnable —
/// the honest input to `arghda doctor`.
#[derive(Clone, Debug, Serialize)]
pub struct Probe {
    /// The backend id (`agda`, `z3`, …).
    pub backend: String,
    /// Assistant or solver.
    pub kind: BackendKind,
    /// `true` iff the tool's binary could be executed.
    pub runnable: bool,
    /// The tool's version line, or why it is not runnable.
    pub detail: String,
}

/// Probe a tool by running `<cmd> --version`. Reports `runnable` honestly:
/// `false` only when the binary is absent / cannot be executed (never a
/// guess). `detail` is the first output line, or the reason it failed.
fn probe_tool(name: &str, kind: BackendKind, cmd: &str) -> Probe {
    probe_tool_arg(name, kind, cmd, "--version")
}

/// As [`probe_tool`], but with an explicit version-query argument — some
/// tools use a subcommand (`isabelle version`) rather than `--version`.
pub(crate) fn probe_tool_arg(name: &str, kind: BackendKind, cmd: &str, version_arg: &str) -> Probe {
    match Command::new(cmd).arg(version_arg).output() {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&out.stderr));
            let first = combined.lines().next().unwrap_or("").trim().to_string();
            Probe {
                backend: name.to_string(),
                kind,
                runnable: true,
                detail: if first.is_empty() {
                    format!("ran `{cmd} --version`")
                } else {
                    first
                },
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Probe {
            backend: name.to_string(),
            kind,
            runnable: false,
            detail: format!("`{cmd}` not found on PATH"),
        },
        Err(e) => Probe {
            backend: name.to_string(),
            kind,
            runnable: false,
            detail: format!("`{cmd}` could not run: {e}"),
        },
    }
}

/// An object-safe adapter over one external prover or solver.
///
/// Exactly the seams that used to be hardcoded to Agda live behind this
/// trait: invocation ([`Backend::check_file`]), the import-graph trio
/// ([`Backend::module_name_of`] / [`Backend::module_to_path`] /
/// [`Backend::direct_imports`]), root discovery
/// ([`Backend::discover_roots`]), and the per-language lint pack
/// ([`Backend::lint_rules`]). Solvers legitimately return empty imports and
/// no roots — isolated DAG nodes are valid.
pub trait Backend: Send + Sync {
    /// Stable identifier (`"agda"`, `"idris2"`, `"z3"`, …).
    fn name(&self) -> &'static str;

    /// Assistant or solver.
    fn kind(&self) -> BackendKind;

    /// Source-file extensions this backend claims, without the dot
    /// (`["agda"]`, `["smt2"]`).
    fn extensions(&self) -> &'static [&'static str];

    /// File names that carry one of [`Backend::extensions`] but are build
    /// configuration, not proof modules (Lean's `lakefile.lean`). Never
    /// enumerated as modules, linted or checked. Default: none.
    fn build_config_files(&self) -> &'static [&'static str] {
        &[]
    }

    /// The tool's safe/total mode flag, if any (for `doctor` / display).
    fn safe_mode(&self) -> Option<&'static str> {
        None
    }

    /// Run the tool on `src` and return its *actual* verdict. Must degrade
    /// to [`Outcome::unavailable`] when the tool is absent rather than
    /// erroring, so the rest of the engine still works tool-less.
    fn check_file(&self, src: &ProofSource, include_root: &Path) -> Result<Outcome>;

    /// Dotted module name for `file` under `include_root`
    /// (`Ordinal/Closure.agda` → `Ordinal.Closure`). `None` if unresolvable.
    fn module_name_of(&self, file: &Path, include_root: &Path) -> Option<String>;

    /// Inverse of [`Backend::module_name_of`].
    fn module_to_path(&self, module: &str, include_root: &Path) -> PathBuf;

    /// The modules `file` imports. In-tree resolution is the caller's job;
    /// a solver with no import notion returns an empty vec.
    fn direct_imports(&self, file: &Path) -> Result<Vec<String>>;

    /// Conventional CI entry modules under `include_root` (e.g. Agda's
    /// `All.agda` / `Smoke.agda`). May be empty.
    fn discover_roots(&self, include_root: &Path) -> Vec<PathBuf>;

    /// The per-language lint pack, parameterised by operator config.
    fn lint_rules(&self, cfg: &RuleConfig) -> Result<Vec<Box<dyn LintRule>>>;

    /// The external binary this backend shells out to (`agda`, `z3`, …).
    /// May differ from [`Backend::name`] — e.g. `agda-cubical` runs `agda`.
    fn command(&self) -> &'static str;

    /// Probe whether the tool is actually runnable (for `arghda doctor`).
    /// The default runs `<command> --version`; honest — `runnable` is false
    /// only when the binary genuinely cannot be executed.
    fn probe(&self) -> Probe {
        probe_tool(self.name(), self.kind(), self.command())
    }

    /// A file this backend must accept, used by [`check_with_canary`] to
    /// tell a broken environment from a failed proof. `None` (the default)
    /// means no canary has been checked against the real tool, and an
    /// `Error` is reported as it is.
    fn canary(&self) -> Option<Canary> {
        None
    }
}

/// The default backend when none is selected: Agda, the v0.1 language.
pub fn default_backend() -> Box<dyn Backend> {
    Box::new(Agda)
}

/// A file that a backend may run its tool on: it carries one of the
/// backend's [`extensions`](Backend::extensions) and is not one of its
/// [`build_config_files`](Backend::build_config_files).
///
/// [`ProofSource::new`] is the only constructor, and
/// [`Backend::check_file`] and [`check_with_canary`] take a `ProofSource`
/// rather than a path. So no route can run a prover on a build file such as
/// Lean's `lakefile.lean`, or on a file the backend does not read, without
/// first being refused here. The value also records which backend
/// classified it, and [`check_with_canary`] refuses one classified for a
/// different backend.
///
/// ```
/// use arghda_core::prover::{Backend, Lean, NotProofSource, ProofSource};
/// use std::path::Path;
///
/// let src = ProofSource::new(&Lean, Path::new("Demo.lean")).unwrap();
/// assert_eq!(src.backend(), "lean4");
/// let _outcome = Lean.check_file(&src, Path::new("."));
/// assert_eq!(
///     ProofSource::new(&Lean, Path::new("lakefile.lean")),
///     Err(NotProofSource::BuildConfig)
/// );
/// ```
///
/// That example also keeps the two `compile_fail` examples below honest: if
/// these paths stopped resolving, it would fail, so they cannot pass for the
/// wrong reason.
///
/// The fields are private, so code outside this module cannot forge one:
///
/// ```compile_fail
/// use arghda_core::prover::ProofSource;
/// let forged = ProofSource { path: "lakefile.lean".into(), backend: "lean4" };
/// ```
///
/// and a bare path no longer type-checks where a tool would run:
///
/// ```compile_fail
/// use arghda_core::prover::{Backend, Lean};
/// use std::path::Path;
/// let _ = Lean.check_file(Path::new("lakefile.lean"), Path::new("."));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofSource {
    path: PathBuf,
    backend: &'static str,
}

/// Why a path is not a [`ProofSource`] for a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotProofSource {
    /// The extension is not one the backend reads, including a missing
    /// extension and literate variants it does not declare (`.lagda.md`).
    WrongExtension,
    /// A build-configuration file ([`Backend::build_config_files`]).
    BuildConfig,
}

impl ProofSource {
    /// Classify `path` for `backend`. The only way to obtain a `ProofSource`.
    pub fn new(backend: &dyn Backend, path: &Path) -> Result<Self, NotProofSource> {
        let has_ext = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|e| backend.extensions().contains(&e));
        if !has_ext {
            return Err(NotProofSource::WrongExtension);
        }
        let is_config = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|n| backend.build_config_files().contains(&n));
        if is_config {
            return Err(NotProofSource::BuildConfig);
        }
        Ok(Self {
            path: path.to_path_buf(),
            backend: backend.name(),
        })
    }

    /// The file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The [`Backend::name`] it was classified for.
    pub fn backend(&self) -> &'static str {
        self.backend
    }
}

impl NotProofSource {
    /// The refusal for a build-configuration file, shared by every entry
    /// point that refuses one (`check`, `promote`, [`crate::Dispatch::run`]).
    pub fn build_config_refusal(backend: &dyn Backend, path: &Path) -> anyhow::Error {
        anyhow::anyhow!(
            "{} is {} build configuration, not a proof module; check the modules it builds instead",
            path.display(),
            backend.name()
        )
    }
}

/// Whether `path` is a proof source for `backend`; see [`ProofSource::new`].
/// Module enumeration (the import graph, `scan`) filters with this.
pub fn is_proof_source(backend: &dyn Backend, path: &Path) -> bool {
    ProofSource::new(backend, path).is_ok()
}
