# Assembly-scale trim failures

Reproduced with Look `50d21daf` and corrected in `10f9f434`. Each fixture
contains one affected face and a separate planar triangle. The triangle's
position sets the model diagonal and therefore Look's chord tolerance. It
does not touch the affected face. Source closure uncertainty is 0.001 mm.

| Fixture | Source face | Chord tolerance | Observed result |
| --- | ---: | ---: | --- |
| [Spline corner](spline-corner.stepdata) | #14731 | 0.2911 mm | Extrapolated inverse roots on a closed spline created overlapping synthetic seams |
| [Planar trim](planar-trim.stepdata) | #20188 | 0.2944 mm | Coarse chords of two rational semicircles crossed a rectangular hole |

Both returned `ContradictoryDualParity` at assembly scale and rendered
when the separate triangle was moved to the origin. Open Cascade meshed
both source trims at assembly scale, measuring areas of 0.003927 mm² and
1.126907 mm². The standalone terminal block reproduced the planar failure
on another pin at the same tolerance.

```console
python failures/toadcore-trims/check.py --look-exe target/release/look
```
