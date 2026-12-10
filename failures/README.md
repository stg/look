# Reduced failure cases

Unless stated otherwise, reproduced with Look `daa3577`, Rust 1.96.1,
release build, Windows x64.
The fixtures contain only the implicated geometry and its dependencies.

The STEP fixes cover surface assembly placement, spline endpoints in cases 01
and 02, both hyperbola hangs, the oversized cone, and all five reduced triangle
fans. The table and reproduction commands below record the original failures.
The fixed cases have Rust regressions in `tests/assembly.rs`, `tests/step.rs`,
`tests/step_mesh.rs`, and `tests/step_mesh_fans.rs`.

| Finding | Cases | Evidence |
| --- | --- | --- |
| Spline endpoint conversion rejects vertices on the source curve | 01, 02, 05 | [Endpoint checks and face losses](geometric-output/README.md#endpoint-conversion) |
| Edge rejected despite original closure uncertainty | 06 | [One-face reproduction with inch units](geometric-output/README.md#endpoint-conversion) |
| Bounded cone produces an oversized mesh | 03 | [Source and compiled bounds](geometric-output/README.md#cone-bounds) |
| Large triangle fans violate chord tolerance | 04, 05, 08, 09, 10 | [Measured surface deviation](geometric-output/README.md#triangle-fans) |
| Independent parity failure | 02-parity | [Lost face diagnostic](geometric-output/README.md#other-findings) |
| Source edge discrepancies | 04 edge, 07 | [Source checks and controls](geometric-output/README.md#other-findings) |
| Assembly-scale trimming dropped a spline corner and a planar face with a hole. Fixed in `10f9f434` | Spline corner, planar trim | [Two-face reproductions](toadcore-trims/README.md) |
| Hyperbola conversion fails to terminate | A, B | [Minimal edges and solver findings](hyperbola-nearest-parameter/README.md) |
| Surface representation drops assembly placements | Surface assembly | [Two occurrences and a one-entity control](assembly-placement/README.md) |

From the checkout root, with Rust/Cargo and Python 3:

```console
python failures/check.py
python failures/check.py --tools failures/out/tools.json --render
```

The first command builds matching probes and runs CPU checks. The second adds
GPU-rendered examples. Each probe has a 2–10 second deadline; exit 0 means the
documented observations were reproduced. Logs and images go to `failures/out/`.
For an MSVC build configured with `+crt-static`, add `--static-crt` when building
the probes. Add `--numerical` for the independent endpoint calculations
(NumPy/SciPy required).
