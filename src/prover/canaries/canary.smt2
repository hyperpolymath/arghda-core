; SPDX-License-Identifier: MPL-2.0
; arghda canary: a file this backend must accept (unsat). It is run only
; when a real file errors, to tell a broken environment from a failed
; proof. Its non-ASCII (⊥) tests reading Unicode; the non-ASCII
; directory it runs in tests printing it.
(declare-const p Bool)
(assert (and p (not p)))
(check-sat)
