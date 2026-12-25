//! Evaluating the feature tree into bodies. Each solid feature turns into kernel tools (a prism or
//! a revolution) that add to, cut from or intersect the bodies; the steps are recorded per body so
//! patterns, mirrors, Shell and Draft can replay or move them.

use std::cell::Cell;
use std::collections::HashMap;
use std::f64::consts::{PI, TAU};
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Result};
use threebcad_kernel::blend::{self, Pick, Profile};
use threebcad_kernel::boolean::{self, GROW};
use threebcad_kernel::edge_ops::{self, Treatment};
use threebcad_kernel::operations::{ProfileRegion, ProfileSegment};
use threebcad_kernel::topology::{self, cross, dot, norm, sub, unit, EdgeCurve, Topology, P3};
use threebcad_kernel::{offset, Draft, Plane, Solid, Tool, ToolFace};
use threebcad_sketch::{Geometry, Segment, Sketch, Status};

use crate::feature::*;
use crate::holes::{self, ThreadSpec};
use crate::naming::{self, EdgeRef, FaceTag, Named, VertexRef};
use crate::{FeatureId, History};

mod advanced;
mod frames;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    Add,
    Sub,
    /// Keep only what is inside the tool (cut with "flip side to cut").
    Keep,
    /// The body was rebuilt directly rather than by a boolean (threads, round fillets on
    /// circular edges, …); the step's tool is only a placeholder and cannot be replayed.
    Direct,
}

/// How far (mm) a Through All tool runs past the part.
const THROUGH_MARGIN: f64 = 1.0;
/// Each instance is a boolean on the UI thread, so a huge pattern would freeze the app.
const MAX_INSTANCES: usize = 1000;

/// One tool applied to a body.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub feature: FeatureId,
    pub instance: u32,
    pub op: OpKind,
    pub tool: Tool,
}

#[derive(Clone, Debug)]
pub struct Body {
    pub solid: Solid,
    pub topo: Arc<Topology>,
    /// Persistent name of each face (parallel to `topo.faces`).
    pub tags: Vec<FaceTag>,
    /// How the body was made, oldest first.
    pub csg: Vec<Step>,
}

impl Named for Body {
    fn topo(&self) -> &Topology {
        &self.topo
    }

    fn tags(&self) -> &[FaceTag] {
        &self.tags
    }
}

/// Where three or more edges of a fillet meet.
#[derive(Clone, Debug)]
pub struct Corner {
    pub at: P3,
    pub vertex: VertexRef,
    /// The edges, and the middle of each.
    pub edges: Vec<(EdgeRef, P3)>,
}

/// Result of evaluating the tree up to the rollback bar.
#[derive(Clone, Default)]
pub struct Rebuild {
    pub bodies: Vec<Body>,
    pub errors: HashMap<FeatureId, String>,
    pub warnings: HashMap<FeatureId, String>,
    /// Definition status and remaining degrees of freedom of each built sketch.
    pub sketch_status: HashMap<FeatureId, (Status, usize)>,
    /// Reference planes and coordinate system frames.
    pub planes: HashMap<FeatureId, Plane>,
    /// Reference axes: point and unit direction.
    pub axes: HashMap<FeatureId, (P3, P3)>,
    pub points: HashMap<FeatureId, P3>,
    /// The steps each solid feature applied (patterns and mirrors replay them).
    pub ops: HashMap<FeatureId, Vec<Step>>,
    pub threads: HashMap<FeatureId, ThreadSpec>,
    /// Reference curves (helices and spirals) for sweeps and patterns.
    pub helices: HashMap<FeatureId, threebcad_kernel::sweep::Helix>,
    /// Polylines to draw for curve features.
    pub curves: HashMap<FeatureId, Vec<P3>>,
    /// Sheet metal settings of the first Base Flange: thickness, inside bend radius, K-factor.
    pub sheet: Option<(f64, f64, f64)>,
    /// Open surfaces and their display meshes.
    pub surfaces: Vec<(
        FeatureId,
        Arc<threebcad_kernel::Shell>,
        Arc<threebcad_kernel::mesher::PrintMesh>,
    )>,
    /// Profile, long-point length and end cut angles (degrees) of each weldment member.
    pub members: Vec<(FeatureId, String, f64, [f64; 2])>,
    /// Imported reference meshes (not solids).
    pub meshes: Vec<(FeatureId, Arc<threebcad_kernel::mesher::PrintMesh>)>,
    /// The corners of each fillet, before it was applied.
    pub corners: HashMap<FeatureId, Vec<Corner>>,
    /// The edges each fillet was asked to round, and the middle of each.
    pub rounded: HashMap<FeatureId, Vec<(EdgeRef, P3)>>,
    /// The variable fillets that go round a whole rim.
    pub rims: std::collections::HashSet<FeatureId>,
    /// Features evaluated in this rebuild (the rest came from the cache).
    pub evaluated: usize,
}

/// One cached step of a rebuild: the feature as it was evaluated and the state after it.
#[derive(Clone)]
pub struct CacheEntry {
    id: FeatureId,
    feature: crate::Feature,
    suppressed: bool,
    after: Rebuild,
}

/// The edges that go on smoothly from an end of edge `e`.
fn continuations(topo: &Topology, e: usize) -> Vec<usize> {
    let dir_at = |ed: &topology::TopoEdge, p: P3| {
        let (first, last) = (ed.points[0], ed.points[ed.points.len() - 1]);
        let away = if norm(sub(first, p)) < norm(sub(last, p)) {
            unit(sub(ed.points[1], first))
        } else {
            unit(sub(ed.points[ed.points.len() - 2], last))
        };
        // The segments of a small arc turn by several degrees each.
        if let EdgeCurve::Circle { center, axis, .. } = ed.curve {
            let t = unit(cross(axis, sub(p, center)));
            return if dot(t, away) < 0.0 { t.map(|v| -v) } else { t };
        }
        away
    };
    let me = &topo.edges[e];
    (0..topo.edges.len())
        .filter(|&k| {
            let other = &topo.edges[k];
            let shared = me.vertices.iter().find(|v| other.vertices.contains(v));
            k != e
                && shared.is_some_and(|&v| dot(dir_at(me, topo.vertices[v]), dir_at(other, topo.vertices[v])) < -0.999)
        })
        .collect()
}

/// Tessellation tolerance used for naming and measuring (mm).
fn topo_tol(s: &Solid) -> f64 {
    let (lo, hi) = boolean::bbox(s);
    let diag = norm(sub(hi, lo));
    (diag * 5e-4).clamp(0.01, 0.2)
}

fn analyze(s: &Solid) -> Arc<Topology> {
    Arc::new(topology::analyze(s, topo_tol(s)))
}

/// A face's plane with a stable origin (the world origin projected onto it), so sketches on it
/// keep their coordinates when the face changes size.
pub fn stable_plane(p: &Plane) -> Plane {
    let n = p.normal();
    let o = p.origin;
    let d = dot(o, n);
    Plane::from_origin_normal(n.map(|v| v * d), n)
}

fn to_kernel(s: &Segment) -> ProfileSegment {
    match *s {
        Segment::Line { from, to } => ProfileSegment::Line { from, to },
        Segment::Arc { center, from, to, ccw } => ProfileSegment::Arc { center, from, to, ccw },
        Segment::Circle { center, radius, ccw } => ProfileSegment::Circle { center, radius, ccw },
        Segment::Bezier(b) => ProfileSegment::Bezier(b),
    }
}

fn regions_of(s: &Sketch) -> Result<Vec<ProfileRegion>> {
    Ok(s.regions()
        .map_err(anyhow::Error::msg)?
        .iter()
        .map(|r| ProfileRegion {
            outer: r.outer.iter().map(to_kernel).collect(),
            holes: r.holes.iter().map(|h| h.iter().map(to_kernel).collect()).collect(),
        })
        .collect())
}

/// Open contours of a sketch (non-construction), joined end to end.
fn chains_of(s: &Sketch) -> Vec<Vec<ProfileSegment>> {
    let mut pieces: Vec<Vec<ProfileSegment>> = s
        .entity_ids()
        .filter(|&e| !s.entity(e).construction)
        .map(|e| s.segments(e).iter().map(to_kernel).collect::<Vec<_>>())
        .filter(|v: &Vec<_>| !v.is_empty())
        .collect();
    let close = |a: [f64; 2], b: [f64; 2]| (a[0] - b[0]).hypot(a[1] - b[1]) < 1e-6;
    let flip = |c: &[ProfileSegment]| -> Vec<ProfileSegment> {
        c.iter()
            .rev()
            .map(|s| match *s {
                ProfileSegment::Line { from, to } => ProfileSegment::Line { from: to, to: from },
                ProfileSegment::Arc { center, from, to, ccw } => ProfileSegment::Arc {
                    center,
                    from: to,
                    to: from,
                    ccw: !ccw,
                },
                ProfileSegment::Bezier([a, b, c, d]) => ProfileSegment::Bezier([d, c, b, a]),
                ref other => other.clone(),
            })
            .collect()
    };
    let mut out = Vec::new();
    while let Some(mut chain) = pieces.pop() {
        loop {
            let (start, end) = (offset::seg_start(&chain[0]), offset::seg_end(chain.last().unwrap()));
            let found = pieces.iter().position(|p| {
                let (ps, pe) = (offset::seg_start(&p[0]), offset::seg_end(p.last().unwrap()));
                close(ps, end) || close(pe, end) || close(pe, start) || close(ps, start)
            });
            let Some(i) = found else { break };
            let p = pieces.remove(i);
            let (ps, pe) = (offset::seg_start(&p[0]), offset::seg_end(p.last().unwrap()));
            if close(ps, end) {
                chain.extend(p);
            } else if close(pe, end) {
                chain.extend(flip(&p));
            } else if close(pe, start) {
                chain.splice(0..0, p);
            } else {
                chain.splice(0..0, flip(&p));
            }
        }
        out.push(chain);
    }
    out
}

fn mat_translate(t: P3) -> [[f64; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [t[0], t[1], t[2], 1.0],
    ]
}

/// Rotation by `angle` about the line through `p` along unit `d` (column-major).
fn mat_rotate(p: P3, d: P3, angle: f64) -> [[f64; 4]; 4] {
    let (s, c) = angle.sin_cos();
    let [x, y, z] = d;
    let r = [
        [
            c + x * x * (1.0 - c),
            x * y * (1.0 - c) - z * s,
            x * z * (1.0 - c) + y * s,
        ],
        [
            y * x * (1.0 - c) + z * s,
            c + y * y * (1.0 - c),
            y * z * (1.0 - c) - x * s,
        ],
        [
            z * x * (1.0 - c) - y * s,
            z * y * (1.0 - c) + x * s,
            c + z * z * (1.0 - c),
        ],
    ];
    let rp: P3 = std::array::from_fn(|i| (0..3).map(|j| r[i][j] * p[j]).sum());
    let t: P3 = std::array::from_fn(|i| p[i] - rp[i]);
    [
        [r[0][0], r[1][0], r[2][0], 0.0],
        [r[0][1], r[1][1], r[2][1], 0.0],
        [r[0][2], r[1][2], r[2][2], 0.0],
        [t[0], t[1], t[2], 1.0],
    ]
}

/// Reflection through a plane.
fn mat_mirror(p: &Plane) -> [[f64; 4]; 4] {
    let n = unit(p.normal());
    let d = dot(p.origin, n);
    let r: [[f64; 3]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| f64::from(i == j) - 2.0 * n[i] * n[j]));
    [
        [r[0][0], r[1][0], r[2][0], 0.0],
        [r[0][1], r[1][1], r[2][1], 0.0],
        [r[0][2], r[1][2], r[2][2], 0.0],
        [2.0 * d * n[0], 2.0 * d * n[1], 2.0 * d * n[2], 1.0],
    ]
}

fn apply_mat(m: &[[f64; 4]; 4], p: P3) -> P3 {
    std::array::from_fn(|r| (0..3).map(|c| m[c][r] * p[c]).sum::<f64>() + m[3][r])
}

fn add3(a: P3, b: P3) -> P3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale3(a: P3, s: f64) -> P3 {
    a.map(|v| v * s)
}

/// Ray `o + t d` against triangles: smallest `t > min_t`.
/// Every crossing of the ray with the triangles, nearest first, with crossings of shared triangle
/// edges counted once.
fn ray_hits(o: P3, d: P3, tris: &[[P3; 3]]) -> Vec<f64> {
    // Skewed a hair so the ray does not run along mesh edges.
    let d = unit(add3(d, [1.3e-7, -0.7e-7, 0.9e-7]));
    let mut ts: Vec<f64> = tris
        .iter()
        .filter_map(|&t| ray_hit(o, d, std::iter::once(t), 1e-6))
        .collect();
    ts.sort_by(f64::total_cmp);
    ts.dedup_by(|a, b| (*a - *b).abs() < 1e-7);
    ts
}

