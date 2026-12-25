//! Fillets and chamfers built straight into the B-Rep, for the edges truck's booleans cannot treat:
//! corners where three or more rounded edges meet, and edges that are neither straight nor circular.
//!
//! Edges that continue one another smoothly form a chain. Along a chain a ball (or, for a chamfer, a
//! chord) is rolled between the two faces: every station gives the points where it touches them and
//! the profile between those points. The faces are cut back to the contact curves, a blend face is
//! skinned between them, and each end of a chain is closed by what it runs into: the next face, one
//! other chain (a mitre) or a corner patch. Neighbouring faces share their edges, so the body stays
//! closed without a boolean.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::f64::consts::PI;

use anyhow::{anyhow, bail, ensure, Result};
use nalgebra::{DMatrix, DVector};
use truck_modeling::*;

use crate::edge_ops::{full_circle, radius_law, same_circle, RunOut, Treatment};
use crate::round::oriented;
use crate::skin::{arc_piece, through, Piece};
use crate::topology::{cross, dot, norm, sub, unit, EdgeCurve, Topology, P3};

/// The shape of a fillet across the edge. All of them touch the faces where the ball of the fillet's
/// radius does.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub enum Profile {
    #[default]
    Circular,
    /// `rho` is how far the curve goes from the chord (0) to the corner (1).
    Conic { rho: f64 },
    /// As curved as each face where it meets it.
    Curvature,
}

/// One edge to round or bevel.
#[derive(Clone, Debug)]
pub struct Pick {
    /// Index in [`Topology::edges`].
    pub edge: usize,
    pub treatment: Treatment,
    /// Swaps which face gets a chamfer's `d1`.
    pub flip: bool,
    /// The shape of a fillet; chamfers have none.
    pub profile: Profile,
    /// Where the blend stops short of a corner patch: distance from each of the edge's vertices.
    pub setback: [f64; 2],
}

/// The blended body, and for each of its faces the face of the old body it is a part of (`None` for
/// new ones).
pub struct Blended {
    pub solid: Solid,
    pub from: Vec<Option<usize>>,
}

fn p3(p: Point3) -> P3 {
    [p.x, p.y, p.z]
}

fn v3(v: Vector3) -> P3 {
    [v.x, v.y, v.z]
}

fn pt(p: P3) -> Point3 {
    Point3::new(p[0], p[1], p[2])
}

fn along(p: P3, d: P3, s: f64) -> P3 {
    std::array::from_fn(|i| p[i] + d[i] * s)
}

/// The curve through `f` on 0..1.
fn smooth(f: impl Fn(f64) -> Result<P3>) -> Result<Curve> {
    let mut n = 48;
    let mut points = (0..=n).map(|i| f(i as f64 / n as f64)).collect::<Result<Vec<_>>>()?;
    loop {
        let params: Vec<f64> = (0..=n).map(|i| i as f64 / n as f64).collect();
        let values: Vec<_> = points.iter().map(|p| vec![[p[0], p[1], p[2], 1.0]]).collect();
        let (knots, mut cols) = through(&params, &values)?;
        let piece = Piece {
            cps: cols.remove(0),
            knots,
        };
        let between = (0..n)
            .map(|i| f((i as f64 + 0.5) / n as f64))
            .collect::<Result<Vec<_>>>()?;
        let off = |(i, p): (usize, &P3)| norm(sub(piece.eval((i as f64 + 0.5) / n as f64), *p));
        if n >= 384 || between.iter().enumerate().map(off).fold(0.0, f64::max) < 2e-6 {
            return Ok(piece.curve());
        }
        // A sharp profile turns quickly in its middle.
        points = points[..n]
            .iter()
            .zip(&between)
            .flat_map(|(a, b)| [*a, *b])
            .chain([points[n]])
            .collect();
        n *= 2;
    }
}

/// Parameters of `n` + 1 points spread evenly along a section, whose own are denser where it is sharp.
fn evenly(p: &Piece, n: usize) -> Vec<f64> {
    const FINE: usize = 1024;
    let points: Vec<P3> = (0..=FINE).map(|i| p.eval(i as f64 / FINE as f64)).collect();
    let mut length = vec![0.0];
    for w in points.windows(2) {
        length.push(length[length.len() - 1] + norm(sub(w[1], w[0])));
    }
    (0..=n)
        .map(|i| {
            let want = length[FINE] * i as f64 / n as f64;
            let k = length.partition_point(|&l| l < want).clamp(1, FINE);
            let f = (want - length[k - 1]) / (length[k] - length[k - 1]).max(1e-300);
            (k as f64 - 1.0 + f.min(1.0)) / FINE as f64
        })
        .collect()
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// How errors name a vertex.
fn at(p: P3) -> String {
    let r = p.map(|v| (v * 100.0).round() / 100.0 + 0.0);
    format!("({}, {}, {})", r[0], r[1], r[2])
}

/// Newton's method (least squares when there are more equations than unknowns) from `x`; the
/// solution once the residual is below `tol`.
fn newton(mut x: Vec<f64>, step: &[f64], tol: f64, f: impl Fn(&[f64]) -> Vec<f64>) -> Option<Vec<f64>> {
    let size = |r: &[f64]| r.iter().map(|v| v * v).sum::<f64>().sqrt();
    let mut r = f(&x);
    for _ in 0..40 {
        let now = size(&r);
        if !now.is_finite() {
            return None;
        }
        if now < 1e-12 {
            break;
        }
        let mut jac = DMatrix::zeros(r.len(), x.len());
        for j in 0..x.len() {
            let (mut hi, mut lo) = (x.clone(), x.clone());
            hi[j] += step[j];
            lo[j] -= step[j];
            let (hi, lo) = (f(&hi), f(&lo));
            for i in 0..r.len() {
                jac[(i, j)] = (hi[i] - lo[i]) / (2.0 * step[j]);
            }
        }
        let d = jac.svd(true, true).solve(&DVector::from_column_slice(&r), 1e-13).ok()?;
        // Halve the step until it helps.
        let mut s = 1.0;
        let next = loop {
            let y: Vec<f64> = x.iter().zip(d.iter()).map(|(x, d)| x - s * d).collect();
            let ry = f(&y);
            if size(&ry) < now {
                break Some((y, ry));
            }
            s *= 0.5;
            if s < 1e-3 {
                break None;
            }
        };
        match next {
            Some((y, ry)) => (x, r) = (y, ry),
            None => break,
        }
    }
    (size(&r) < tol).then_some(x)
}

/// A face's surface, continued past the end of its parameters (to second order, so what is built on
/// it stays smooth there) and facing out of the body.
struct Surf {
    s: Surface,
    sign: f64,
    range: [Option<(f64, f64)>; 2],
}

impl Surf {
    fn new(f: &Face) -> Surf {
        let s = f.surface();
        let range = match &s {
            Surface::Plane(_) => [None, None],
            Surface::BSplineSurface(b) => {
                let (u, v) = b.range_tuple();
                [Some(u), Some(v)]
            }
            Surface::NurbsSurface(b) => {
                let (u, v) = b.range_tuple();
                [Some(u), Some(v)]
            }
            Surface::RevolutedCurve(r) => match r.entity().entity_curve() {
                Curve::Line(_) => [None, None],
                c => [Some(c.range_tuple()), None],
            },
        };
        let sign = if f.orientation() { 1.0 } else { -1.0 };
        Surf { s, sign, range }
    }

    fn inside(&self, uv: [f64; 2]) -> [f64; 2] {
        std::array::from_fn(|i| self.range[i].map_or(uv[i], |(a, b)| uv[i].clamp(a, b)))
    }

    /// The point, and the derivatives along u and v.
    fn frame(&self, uv: [f64; 2]) -> (P3, P3, P3) {
        let c = self.inside(uv);
        let (u, v) = (c[0], c[1]);
        let (p, du, dv) = (p3(self.s.subs(u, v)), v3(self.s.uder(u, v)), v3(self.s.vder(u, v)));
        let (a, b) = (uv[0] - u, uv[1] - v);
        if a == 0.0 && b == 0.0 {
            return (p, du, dv);
        }
        // From the first derivatives a step inside: truck gives half of a B-spline surface's second
        // derivatives.
        let step = |i: usize, past: f64| {
            let h = 1e-5 * self.range[i].map_or(1.0, |(a, b)| b - a);
            if past > 0.0 {
                -h
            } else {
                h
            }
        };
        let (hu, hv) = (step(0, a), step(1, b));
        let slope = |x: Vector3, x0: P3, h: f64| sub(v3(x), x0).map(|d| d / h);
        let uu = slope(self.s.uder(u + hu, v), du, hu);
        let w = slope(self.s.vder(u + hu, v), dv, hu);
        let vv = slope(self.s.vder(u, v + hv), dv, hv);
        let sum = |terms: &[(P3, f64)]| terms.iter().fold([0.0; 3], |q, (d, k)| along(q, *d, *k));
        (
            sum(&[
                (p, 1.0),
                (du, a),
                (dv, b),
                (uu, a * a / 2.0),
                (w, a * b),
                (vv, b * b / 2.0),
            ]),
            sum(&[(du, 1.0), (uu, a), (w, b)]),
            sum(&[(dv, 1.0), (w, a), (vv, b)]),
        )
    }

    fn at(&self, uv: [f64; 2]) -> P3 {
        self.frame(uv).0
    }

    fn normal(&self, uv: [f64; 2]) -> P3 {
        let c = self.inside(uv);
        let n = if c == uv {
            v3(self.s.normal(uv[0], uv[1]))
        } else {
            let (_, du, dv) = self.frame(uv);
            unit(cross(du, dv))
        };
        n.map(|v| v * self.sign)
    }

    fn near(&self, p: P3, hint: Option<[f64; 2]>) -> Option<[f64; 2]> {
        let search = |hint| self.s.search_nearest_parameter(pt(p), hint, 100).map(|(u, v)| [u, v]);
        let off = |uv: [f64; 2]| norm(sub(self.at(uv), p));
        // From a hint the search can end on the far side of a round face, the farthest point.
        hint.and_then(|h| search(SPHint2D::Parameter(h[0], h[1])).filter(|&uv| off(uv) <= off(h) + 1e-9))
            .or_else(|| search(SPHint2D::None))
    }

    /// How curved the surface is at `uv` along the unit tangent `d`; positive when it bends to its
    /// normal. `h` is the length to measure it over.
    fn bend(&self, uv: [f64; 2], d: P3, h: f64) -> f64 {
        if let Surface::Plane(_) = self.s {
            return 0.0;
        }
        let (q, n) = (self.at(uv), self.normal(uv));
        let off = |h: f64| {
            let p = along(q, d, h);
            self.near(p, Some(uv)).map_or(0.0, |x| dot(sub(self.at(x), q), n))
        };
        (off(h) + off(-h)) / (h * h)
    }

    /// Parameter steps that move a point about `d`.
    fn steps(&self, uv: [f64; 2], d: f64) -> [f64; 2] {
        let c = self.inside(uv);
        [self.s.uder(c[0], c[1]), self.s.vder(c[0], c[1])].map(|v| d / v.magnitude().max(1e-6))
    }
}

/// The profile at one station: from its contact on face A to the one on face B.
#[derive(Clone)]
struct Section {
    piece: Piece,
    /// Outward normals of the faces at the contacts.
    normals: [P3; 2],
    /// The ball's center (circular fillets).
    center: Option<P3>,
}

impl Section {
    fn end(&self, side: usize) -> P3 {
        if side == 0 {
            self.piece.start()
        } else {
            self.piece.end()
        }
    }
}

/// The path of one edge of a chain, on 0..1.
enum Path {
    Line {
        a: P3,
        b: P3,
    },
    Arc {
        center: P3,
        x: P3,
        y: P3,
        radius: f64,
        sweep: f64,
    },
    Curve {
        c: Curve,
        t0: f64,
        t1: f64,
    },
}

impl Path {
    /// Point and unit tangent.
    fn at(&self, t: f64) -> (P3, P3) {
        match self {
            Path::Line { a, b } => (along(*a, sub(*b, *a), t), unit(sub(*b, *a))),
            Path::Arc {
                center,
                x,
                y,
                radius,
                sweep,
            } => {
                let (s, c) = (sweep * t).sin_cos();
                let p = std::array::from_fn(|i| center[i] + radius * (c * x[i] + s * y[i]));
                let d = std::array::from_fn(|i| sweep.signum() * (c * y[i] - s * x[i]));
                (p, d)
            }
            Path::Curve { c, t0, t1 } => {
                let u = lerp(*t0, *t1, t.clamp(0.0, 1.0));
                let past = lerp(*t0, *t1, t) - u;
                let (p, d, dd) = (p3(c.subs(u)), v3(c.der(u)), v3(c.der2(u)));
                (
                    along(along(p, d, past), dd, past * past / 2.0),
                    unit(along(d, dd, past)),
                )
            }
        }
    }

    fn curve(c: Curve) -> Result<Path> {
        const FINE: usize = 1024;
        const N: usize = 256;
        let (a, b) = c.range_tuple();
        if !matches!(c, Curve::IntersectionCurve(_)) {
            return Ok(Path::Curve { c, t0: a, t1: b });
        }
        // The curves booleans make run at an uneven speed, which nothing smooth can be built on:
        // refitted by length.
        let point = |f: f64| p3(c.subs(lerp(a, b, f)));
        let mut done = vec![0.0; FINE + 1];
        let mut prev = point(0.0);
        for i in 1..=FINE {
            let p = point(i as f64 / FINE as f64);
            done[i] = done[i - 1] + norm(sub(p, prev));
            prev = p;
        }
        let points: Vec<P3> = (0..=N)
            .map(|i| {
                let want = done[FINE] * i as f64 / N as f64;
                let k = done.partition_point(|&d| d < want).clamp(1, FINE);
                let f = (want - done[k - 1]) / (done[k] - done[k - 1]).max(1e-300);
                point((k as f64 - 1.0 + f) / FINE as f64)
            })
            .collect();
        let mut params = vec![0.0; N + 1];
        for i in 1..=N {
            params[i] = params[i - 1] + norm(sub(points[i], points[i - 1]));
        }
        let values: Vec<_> = points.iter().map(|p| vec![[p[0], p[1], p[2], 1.0]]).collect();
        let (knots, cols) = through(&params, &values)?;
        let cps = cols[0].clone();
        let c = Piece { cps, knots }.curve();
        Ok(Path::Curve { c, t0: 0.0, t1: 1.0 })
    }

    /// The station `d` along the path from its start, or from its end.
    fn station(&self, d: f64, length: f64, from_end: bool) -> f64 {
        const N: usize = 512;
        let turn = |t: f64| if from_end { 1.0 - t } else { t };
        if !matches!(self, Path::Curve { .. }) {
            return turn(d / length);
        }
        let (mut done, mut prev) = (0.0, self.at(turn(0.0)).0);
        for i in 1..=N {
            let p = self.at(turn(i as f64 / N as f64)).0;
            let step = norm(sub(p, prev));
            if done + step >= d {
                return turn((i as f64 - 1.0 + (d - done) / step) / N as f64);
            }
            (done, prev) = (done + step, p);
        }
        turn(1.0)
    }
}

/// An edge of a chain, running with face A on its left.
struct Link {
    pick: usize,
    edge: Edge,
    path: Path,
    /// Faces A and B.
    faces: [usize; 2],
    length: f64,
}

/// Contact parameters found so far, to start the next search from: (faces, station, parameters).
type Known = Vec<([usize; 2], f64, Vec<f64>)>;

/// A full round: the blend replaces the face between its two.
#[derive(Clone, Copy)]
struct Full {
    center: usize,
    /// The side of the chain across the center face from its edge, and the edge there.
    far: usize,
    edge: EdgeID,
}

/// A radius that changes along a chain.
struct Law {
    /// [position 0..1, radius], sorted. Round a rim they run over a turn before and after it too.
    points: Vec<[f64; 2]>,
    /// A rim's center, and its directions at 0 and a quarter turn; positions are angles from there.
    around: Option<[P3; 3]>,
    /// The chain runs against the edge's own direction.
    back: bool,
}

/// Edges that continue one another. Stations on it are lengths from its start.
struct Chain {
    links: Vec<Link>,
    /// The station of every joint: before, between and after the links.
    joints: Vec<f64>,
    closed: bool,
    convex: bool,
    /// With a `law`, the largest radius.
    treatment: Treatment,
    profile: Profile,
    law: Option<Law>,
    /// For each side, where the contact crosses from the face of link k − 1 to that of link k
    /// (k = 0..=links); the ends of an open chain are open.
    breaks: [Vec<f64>; 2],
    full: Option<Full>,
    known: RefCell<Known>,
}

struct Body<'a> {
    faces: Vec<Face>,
    surfs: Vec<Surf>,
    topo: &'a Topology,
}

/// Where a chain stops at a vertex: the curve across the blend and the stations it covers.
struct Cap {
    /// From the contact on face A to the one on face B.
    edges: Vec<Edge>,
    span: (f64, f64),
}

impl Chain {
    fn length(&self) -> f64 {
        *self.joints.last().expect("a chain has joints")
    }

