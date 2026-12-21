# Macros, stress analysis and rendering

These are libraries and a command line for now; none has a button in the app yet.

## Macros

`3bcad-script macro.rhai` runs a [Rhai](https://rhai.rs) script. Scripts build parts through the same
feature history as the app, so `p.save("part.3bcad")` opens in 3BCAD with its feature tree.

| Function | What it does |
| --- | --- |
| `new_part(name)` | A new part. |
| `p.sketch_rect(plane, w, h)` | A rectangle from the origin on `"top"`, `"front"` or `"right"`; returns the sketch. |
| `p.sketch_circle(plane, x, y, r)` | A circle; returns the sketch. |
| `p.extrude(sketch, depth)`, `p.cut(sketch, depth)` | Add or remove material; returns the feature. |
| `p.volume()`, `p.bodies()` | mm³ and the number of bodies. |
| `p.save(path)`, `p.export_stl(path)`, `p.render_png(path, w, h, samples)` | Write the part. |

Mistakes (an unknown plane, a feature that fails to build) stop the script with a message. Examples are in
`macros/`. Plugins loaded at run time (WASM) are not included.

## Stress analysis

`threebcad_fea::solve(mesh, size, &Study)` cuts the part into tetrahedra (cubes of `size` mm, six tets
each), holds the nodes a fixture selects, spreads each load over the nodes it selects, and solves the linear
static problem. Units are mm, N and MPa. `Result3::plot_ply()` colours the skin by Von Mises stress.

A steel bar 40 × 10 × 10 mm pulled with 1000 N stretches 0.002 mm and shows 10 MPa, as hand calculation says.
The staircase surface of the voxel mesh makes curved and slanted faces stiffer than the part: treat results
near them as estimates.

## Path tracing

`threebcad_render::pathtrace` renders triangles with matte or metallic materials, lit by a plain sky or an
equirectangular `.hdr` image (Z up), to PNG. It runs on the CPU over all cores. The GPU (wgpu) version the
roadmap asks for is not written yet.
