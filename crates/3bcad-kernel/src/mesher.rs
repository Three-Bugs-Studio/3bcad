//! B-Rep -> triangles. truck's tessellator is chord-tolerance driven, so curved
//! faces get more triangles where they bend most (round holes stay round).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use truck_meshalgo::prelude::*;
use truck_modeling::{Face, Shell, Solid};

use crate::solid::Plane;

/// Triangles that remember their B-Rep face, plus B-Rep edges and vertices, for display and picking.
#[derive(Clone, Debug, Default)]
pub struct RenderMesh {
    /// Flat triangle list (three entries per triangle).
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    /// Face index (into `faces`) of each entry of `positions`.
    pub face_of: Vec<u32>,
    /// One entry per B-Rep face: its plane when the face is planar.
    pub faces: Vec<Option<Plane>>,
    /// One polyline per B-Rep edge.
    pub edges: Vec<Vec<[f32; 3]>>,
    pub vertices: Vec<[f32; 3]>,
}

/// Welded, indexed triangle mesh for printing (STL / 3MF).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PrintMesh {
    pub vertices: Vec<[f64; 3]>,
    pub triangles: Vec<[usize; 3]>,
    /// The B-Rep face (index as in `RenderMesh::faces`) of each triangle; empty for meshes not
    /// made from a solid.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub face_of: Vec<u32>,
}

fn f32x3(v: [f64; 3]) -> [f32; 3] {
    v.map(|c| c as f32)
}

/// `tol` is the max distance (model units) between mesh and true surface.
pub fn render_mesh(solid: &Solid, tol: f64) -> RenderMesh {
    let meshed = solid.robust_triangulation(tol);
    let mut out = RenderMesh::default();
    for face in meshed.face_iter() {
        let index = out.faces.len() as u32;
        let Some(mut poly) = face.surface() else {
            out.faces.push(None);
            continue;
        };
        if !face.orientation() {
            poly.invert();
        }
        let (pos, nor) = (poly.positions(), poly.normals());
        let mut normal: Option<Vector3> = None;
        let mut planar = true;
        for tri in poly.faces().triangle_iter() {
            let p = tri.map(|v| pos[v.pos]);
            let flat = (p[1] - p[0]).cross(p[2] - p[0]);
            if flat.magnitude2() > 0.0 {
                let flat = flat.normalize();
                match normal {
                    None => normal = Some(flat),
                    Some(n) => planar &= n.dot(flat) > 1.0 - 1e-9,
                }
            }
            let flat = if flat.magnitude2() > 0.0 {
                flat.normalize()
            } else {
                Vector3::unit_z()
            };
            for (v, pt) in tri.iter().zip(p) {
                out.positions.push(f32x3(pt.into()));
                out.normals.push(f32x3(v.nor.map_or(flat, |i| nor[i]).into()));
                out.face_of.push(index);
            }
        }
        let plane = match (planar, normal, pos.first()) {
            (true, Some(n), Some(&o)) => Some(Plane::from_origin_normal(o.into(), n.into())),
            _ => None,
        };
        out.faces.push(plane);
    }
    let mut seen = HashSet::new();
    for edge in meshed.edge_iter() {
        if seen.insert(edge.id()) {
            out.edges
                .push(edge.curve().0.iter().map(|&p| f32x3(p.into())).collect());
        }
    }
    let mut seen = HashSet::new();
    for v in meshed.vertex_iter() {
        if seen.insert(v.id()) {
            out.vertices.push(f32x3(v.point().into()));
        }
    }
    out
}

/// What `Solid::robust_triangulation` returns.
type Meshed = truck_topology::Solid<Point3, PolylineCurve<Point3>, Option<PolygonMesh>>;

/// The finest chord tolerance the angle tolerance may drive an export to (mm).
const MIN_TOL: f64 = 1e-4;

/// Watertight mesh: faces share their boundary polylines, and welding merges
/// the duplicated positions so every edge is used by exactly two triangles.
pub fn print_mesh(solid: &Solid, tol: f64) -> PrintMesh {
    welded(&solid.robust_triangulation(tol))
}

