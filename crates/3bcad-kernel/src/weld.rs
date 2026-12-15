//! Weldment profiles: the cross-sections of structural members.

use crate::operations::{ProfileRegion, ProfileSegment};
use crate::surface::{knit, Knitted};
use crate::tool::{disc, polygon};
use crate::{operations::wire_at, Plane};
use anyhow::{anyhow, bail, Result};
use truck_modeling::{builder, Matrix4, Shell, Solid, Vector4, Wire};

#[derive(Clone, Copy, Debug)]
pub enum Shape {
    /// Width, height and wall thickness.
    RectTube(f64, f64, f64),
    /// Outside diameter and wall thickness.
    RoundTube(f64, f64),
    /// Width and height of a solid bar.
    Flat(f64, f64),
    /// Leg length and thickness of an equal angle.
    Angle(f64, f64),
}

/// The profile library, sizes in mm.
pub const PROFILES: &[(&str, Shape)] = &[
    ("Square tube 20x20x2", Shape::RectTube(20.0, 20.0, 2.0)),
    ("Square tube 25x25x2", Shape::RectTube(25.0, 25.0, 2.0)),
    ("Square tube 30x30x2", Shape::RectTube(30.0, 30.0, 2.0)),
    ("Square tube 40x40x3", Shape::RectTube(40.0, 40.0, 3.0)),
    ("Square tube 50x50x3", Shape::RectTube(50.0, 50.0, 3.0)),
    ("Rectangular tube 40x20x2", Shape::RectTube(40.0, 20.0, 2.0)),
    ("Rectangular tube 60x40x3", Shape::RectTube(60.0, 40.0, 3.0)),
    ("Round tube 21.3x2", Shape::RoundTube(21.3, 2.0)),
    ("Round tube 33.7x2.6", Shape::RoundTube(33.7, 2.6)),
    ("Round tube 48.3x3.2", Shape::RoundTube(48.3, 3.2)),
    ("Flat bar 30x5", Shape::Flat(30.0, 5.0)),
    ("Angle 30x30x3", Shape::Angle(30.0, 3.0)),
    ("Angle 40x40x4", Shape::Angle(40.0, 4.0)),
];

pub fn profile(name: &str) -> Option<Shape> {
    PROFILES.iter().find(|p| p.0 == name).map(|p| p.1)
}

impl Shape {
    /// Width in the frame's plane: it sets how far a mitred corner reaches.
    pub fn width(self) -> f64 {
        match self {
            Shape::RectTube(w, ..) | Shape::Flat(w, _) | Shape::Angle(w, _) => w,
            Shape::RoundTube(d, _) => d,
        }
    }

    /// The cross-section, centred on the member's line: `x` in the frame's plane, `y` square to it.
    pub fn region(self) -> Result<ProfileRegion> {
        let rect = |w: f64, h: f64| {
            let (x, y) = (w / 2.0, h / 2.0);
            polygon(&[[-x, -y], [x, -y], [x, y], [-x, y]])
        };
        Ok(match self {
            Shape::Flat(w, h) => rect(w, h)?,
            Shape::RectTube(w, h, t) => {
                let mut r = rect(w, h)?;
                // A hole runs the other way round.
                let (x, y) = (w / 2.0 - t, h / 2.0 - t);
                let c = [[-x, -y], [-x, y], [x, y], [x, -y]];
                r.holes.push(
                    (0..4)
                        .map(|i| ProfileSegment::Line {
                            from: c[i],
                            to: c[(i + 1) % 4],
                        })
                        .collect(),
                );
                r
            }
            Shape::RoundTube(d, t) => {
                let mut r = disc([0.0, 0.0], d / 2.0);
                let mut hole = disc([0.0, 0.0], d / 2.0 - t).outer;
                for s in &mut hole {
                    if let ProfileSegment::Circle { ccw, .. } = s {
                        *ccw = !*ccw;
                    }
                }
                r.holes.push(hole);
                r
            }
            Shape::Angle(a, t) => {
                let (lo, hi) = (-a / 2.0, a / 2.0);
                polygon(&[
                    [lo, lo],
                    [hi, lo],
                    [hi, lo + t],
                    [lo + t, lo + t],
                    [lo + t, hi],
                    [lo, hi],
                ])?
            }
        })
    }
}

/// One member along `at`'s normal from `z = 0` to `length`, its ends slanted: `slant[k]` is how far
/// end `k` moves along the member per unit of `x` across it (0 is square).
pub fn member(region: &ProfileRegion, at: &Plane, length: f64, slant: [f64; 2]) -> Result<Solid> {
    let m = at.matrix();
    let to_world = Matrix4::from_cols(m[0].into(), m[1].into(), m[2].into(), m[3].into());
    let end = |z: f64, slant: f64| -> Result<Vec<Wire>> {
        let shear = Matrix4::from_cols(
            Vector4::new(1.0, 0.0, slant, 0.0),
            Vector4::new(0.0, 1.0, 0.0, 0.0),
            Vector4::new(0.0, 0.0, 1.0, 0.0),
            Vector4::new(0.0, 0.0, z, 1.0),
        );
        std::iter::once(&region.outer)
            .chain(&region.holes)
            .map(|lp| Ok(builder::transformed(&wire_at(lp, 0.0)?, to_world * shear)))
            .collect()
    };
    let (from, to) = (end(0.0, slant[0])?, end(length, slant[1])?);
    let mut shells = Vec::new();
    for (a, b) in from.iter().zip(&to) {
        shells.push(builder::try_wire_homotopy(a, b).map_err(|e| anyhow!("cannot build the member: {e:?}"))?);
    }
    for cap in [&from, &to] {
        let face = builder::try_attach_plane(cap).map_err(|e| anyhow!("cannot cap the member: {e:?}"))?;
        shells.push(Shell::from(vec![face]));
    }
    match knit(&shells.iter().collect::<Vec<_>>())? {
        Knitted::Solid(s) => Ok(s),
        Knitted::Surface(_) => bail!("the member did not close; try a shorter or less sharp frame"),
    }
}
