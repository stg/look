# Surface representation drops assembly placements

Reproduced on Look upstream `8ce855e4` and the StepThumbs fork `0fb70f2`.

```console
look inspect failures/assembly-placement/surface-assembly.step --up-axis z --json
```

[The synthetic fixture](surface-assembly.step) places one triangular sheet
twice, translated by +1 mm and +5 mm on X. Expected: two instances with X
bounds `[1, 6]`. Observed: one instance at the part origin, with X bounds
`[0, 1]`. As a control, replace `MANIFOLD_SURFACE_SHAPE_REPRESENTATION` with
`SHAPE_REPRESENTATION` in entity `#132`. Both placements then resolve and the
bounds match.

`truck-stepio` does not register `MANIFOLD_SURFACE_SHAPE_REPRESENTATION` in
the shape representation table. `Table::step_assy` follows relationship `#170`
and fails to resolve `#132` with the error
`` failed to reference the geometry `shape_representation` ``. Look falls back
to tessellating the file as a flat part, discarding the occurrence transforms.
