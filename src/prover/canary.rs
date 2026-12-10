// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! The canary: telling a broken environment from a failed proof.
//!
//! When a tool exits with an error, the file may be wrong, or the tool may
//! be unable to work here at all: a locale that cannot read Unicode
//! sources, a damaged install, an unwritable cache. The echidna corpus run
//! (2026-11-25) hit the first case: 24 Agda files were reported `rejected`
//! when Agda could not read any of them.
//!
//! So when, and only when, a file's verdict is [`Verdict::Error`],
//! [`check_with_canary`] runs the backend on its [`Canary`], a tiny file
//! the tool must accept (owner ruling 2026-11-25: lazy, on failure). If the
//! canary is accepted, the environment works and the error stands. If the
//! canary fails too, the file's result is not a proof verdict: it becomes
//! [`Verdict::Environment`] (the tool ran, so `available` stays true, but it
//! could not judge the file; owner ruling 2026-12-01), and the output says
//! why.
//!
//! The canary result is cached per backend for the life of the process, so
//! a broken environment costs one extra run, not one per file.
//!
//! Limits, stated plainly:
//! * The canary imports nothing, so it cannot see a missing or wrong
//!   library. Such a file still reads `rejected`.
//! * An environment that fails intermittently can pass the canary and fail
//!   the file; the file then reads `rejected`, which is the old behaviour.
//! * None of this can make a result better than it was: an `Error` becomes
//!   `Error` or `Environment`, never `Proven`.

use super::{Backend, Outcome, ProofSource, Verdict};
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// A file a backend must accept: its file name (module names follow it)
/// and its source.
#[derive(Clone, Copy, Debug)]
pub struct Canary {
    pub file_name: &'static str,
    pub source: &'static str,
}

impl Canary {
    pub const AGDA: Canary = Canary {
        file_name: "ArghdaCanary.agda",
        source: include_str!("canaries/ArghdaCanary.agda"),
    };
    pub const IDRIS2: Canary = Canary {
        file_name: "ArghdaCanary.idr",
        source: include_str!("canaries/ArghdaCanary.idr"),
    };
    pub const LEAN: Canary = Canary {
        file_name: "ArghdaCanary.lean",
        source: include_str!("canaries/ArghdaCanary.lean"),
    };
    pub const ROCQ: Canary = Canary {
        file_name: "ArghdaCanary.v",
        source: include_str!("canaries/ArghdaCanary.v"),
    };
    pub const SMT: Canary = Canary {
        file_name: "canary.smt2",
        source: include_str!("canaries/canary.smt2"),
    };
    pub const MIZAR: Canary = Canary {
        file_name: "canary.miz",
        source: include_str!("canaries/canary.miz"),
    };
}

/// What the canary showed about a backend's environment.
#[derive(Clone, Debug)]
enum Health {
    /// The canary was accepted: an `Error` is a real error.
    Works,
    /// The canary was not accepted: the verdict it got, and its output.
    Broken(Verdict, String),
}

/// Run `backend` on `src`. If the verdict is [`Verdict::Error`] and the
/// backend's canary also fails, report the environment as broken instead.
///
/// Refuses a [`ProofSource`] classified for a different backend: its file
/// was accepted under another backend's extensions and build files.
pub fn check_with_canary(
    backend: &dyn Backend,
    src: &ProofSource,
    include_root: &Path,
) -> Result<Outcome> {
    anyhow::ensure!(
        src.backend() == backend.name(),
        "{} was classified as a proof source for `{}`, not `{}`",
        src.path().display(),
        src.backend(),
        backend.name()
    );
    let out = backend.check_file(src, include_root)?;
    if out.verdict != Verdict::Error {
        return Ok(out);
    }
    let Some(canary) = backend.canary() else {
        return Ok(out);
    };
    match health(backend, canary) {
        Health::Works => Ok(out),
        Health::Broken(verdict, tail) => {
            Ok(environment_failure(backend.name(), out, verdict, &tail))
        }
    }
}

/// The canary's result for `backend`, run at most once per process.
fn health(backend: &dyn Backend, canary: Canary) -> Health {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Health>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(h) = cache
        .lock()
        .ok()
        .and_then(|c| c.get(backend.name()).cloned())
    {
        return h;
    }
    let h = run_canary(backend, canary);
    if let Ok(mut c) = cache.lock() {
        c.insert(backend.name(), h.clone());
    }
    h
}

