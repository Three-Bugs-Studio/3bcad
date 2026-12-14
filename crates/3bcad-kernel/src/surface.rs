//! Open surfaces (shells without thickness) and knitting them.

use crate::mesher::{self, PrintMesh};
use crate::operations::{wire_at, ProfileRegion, ProfileSegment};
use crate::Plane;
use crate::{extract_solid, CompressedSolid};
use anyhow::{anyhow, ensure, Result};
use truck_modeling::{builder, BoundedCurve, Matrix4, ParametricCurve, Point3, Rad, Shell, Solid, Vector3, Wire};
use truck_topology::compress::CompressedEdgeIndex;

fn world(plane: &Plane) -> Matrix4 {
    let m = plane.matrix();
    Matrix4::from_cols(m[0].into(), m[1].into(), m[2].into(), m[3].into())
}

fn wire(chain: &[ProfileSegment]) -> Result<Wire> {
    wire_at(chain, 0.0)
}

/// The chains of a sketch swept square to its plane.
pub fn extruded(chains: &[Vec<ProfileSegment>], plane: &Plane, depth: f64) -> Result<Shell> {
    ensure!(depth.abs() > 1e-6, "the surface needs a depth");
    let mut out = Shell::new();
    for c in chains {
        let s: Shell = builder::tsweep(&wire(c)?, Vector3::new(0.0, 0.0, depth));
        out.extend(builder::transformed(&s, world(plane)));
    }
    Ok(out)
}

/// The chains of a sketch turned about an axis in its plane (`origin` and direction `dir`).
pub fn revolved(
    chains: &[Vec<ProfileSegment>],
    plane: &Plane,
    origin: [f64; 2],
    dir: [f64; 2],
    angle: f64,
) -> Result<Shell> {
    ensure!(angle.abs() > 1e-6, "the surface needs an angle");
    let l = dir[0].hypot(dir[1]);
    ensure!(l > 1e-9, "the axis has no length");
    let mut out = Shell::new();
    for c in chains {
        let s: Shell = builder::rsweep(
            &wire(c)?,
            Point3::new(origin[0], origin[1], 0.0),
            Vector3::new(dir[0] / l, dir[1] / l, 0.0),
            Rad(angle),
        );
        out.extend(builder::transformed(&s, world(plane)));
    }
    Ok(out)
}

/// The ruled surface between two chains with the same number of segments.
pub fn lofted(a: &[ProfileSegment], pa: &Plane, b: &[ProfileSegment], pb: &Plane) -> Result<Shell> {
    ensure!(
        a.len() == b.len(),
        "both sketches of a lofted surface need the same number of segments"
    );
    let w0: Wire = builder::transformed(&wire(a)?, world(pa));
    let w1: Wire = builder::transformed(&wire(b)?, world(pb));
    builder::try_wire_homotopy(&w0, &w1).map_err(|e| anyhow!("cannot loft these sketches: {e:?}"))
}

/// Flat faces filling the closed regions of a sketch.
pub fn planar(regions: &[ProfileRegion], plane: &Plane) -> Result<Shell> {
    let mut out = Shell::new();
    for r in regions {
        let mut wires = vec![wire_at(&r.outer, 0.0)?];
        for h in &r.holes {
            wires.push(wire_at(h, 0.0)?);
        }
        let face = builder::try_attach_plane(&wires).map_err(|e| anyhow!("cannot build the face: {e:?}"))?;
        out.push(builder::transformed(&face, world(plane)));
    }
    Ok(out)
}

pub fn mesh(shell: &Shell) -> PrintMesh {
    mesher::shell_mesh(shell, 0.05)
}

pub enum Knitted {
    Surface(Shell),
    Solid(Solid),
}

