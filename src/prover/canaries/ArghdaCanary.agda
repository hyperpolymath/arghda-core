-- SPDX-License-Identifier: MPL-2.0
-- arghda canary: a file this backend must accept. It is run only when a
-- real file errors, to tell a broken environment from a failed proof. Its
-- non-ASCII tests reading Unicode; the non-ASCII directory it runs in
-- tests printing it.
module ArghdaCanary where

data ⊤ : Set where
  tt : ⊤

canary : ⊤ → ⊤
canary x = x