/// Write the canary into a fresh directory of its own and check it. If the
/// canary cannot even be written, the environment is broken too.
fn run_canary(backend: &dyn Backend, canary: Canary) -> Health {
    let dir = match fresh_dir() {
        Ok(d) => d,
        Err(e) => {
            return Health::Broken(
                Verdict::Error,
                format!("could not create a canary directory: {e}"),
            )
        }
    };
    // The canary sits under a non-ASCII directory name. Tools print the
    // path, so a locale that cannot encode non-ASCII output fails here as
    // it does on a real project (Agda 2.7.0.1: exit 0 under C.UTF-8, exit
    // 42 under C, for this file in this directory).
    let work = dir.join(CANARY_SUBDIR);
    let path = work.join(canary.file_name);
    let written = std::fs::create_dir(&work).and_then(|()| std::fs::write(&path, canary.source));
    let health = match written {
        Err(e) => Health::Broken(
            Verdict::Error,
            format!("could not write {}: {e}", path.display()),
        ),
        // The canary goes through the same gate as any file: every
        // backend's canary is one of its own proof sources (pinned by
        // `each_canary_is_a_proof_source_of_its_backend`).
        Ok(()) => match ProofSource::new(backend, &path) {
            Err(why) => Health::Broken(
                Verdict::Error,
                format!(
                    "canary {} is not a proof source for `{}` ({why:?})",
                    path.display(),
                    backend.name()
                ),
            ),
            Ok(src) => match backend.check_file(&src, &work) {
                Ok(o) if o.verdict == Verdict::Proven => Health::Works,
                Ok(o) => Health::Broken(o.verdict, o.output_tail),
                Err(e) => Health::Broken(Verdict::Error, format!("{e:#}")),
            },
        },
    };
    // Only the directory this function created is removed.
    let _ = std::fs::remove_dir_all(&dir);
    health
}

/// The directory the canary runs in, inside its fresh directory.
const CANARY_SUBDIR: &str = "canary-⊤";