/// `print_mesh` within a chord tolerance (mm) and an angle tolerance (radians): curved faces are
/// meshed finer until no triangle spans more than `angle` of the surface's turn.
pub fn print_mesh_within(solid: &Solid, chord: f64, angle: f64) -> PrintMesh {
    let faces: Vec<_> = solid.face_iter().collect();
    let mut tol = chord;
    let mut meshed = solid.robust_triangulation(tol);
    let mut turns = face_turns(&meshed);
    // Per face, the turn and tolerance it last got straighter at; `None` once a mesh 4× finer left
    // it as bent (a cone's apex, a face truck's mesher lays off its surface): refining it would only
    // add triangles, without end.
    let mut shrank: Vec<_> = turns.iter().map(|&t| Some((t, tol))).collect();
    for _ in 0..6 {
        if tol <= MIN_TOL {
            break;
        }
        // The face that turns most steers, once it shows that meshed alone 4× finer it straightens.
        let quarter = (tol / 4.0).max(MIN_TOL);
        let steer = loop {
            let Some((f, &t)) = turns
                .iter()
                .enumerate()
                .filter(|&(f, _)| shrank[f].is_some())
                .max_by(|a, b| a.1.total_cmp(b.1))
            else {
                break None;
            };
            if t <= angle {
                break None;
            }
            let alone = turn_alone(faces[f], quarter);
            if alone < 0.9 * t {
                break Some((t, alone));
            }
            shrank[f] = None;
        };
        let Some((worst, alone)) = steer else { break };
        // A facet's turn grows with the square root of its chord deviation, so the face meshed 4×
        // finer turns about half as much. A coarse mesh can turn far more (a whole fillet in one
        // triangle): when the face straightened more than twice that, step from the finer mesh.
        tol = if alone < worst / 4.0 {
            (quarter * (angle / alone).powi(2) * 0.8).min(quarter)
        } else {
            tol * (angle / worst).powi(2) * 0.8
        }
        .max(MIN_TOL);
        meshed = solid.robust_triangulation(tol);
        turns = face_turns(&meshed);
        for (s, &t) in shrank.iter_mut().zip(&turns) {
            *s = match *s {
                Some((was, _)) if t < was => Some((t, tol)),
                // A slightly finer tolerance often leaves a face's mesh as it was.
                Some((_, at)) if tol * 4.0 > at => *s,
                _ => None,
            };
        }
    }
    welded(&meshed)
}

/// Each face's `turn` (0 for a face truck could not mesh).
fn face_turns(meshed: &Meshed) -> Vec<f64> {
    meshed
        .face_iter()
        .map(|f| f.surface().map_or(0.0, |p| turn(&p)))
        .collect()
}

/// `turn` of `face` meshed on its own at `tol`.
fn turn_alone(face: &Face, tol: f64) -> f64 {
    let meshed = Shell::from(vec![face.clone()]).robust_triangulation(tol);
    meshed
        .face_iter()
        .filter_map(|f| f.surface())
        .map(|p| turn(&p))
        .fold(0.0, f64::max)
}

/// The widest angle (radians) between the surface normals at the corners of one triangle.
fn turn(poly: &PolygonMesh) -> f64 {
    let nor = poly.normals();
    poly.faces()
        .triangle_iter()
        .filter_map(|t| {
            let n = [t[0].nor?, t[1].nor?, t[2].nor?].map(|i| nor[i].normalize());
            Some(
                (0..3)
                    .map(|k| n[k].dot(n[(k + 1) % 3]).clamp(-1.0, 1.0).acos())
                    .fold(0.0, f64::max),
            )
        })
        .fold(0.0, f64::max)
}

/// The mesh of an open surface, for display.
pub fn shell_mesh(shell: &truck_modeling::Shell, tol: f64) -> PrintMesh {
    welded(&Meshed::new_unchecked(vec![shell.robust_triangulation(tol)]))
}

fn welded(meshed: &Meshed) -> PrintMesh {
    // Face by face (as `to_polygon` merges them), so each triangle knows its face.
    let mut positions = Vec::new();
    let mut tris = Vec::new();
    for (f, face) in meshed.face_iter().enumerate() {
        let Some(mut poly) = face.surface() else { continue };
        if !face.orientation() {
            poly.invert();
        }
        let base = positions.len();
        positions.extend_from_slice(poly.positions());
        tris.extend(
            poly.faces()
                .triangle_iter()
                .map(|t| (t.map(|v| base + v.pos), f as u32)),
        );
    }
    let (vertices, remap) = weld(&positions, WELD);
    let mut out = PrintMesh {
        vertices,
        ..Default::default()
    };
    for (t, f) in tris {
        let t = t.map(|i| remap[i]);
        if t[0] != t[1] && t[1] != t[2] && t[2] != t[0] {
            out.triangles.push(t);
            out.face_of.push(f);
        }
    }
    mend(&mut out);
    out
}

