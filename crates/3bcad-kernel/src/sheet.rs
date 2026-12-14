//! Sheet metal: bend cross-sections, joining two solids on a shared face, and the flat pattern.
//!
//! A bend's frame: x runs along the sheet towards the bend, y is the normal of the face it bends
//! towards (that face is at y = 0, the sheet fills y ∈ [-t, 0]).

use std::collections::HashMap;
use std::f64::consts::{PI, TAU};

use anyhow::{anyhow, bail, ensure, Result};
use truck_modeling::{Curve, Matrix4, Point3, Solid, Transform, Transformed};
use truck_topology::compress::CompressedEdgeIndex;

use crate::extract_solid;
use crate::operations::{ProfileRegion, ProfileSegment};
use crate::topology::{cross, dot, norm, sub, unit, EdgeCurve, Topology, P3};

/// Cross-section of a bend of `angle` radians with inside radius `r`, sheet thickness `t`, followed
/// by a straight wall of `length` (0: the bend alone). It starts on x = 0.
pub fn bend_section(r: f64, t: f64, angle: f64, length: f64) -> ProfileRegion {
    let (sin, cos) = angle.sin_cos();
    let center = [0.0, r];
    let inner = [r * sin, r - r * cos];
    let outer = [(r + t) * sin, r - (r + t) * cos];
    let tip = |p: [f64; 2]| [p[0] + length * cos, p[1] + length * sin];
    let (start_in, start_out) = ([0.0, 0.0], [0.0, -t]);
    let mut lp = vec![ProfileSegment::Arc {
        center,
        from: start_out,
        to: outer,
        ccw: true,
    }];
    if length > 0.0 {
        lp.push(ProfileSegment::Line {
            from: outer,
            to: tip(outer),
        });
        lp.push(ProfileSegment::Line {
            from: tip(outer),
            to: tip(inner),
        });
        lp.push(ProfileSegment::Line {
            from: tip(inner),
            to: inner,
        });
    } else {
        lp.push(ProfileSegment::Line { from: outer, to: inner });
    }
    lp.push(ProfileSegment::Arc {
        center,
        from: inner,
        to: start_in,
        ccw: false,
    });
    lp.push(ProfileSegment::Line {
        from: start_in,
        to: start_out,
    });
    ProfileRegion {
        outer: lp,
        holes: Vec::new(),
    }
}

/// Flat length used up by a bend (the bend allowance) measured on the neutral surface.
pub fn bend_allowance(r: f64, t: f64, k: f64, angle: f64) -> f64 {
    angle * (r + k * t)
}

