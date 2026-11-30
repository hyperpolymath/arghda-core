namespace Arghda
inductive Lvl where
  | a
  | b
  deriving DecidableEq, Repr

def Lvl.val : Lvl → Nat
  | .a => 1
  | .b => 2

theorem Lvl.val_pos (l : Lvl) : 0 < l.val := by
  cases l <;> decide

private theorem hidden (n : Nat) : n + 0 = n := rfl
end Arghda