/// Positions closer than this are one vertex (mm): the two faces along a curve a boolean made can
/// place its points a little more than truck's `TOLERANCE` (1e-6) apart.
const WELD: f64 = 1e-5;
/// How far a vertex may lie off a triangle's edge and still split it (mm).
const ON_EDGE: f64 = 1e-4;
/// A hole narrower than this is truck's mistake, not an opening (mm).
const SLIVER: f64 = 1e-2;

/// Closes T-junctions: truck can triangulate a flat face without some points of the curve it
/// shares with a curved face (the seam of a round boss or hole sketched on a face), so the
/// triangle along that edge is split at the points the other face has on it.
fn mend(m: &mut PrintMesh) {
    use crate::topology::{dot, norm, sub};
    for _ in 0..8 {
        let mut owner = std::collections::HashMap::new();
        for (t, tri) in m.triangles.iter().enumerate() {
            for k in 0..3 {
                owner.insert((tri[k], tri[(k + 1) % 3]), t);
            }
        }
        let mut open: Vec<(usize, usize, usize)> = owner
            .iter()
            .filter(|(&(a, b), _)| !owner.contains_key(&(b, a)))
            .map(|(&(a, b), &t)| (t, a, b))
            .collect();
        if open.is_empty() {
            return;
        }
        open.sort_unstable();
        // The open edges' ends, by x, so the ones along an edge are found without a full scan.
        let mut rim: Vec<usize> = open.iter().flat_map(|&(_, a, b)| [a, b]).collect();
        rim.sort_unstable();
        rim.dedup();
        rim.sort_by(|&i, &j| m.vertices[i][0].total_cmp(&m.vertices[j][0]));
        let mut split = HashSet::new();
        for &(t, a, b) in &open {
            if split.contains(&t) {
                continue;
            }
            let tri = m.triangles[t];
            let k = (0..3)
                .find(|&k| tri[k] == a && tri[(k + 1) % 3] == b)
                .expect("edge of t");
            let c = tri[(k + 2) % 3];
            let (pa, pb) = (m.vertices[a], m.vertices[b]);
            let ab = sub(pb, pa);
            let len = norm(ab);
            let lo = pa[0].min(pb[0]) - ON_EDGE;
            let hi = pa[0].max(pb[0]) + ON_EDGE;
            let from = rim.partition_point(|&v| m.vertices[v][0] < lo);
            let mut on: Vec<(f64, usize)> = rim[from..]
                .iter()
                .take_while(|&&v| m.vertices[v][0] <= hi)
                .filter(|&&v| v != a && v != b && v != c)
                .filter_map(|&v| {
                    let w = sub(m.vertices[v], pa);
                    let s = dot(w, ab) / len;
                    let off = norm(sub(w, ab.map(|x| x * s / len)));
                    (s > WELD && s < len - WELD && off <= ON_EDGE).then_some((s, v))
                })
                .collect();
            if on.is_empty() {
                continue;
            }
            on.sort_by(|x, y| x.0.total_cmp(&y.0));
            let chain: Vec<usize> = std::iter::once(a).chain(on.iter().map(|o| o.1)).chain([b]).collect();
            m.triangles[t] = [chain[0], chain[1], c];
            for w in chain.windows(2).skip(1) {
                m.triangles.push([w[0], w[1], c]);
                m.face_of.push(m.face_of[t]);
            }
            split.insert(t);
        }
        if split.is_empty() {
            fill_slivers(m, &open);
            return;
        }
    }
}