/// Joins two one-shell solids that touch on one identical flat face (same corners), removing that
/// face from both. Exact, where a boolean union of touching solids is not reliable.
pub fn glue(a: &Solid, b: &Solid) -> Result<Solid> {
    let (mut ca, cb) = (a.compress(), b.compress());
    ensure!(
        ca.boundaries.len() == 1 && cb.boundaries.len() == 1,
        "the sheet must be a single shell"
    );
    let sb = &cb.boundaries[0];
    let sa = &mut ca.boundaries[0];
    let near = |p: Point3, q: Point3| (p.x - q.x).abs() + (p.y - q.y).abs() + (p.z - q.z).abs() < 1e-6;
    let find = |vs: &[Point3], p: Point3| vs.iter().position(|&q| near(p, q));

    // The corners of each face, as indices into its own shell.
    let corners = |f: &truck_topology::compress::CompressedFace<truck_modeling::Surface>, es: &[(usize, usize)]| {
        let mut v: Vec<usize> = f
            .boundaries
            .iter()
            .flatten()
            .flat_map(|i| [es[i.index].0, es[i.index].1])
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let ends_a: Vec<_> = sa.edges.iter().map(|e| e.vertices).collect();
    let ends_b: Vec<_> = sb.edges.iter().map(|e| e.vertices).collect();
    let shared = sb.faces.iter().enumerate().find_map(|(j, fb)| {
        let mut want = corners(fb, &ends_b)
            .into_iter()
            .map(|v| find(&sa.vertices, sb.vertices[v]))
            .collect::<Option<Vec<_>>>()?;
        want.sort_unstable();
        sa.faces
            .iter()
            .position(|fa| corners(fa, &ends_a) == want)
            .map(|i| (i, j))
    });
    let (ia, ib) = shared.ok_or_else(|| anyhow!("the flange does not meet a whole flat face of the sheet"))?;

    let vmap: Vec<usize> = sb
        .vertices
        .iter()
        .map(|&p| {
            find(&sa.vertices, p).unwrap_or_else(|| {
                sa.vertices.push(p);
                sa.vertices.len() - 1
            })
        })
        .collect();
    // Edges of the shared face are reused; the rest are appended.
    let on_shared: Vec<usize> = sa.faces[ia].boundaries.iter().flatten().map(|i| i.index).collect();
    let mut emap = HashMap::new();
    for (k, e) in sb.edges.iter().enumerate() {
        let ends = (vmap[e.vertices.0], vmap[e.vertices.1]);
        let same = on_shared.iter().copied().find_map(|x| {
            let have = sa.edges[x].vertices;
            (have == ends)
                .then_some((x, true))
                .or_else(|| (have == (ends.1, ends.0)).then_some((x, false)))
        });
        let to = same.unwrap_or_else(|| {
            let mut e = e.clone();
            e.vertices = ends;
            sa.edges.push(e);
            (sa.edges.len() - 1, true)
        });
        emap.insert(k, to);
    }
    for (j, f) in sb.faces.iter().enumerate() {
        if j == ib {
            continue;
        }
        let mut f = f.clone();
        for wire in &mut f.boundaries {
            for i in wire.iter_mut() {
                let (index, forward) = emap[&i.index];
                *i = CompressedEdgeIndex {
                    index,
                    orientation: i.orientation == forward,
                };
            }
        }
        sa.faces.push(f);
    }
    sa.faces.remove(ia);
    extract_solid(&ca)
}

/// `solid` moved by a column-major matrix.
// shortcut: truck does not move the curves a boolean leaves behind (the result is wrong, or hangs
// while meshing), so those are refused; lift this when truck transforms intersection curves.
pub fn moved(solid: &Solid, m: [[f64; 4]; 4]) -> Result<Solid> {
    let m = Matrix4::from_cols(m[0].into(), m[1].into(), m[2].into(), m[3].into());
    let mut c = solid.compress();
    ensure!(
        !c.boundaries
            .iter()
            .flat_map(|s| &s.edges)
            .any(|e| matches!(e.curve, Curve::IntersectionCurve(_))),
        "add the Sketched Bend before cutting holes or slots into the sheet"
    );
    for shell in &mut c.boundaries {
        shell.vertices.iter_mut().for_each(|p| *p = m.transform_point(*p));
        shell.edges.iter_mut().for_each(|e| e.curve.transform_by(m));
        shell.faces.iter_mut().for_each(|f| f.surface.transform_by(m));
    }
    extract_solid(&c)
}

/// The flat pattern of a sheet, in millimetres.
#[derive(Debug, Default)]
pub struct Flat {
    /// Cut lines: polylines (two or more points).
    pub cuts: Vec<Vec<[f64; 2]>>,
    /// Round holes: centre and radius.
    pub circles: Vec<([f64; 2], f64)>,
    /// Bend centre lines.
    pub bends: Vec<[[f64; 2]; 2]>,
}

/// Where a face of the sheet lies in the flat: `o + x·(p·u) + y·(p·v)`.
#[derive(Clone, Copy)]
struct Place {
    from: P3,
    u: P3,
    v: P3,
    o: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Place {
    fn map(&self, p: P3) -> [f64; 2] {
        let d = sub(p, self.from);
        let (a, b) = (dot(d, self.u), dot(d, self.v));
        std::array::from_fn(|i| self.o[i] + self.x[i] * a + self.y[i] * b)
    }
}

/// Unfolds the sheet of thickness `t` from its largest flat face, walking over every cylindrical
/// bend to the next flat face.
// shortcut: bends must be cylinders about straight lines tangent to both flats, and nothing is
// checked for flat parts overlapping; holes that cross a bend line are not mapped.
pub fn unfold(topo: &Topology, t: f64, k: f64) -> Result<Flat> {
    let start = (0..topo.faces.len())
        .filter(|&f| topo.faces[f].plane.is_some())
        .max_by(|&a, &b| topo.faces[a].area.total_cmp(&topo.faces[b].area))
        .ok_or_else(|| anyhow!("the sheet has no flat face"))?;
    let edges_of = |f: usize| {
        topo.edges
            .iter()
            .enumerate()
            .filter(move |(_, e)| e.sides.iter().any(|s| s.face == f))
    };
    let other = |e: usize, f: usize| topo.edges[e].sides.iter().map(|s| s.face).find(|&g| g != f);
    let normal = |f: usize| topo.faces[f].plane.map(|p| p.normal());

    let plane = topo.faces[start].plane.expect("filtered above");
    let first = Place {
        from: plane.origin,
        u: plane.x,
        v: plane.y,
        o: [0.0; 2],
        x: [1.0, 0.0],
        y: [0.0, 1.0],
    };
    let mut flat = Flat::default();
    let mut seen = vec![false; topo.faces.len()];
    seen[start] = true;
    let mut queue = vec![(start, first)];
    let mut curved: Vec<Vec<[f64; 2]>> = Vec::new();
    while let Some((f, place)) = queue.pop() {
        let n = normal(f).expect("only flat faces are queued");
        let mut hinges = Vec::new();
        for (e, edge) in edges_of(f) {
            let Some(c) = other(e, f) else { continue };
            let Some((axis_at, axis, radius)) = topo.faces[c].cylinder else {
                continue;
            };
            let EdgeCurve::Line { a, b } = edge.curve else { continue };
            // A bend leaves the flat along a line parallel to its axis, tangent to it.
            let along = unit(sub(b, a));
            let off = sub(a, axis_at);
            let radial = sub(off, along.map(|x| x * dot(off, along)));
            if dot(unit(axis), along).abs() < 1.0 - 1e-6 || dot(unit(radial), n).abs() < 1.0 - 1e-4 {
                continue;
            }
            // The flat on the far side: tangent to the same cylinder, facing the matching way.
            let inside = dot(radial, n) < 0.0;
            let far = edges_of(c).find_map(|(e2, edge2)| {
                let g = other(e2, c)?;
                let EdgeCurve::Line { a: a2, b: b2 } = edge2.curve else {
                    return None;
                };
                (g != f && normal(g).is_some() && dot(unit(sub(b2, a2)), along).abs() > 1.0 - 1e-6)
                    .then_some((g, e2, a2))
            });
            let Some((g, far_edge, a2)) = far else { continue };
            hinges.push(e);
            if seen[g] {
                continue;
            }
            seen[g] = true;
            let turn = dot(n, normal(g).expect("checked above")).clamp(-1.0, 1.0).acos();
            ensure!(turn > 1e-6 && turn < PI, "a bend must turn between 0 and 180 degrees");
            // Bend allowance on the neutral surface, `k` of the thickness out from the inside.
            let neutral = if inside { radius + k * t } else { radius - (1.0 - k) * t };
            let ba = turn * neutral;
            // Directions out of this face and into the next one, square to the hinge.
            let into = |e: usize, face: usize| {
                let s = topo.edges[e]
                    .sides
                    .iter()
                    .find(|s| s.face == face)
                    .expect("edge of face");
                unit(sub(s.inward, along.map(|x| x * dot(s.inward, along))))
            };
            let out = into(e, f).map(|x| -x);
            let (p0, p1) = (place.map(a), place.map(b));
            let q = place.map([a[0] + out[0], a[1] + out[1], a[2] + out[2]]);
            let out2 = [q[0] - p0[0], q[1] - p0[1]];
            let len = dot(sub(b, a), along);
            let along2 = [(p1[0] - p0[0]) / len, (p1[1] - p0[1]) / len];
            let next = Place {
                from: std::array::from_fn(|i| a2[i] + along[i] * dot(sub(a, a2), along)),
                u: along,
                v: into(far_edge, g),
                o: [p0[0] + out2[0] * ba, p0[1] + out2[1] * ba],
                x: along2,
                y: out2,
            };
            // The bend's two free sides, and its centre line.
            let step = |p: [f64; 2], s: f64| [p[0] + out2[0] * s, p[1] + out2[1] * s];
            flat.cuts.push(vec![p0, step(p0, ba)]);
            flat.cuts.push(vec![p1, step(p1, ba)]);
            flat.bends.push([step(p0, ba / 2.0), step(p1, ba / 2.0)]);
            queue.push((g, next));
        }
        for (e, edge) in edges_of(f) {
            // Bend hinges are not cut, nor is the hinge back to the face we came from.
            let bend = other(e, f).is_some_and(|c| {
                topo.faces[c].cylinder.is_some()
                    && matches!(edge.curve, EdgeCurve::Line { .. })
                    && normal_matches(topo, c, edge.points[0], n)
            });
            if bend || hinges.contains(&e) {
                continue;
            }
            match edge.curve {
                EdgeCurve::Line { a, b } => flat.cuts.push(vec![place.map(a), place.map(b)]),
                _ => curved.push(edge.points.iter().map(|&p| place.map(p)).collect()),
            }
        }
    }
    split_circles(curved, &mut flat);
    if flat.cuts.is_empty() && flat.circles.is_empty() {
        bail!("there is nothing to flatten");
    }
    Ok(flat)
}

/// Sorts the curved cuts: pieces that close a whole circle become one, the rest stay polylines.
/// The fit is loose because the rim a boolean leaves is only close to a circle.
fn split_circles(curved: Vec<Vec<[f64; 2]>>, flat: &mut Flat) {
    // Centre, radius, angle covered and the pieces on it.
    type Rim = ([f64; 2], f64, f64, Vec<Vec<[f64; 2]>>);
    let mut found: Vec<Rim> = Vec::new();
    for points in curved {
        let Some((c, r)) = fit_circle(&points) else {
            flat.cuts.push(points);
            continue;
        };
        let swept: f64 = points
            .windows(2)
            .map(|w| {
                let (a, b) = ([w[0][0] - c[0], w[0][1] - c[1]], [w[1][0] - c[0], w[1][1] - c[1]]);
                (a[0] * b[1] - a[1] * b[0]).abs().atan2(a[0] * b[0] + a[1] * b[1])
            })
            .sum();
        let same = found
            .iter_mut()
            .find(|g| (g.0[0] - c[0]).hypot(g.0[1] - c[1]) < 1e-2 && (g.1 - r).abs() < 1e-2);
        match same {
            Some(g) => {
                g.2 += swept;
                g.3.push(points);
            }
            None => found.push((c, r, swept, vec![points])),
        }
    }
    for (c, r, swept, pieces) in found {
        if swept > TAU - 1e-2 {
            flat.circles.push((c, r));
        } else {
            flat.cuts.extend(pieces);
        }
    }
}

/// The circle through three spread points, if all of them lie on it.
fn fit_circle(points: &[[f64; 2]]) -> Option<([f64; 2], f64)> {
    let n = points.len();
    if n < 4 {
        return None;
    }
    let (p, q, r) = (points[0], points[n / 3], points[2 * n / 3]);
    let (u, v) = ([q[0] - p[0], q[1] - p[1]], [r[0] - p[0], r[1] - p[1]]);
    let d = 2.0 * (u[0] * v[1] - u[1] * v[0]);
    if d.abs() < 1e-9 {
        return None;
    }
    let (uu, vv) = (u[0] * u[0] + u[1] * u[1], v[0] * v[0] + v[1] * v[1]);
    let c = [p[0] + (v[1] * uu - u[1] * vv) / d, p[1] + (u[0] * vv - v[0] * uu) / d];
    let radius = (p[0] - c[0]).hypot(p[1] - c[1]);
    points
        .iter()
        .all(|x| ((x[0] - c[0]).hypot(x[1] - c[1]) - radius).abs() < 1e-3)
        .then_some((c, radius))
}

/// Whether the cylinder `face` is tangent to a flat of normal `n` at `p`.
fn normal_matches(topo: &Topology, face: usize, p: P3, n: P3) -> bool {
    topo.faces[face].cylinder.is_some_and(|(at, axis, _)| {
        let axis = unit(axis);
        let off = sub(p, at);
        let radial = sub(off, axis.map(|x| x * dot(off, axis)));
        norm(cross(unit(radial), n)) < 1e-2
    })
}

#[cfg(test)]
mod circle_tests {
    #[test]
    fn a_slightly_uneven_rim_in_two_halves_is_still_a_circle() {
        let half = |from: f64| {
            (0..=12)
                .map(|i| {
                    let a = from + std::f64::consts::PI * f64::from(i) / 12.0;
                    let r = 2.0 + 1e-5 * f64::from(i % 3);
                    [8.0 + r * a.cos(), 15.0 + r * a.sin()]
                })
                .collect::<Vec<_>>()
        };
        let mut flat = super::Flat::default();
        super::split_circles(vec![half(0.0), half(std::f64::consts::PI)], &mut flat);
        assert_eq!((flat.circles.len(), flat.cuts.len()), (1, 0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{boolean, operations, Plane};

    /// A 40 × 30 × 2 plate with a 90° flange (radius 3, wall 10) on its x = 40 end.
    fn bent() -> Solid {
        let plate = operations::extrude_polygon(&[[0.0, 0.0], [40.0, 0.0], [40.0, 30.0], [0.0, 30.0]], 2.0).unwrap();
        // x = +X, y = +Z, so the normal (x × y) is -Y: the prism starts at y = 30.
        let frame = Plane {
            origin: [40.0, 30.0, 2.0],
            x: [1.0, 0.0, 0.0],
            y: [0.0, 0.0, 1.0],
        };
        let flange = operations::extrude(&[bend_section(3.0, 2.0, PI / 2.0, 10.0)], 30.0, &frame).unwrap();
        glue(&plate, &flange[0]).unwrap()
    }

    #[test]
    fn a_glued_flange_has_the_exact_volume() {
        let v = boolean::volume(&bent()).unwrap();
        let expected = 40.0 * 30.0 * 2.0 + 30.0 * (PI / 4.0 * (25.0 - 9.0) + 10.0 * 2.0);
        assert!((v - expected).abs() < 5.0, "{v} vs {expected}");
    }

    #[test]
    fn a_flange_unfolds_to_flat_plate_plus_allowance_plus_wall() {
        let topo = crate::topology::analyze(&bent(), 0.01);
        let flat = unfold(&topo, 2.0, 0.44).unwrap();
        let pts: Vec<[f64; 2]> = flat.cuts.iter().flatten().copied().collect();
        let size = |i: usize| {
            pts.iter().map(|p| p[i]).fold(f64::MIN, f64::max) - pts.iter().map(|p| p[i]).fold(f64::MAX, f64::min)
        };
        let ba = bend_allowance(3.0, 2.0, 0.44, PI / 2.0);
        let (mut got, mut want) = ([size(0), size(1)], [40.0 + ba + 10.0, 30.0]);
        got.sort_by(f64::total_cmp);
        want.sort_by(f64::total_cmp);
        assert!(
            (got[0] - want[0]).abs() < 1e-3 && (got[1] - want[1]).abs() < 1e-3,
            "{got:?} vs {want:?}"
        );
        assert_eq!(flat.bends.len(), 1);
    }
}