/// Whether a point is inside the meshed bodies (odd number of crossings).
fn inside(p: P3, tris: &[[P3; 3]]) -> bool {
    ray_hits(p, unit([0.31, 0.57, 0.76]), tris).len() % 2 == 1
}

/// Where a ray from outside the material enters the nearest wall and leaves it again.
fn entry_exit(o: P3, d: P3, tris: &[[P3; 3]]) -> Option<(f64, f64)> {
    let hits = ray_hits(o, d, tris);
    let e = *hits.first()?;
    Some((e, hits.get(1).copied().unwrap_or(f64::INFINITY)))
}

/// A closed polygon without points in the middle of straight runs (or repeated).
fn drop_collinear(mut pts: Vec<[f64; 2]>) -> Vec<[f64; 2]> {
    loop {
        let n = pts.len();
        if n <= 3 {
            return pts;
        }
        let off = |i: usize| {
            let (a, b, c) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
            let (u, v) = ([c[0] - a[0], c[1] - a[1]], [b[0] - a[0], b[1] - a[1]]);
            let l = u[0].hypot(u[1]);
            if l < 1e-9 {
                return 0.0;
            }
            (u[0] * v[1] - u[1] * v[0]).abs() / l
        };
        match (0..n).find(|&i| off(i) < 1e-6) {
            Some(i) => {
                pts.remove(i);
            }
            None => return pts,
        }
    }
}

/// Points along an open sketch chain, about one per millimetre (at least 16).
fn rib_samples(chain: &[ProfileSegment]) -> Vec<[f64; 2]> {
    let mut pts: Vec<[f64; 2]> = Vec::new();
    for s in chain {
        let seg = match *s {
            ProfileSegment::Line { from, to } => {
                let l = (to[0] - from[0]).hypot(to[1] - from[1]);
                let k = (l.ceil() as usize).clamp(16, 200);
                (0..k)
                    .map(|i| {
                        let t = i as f64 / k as f64;
                        [from[0] + (to[0] - from[0]) * t, from[1] + (to[1] - from[1]) * t]
                    })
                    .collect()
            }
            _ => offset::sample_loop(std::slice::from_ref(s), 64),
        };
        pts.extend(seg);
    }
    pts.push(offset::seg_end(chain.last().unwrap()));
    pts.dedup_by(|a, b| (a[0] - b[0]).hypot(a[1] - b[1]) < 1e-9);
    pts
}

fn ray_hit(o: P3, d: P3, tris: impl Iterator<Item = [P3; 3]>, min_t: f64) -> Option<f64> {
    let mut best: Option<f64> = None;
    for [a, b, c] in tris {
        let (e1, e2) = (sub(b, a), sub(c, a));
        let p = cross(d, e2);
        let det = dot(e1, p);
        if det.abs() < 1e-14 {
            continue;
        }
        let s = sub(o, a);
        let u = dot(s, p) / det;
        let q = cross(s, e1);
        let v = dot(d, q) / det;
        let t = dot(e2, q) / det;
        if u >= -1e-9 && v >= -1e-9 && u + v <= 1.0 + 1e-9 && t > min_t && best.is_none_or(|b| t < b) {
            best = Some(t);
        }
    }
    best
}

/// Region `r` of a straight prism split into its outline (holes filled in) and its holes, each
/// hole a micron longer at both ends. truck cannot add or cut a profile with holes where that
/// leaves an island face (a ring or a letter "O" on a face), but it manages the outline and the
/// holes one at a time.
///
/// For a boss (`floor_of` given: the body it joins), each hole starts a micron under the body's
/// surface below it rather than where the tool starts, a little inside the body.
fn prism_parts(tool: &Tool, r: usize, floor_of: Option<&Topology>) -> Option<(Solid, Vec<Solid>)> {
    let Tool::Prism {
        regions,
        plane,
        z0,
        z1,
        draft: None,
    } = tool
    else {
        return None;
    };
    let region = regions.get(r).filter(|g| !g.holes.is_empty())?;
    let (lo, hi) = (z0.min(*z1), z0.max(*z1));
    let prism = |outer: Vec<ProfileSegment>, z0: f64, z1: f64| {
        let regions = vec![ProfileRegion {
            outer,
            holes: Vec::new(),
        }];
        let mut s = Tool::Prism {
            regions,
            plane: *plane,
            z0,
            z1,
            draft: None,
        }
        .solids()
        .ok()?
        .pop()?;
        // Holes run clockwise: turn such a prism right side out.
        if boolean::volume(&s)? < 0.0 {
            s.not();
        }
        Some(s)
    };
    let outer = prism(region.outer.clone(), lo, hi)?;
    let n = plane.normal();
    let floor = |h: &[ProfileSegment]| -> f64 {
        let Some(body) = floor_of else { return lo };
        let tris: Vec<[P3; 3]> = body.faces.iter().flat_map(|f| f.tris.iter().copied()).collect();
        let top = plane.to_world_3d(offset::seg_start(&h[0]), hi + 1.0);
        match ray_hits(top, scale3(n, -1.0), &tris).first() {
            Some(t) => (hi + 1.0 - t).clamp(lo, hi),
            None => lo,
        }
    };
    let holes = region
        .holes
        .iter()
        .map(|h| prism(h.clone(), floor(h) - GROW, hi + GROW))
        .collect::<Option<Vec<_>>>()?;
    Some((outer, holes))
}

/// `a` ∪ (`outer` − `holes`), as (`a` ∪ `outer`) − `holes`. The holes run a micron past both ends
/// (a hole whose end lies in the plane of a face of `a` loses truck volume), so a hole's floor on
/// a face sits a micron below it.
// shortcut: material of `a` inside a hole's outline and depth goes too (a post standing in the
// letter O's counter); subtract `holes` − `a` instead if that is ever needed.
fn union_with_holes(a: &Solid, outer: &Solid, holes: &[Solid]) -> Result<Option<Solid>> {
    let Some(mut u) = boolean::union(a, outer)? else {
        return Ok(None);
    };
    for h in holes {
        let mut cut = boolean::subtract(&u, h)?;
        ensure!(cut.len() == 1, "a hole of the profile cuts the body apart");
        u = cut.remove(0);
    }
    Ok(Some(u))
}

/// `a` − (`outer` − `holes`), as (`a` − `outer`) ∪ (`a` ∩ `holes`): the islands go back in.
fn cut_with_holes(a: &Solid, outer: &Solid, holes: &[Solid]) -> Result<Vec<Solid>> {
    let mut pieces = boolean::subtract(a, outer)?;
    for h in holes {
        for island in boolean::intersect(a, h)? {
            let mut joined = false;
            for p in pieces.iter_mut() {
                if let Some(u) = boolean::union(p, &island)? {
                    *p = u;
                    joined = true;
                    break;
                }
            }
            if !joined {
                pieces.push(island);
            }
        }
    }
    Ok(pieces)
}

/// A solid with its topology and face names.
type Tagged = (Solid, Arc<Topology>, Vec<FaceTag>);

struct Eval {
    s: Rebuild,
    id: FeatureId,
    /// A reference this feature used may have moved to another twin.
    shifted: Cell<bool>,
}

impl Eval {
    fn warn(&mut self, msg: impl Into<String>) {
        self.s.warnings.entry(self.id).or_insert_with(|| msg.into());
    }

    fn body_bbox(&self) -> Option<(P3, P3)> {
        let mut it = self
            .s
            .bodies
            .iter()
            .flat_map(|b| b.topo.faces.iter().flat_map(|f| f.tris.iter().flatten().copied()));
        let first = it.next()?;
        Some(it.fold((first, first), |(lo, hi), p| {
            (
                std::array::from_fn(|i| lo[i].min(p[i])),
                std::array::from_fn(|i| hi[i].max(p[i])),
            )
        }))
    }

    /// Keeps the element of a resolved reference, noting if it may have moved.
    fn found(&self, found: Option<((usize, usize), bool)>) -> Option<(usize, usize)> {
        let (at, shifted) = found?;
        self.shifted.set(self.shifted.get() || shifted);
        Some(at)
    }

    fn resolve_face(&self, r: &crate::naming::FaceRef) -> Result<(usize, usize)> {
        self.found(naming::find_face(&self.s.bodies, r))
            .ok_or_else(|| anyhow!("Missing reference: a face this feature uses no longer exists"))
    }

    fn resolve_edge(&self, r: &crate::naming::EdgeRef) -> Result<(usize, usize)> {
        self.found(naming::find_edge(&self.s.bodies, r))
            .ok_or_else(|| anyhow!("Missing reference: an edge this feature uses no longer exists"))
    }

    fn resolve_vertex(&self, r: &crate::naming::VertexRef) -> Result<(usize, usize)> {
        self.found(naming::find_vertex(&self.s.bodies, r))
            .ok_or_else(|| anyhow!("Missing reference: a vertex this feature uses no longer exists"))
    }

    fn plane_of(&self, p: &PlaneRef) -> Result<Plane> {
        match p {
            PlaneRef::Std(s) => Ok(s.plane()),
            PlaneRef::Face(f) => {
                let (b, i) = self.resolve_face(f)?;
                self.s.bodies[b].topo.faces[i]
                    .plane
                    .map(|p| stable_plane(&p))
                    .ok_or_else(|| anyhow!("the referenced face is not flat"))
            }
            PlaneRef::Feature(id) => self
                .s
                .planes
                .get(id)
                .copied()
                .ok_or_else(|| anyhow!("the referenced plane failed to build")),
        }
    }

    fn axis_of(&self, a: &AxisRef) -> Result<(P3, P3)> {
        match a {
            AxisRef::Std(i) => {
                let mut d = [0.0; 3];
                d[(*i as usize).min(2)] = 1.0;
                Ok(([0.0; 3], d))
            }
            AxisRef::Edge(e) => {
                let (b, i) = self.resolve_edge(e)?;
                match self.s.bodies[b].topo.edges[i].curve {
                    EdgeCurve::Line { a, b } => Ok((a, unit(sub(b, a)))),
                    EdgeCurve::Circle { center, axis, .. } => Ok((center, axis)),
                    EdgeCurve::Other => bail!("the edge is neither straight nor circular"),
                }
            }
            AxisRef::Face(f) => {
                let (b, i) = self.resolve_face(f)?;
                let face = &self.s.bodies[b].topo.faces[i];
                if let Some((c, d, _)) = face.cylinder {
                    Ok((c, d))
                } else if let Some(p) = face.plane {
                    Ok((face.center(), p.normal()))
                } else {
                    bail!("the face has no axis")
                }
            }
            AxisRef::Feature(id) => self
                .s
                .axes
                .get(id)
                .copied()
                .ok_or_else(|| anyhow!("the referenced axis failed to build")),
        }
    }

    fn point_of(&self, p: &PointRef) -> Result<P3> {
        match p {
            PointRef::Origin => Ok([0.0; 3]),
            PointRef::Vertex(v) => {
                let (b, i) = self.resolve_vertex(v)?;
                Ok(self.s.bodies[b].topo.vertices[i])
            }
            PointRef::Feature(id) => self
                .s
                .points
                .get(id)
                .copied()
                .ok_or_else(|| anyhow!("the referenced point failed to build")),
        }
    }