/// Adds or turns the flat triangles truck gets wrong where points inside a face, or of its border,
/// lie almost on a line; `open` are the open edges (triangle, from, to).
fn fill_slivers(m: &mut PrintMesh, open: &[(usize, usize, usize)]) {
    use crate::topology::{dot, norm, sub, unit};
    let mut next: std::collections::HashMap<usize, Vec<usize>> = Default::default();
    for &(_, a, b) in open {
        next.entry(a).or_default().push(b);
    }
    let mut filled = HashSet::new();
    for &(t, a, b) in open {
        // Once round the hole from its longest side a-b, if it is a hole of a few sides and flat.
        let mut hole = vec![a, b];
        while hole.len() < 9 {
            let Some([c]) = next.get(&hole[hole.len() - 1]).map(Vec::as_slice) else {
                break;
            };
            if *c == a {
                break;
            }
            hole.push(*c);
        }
        let along = unit(sub(m.vertices[b], m.vertices[a]));
        let long = norm(sub(m.vertices[b], m.vertices[a]));
        // The other corners lie beside a-b.
        let flat = hole[2..].iter().all(|&c| {
            let d = sub(m.vertices[c], m.vertices[a]);
            let s = dot(d, along);
            (0.0..=long).contains(&s) && dot(d, d) - s * s < SLIVER * SLIVER
        });
        let n = hole.len();
        let closed = next.get(&hole[n - 1]).is_some_and(|v| v.contains(&a));
        if n < 3 || !closed || !flat || filled.contains(&(a, b)) {
            continue;
        }
        for k in 1..n - 1 {
            // It can also be there the wrong way round, folded over the boundary.
            let [a, b, c] = [a, hole[k], hole[k + 1]];
            let folded = [[a, b, c], [b, c, a], [c, a, b]];
            if let Some(t) = m.triangles.iter_mut().find(|t| folded.contains(t)) {
                t.reverse();
            } else {
                m.triangles.push([b, a, c]);
                m.face_of.push(m.face_of[t]);
            }
        }
        filled.extend((0..n).map(|i| (hole[i], hole[(i + 1) % n])));
    }
}

