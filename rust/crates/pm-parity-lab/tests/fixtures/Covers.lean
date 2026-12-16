import Std
namespace Parity725
theorem cover0 {R : Type} [Lean.Grind.CommRing R]
    (m l z g u v : R) (inv : m*z = 1) (log_eq : g = z*l) :
    l = 0 - u*v*z + u*g + (m-u)*(l-v)*z + v := by
  grind
#print axioms cover0
theorem cover1 {R : Type} [Lean.Grind.CommRing R]
    (m l z g u t : R) (inv : m*z = 1) (log_eq : g = z*l) :
    l = 0 - u*t*z + u*g + (m-u)*(l-t)*z + t := by
  grind
#print axioms cover1
theorem cover2 {R : Type} [Lean.Grind.CommRing R]
    (m l z g w v : R) (inv : m*z = 1) (log_eq : g = z*l) :
    l = 0 - w*v*z + w*g + (m-w)*(l-v)*z + v := by
  grind
#print axioms cover2
theorem cover3 {R : Type} [Lean.Grind.CommRing R]
    (m l z g w t : R) (inv : m*z = 1) (log_eq : g = z*l) :
    l = 0 - w*t*z + w*g + (m-w)*(l-t)*z + t := by
  grind
#print axioms cover3
end Parity725