/// Joins surfaces along the edges they share; a closed result becomes a solid.
pub fn knit(shells: &[&Shell]) -> Result<Knitted> {
    let near = |p: Point3, q: Point3| (p.x - q.x).abs() + (p.y - q.y).abs() + (p.z - q.z).abs() < 1e-6;
    let mut out = shells.first().ok_or_else(|| anyhow!("nothing to knit"))?.compress();
    out.vertices.clear();
    out.edges.clear();
    out.faces.clear();
    let mut mids: Vec<Point3> = Vec::new();
    let mut shared = 0;
    for shell in shells {
        let c = shell.compress();
        let before = out.edges.len();
        let vmap: Vec<usize> = c
            .vertices
            .iter()
            .map(|&p| {
                out.vertices.iter().position(|&q| near(p, q)).unwrap_or_else(|| {
                    out.vertices.push(p);
                    out.vertices.len() - 1
                })
            })
            .collect();
        let emap: Vec<CompressedEdgeIndex> = c
            .edges
            .iter()
            .map(|e| {
                let (t0, t1) = e.curve.range_tuple();
                let mid = e.curve.subs((t0 + t1) / 2.0);
                let ends = (vmap[e.vertices.0], vmap[e.vertices.1]);
                let found = (0..out.edges.len()).find(|&i| {
                    let have = out.edges[i].vertices;
                    (have == ends || have == (ends.1, ends.0)) && near(mids[i], mid)
                });
                match found {
                    Some(index) => {
                        shared += usize::from(index < before);
                        // A closed edge has one vertex; its direction shows a quarter of the way.
                        let forward = if ends.0 == ends.1 {
                            let (a0, a1) = out.edges[index].curve.range_tuple();
                            near(
                                out.edges[index].curve.subs(a0 + (a1 - a0) / 4.0),
                                e.curve.subs(t0 + (t1 - t0) / 4.0),
                            )
                        } else {
                            out.edges[index].vertices == ends
                        };
                        CompressedEdgeIndex {
                            index,
                            orientation: forward,
                        }
                    }
                    None => {
                        let mut e = e.clone();
                        e.vertices = ends;
                        out.edges.push(e);
                        mids.push(mid);
                        CompressedEdgeIndex {
                            index: out.edges.len() - 1,
                            orientation: true,
                        }
                    }
                }
            })
            .collect();
        for f in &c.faces {
            let mut f = f.clone();
            for i in f.boundaries.iter_mut().flatten() {
                let to = emap[i.index];
                *i = CompressedEdgeIndex {
                    index: to.index,
                    orientation: i.orientation == to.orientation,
                };
            }
            out.faces.push(f);
        }
    }
    ensure!(shells.len() == 1 || shared > 0, "these surfaces do not share an edge");

    // Turn the faces so neighbours run their shared edge in opposite directions.
    let mut uses: Vec<Vec<(usize, bool)>> = vec![Vec::new(); out.edges.len()];
    for (i, f) in out.faces.iter().enumerate() {
        for e in f.boundaries.iter().flatten() {
            uses[e.index].push((i, e.orientation == f.orientation));
        }
    }
    ensure!(uses.iter().all(|u| u.len() <= 2), "more than two faces meet on an edge");
    let mut flip: Vec<Option<bool>> = vec![None; out.faces.len()];
    for start in 0..out.faces.len() {
        if flip[start].is_some() {
            continue;
        }
        flip[start] = Some(false);
        let mut queue = vec![start];
        while let Some(i) = queue.pop() {
            for u in uses.iter().filter(|u| u.len() == 2) {
                for (a, b) in [(u[0], u[1]), (u[1], u[0])] {
                    if a.0 == i && flip[b.0].is_none() {
                        flip[b.0] = Some((a.1 == b.1) != (flip[i] == Some(true)));
                        queue.push(b.0);
                    }
                }
            }
        }
    }
    for (f, flip) in out.faces.iter_mut().zip(&flip) {
        f.orientation ^= *flip == Some(true);
    }

    let closed = uses.iter().all(|u| u.len() == 2);
    if !closed {
        let shell = Shell::extract(out).map_err(|e| anyhow!("cannot knit these surfaces: {e:?}"))?;
        return Ok(Knitted::Surface(shell));
    }
    let mut solid = extract_solid(&CompressedSolid { boundaries: vec![out] })?;
    // Inside out if the enclosed volume comes out negative.
    let m = mesher::print_mesh(&solid, 0.05);
    let volume: f64 = m
        .triangles
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| Vector3::from(m.vertices[i]));
            a.x * (b.y * c.z - b.z * c.y) - a.y * (b.x * c.z - b.z * c.x) + a.z * (b.x * c.y - b.y * c.x)
        })
        .sum();
    if volume < 0.0 {
        solid.not();
    }
    Ok(Knitted::Solid(solid))
}
