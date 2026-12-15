//! Weldment members and surface features.

use super::*;
use threebcad_kernel::surface::{self, Knitted};
use threebcad_kernel::{weld, Shell};

/// The first construction line of a sketch: a point and a direction.
fn centerline(sketch: &Sketch) -> Result<([f64; 2], [f64; 2])> {
    sketch
        .entity_ids()
        .find_map(|e| {
            let e = sketch.entity(e);
            match e.geom {
                Geometry::Line { a, b } if e.construction => {
                    let (a, b) = (sketch.point(a), sketch.point(b));
                    Some((a, [b[0] - a[0], b[1] - a[1]]))
                }
                _ => None,
            }
        })
        .ok_or_else(|| anyhow!("Draw a centerline in the sketch to revolve around"))
}

fn chains(sketch: &Sketch) -> Result<Vec<Vec<ProfileSegment>>> {
    let chains = chains_of(sketch);
    ensure!(!chains.is_empty(), "the sketch is empty");
    Ok(chains)
}

impl Eval {
    pub(super) fn weldment(&mut self, h: &History, sketch: FeatureId, profile: &str) -> Result<()> {
        let shape = weld::profile(profile).ok_or_else(|| anyhow!("unknown profile {profile}"))?;
        let region = shape.region()?;
        let (sk, plane) = self.sketch(h, sketch)?;
        let mut lines = Vec::new();
        for e in sk.entity_ids() {
            let e = sk.entity(e);
            if e.construction {
                continue;
            }
            let Geometry::Line { a, b } = e.geom else {
                bail!("a weldment sketch holds straight lines only");
            };
            lines.push([sk.point(a), sk.point(b)]);
        }
        ensure!(!lines.is_empty(), "draw the frame as lines");
        let same = |p: [f64; 2], q: [f64; 2]| (p[0] - q[0]).hypot(p[1] - q[1]) < 1e-6;
        let dir = |from: [f64; 2], to: [f64; 2]| -> Result<[f64; 2]> {
            let l = (to[0] - from[0]).hypot(to[1] - from[1]);
            ensure!(l > 1e-6, "a frame line has no length");
            Ok([(to[0] - from[0]) / l, (to[1] - from[1]) / l])
        };
        let n = plane.normal();
        let world = |v: [f64; 2]| sub(plane.to_world(v), plane.origin);
        let half = shape.width() / 2.0;
        for (i, line) in lines.iter().enumerate() {
            let length = (line[1][0] - line[0][0]).hypot(line[1][1] - line[0][1]);
            // Mitres: at each end where exactly one other line starts, the bisector cuts both.
            let mut ends = [None; 2];
            let mut extra = [0.0; 2];
            for k in 0..2 {
                let p = line[k];
                let u = dir(p, line[1 - k])?;
                let others: Vec<[f64; 2]> = lines
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i)
                    .filter_map(|(_, l)| {
                        if same(l[0], p) {
                            Some(l[1])
                        } else if same(l[1], p) {
                            Some(l[0])
                        } else {
                            None
                        }
                    })
                    .collect();
                // shortcut: three or more members at a point, and tees, are left square.
                let [other] = others[..] else { continue };
                let v = dir(p, other)?;
                let between = (u[0] * v[0] + u[1] * v[1]).clamp(-1.0, 1.0).acos();
                ensure!(
                    between > 10f64.to_radians(),
                    "the frame lines meet too sharply to mitre"
                );
                extra[k] = half / (between / 2.0).tan();
                let m = [u[0] - v[0], u[1] - v[1]];
                let l = m[0].hypot(m[1]);
                if l > 1e-6 {
                    ends[k] = Some((p, [m[0] / l, m[1] / l], (PI - between) / 2.0));
                }
            }
            let d = dir(line[0], line[1])?;
            let d3 = world(d);
            let x = cross(n, d3);
            let at = Plane {
                origin: plane.to_world(line[0]),
                x,
                y: n,
            };
            // Each mitred end lies in the bisector plane.
            let slant = ends.map(|e| {
                e.map_or(0.0, |(_, m, _)| {
                    let m = world(m);
                    -dot(m, x) / dot(m, d3)
                })
            });
            let solid = weld::member(&region, &at, length, slant)?;
            let square = Tool::Prism {
                regions: vec![region.clone()],
                plane: at,
                z0: 0.0,
                z1: length,
                draft: None,
            };
            let (_, topo, tags) = self
                .tool_bodies(&square, i as u32)?
                .pop()
                .ok_or_else(|| anyhow!("no member"))?;
            let step = Step {
                feature: self.id,
                instance: i as u32,
                op: OpKind::Direct,
                tool: square,
            };
            let body = self.make_body(solid, &[(&topo, &tags)], vec![step]);
            self.s.bodies.push(body);
            let angle = |e: Option<([f64; 2], [f64; 2], f64)>| e.map_or(0.0, |e| e.2.to_degrees());
            let long = length + ends[0].map_or(0.0, |_| extra[0]) + ends[1].map_or(0.0, |_| extra[1]);
            self.s
                .members
                .push((self.id, profile.to_string(), long, [angle(ends[0]), angle(ends[1])]));
        }
        Ok(())
    }

    fn add_surface(&mut self, shell: Shell) {
        let mesh = Arc::new(surface::mesh(&shell));
        self.s.surfaces.push((self.id, Arc::new(shell), mesh));
    }

    pub(super) fn surface_extrude(&mut self, h: &History, sketch: FeatureId, depth: f64) -> Result<()> {
        let (sk, plane) = self.sketch(h, sketch)?;
        let shell = surface::extruded(&chains(sk)?, &plane, depth)?;
        self.add_surface(shell);
        Ok(())
    }

    pub(super) fn surface_revolve(&mut self, h: &History, sketch: FeatureId, angle: f64) -> Result<()> {
        let (sk, plane) = self.sketch(h, sketch)?;
        let (o, d) = centerline(sk)?;
        let shell = surface::revolved(&chains(sk)?, &plane, o, d, angle)?;
        self.add_surface(shell);
        Ok(())
    }

    pub(super) fn surface_loft(&mut self, h: &History, from: FeatureId, to: FeatureId) -> Result<()> {
        let (a, pa) = self.sketch(h, from)?;
        let (b, pb) = self.sketch(h, to)?;
        let (a, b) = (chains(a)?, chains(b)?);
        ensure!(
            a.len() == 1 && b.len() == 1,
            "each sketch must hold one connected curve"
        );
        let shell = surface::lofted(&a[0], &pa, &b[0], &pb)?;
        self.add_surface(shell);
        Ok(())
    }

    pub(super) fn planar_surface(&mut self, h: &History, sketch: FeatureId) -> Result<()> {
        let (sk, plane) = self.sketch(h, sketch)?;
        let regions = regions_of(sk)?;
        ensure!(!regions.is_empty(), "Sketch has no closed profile");
        let shell = surface::planar(&regions, &plane)?;
        self.add_surface(shell);
        Ok(())
    }

    pub(super) fn knit(&mut self, ids: &[FeatureId]) -> Result<()> {
        let shells = ids
            .iter()
            .map(|id| {
                let found = self.s.surfaces.iter().find(|s| s.0 == *id);
                found
                    .map(|s| s.1.clone())
                    .ok_or_else(|| anyhow!("a surface to knit is missing"))
            })
            .collect::<Result<Vec<_>>>()?;
        let knitted = surface::knit(&shells.iter().map(|s| &**s).collect::<Vec<_>>())?;
        self.s.surfaces.retain(|s| !ids.contains(&s.0));
        match knitted {
            Knitted::Surface(shell) => self.add_surface(shell),
            Knitted::Solid(solid) => {
                let body = self.make_body(solid, &[], Vec::new());
                self.s.bodies.push(body);
            }
        }
        Ok(())
    }

    pub(super) fn thicken(&mut self, h: &History, id: FeatureId, t: f64, reverse: bool) -> Result<()> {
        ensure!(t > 1e-3, "the surface needs a thickness");
        ensure!(
            self.s.surfaces.iter().any(|s| s.0 == id),
            "the surface to thicken is missing"
        );
        let (inner, outer) = if reverse { (t, 0.0) } else { (0.0, t) };
        // The solid is made from the surface's own sketch: the profile thickened, then swept.
        let thickened = |sk: &Sketch| -> Result<Vec<ProfileRegion>> {
            chains(sk)?
                .iter()
                .map(|c| offset::thicken_chain(c, inner, outer))
                .collect()
        };
        let tool = match h.get(id).map(|f| &f.kind) {
            Some(FeatureKind::SurfaceExtrude { sketch, depth }) => {
                let (sk, plane) = self.sketch(h, *sketch)?;
                Tool::Prism {
                    regions: thickened(sk)?,
                    plane,
                    z0: depth.min(0.0),
                    z1: depth.max(0.0),
                    draft: None,
                }
            }
            Some(FeatureKind::SurfaceRevolve { sketch, angle }) => {
                let (sk, plane) = self.sketch(h, *sketch)?;
                Tool::Revolution {
                    regions: thickened(sk)?,
                    plane,
                    axis: centerline(sk)?,
                    a0: 0.0,
                    a1: *angle,
                }
            }
            Some(FeatureKind::PlanarSurface { sketch }) => {
                let (sk, plane) = self.sketch(h, *sketch)?;
                Tool::Prism {
                    regions: regions_of(sk)?,
                    plane,
                    z0: if reverse { -t } else { 0.0 },
                    z1: if reverse { 0.0 } else { t },
                    draft: None,
                }
            }
            _ => bail!("Thicken works on extruded, revolved and planar surfaces"),
        };
        self.apply(
            Step {
                feature: self.id,
                instance: 0,
                op: OpKind::Add,
                tool,
            },
            true,
        )?;
        self.s.surfaces.retain(|s| s.0 != id);
        Ok(())
    }
}