    /// The link a station is on, and where on it (0..1, more or less past an open end).
    fn local(&self, t: f64) -> (usize, f64) {
        let t = if self.closed { t.rem_euclid(self.length()) } else { t };
        let k = self.joints.partition_point(|&j| j <= t).clamp(1, self.links.len()) - 1;
        (k, (t - self.joints[k]) / self.links[k].length)
    }

    fn path(&self, t: f64) -> (P3, P3) {
        let (k, local) = self.local(t);
        self.links[k].path.at(local)
    }

    /// What the blend is at `t`.
    fn treatment(&self, t: f64) -> Treatment {
        let Some(law) = &self.law else {
            return self.treatment;
        };
        let x = if let Some([center, x, y]) = law.around {
            let d = sub(self.path(t).0, center);
            (dot(d, y).atan2(dot(d, x)) / (2.0 * PI)).rem_euclid(1.0)
        } else if law.back {
            1.0 - t / self.length()
        } else {
            t / self.length()
        };
        Treatment::Fillet {
            radius: radius_law(&law.points, RunOut::Eased)(x),
        }
    }

    fn face(&self, side: usize, t: f64) -> usize {
        let b = &self.breaks[side];
        let t = if self.closed {
            b[0] + (t - b[0]).rem_euclid(self.length())
        } else {
            t
        };
        let k = b.partition_point(|&b| b <= t).clamp(1, self.links.len()) - 1;
        self.links[k].faces[side]
    }

    fn section(&self, body: &Body, t: f64) -> Result<Section> {
        self.section_on(body, t, [self.face(0, t), self.face(1, t)])
    }

    /// The profile at `t` between two given faces.
    fn section_on(&self, body: &Body, t: f64, faces: [usize; 2]) -> Result<Section> {
        if let Some(full) = self.full {
            return self.touching_three(body, t, faces, full);
        }
        let (p, dir) = self.path(t);
        let s: [&Surf; 2] = faces.map(|f| &body.surfs[f]);
        let treatment = self.treatment(t);
        let size = treatment.size();
        let lost = || {
            anyhow!(
                "the size is too large: a {} mm blend does not fit between the faces at {}",
                (size * 100.0).round() / 100.0,
                at(p)
            )
        };
        let solve = |x: [f64; 4], scale: f64| -> Option<[f64; 4]> {
            let (a, b) = ([x[0], x[1]], [x[2], x[3]]);
            let h = 1e-4 * size;
            let step = [s[0].steps(a, h), s[1].steps(b, h)].concat();
            let sign = if self.convex { -1.0 } else { 1.0 };
            let f = |x: &[f64]| -> Vec<f64> {
                let uv = [[x[0], x[1]], [x[2], x[3]]];
                let q = [s[0].at(uv[0]), s[1].at(uv[1])];
                match treatment {
                    Treatment::Fillet { radius } => {
                        let c = [0, 1].map(|i| along(q[i], s[i].normal(uv[i]), sign * radius * scale));
                        let d = sub(c[0], c[1]);
                        vec![d[0], d[1], d[2], dot(sub(c[0], p), dir)]
                    }
                    Treatment::Chamfer { d1, d2 } => {
                        let v = [sub(q[0], p), sub(q[1], p)];
                        vec![
                            dot(v[0], dir),
                            norm(v[0]) - d1 * scale,
                            dot(v[1], dir),
                            norm(v[1]) - d2 * scale,
                        ]
                    }
                }
            };
            newton(x.to_vec(), &step, 1e-8 * (1.0 + size), f).map(|x| [x[0], x[1], x[2], x[3]])
        };
        let known = self
            .known
            .borrow()
            .iter()
            .filter(|k| k.0 == faces && (k.1 - t).abs() < size)
            .min_by(|a, b| (a.1 - t).abs().total_cmp(&(b.1 - t).abs()))
            .map(|k| [k.2[0], k.2[1], k.2[2], k.2[3]]);
        // Newton can end on a ball somewhere else that touches both faces too: the contacts must be
        // about as far into the faces as they would be on their tangent planes.
        let here = |x: &[f64; 4]| {
            let uv = [[x[0], x[1]], [x[2], x[3]]];
            let foot = [0, 1].map(|i| s[i].near(p, Some(uv[i])));
            let (Some(a), Some(b)) = (foot[0], foot[1]) else {
                return false;
            };
            let into = [cross(s[0].normal(a), dir), cross(dir, s[1].normal(b))];
            let cos = dot(into[0], into[1]).clamp(-1.0, 1.0);
            let want = match treatment {
                Treatment::Fillet { radius } => [radius * ((1.0 + cos) / (1.0 - cos).max(1e-9)).sqrt(); 2],
                Treatment::Chamfer { d1, d2 } => [d1, d2],
            };
            (0..2).all(|i| {
                let d = dot(sub(s[i].at(uv[i]), p), into[i]) / want[i];
                (0.25..4.0).contains(&d)
            })
        };
        // From the nearest solved station, else from the corner itself, growing the size to it.
        let mut found = known.and_then(|x| solve(x, 1.0)).filter(here);
        if found.is_none() {
            let on = [0, 1].map(|i| s[i].near(p, None));
            let (Some(a), Some(b)) = (on[0], on[1]) else {
                return Err(lost());
            };
            let n = [s[0].normal(a), s[1].normal(b)];
            let into = [unit(cross(n[0], dir)), unit(cross(dir, n[1]))];
            let theta = dot(into[0], into[1]).clamp(-1.0, 1.0).acos();
            ensure!(
                theta > 1e-3 && theta < PI - 1e-3,
                "the faces at this edge are tangent; nothing to round"
            );
            let mut x = [a[0], a[1], b[0], b[1]];
            let mut from = 0.0;
            for scale in [0.1, 0.3, 0.6, 1.0] {
                let reach = |d: f64| (scale - from) * d;
                let d = match treatment {
                    Treatment::Fillet { radius } => [radius / (theta / 2.0).tan(); 2],
                    Treatment::Chamfer { d1, d2 } => [d1, d2],
                };
                let mut guess = x;
                for i in 0..2 {
                    let uv = [x[2 * i], x[2 * i + 1]];
                    let g = s[i]
                        .near(along(s[i].at(uv), into[i], reach(d[i])), Some(uv))
                        .unwrap_or(uv);
                    guess[2 * i..2 * i + 2].copy_from_slice(&g);
                }
                x = solve(guess, scale).ok_or_else(lost)?;
                from = scale;
            }
            ensure!(here(&x), lost());
            found = Some(x);
        }
        let x = found.expect("solved above");
        self.known.borrow_mut().push((faces, t, x.to_vec()));
        let uv = [[x[0], x[1]], [x[2], x[3]]];
        let q = [s[0].at(uv[0]), s[1].at(uv[1])];
        let normals = [s[0].normal(uv[0]), s[1].normal(uv[1])];
        Ok(match treatment {
            Treatment::Chamfer { .. } => Section {
                piece: Piece::line(q[0], q[1]),
                normals,
                center: None,
            },
            Treatment::Fillet { radius } => {
                let c = along(q[0], normals[0], if self.convex { -radius } else { radius });
                let middle = arc_middle(c, q)
                    .ok_or_else(|| anyhow!("the faces at {} are too close to parallel to round", at(p)))?;
                // Where the tangents at the contacts meet.
                let corner: P3 = std::array::from_fn(|i| middle[i] / middle[3]);
                let on = |p: P3| [p[0], p[1], p[2], 1.0];
                let conic = |middle| Piece {
                    cps: vec![on(q[0]), middle, on(q[1])],
                    knots: vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
                };
                let piece = match self.profile {
                    Profile::Circular => conic(middle),
                    Profile::Conic { rho } => {
                        let w = rho / (1.0 - rho);
                        conic([corner[0] * w, corner[1] * w, corner[2] * w, w])
                    }
                    Profile::Curvature => {
                        // A quintic: two points from each end set the tangent and the curvature there.
                        let arm = |i: usize| {
                            let d = sub(corner, q[i]);
                            let bend = s[i].bend(uv[i], unit(d), 0.05 * radius);
                            let a = norm(d) / 3.0;
                            let second = along(along(q[i], d, 0.5), normals[i], bend * 1.25 * a * a);
                            [on(along(q[i], d, 1.0 / 3.0)), on(second)]
                        };
                        let (a, b) = (arm(0), arm(1));
                        Piece {
                            cps: vec![on(q[0]), a[0], a[1], b[1], b[0], on(q[1])],
                            knots: [[0.0; 6], [1.0; 6]].concat(),
                        }
                    }
                };
                Section {
                    piece,
                    normals,
                    center: (self.profile == Profile::Circular).then_some(c),
                }
            }
        })
    }

    /// The profile of a full round at `t`: a ball touching two faces and the one between them.
    fn touching_three(&self, body: &Body, t: f64, faces: [usize; 2], full: Full) -> Result<Section> {
        let (p, dir) = self.path(t);
        let s: [&Surf; 3] = [faces[0], faces[1], full.center].map(|f| &body.surfs[f]);
        let size = self.treatment.size();
        let lost = || anyhow!("no ball touches the three faces at {}", at(p));
        let known = self
            .known
            .borrow()
            .iter()
            .filter(|k| k.0 == faces && (k.1 - t).abs() < size)
            .min_by(|a, b| (a.1 - t).abs().total_cmp(&(b.1 - t).abs()))
            .map(|k| k.2.clone());
        let guess = || -> Option<Vec<f64>> {
            // Half the way across, and as far down both sides.
            let near = 1 - full.far;
            let across = |uv: [f64; 2], i: usize, side: usize| {
                let n = s[i].normal(uv);
                unit(if side == 0 { cross(n, dir) } else { cross(dir, n) })
            };
            let foot = s[full.far].at(s[full.far].near(p, None)?);
            let r = 0.5 * norm(sub(foot, p));
            let c = s[2].near(p, None)?;
            let c = s[2].near(along(p, across(c, 2, full.far), r), Some(c))?;
            let a = s[near].near(p, None)?;
            let down = across(a, near, near);
            let a = s[near].near(along(p, down, r), Some(a))?;
            let b = s[full.far].near(along(foot, down, r), None)?;
            let mut x = [a, b];
            if near == 1 {
                x.swap(0, 1);
            }
            Some(vec![x[0][0], x[0][1], x[1][0], x[1][1], c[0], c[1], r])
        };
        let x0 = match known {
            Some(x) => x,
            None => guess().ok_or_else(lost)?,
        };
        let uv = |x: &[f64]| [[x[0], x[1]], [x[2], x[3]], [x[4], x[5]]];
        let sign = if self.convex { -1.0 } else { 1.0 };
        let f = |x: &[f64]| -> Vec<f64> {
            let uv = uv(x);
            let c: [P3; 3] = std::array::from_fn(|i| along(s[i].at(uv[i]), s[i].normal(uv[i]), sign * x[6]));
            let (d, e) = (sub(c[0], c[2]), sub(c[1], c[2]));
            vec![d[0], d[1], d[2], e[0], e[1], e[2], dot(sub(c[2], p), dir)]
        };
        let h = 1e-4 * size;
        let at0 = uv(&x0);
        let mut step: Vec<f64> = (0..3).flat_map(|i| s[i].steps(at0[i], h)).collect();
        step.push(h);
        let x = newton(x0, &step, 1e-8 * (1.0 + size), f)
            .filter(|x| x[6] > 1e-3 * size)
            .ok_or_else(lost)?;
        let uv = uv(&x);
        let q: [P3; 3] = std::array::from_fn(|i| s[i].at(uv[i]));
        let n: [P3; 3] = std::array::from_fn(|i| s[i].normal(uv[i]));
        let ball = along(q[2], n[2], sign * x[6]);
        self.known.borrow_mut().push((faces, t, x));
        // The blend touches the ball along the circle through the contacts, which is not one about
        // the ball's center where the radius changes along the strip.
        let (u, v) = (sub(q[2], q[0]), sub(q[1], q[0]));
        let w = cross(u, v);
        let mid = cross(w, u).map(|k| k * dot(v, v));
        let mid = along(mid, cross(v, w), dot(u, u)).map(|k| k / (2.0 * dot(w, w)));
        let c = along(q[0], mid, 1.0);
        let halves = (arc_middle(c, [q[0], q[2]]), arc_middle(c, [q[2], q[1]]));
        let (Some(m0), Some(m1)) = halves else {
            return Err(lost());
        };
        let on = |p: P3| [p[0], p[1], p[2], 1.0];
        Ok(Section {
            piece: Piece {
                cps: vec![on(q[0]), m0, on(q[2]), m1, on(q[1])],
                knots: vec![0.0, 0.0, 0.0, 0.5, 0.5, 1.0, 1.0, 1.0],
            },
            normals: [n[0], n[1]],
            center: Some(ball),
        })
    }

    /// Outward normal of the blend at station `t`, `s` across.
    fn normal(&self, body: &Body, t: f64, s: f64) -> Result<P3> {
        let sec = self.section(body, t)?;
        if let Some(c) = sec.center {
            let n = unit(sub(sec.piece.eval(s), c));
            return Ok(if self.convex { n } else { n.map(|v| -v) });
        }
        let across = sub(sec.piece.eval((s + 1e-4).min(1.0)), sec.piece.eval((s - 1e-4).max(0.0)));
        let n = unit(cross(across, self.path(t).1));
        Ok(if dot(n, sec.normals[0]) < 0.0 { n.map(|v| -v) } else { n })
    }
}

/// The middle control point (weighted) of the arc about `c` between two points less than half a turn
/// apart: where the tangents at its ends meet.
fn arc_middle(c: P3, q: [P3; 2]) -> Option<[f64; 4]> {
    let (d0, d1) = (sub(q[0], c), sub(q[1], c));
    let cos = dot(unit(d0), unit(d1));
    if cos.is_nan() || cos <= -0.999 {
        return None;
    }
    let w = ((1.0 + cos) / 2.0).sqrt();
    let m: P3 = std::array::from_fn(|i| c[i] + (d0[i] + d1[i]) / (1.0 + cos));
    Some([m[0] * w, m[1] * w, m[2] * w, w])
}

/// The surface of a blend between two stations, and the curves along its two sides.
enum Net {
    /// Straight and constant.
    Ruled { lo: f64, hi: f64, ends: [Piece; 2] },
    /// The section at `lo` turned about an axis.
    Turned {
        lo: f64,
        first: Piece,
        center: P3,
        axis: P3,
        rate: f64,
        hi: f64,
    },
    /// Interpolated: knots, and the control points along the chain for each of the section's.
    Skinned {
        lo: f64,
        hi: f64,
        knots: Vec<f64>,
        cols: Vec<Vec<[f64; 4]>>,
        across: Vec<f64>,
    },
}

fn surface(u: Vec<f64>, v: Vec<f64>, rows: Vec<Vec<Vector4>>) -> Surface {
    Surface::NurbsSurface(NurbsSurface::new(BSplineSurface::new(
        (KnotVec::from(u), KnotVec::from(v)),
        rows,
    )))
}

fn vec4(c: &[f64; 4]) -> Vector4 {
    Vector4::new(c[0], c[1], c[2], c[3])
}

/// The circle `p` runs on when it turns by `sweep` about an axis.
fn turned(p: P3, center: P3, axis: P3, sweep: f64) -> Piece {
    let d = sub(p, center);
    let o = along(center, axis, dot(d, axis));
    let r = norm(sub(p, o));
    let x = if r > 1e-12 {
        unit(sub(p, o))
    } else {
        let t = if axis[0].abs() < 0.9 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        unit(cross(axis, t))
    };
    arc_piece(o, x, cross(axis, x), r, 0.0, sweep)
}