    /// Distance along `dir` (unit) from the profile to where an end condition stops.
    fn depth(&self, end: &End, plane: &Plane, regions: &[ProfileRegion], dir: P3) -> Result<f64> {
        let samples: Vec<P3> = regions
            .iter()
            .flat_map(|r| offset::sample_loop(&r.outer, 32))
            .map(|p| plane.to_world(p))
            .collect();
        let center = scale3(
            samples.iter().fold([0.0; 3], |a, p| add3(a, *p)),
            1.0 / samples.len().max(1) as f64,
        );
        let d = match end {
            End::Blind(d) | End::MidPlane(d) => *d,
            End::ThroughAll => {
                let (lo, hi) = self
                    .body_bbox()
                    .ok_or_else(|| anyhow!("Through All needs a body to go through"))?;
                let corners = (0..8).map(|k| {
                    [
                        if k & 1 == 0 { lo[0] } else { hi[0] },
                        if k & 2 == 0 { lo[1] } else { hi[1] },
                        if k & 4 == 0 { lo[2] } else { hi[2] },
                    ]
                });
                let reach = corners
                    .map(|c| dot(sub(c, plane.origin), dir))
                    .fold(f64::NEG_INFINITY, f64::max);
                ensure!(reach > 0.0, "there is no material in that direction");
                // Past every body, with margin for the profile's own offset across the plane.
                reach + THROUGH_MARGIN
            }
            End::UpToNext => {
                let tris = || {
                    self.s
                        .bodies
                        .iter()
                        .flat_map(|b| b.topo.faces.iter().flat_map(|f| f.tris.iter().copied()))
                };
                samples
                    .iter()
                    .chain(std::iter::once(&center))
                    .filter_map(|p| ray_hit(*p, dir, tris(), 1e-4))
                    .fold(None, |a: Option<f64>, t| Some(a.map_or(t, |a| a.max(t))))
                    .ok_or_else(|| anyhow!("Up To Next: nothing in that direction"))?
            }
            End::UpToVertex(v) => {
                let (b, i) = self.resolve_vertex(v)?;
                dot(sub(self.s.bodies[b].topo.vertices[i], plane.origin), dir)
            }
            End::UpToSurface(f) | End::OffsetFromSurface(f, _) => {
                let (b, i) = self.resolve_face(f)?;
                let face = &self.s.bodies[b].topo.faces[i];
                let t = match face.plane {
                    Some(fp) => {
                        let n = fp.normal();
                        let den = dot(dir, n);
                        ensure!(den.abs() > 1e-9, "the surface is parallel to the extrusion");
                        dot(sub(fp.origin, center), n) / den
                    }
                    None => ray_hit(center, dir, face.tris.iter().copied(), -1e9)
                        .ok_or_else(|| anyhow!("the extrusion does not reach that surface"))?,
                };
                let off = if let End::OffsetFromSurface(_, o) = end {
                    *o
                } else {
                    0.0
                };
                t - off
            }
        };
        ensure!(
            d > 1e-6,
            "{} gives no depth in this direction (try Reverse Direction)",
            end.name()
        );
        Ok(d)
    }

