# Assembly-scale trim failures

Reproduced with Look `50d21daf`, Windows x64 release build. Each fixture
contains one affected face and a separate planar triangle. The triangle's
position sets the model diagonal and therefore Look's chord tolerance. It
does not touch the affected face. Source closure uncertainty is 0.001 mm.

| Fixture | Source face | Chord tolerance | Observed result |
| --- | ---: | ---: | --- |
| [Spline corner](spline-corner.stepdata) | #14731 | 0.2911 mm | `ContradictoryDualParity` on a rational spline corner with three boundary edges |
| [Planar trim](planar-trim.stepdata) | #20188 | 0.2944 mm | `ContradictoryDualParity` on a plane bounded by two rational arcs with a rectangular hole |

Moving the separate triangle from `(166, 166, 166)` to `(0, 0, 0)` with its
size unchanged restores both faces. The affected geometry is identical in
the two runs. Standalone component originals render at their own scale. The
standalone terminal block also rejects a different pin face with the same
diagnostic when included at assembly scale.

```console
python failures/toadcore-trims/check.py --look-exe target/release/look
```
