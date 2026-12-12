## Verifier image hand-off

| field | value |
| :--- | :--- |
| baseline kind | `project` |
| baseline_id | `98ee76b6fe7d38183beb6c8b634f40fa4949d742ded61bc633a28b832c81f4de` |
| lean toolchain | `leanprover/lean4:v4.36.0-rc1` |
| project revision | `bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb` |
| lake manifest sha256 | `aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa` |
| runtime tier | `heavy` |
| dockerfile sha256 | `ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff` |
| probes | `math`=[Mathlib], `std`=[Std, Init] |

| role | image |
| :--- | :--- |
| l1 | `example.org/lean@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc` |
| l2 | `example.org/heavy@sha256:1111111111111111111111111111111111111111111111111111111111111111` |
| modules | `example.org/modules@sha256:2222222222222222222222222222222222222222222222222222222222222222` |

The digests above are hand-off metadata only. The Worker runs inside the
image and never receives a digest in its argv; authorization comes from the
reported tier plus the admission probes.

| arch | digest |
| :--- | :--- |
| amd64 | `sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee` |
| arm64 | `sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd` |