/// Merges positions closer than `eps`: the kept positions and each input's index among them.
/// A hash grid of `eps` cells, so it stays linear (truck's own welding is quadratic, seconds on
/// a thread's mesh).
fn weld(positions: &[Point3], eps: f64) -> (Vec<[f64; 3]>, Vec<usize>) {
    use std::collections::HashMap;
    let cell = |p: &Point3| {
        [
            (p.x / eps).floor() as i64,
            (p.y / eps).floor() as i64,
            (p.z / eps).floor() as i64,
        ]
    };
    let mut grid: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
    let mut kept: Vec<[f64; 3]> = Vec::new();
    let mut remap = Vec::with_capacity(positions.len());
    for p in positions {
        let c = cell(p);
        let mut found = None;
        'search: for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    if let Some(ids) = grid.get(&[c[0] + dx, c[1] + dy, c[2] + dz]) {
                        for &i in ids {
                            let q = kept[i];
                            if (q[0] - p.x).powi(2) + (q[1] - p.y).powi(2) + (q[2] - p.z).powi(2) <= eps * eps {
                                found = Some(i);
                                break 'search;
                            }
                        }
                    }
                }
            }
        }
        let i = found.unwrap_or_else(|| {
            kept.push([p.x, p.y, p.z]);
            grid.entry(c).or_default().push(kept.len() - 1);
            kept.len() - 1
        });
        remap.push(i);
    }
    (kept, remap)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::f64::consts::PI;

    use super::*;
    use crate::operations::{extrude, extrude_circle, extrude_polygon, ProfileRegion, ProfileSegment};

    fn volume(m: &PrintMesh) -> f64 {
        m.triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| m.vertices[i]);
                (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                    + a[2] * (b[0] * c[1] - b[1] * c[0]))
                    / 6.0
            })
            .sum()
    }

    /// Closed and consistently oriented: each directed edge appears exactly once
    /// and its reverse exactly once.
    fn assert_watertight(m: &PrintMesh) {
        let mut edges = HashMap::new();
        for t in &m.triangles {
            for i in 0..3 {
                *edges.entry((t[i], t[(i + 1) % 3])).or_insert(0) += 1;
            }
        }
        for (&(a, b), &n) in &edges {
            assert_eq!(n, 1, "edge {a}-{b} used {n} times");
            assert_eq!(edges.get(&(b, a)), Some(&1), "edge {a}-{b} has no twin");
        }
    }

    #[test]
    fn box_is_watertight_with_positive_volume() {
        // Clockwise profile and negative depth both exercise the orientation fix.
        for (pts, depth) in [
            (vec![[0.0, 0.0], [10.0, 0.0], [10.0, 20.0], [0.0, 20.0]], 30.0),
            (vec![[0.0, 0.0], [0.0, 20.0], [10.0, 20.0], [10.0, 0.0]], 30.0),
            (vec![[0.0, 0.0], [10.0, 0.0], [10.0, 20.0], [0.0, 20.0]], -30.0),
        ] {
            let m = print_mesh(&extrude_polygon(&pts, depth).unwrap(), 0.01);
            assert_watertight(&m);
            assert!((volume(&m) - 6000.0).abs() < 1e-6, "volume {}", volume(&m));
        }
    }

    #[test]
    fn print_triangles_know_their_face() {
        let solid = extrude_polygon(&[[0.0, 0.0], [10.0, 0.0], [10.0, 20.0], [0.0, 20.0]], 30.0).unwrap();
        let (m, faces) = (print_mesh(&solid, 0.01), render_mesh(&solid, 0.01).faces);
        assert_eq!(m.face_of.len(), m.triangles.len());
        let mut seen = HashSet::new();
        for (t, &f) in m.triangles.iter().zip(&m.face_of) {
            let [a, b, c] = t.map(|i| Vector3::from(m.vertices[i]));
            let n = (b - a).cross(c - a).normalize();
            let face = faces[f as usize].expect("a box has flat faces").normal();
            assert!(n.dot(Vector3::from(face)) > 1.0 - 1e-9, "triangle off its face {f}");
            seen.insert(f);
        }
        assert_eq!(seen.len(), 6);
    }

    #[test]
    fn cylinder_is_watertight_and_round() {
        for depth in [10.0, -10.0] {
            let m = print_mesh(&extrude_circle([5.0, 5.0], 4.0, depth).unwrap(), 0.01);
            assert_watertight(&m);
            let exact = PI * 16.0 * 10.0;
            assert!((volume(&m) - exact).abs() / exact < 0.01, "volume {}", volume(&m));
        }
    }

    fn plate_with_hole() -> ProfileRegion {
        let sq = [[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]];
        ProfileRegion {
            outer: (0..4)
                .map(|i| ProfileSegment::Line {
                    from: sq[i],
                    to: sq[(i + 1) % 4],
                })
                .collect(),
            holes: vec![vec![ProfileSegment::Circle {
                center: [10.0, 10.0],
                radius: 6.0,
                ccw: false,
            }]],
        }
    }

    #[test]
    fn region_with_hole_on_every_plane() {
        let expected = (400.0 - PI * 36.0) * 5.0;
        for plane in [
            Plane::TOP,
            Plane::FRONT,
            Plane::RIGHT,
            Plane::from_origin_normal([1.0, 2.0, 3.0], [1.0, 1.0, 1.0]),
        ] {
            for depth in [5.0, -5.0] {
                let solids = extrude(&[plate_with_hole()], depth, &plane).unwrap();
                let m = print_mesh(&solids[0], 0.01);
                assert_watertight(&m);
                assert!(
                    (volume(&m) - expected).abs() / expected < 0.01,
                    "{plane:?} {depth}: {}",
                    volume(&m)
                );
            }
        }
        // On the Front plane the solid grows towards -Y (the plane normal).
        let solid = &extrude(&[plate_with_hole()], 5.0, &Plane::FRONT).unwrap()[0];
        let m = print_mesh(solid, 0.1);
        assert!(m.vertices.iter().all(|v| v[1] <= 1e-9 && v[1] >= -5.0 - 1e-9));
    }

    #[test]
    fn arcs_and_beziers_extrude() {
        // A D shape: a line closed by a half-circle arc, and a lens of two Bézier spans.
        let d = ProfileRegion {
            outer: vec![
                ProfileSegment::Line {
                    from: [0.0, 2.0],
                    to: [0.0, -2.0],
                },
                ProfileSegment::Arc {
                    center: [0.0, 0.0],
                    from: [0.0, -2.0],
                    to: [0.0, 2.0],
                    ccw: true,
                },
            ],
            holes: vec![],
        };
        let m = print_mesh(&extrude(&[d], 1.0, &Plane::TOP).unwrap()[0], 0.001);
        assert_watertight(&m);
        assert!((volume(&m) - PI * 2.0).abs() < 0.01, "{}", volume(&m));
        let lens = ProfileRegion {
            outer: vec![
                ProfileSegment::Bezier([[0.0, 0.0], [1.0, -1.0], [3.0, -1.0], [4.0, 0.0]]),
                ProfileSegment::Bezier([[4.0, 0.0], [3.0, 1.0], [1.0, 1.0], [0.0, 0.0]]),
            ],
            holes: vec![],
        };
        let m = print_mesh(&extrude(&[lens], 2.0, &Plane::TOP).unwrap()[0], 0.001);
        assert_watertight(&m);
        assert!(volume(&m) > 0.0);
    }

    #[test]
    fn an_angle_tolerance_rounds_out_a_coarse_cylinder() {
        let cyl = extrude_circle([0.0, 0.0], 4.0, 10.0).unwrap();
        let exact = PI * 16.0 * 10.0;
        let coarse = print_mesh_within(&cyl, 0.5, PI);
        let fine = print_mesh_within(&cyl, 0.5, 5f64.to_radians());
        assert_watertight(&fine);
        assert!(fine.triangles.len() > coarse.triangles.len());
        // 5° facets: a 72-gon, 0.13 % short of the circle.
        assert!(
            (volume(&fine) - exact).abs() / exact < 0.003,
            "volume {}",
            volume(&fine)
        );
        assert!((volume(&coarse) - exact).abs() > (volume(&fine) - exact).abs());
    }

    #[test]
    fn render_mesh_keeps_faces_edges_and_planes() {
        let solid = extrude_polygon(&[[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]], 5.0).unwrap();
        let m = render_mesh(&solid, 0.05);
        assert_eq!(m.faces.len(), 6);
        assert!(m.faces.iter().all(Option::is_some), "every box face is planar");
        assert_eq!(m.edges.len(), 12);
        assert_eq!(m.vertices.len(), 8);
        assert_eq!(m.face_of.len(), m.positions.len());
        let top = m.faces.iter().flatten().find(|p| p.normal()[2] > 0.5).unwrap();
        assert!((top.origin[2] - 5.0).abs() < 1e-9);
        // Triangles wind counter-clockwise seen from outside: the print checks rely on it.
        for t in m.positions.chunks_exact(3) {
            let [a, b, c] = [t[0], t[1], t[2]].map(|p| p.map(f64::from));
            let n = crate::topology::cross(crate::topology::sub(b, a), crate::topology::sub(c, a));
            let out = crate::topology::sub(a, [5.0, 5.0, 2.5]);
            assert!(crate::topology::dot(n, out) > 0.0);
        }

        let cyl = render_mesh(&extrude_circle([0.0, 0.0], 4.0, 10.0).unwrap(), 0.05);
        assert_eq!(
            cyl.faces.iter().filter(|f| f.is_some()).count(),
            2,
            "only the caps are planar"
        );
        assert!(cyl.faces.iter().any(Option::is_none));
    }

    #[test]
    fn a_t_junction_is_mended() {
        // A tetrahedron whose base has a point m in the middle of edge a-b that the side face
        // a-b-d does not have.
        let (a, b, c, d, m) = (0, 1, 2, 3, 4);
        let mut mesh = PrintMesh {
            vertices: vec![
                [0.0, 0.0, 0.0],
                [2.0, 0.0, 0.0],
                [1.0, 2.0, 0.0],
                [1.0, 1.0, 2.0],
                [1.0, 0.0, 0.0],
            ],
            triangles: vec![[a, c, m], [m, c, b], [a, b, d], [b, c, d], [c, a, d]],
            face_of: vec![0, 0, 1, 2, 3],
        };
        mend(&mut mesh);
        assert_watertight(&mesh);
        assert_eq!(mesh.face_of, [0, 0, 1, 2, 3, 1]);
        assert!((volume(&mesh) - 4.0 / 3.0).abs() < 1e-12, "{}", volume(&mesh));
    }

    #[test]
    fn rejects_degenerate_input() {
        assert!(extrude_polygon(&[[0.0, 0.0], [1.0, 0.0], [2.0, 0.0]], 5.0).is_err());
        assert!(extrude_circle([0.0, 0.0], 3.0, 0.0).is_err());
    }
}