impl Net {
    fn build(chain: &Chain, body: &Body, lo: f64, hi: f64) -> Result<Net> {
        let (k, _) = chain.local(0.5 * (lo + hi));
        let sections = |n: usize| -> Result<Vec<Section>> {
            (0..=n)
                .map(|i| chain.section(body, lerp(lo, hi, i as f64 / n as f64)))
                .collect()
        };
        let probe = sections(4)?;
        let cps = |p: &Piece| -> Vec<P3> { p.cps.iter().map(|c| [c[0] / c[3], c[1] / c[3], c[2] / c[3]]).collect() };
        let ends = [cps(&probe[0].piece), cps(&probe[4].piece)];
        let tol = 1e-7 * (1.0 + chain.treatment.size());
        let same = |f: &dyn Fn(usize, f64) -> P3| {
            (1..4).all(|i| {
                let mid = cps(&probe[i].piece);
                (0..mid.len()).all(|j| norm(sub(mid[j], f(j, i as f64 / 4.0))) < tol)
                    && probe[i]
                        .piece
                        .cps
                        .iter()
                        .zip(&probe[0].piece.cps)
                        .all(|(a, b)| (a[3] - b[3]).abs() < 1e-9)
            })
        };
        if same(&|j, t| along(ends[0][j], sub(ends[1][j], ends[0][j]), t)) {
            return Ok(Net::Ruled {
                lo,
                hi,
                ends: [probe[0].piece.clone(), probe[4].piece.clone()],
            });
        }
        if let Path::Arc {
            center, x, y, sweep, ..
        } = chain.links[k].path
        {
            let axis = cross(x, y);
            let turn = |p: P3, a: f64| {
                let (s, c) = a.sin_cos();
                let d = sub(p, center);
                let h = dot(d, axis);
                let r = along(d, axis, -h);
                let q = cross(axis, r);
                std::array::from_fn(|i| center[i] + axis[i] * h + c * r[i] + s * q[i])
            };
            if same(&|j, t| turn(ends[0][j], sweep * (hi - lo) * t)) {
                return Ok(Net::Turned {
                    lo,
                    hi,
                    first: probe[0].piece.clone(),
                    center,
                    axis,
                    rate: sweep,
                });
            }
        }
        // Stations until the surface between them follows the exact sections.
        let mut secs = sections(16)?;
        loop {
            let n = secs.len() - 1;
            let params: Vec<f64> = (0..=n).map(|i| i as f64 / n as f64).collect();
            let values: Vec<Vec<[f64; 4]>> = secs.iter().map(|s| s.piece.cps.clone()).collect();
            let (knots, cols) = through(&params, &values)?;
            let columns: Vec<Piece> = cols
                .iter()
                .map(|c| Piece {
                    cps: c.clone(),
                    knots: knots.clone(),
                })
                .collect();
            let mut off: f64 = 0.0;
            let mut finer = vec![secs[0].clone()];
            for (i, sec) in secs.iter().enumerate().skip(1) {
                let t = (i as f64 - 0.5) / n as f64;
                let exact = chain.section(body, lerp(lo, hi, t))?;
                for (c, p) in columns.iter().zip(cps(&exact.piece)) {
                    off = off.max(norm(sub(c.eval(t), p)));
                }
                finer.extend([exact, sec.clone()]);
            }
            // A changing radius has kinks in its curvature, which many more stations would follow.
            let fit = if chain.law.is_some() { 2e-5 } else { 2e-6 };
            if off < fit || n >= 256 {
                // On the inside of a bend tighter than the size, a contact runs backwards.
                for (i, w) in secs.windows(2).enumerate() {
                    let (p, dir) = chain.path(lerp(lo, hi, (i as f64 + 0.5) / n as f64));
                    ensure!(
                        (0..2).all(|s| dot(sub(w[1].end(s), w[0].end(s)), dir) > 0.0),
                        "the size is too large: the edge bends more tightly than that at {}",
                        at(p)
                    );
                }
                ensure!(
                    off < 1e-3,
                    "the blend along {} is not smooth enough to build; try a smaller size",
                    at(chain.path(lo).0)
                );
                return Ok(Net::Skinned {
                    lo,
                    hi,
                    knots,
                    cols,
                    across: secs[0].piece.knots.clone(),
                });
            }
            secs = finer;
        }
    }

    /// The contact curve on `side` between two stations, ending exactly on `a` and `b`.
    fn rail(&self, side: usize, ta: f64, tb: f64) -> Curve {
        match self {
            Net::Ruled { lo, hi, ends } => {
                let e = ends.each_ref().map(|p| if side == 0 { p.start() } else { p.end() });
                let q = |t: f64| pt(along(e[0], sub(e[1], e[0]), (t - lo) / (hi - lo)));
                Curve::Line(Line(q(ta), q(tb)))
            }
            Net::Turned {
                lo,
                first,
                center,
                axis,
                rate,
                ..
            } => {
                let p = if side == 0 { first.start() } else { first.end() };
                let whole = turned(p, *center, *axis, rate * (ta - lo));
                turned(whole.end(), *center, *axis, rate * (tb - ta)).curve()
            }
            Net::Skinned {
                lo, hi, knots, cols, ..
            } => {
                let col = if side == 0 {
                    &cols[0]
                } else {
                    cols.last().expect("a section has points")
                };
                let mut c = Piece {
                    cps: col.clone(),
                    knots: knots.clone(),
                }
                .curve();
                let u = |t: f64| ((t - lo) / (hi - lo)).clamp(0.0, 1.0);
                if u(tb) < 1.0 - 1e-12 {
                    c.cut(u(tb));
                }
                if u(ta) > 1e-12 {
                    c = c.cut(u(ta));
                }
                c
            }
        }
    }

    fn surface(&self) -> Surface {
        match self {
            Net::Ruled { ends, .. } => {
                let rows = ends[0]
                    .cps
                    .iter()
                    .zip(&ends[1].cps)
                    .map(|(a, b)| vec![vec4(a), vec4(b)])
                    .collect();
                surface(ends[0].knots.clone(), vec![0.0, 0.0, 1.0, 1.0], rows)
            }
            Net::Turned {
                lo,
                hi,
                first,
                center,
                axis,
                rate,
            } => {
                let mut knots = Vec::new();
                let rows = first
                    .cps
                    .iter()
                    .map(|c| {
                        let p = [c[0] / c[3], c[1] / c[3], c[2] / c[3]];
                        let ring = turned(p, *center, *axis, rate * (hi - lo));
                        knots.clone_from(&ring.knots);
                        ring.cps.iter().map(|r| vec4(r) * c[3]).collect()
                    })
                    .collect();
                surface(first.knots.clone(), knots, rows)
            }
            Net::Skinned {
                knots, cols, across, ..
            } => {
                let rows = cols.iter().map(|c| c.iter().map(vec4).collect()).collect();
                surface(across.clone(), knots.clone(), rows)
            }
        }
    }
}

/// An end of an open chain.
#[derive(Clone, Copy, PartialEq, Debug)]
struct End {
    chain: usize,
    last: bool,
}

/// Two consecutive edges of a face's boundary and the vertex between them.
struct Wedge {
    face: usize,
    a: EdgeID,
    b: EdgeID,
}

struct Builder<'a> {
    body: Body<'a>,
    chains: Vec<Chain>,
    wedges: HashMap<VertexID, Vec<Wedge>>,
    edges: HashMap<EdgeID, Edge>,
    /// Contact vertices: (chain, side, joint) → vertex and its station.
    contacts: HashMap<(usize, usize, usize), (Vertex, f64)>,
    /// Curves across the blends: (chain, joint).
    caps: HashMap<(usize, usize), Cap>,
    /// New ends of the edges that run into a blend.
    trims: HashMap<EdgeID, [Option<Vertex>; 2]>,
    /// Edges to insert at a corner of a face, between two edges of its boundary.
    inserts: HashMap<(usize, EdgeID, EdgeID), Edge>,
    /// Sides (chain, side) whose contact runs past the chain's end, where the face grows with it.
    grown: HashSet<(usize, usize)>,
    /// Edges put in place of others on a face: (old edge, face) → the edge, and whether it runs
    /// with the face's boundary.
    swaps: HashMap<(EdgeID, usize), (Edge, bool)>,
    /// Corner patches: the face, and an old face whose shell it belongs to.
    patches: Vec<(Face, usize)>,
}

/// Rounds or bevels `picks`; `topo` must be the analysis of `solid`.
pub fn blend(solid: &Solid, topo: &Topology, picks: &[Pick]) -> Result<Blended> {
    let mut b = Builder::new(solid, topo, picks)?;
    b.split_at_seams()?;
    b.close_ends(picks)?;
    b.close_joints()?;
    b.finish(solid)
}

/// Rounds `edge` with a radius that changes along it: `radii` are `[position, radius]`, with the
/// position a fraction of the edge from its start. On a rim the whole circle is rounded and positions
/// are fractions of a turn from the X direction (Y when the rim faces X), counter-clockwise seen
/// against the axis it faces.
pub fn variable_fillet(solid: &Solid, topo: &Topology, edge: usize, radii: &[[f64; 2]]) -> Result<Blended> {
    ensure!(!radii.is_empty(), "give the fillet at least one radius");
    ensure!(radii.iter().all(|r| r[1] > 0.0), "fillet radii must be positive");
    let te = topo
        .edges
        .get(edge)
        .ok_or_else(|| anyhow!("the edge no longer exists"))?;
    let mut points = radii.to_vec();
    let mut edges = vec![edge];
    let mut around = None;
    if let (EdgeCurve::Circle { center, axis, radius }, true) = (&te.curve, full_circle(topo, edge)) {
        let same = |e: &usize| {
            let c = &topo.edges[*e].curve;
            matches!(c, EdgeCurve::Circle { center: c, radius: r, .. } if same_circle(*c, *r, *center, *radius))
        };
        edges.extend((0..topo.edges.len()).filter(|e| *e != edge).filter(same));
        let most = axis
            .iter()
            .fold(0.0, |m: f64, &v| if v.abs() > m.abs() + 1e-6 { v } else { m });
        let axis = axis.map(|v| v * most.signum());
        let zero = if axis[0].abs() > 0.9 {
            [0.0, 1.0, 0.0]
        } else {
            [1.0, 0.0, 0.0]
        };
        let x = unit(along(zero, axis, -dot(zero, axis)));
        around = Some([*center, x, cross(axis, x)]);
        points.iter_mut().for_each(|p| p[0] = p[0].rem_euclid(1.0));
    }
    points.sort_by(|a, b| a[0].total_cmp(&b[0]));
    for w in points.windows(2) {
        ensure!(
            w[1][0] - w[0][0] > 1e-9 || w[0][1] == w[1][1],
            "two different radii are given at the same place{}",
            if around.is_some() {
                " (0° and 360° are the same on a rim)"
            } else {
                ""
            }
        );
    }
    points.dedup_by(|b, a| b[0] - a[0] <= 1e-9);
    if around.is_some() {
        points = [-1.0, 0.0, 1.0]
            .iter()
            .flat_map(|turn| points.iter().map(move |p| [p[0] + turn, p[1]]))
            .collect();
    }
    let radius = radii.iter().map(|r| r[1]).fold(0.0, f64::max);
    let picks: Vec<Pick> = edges
        .into_iter()
        .map(|edge| Pick {
            edge,
            treatment: Treatment::Fillet { radius },
            flip: false,
            profile: Profile::Circular,
            setback: [0.0; 2],
        })
        .collect();
    let mut b = Builder::new(solid, topo, &picks)?;
    let start = match te.curve {
        EdgeCurve::Line { a, .. } => a,
        _ => topo.vertices[te.vertices[0]],
    };
    for c in &mut b.chains {
        let ends = [c.path(0.0).0, c.path(c.length()).0];
        let back = norm(sub(ends[1], start)) < norm(sub(ends[0], start));
        c.law = Some(Law {
            points: points.clone(),
            around,
            back,
        });
    }
    b.split_at_seams()?;
    b.close_ends(&picks)?;
    b.close_joints()?;
    b.finish(solid)
}

/// Replaces the face `center` by a round tangent to it and to the faces `a` and `b` on both sides.
pub fn full_round(solid: &Solid, topo: &Topology, [a, center, b]: [usize; 3]) -> Result<Blended> {
    let shape = "the center face must be a strip: one edge along each side face, and one at each end";
    ensure!(a != center && b != center && a != b, "select three different faces");
    let between = |f: usize| -> Result<usize> {
        let mut on = (0..topo.edges.len()).filter(|&e| {
            let s = &topo.edges[e].sides;
            s.len() == 2 && s.iter().any(|s| s.face == center) && s.iter().any(|s| s.face == f)
        });
        match (on.next(), on.next()) {
            (Some(e), None) => Ok(e),
            (None, _) => bail!("the center face must touch both side faces"),
            _ => bail!("{shape}"),
        }
    };
    let (ea, eb) = (between(a)?, between(b)?);
    let convex = |e: usize| {
        let s = &topo.edges[e].sides;
        dot(s[0].inward, s[1].normal) < 0.0
    };
    ensure!(
        convex(ea) == convex(eb),
        "both sides of the center face must turn the same way"
    );
    let radius = 0.5 * norm(sub(topo.edges[ea].mid, topo.edges[eb].mid));
    let pick = Pick {
        edge: ea,
        treatment: Treatment::Fillet { radius },
        flip: false,
        profile: Profile::Circular,
        setback: [0.0; 2],
    };
    let mut g = Builder::new(solid, topo, &[pick])?;
    let near = g.chains[0].links[0].edge.id();
    let wires = g.body.faces[center].boundaries();
    let [wire] = wires.as_slice() else { bail!("{shape}") };
    let ring: Vec<Edge> = wire.edge_iter().cloned().collect();
    ensure!(ring.len() == 4 && !g.chains[0].closed, shape);
    let i = ring.iter().position(|e| e.id() == near).ok_or_else(|| anyhow!(shape))?;
    let edge = ring[(i + 2) % 4].id();
    let across = |e: EdgeID, not: usize| {
        let mut on = (0..g.body.faces.len()).filter(|&f| f != not);
        on.find(|&f| {
            let face = &g.body.faces[f];
            face.boundaries().iter().any(|w| w.edge_iter().any(|o| o.id() == e))
        })
    };
    ensure!(across(edge, center) == Some(b), shape);
    let faces = &mut g.chains[0].links[0].faces;
    let far = usize::from(faces[1] == center);
    faces[far] = b;
    g.chains[0].full = Some(Full { center, far, edge });
    for e in [&ring[(i + 1) % 4], &ring[(i + 3) % 4]] {
        g.end_strip(e, near, edge)?;
    }
    g.finish(solid)
}