/// A new, empty directory under the system temp dir, created here (so it
/// cannot already hold anything).
fn fresh_dir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for n in 0..16u32 {
        let dir = base.join(format!("arghda-canary-{}-{nanos}-{n}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("no free canary directory name"))
}

/// The file's outcome, restated as an environment failure.
fn environment_failure(backend: &str, out: Outcome, canary: Verdict, canary_tail: &str) -> Outcome {
    let tail = format!(
        "environment failure: {backend} also failed on its known-good canary \
         (canary verdict {canary:?}), so this file's error is not a proof \
         verdict.\n--- canary output ---\n{canary_tail}\n--- file output ---\n{}",
        out.output_tail
    );
    // `environment`, not `unavailable`: the tool ran but could not judge the
    // file, so it is not a missing tool (owner ruling 2026-12-01).
    Outcome {
        available: true,
        ok: false,
        verdict: Verdict::Environment,
        output_tail: tail,
        ..out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::{LintRule, RuleConfig};
    use crate::prover::BackendKind;

    /// A fake backend: every real file gets `file_verdict`; the canary
    /// errors only when `env_broken` is set.
    struct Fake {
        name: &'static str,
        env_broken: bool,
        file_verdict: Verdict,
        canary_runs: std::sync::atomic::AtomicUsize,
    }

    impl Fake {
        fn new(name: &'static str, env_broken: bool) -> Self {
            Self::with(name, env_broken, Verdict::Error)
        }
        fn with(name: &'static str, env_broken: bool, file_verdict: Verdict) -> Self {
            Self {
                name,
                env_broken,
                file_verdict,
                canary_runs: Default::default(),
            }
        }
    }

    impl Backend for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn kind(&self) -> BackendKind {
            BackendKind::Assistant
        }
        fn extensions(&self) -> &'static [&'static str] {
            // `v`: this fake runs the Rocq canary, which must be one of its
            // proof sources like any real backend's canary.
            &["fake", "v"]
        }
        fn check_file(&self, src: &crate::prover::ProofSource, _: &Path) -> Result<Outcome> {
            let file = src.path();
            let is_canary = file.file_name().and_then(|n| n.to_str()) == Some("ArghdaCanary.v");
            if is_canary {
                self.canary_runs
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(std::fs::read_to_string(file)?, Canary::ROCQ.source);
            }
            let verdict = match (is_canary, self.env_broken) {
                (true, true) => Verdict::Error,
                (true, false) => Verdict::Proven,
                (false, _) => self.file_verdict,
            };
            Ok(Outcome {
                available: true,
                exit_code: Some(if verdict == Verdict::Error { 1 } else { 0 }),
                ok: verdict == Verdict::Proven,
                output_tail: if verdict == Verdict::Error {
                    "boom".into()
                } else {
                    String::new()
                },
                kind: BackendKind::Assistant,
                verdict,
            })
        }
        fn module_name_of(&self, _: &Path, _: &Path) -> Option<String> {
            None
        }
        fn module_to_path(&self, m: &str, root: &Path) -> PathBuf {
            root.join(m)
        }
        fn direct_imports(&self, _: &Path) -> Result<Vec<String>> {
            Ok(vec![])
        }
        fn discover_roots(&self, _: &Path) -> Vec<PathBuf> {
            vec![]
        }
        fn lint_rules(&self, _: &RuleConfig) -> Result<Vec<Box<dyn LintRule>>> {
            Ok(vec![])
        }
        fn command(&self) -> &'static str {
            "true"
        }
        fn canary(&self) -> Option<Canary> {
            Some(Canary::ROCQ)
        }
    }

    #[test]
    fn each_canary_is_a_proof_source_of_its_backend() {
        // `health` runs a canary only through `ProofSource::new`, so a
        // canary its own backend would refuse could never vouch for it.
        use crate::prover::{Agda, AgdaCubical, Coq, Idris2, Isabelle, Lean, Mizar, Smt};
        let backends: Vec<Box<dyn Backend>> = vec![
            Box::new(Agda),
            Box::new(AgdaCubical),
            Box::new(Idris2),
            Box::new(Lean),
            Box::new(Coq),
            Box::new(Isabelle),
            Box::new(Mizar),
            Box::new(Smt::z3()),
            Box::new(Smt::cvc5()),
        ];
        for b in &backends {
            if let Some(c) = b.canary() {
                assert!(
                    ProofSource::new(b.as_ref(), Path::new(c.file_name)).is_ok(),
                    "{}: canary {} is not one of its proof sources",
                    b.name(),
                    c.file_name
                );
            }
        }
    }

    #[test]
    fn a_source_classified_for_another_backend_is_refused() {
        // Classified under Lean's rules, then handed to another backend:
        // refused before that backend's tool (or canary) runs.
        let lean = ProofSource::new(&crate::prover::Lean, Path::new("Demo.lean")).unwrap();
        let b = Fake::with("other-backend", false, Verdict::Proven);
        let err = check_with_canary(&b, &lean, Path::new(".")).unwrap_err();
        assert!(
            format!("{err}").contains("proof source for `lean4`, not `other-backend`"),
            "{err}"
        );
        assert_eq!(runs(&b), 0);
    }

    fn runs(f: &Fake) -> usize {
        f.canary_runs.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[test]
    fn only_an_error_runs_the_canary() {
        // Every other verdict passes through untouched, even with a broken
        // environment, and the canary never runs.
        for (i, v) in [
            Verdict::Proven,
            Verdict::Refuted,
            Verdict::Unknown,
            Verdict::Admitted,
            Verdict::Postulated,
            Verdict::Unavailable,
        ]
        .into_iter()
        .enumerate()
        {
            let names = ["p0", "p1", "p2", "p3", "p4", "p5"];
            let b = Fake::with(names[i], true, v);
            let out = check_with_canary(
                &b,
                &ProofSource::new(&b, Path::new("f.fake")).unwrap(),
                Path::new("."),
            )
            .unwrap();
            assert_eq!(out.verdict, v);
            assert_eq!(runs(&b), 0, "{v:?}");
        }
    }

    #[test]
    fn an_error_in_a_working_environment_stands() {
        let b = Fake::new("fake-works", false);
        let out = check_with_canary(
            &b,
            &ProofSource::new(&b, Path::new("bad.fake")).unwrap(),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(out.verdict, Verdict::Error);
        assert!(out.available);
        assert_eq!(out.output_tail, "boom");
        assert_eq!(runs(&b), 1);
    }

    #[test]
    fn an_error_in_a_broken_environment_is_environment_and_runs_the_canary_once() {
        // Was `Unavailable` with `available: false` until the owner ruling of
        // 2026-12-01 (audit decision 10).
        let b = Fake::new("fake-broken", true);
        for _ in 0..3 {
            let out = check_with_canary(
                &b,
                &ProofSource::new(&b, Path::new("bad.fake")).unwrap(),
                Path::new("."),
            )
            .unwrap();
            assert_eq!(out.verdict, Verdict::Environment);
            assert!(out.available && !out.ok);
            assert_eq!(out.exit_code, Some(1), "the file's own exit code is kept");
            assert!(out
                .output_tail
                .starts_with("environment failure: fake-broken"));
            assert!(out.output_tail.contains("--- file output ---\nboom"));
        }
        assert_eq!(runs(&b), 1, "cached for the process");
    }

    #[test]
    fn a_broken_environment_reads_environment_not_a_missing_tool() {
        // Owner ruling 2026-12-01 (audit decision 10): when the canary shows
        // the environment is broken, the verdict is `environment`, and the
        // tool counts as present (it ran; it could not judge), so `check`
        // and `reason` do not treat it as a missing tool.
        let b = Fake::new("fake-broken-env", true);
        let out = check_with_canary(
            &b,
            &ProofSource::new(&b, Path::new("bad.fake")).unwrap(),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(out.verdict, Verdict::Environment);
        assert!(out.available, "the tool ran; it is not missing");
        assert!(!out.ok);
    }

    #[test]
    fn canary_sources_carry_their_file_names_module() {
        // Module names must match file names for Agda and Idris2.
        assert!(Canary::AGDA.source.contains("module ArghdaCanary where"));
        assert!(Canary::IDRIS2.source.contains("module ArghdaCanary"));
        // Each canary holds non-ASCII text (reading Unicode) except Mizar,
        // whose articles
        // are ASCII, so a broken locale trips it.
        for c in [
            Canary::AGDA,
            Canary::IDRIS2,
            Canary::LEAN,
            Canary::ROCQ,
            Canary::SMT,
        ] {
            assert!(!c.source.is_ascii(), "{}", c.file_name);
        }
    }
}