    fn sketch<'h>(&self, h: &'h History, id: FeatureId) -> Result<(&'h Sketch, Plane)> {
        match h.get(id).map(|f| &f.kind) {
            Some(FeatureKind::Sketch { sketch, plane, .. }) => Ok((sketch, *plane)),
            _ => bail!("Referenced sketch is missing"),
        }
    }

    /// Builds each solid of a tool with its face tags.
    fn tool_bodies(&self, tool: &Tool, instance: u32) -> Result<Vec<Tagged>> {
        tool.solids()?
            .into_iter()
            .enumerate()
            .map(|(r, s)| {
                let t = analyze(&s);
                let tags = naming::tool_tags(&t, tool, self.id, instance, r as u32);
                Ok((s, t, tags))
            })
            .collect()
    }

    fn make_body(&self, solid: Solid, sources: &[(&Topology, &[FaceTag])], csg: Vec<Step>) -> Body {
        let topo = analyze(&solid);
        let tags = naming::inherit_tags(&topo, sources, self.id);
        Body { solid, topo, tags, csg }
    }

    /// Applies a tool to the bodies, leaving them as they were if it fails.
    fn apply(&mut self, step: Step, merge: bool) -> Result<()> {
        let before = self.s.bodies.clone();
        let result = self.apply_pieces(step, merge);
        if result.is_err() {
            self.s.bodies = before;
        }
        result
    }

    fn apply_pieces(&mut self, step: Step, merge: bool) -> Result<()> {
        let pieces = self.tool_bodies(&step.tool, step.instance)?;
        for (r, (tool, ttopo, ttags)) in pieces.into_iter().enumerate() {
            match step.op {
                OpKind::Direct => bail!("a directly built step cannot be applied as a tool"),
                OpKind::Add => {
                    let mut merged: Option<Body> = None;
                    let mut keep = Vec::new();
                    for b in std::mem::take(&mut self.s.bodies) {
                        if !merge {
                            keep.push(b);
                            continue;
                        }
                        let (cur_solid, cur_topo, cur_tags) = match &merged {
                            Some(m) => (m.solid.clone(), m.topo.clone(), m.tags.clone()),
                            None => (tool.clone(), ttopo.clone(), ttags.clone()),
                        };
                        let united = match boolean::union(&b.solid, &cur_solid) {
                            Err(e) if merged.is_none() => match prism_parts(&step.tool, r, Some(&b.topo)) {
                                Some((outer, holes)) => union_with_holes(&b.solid, &outer, &holes).map_err(|_| e)?,
                                None => return Err(e),
                            },
                            other => other?,
                        };
                        match united {
                            Some(u) => {
                                let mut csg = b.csg.clone();
                                if let Some(m) = &merged {
                                    csg.extend(m.csg.iter().cloned());
                                } else {
                                    csg.push(step.clone());
                                }
                                let src: [(&Topology, &[FaceTag]); 2] = [(&b.topo, &b.tags), (&cur_topo, &cur_tags)];
                                merged = Some(self.make_body(u, &src, csg));
                            }
                            None => keep.push(b),
                        }
                    }
                    self.s.bodies = keep;
                    let body = merged.unwrap_or(Body {
                        solid: tool,
                        topo: ttopo,
                        tags: ttags,
                        csg: vec![step.clone()],
                    });
                    self.s.bodies.push(body);
                }
                OpKind::Sub | OpKind::Keep => {
                    ensure!(!self.s.bodies.is_empty(), "there is no body to cut");
                    let mut out = Vec::new();
                    for b in std::mem::take(&mut self.s.bodies) {
                        let parts = if step.op == OpKind::Sub {
                            match boolean::subtract(&b.solid, &tool) {
                                Err(e) => match prism_parts(&step.tool, r, None) {
                                    Some((outer, holes)) => cut_with_holes(&b.solid, &outer, &holes).map_err(|_| e)?,
                                    None => return Err(e),
                                },
                                ok => ok?,
                            }
                        } else {
                            boolean::intersect(&b.solid, &tool)?
                        };
                        let untouched = step.op == OpKind::Sub
                            && parts.len() == 1
                            && boolean::bbox(&parts[0]) == boolean::bbox(&b.solid)
                            && parts[0].face_iter().count() == b.solid.face_iter().count();
                        if untouched {
                            out.push(b);
                            continue;
                        }
                        let mut csg = b.csg.clone();
                        csg.push(step.clone());
                        for p in parts {
                            let src: [(&Topology, &[FaceTag]); 2] = [(&b.topo, &b.tags), (&ttopo, &ttags)];
                            out.push(self.make_body(p, &src, csg.clone()));
                        }
                    }
                    self.s.bodies = out;
                }
            }
        }
        self.s.ops.entry(self.id).or_default().push(step);
        Ok(())
    }

    fn run(&mut self, h: &mut History) -> Result<()> {
        let id = self.id;
        let kind = h
            .get(id)
            .map(|f| f.kind.clone())
            .ok_or_else(|| anyhow!("missing feature"))?;
        for r in kind.references() {
            if let Some(e) = self.s.errors.get(&r) {
                let name = h.get(r).map_or("?", |f| f.name.as_str());
                bail!("{name} has an error: {e}");
            }
        }
        match kind {
            FeatureKind::Sketch { on, .. } => {
                let support = on.as_ref().map(|p| self.plane_of(p)).transpose()?;
                let Some(FeatureKind::Sketch { sketch, plane, .. }) = h.get_mut(id).map(|f| &mut f.kind) else {
                    unreachable!()
                };
                if let Some(p) = support {
                    *plane = p;
                }
                let report = sketch.solve();
                let analysis = sketch.analyze();
                self.s.sketch_status.insert(id, (analysis.status, analysis.dof));
                ensure!(
                    report.converged,
                    "Sketch cannot be solved: over-defined or conflicting (residual {:.1e})",
                    report.residual
                );
                Ok(())
            }
            FeatureKind::Extrude(e) => self.extrude(h, &e),
            FeatureKind::Weldment { sketch, profile } => self.weldment(h, sketch, &profile),
            FeatureKind::SurfaceExtrude { sketch, depth } => self.surface_extrude(h, sketch, depth),
            FeatureKind::SurfaceRevolve { sketch, angle } => self.surface_revolve(h, sketch, angle),
            FeatureKind::SurfaceLoft { from, to } => self.surface_loft(h, from, to),
            FeatureKind::PlanarSurface { sketch } => self.planar_surface(h, sketch),
            FeatureKind::Knit { surfaces } => self.knit(&surfaces),
            FeatureKind::Thicken {
                surface,
                thickness,
                reverse,
            } => self.thicken(h, surface, thickness, reverse),
            FeatureKind::SheetBase {
                sketch,
                thickness,
                radius,
                k_factor,
                reverse,
            } => self.sheet_base(h, sketch, (thickness, radius, k_factor), reverse),
            FeatureKind::EdgeFlange { edge, angle, length } => self.edge_flange(&edge, angle, length),
            FeatureKind::SketchedBend {
                face,
                sketch,
                angle,
                flip,
            } => self.sketched_bend(h, &face, sketch, angle, flip),
            FeatureKind::Revolve(r) => self.revolve(h, &r),
            FeatureKind::Fillet {
                edges,
                radius,
                propagate,
                setbacks,
                faces,
                features,
                radii,
                profile,
            } => {
                let picked = self.edges_to_round(h, &edges, &faces, &features)?;
                self.fillet(picked, radius, &radii, propagate, &setbacks, profile)
            }
            FeatureKind::Chamfer {
                edges,
                kind,
                d1,
                d2,
                angle,
                flip,
            } => {
                let d2 = match kind {
                    ChamferKind::EqualDistance => d1,
                    ChamferKind::DistanceDistance => d2,
                    ChamferKind::AngleDistance => d1 * angle.tan(),
                };
                ensure!(!edges.is_empty(), "Select edges");
                let t = Treatment::Chamfer { d1, d2 };
                let mut picked = Vec::new();
                for e in &edges {
                    let (b, e) = self.resolve_edge(e)?;
                    picked.push((b, e, t));
                }
                self.blend_corners(&mut picked, flip, &[], Profile::Circular)?;
                self.edge_tools(picked, flip)
            }
            FeatureKind::Shell {
                faces,
                thickness,
                outward,
            } => self.shell(&faces, thickness, outward),
            FeatureKind::Hole(hole) => self.hole(h, &hole),
            FeatureKind::LinearPattern(p) => {
                let (_, d1) = self.axis_of(&p.dir1.axis)?;
                let d1 = scale3(d1, if p.dir1.reverse { -1.0 } else { 1.0 });
                let (n2, d2, s2) = match &p.dir2 {
                    Some(d) => {
                        let (_, v) = self.axis_of(&d.axis)?;
                        (d.count.max(1), scale3(v, if d.reverse { -1.0 } else { 1.0 }), d.spacing)
                    }
                    None => (1, [0.0; 3], 0.0),
                };
                ensure!(p.dir1.count >= 1, "the pattern needs at least one instance");
                let mut mats = Vec::new();
                for i in 0..p.dir1.count {
                    for j in 0..n2 {
                        if (i, j) == (0, 0) || p.skip.contains(&(i, j)) {
                            continue;
                        }
                        mats.push(mat_translate(add3(
                            scale3(d1, p.dir1.spacing * i as f64),
                            scale3(d2, s2 * j as f64),
                        )));
                    }
                }
                self.pattern(&p.seeds, &mats, false)
            }
            FeatureKind::CircularPattern(p) => {
                let (o, d) = self.axis_of(&p.axis)?;
                ensure!(p.count >= 1, "the pattern needs at least one instance");
                let full = (p.angle.abs() - TAU).abs() < 1e-9;
                let step = if !p.equal {
                    p.angle
                } else if full || p.count < 2 {
                    p.angle / p.count as f64
                } else {
                    p.angle / (p.count - 1) as f64
                };
                let step = if p.reverse { -step } else { step };
                let mats: Vec<_> = (1..p.count)
                    .filter(|k| !p.skip.contains(k))
                    .map(|k| mat_rotate(o, d, step * k as f64))
                    .collect();
                self.pattern(&p.seeds, &mats, false)
            }
            FeatureKind::Mirror(m) => {
                let plane = self.plane_of(&m.plane)?;
                self.pattern(&m.seeds, &[mat_mirror(&plane)], m.merge)
            }
            FeatureKind::RefPlane(def) => {
                let p = match def {
                    RefPlaneDef::Offset { base, distance, flip } => {
                        let b = self.plane_of(&base)?;
                        let mut p = b;
                        p.origin = add3(b.origin, scale3(b.normal(), distance));
                        if flip {
                            p.y = p.y.map(|v| -v);
                        }
                        p
                    }
                    RefPlaneDef::Angle { base, axis, angle } => {
                        let b = self.plane_of(&base)?;
                        let (o, d) = self.axis_of(&axis)?;
                        ensure!(dot(d, b.normal()).abs() < 1e-6, "the axis must lie in the plane");
                        let m = mat_rotate(o, d, angle);
                        let lin = |v: P3| sub(apply_mat(&m, v), apply_mat(&m, [0.0; 3]));
                        Plane {
                            origin: apply_mat(&m, b.origin),
                            x: lin(b.x),
                            y: lin(b.y),
                        }
                    }
                    RefPlaneDef::ThreePoint(pts) => {
                        let [a, b, c] = [
                            self.point_of(&pts[0])?,
                            self.point_of(&pts[1])?,
                            self.point_of(&pts[2])?,
                        ];
                        let n = cross(sub(b, a), sub(c, a));
                        ensure!(norm(n) > 1e-9, "the three points are in a line");
                        let x = unit(sub(b, a));
                        Plane {
                            origin: a,
                            x,
                            y: cross(unit(n), x),
                        }
                    }
                    RefPlaneDef::Mid(a, b) => {
                        let (pa, pb) = (self.plane_of(&a)?, self.plane_of(&b)?);
                        let (na, mut nb) = (pa.normal(), pb.normal());
                        if dot(na, nb) < 0.0 {
                            nb = nb.map(|v| -v);
                        }
                        let n = unit(add3(na, nb));
                        let on_b = sub(pa.origin, scale3(nb, dot(sub(pa.origin, pb.origin), nb)));
                        Plane::from_origin_normal(scale3(add3(pa.origin, on_b), 0.5), n)
                    }
                };
                self.s.planes.insert(id, p);
                Ok(())
            }
            FeatureKind::RefAxis(def) => {
                let a = match def {
                    RefAxisDef::TwoPoints(a, b) => {
                        let (a, b) = (self.point_of(&a)?, self.point_of(&b)?);
                        ensure!(norm(sub(b, a)) > 1e-9, "the two points are the same");
                        (a, unit(sub(b, a)))
                    }
                    RefAxisDef::Edge(e) => self.axis_of(&AxisRef::Edge(e))?,
                    RefAxisDef::Cylinder(f) => self.axis_of(&AxisRef::Face(f))?,
                    RefAxisDef::TwoPlanes(a, b) => {
                        let (pa, pb) = (self.plane_of(&a)?, self.plane_of(&b)?);
                        let d = cross(pa.normal(), pb.normal());
                        ensure!(norm(d) > 1e-9, "the planes are parallel");
                        let d = unit(d);
                        // A point on both planes: solve in the span of the two normals.
                        let (n1, n2) = (pa.normal(), pb.normal());
                        let (c1, c2) = (dot(n1, pa.origin), dot(n2, pb.origin));
                        let n12 = dot(n1, n2);
                        let det = 1.0 - n12 * n12;
                        let (k1, k2) = ((c1 - c2 * n12) / det, (c2 - c1 * n12) / det);
                        (add3(scale3(n1, k1), scale3(n2, k2)), d)
                    }
                };
                self.s.axes.insert(id, a);
                Ok(())
            }
            FeatureKind::RefPoint(def) => {
                let p = match def {
                    RefPointDef::Vertex(v) => self.point_of(&PointRef::Vertex(v))?,
                    RefPointDef::FaceCenter(f) => {
                        let (b, i) = self.resolve_face(&f)?;
                        self.s.bodies[b].topo.faces[i].center()
                    }
                    RefPointDef::ArcCenter(e) => {
                        let (b, i) = self.resolve_edge(&e)?;
                        match self.s.bodies[b].topo.edges[i].curve {
                            EdgeCurve::Circle { center, .. } => center,
                            _ => bail!("the edge is not an arc or circle"),
                        }
                    }
                    RefPointDef::Coords(c) => c,
                };
                self.s.points.insert(id, p);
                Ok(())
            }
            FeatureKind::CoordSys(c) => {
                let o = self.point_of(&c.origin)?;
                let z = match &c.z {
                    Some(a) => self.axis_of(a)?.1,
                    None => [0.0, 0.0, 1.0],
                };
                let x = match &c.x {
                    Some(a) => self.axis_of(a)?.1,
                    None => [1.0, 0.0, 0.0],
                };
                let x = sub(x, scale3(z, dot(x, z)));
                ensure!(norm(x) > 1e-9, "the X and Z directions are parallel");
                let x = unit(x);
                self.s.planes.insert(
                    id,
                    Plane {
                        origin: o,
                        x,
                        y: cross(unit(z), x),
                    },
                );
                Ok(())
            }
            FeatureKind::Draft { neutral, faces, angle } => self.draft(&neutral, &faces, angle),
            FeatureKind::Rib {
                sketch,
                thickness,
                both_sides,
                flip,
            } => self.rib(h, sketch, thickness, both_sides, flip),
            other => self.advanced(h, other),
        }
    }

    fn extrude(&mut self, h: &History, e: &Extrude) -> Result<()> {
        let (sketch, plane) = self.sketch(h, e.sketch)?;
        let regions = match &e.thin {
            None => regions_of(sketch)?,
            Some(thin) => {
                let (inside, outside) = match thin.kind {
                    ThinKind::OneDirection if thin.reverse => (thin.t1, 0.0),
                    ThinKind::OneDirection => (0.0, thin.t1),
                    ThinKind::MidPlane => (thin.t1 / 2.0, thin.t1 / 2.0),
                    ThinKind::TwoDirection => (thin.t1, thin.t2),
                };
                match regions_of(sketch) {
                    Ok(rs) => rs
                        .iter()
                        .map(|r| offset::thin_region(r, inside, outside))
                        .collect::<Result<Vec<_>>>()?
                        .concat(),
                    Err(_) => chains_of(sketch)
                        .iter()
                        .map(|c| offset::thicken_chain(c, outside, inside))
                        .collect::<Result<_>>()?,
                }
            }
        };
        ensure!(!regions.is_empty(), "Sketch has no closed profile");
        let sign = if e.cut { -1.0 } else { 1.0 } * if e.reverse { -1.0 } else { 1.0 };
        let n = plane.normal();
        let (z0, z1) = if let End::MidPlane(d) = e.end {
            ensure!(d > 1e-6, "Mid Plane needs a positive depth");
            (-d / 2.0, d / 2.0)
        } else {
            let d1 = self.depth(&e.end, &plane, &regions, scale3(n, sign))?;
            let d2 = match &e.end2 {
                Some(end2) => self.depth(end2, &plane, &regions, scale3(n, -sign))?,
                None => 0.0,
            };
            let (a, b) = (sign * d1, -sign * d2);
            (a.min(b), a.max(b))
        };
        ensure!(
            e.draft == 0.0 || e.end2.is_none(),
            "Draft with Direction 2 is not supported yet"
        );
        let draft = (e.draft != 0.0).then(|| Draft {
            neutral: 0.0,
            angles: vec![e.draft * sign],
        });
        let op = if !e.cut {
            OpKind::Add
        } else if e.flip_side {
            OpKind::Keep
        } else {
            OpKind::Sub
        };
        let one_sided = e.end2.is_none() && !matches!(e.end, End::MidPlane(_));
        // A sketch on a model face: start the tool a little behind the face so truck never has to
        // intersect two coplanar faces (inside the part for a boss, outside for a cut).
        let on_face = one_sided
            && self.s.bodies.iter().any(|b| {
                b.topo.faces.iter().filter_map(|f| f.plane).any(|fp| {
                    dot(fp.normal(), n).abs() > 1.0 - 1e-9 && dot(sub(fp.origin, plane.origin), n).abs() < 1e-6
                })
            });
        // Lettering's many short walls need more than a micron, or the export meshes do not join.
        // A boss kept as a new body would keep the lap as material of its own.
        let lap = |into: P3| {
            if sketch.texts().is_empty() || (op == OpKind::Add && !e.merge) {
                GROW
            } else {
                self.face_lap(&plane, &regions, into, op == OpKind::Add)
            }
        };
        let (z0, z1) = match (on_face, sign > 0.0) {
            (true, true) => (z0 - lap(scale3(n, -1.0)), z1),
            (true, false) => (z0, z1 + lap(n)),
            _ => (z0, z1),
        };
        let tool = Tool::Prism {
            regions,
            plane,
            z0,
            z1,
            draft,
        };
        let step = Step {
            feature: self.id,
            instance: 0,
            op,
            tool,
        };
        self.apply(step, e.merge)
    }

    /// How far a tool sketched on a face may run past it along `into`: 0.1 mm, or half the
    /// material behind the face (a boss) or the gap in front of it (a cut) where that is less. A
    /// micron keeps truck off coplanar faces too, but with lettering it leaves slivers whose
    /// meshes do not join, so the export is not watertight. Where the outline leaves the face (a
    /// boss over its edge, a cut running under a higher part) the lap would add material in the
    /// air or take it from inside, so it stays a micron.
    // shortcut: only text gets this. Round profiles do not need it (the export mends their seams),
    // and a wider lap makes truck fail booleans the micron gets through (one of the reference
    // flange's patterned holes); check the parts corpus before using it for more. Only the
    // outline is sampled, not the inside of a stroke (a hole in the face under a wide letter).
    fn face_lap(&self, plane: &Plane, regions: &[ProfileRegion], into: P3, boss: bool) -> f64 {
        let pts: Vec<[f64; 2]> = regions
            .iter()
            .flat_map(|r| std::iter::once(&r.outer).chain(&r.holes))
            .flat_map(|lp| offset::sample_loop(lp, 32))
            .collect();
        let (lo, hi) = pts
            .iter()
            .fold(([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]), |(lo, hi), p| {
                ([lo[0].min(p[0]), lo[1].min(p[1])], [hi[0].max(p[0]), hi[1].max(p[1])])
            });
        // Rays along the normal only meet triangles over the outline's box.
        let over = |t: &[P3; 3]| {
            let q = t.map(|p| plane.to_local(p));
            (0..2).all(|i| q.iter().any(|p| p[i] <= hi[i] + 1e-3) && q.iter().any(|p| p[i] >= lo[i] - 1e-3))
        };
        let tris: Vec<[P3; 3]> = self
            .s
            .bodies
            .iter()
            .flat_map(|b| b.topo.faces.iter().flat_map(|f| f.tris.iter().copied()))
            .filter(over)
            .collect();
        let mut lap: f64 = 0.1;
        for c in pts {
            // Just past the face, where the lap would go: material for a boss, air for a cut.
            let hits = ray_hits(add3(plane.to_world(c), scale3(into, 1e-4)), into, &tris);
            if (hits.len() % 2 == 1) != boss {
                return GROW;
            }
            lap = lap.min(hits.first().map_or(f64::INFINITY, |t| t / 2.0));
        }
        lap.max(GROW)
    }

    fn revolve(&mut self, h: &History, r: &Revolve) -> Result<()> {
        let (sketch, plane) = self.sketch(h, r.sketch)?;
        let regions = regions_of(sketch)?;
        let line_of = |e: threebcad_sketch::EntityId| -> Result<([f64; 2], [f64; 2])> {
            match sketch.entity(e).geom {
                Geometry::Line { a, b } => {
                    let (a, b) = (sketch.point(a), sketch.point(b));
                    Ok((a, [b[0] - a[0], b[1] - a[1]]))
                }
                _ => bail!("the revolve axis must be a line"),
            }
        };
        let (o, d) = match &r.axis {
            Some(RevolveAxis::SketchLine(e)) => line_of(*e)?,
            None => {
                let e = sketch
                    .entity_ids()
                    .find(|&e| sketch.entity(e).construction && sketch.entity(e).is_line())
                    .ok_or_else(|| anyhow!("Draw a centerline in the sketch to revolve around"))?;
                line_of(e)?
            }
            Some(RevolveAxis::Axis(a)) => {
                let (p, d) = self.axis_of(a)?;
                let n = plane.normal();
                ensure!(
                    dot(d, n).abs() < 1e-6 && dot(sub(p, plane.origin), n).abs() < 1e-6,
                    "the axis must lie in the sketch plane"
                );
                let (pl, ql) = (plane.to_local(p), plane.to_local(add3(p, d)));
                (pl, [ql[0] - pl[0], ql[1] - pl[1]])
            }
        };
        ensure!(
            r.angle.abs() + r.angle2.abs() > 1e-9,
            "the revolve angle must be non-zero"
        );
        let s = if r.reverse { -1.0 } else { 1.0 };
        let (a0, a1) = (-s * r.angle2, s * r.angle);
        let tool = Tool::Revolution {
            regions,
            plane,
            axis: (o, d),
            a0,
            a1: if (a1 - a0).abs() > TAU { a0 + TAU * s } else { a1 },
        };
        let step = Step {
            feature: self.id,
            instance: 0,
            op: if r.cut { OpKind::Sub } else { OpKind::Add },
            tool,
        };
        self.apply(step, r.merge)
    }

    /// The (body, edge) pairs a fillet starts from: `edges`, and every sharp edge of `faces` and of
    /// the material `features` added or removed.
    fn edges_to_round(
        &self,
        h: &History,
        edges: &[EdgeRef],
        faces: &[crate::naming::FaceRef],
        features: &[FeatureId],
    ) -> Result<Vec<(usize, usize)>> {
        ensure!(
            !(edges.is_empty() && faces.is_empty() && features.is_empty()),
            "Select edges, faces or features"
        );
        let mut picked: Vec<(usize, usize)> = edges.iter().map(|e| self.resolve_edge(e)).collect::<Result<_>>()?;
        let faces: Vec<(usize, usize)> = faces.iter().map(|f| self.resolve_face(f)).collect::<Result<_>>()?;
        for (b, body) in self.s.bodies.iter().enumerate() {
            for (e, edge) in body.topo.edges.iter().enumerate() {
                let [x, y] = &edge.sides[..] else { continue };
                // Where the faces run into each other smoothly there is nothing to round.
                if dot(x.inward, y.normal).abs() < 1e-3 {
                    continue;
                }
                // The later of the two faces' features made the edge.
                let maker = [x, y]
                    .map(|s| body.tags[s.face].feature)
                    .into_iter()
                    .max_by_key(|&f| h.position(f));
                if [x, y].iter().any(|s| faces.contains(&(b, s.face))) || maker.is_some_and(|m| features.contains(&m)) {
                    picked.push((b, e));
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        picked.retain(|p| seen.insert(*p));
        ensure!(!picked.is_empty(), "the selection has no sharp edges to round");
        Ok(picked)
    }

    fn fillet(
        &mut self,
        picked: Vec<(usize, usize)>,
        radius: f64,
        radii: &[EdgeRadius],
        propagate: bool,
        setbacks: &[Setback],
        profile: Profile,
    ) -> Result<()> {
        if let Profile::Conic { rho } = profile {
            ensure!((0.05..=0.95).contains(&rho), "rho must be between 0.05 and 0.95");
        }
        let mid = |&(b, e): &(usize, usize)| {
            let edge = naming::edge_ref(&self.s.bodies, b, e)?;
            Some((edge, self.s.bodies[b].topo.edges[e].mid))
        };
        let mut rounded: Vec<_> = picked.iter().filter_map(mid).collect();
        rounded.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        self.s.rounded.insert(self.id, rounded);
        let mut own = HashMap::new();
        for r in radii {
            // An edge that is gone, or no longer rounded, needs no radius.
            if let Some(at) = naming::resolve_edge(&self.s.bodies, &r.edge).filter(|at| picked.contains(at)) {
                own.insert(at, Treatment::Fillet { radius: r.radius });
            }
        }
        let mut picked: Vec<_> = picked
            .into_iter()
            .map(|at| {
                (
                    at.0,
                    at.1,
                    own.get(&at).copied().unwrap_or(Treatment::Fillet { radius }),
                )
            })
            .collect();
        self.add_continuations(&mut picked, own.into_keys().collect(), propagate)?;
        self.blend_corners(&mut picked, false, setbacks, profile)?;
        self.edge_tools(picked, false)
    }

    /// Builds edges directly into the body and takes them out of `picked`. First the ones the tools of
    /// `edge_tools` cannot do: profiles other than circular, rounded edges meeting three or more at a corner, edges along splines
    /// and where curved faces cross, and whatever is connected to them. Then the others but whole
    /// circles, one connected group at a time, as the tools often leave gaps; a group that cannot be
    /// built is left to the tools.
    fn blend_corners(
        &mut self,
        picked: &mut Vec<(usize, usize, Treatment)>,
        flip: bool,
        setbacks: &[Setback],
        profile: Profile,
    ) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        picked.retain(|p| seen.insert((p.0, p.1)));
        let backs: Vec<_> = setbacks
            .iter()
            .map(|s| Ok((self.resolve_vertex(&s.vertex)?, self.resolve_edge(&s.edge)?, s.distance)))
            .collect::<Result<_>>()?;
        let mut left: Vec<(usize, usize, Treatment)> = Vec::new();
        let mut todo: Vec<_> = [false, true]
            .into_iter()
            .flat_map(|must| (0..self.s.bodies.len()).map(move |b| (must, b)))
            .collect();
        while let Some(&(must, b)) = todo.last() {
            let body = &self.s.bodies[b];
            let topo = body.topo.clone();
            let mut at: HashMap<usize, Vec<usize>> = HashMap::new();
            for &(_, e, _) in picked.iter().filter(|p| p.0 == b) {
                let mut ends = topo.edges[e].vertices.to_vec();
                ends.dedup();
                ends.iter().for_each(|&v| at.entry(v).or_default().push(e));
            }
            let round = matches!(picked.first(), Some((_, _, Treatment::Fillet { .. })));
            let meeting: Vec<(&usize, &Vec<usize>)> = at.iter().filter(|(_, e)| round && e.len() > 2).collect();
            // The edges to build, spread to every picked edge connected to them.
            let mut direct: Vec<usize> = picked
                .iter()
                .filter(|&&(pb, e, _)| {
                    pb == b
                        && if must {
                            profile != Profile::Circular
                                || topo.edges[e].curve == EdgeCurve::Other
                                || meeting.iter().any(|(_, m)| m.contains(&e))
                        } else {
                            // `edge_tools` rounds whole circles exactly.
                            !edge_ops::full_circle(&topo, e)
                        }
                })
                .map(|p| p.1)
                .collect();
            if !must {
                direct.truncate(1);
            }
            let mut i = 0;
            while i < direct.len() {
                for v in topo.edges[direct[i]].vertices {
                    for &e in &at[&v] {
                        if !direct.contains(&e) {
                            direct.push(e);
                        }
                    }
                }
                i += 1;
            }
            if direct.is_empty() {
                todo.pop();
                continue;
            }
            let mut corners = Vec::new();
            for (&v, edges) in meeting {
                let edges = edges
                    .iter()
                    .filter_map(|&e| Some((naming::edge_ref(&self.s.bodies, b, e)?, topo.edges[e].mid)));
                corners.push(Corner {
                    at: topo.vertices[v],
                    vertex: naming::vertex_ref(&self.s.bodies, b, v).ok_or_else(|| anyhow!("a corner has no name"))?,
                    edges: edges.collect(),
                });
            }
            corners.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
            // Before building, so the setbacks can still be edited when that fails.
            self.s.corners.entry(self.id).or_default().extend(corners);
            let picks: Vec<Pick> = picked
                .iter()
                .filter(|p| p.0 == b && direct.contains(&p.1))
                .map(|&(_, edge, treatment)| Pick {
                    edge,
                    treatment,
                    flip,
                    profile,
                    setback: topo.edges[edge].vertices.map(|v| {
                        let back = backs.iter().find(|s| s.0 == (b, v) && s.1 == (b, edge));
                        back.map_or(0.0, |s| s.2)
                    }),
                })
                .collect();
            let blended = match blend::blend(&body.solid, &topo, &picks) {
                Err(_) if !must => {
                    left.extend(picked.extract_if(.., |p| p.0 == b && direct.contains(&p.1)));
                    continue;
                }
                done => done?,
            };
            let tools: Result<Vec<_>> = picks
                .iter()
                .map(|p| edge_ops::edge_tool(&topo, p.edge, p.treatment, flip))
                .collect();
            match tools {
                Ok(tools) if !must => self.take_blend_as(b, blended.solid, tools)?,
                _ => self.take_blend(b, blended),
            }
            picked.retain(|&(pb, e, _)| pb != b || !direct.contains(&e));
            // The other edges are untouched, but the new body counts them differently.
            let now = self.s.bodies[b].topo.clone();
            for (_, e, _) in picked.iter_mut().chain(&mut left).filter(|p| p.0 == b) {
                let far = |k: &usize| norm(sub(now.edges[*k].mid, topo.edges[*e].mid));
                *e = (0..now.edges.len())
                    .min_by(|x, y| far(x).total_cmp(&far(y)))
                    .ok_or_else(|| anyhow!("an edge is gone"))?;
            }
        }
        picked.append(&mut left);
        Ok(())
    }

    /// Puts a blended solid in place of body `b` as if `tools` had cut it: Shell, Draft and patterns
    /// replay them, and saved parts name the new faces after theirs.
    fn take_blend_as(&mut self, b: usize, solid: Solid, tools: Vec<edge_ops::EdgeTool>) -> Result<()> {
        let old = self.s.bodies[b].clone();
        let mut csg = old.csg.clone();
        let mut pieces = Vec::new();
        for et in tools {
            let step = Step {
                feature: self.id,
                instance: 0,
                op: if et.add { OpKind::Add } else { OpKind::Sub },
                tool: et.tool,
            };
            pieces.extend(self.tool_bodies(&step.tool, step.instance)?);
            csg.push(step.clone());
            self.s.ops.entry(self.id).or_default().push(step);
        }
        let mut src: Vec<(&Topology, &[FaceTag])> = vec![(&old.topo, &old.tags)];
        src.extend(pieces.iter().map(|(_, topo, tags)| (&**topo, &tags[..])));
        self.s.bodies[b] = self.make_body(solid, &src, csg);
        Ok(())
    }

    /// Puts a blended solid in place of body `b`, its new faces named after this feature.
    fn take_blend(&mut self, b: usize, blended: blend::Blended) {
        let old = self.s.bodies[b].tags.clone();
        self.direct(b, blended.solid);
        // Not the names of a group of edges built before this one.
        let mut new = old.iter().filter(|t| t.feature == self.id).count();
        self.s.bodies[b].tags = blended
            .from
            .iter()
            .map(|from| {
                from.map_or_else(
                    || {
                        new += 1;
                        FaceTag {
                            feature: self.id,
                            instance: 0,
                            region: 0,
                            face: ToolFace::Side(new - 1),
                        }
                    },
                    |f| old[f],
                )
            })
            .collect();
    }

    fn sheet_base(&mut self, h: &History, sketch: FeatureId, set: (f64, f64, f64), reverse: bool) -> Result<()> {
        let (t, radius, k) = set;
        ensure!(t > 1e-3, "the sheet needs a thickness");
        ensure!(radius > 1e-3, "the bend radius must be positive");
        ensure!((0.0..=1.0).contains(&k), "the K-factor is between 0 and 1");
        let (sk, plane) = self.sketch(h, sketch)?;
        let regions = regions_of(sk)?;
        ensure!(!regions.is_empty(), "Sketch has no closed profile");
        let (z0, z1) = if reverse { (-t, 0.0) } else { (0.0, t) };
        let tool = Tool::Prism {
            regions,
            plane,
            z0,
            z1,
            draft: None,
        };
        // A tab is as thick as the sheet and shares one of its side faces.
        if let (Some(_), false) = (self.s.sheet, self.s.bodies.is_empty()) {
            return self.join(0, tool);
        }
        self.apply(
            Step {
                feature: self.id,
                instance: 0,
                op: OpKind::Add,
                tool,
            },
            true,
        )?;
        self.s.sheet = Some(set);
        Ok(())
    }

    /// Glues the solid of `tool` to body `b` on the face they share.
    fn join(&mut self, b: usize, tool: Tool) -> Result<()> {
        let pieces = self.tool_bodies(&tool, 0)?;
        ensure!(pieces.len() == 1, "the profile must be one closed region");
        let (solid, ttopo, ttags) = pieces.into_iter().next().expect("checked above");
        let old = &self.s.bodies[b];
        let glued = threebcad_kernel::sheet::glue(&old.solid, &solid)?;
        let src: [(&Topology, &[FaceTag]); 2] = [(&old.topo, &old.tags), (&ttopo, &ttags)];
        let body = self.make_body(glued, &src, old.csg.clone());
        self.s.bodies[b] = body;
        Ok(())
    }

    /// A prism along `z0..z1` of `region`, in a bend's frame (see `threebcad_kernel::sheet`).
    fn bend_tool(region: ProfileRegion, plane: Plane, z0: f64, z1: f64) -> Tool {
        Tool::Prism {
            regions: vec![region],
            plane,
            z0,
            z1,
            draft: None,
        }
    }

    fn edge_flange(&mut self, edge: &crate::naming::EdgeRef, angle: f64, length: f64) -> Result<()> {
        let (t, radius, _) = self.s.sheet.ok_or_else(|| anyhow!("add a Base Flange first"))?;
        ensure!(
            angle > 1e-3 && angle < PI - 1e-3,
            "the flange angle is between 0 and 180 degrees"
        );
        ensure!(length > 1e-3, "the flange needs a length");
        let (b, e) = self.resolve_edge(edge)?;
        let topo = &self.s.bodies[b].topo;
        let edge = &topo.edges[e];
        let EdgeCurve::Line { a, b: end } = edge.curve else {
            bail!("pick a straight edge of the sheet");
        };
        let normal = |f: usize| topo.faces[f].plane.map(|p| p.normal());
        // Of the edge's two faces, the side face is the one only as tall as the sheet is thick.
        let is_side = |side: usize, sheet: usize| {
            normal(sheet).is_some_and(|n| {
                topo.faces[side]
                    .tris
                    .iter()
                    .flatten()
                    .all(|&p| (-t - 1e-3..=1e-3).contains(&dot(sub(p, a), n)))
            })
        };
        ensure!(edge.sides.len() == 2, "pick a straight edge of the sheet");
        let (f0, f1) = (edge.sides[0].face, edge.sides[1].face);
        let (side, sheet) = match (is_side(f0, f1), is_side(f1, f0)) {
            (true, false) => (f0, f1),
            (false, true) => (f1, f0),
            (true, true) if topo.faces[f0].area < topo.faces[f1].area => (f0, f1),
            (true, true) => (f1, f0),
            _ => bail!("pick an edge where a sheet face meets the side of the sheet"),
        };
        let (Some(x), Some(y)) = (normal(side), normal(sheet)) else {
            bail!("pick a straight edge of the sheet");
        };
        let span = sub(end, a);
        let len = dot(span, span).sqrt();
        let mut plane = Plane { origin: a, x, y };
        if dot(plane.normal(), span) < 0.0 {
            plane.origin = end;
        }
        let section = threebcad_kernel::sheet::bend_section(radius, t, angle, length);
        self.join(b, Self::bend_tool(section, plane, 0.0, len))
    }

    fn sketched_bend(
        &mut self,
        h: &History,
        face: &crate::naming::FaceRef,
        sketch: FeatureId,
        angle: f64,
        flip: bool,
    ) -> Result<()> {
        let (t, radius, k) = self.s.sheet.ok_or_else(|| anyhow!("add a Base Flange first"))?;
        ensure!(
            angle > 1e-3 && angle < PI - 1e-3,
            "the bend angle is between 0 and 180 degrees"
        );
        let (b, f) = self.resolve_face(face)?;
        let flat = self.s.bodies[b].topo.faces[f]
            .plane
            .ok_or_else(|| anyhow!("pick a flat face of the sheet"))?;
        let n = flat.normal();
        let (sk, plane) = self.sketch(h, sketch)?;
        let lines: Vec<_> = sk
            .entity_ids()
            .filter(|&e| !sk.entity(e).construction)
            .filter_map(|e| match sk.entity(e).geom {
                Geometry::Line { a, b } => Some((plane.to_world(sk.point(a)), plane.to_world(sk.point(b)))),
                _ => None,
            })
            .collect();
        let &[(p0, p1)] = lines.as_slice() else {
            bail!("the bend sketch needs exactly one line");
        };
        ensure!(
            dot(sub(p0, flat.origin), n).abs() < 1e-6 && dot(sub(p1, flat.origin), n).abs() < 1e-6,
            "draw the bend line on the picked face"
        );
        let d = unit(sub(p1, p0));
        let x = scale3(cross(d, n), if flip { -1.0 } else { 1.0 });
        let ba = threebcad_kernel::sheet::bend_allowance(radius, t, k, angle);
        // The bend takes `ba` of flat material, half each side of the line.
        let start = add3(p0, scale3(x, -ba / 2.0));
        let frame = Plane { origin: start, x, y: n };
        let z = frame.normal();
        let body = &self.s.bodies[b];
        let (lo, hi) = boolean::bbox(&body.solid);
        let big = norm(sub(hi, lo)) + norm(sub(start, lo));
        let axis = add3(start, scale3(n, radius));
        // The side beyond the line turns about the bend's axis and gives up the bend's flat length.
        let turn = |v: P3| sub(apply_mat(&mat_rotate(axis, z, angle), add3(axis, v)), axis);
        let moved_frame = Plane {
            origin: apply_mat(&mat_rotate(axis, z, angle), sub(frame.origin, scale3(x, ba))),
            x: turn(x),
            y: turn(n),
        };
        let half = |plane: Plane, x0: f64, x1: f64| {
            threebcad_kernel::tool::polygon(&[[x0, -big], [x1, -big], [x1, big], [x0, big]])
                .and_then(|r| Self::bend_tool(r, plane, -big, big).solids())
        };
        let one = |mut v: Vec<Solid>| {
            ensure!(v.len() == 1, "the bend line must cross the sheet exactly once");
            Ok(v.remove(0))
        };
        let fixed = one(boolean::subtract(&body.solid, &half(frame, 0.0, big)?[0])?)?;
        // Moved first, cut second: truck cannot move what a boolean made.
        let whole = threebcad_kernel::sheet::moved(&body.solid, mat_translate(scale3(x, -ba)))?;
        let whole = threebcad_kernel::sheet::moved(&whole, mat_rotate(axis, z, angle))?;
        let moved = one(boolean::subtract(&whole, &half(moved_frame, -big, ba)?[0])?)?;
        // The cut's width across the sheet, from the fixed part's new face.
        let along: Vec<f64> = analyze(&fixed)
            .faces
            .iter()
            .filter(|f| {
                f.plane
                    .is_some_and(|p| dot(p.normal(), x) > 1.0 - 1e-6 && dot(sub(p.origin, start), x).abs() < 1e-5)
            })
            .flat_map(|f| f.tris.iter().flatten().map(|&p| dot(sub(p, start), z)))
            .collect();
        let z0 = along.iter().copied().fold(f64::INFINITY, f64::min);
        let z1 = along.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        ensure!(z1 - z0 > 1e-6, "the bend line does not cross the sheet");
        let section = threebcad_kernel::sheet::bend_section(radius, t, angle, 0.0);
        let bend = Self::bend_tool(section, frame, z0, z1);
        let pieces = self.tool_bodies(&bend, 0)?;
        let (bend_solid, bend_topo, bend_tags) = pieces.into_iter().next().ok_or_else(|| anyhow!("no bend"))?;
        let glued = threebcad_kernel::sheet::glue(&fixed, &bend_solid)?;
        let glued = threebcad_kernel::sheet::glue(&glued, &moved)?;
        let old = &self.s.bodies[b];
        let src: [(&Topology, &[FaceTag]); 2] = [(&old.topo, &old.tags), (&bend_topo, &bend_tags)];
        let body = self.make_body(glued, &src, old.csg.clone());
        self.s.bodies[b] = body;
        Ok(())
    }
    /// Gives the edges that continue a picked one smoothly its size: first those of the edges with a
    /// size of their own (`own`), then the others. Edges not picked are added if `propagate`.
    fn add_continuations(
        &self,
        picked: &mut Vec<(usize, usize, Treatment)>,
        mut own: std::collections::HashSet<(usize, usize)>,
        propagate: bool,
    ) -> Result<()> {
        let mut queue: Vec<usize> = (0..picked.len())
            .filter(|&i| own.contains(&(picked[i].0, picked[i].1)))
            .collect();
        queue.extend((0..picked.len()).filter(|&i| !own.contains(&(picked[i].0, picked[i].1))));
        let mut next = 0;
        while next < queue.len() {
            let (b, e, t) = picked[queue[next]];
            next += 1;
            let mine = own.contains(&(b, e));
            for k in continuations(&self.s.bodies[b].topo, e) {
                match picked.iter().position(|p| (p.0, p.1) == (b, k)) {
                    None if !propagate => continue,
                    None => {
                        picked.push((b, k, t));
                        queue.insert(next, picked.len() - 1);
                    }
                    Some(i) if picked[i].2 == t => continue,
                    Some(i) => {
                        ensure!(
                            mine && !own.contains(&(b, k)),
                            "the radius must be the same where one edge continues another smoothly"
                        );
                        picked[i].2 = t;
                        queue.insert(next, i);
                    }
                }
                if mine {
                    own.insert((b, k));
                }
            }
        }
        Ok(())
    }

    /// Rounds or bevels edges (body, edge, size) with a tool each.
    fn edge_tools(&mut self, picked: Vec<(usize, usize, Treatment)>, flip: bool) -> Result<()> {
        // Tools come from the topology before any of them is applied.
        let mut tools: Vec<(usize, Arc<Topology>, edge_ops::EdgeTool, usize, Treatment)> = Vec::new();
        // Whole circles between a flat face and a cylinder are rounded directly (truck cannot
        // intersect the tangent torus tool): (index in `picked`, center, axis, radius, the
        // edge's topology).
        let mut rounds: Vec<(usize, P3, P3, f64, Arc<Topology>)> = Vec::new();
        for (i, &(b, e, t)) in picked.iter().enumerate() {
            let topo = &self.s.bodies[b].topo;
            if let (Treatment::Fillet { .. }, &EdgeCurve::Circle { center, axis, radius }) = (t, &topo.edges[e].curve) {
                if edge_ops::full_circle(topo, e) {
                    let dup = rounds
                        .iter()
                        .any(|r| picked[r.0].0 == b && edge_ops::same_circle(r.1, r.3, center, radius));
                    if !dup {
                        rounds.push((i, center, axis, radius, topo.clone()));
                    }
                    continue;
                }
            }
            // The arcs of a whole circle make the same revolved tool: keep one.
            if let EdgeCurve::Circle { center, radius, .. } = topo.edges[e].curve {
                let dup = edge_ops::full_circle(topo, e)
                    && tools.iter().any(|(tb, _, _, te, _)| {
                        *tb == b
                            && matches!(self.s.bodies[b].topo.edges[*te].curve, EdgeCurve::Circle { center: c, radius: r, .. }
                                if edge_ops::same_circle(c, r, center, radius))
                    });
                if dup {
                    continue;
                }
            }
            tools.push((b, topo.clone(), edge_ops::edge_tool(topo, e, t, flip)?, e, t));
        }
        for (_, topo, et, e, t) in tools {
            let op = if et.add { OpKind::Add } else { OpKind::Sub };
            let step = Step {
                feature: self.id,
                instance: 0,
                op,
                tool: et.tool.clone(),
            };
            match self.apply(step, true) {
                Ok(()) => {}
                Err(first) if matches!(t, Treatment::Fillet { .. }) => {
                    // Curved faces: cross them more steeply and try again. `e` counts the edges of
                    // `topo`, from before any tool: the earlier tools have changed the body since.
                    let Ok(et2) = edge_ops::edge_tool_crossing(&topo, e, t, flip, 1e-2) else {
                        return Err(first);
                    };
                    let step = Step {
                        feature: self.id,
                        instance: 0,
                        op,
                        tool: et2.tool,
                    };
                    self.apply(step, true).map_err(|_| first)?;
                }
                Err(e) => return Err(e),
            }
        }
        for (i, center, axis, radius, topo) in rounds {
            let (b, e, t) = picked[i];
            // An earlier round may have split or merged bodies: find the one on this circle.
            let on = |body: &Body| {
                body.topo.edges.iter().any(|ed| {
                    matches!(ed.curve, EdgeCurve::Circle { center: c, radius: r, .. }
                        if edge_ops::same_circle(c, r, center, radius))
                })
            };
            let b = if self.s.bodies.get(b).is_some_and(on) {
                b
            } else {
                self.s
                    .bodies
                    .iter()
                    .position(on)
                    .ok_or_else(|| anyhow!("the edge no longer exists"))?
            };
            match threebcad_kernel::round::round_circle(&self.s.bodies[b].solid, center, axis, radius, t.size()) {
                Ok(solid) => self.direct(b, solid),
                Err(err) if err.to_string().contains("too large") => return Err(err),
                Err(_) => {
                    // Not a plain plane/cylinder rim: try the torus tool.
                    let et = edge_ops::edge_tool_crossing(&topo, e, t, flip, 1e-2)?;
                    let step = Step {
                        feature: self.id,
                        instance: 0,
                        op: if et.add { OpKind::Add } else { OpKind::Sub },
                        tool: et.tool,
                    };
                    self.apply(step, true)?;
                }
            }
        }
        Ok(())
    }

    /// Replaces body `b` by a solid built directly from it.
    fn direct(&mut self, b: usize, solid: Solid) {
        let old = self.s.bodies.remove(b);
        let mut csg = old.csg.clone();
        csg.push(Step {
            feature: self.id,
            instance: 0,
            op: OpKind::Direct,
            tool: old.csg.first().map(|s| s.tool.clone()).unwrap_or_else(|| Tool::Prism {
                regions: Vec::new(),
                plane: Plane::TOP,
                z0: 0.0,
                z1: 0.0,
                draft: None,
            }),
        });
        let src: [(&Topology, &[FaceTag]); 1] = [(&old.topo, &old.tags)];
        let body = self.make_body(solid, &src, csg);
        self.s.bodies.insert(b, body);
    }

    fn base_of(&self, b: usize) -> Result<(Step, Vec<Step>)> {
        let csg = &self.s.bodies[b].csg;
        let (first, rest) = csg.split_first().ok_or_else(|| anyhow!("the body has no history"))?;
        ensure!(
            first.op == OpKind::Add && rest.iter().all(|s| s.op == OpKind::Sub),
            "Shell and Draft work on bodies made of one boss followed by cuts, holes, fillets and chamfers \
             (threads, fillets on round edges and rounded corners must come after them)"
        );
        Ok((first.clone(), rest.to_vec()))
    }

    fn shell(&mut self, faces: &[crate::naming::FaceRef], t: f64, outward: bool) -> Result<()> {
        ensure!(t > 0.0, "the wall thickness must be positive");
        let picks: Vec<(usize, usize)> = faces.iter().map(|f| self.resolve_face(f)).collect::<Result<_>>()?;
        let b = match picks.first() {
            Some(&(b, _)) => b,
            None if self.s.bodies.len() == 1 => 0,
            None => bail!("Select the faces to remove (they pick the body)"),
        };
        ensure!(
            picks.iter().all(|&(pb, _)| pb == b),
            "all removed faces must be on one body"
        );
        let (base, subs) = self.base_of(b)?;
        let removed: Vec<ToolFace> = picks
            .iter()
            .map(|&(_, f)| {
                let tag = self.s.bodies[b].tags[f];
                ensure!(
                    tag.feature == base.feature && tag.instance == base.instance,
                    "Shell can only remove faces of the first boss of the body"
                );
                Ok(tag.face)
            })
            .collect::<Result<_>>()?;
        let margin = t + 1.0;
        // The base prism with each side moved by `side(seg)` and the ends by `start` / `end`
        // (positive = into the material).
        let reshaped = |side: &dyn Fn(usize) -> f64, start: f64, end: f64| -> Result<Tool> {
            match &base.tool {
                Tool::Prism {
                    regions,
                    plane,
                    z0,
                    z1,
                    draft,
                } => {
                    let mut seg = 0;
                    let regions = regions
                        .iter()
                        .map(|r| {
                            let mut lp = |l: &Vec<ProfileSegment>| {
                                let d: Vec<f64> = (0..l.len()).map(|k| side(seg + k)).collect();
                                seg += l.len();
                                offset::offset_loop(l, &d)
                            };
                            Ok(ProfileRegion {
                                outer: lp(&r.outer)?,
                                holes: r.holes.iter().map(&mut lp).collect::<Result<_>>()?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let (lo, hi) = (z0.min(*z1), z0.max(*z1));
                    Ok(Tool::Prism {
                        regions,
                        plane: *plane,
                        z0: lo + start,
                        z1: hi - end,
                        draft: draft.clone(),
                    })
                }
                Tool::Revolution { .. } => {
                    ensure!(removed.is_empty(), "Shell cannot remove faces of a revolved body yet");
                    base.tool.offset(-(start))
                }
                Tool::Shape(_) => bail!("Shell works on extruded and revolved bodies, not on sweeps and lofts"),
            }
        };
        let is_removed = |f: ToolFace| removed.contains(&f);
        let side_removed = |k: usize| is_removed(ToolFace::Side(k));
        let (start_r, end_r) = (is_removed(ToolFace::Start), is_removed(ToolFace::End));
        let carve = |tool: &Tool, cuts: &[Tool]| -> Result<Vec<Solid>> {
            let mut pieces = tool.solids()?;
            for c in cuts {
                let cs = c.solids()?;
                pieces = pieces
                    .iter()
                    .map(|p| {
                        cs.iter().try_fold(vec![p.clone()], |acc, c| {
                            acc.iter()
                                .map(|a| boolean::subtract(a, c))
                                .collect::<Result<Vec<_>>>()
                                .map(|v| v.concat())
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
                    .concat();
            }
            Ok(pieces)
        };
        let sub_tools: Vec<Tool> = subs.iter().map(|s| s.tool.clone()).collect();
        let body = self.s.bodies[b].solid.clone();
        let result: Vec<Solid> = if outward {
            let outer = reshaped(
                &|k| if side_removed(k) { 0.0 } else { -t },
                if start_r { 0.0 } else { -t },
                if end_r { 0.0 } else { -t },
            )?;
            let shrunk: Vec<Tool> = sub_tools.iter().filter_map(|c| c.offset(-t).ok()).collect();
            let ext = reshaped(
                &|k| if side_removed(k) { -margin } else { 0.0 },
                if start_r { -margin } else { 0.0 },
                if end_r { -margin } else { 0.0 },
            )?;
            let mut out = carve(&outer, &shrunk)?;
            for e in carve(&ext, &sub_tools)? {
                out = out
                    .iter()
                    .map(|o| boolean::subtract(o, &e))
                    .collect::<Result<Vec<_>>>()?
                    .concat();
            }
            out
        } else {
            let inner = reshaped(
                &|k| if side_removed(k) { -margin } else { t },
                if start_r { -margin } else { t },
                if end_r { -margin } else { t },
            )?;
            let grown: Vec<Tool> = sub_tools.iter().map(|c| c.offset(t)).collect::<Result<_>>()?;
            let mut out = vec![body];
            for i in carve(&inner, &grown)? {
                out = out
                    .iter()
                    .map(|o| boolean::subtract(o, &i))
                    .collect::<Result<Vec<_>>>()?
                    .concat();
            }
            out
        };
        ensure!(!result.is_empty(), "the wall thickness removes the whole body");
        let old = self.s.bodies.remove(b);
        let mut csg = old.csg.clone();
        csg.push(Step {
            feature: self.id,
            instance: 0,
            op: OpKind::Sub,
            tool: base.tool.clone(),
        });
        for s in result {
            let src: [(&Topology, &[FaceTag]); 1] = [(&old.topo, &old.tags)];
            let body = self.make_body(s, &src, csg.clone());
            self.s.bodies.push(body);
        }
        Ok(())
    }

    fn hole(&mut self, h: &History, hole: &Hole) -> Result<()> {
        let (sketch, plane) = self.sketch(h, hole.sketch)?;
        let size = holes::find(hole.standard, &hole.size).ok_or_else(|| anyhow!("unknown hole size {}", hole.size))?;
        let points: Vec<[f64; 2]> = sketch
            .point_ids()
            .filter(|&p| sketch.entities_at(p).is_empty())
            .map(|p| sketch.point(p))
            .collect();
        ensure!(!points.is_empty(), "Add sketch points to place the holes");
        // Drill into the material: flip the plane so its normal points down the hole.
        let down = Plane {
            origin: plane.origin,
            x: plane.x,
            y: plane.y.map(|v| -v),
        };
        let pts: Vec<[f64; 2]> = points.iter().map(|p| [p[0], -p[1]]).collect();
        let n = down.normal();
        let regions_at =
            |r: f64| -> Vec<ProfileRegion> { pts.iter().map(|&c| threebcad_kernel::tool::disc(c, r)).collect() };
        let depth = match &hole.end {
            End::ThroughAll => {
                let all: Vec<ProfileRegion> = regions_at(size.clearance / 2.0);
                self.depth(&End::ThroughAll, &down, &all, n)?
            }
            other => self.depth(other, &down, &regions_at(1.0), n)?,
        };
        // Through All runs past the part, and a screw cannot seat in that margin.
        let material = if hole.end == End::ThroughAll {
            depth - THROUGH_MARGIN
        } else {
            depth
        };
        let r = size.drill(hole.kind) / 2.0;
        // Start above the face so the tool never lies in it.
        let top = -0.01;
        // Half profile (radius, depth) of a stepped hole, turned about the hole's axis as one tool:
        // truck handles that far better than stacked cylinders.
        let profile: Option<Vec<[f64; 2]>> = match hole.kind {
            HoleKind::Counterbore => {
                ensure!(
                    size.cbore_depth < material,
                    "the hole is shallower than its counterbore"
                );
                let rc = size.cbore_diameter / 2.0;
                Some(vec![
                    [0.0, top],
                    [rc, top],
                    [rc, size.cbore_depth],
                    [r, size.cbore_depth],
                    [r, depth],
                    [0.0, depth],
                ])
            }
            HoleKind::Countersink => {
                let half = (size.csk_angle / 2.0).to_radians();
                let rc = size.csk_diameter / 2.0;
                let cone = (rc - r) / half.tan();
                ensure!(cone < material, "the hole is shallower than its countersink");
                Some(vec![
                    [0.0, top],
                    [rc - top * half.tan(), top],
                    [r, cone],
                    [r, depth],
                    [0.0, depth],
                ])
            }
            HoleKind::Tapped | HoleKind::Simple => None,
        };
        if hole.kind == HoleKind::Tapped {
            self.s.threads.insert(self.id, size.thread(hole.standard));
        }
        let tools: Vec<Tool> = match profile {
            None => vec![Tool::Prism {
                regions: regions_at(r),
                plane: down,
                z0: top,
                z1: depth,
                draft: None,
            }],
            Some(pts_rz) => pts
                .iter()
                .map(|&c| {
                    Ok(Tool::Revolution {
                        regions: vec![threebcad_kernel::tool::polygon(&pts_rz)?],
                        plane: Plane {
                            origin: down.to_world(c),
                            x: down.x,
                            y: n,
                        },
                        axis: ([0.0, 0.0], [0.0, 1.0]),
                        a0: 0.0,
                        a1: TAU,
                    })
                })
                .collect::<Result<_>>()?,
        };
        for tool in tools {
            self.apply(
                Step {
                    feature: self.id,
                    instance: 0,
                    op: OpKind::Sub,
                    tool,
                },
                true,
            )?;
        }
        Ok(())
    }

    fn pattern(&mut self, seeds: &Seeds, mats: &[[[f64; 4]; 4]], merge: bool) -> Result<()> {
        ensure!(
            mats.len() < MAX_INSTANCES,
            "a pattern can have at most {MAX_INSTANCES} instances, this one has {}",
            mats.len() + 1
        );
        match seeds {
            Seeds::Features(fs) => {
                ensure!(!fs.is_empty(), "Select features to repeat");
                let steps: Vec<Step> = fs
                    .iter()
                    .flat_map(|f| self.s.ops.get(f).cloned().unwrap_or_default())
                    .collect();
                ensure!(!steps.is_empty(), "the selected features add or remove no material");
                let mut failed = Vec::new();
                for (k, m) in mats.iter().enumerate() {
                    for s in &steps {
                        let step = Step {
                            feature: self.id,
                            instance: k as u32 + 1,
                            op: s.op,
                            tool: s.tool.transformed(*m),
                        };
                        if self.apply(step, true).is_err() {
                            failed.push(k + 2);
                        }
                    }
                }
                failed.dedup();
                if !failed.is_empty() {
                    let list: Vec<String> = failed.iter().map(|k| k.to_string()).collect();
                    self.warn(format!(
                        "instance(s) {} could not be built and were skipped",
                        list.join(", ")
                    ));
                }
                Ok(())
            }
            Seeds::Bodies => {
                let originals = self.s.bodies.clone();
                ensure!(!originals.is_empty(), "there are no bodies to repeat");
                for (k, m) in mats.iter().enumerate() {
                    for b in &originals {
                        let solid = boolean::transformed(&b.solid, *m);
                        let topo = analyze(&solid);
                        let tags = b
                            .tags
                            .iter()
                            .map(|t| FaceTag {
                                instance: t.instance + 1000 * (k as u32 + 1),
                                ..*t
                            })
                            .collect::<Vec<_>>();
                        // Mirroring/rotating keeps the face order, so tags carry over one to one.
                        let tags = if tags.len() == topo.faces.len() {
                            tags
                        } else {
                            naming::inherit_tags(&topo, &[], self.id)
                        };
                        let csg: Vec<Step> = b
                            .csg
                            .iter()
                            .map(|s| Step {
                                tool: s.tool.transformed(*m),
                                ..s.clone()
                            })
                            .collect();
                        let body = Body { solid, topo, tags, csg };
                        if merge {
                            let mut merged = false;
                            for other in self.s.bodies.iter_mut() {
                                if let Ok(Some(u)) = boolean::union(&other.solid, &body.solid) {
                                    let topo = analyze(&u);
                                    let src: [(&Topology, &[FaceTag]); 2] =
                                        [(&other.topo, &other.tags), (&body.topo, &body.tags)];
                                    let tags = naming::inherit_tags(&topo, &src, self.id);
                                    other.csg.extend(body.csg.iter().cloned());
                                    *other = Body {
                                        solid: u,
                                        topo,
                                        tags,
                                        csg: other.csg.clone(),
                                    };
                                    merged = true;
                                    break;
                                }
                            }
                            if !merged {
                                self.s.bodies.push(body);
                            }
                        } else {
                            self.s.bodies.push(body);
                        }
                    }
                }
                Ok(())
            }
        }
    }

    /// Replays a body's history with some steps changed; keeps the piece nearest the old body.
    fn replay(&self, csg: &[Step], near: P3) -> Result<Body> {
        ensure!(
            csg.iter().all(|s| s.op != OpKind::Direct),
            "this body has a thread or a rounded circular edge, which cannot be rebuilt this way; \
             put this feature before them in the tree"
        );
        let mut bodies: Vec<Tagged> = Vec::new();
        for (i, s) in csg.iter().enumerate() {
            let sub_eval = Eval {
                s: Rebuild::default(),
                id: s.feature,
                shifted: Cell::new(false),
            };
            let pieces = sub_eval.tool_bodies(&s.tool, s.instance)?;
            if i == 0 {
                bodies = pieces;
                continue;
            }
            let mut next = Vec::new();
            for (solid, topo, tags) in &bodies {
                for (ts, tt, tg) in &pieces {
                    let res = match s.op {
                        OpKind::Add => boolean::union(solid, ts)?.into_iter().collect(),
                        OpKind::Sub => boolean::subtract(solid, ts)?,
                        OpKind::Keep => boolean::intersect(solid, ts)?,
                        OpKind::Direct => unreachable!("checked above"),
                    };
                    for r in res {
                        let rt = analyze(&r);
                        let src: [(&Topology, &[FaceTag]); 2] = [(topo, tags), (tt, tg)];
                        let rtags = naming::inherit_tags(&rt, &src, s.feature);
                        next.push((r, rt, rtags));
                    }
                }
            }
            bodies = next;
        }
        let (solid, topo, tags) = bodies
            .into_iter()
            .min_by(|a, b| {
                let d = |t: &Topology| t.faces.first().map_or(f64::INFINITY, |f| norm(sub(f.sample, near)));
                d(&a.1).total_cmp(&d(&b.1))
            })
            .ok_or_else(|| anyhow!("nothing is left of the body"))?;
        Ok(Body {
            solid,
            topo,
            tags,
            csg: csg.to_vec(),
        })
    }

    fn draft(&mut self, neutral: &PlaneRef, faces: &[crate::naming::FaceRef], angle: f64) -> Result<()> {
        ensure!(!faces.is_empty(), "Select faces to draft");
        let np = self.plane_of(neutral)?;
        let picks: Vec<(usize, usize)> = faces.iter().map(|f| self.resolve_face(f)).collect::<Result<_>>()?;
        let b = picks[0].0;
        ensure!(
            picks.iter().all(|&(pb, _)| pb == b),
            "all drafted faces must be on one body"
        );
        let mut csg = self.s.bodies[b].csg.clone();
        for &(_, f) in &picks {
            let tag = self.s.bodies[b].tags[f];
            let ToolFace::Side(seg) = tag.face else {
                bail!("only side walls of an extrusion can be drafted");
            };
            let sample = self.s.bodies[b].topo.faces[f].sample;
            // The seeds of a mirror or pattern share a feature and instance: take this wall's own.
            let step = csg
                .iter_mut()
                .filter(|s| {
                    s.feature == tag.feature && s.instance == tag.instance && matches!(s.tool, Tool::Prism { .. })
                })
                .min_by(|x, y| {
                    let d = |s: &Step| s.tool.side_distance(sample, seg);
                    d(x).total_cmp(&d(y))
                })
                .filter(|s| s.tool.side_distance(sample, seg).is_finite())
                .ok_or_else(|| anyhow!("only side walls of an extrusion can be drafted"))?;
            let total: usize = step
                .tool
                .regions()
                .iter()
                .map(|r| r.outer.len() + r.holes.iter().map(Vec::len).sum::<usize>())
                .sum();
            if let Tool::Prism { plane, draft, .. } = &mut step.tool {
                let n = plane.normal();
                let along = dot(np.normal(), n);
                ensure!(
                    along.abs() > 1.0 - 1e-6,
                    "the neutral plane must be parallel to the extrusion's sketch"
                );
                let neutral_z = dot(sub(np.origin, plane.origin), n);
                let d = draft.get_or_insert(Draft {
                    neutral: neutral_z,
                    angles: vec![0.0; total],
                });
                if d.angles.len() != total {
                    d.angles = vec![d.angles[0]; total];
                }
                d.neutral = neutral_z;
                d.angles[seg] = angle * along.signum();
            }
        }
        let near = self.s.bodies[b].topo.faces.first().map_or([0.0; 3], |f| f.sample);
        let mut body = self.replay(&csg, near)?;
        body.csg.push(Step {
            feature: self.id,
            instance: 0,
            op: OpKind::Sub,
            tool: csg[0].tool.clone(),
        });
        body.csg = csg;
        self.s.bodies[b] = body;
        Ok(())
    }

    fn rib(&mut self, h: &History, sketch_id: FeatureId, thickness: f64, both: bool, flip: bool) -> Result<()> {
        ensure!(thickness > 0.0, "the rib thickness must be positive");
        let (sketch, plane) = self.sketch(h, sketch_id)?;
        let chains = chains_of(sketch);
        ensure!(!chains.is_empty(), "Draw an open line for the rib");
        let (lo, hi) = self
            .body_bbox()
            .ok_or_else(|| anyhow!("a rib needs a part to grow into"))?;
        let center = scale3(add3(lo, hi), 0.5);
        let c2 = plane.to_local(center);
        let (z0, z1) = if both {
            (-thickness / 2.0, thickness / 2.0)
        } else {
            (0.0, thickness)
        };
        let tris: Vec<[P3; 3]> = self
            .s
            .bodies
            .iter()
            .flat_map(|b| b.topo.faces.iter().flat_map(|f| f.tris.iter().copied()))
            .collect();
        let n = plane.normal();
        // Rays at the middle and near both faces of the rib.
        let heights = [(z0 + z1) / 2.0, z0 + 0.05 * thickness, z1 - 0.05 * thickness];
        let world = |p: [f64; 2], z: f64| add3(plane.to_world(p), scale3(n, z));
        let dir3 = |d: [f64; 2]| unit(add3(scale3(plane.x, d[0]), scale3(plane.y, d[1])));
        let mut regions = Vec::new();
        for chain in &chains {
            let mut pts = rib_samples(chain);
            // Open ends in the air run on to the nearest wall along their direction.
            for end in [false, true] {
                let (p, q) = if end {
                    (pts[pts.len() - 1], pts[pts.len() - 2])
                } else {
                    (pts[0], pts[1])
                };
                let t = [p[0] - q[0], p[1] - q[1]];
                let l = t[0].hypot(t[1]);
                let pw = world(p, heights[0]);
                if l < 1e-12 || inside(pw, &tris) || tris.iter().any(|&t| topology::point_triangle(pw, t) < 1e-4) {
                    continue;
                }
                let t = [t[0] / l, t[1] / l];
                let Some((e, x)) = entry_exit(world(p, heights[0]), dir3(t), &tris) else {
                    continue;
                };
                let go = e + (thickness).min((x - e) / 2.0);
                let k = ((go / 2.0).ceil() as usize).clamp(1, 16);
                let ext: Vec<[f64; 2]> = (1..=k)
                    .map(|i| {
                        [
                            p[0] + t[0] * go * i as f64 / k as f64,
                            p[1] + t[1] * go * i as f64 / k as f64,
                        ]
                    })
                    .collect();
                if end {
                    pts.extend(ext);
                } else {
                    pts.splice(0..0, ext.into_iter().rev());
                }
            }
            // Which side the rib grows to: the nearer wall from the line's middle, unless flipped.
            let m = pts.len() / 2;
            let tang = |i: usize| {
                let (a, b) = (pts[i.saturating_sub(1)], pts[(i + 1).min(pts.len() - 1)]);
                let l = (b[0] - a[0]).hypot(b[1] - a[1]).max(1e-300);
                [(b[0] - a[0]) / l, (b[1] - a[1]) / l]
            };
            let left_of = |i: usize| {
                let t = tang(i);
                [-t[1], t[0]]
            };
            let lm = left_of(m);
            let pm = world(pts[m], heights[0]);
            let towards_left = match (
                entry_exit(pm, dir3(lm), &tris).map(|h| h.0),
                entry_exit(pm, dir3([-lm[0], -lm[1]]), &tris).map(|h| h.0),
            ) {
                (Some(l), Some(r)) => l <= r,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => lm[0] * (c2[0] - pts[m][0]) + lm[1] * (c2[1] - pts[m][1]) > 0.0,
            };
            let side = if towards_left != flip { 1.0 } else { -1.0 };
            // How far each sample reaches: into the nearest wall by up to the thickness, never
            // through it.
            let mut reach: Vec<Option<f64>> = Vec::with_capacity(pts.len());
            for (i, &p) in pts.iter().enumerate() {
                let d = left_of(i).map(|v| v * side);
                // On or in a wall already: the neighbours decide.
                let pw = world(p, heights[0]);
                if inside(pw, &tris) || tris.iter().any(|&t| topology::point_triangle(pw, t) < 1e-4) {
                    reach.push(None);
                    continue;
                }
                let mut entry: Option<f64> = None;
                let mut exit = f64::INFINITY;
                for &z in &heights {
                    if let Some((e, x)) = entry_exit(world(p, z), dir3(d), &tris) {
                        entry = Some(entry.map_or(e, |m: f64| m.max(e)));
                        exit = exit.min(x);
                    }
                }
                reach.push(entry.map(|e| e + thickness.min(((exit - e) / 2.0).max(0.0))));
            }
            ensure!(reach.iter().any(Option::is_some), "the rib does not reach the part");
            // Samples that miss (past the part's edge) take their nearest neighbour's reach.
            let filled: Vec<f64> = (0..reach.len())
                .map(|i| {
                    (0..reach.len())
                        .filter_map(|k| reach[k].map(|r| (i.abs_diff(k), r)))
                        .min_by_key(|x| x.0)
                        .unwrap()
                        .1
                })
                .collect();
            let mut poly = pts.clone();
            for i in (0..pts.len()).rev() {
                let d = left_of(i).map(|v| v * side);
                poly.push([pts[i][0] + d[0] * filled[i], pts[i][1] + d[1] * filled[i]]);
            }
            regions.push(threebcad_kernel::tool::polygon(&drop_collinear(poly))?);
        }
        let tool = Tool::Prism {
            regions,
            plane,
            z0,
            z1,
            draft: None,
        };
        let ribs = tool.solids()?;
        ensure!(!ribs.is_empty(), "the rib does not reach the part");
        for r in ribs {
            let t = analyze(&r);
            let tags = naming::tool_tags(&t, &tool, self.id, 0, 0);
            let mut merged = false;
            for i in 0..self.s.bodies.len() {
                if let Ok(Some(u)) = boolean::union(&self.s.bodies[i].solid, &r) {
                    let old = &self.s.bodies[i];
                    let mut csg = old.csg.clone();
                    csg.push(Step {
                        feature: self.id,
                        instance: 0,
                        op: OpKind::Add,
                        tool: tool.clone(),
                    });
                    let src: [(&Topology, &[FaceTag]); 2] = [(&old.topo, &old.tags), (&t, &tags)];
                    self.s.bodies[i] = self.make_body(u, &src, csg);
                    merged = true;
                    break;
                }
            }
            ensure!(merged, "the rib does not touch the part");
        }
        Ok(())
    }
}

/// Evaluates every feature above the rollback bar, reusing cached results for the unchanged
/// features at the start of the tree.
pub fn rebuild(h: &mut History, cache: &mut Vec<CacheEntry>) -> Rebuild {
    let order: Vec<FeatureId> = h.iter().map(|(id, _)| id).take(h.rollback()).collect();
    let suppressed: Vec<bool> = order.iter().map(|&id| h.is_suppressed(id)).collect();
    let reuse = cache
        .iter()
        .zip(order.iter().zip(&suppressed))
        .take_while(|(c, (&id, &sup))| c.id == id && c.suppressed == sup && h.get(id) == Some(&c.feature))
        .count();
    cache.truncate(reuse);
    let mut state = cache.last().map(|c| c.after.clone()).unwrap_or_default();
    state.evaluated = 0;
    for (i, &id) in order.iter().enumerate().skip(reuse) {
        if !suppressed[i] {
            let mut ev = Eval {
                s: std::mem::take(&mut state),
                id,
                shifted: Cell::new(false),
            };
            let bodies = ev.s.bodies.clone();
            // The geometry library can panic deep in a boolean or a tessellation; that is this
            // feature failing, not the whole rebuild.
            let result = threebcad_kernel::caught(|| ev.run(h)).unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "the geometry kernel could not compute this feature; try other sizes or move it slightly"
                ))
            });
            if ev.shifted.get() {
                ev.warn("a face or edge this feature uses was split differently since it was picked: check it is still the right one");
            }
            state = ev.s;
            if let Err(e) = result {
                // A failed feature changes nothing, even if some of its tools went through.
                state.bodies = bodies;
                state.errors.insert(id, e.to_string());
            }
            state.evaluated += 1;
        }
        if let Some(f) = h.get(id) {
            cache.push(CacheEntry {
                id,
                feature: f.clone(),
                suppressed: suppressed[i],
                after: state.clone(),
            });
        }
    }
    state
}