impl<'a> Builder<'a> {
    fn new(solid: &Solid, topo: &'a Topology, picks: &[Pick]) -> Result<Builder<'a>> {
        let faces: Vec<Face> = solid.face_iter().cloned().collect();
        // Edges in the order `analyze` lists them.
        let mut order = Vec::new();
        let mut edges = HashMap::new();
        for e in solid.edge_iter() {
            edges.entry(e.id()).or_insert_with(|| {
                order.push(e.id());
                e.absolute_clone()
            });
        }
        let mut wedges: HashMap<VertexID, Vec<Wedge>> = HashMap::new();
        let mut uses: HashMap<EdgeID, Vec<(usize, Edge)>> = HashMap::new();
        for (face, f) in faces.iter().enumerate() {
            for w in f.boundaries() {
                let es: Vec<&Edge> = w.edge_iter().collect();
                for (i, e) in es.iter().enumerate() {
                    let next = es[(i + 1) % es.len()];
                    wedges.entry(e.back().id()).or_default().push(Wedge {
                        face,
                        a: e.id(),
                        b: next.id(),
                    });
                    uses.entry(e.id()).or_default().push((face, (*e).clone()));
                }
            }
        }
        // Pick by edge.
        let mut left: HashMap<EdgeID, usize> = HashMap::new();
        for (i, p) in picks.iter().enumerate() {
            let id = order.get(p.edge).ok_or_else(|| anyhow!("the edge no longer exists"))?;
            ensure!(
                topo.edges[p.edge].sides.len() == 2,
                "the edge must be between two faces"
            );
            left.insert(*id, i);
        }
        let link = |id: EdgeID, pick: usize, front: Option<VertexID>| -> Result<Link> {
            let same = || anyhow!("the edge must be between two different faces");
            let side = &uses[&id];
            // With face A on the left the edge runs as A's boundary does.
            let (fa, e) = side
                .iter()
                .find(|(_, e)| front.is_none_or(|v| e.front().id() == v))
                .ok_or_else(same)?;
            let (fb, _) = side.iter().find(|(f, _)| f != fa).ok_or_else(same)?;
            let te = &topo.edges[picks[pick].edge];
            let (a, b) = (p3(e.front().point()), p3(e.back().point()));
            let path = match te.curve {
                EdgeCurve::Line { .. } => Path::Line { a, b },
                EdgeCurve::Circle { center, axis, radius } => {
                    let x = unit(sub(a, center));
                    let y = unit(cross(axis, x));
                    let ang = |p: P3| {
                        let d = sub(p, center);
                        dot(d, y).atan2(dot(d, x)).rem_euclid(2.0 * PI)
                    };
                    let (mid, end) = (ang(te.mid), ang(b));
                    let sweep = if mid < end { end } else { end - 2.0 * PI };
                    Path::Arc {
                        center,
                        x,
                        y,
                        radius,
                        sweep,
                    }
                }
                EdgeCurve::Other => Path::curve(e.oriented_curve())?,
            };
            Ok(Link {
                pick,
                edge: e.clone(),
                path,
                faces: [*fa, *fb],
                length: te.length,
            })
        };
        let mut chains = Vec::new();
        for (first, p) in picks.iter().enumerate() {
            let id = order[p.edge];
            if left.remove(&id).is_none() {
                continue;
            }
            // Face A is the first side `analyze` lists, which a chamfer's first distance goes to.
            let start = link(id, first, None)?;
            let mut links = vec![start];
            let mut closed = false;
            for back in [false, true] {
                while !closed {
                    let here = if back {
                        &links[0]
                    } else {
                        links.last().expect("not empty")
                    };
                    let v = if back {
                        here.edge.front().id()
                    } else {
                        here.edge.back().id()
                    };
                    let tangent = here.path.at(if back { 0.0 } else { 1.0 }).1;
                    let smooth = |l: &Link| dot(l.path.at(if back { 1.0 } else { 0.0 }).1, tangent) > 0.999;
                    let far = if back { links.last() } else { links.first() }.expect("not empty");
                    if !back && far.edge.front().id() == v && smooth(far) {
                        closed = true;
                        break;
                    }
                    let next = wedges[&v].iter().flat_map(|w| [w.a, w.b]).find_map(|id| {
                        let pick = *left.get(&id)?;
                        let l = if back {
                            // Runs into `v`: started from its other end.
                            let (_, e) = uses[&id].iter().find(|(_, e)| e.back().id() == v)?;
                            link(id, pick, Some(e.front().id())).ok()?
                        } else {
                            link(id, pick, Some(v)).ok()?
                        };
                        smooth(&l).then_some((id, l))
                    });
                    let Some((id, l)) = next else { break };
                    left.remove(&id);
                    if back {
                        links.insert(0, l);
                    } else {
                        links.push(l);
                    }
                }
            }
            let convex_at = |l: &Link| {
                let te = &topo.edges[picks[l.pick].edge];
                dot(te.sides[0].inward, te.sides[1].normal) < 0.0
            };
            for l in &links {
                let te = &topo.edges[picks[l.pick].edge];
                ensure!(
                    dot(te.sides[0].inward, te.sides[1].normal).abs() > 1e-3,
                    "the faces at the edge through {} are tangent; nothing to round",
                    at(te.mid)
                );
            }
            let convex = convex_at(&links[0]);
            let t = picks[links[0].pick].treatment;
            for l in &links {
                let v = p3(l.edge.front().point());
                ensure!(
                    convex_at(l) == convex,
                    "the edge turns from outside to inside at {}",
                    at(v)
                );
                ensure!(
                    picks[l.pick].treatment == t,
                    "the size must be the same where one edge continues another smoothly, at {}",
                    at(v)
                );
            }
            let treatment = match t {
                Treatment::Chamfer { d1, d2 } if p.flip => Treatment::Chamfer { d1: d2, d2: d1 },
                t => t,
            };
            ensure!(treatment.size() > 0.0, "the size must be positive");
            let n = links.len();
            let mut joints = vec![0.0];
            joints.extend(links.iter().scan(0.0, |sum, l| {
                *sum += l.length;
                Some(*sum)
            }));
            let mut breaks = joints.clone();
            if !closed {
                (breaks[0], breaks[n]) = (f64::NEG_INFINITY, f64::INFINITY);
            }
            chains.push(Chain {
                links,
                joints,
                closed,
                convex,
                treatment,
                profile: p.profile,
                law: None,
                breaks: [breaks.clone(), breaks],
                full: None,
                known: RefCell::default(),
            });
        }
        let surfs = faces.iter().map(Surf::new).collect();
        Ok(Builder {
            body: Body { faces, surfs, topo },
            chains,
            wedges,
            edges,
            contacts: HashMap::new(),
            caps: HashMap::new(),
            trims: HashMap::new(),
            inserts: HashMap::new(),
            grown: HashSet::new(),
            swaps: HashMap::new(),
            patches: Vec::new(),
        })
    }

    /// The vertex at joint `k` of a chain (0..=links).
    fn joint(&self, c: usize, k: usize) -> Vertex {
        let links = &self.chains[c].links;
        if k == 0 {
            links[0].edge.front().clone()
        } else {
            links[k - 1].edge.back().clone()
        }
    }

    /// Cuts `edge` back to `q` at its end `v`.
    fn trim(&mut self, edge: EdgeID, v: &Vertex, q: &Vertex) -> Result<()> {
        let e = &self.edges[&edge];
        let ends = self.trims.entry(edge).or_default();
        let i = usize::from(e.front().id() != v.id());
        ensure!(ends[i].is_none(), "the blends at {} overlap", at(p3(v.point())));
        ends[i] = Some(q.clone());
        Ok(())
    }

    /// Where the contact on `side` of a chain, touching `face`, meets the curve of `edge`, starting
    /// from station `t0`: station and point.
    fn meets(&self, c: usize, t0: f64, side: usize, face: usize, edge: EdgeID, v: &Vertex) -> Result<(f64, P3)> {
        let chain = &self.chains[c];
        let section = |t: f64| {
            let mut faces = [chain.face(0, t), chain.face(1, t)];
            faces[side] = face;
            chain.section_on(&self.body, t, faces)
        };
        let curve = self.edges[&edge].curve();
        let (a, b) = curve.range_tuple();
        let q = section(t0)?.end(side);
        let w0 = (0..=64)
            .map(|i| lerp(a, b, i as f64 / 64.0))
            .min_by(|x, y| norm(sub(p3(curve.subs(*x)), q)).total_cmp(&norm(sub(p3(curve.subs(*y)), q))))
            .expect("not empty");
        let on = |w: f64| {
            let c = w.clamp(a, b);
            along(p3(curve.subs(c)), v3(curve.der(c)), w - c)
        };
        let f = |x: &[f64]| match section(x[0]) {
            Ok(s) => sub(s.end(side), on(x[1])).to_vec(),
            Err(_) => vec![f64::NAN; 3],
        };
        let size = chain.treatment.size();
        let here = at(p3(v.point()));
        let x = newton(vec![t0, w0], &[1e-4, 1e-4 * (b - a)], 1e-5 * (1.0 + size), f)
            .ok_or_else(|| anyhow!("the blend at {here} does not reach the next edge; try a smaller size"))?;
        let edge_len = b - a;
        ensure!(
            x[1] > a - 1e-9 * edge_len && x[1] < b + 1e-9 * edge_len,
            "the size is too large: the blend at {here} runs past the end of the edge beside it"
        );
        Ok((x[0], on(x[1])))
    }

    /// Finds where the contacts of a chain cross from one face to the next, and cuts the edges
    /// between those faces there.
    fn split_at_seams(&mut self) -> Result<()> {
        for c in 0..self.chains.len() {
            let n = self.chains[c].links.len();
            let first = usize::from(!self.chains[c].closed);
            // A crossing can lie past the next joint, so the second pass looks with the first's splits.
            for last_pass in [false, true] {
                for k in first..n {
                    let v = self.joint(c, k);
                    let l = &self.chains[c].links;
                    let (prev, next) = (&l[(k + n - 1) % n], &l[k]);
                    let ids = [prev.edge.id(), next.edge.id()];
                    let mut cross = [None, None];
                    for (side, cross) in cross.iter_mut().enumerate() {
                        let (f, g) = (prev.faces[side], next.faces[side]);
                        if f == g && self.wedge(&v, f, ids[0], ids[1]).is_some() {
                            continue;
                        }
                        let seam = self
                            .shared_edge(&v, f, g, ids)
                            .ok_or_else(|| anyhow!("too many edges meet at {} to blend past it", at(p3(v.point()))))?;
                        let (t, q) = self.meets(c, self.chains[c].joints[k], side, f, seam, &v)?;
                        *cross = Some((t, q, seam));
                    }
                    // A side without a seam is split across from the other one's.
                    let free = cross.iter().flatten().next().map_or(self.chains[c].joints[k], |x| x.0);
                    for (side, x) in cross.into_iter().enumerate() {
                        let t = x.map_or(free, |x| x.0);
                        let around = self.chains[c].length();
                        let breaks = &mut self.chains[c].breaks[side];
                        breaks[k] = t;
                        if k == 0 {
                            breaks[n] = t + around;
                        }
                        if !last_pass {
                            continue;
                        }
                        let vertex = match x {
                            Some((_, q, seam)) => {
                                let vertex = builder::vertex(pt(q));
                                self.trim(seam, &v, &vertex)?;
                                vertex
                            }
                            None => {
                                let chain = &self.chains[c];
                                builder::vertex(pt(chain.section(&self.body, t)?.end(side)))
                            }
                        };
                        self.contacts.insert((c, side, k), (vertex, t));
                    }
                }
            }
        }
        Ok(())
    }

    fn wedge(&self, v: &Vertex, face: usize, a: EdgeID, b: EdgeID) -> Option<&Wedge> {
        self.wedges[&v.id()]
            .iter()
            .find(|w| w.face == face && ((w.a == a && w.b == b) || (w.a == b && w.b == a)))
    }

    /// The edge at `v` between two faces that is none of `not`.
    fn shared_edge(&self, v: &Vertex, f: usize, g: usize, not: [EdgeID; 2]) -> Option<EdgeID> {
        let of = |face: usize| {
            self.wedges[&v.id()]
                .iter()
                .filter(move |w| w.face == face)
                .flat_map(|w| [w.a, w.b])
        };
        of(f).find(|e| !not.contains(e) && of(g).any(|o| o == *e))
    }

    /// The edge a blend's end cap runs along: exact when the cap lies in one section.
    fn cap(&self, c: usize, ends: [&(Vertex, f64); 2], station: impl Fn(f64) -> Result<f64>) -> Result<Cap> {
        let (edge, span) = self.across(c, [&ends[0].0, &ends[1].0], (0.0, 1.0), station)?;
        Ok(Cap {
            edges: vec![edge],
            span,
        })
    }

    /// The part of a cap from `s` = `part.0` to `part.1` across, and the stations it covers.
    fn across(
        &self,
        c: usize,
        ends: [&Vertex; 2],
        part: (f64, f64),
        station: impl Fn(f64) -> Result<f64>,
    ) -> Result<(Edge, (f64, f64))> {
        let chain = &self.chains[c];
        let s = |f: f64| lerp(part.0, part.1, f);
        let ts: Vec<f64> = (0..=8).map(|i| station(s(i as f64 / 8.0))).collect::<Result<_>>()?;
        let lo = ts.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = ts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let curve = if hi - lo < 1e-9 && part == (0.0, 1.0) {
            chain.section(&self.body, ts[0])?.piece.curve()
        } else {
            smooth(|f| Ok(chain.section(&self.body, station(s(f))?)?.piece.eval(s(f))))?
        };
        Ok((Edge::new(ends[0], ends[1], curve), (lo, hi)))
    }

    /// The station near `guess` at which the blend, `s` across, meets the face `wall`.
    fn on_wall(&self, c: usize, wall: usize, uv0: [f64; 2], guess: f64, s: f64) -> Result<f64> {
        let (chain, surf) = (&self.chains[c], &self.body.surfs[wall]);
        let size = chain.treatment.size();
        let p = chain.section(&self.body, guess)?.piece.eval(s);
        let uv = surf.near(p, Some(uv0)).unwrap_or(uv0);
        let h = surf.steps(uv, 1e-4 * size);
        let f = |x: &[f64]| match chain.section(&self.body, x[0]) {
            Ok(sec) => sub(sec.piece.eval(s), surf.at([x[1], x[2]])).to_vec(),
            Err(_) => vec![f64::NAN; 3],
        };
        newton(vec![guess, uv[0], uv[1]], &[1e-4, h[0], h[1]], 1e-6 * (1.0 + size), f)
            .map(|x| x[0])
            .ok_or_else(|| {
                anyhow!(
                    "the blend at {} does not reach the face it ends on; try a smaller size",
                    at(p)
                )
            })
    }

    fn close_joints(&mut self) -> Result<()> {
        for c in 0..self.chains.len() {
            let n = self.chains[c].links.len();
            let joints: Vec<usize> = if self.chains[c].closed {
                (0..n).collect()
            } else {
                (1..n).collect()
            };
            for k in joints {
                let ends = [&self.contacts[&(c, 0, k)], &self.contacts[&(c, 1, k)]];
                let (ta, tb) = (ends[0].1, ends[1].1);
                let cap = self.cap(c, ends, |s| Ok(lerp(ta, tb, s)))?;
                self.caps.insert((c, k), cap);
            }
            if self.chains[c].closed {
                // The last joint is the first one again, a turn later.
                let around = self.chains[c].length();
                for side in 0..2 {
                    let (v, t) = self.contacts[&(c, side, 0)].clone();
                    self.contacts.insert((c, side, n), (v, t + around));
                }
                let first = &self.caps[&(c, 0)];
                let cap = Cap {
                    edges: first.edges.clone(),
                    span: (first.span.0 + around, first.span.1 + around),
                };
                self.caps.insert((c, n), cap);
            }
        }
        Ok(())
    }

    fn joint_of(&self, e: End) -> usize {
        if e.last {
            self.chains[e.chain].links.len()
        } else {
            0
        }
    }

    fn station_of(&self, e: End) -> f64 {
        self.chains[e.chain].joints[self.joint_of(e)]
    }

    fn end_link(&self, e: End) -> &Link {
        let l = &self.chains[e.chain].links;
        if e.last {
            l.last().expect("a chain has links")
        } else {
            &l[0]
        }
    }

    fn close_ends(&mut self, picks: &[Pick]) -> Result<()> {
        let mut at_vertex: Vec<(Vertex, Vec<End>)> = Vec::new();
        for (chain, c) in self.chains.iter().enumerate().filter(|(_, c)| !c.closed) {
            for last in [false, true] {
                let v = if last {
                    c.links.last().expect("a chain has links").edge.back()
                } else {
                    c.links[0].edge.front()
                };
                let end = End { chain, last };
                match at_vertex.iter_mut().find(|(o, _)| o.id() == v.id()) {
                    Some((_, ends)) => ends.push(end),
                    None => at_vertex.push((v.clone(), vec![end])),
                }
            }
        }
        for (v, ends) in at_vertex {
            let degree = self.wedges[&v.id()].len();
            let here = at(p3(v.point()));
            match (ends.len(), degree) {
                (1, 3) => self.run_out(&v, ends[0])?,
                (2, 3) => self.mitre(&v, ends[0], ends[1])?,
                (k, d) if k == d && k >= 3 => self
                    .corner(&v, &ends, picks)
                    .map_err(|e| anyhow!("the corner at {here} cannot be built: {e}"))?,
                _ => bail!(
                    "the corner at {here} cannot be built: {} of the {degree} edges meeting there are selected; \
                     select all of them, or one",
                    ends.len()
                ),
            }
        }
        Ok(())
    }

    fn put_contact(&mut self, e: End, side: usize, v: &Vertex, t: f64) {
        self.contacts.insert((e.chain, side, self.joint_of(e)), (v.clone(), t));
    }

    /// One blend ending on the face across its end.
    fn run_out(&mut self, v: &Vertex, end: End) -> Result<()> {
        let here = at(p3(v.point()));
        let link = self.end_link(end);
        let (id, faces) = (link.edge.id(), link.faces);
        let other = |w: &Wedge| if w.a == id { w.b } else { w.a };
        let ws = &self.wedges[&v.id()];
        let beside = faces.map(|f| ws.iter().find(|w| w.face == f && (w.a == id || w.b == id)).map(other));
        let third = ws.iter().find(|w| w.a != id && w.b != id);
        let ([Some(ea), Some(eb)], Some(third)) = (beside, third) else {
            bail!("the blend cannot end at {here}");
        };
        let (wall, key) = (third.face, (third.face, third.a, third.b));
        let t0 = self.station_of(end);
        let dir = self.chains[end.chain].path(t0).1;
        let surf = &self.body.surfs[wall];
        let uv0 = surf
            .near(p3(v.point()), None)
            .ok_or_else(|| anyhow!("the blend cannot end at {here}"))?;
        ensure!(
            dot(surf.normal(uv0), dir).abs() > 0.05,
            "the edge continues smoothly past {here}: select that edge too, or turn on tangent propagation"
        );
        let mut found = Vec::new();
        for (side, e) in [ea, eb].into_iter().enumerate() {
            let (t, q) = self.meets(end.chain, t0, side, faces[side], e, v)?;
            let vertex = builder::vertex(pt(q));
            self.trim(e, v, &vertex)?;
            self.put_contact(end, side, &vertex, t);
            found.push((vertex, t));
        }
        let (ta, tb) = (found[0].1, found[1].1);
        let station = |s: f64| -> Result<f64> {
            if s <= 0.0 || s >= 1.0 {
                return Ok(if s <= 0.0 { ta } else { tb });
            }
            self.on_wall(end.chain, wall, uv0, lerp(ta, tb, s), s)
        };
        let cap = self.cap(end.chain, [&found[0], &found[1]], station)?;
        self.inserts.insert(key, cap.edges[0].clone());
        self.caps.insert((end.chain, self.joint_of(end)), cap);
        Ok(())
    }

    /// Ends a full round on the face across `end`, the edge of the center face between its sides'
    /// edges `near` (the chain's) and `far`.
    fn end_strip(&mut self, end: &Edge, near: EdgeID, far: EdgeID) -> Result<()> {
        let link = &self.chains[0].links[0];
        let last = [end.front().id(), end.back().id()].contains(&link.edge.back().id());
        let e = End { chain: 0, last };
        let v = self.joint(0, self.joint_of(e));
        let w = if end.front().id() == v.id() {
            end.back()
        } else {
            end.front()
        }
        .clone();
        let (here, faces) = (at(p3(v.point())), link.faces);
        let full = self.chains[0].full.expect("only full rounds end on strips");
        let wall = self.wedges[&v.id()]
            .iter()
            .find(|x| x.face != full.center && (x.a == end.id() || x.b == end.id()))
            .map(|x| x.face)
            .ok_or_else(|| anyhow!("the round cannot end at {here}"))?;
        let t0 = self.station_of(e);
        let surf = &self.body.surfs[wall];
        let uv0 = surf
            .near(p3(v.point()), None)
            .ok_or_else(|| anyhow!("the round cannot end at {here}"))?;
        ensure!(
            dot(surf.normal(uv0), self.chains[0].path(t0).1).abs() > 0.05,
            "the center face continues smoothly past {here}"
        );
        for (side, &face) in faces.iter().enumerate() {
            let (v, edge) = if side == full.far { (&w, far) } else { (&v, near) };
            let beside = self
                .shared_edge(v, face, wall, [edge, end.id()])
                .filter(|_| self.wedges[&v.id()].len() == 3)
                .ok_or_else(|| anyhow!("too many edges meet at {} to end the round there", at(p3(v.point()))))?;
            let (t, q) = self.meets(0, t0, side, face, beside, v)?;
            let vertex = builder::vertex(pt(q));
            self.trim(beside, v, &vertex)?;
            self.put_contact(e, side, &vertex, t);
        }
        let j = self.joint_of(e);
        let ends = [0, 1].map(|s| self.contacts[&(0, s, j)].clone());
        let (ta, tb) = (ends[0].1, ends[1].1);
        let cap = self.cap(0, [&ends[0], &ends[1]], |s| {
            if s <= 0.0 || s >= 1.0 {
                return Ok(if s <= 0.0 { ta } else { tb });
            }
            self.on_wall(0, wall, uv0, lerp(ta, tb, s), s)
        })?;
        // The boundary of the wall runs along `end` against that of the center face.
        let from_near = end.back().id() == v.id();
        self.swaps
            .insert((end.id(), wall), (cap.edges[0].clone(), from_near != (full.far == 0)));
        self.caps.insert((0, j), cap);
        Ok(())
    }

    /// Where the contacts of two chains on a face they share cross: their stations and the point.
    fn crossing(&self, i: End, si: usize, j: End, sj: usize, here: &str) -> Result<([f64; 2], P3)> {
        let (ci, cj) = (&self.chains[i.chain], &self.chains[j.chain]);
        // Not from the ends themselves: towards the inside of both edges.
        let x0 = [(i, ci), (j, cj)].map(|(e, c)| {
            let d = c.treatment.size().min(0.5 * self.end_link(e).length);
            self.station_of(e) + if e.last { -d } else { d }
        });
        let f = |x: &[f64]| match (ci.section(&self.body, x[0]), cj.section(&self.body, x[1])) {
            (Ok(a), Ok(b)) => sub(a.end(si), b.end(sj)).to_vec(),
            _ => vec![f64::NAN; 3],
        };
        let tol = 1e-5 * (1.0 + ci.treatment.size().max(cj.treatment.size()));
        let x = newton(x0.to_vec(), &[1e-4, 1e-4], tol, f)
            .ok_or_else(|| anyhow!("the blends meeting at {here} do not cross on the face between them"))?;
        let q = ci.section(&self.body, x[0])?.end(si);
        Ok(([x[0], x[1]], q))
    }

    /// Two blends meeting along a curve, at a corner whose third edge stays sharp.
    fn mitre(&mut self, v: &Vertex, i: End, j: End) -> Result<()> {
        let here = at(p3(v.point()));
        let (li, lj) = (self.end_link(i), self.end_link(j));
        let (ei, ej) = (li.edge.id(), lj.edge.id());
        let shared = (0..2)
            .flat_map(|a| (0..2).map(move |b| (a, b)))
            .find(|&(a, b)| li.faces[a] == lj.faces[b] && self.wedge(v, li.faces[a], ei, ej).is_some());
        let Some((si, sj)) = shared else {
            bail!("the blends cannot meet at {here}");
        };
        let third = self
            .shared_edge(v, li.faces[1 - si], lj.faces[1 - sj], [ei, ej])
            .ok_or_else(|| anyhow!("the blends cannot meet at {here}"))?;
        ensure!(
            self.chains[i.chain].convex == self.chains[j.chain].convex,
            "an inside and an outside edge meet at {here}: select the third edge there too"
        );
        let (inner, q) = self.crossing(i, si, j, sj, &here)?;
        let (fi, fj) = (li.faces[1 - si], lj.faces[1 - sj]);
        let (ti, p) = self.meets(i.chain, inner[0], 1 - si, fi, third, v)?;
        let (tj, pj) = self.meets(j.chain, inner[1], 1 - sj, fj, third, v)?;
        let reach = |q: P3| norm(sub(q, p3(v.point())));
        if reach(pj) > reach(p) {
            return self.mitre_from(v, [j, i], [sj, si], third, [inner[1], inner[0]], q, [(tj, pj), (ti, p)]);
        }
        self.mitre_from(v, [i, j], [si, sj], third, inner, q, [(ti, p), (tj, pj)])
    }

    /// The mitre once its corners are known. Blend i reaches at least as far along the third edge as
    /// blend j; when further, it runs on past j's contact and ends on the face beside j.
    #[allow(clippy::too_many_arguments)]
    fn mitre_from(
        &mut self,
        v: &Vertex,
        [i, j]: [End; 2],
        [si, sj]: [usize; 2],
        third: EdgeID,
        inner: [f64; 2],
        q: P3,
        [(ti, p), (tj, pj)]: [(f64, P3); 2],
    ) -> Result<()> {
        let here = at(p3(v.point()));
        let size = self.chains[i.chain].treatment.size();
        let (ci, cj) = (&self.chains[i.chain], &self.chains[j.chain]);
        let (inside, outside) = (builder::vertex(pt(q)), builder::vertex(pt(p)));
        // Where j's outer contact meets blend i: the stations on both, how far across i, the vertex.
        let level = norm(sub(p, pj)) < 1e-5 * (1.0 + size);
        let (wi, wj, sw, turn) = if level {
            (ti, tj, 1.0 - si as f64, outside.clone())
        } else {
            let sec = ci.section(&self.body, ti)?;
            let dir = cj.path(tj).1;
            let aside = |s: f64| {
                let d = sub(sec.piece.eval(s), pj);
                (norm(along(d, dir, -dot(d, dir))), dot(d, dir))
            };
            let s0 = (1..64)
                .map(|k| k as f64 / 64.0)
                .min_by(|a, b| aside(*a).0.total_cmp(&aside(*b).0))
                .expect("not empty");
            let f = |x: &[f64]| match (ci.section(&self.body, x[0]), cj.section(&self.body, x[1])) {
                (Ok(a), Ok(b)) => sub(a.piece.eval(x[2]), b.end(1 - sj)).to_vec(),
                _ => vec![f64::NAN; 3],
            };
            let x0 = vec![ti, tj + aside(s0).1, s0];
            let x = newton(x0, &[1e-4, 1e-4, 1e-4], 1e-6 * (1.0 + size), f)
                .filter(|x| x[2] > 0.0 && x[2] < 1.0)
                .ok_or_else(|| {
                    anyhow!("the blends of different sizes at {here} do not meet; select the third edge there too")
                })?;
            let w = cj.section(&self.body, x[1])?.end(1 - sj);
            (x[0], x[1], x[2], builder::vertex(pt(w)))
        };
        // Points across blend i that also lie on blend j; `s` runs from i's side 0.
        let pair = |s: f64| -> Result<[f64; 3]> {
            // Fraction from the inner contact to the outer one.
            let f = (s - si as f64) / (sw - si as f64);
            let x0 = vec![
                lerp(inner[0], wi, f),
                lerp(inner[1], wj, f),
                if sj == 0 { f } else { 1.0 - f },
            ];
            if f <= 1e-9 || f >= 1.0 - 1e-9 {
                return Ok([x0[0], x0[1], x0[2]]);
            }
            let g = |x: &[f64]| match (ci.section(&self.body, x[0]), cj.section(&self.body, x[1])) {
                (Ok(a), Ok(b)) => sub(a.piece.eval(s), b.piece.eval(x[2].clamp(0.0, 1.0))).to_vec(),
                _ => vec![f64::NAN; 3],
            };
            newton(x0, &[1e-4, 1e-4, 1e-4], 1e-6 * (1.0 + size), g)
                .map(|x| [x[0], x[1], x[2]])
                .ok_or_else(|| anyhow!("the blends meeting at {here} do not cross"))
        };
        // From i's inner contact outwards.
        let (edge, mut span) = self.across(i.chain, [&inside, &turn], (si as f64, sw), |s| Ok(pair(s)?[0]))?;
        // Blend j ends on the same curve.
        let ts: Vec<f64> = (0..=8)
            .map(|k| Ok(pair(lerp(si as f64, sw, k as f64 / 8.0))?[1]))
            .collect::<Result<_>>()?;
        let span_j = (
            ts.iter().copied().fold(f64::INFINITY, f64::min),
            ts.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        );
        let mut edges = vec![edge.clone()];
        let wall = self.end_link(j).faces[1 - sj];
        if !level {
            let uv0 = self.body.surfs[wall]
                .near(p, None)
                .ok_or_else(|| anyhow!("the blend cannot end at {here}"))?;
            let out = 1.0 - si as f64;
            let station = |s: f64| match (s - sw) / (out - sw) {
                f if f <= 1e-9 => Ok(wi),
                f if f >= 1.0 - 1e-9 => Ok(ti),
                f => self.on_wall(i.chain, wall, uv0, lerp(wi, ti, f), s),
            };
            let (rest, more) = self.across(i.chain, [&turn, &outside], (sw, out), station)?;
            span = (span.0.min(more.0), span.1.max(more.1));
            edges.push(rest);
        }
        let from_a = |s: usize, edges: Vec<Edge>| -> Vec<Edge> {
            if s == 0 {
                edges
            } else {
                edges.iter().rev().map(|e| e.inverse()).collect()
            }
        };
        let (cap_i, cap_j) = (from_a(si, edges.clone()), from_a(sj, vec![edge]));
        if !level {
            let ej = self.end_link(j).edge.id();
            let w = self
                .wedge(v, wall, ej, third)
                .ok_or_else(|| anyhow!("the blends cannot meet at {here}"))?;
            let key = (wall, w.a, w.b);
            self.inserts.insert(key, edges[1].clone());
            self.grown.insert((j.chain, 1 - sj));
        }
        self.trim(third, v, &outside)?;
        for (e, s, t_in, t_out, end) in [(i, si, inner[0], ti, &outside), (j, sj, inner[1], wj, &turn)] {
            self.put_contact(e, s, &inside, t_in);
            self.put_contact(e, 1 - s, end, t_out);
        }
        self.caps
            .insert((i.chain, self.joint_of(i)), Cap { edges: cap_i, span });
        self.caps.insert(
            (j.chain, self.joint_of(j)),
            Cap {
                edges: cap_j,
                span: span_j,
            },
        );
        Ok(())
    }

    /// Every edge at the vertex is blended: a patch between the ends of the blends.
    fn corner(&mut self, v: &Vertex, ends: &[End], picks: &[Pick]) -> Result<()> {
        let here = at(p3(v.point()));
        let vp = p3(v.point());
        // Neighbouring ends, the face between them, and where their contacts on it cross.
        struct Pair {
            face: usize,
            /// (end, its side on the face), as the face's boundary passes the vertex.
            ends: [(usize, usize); 2],
            key: (usize, EdgeID, EdgeID),
            t: [f64; 2],
        }
        let ids: Vec<EdgeID> = ends.iter().map(|&e| self.end_link(e).edge.id()).collect();
        let mut pairs = Vec::new();
        for w in &self.wedges[&v.id()] {
            let find = |id: EdgeID, leaving: bool| -> Option<(usize, usize)> {
                // The boundary of face A runs along the chain, that of face B against it.
                let k = (0..ends.len())
                    .find(|&k| ids[k] == id && ends[k].last != leaving)
                    .filter(|&k| self.end_link(ends[k]).faces[0] == w.face)
                    .map(|k| (k, 0));
                k.or_else(|| {
                    (0..ends.len())
                        .find(|&k| ids[k] == id && ends[k].last == leaving)
                        .filter(|&k| self.end_link(ends[k]).faces[1] == w.face)
                        .map(|k| (k, 1))
                })
            };
            let (Some(a), Some(b)) = (find(w.a, false), find(w.b, true)) else {
                bail!("its faces do not go once around it");
            };
            let (t, _) = self.crossing(ends[a.0], a.1, ends[b.0], b.1, &here)?;
            pairs.push(Pair {
                face: w.face,
                ends: [a, b],
                key: (w.face, w.a, w.b),
                t,
            });
        }
        // How far inside its edge each end must stop, and whether the contacts
        // of every face meet there in one point.
        let depth = |k: usize, t: f64| {
            let t0 = self.station_of(ends[k]);
            if ends[k].last {
                t0 - t
            } else {
                t - t0
            }
        };
        let size = ends
            .iter()
            .map(|e| self.chains[e.chain].treatment.size())
            .fold(0.0, f64::max);
        let near = 1e-5 * (1.0 + size);
        let length = |k: usize| self.end_link(ends[k]).length;
        let mut stop = vec![f64::NEG_INFINITY; ends.len()];
        let mut meet = vec![f64::INFINITY; ends.len()];
        for p in &pairs {
            for (&(k, _), &t) in p.ends.iter().zip(&p.t) {
                let d = depth(k, t);
                stop[k] = stop[k].max(d);
                meet[k] = meet[k].min(d);
            }
        }
        let setback: Vec<f64> = ends
            .iter()
            .map(|&e| {
                let l = self.end_link(e);
                let p = &picks[l.pick];
                // The pick's vertices are those of `analyze`, which may run against the chain.
                let first = self.body.topo.edges[p.edge].vertices[0];
                let at_first = norm(sub(self.body.topo.vertices[first], vp)) < 1e-9;
                p.setback[usize::from(!at_first)]
            })
            .collect();
        let tight = (0..ends.len()).all(|k| stop[k] - meet[k] < near) && setback.iter().all(|&s| s <= 0.0);
        if !tight {
            for (k, d) in stop.iter_mut().enumerate() {
                // Past the crossings by a quarter of the size, so every side of the patch has a length.
                let e = ends[k];
                let back = self.end_link(e).path.station(setback[k], length(k), e.last);
                *d = (*d + 0.25 * size).max(length(k) * if e.last { 1.0 - back } else { back });
            }
        }
        let t: Vec<f64> = (0..ends.len())
            .map(|k| self.station_of(ends[k]) + if ends[k].last { -stop[k] } else { stop[k] })
            .collect();
        for (k, &stop) in stop.iter().enumerate() {
            ensure!(
                stop < length(k),
                "the size is too large for the {} mm edge there",
                (length(k) * 100.0).round() / 100.0
            );
        }
        let secs: Vec<Section> = ends
            .iter()
            .zip(&t)
            .map(|(e, &t)| self.chains[e.chain].section(&self.body, t))
            .collect::<Result<_>>()?;
        // The ball touches every face at once: a piece of a sphere.
        let ball = secs[0]
            .center
            .filter(|c| tight && secs.iter().all(|s| s.center.is_some_and(|o| norm(sub(o, *c)) < near)));
        let bevel = tight && matches!(self.chains[ends[0].chain].treatment, Treatment::Chamfer { .. });
        // `patches` needs an even number of sides, and corners between its spokes.
        let halves = tight && !bevel && ball.is_none();
        // Contact vertices; in a tight corner two ends share the one on the face between them.
        let mut rim: Vec<Edge> = Vec::new();
        let mut sides: Vec<Edge> = Vec::new();
        for p in &pairs {
            let [(a, sa), (b, sb)] = p.ends;
            let (qa, qb) = (secs[a].end(sa), secs[b].end(sb));
            let va = builder::vertex(pt(qa));
            let vb = if tight { va.clone() } else { builder::vertex(pt(qb)) };
            self.put_contact(ends[a], sa, &va, t[a]);
            self.put_contact(ends[b], sb, &vb, t[b]);
            if tight {
                continue;
            }
            // Leaves each contact along it, towards the corner.
            let towards = |k: usize, s: usize| -> Result<P3> {
                let h = 1e-4 * if ends[k].last { 1.0 } else { -1.0 };
                let q = self.chains[ends[k].chain].section(&self.body, t[k] + h)?.end(s);
                Ok(unit(sub(q, secs[k].end(s))))
            };
            let (da, db) = (towards(a, sa)?, towards(b, sb)?);
            let reach = 0.39 * norm(sub(qb, qa));
            let flat = Piece {
                cps: [qa, along(qa, da, reach), along(qb, db, reach), qb]
                    .iter()
                    .map(|p| [p[0], p[1], p[2], 1.0])
                    .collect(),
                knots: vec![0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0],
            };
            let surf = &self.body.surfs[p.face];
            let mut side = flat.curve();
            if !matches!(surf.s, Surface::Plane(_)) {
                side = smooth(|s| {
                    let q = flat.eval(s);
                    Ok(surf.near(q, None).map_or(q, |uv| surf.at(uv)))
                })?;
            }
            let e = Edge::new(&va, &vb, side);
            self.inserts.insert(p.key, e.clone());
            sides.push(e);
        }
        for (k, &e) in ends.iter().enumerate() {
            let j = self.joint_of(e);
            let [a, b] = [0, 1].map(|s| self.contacts[&(e.chain, s, j)].0.clone());
            let mut curve = secs[k].piece.curve();
            let edges = if halves {
                let middle = builder::vertex(curve.subs(0.5));
                let second = curve.cut(0.5);
                vec![Edge::new(&a, &middle, curve), Edge::new(&middle, &b, second)]
            } else {
                vec![Edge::new(&a, &b, curve)]
            };
            // The patch runs along the cap against the blend, and starts at a middle.
            rim.extend(edges.iter().rev().map(|x| if e.last { x.clone() } else { x.inverse() }));
            if !e.last {
                let n = rim.len();
                rim[n - edges.len()..].reverse();
            }
            self.caps.insert(
                (e.chain, j),
                Cap {
                    edges,
                    span: (t[k], t[k]),
                },
            );
        }
        let mut loose: Vec<Edge> = rim.iter().cloned().chain(sides.iter().map(|e| e.inverse())).collect();
        let mut wire = vec![loose.remove(0)];
        while !loose.is_empty() {
            let end = wire.last().expect("not empty").back().id();
            let i = loose
                .iter()
                .position(|e| e.front().id() == end)
                .ok_or_else(|| anyhow!("the blends around it do not join up"))?;
            wire.push(loose.remove(i));
        }
        let wire: Wire = wire.into();
        let mean = unit(
            secs.iter()
                .flat_map(|s| s.normals)
                .fold([0.0; 3], |a, n| along(a, n, 1.0)),
        );
        let faces = if let Some(c) = ball {
            let rim: Vec<P3> = secs
                .iter()
                .flat_map(|s| (0..=8).map(|i| sub(s.piece.eval(i as f64 / 8.0), c)))
                .collect();
            let ball = ball_patch(c, &rim).ok_or_else(|| anyhow!("its faces are too sharp for one ball"))?;
            vec![oriented(vec![wire], ball, |_| mean)?]
        } else if bevel {
            // Chamfers meeting in points: flat when they lie in one plane.
            vec![builder::try_attach_plane(&[wire]).map_err(|_| anyhow!("the chamfers there do not meet in a plane"))?]
        } else {
            // shortcut: the patch is a height field on a 12 × 12 grid, which cannot follow anything
            // sharper; refine `fill` for these.
            let sharp = |e: &End| matches!(self.chains[e.chain].profile, Profile::Conic { rho } if rho > 0.85);
            ensure!(
                !ends.iter().any(sharp),
                "a conic fillet with a rho above 0.85 is too sharp where three edges meet"
            );
            let mut points = Vec::new();
            for (k, &e) in ends.iter().enumerate() {
                for s in evenly(&secs[k].piece, 48) {
                    let n = self.chains[e.chain].normal(&self.body, t[k], s)?;
                    points.push((secs[k].piece.eval(s), n));
                }
            }
            for (p, e) in pairs.iter().zip(&sides) {
                let (c, surf) = (e.curve(), &self.body.surfs[p.face]);
                let (a, b) = c.range_tuple();
                for i in 1..24 {
                    let q = p3(c.subs(lerp(a, b, i as f64 / 24.0)));
                    let uv = surf
                        .near(q, None)
                        .ok_or_else(|| anyhow!("a face there cannot be followed"))?;
                    points.push((q, surf.normal(uv)));
                }
            }
            let rim: Vec<Edge> = wire.into_iter().collect();
            patches(&rim, &fill(&points, mean)?, mean)?
        };
        self.patches.extend(faces.into_iter().map(|f| (f, pairs[0].face)));
        Ok(())
    }

    /// `e` (as a boundary runs it) between its new ends, if it has any.
    fn trimmed(&self, id: EdgeID, cache: &mut HashMap<EdgeID, Edge>) -> Result<Option<Edge>> {
        if let Some(e) = cache.get(&id) {
            return Ok(Some(e.clone()));
        }
        let Some(ends) = self.trims.get(&id) else {
            return Ok(None);
        };
        let e = &self.edges[&id];
        let front = ends[0].as_ref().unwrap_or(e.front()).clone();
        let back = ends[1].as_ref().unwrap_or(e.back()).clone();
        let old = e.curve();
        let short = || {
            anyhow!(
                "the size is too large: nothing is left of the edge between {} and {}",
                at(p3(e.front().point())),
                at(p3(e.back().point()))
            )
        };
        let (a, b) = old.range_tuple();
        let param = |v: &Vertex| {
            old.search_nearest_parameter(v.point(), SPHint1D::None, 100)
                .ok_or_else(short)
        };
        let u0 = if ends[0].is_some() { param(&front)? } else { a };
        let u1 = if ends[1].is_some() { param(&back)? } else { b };
        ensure!(u1 - u0 > 1e-6 * (b - a), short());
        let curve = if let Curve::Line(_) = old {
            Curve::Line(Line(front.point(), back.point()))
        } else {
            let mut c = old;
            if ends[1].is_some() {
                c.cut(u1);
            }
            if ends[0].is_some() {
                c = c.cut(u0);
            }
            c
        };
        let new = Edge::new(&front, &back, curve);
        cache.insert(id, new.clone());
        Ok(Some(new))
    }

    fn finish(self, solid: &Solid) -> Result<Blended> {
        // Contact edges by (old edge, face), running with the chain; and the blend faces.
        let mut rails = self.swaps.clone();
        let gone = self.chains.iter().find_map(|c| c.full).map(|f| f.center);
        let mut blends: Vec<(Face, usize)> = Vec::new();
        for (c, chain) in self.chains.iter().enumerate() {
            for (k, link) in chain.links.iter().enumerate() {
                let (cap0, cap1) = (&self.caps[&(c, k)], &self.caps[&(c, k + 1)]);
                let p = at(p3(link.edge.front().point()));
                let mut rail = Vec::new();
                let net = Net::build(chain, &self.body, cap0.span.0, cap1.span.1.max(cap0.span.1))?;
                for side in 0..2 {
                    let ((v0, t0), (v1, t1)) = (&self.contacts[&(c, side, k)], &self.contacts[&(c, side, k + 1)]);
                    ensure!(
                        t1 - t0 > 1e-6,
                        "the size is too large: nothing is left of the edge at {p}"
                    );
                    let (mut a, mut b) = (*t0, *t1);
                    if self.grown.contains(&(c, side)) {
                        (a, b) = (a.max(0.0), b.min(chain.length()));
                    }
                    self.on_face(chain, side, a, b)?;
                    let e = Edge::new(v0, v1, net.rail(side, *t0, *t1));
                    let old = chain.full.filter(|f| f.far == side).map_or(link.edge.id(), |f| f.edge);
                    rails.insert((old, link.faces[side]), (e.clone(), side == 0));
                    rail.push(e);
                }
                let wire: Wire = [rail[0].inverse()]
                    .into_iter()
                    .chain(cap0.edges.iter().cloned())
                    .chain([rail[1].clone()])
                    .chain(cap1.edges.iter().rev().map(|e| e.inverse()))
                    .collect();
                let mid = 0.5 * (cap0.span.0 + cap1.span.1);
                let out = chain.normal(&self.body, mid, 0.5)?;
                blends.push((oriented(vec![wire], net.surface(), |_| out)?, link.faces[0]));
            }
        }
        let mut cache = HashMap::new();
        let mut faces: Vec<Face> = Vec::new();
        for (fi, face) in self.body.faces.iter().enumerate() {
            if gone == Some(fi) {
                faces.push(face.clone());
                continue;
            }
            let mut touched = false;
            let mut wires = Vec::new();
            for w in face.boundaries() {
                let olds: Vec<&Edge> = w.edge_iter().collect();
                let mut news = Vec::new();
                for (i, old) in olds.iter().enumerate() {
                    let new = if let Some((r, with)) = rails.get(&(old.id(), fi)) {
                        if *with {
                            r.clone()
                        } else {
                            r.inverse()
                        }
                    } else if let Some(t) = self.trimmed(old.id(), &mut cache)? {
                        if old.orientation() {
                            t
                        } else {
                            t.inverse()
                        }
                    } else {
                        (*old).clone()
                    };
                    touched |= new.id() != old.id();
                    let from = new.back().id();
                    news.push(new);
                    let next = olds[(i + 1) % olds.len()];
                    if let Some(e) = self.inserts.get(&(fi, old.id(), next.id())) {
                        news.push(if e.front().id() == from { e.clone() } else { e.inverse() });
                    }
                }
                wires.push(Wire::from(news));
            }
            faces.push(if touched {
                crate::topology::face_like(face, wires).map_err(|e| anyhow!("a face does not close: {e}"))?
            } else {
                face.clone()
            });
        }
        // Back into shells: each new face joins the shell of the face it grew from.
        let mut shells = Vec::new();
        let mut from = Vec::new();
        let mut first = 0;
        for old in solid.boundaries() {
            let range = first..first + old.len();
            first = range.end;
            let kept = || range.clone().filter(|&f| gone != Some(f));
            let mut shell: Vec<Face> = kept().map(|f| faces[f].clone()).collect();
            from.extend(kept().map(Some));
            for (f, home) in blends.iter().chain(&self.patches) {
                if range.contains(home) {
                    shell.push(f.clone());
                    from.push(None);
                }
            }
            let shell: Shell = shell.into();
            ensure!(
                shell.shell_condition() == ShellCondition::Closed,
                "the blended body does not close"
            );
            shells.push(shell);
        }
        let solid = Solid::try_new(shells).map_err(|e| anyhow!("the blended body is invalid: {e:?}"))?;
        Ok(Blended { solid, from })
    }

    /// The contact between two stations must run on its face, not through a hole or past its edge.
    fn on_face(&self, chain: &Chain, side: usize, t0: f64, t1: f64) -> Result<()> {
        for i in 1..8 {
            let t = lerp(t0, t1, i as f64 / 8.0);
            let q = chain.section(&self.body, t)?.end(side);
            let face = &self.body.topo.faces[chain.face(side, t)];
            let size = chain.treatment.size();
            ensure!(
                face.distance(q) < 1e-3 * (1.0 + size) + self.body.topo.tol,
                "the size is too large: the {} mm blend does not fit on the face at {}",
                (size * 100.0).round() / 100.0,
                at(q)
            );
        }
        Ok(())
    }
}

/// A piece of the sphere about `c` with room for `rim` (points from the center), its poles out of
/// the way.
fn ball_patch(c: P3, rim: &[P3]) -> Option<Surface> {
    const AXES: usize = 400;
    let r = norm(rim[0]);
    // The axis the rim stays the farthest from the poles of.
    let reach = |axis: P3| rim.iter().map(|&p| dot(p, axis).abs() / r).fold(0.0, f64::max);
    let axis = (0..AXES)
        .map(|i| {
            let h = (i as f64 + 0.5) / AXES as f64;
            let (sin, cos) = (i as f64 * PI * (3.0 - 5f64.sqrt())).sin_cos();
            let q = (1.0 - h * h).sqrt();
            [q * cos, q * sin, h]
        })
        .min_by(|&a, &b| reach(a).total_cmp(&reach(b)))?;
    let sum = rim.iter().fold([0.0; 3], |a, &p| along(a, p, 1.0));
    let m = unit(along(sum, axis, -dot(sum, axis)));
    let side = cross(axis, m);
    let (a, wide) = (75f64.to_radians(), 120f64.to_radians());
    let around = |p: P3| dot(p, side).atan2(dot(p, m)).abs();
    if reach(axis) > 70f64.to_radians().sin() || rim.iter().any(|&p| around(p) > 0.95 * wide) {
        return None;
    }
    let meridian = arc_piece(c, m, axis, r, -a, 2.0 * a);
    let mut knots = Vec::new();
    let rows = meridian
        .cps
        .iter()
        .map(|p| {
            let w = p[3];
            let q = [p[0] / w, p[1] / w, p[2] / w];
            let h = dot(sub(q, c), axis);
            let out = dot(sub(q, c), m);
            let ring = arc_piece(along(c, axis, h), m, side, out, -wide, 2.0 * wide);
            knots.clone_from(&ring.knots);
            ring.cps.iter().map(|k| vec4(k) * w).collect()
        })
        .collect();
    Some(surface(meridian.knots.clone(), knots, rows))
}

/// A smooth sheet: heights over a plane.
struct Field {
    o: P3,
    axes: [P3; 3],
    height: Box<dyn Fn(f64, f64) -> f64>,
}

impl Field {
    /// Coordinates in the plane, and the height above it.
    fn flat(&self, p: P3) -> P3 {
        self.axes.map(|a| dot(sub(p, self.o), a))
    }

