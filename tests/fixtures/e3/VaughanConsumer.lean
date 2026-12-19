import GoldbachCircleToolkit.VaughanHeathBrownKitCore

open scoped BigOperators
open ArithmeticFunction
open scoped ArithmeticFunction
open scoped zeta
open scoped Moebius
open GoldbachCircleToolkit.VaughanHeathBrownKitCore

namespace E3VaughanConsumer

theorem vaughan_identity_consumer (U V : Nat) :
    (Λ : ArithmeticFunction Real) =
      trunc V (Λ : ArithmeticFunction Real)
        + trunc U (μ : ArithmeticFunction Real) * ArithmeticFunction.log
        - (trunc U (μ : ArithmeticFunction Real) * trunc V (Λ : ArithmeticFunction Real))
            * (ζ : ArithmeticFunction Real)
        + (((μ : ArithmeticFunction Real) - trunc U (μ : ArithmeticFunction Real))
            * ((Λ : ArithmeticFunction Real) - trunc V (Λ : ArithmeticFunction Real)))
            * (ζ : ArithmeticFunction Real) :=
  vaughan_identity U V

theorem vaughan_finite_sum_three :
    (∑ n ∈ Finset.Icc 1 3, (Λ : ArithmeticFunction Real) n * (n : Real)) =
      vaughanShortTerm 2 3 (fun n => (n : Real)) +
        vaughanTypeISum 1 3 (fun n => (n : Real)) -
        vaughanTypeI2Sum 1 2 3 (fun n => (n : Real)) +
        vaughanTypeIISum 1 2 3 (fun n => (n : Real)) := by
  exact vaughan_finite_sum (fun n => (n : Real)) 3 1 2

end E3VaughanConsumer