    fn space(&self, q: P3) -> P3 {
        (0..3).fold(self.o, |p, i| along(p, self.axes[i], q[i]))
    }
}

/// The sheet through `points` with the given outward normals: a cubic spline height over the plane
/// across `up`, changing its curvature as little as it can.
fn fill(points: &[(P3, P3)], up: P3) -> Result<Field> {
    const CELLS: usize = 12;
    const N: usize = CELLS + 3;
    let t = if up[0].abs() < 0.6 {
        [1.0, 0.0, 0.0]
    } else {
        [0.0, 1.0, 0.0]
    };
    let x = unit(cross(up, t));
    let y = cross(up, x);
    let o = points[0].0;
    let flat: Vec<[f64; 3]> = points
        .iter()
        .map(|(p, _)| {
            let d = sub(*p, o);
            [dot(d, x), dot(d, y), dot(d, up)]
        })
        .collect();
    let bound = |i: usize| {
        let lo = flat.iter().map(|p| p[i]).fold(f64::INFINITY, f64::min);
        let hi = flat.iter().map(|p| p[i]).fold(f64::NEG_INFINITY, f64::max);
        (lo, hi)
    };
    let (bx, by) = (bound(0), bound(1));
    let width = 1.05 * (bx.1 - bx.0).max(by.1 - by.0);
    let corner = [(bx.0 + bx.1 - width) / 2.0, (by.0 + by.1 - width) / 2.0];
    let h = width / CELLS as f64;
    // Uniform cubic B-spline values and slopes (per cell) at `u` cells.
    let basis = |u: f64| {
        let i = (u.floor().max(0.0) as usize).min(CELLS - 1);
        let f = u - i as f64;
        let g = 1.0 - f;
        let v = [
            g * g * g / 6.0,
            (3.0 * f * f * f - 6.0 * f * f + 4.0) / 6.0,
            (-3.0 * f * f * f + 3.0 * f * f + 3.0 * f + 1.0) / 6.0,
            f * f * f / 6.0,
        ];
        let d = [
            -g * g / 2.0,
            (3.0 * f * f - 4.0 * f) / 2.0,
            (-3.0 * f * f + 2.0 * f + 1.0) / 2.0,
            f * f / 2.0,
        ];
        (i, v, d)
    };
    let mut ata = DMatrix::<f64>::zeros(N * N, N * N);
    let mut atb = DVector::<f64>::zeros(N * N);
    let mut add = |terms: &[(usize, f64)], rhs: f64, weight: f64| {
        for &(i, a) in terms {
            for &(j, b) in terms {
                ata[(i, j)] += weight * a * b;
            }
            atb[i] += weight * a * rhs;
        }
    };
    for (p, (_, n)) in flat.iter().zip(points) {
        let nz = dot(*n, up);
        ensure!(nz > 0.1, "its faces turn too far for one patch");
        let (i, bu, du) = basis((p[0] - corner[0]) / h);
        let (j, bv, dv) = basis((p[1] - corner[1]) / h);
        let terms = |a: &[f64; 4], b: &[f64; 4]| -> Vec<(usize, f64)> {
            (0..16)
                .map(|k| ((i + k / 4) * N + j + k % 4, a[k / 4] * b[k % 4]))
                .collect()
        };
        add(&terms(&bu, &bv), p[2], 1e6);
        add(&terms(&du, &bv), -dot(*n, x) / nz * h, 1e3);
        add(&terms(&bu, &dv), -dot(*n, y) / nz * h, 1e3);
    }
    // Third differences: a patch that changes its curvature as little as possible.
    for a in 0..N {
        for b in 0..N - 3 {
            for d in [[a * N + b, 1], [b * N + a, N]] {
                let at = |k: usize| d[0] + k * d[1];
                add(&[(at(0), -1.0), (at(1), 3.0), (at(2), -3.0), (at(3), 1.0)], 0.0, 1.0);
            }
        }
    }
    let z = ata
        .cholesky()
        .ok_or_else(|| anyhow!("the patch has no solution"))?
        .solve(&atb);
    Ok(Field {
        o,
        axes: [x, y, up],
        height: Box::new(move |px, py| {
            let (i, bu, _) = basis((px - corner[0]) / h);
            let (j, bv, _) = basis((py - corner[1]) / h);
            (0..16)
                .map(|k| z[(i + k / 4) * N + j + k % 4] * bu[k / 4] * bv[k % 4])
                .sum()
        }),
    })
}

/// Four-sided faces covering the inside of `rim` (an even number of edges, in order), following
/// `field` inside and the rim's own curves exactly at the border.
fn patches(rim: &[Edge], field: &Field, up: P3) -> Result<Vec<Face>> {
    // The border of the patch has to be as near its edges as the mesher welds points.
    let fits = |k: usize| -> Result<bool> {
        let at = |e: &Edge, t: f64| {
            let c = e.oriented_curve();
            let (a, b) = c.range_tuple();
            p3(c.subs(lerp(a, b, t)))
        };
        for e in rim {
            let params: Vec<f64> = (0..=k).map(|i| i as f64 / k as f64).collect();
            let points: Vec<_> = params
                .iter()
                .map(|&t| at(e, t))
                .map(|p| vec![[p[0], p[1], p[2], 1.0]])
                .collect();
            let (knots, mut cols) = through(&params, &points)?;
            let cps = cols.remove(0);
            let c = Piece { cps, knots }.curve();
            let miss = |i: usize| {
                let t = (i as f64 + 0.5) / k as f64;
                norm(sub(p3(c.subs(t)), at(e, t)))
            };
            if (0..k).any(|i| miss(i) > 2e-6) {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let mut k = 16;
    while k < 128 && !fits(k)? {
        k *= 2;
    }
    let step = |i: usize| i as f64 / k as f64;
    let params: Vec<f64> = (0..=k).map(step).collect();
    let sides: Vec<Vec<P3>> = rim
        .iter()
        .map(|e| {
            let c = e.oriented_curve();
            let (a, b) = c.range_tuple();
            (0..=k).map(|i| field.flat(p3(c.subs(lerp(a, b, step(i)))))).collect()
        })
        .collect();
    let all: Vec<P3> = sides.iter().flat_map(|s| s[..k].to_vec()).collect();
    let mid = [0, 1].map(|i| all.iter().map(|p| p[i]).sum::<f64>() / all.len() as f64);
    let middle = [mid[0], mid[1], (field.height)(mid[0], mid[1])];
    let center = builder::vertex(pt(field.space(middle)));
    let row = |points: &[P3]| -> Vec<[f64; 4]> { points.iter().map(|p| [p[0], p[1], p[2], 1.0]).collect() };
    let columns = |rows: &[Vec<P3>]| {
        let values: Vec<_> = rows.iter().map(|r| row(r)).collect();
        through(&params, &values)
    };
    // From every second corner of the rim to the middle.
    let n = rim.len() / 2;
    let spokes: Vec<(Vec<P3>, Edge)> = (0..n)
        .map(|n| {
            let p = sides[2 * n][0];
            let d = p[2] - (field.height)(p[0], p[1]);
            let line: Vec<P3> = params
                .iter()
                .map(|&t| {
                    let (x, y) = (lerp(p[0], mid[0], t), lerp(p[1], mid[1], t));
                    [x, y, (field.height)(x, y) + d * (1.0 - t)]
                })
                .collect();
            let points: Vec<Vec<P3>> = line.iter().map(|&q| vec![field.space(q)]).collect();
            let (knots, cols) = columns(&points)?;
            let curve = Piece {
                cps: cols[0].clone(),
                knots,
            }
            .curve();
            Ok((line, Edge::new(rim[2 * n].front(), &center, curve)))
        })
        .collect::<Result<_>>()?;
    (0..n)
        .map(|m| {
            // u runs along the first side and back along the next spoke; v along this spoke and the
            // second side.
            let (left, right) = (&spokes[m], &spokes[(m + 1) % n]);
            let (bottom, side) = (&sides[2 * m], &sides[2 * m + 1]);
            let top: Vec<P3> = right.0.iter().rev().copied().collect();
            let coons = |i: usize, j: usize, get: &dyn Fn(P3) -> f64| {
                let (u, v) = (step(i), step(j));
                lerp(get(bottom[i]), get(top[i]), v) + lerp(get(left.0[j]), get(side[j]), u)
                    - lerp(
                        lerp(get(bottom[0]), get(bottom[k]), u),
                        lerp(get(top[0]), get(top[k]), u),
                        v,
                    )
            };
            let grid: Vec<Vec<P3>> = (0..=k)
                .map(|i| {
                    (0..=k)
                        .map(|j| {
                            let (x, y) = (coons(i, j, &|p| p[0]), coons(i, j, &|p| p[1]));
                            // The field misses the border by a hair: spread that over the inside.
                            let miss = coons(i, j, &|p| p[2] - (field.height)(p[0], p[1]));
                            field.space([x, y, (field.height)(x, y) + miss])
                        })
                        .collect()
                })
                .collect();
            for i in 0..k {
                for j in 0..k {
                    let (a, b) = (sub(grid[i + 1][j], grid[i][j]), sub(grid[i][j + 1], grid[i][j]));
                    // Where the border goes on smoothly past a corner, the cell there is flat.
                    ensure!(
                        dot(cross(a, b), up) > -0.01 * norm(a) * norm(b),
                        "its patch folds over itself"
                    );
                }
            }
            // Along u first, then the control points along v.
            let (us, cols) = columns(&grid)?;
            let (vs, net) = through(&params, &cols)?;
            let rows: Vec<Vec<Point3>> = net
                .iter()
                .map(|r| r.iter().map(|c| pt([c[0], c[1], c[2]])).collect())
                .collect();
            let surface = Surface::BSplineSurface(BSplineSurface::new((KnotVec::from(us), KnotVec::from(vs)), rows));
            let wire: Wire = vec![
                rim[2 * m].clone(),
                rim[2 * m + 1].clone(),
                right.1.clone(),
                left.1.inverse(),
            ]
            .into();
            oriented(vec![wire], surface, |_| up)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boolean::{subtract, union};
    use crate::mass::mass_properties;
    use crate::mesher::print_mesh;
    use crate::operations::{extrude, extrude_circle, extrude_polygon, ProfileRegion, ProfileSegment};
    use crate::solid::Plane as Frame;
    use crate::topology::analyze;

    fn vol(s: &Solid) -> f64 {
        mass_properties(&[print_mesh(s, 0.002)]).volume
    }

    fn cuboid(w: f64, d: f64, h: f64) -> Solid {
        extrude_polygon(&[[0.0, 0.0], [w, 0.0], [w, d], [0.0, d]], h).unwrap()
    }

    fn picks(topo: &Topology, treatment: impl Fn(usize) -> Option<Treatment>) -> Vec<Pick> {
        (0..topo.edges.len())
            .filter_map(|edge| {
                treatment(edge).map(|treatment| Pick {
                    edge,
                    treatment,
                    flip: false,
                    profile: Profile::Circular,
                    setback: [0.0; 2],
                })
            })
            .collect()
    }

    fn fillet(radius: f64) -> Option<Treatment> {
        Some(Treatment::Fillet { radius })
    }

    /// Closed, not empty, and every triangle of it on a face that was meshed.
    fn watertight(s: &Solid) {
        watertight_within(s, 0.01);
    }

    fn watertight_within(s: &Solid, tol: f64) {
        let m = print_mesh(s, tol);
        let mut open: HashMap<(usize, usize), i32> = HashMap::new();
        for t in &m.triangles {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                *open.entry((a.min(b), a.max(b))).or_default() += if a < b { 1 } else { -1 };
            }
        }
        let bad: Vec<_> = open.iter().filter(|(_, &n)| n != 0).map(|(e, _)| *e).collect();
        let mut on: Vec<u32> = m
            .triangles
            .iter()
            .zip(&m.face_of)
            .filter(|(t, _)| bad.iter().any(|&(a, b)| t.contains(&a) && t.contains(&b)))
            .map(|(_, &f)| f)
            .collect();
        on.sort();
        on.dedup();
        assert!(
            bad.is_empty(),
            "{} open mesh edges, on faces {on:?} of {}",
            bad.len(),
            s.face_iter().count()
        );
        for i in 0..s.face_iter().count() {
            assert!(m.face_of.contains(&(i as u32)), "face {i} has no triangles");
        }
    }

    fn close(got: f64, want: f64, tol: f64) {
        assert!((got - want).abs() < tol, "{got} vs {want}");
    }

    /// Volume of a w×d×h box with every edge rounded by r.
    fn rounded(w: f64, d: f64, h: f64, r: f64) -> f64 {
        let (a, b, c) = (w - 2.0 * r, d - 2.0 * r, h - 2.0 * r);
        a * b * c + 2.0 * r * (a * b + b * c + c * a) + PI * r * r * (a + b + c) + 4.0 / 3.0 * PI * r.powi(3)
    }

    #[test]
    fn every_edge_of_a_box_rounded_equally_has_ball_corners() {
        let s = cuboid(30.0, 20.0, 10.0);
        let topo = analyze(&s, 0.01);
        let out = blend(&s, &topo, &picks(&topo, |_| fillet(2.0))).unwrap();
        assert_eq!(out.solid.face_iter().count(), 26);
        watertight(&out.solid);
        close(vol(&out.solid), rounded(30.0, 20.0, 10.0, 2.0), 0.3);
    }

    /// The face of `topo` with this outward normal, through this point.
    fn flat(topo: &Topology, n: P3, p: P3) -> usize {
        let hit = |f: &crate::topology::TopoFace| {
            let plane = f.plane.unwrap();
            norm(sub(plane.normal(), n)) < 1e-6 && dot(sub(plane.origin, p), n).abs() < 1e-6
        };
        topo.faces.iter().position(hit).unwrap()
    }

    /// The area a fillet of radius 1 takes off a square corner.
    fn corner_area(profile: Profile) -> f64 {
        // Contacts at (1, 0) and (0, 1), corner at the origin.
        let at = |t: f64| -> [f64; 2] {
            let s = 1.0 - t;
            match profile {
                Profile::Circular => {
                    let a = t * PI / 2.0;
                    [1.0 - a.sin(), 1.0 - a.cos()]
                }
                Profile::Conic { rho } => {
                    let d = s * s + 2.0 * s * t * rho / (1.0 - rho) + t * t;
                    [s * s / d, t * t / d]
                }
                Profile::Curvature => {
                    let x =
                        |s: f64, t: f64| s.powi(5) + 5.0 * s.powi(4) * t * 2.0 / 3.0 + 10.0 * s.powi(3) * t * t / 2.0;
                    [x(s, t), x(t, s)]
                }
            }
        };
        (0..4000)
            .map(|i| {
                let (a, b) = (at(i as f64 / 4000.0), at((i + 1) as f64 / 4000.0));
                0.5 * (a[0] * b[1] - a[1] * b[0]).abs()
            })
            .sum()
    }

    fn shaped(topo: &Topology, on: impl Fn(usize) -> bool, radius: f64, profile: Profile) -> Vec<Pick> {
        let mut p = picks(topo, |e| on(e).then_some(Treatment::Fillet { radius }));
        p.iter_mut().for_each(|p| p.profile = profile);
        p
    }

    const PROFILES: [Profile; 6] = [
        Profile::Circular,
        Profile::Conic { rho: 0.05 },
        Profile::Conic { rho: 0.5 },
        Profile::Conic { rho: 0.75 },
        Profile::Conic { rho: 0.95 },
        Profile::Curvature,
    ];

    #[test]
    fn profiles_take_off_their_own_area() {
        close(corner_area(Profile::Circular), 1.0 - PI / 4.0, 1e-6);
        close(corner_area(Profile::Conic { rho: 0.5 }), 1.0 / 6.0, 1e-6);
        let outside = cuboid(30.0, 20.0, 15.0);
        let l = [
            [0.0, 0.0],
            [30.0, 0.0],
            [30.0, 10.0],
            [10.0, 10.0],
            [10.0, 30.0],
            [0.0, 30.0],
        ];
        let inside = extrude_polygon(&l, 20.0).unwrap();
        for profile in PROFILES {
            for (s, mid, length, sign) in [
                (&outside, [15.0, 0.0, 15.0], 30.0, -1.0),
                (&inside, [10.0, 10.0, 10.0], 20.0, 1.0),
            ] {
                let topo = analyze(s, 0.01);
                let out = blend(
                    s,
                    &topo,
                    &shaped(&topo, |e| norm(sub(topo.edges[e].mid, mid)) < 1e-6, 4.0, profile),
                );
                let out = out.unwrap().solid;
                watertight(&out);
                let want = sign * corner_area(profile) * 16.0 * length;
                close(vol(&out) - vol(s), want, 0.5);
            }
        }
    }

    #[test]
    fn profiles_meet_at_corners() {
        let s = cuboid(30.0, 20.0, 15.0);
        let topo = analyze(&s, 0.01);
        for profile in PROFILES {
            // The top edges mitre; all twelve meet in patches.
            let top = blend(&s, &topo, &shaped(&topo, |e| topo.edges[e].mid[2] > 14.9, 3.0, profile)).unwrap();
            watertight(&top.solid);
            let all = blend(&s, &topo, &shaped(&topo, |_| true, 3.0, profile));
            if profile == (Profile::Conic { rho: 0.95 }) {
                let err = all.err().unwrap().to_string();
                assert!(err.contains("too sharp where three edges meet"), "{err}");
                continue;
            }
            let all = all.unwrap_or_else(|e| panic!("{profile:?}: {e}"));
            watertight(&all.solid);
            // Along the edges between the corners, and less than a whole corner cube at each.
            let off = 9000.0 - vol(&all.solid);
            let edges = corner_area(profile) * 9.0 * 4.0 * (24.0 + 14.0 + 9.0);
            assert!(off > edges && off < edges + 8.0 * 27.0, "{profile:?}: {off} vs {edges}");
        }
    }

    /// The first (or last) curvature of a curve, and which way it bends.
    fn curved(c: &Piece, last: bool) -> P3 {
        let h = 1e-3;
        let p = [0.0, h, 2.0 * h, 3.0 * h].map(|t| c.eval(if last { 1.0 - t } else { t }));
        let sum = |k: [f64; 4]| -> P3 { std::array::from_fn(|i| (0..4).map(|j| k[j] * p[j][i]).sum()) };
        let d = sum([-11.0 / 6.0, 3.0, -1.5, 1.0 / 3.0]).map(|v| v / h);
        let dd = sum([2.0, -5.0, 4.0, -1.0]).map(|v| v / (h * h));
        let v2 = dot(d, d);
        along(dd, d, -dot(dd, d) / v2).map(|v| v / v2)
    }

    #[test]
    fn a_curvature_continuous_profile_is_as_curved_as_the_faces() {
        // Half a round bar: its flat face meets the round one along straight edges.
        let arc = ProfileSegment::Arc {
            center: [0.0, 0.0],
            from: [10.0, 0.0],
            to: [-10.0, 0.0],
            ccw: true,
        };
        let line = ProfileSegment::Line {
            from: [-10.0, 0.0],
            to: [10.0, 0.0],
        };
        let region = ProfileRegion {
            outer: vec![arc, line],
            holes: Vec::new(),
        };
        let s = extrude(&[region], 20.0, &Frame::TOP).unwrap().remove(0);
        let topo = analyze(&s, 0.01);
        let edge = |e: usize| norm(sub(topo.edges[e].mid, [10.0, 0.0, 10.0])) < 1e-6;
        let p = shaped(&topo, edge, 2.0, Profile::Curvature);
        assert_eq!(p.len(), 1);
        let b = Builder::new(&s, &topo, &p).unwrap();
        let sec = b.chains[0].section(&b.body, 10.0).unwrap();
        for last in [false, true] {
            let q = sec.end(usize::from(last));
            let k = curved(&sec.piece, last);
            // Towards the bar's axis at 1/10 per mm on the round face, not at all on the flat one.
            let round = q[1] > 1e-6;
            let want = if round {
                [-q[0] / 100.0, -q[1] / 100.0, 0.0]
            } else {
                [0.0; 3]
            };
            assert!(norm(sub(k, want)) < 1e-3, "{k:?} instead of {want:?} at {q:?}");
        }
        watertight(&blend(&s, &topo, &p).unwrap().solid);
    }

    /// What a radius `r(position)` takes off the rim of a round bar (`out` = −1) or a hole (1), or
    /// adds at the foot of a boss (1), of radius `rim`.
    fn rim_volume(rim: f64, out: f64, r: impl Fn(f64) -> f64) -> f64 {
        let n = 4000;
        let ring = |r: f64| {
            // The area between the arc and the corner, and how far its middle is from the corner.
            let area = (1.0 - PI / 4.0) * r * r;
            let middle = (0.5 * r.powi(3) - PI / 4.0 * r * r * (r - 4.0 * r / (3.0 * PI))) / area;
            area * (rim + out * middle)
        };
        (0..n).map(|i| ring(r((i as f64 + 0.5) / n as f64))).sum::<f64>() * 2.0 * PI / n as f64
    }

    #[test]
    fn a_variable_fillet_goes_round_a_rim() {
        // 1 mm at 0°, 3 mm at 180°, eased between them.
        let law = |x: f64| {
            let u = if x < 0.5 { 2.0 * x } else { 2.0 - 2.0 * x };
            1.0 + 2.0 * (3.0 * u * u - 2.0 * u * u * u)
        };
        let radii = [[0.0, 1.0], [0.5, 3.0]];
        let bar = extrude_circle([0.0, 0.0], 10.0, 20.0).unwrap();
        let plate = extrude_polygon(&[[-20.0, -20.0], [20.0, -20.0], [20.0, 20.0], [-20.0, 20.0]], 8.0).unwrap();
        let hole = subtract(&plate, &extrude_circle([0.0, 0.0], 10.0, 30.0).unwrap());
        let peg = ProfileRegion {
            outer: vec![ProfileSegment::Circle {
                center: [0.0, 0.0],
                radius: 10.0,
                ccw: true,
            }],
            holes: Vec::new(),
        };
        let mut from = Frame::TOP;
        from.origin[2] = 4.0;
        let boss = union(&plate, &extrude(&[peg], 16.0, &from).unwrap()[0]);
        for (s, z, out, name) in [
            (bar.clone(), 20.0, -1.0, "end of a bar"),
            (bar, 0.0, -1.0, "other end of a bar"),
            (hole.unwrap().remove(0), 8.0, 1.0, "hole"),
            (boss.unwrap().unwrap(), 8.0, 1.0, "foot of a boss"),
        ] {
            let topo = analyze(&s, 0.01);
            for e in 0..topo.edges.len() {
                let te = &topo.edges[e];
                if !matches!(te.curve, EdgeCurve::Circle { center, .. } if (center[2] - z).abs() < 1e-6) {
                    continue;
                }
                let done = variable_fillet(&s, &topo, e, &radii)
                    .unwrap_or_else(|x| panic!("{name}: {x}"))
                    .solid;
                watertight(&done);
                let off = (vol(&s) - vol(&done)).abs();
                close(off, rim_volume(10.0, out, law), 0.3);
                // Whichever arc was picked, the small radius is at +X.
                let mut at = [f64::MAX; 2];
                for p in &print_mesh(&done, 0.01).vertices {
                    let r = (p[0] * p[0] + p[1] * p[1]).sqrt();
                    if (p[2] - z).abs() < 1e-6 && p[1].abs() < 0.3 && (r - 10.0).abs() < 4.0 {
                        let i = usize::from(p[0] < 0.0);
                        at[i] = at[i].min(4.0 - (r - 10.0).abs());
                    }
                }
                close(at[0], 3.0, 0.02);
                close(at[1], 1.0, 0.02);
            }
        }
    }

    #[test]
    fn a_variable_fillet_follows_edges_of_every_kind() {
        // Along the edge from its start: from 1 to 3 mm, whichever way the faces run.
        let s = cuboid(30.0, 20.0, 15.0);
        let topo = analyze(&s, 0.01);
        for (e, te) in topo.edges.iter().enumerate() {
            let out = variable_fillet(&s, &topo, e, &[[0.0, 1.0], [1.0, 3.0]]).unwrap().solid;
            watertight(&out);
            close(9000.0 - vol(&out), (1.0 - PI / 4.0) * te.length * 13.0 / 3.0, 0.05);
            let start = topo.vertices[te.vertices[0]];
            let gap = out
                .vertex_iter()
                .map(|v| norm(sub(p3(v.point()), start)))
                .fold(f64::MAX, f64::min);
            close(gap, 1.0, 1e-6);
        }
        // A quarter of a rim, and a spline.
        let line = |from, to| ProfileSegment::Line { from, to };
        let quarter = ProfileRegion {
            outer: vec![
                line([0.0, 0.0], [15.0, 0.0]),
                ProfileSegment::Arc {
                    center: [0.0, 0.0],
                    from: [15.0, 0.0],
                    to: [0.0, 15.0],
                    ccw: true,
                },
                line([0.0, 15.0], [0.0, 0.0]),
            ],
            holes: Vec::new(),
        };
        let wave = ProfileRegion {
            outer: vec![
                line([0.0, 0.0], [40.0, 0.0]),
                ProfileSegment::Bezier([[40.0, 0.0], [45.0, 25.0], [10.0, 5.0], [0.0, 25.0]]),
                line([0.0, 25.0], [0.0, 0.0]),
            ],
            holes: Vec::new(),
        };
        for region in [quarter, wave] {
            let s = extrude(&[region], 10.0, &Frame::TOP).unwrap().remove(0);
            let topo = analyze(&s, 0.01);
            for (e, te) in topo.edges.iter().enumerate() {
                if matches!(te.curve, EdgeCurve::Line { .. }) {
                    continue;
                }
                let out = variable_fillet(&s, &topo, e, &[[0.0, 1.0], [0.5, 2.5], [1.0, 1.5]])
                    .unwrap()
                    .solid;
                watertight(&out);
                let per = (vol(&s) - vol(&out)) / te.length / (1.0 - PI / 4.0);
                assert!(per > 1.0 && per < 6.25, "{per}");
            }
        }
    }

    #[test]
    fn a_rim_has_one_radius_at_its_start() {
        let s = extrude_circle([0.0, 0.0], 10.0, 20.0).unwrap();
        let topo = analyze(&s, 0.01);
        let e = (0..topo.edges.len()).find(|&e| full_circle(&topo, e)).unwrap();
        let err = variable_fillet(&s, &topo, e, &[[0.0, 1.0], [1.0, 3.0]]).err().unwrap();
        assert!(err.to_string().contains("same on a rim"), "{err}");
        assert!(variable_fillet(&s, &topo, e, &[[0.0, 2.0], [0.4, 3.0], [1.0, 2.0]]).is_ok());
    }

    #[test]
    fn a_full_round_takes_the_place_of_the_top_of_a_rib() {
        for t in [0.4, 2.0, 6.0, 15.0] {
            let s = cuboid(30.0, t, 20.0);
            let topo = analyze(&s, 0.01);
            let sides = [
                flat(&topo, [0.0, -1.0, 0.0], [0.0; 3]),
                flat(&topo, [0.0, 0.0, 1.0], [0.0, 0.0, 20.0]),
                flat(&topo, [0.0, 1.0, 0.0], [0.0, t, 0.0]),
            ];
            for sides in [sides, [sides[2], sides[1], sides[0]]] {
                let out = full_round(&s, &topo, sides).unwrap();
                assert_eq!(out.solid.face_iter().count(), 6);
                watertight(&out.solid);
                let r = t / 2.0;
                let want = 30.0 * (t * (20.0 - r) + PI * r * r / 2.0);
                close(vol(&out.solid), want, 0.3);
            }
        }
    }

    fn on(topo: &Topology, e: usize, f: impl Fn(P3) -> bool) -> bool {
        topo.edges[e].points.iter().all(|&p| f(p))
    }

    #[test]
    fn one_corner_of_a_box() {
        let s = cuboid(30.0, 20.0, 10.0);
        let topo = analyze(&s, 0.01);
        // The three edges at the origin.
        let p = picks(&topo, |e| {
            let hit = |v: usize| norm(topo.vertices[v]) < 1e-9;
            fillet(3.0).filter(|_| topo.edges[e].vertices.iter().any(|&v| hit(v)))
        });
        let out = blend(&s, &topo, &p).unwrap();
        watertight(&out.solid);
        // Along each edge (1 - π/4) r² up to the ball; at the ball the cube less an eighth of it.
        let r: f64 = 3.0;
        let cut = (1.0 - PI / 4.0) * r * r * (60.0 - 3.0 * r) + r.powi(3) * (1.0 - PI / 6.0);
        close(vol(&out.solid), 6000.0 - cut, 0.3);
    }

    #[test]
    fn mixed_radii_and_setbacks_close() {
        let s = cuboid(30.0, 20.0, 14.0);
        let topo = analyze(&s, 0.01);
        let radius = |e: usize| {
            let EdgeCurve::Line { a, b } = topo.edges[e].curve else {
                unreachable!()
            };
            let d = sub(b, a).map(f64::abs);
            if d[0] > 1.0 {
                1.0
            } else if d[1] > 1.0 {
                2.0
            } else {
                3.0
            }
        };
        let mut p = picks(&topo, |e| fillet(radius(e)));
        let mixed = blend(&s, &topo, &p).unwrap();
        watertight(&mixed.solid);
        let v = vol(&mixed.solid);
        // Between what the edges alone take and the box with the largest radius everywhere.
        let edges = (1.0 - PI / 4.0) * 4.0 * (30.0 + 4.0 * 20.0 + 9.0 * 14.0);
        assert!(
            v < 8400.0 - 0.75 * edges && v > rounded(30.0, 20.0, 14.0, 3.0) - 5.0,
            "{v}"
        );
        // A setback takes the patch further along its edge.
        for k in &mut p {
            k.setback = [5.0; 2];
        }
        let back = blend(&s, &topo, &p).unwrap();
        watertight(&back.solid);
        assert!((vol(&back.solid) - v).abs() > 0.5, "{} vs {v}", vol(&back.solid));
    }

    /// How far a fillet of radius r reaches at height z above (or below) the face it starts on.
    fn width(r: f64, z: f64) -> f64 {
        r - (r * r - (r - z).powi(2)).max(0.0).sqrt()
    }

    /// What the two blends at a corner share, by thin slices.
    fn shared(r1: f64, r2: f64) -> f64 {
        let (n, h) = (20000, r1.min(r2));
        (0..n)
            .map(|i| (i as f64 + 0.5) * h / n as f64)
            .map(|z| width(r1, z) * width(r2, z) * h / n as f64)
            .sum()
    }

    #[test]
    fn different_sizes_meet_at_a_sharp_third_edge() {
        let area = |r: f64| (1.0 - PI / 4.0) * r * r;
        let s = cuboid(30.0, 20.0, 10.0);
        let topo = analyze(&s, 0.01);
        for (r1, r2) in [(5.0, 2.0), (2.0, 5.0), (3.0, 2.9), (8.0, 0.5), (1.0, 6.0)] {
            // The rim of the top: r1 along x, r2 along y.
            let p = picks(&topo, |e| {
                let along_x = on(&topo, e, |p| p[1].abs() < 1e-9 || (p[1] - 20.0).abs() < 1e-9);
                let top = on(&topo, e, |p| (p[2] - 10.0).abs() < 1e-9);
                top.then_some(Treatment::Fillet {
                    radius: if along_x { r1 } else { r2 },
                })
            });
            assert_eq!(p.len(), 4);
            let out = blend(&s, &topo, &p).unwrap();
            watertight(&out.solid);
            let cut = 2.0 * (30.0 * area(r1) + 20.0 * area(r2)) - 4.0 * shared(r1, r2);
            let fine = mass_properties(&[print_mesh(&out.solid, 0.0002)]).volume;
            close(fine, 6000.0 - cut, 0.1);
        }
    }

    #[test]
    fn one_larger_edge_at_a_corner_closes_in_a_fine_mesh() {
        let s = cuboid(30.0, 20.0, 10.0);
        let topo = analyze(&s, 0.01);
        let p = picks(&topo, |e| fillet(if e == 0 { 3.0 } else { 2.0 }));
        watertight_within(&blend(&s, &topo, &p).unwrap().solid, 0.002);
    }

    #[test]
    fn a_corner_that_does_not_fit_names_its_vertex() {
        let s = cuboid(30.0, 20.0, 10.0);
        let topo = analyze(&s, 0.01);
        let err = blend(&s, &topo, &picks(&topo, |_| fillet(12.0)))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("too large") && err.contains('('), "{err}");
    }

    /// An L-shaped block: its inside corner has two outside edges and an inside one.
    #[test]
    fn inside_and_outside_edges_meet() {
        let s = extrude_polygon(
            &[
                [0.0, 0.0],
                [30.0, 0.0],
                [30.0, 10.0],
                [10.0, 10.0],
                [10.0, 25.0],
                [0.0, 25.0],
            ],
            12.0,
        )
        .unwrap();
        let topo = analyze(&s, 0.01);
        let p = picks(&topo, |e| fillet(2.0).filter(|_| !on(&topo, e, |p| p[2] < 1e-6)));
        let out = blend(&s, &topo, &p).unwrap();
        watertight(&out.solid);
        let v0 = 450.0 * 12.0;
        let v = vol(&out.solid);
        assert!(v < v0 - 20.0 && v > v0 - 160.0, "{v} of {v0}");
    }

    /// The floor of a rectangular pocket: every edge inside, material added in ball corners.
    #[test]
    fn the_floor_of_a_pocket() {
        let pocket = extrude(
            &[rect(5.0, 5.0, 25.0, 15.0)],
            10.0,
            &Frame {
                origin: [0.0, 0.0, 4.0],
                ..Frame::TOP
            },
        )
        .unwrap();
        let s = subtract(&cuboid(30.0, 20.0, 10.0), &pocket[0]).unwrap().remove(0);
        let topo = analyze(&s, 0.01);
        let within = |p: P3| p[0] > 4.0 && p[0] < 26.0 && p[1] > 4.0 && p[1] < 16.0;
        let p = picks(&topo, |e| {
            fillet(2.0).filter(|_| on(&topo, e, within) && !on(&topo, e, |p| p[2] > 9.9))
        });
        assert_eq!(p.len(), 8);
        let out = blend(&s, &topo, &p).unwrap();
        watertight(&out.solid);
        let r: f64 = 2.0;
        let k = (1.0 - PI / 4.0) * r * r;
        let add = k * (2.0 * (16.0 + 6.0) + 4.0 * 4.0) + 4.0 * r.powi(3) * (1.0 - PI / 6.0);
        close(vol(&out.solid), 6000.0 - 200.0 * 6.0 + add, 0.1);
    }

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> ProfileRegion {
        let p = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
        ProfileRegion {
            outer: (0..4)
                .map(|i| ProfileSegment::Line {
                    from: p[i],
                    to: p[(i + 1) % 4],
                })
                .collect(),
            holes: Vec::new(),
        }
    }

    /// A plate whose outline is a straight base and one spline over it.
    fn spline_plate() -> Solid {
        let region = ProfileRegion {
            outer: vec![
                ProfileSegment::Line {
                    from: [0.0, 0.0],
                    to: [40.0, 0.0],
                },
                ProfileSegment::Bezier([[40.0, 0.0], [45.0, 25.0], [10.0, 5.0], [0.0, 25.0]]),
                ProfileSegment::Line {
                    from: [0.0, 25.0],
                    to: [0.0, 0.0],
                },
            ],
            holes: Vec::new(),
        };
        extrude(&[region], 10.0, &Frame::TOP).unwrap().remove(0)
    }

    #[test]
    fn a_spline_edge_rounds_and_bevels() {
        let s = spline_plate();
        watertight(&s);
        let topo = analyze(&s, 0.002);
        let v0 = vol(&s);
        let spline = |e: usize| topo.edges[e].curve == EdgeCurve::Other;
        assert_eq!((0..topo.edges.len()).filter(|&e| spline(e)).count(), 2);
        let len = (0..topo.edges.len())
            .find(|&e| spline(e))
            .map(|e| topo.edges[e].length)
            .unwrap();
        for (t, area) in [
            (Treatment::Fillet { radius: 2.0 }, (1.0 - PI / 4.0) * 4.0),
            (Treatment::Chamfer { d1: 1.5, d2: 1.5 }, 0.5 * 2.25),
        ] {
            // The top spline alone, and both.
            for both in [false, true] {
                let p = picks(&topo, |e| {
                    (spline(e) && (both || on(&topo, e, |p| p[2] > 9.9))).then_some(t)
                });
                let out = blend(&s, &topo, &p).unwrap();
                watertight(&out.solid);
                let want = area * len * p.len() as f64;
                close(v0 - vol(&out.solid), want, 0.05 * want);
            }
        }
        // The whole top edge, with its corners.
        let p = picks(&topo, |e| fillet(1.5).filter(|_| on(&topo, e, |p| p[2] > 9.9)));
        watertight(&blend(&s, &topo, &p).unwrap().solid);
        // And every edge of the plate.
        watertight(&blend(&s, &topo, &picks(&topo, |_| fillet(1.5))).unwrap().solid);
    }

    /// A round boss on the side of a rod: their edge is an intersection curve crossed by seams.
    #[test]
    fn where_two_cylinders_meet() {
        let rod = extrude(
            &[ProfileRegion {
                outer: vec![ProfileSegment::Circle {
                    center: [0.0, 0.0],
                    radius: 10.0,
                    ccw: true,
                }],
                holes: Vec::new(),
            }],
            50.0,
            &Frame {
                origin: [-25.0, 0.0, 0.0],
                x: [0.0, 1.0, 0.0],
                y: [0.0, 0.0, 1.0],
            },
        )
        .unwrap()
        .remove(0);
        let boss = extrude_circle([0.0, 0.0], 6.0, 25.0).unwrap();
        let s = union(&rod, &boss).unwrap().unwrap();
        let topo = analyze(&s, 0.002);
        let p = picks(&topo, |e| {
            fillet(1.5).filter(|_| topo.edges[e].curve == EdgeCurve::Other)
        });
        assert!(p.len() >= 2, "{}", p.len());
        let out = blend(&s, &topo, &p).unwrap();
        watertight(&out.solid);
        let added = vol(&out.solid) - vol(&s);
        let len: f64 = p.iter().map(|p| topo.edges[p.edge].length).sum();
        assert!(
            added > 0.1 * 2.25 * len && added < 0.6 * 2.25 * len,
            "{added} over {len}"
        );
    }

    /// A wedge: the blend ends on faces that lean away from its edge.
    #[test]
    fn a_blend_ends_on_leaning_faces() {
        let s = extrude_polygon(&[[0.0, 0.0], [30.0, 0.0], [22.0, 15.0], [5.0, 15.0]], 10.0).unwrap();
        let topo = analyze(&s, 0.01);
        let p = picks(&topo, |e| {
            fillet(2.0).filter(|_| on(&topo, e, |p| p[1] < 1e-6 && p[2] > 9.9))
        });
        assert_eq!(p.len(), 1);
        let out = blend(&s, &topo, &p).unwrap();
        watertight(&out.solid);
        // Checked against the boolean tool.
        let et = crate::edge_ops::edge_tool(&topo, p[0].edge, p[0].treatment, false).unwrap();
        let cut = subtract(&s, &et.tool.solids().unwrap()[0]).unwrap();
        close(vol(&out.solid), vol(&cut[0]), 0.3);
        // The whole top, mitred at corners that are not square.
        let p = picks(&topo, |e| fillet(2.0).filter(|_| on(&topo, e, |p| p[2] > 9.9)));
        watertight(&blend(&s, &topo, &p).unwrap().solid);
        watertight(&blend(&s, &topo, &picks(&topo, |_| fillet(2.0))).unwrap().solid);
    }
}
