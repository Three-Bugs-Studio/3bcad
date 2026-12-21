//! Macros for 3BCAD, written in [Rhai](https://rhai.rs).
//!
//! A script builds parts through the same feature history the app uses, so a saved part opens in
//! the app with its feature tree. The API is the functions registered in [`engine`]:
//!
//! ```text
//! let p = new_part("block");
//! let s = p.sketch_rect("top", 40.0, 20.0);   // plane "top", "front" or "right"
//! p.extrude(s, 10.0);
//! let hole = p.sketch_circle("top", 20.0, 10.0, 4.0);
//! p.cut(hole, 10.0);
//! print(p.volume());
//! p.export_stl("block.stl");
//! p.save("block.3bcad");
//! ```

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use anyhow::{anyhow, Result};
use rhai::{Engine, EvalAltResult};
use threebcad_core::{Extrude, FeatureId, FeatureKind, PartDocument};
use threebcad_kernel::mesher::print_mesh;
use threebcad_kernel::Plane;
use threebcad_sketch::Sketch;

type Fail<T> = Result<T, Box<EvalAltResult>>;

fn fail<T>(e: impl std::fmt::Display) -> Fail<T> {
    Err(e.to_string().into())
}

/// A part being built by a script.
#[derive(Clone)]
pub struct Part {
    doc: Rc<RefCell<PartDocument>>,
    /// Features made so far: scripts name them by position.
    features: Rc<RefCell<Vec<FeatureId>>>,
}

fn plane(name: &str) -> Fail<Plane> {
    match name {
        "top" => Ok(Plane::TOP),
        "front" => Ok(Plane::FRONT),
        "right" => Ok(Plane::RIGHT),
        _ => fail(format!("unknown plane {name:?}: use top, front or right")),
    }
}

impl Part {
    fn new(name: &str) -> Self {
        Self {
            doc: Rc::new(RefCell::new(PartDocument::new(name))),
            features: Rc::default(),
        }
    }

    fn add(&self, kind: FeatureKind) -> Fail<i64> {
        let mut doc = self.doc.borrow_mut();
        let id = doc.edit(|h| h.add(kind)).map_err(|e| e.to_string())?;
        if let Some(e) = doc.errors().get(&id) {
            return fail(e);
        }
        let mut list = self.features.borrow_mut();
        list.push(id);
        Ok(list.len() as i64 - 1)
    }

    fn feature(&self, n: i64) -> Fail<FeatureId> {
        usize::try_from(n)
            .ok()
            .and_then(|n| self.features.borrow().get(n).copied())
            .ok_or_else(|| format!("no feature {n}").into())
    }

    fn sketch(&mut self, plane_name: &str, sketch: Sketch) -> Fail<i64> {
        self.add(FeatureKind::Sketch {
            sketch,
            plane: plane(plane_name)?,
            on: None,
        })
    }

    fn sketch_rect(&mut self, plane_name: &str, w: f64, h: f64) -> Fail<i64> {
        self.sketch(plane_name, Sketch::rectangle(w, h))
    }

    fn sketch_circle(&mut self, plane_name: &str, x: f64, y: f64, r: f64) -> Fail<i64> {
        self.sketch(plane_name, Sketch::circle([x, y], r))
    }

    fn extrude(&mut self, sketch: i64, depth: f64) -> Fail<i64> {
        self.add(FeatureKind::Extrude(Extrude::boss(self.feature(sketch)?, depth)))
    }

    fn cut(&mut self, sketch: i64, depth: f64) -> Fail<i64> {
        let mut cut = Extrude::cut(self.feature(sketch)?, depth);
        cut.reverse = true;
        self.add(FeatureKind::Extrude(cut))
    }

    fn volume(&mut self) -> f64 {
        let doc = self.doc.borrow();
        let meshes: Vec<_> = doc.bodies().iter().map(|b| print_mesh(&b.solid, 0.01)).collect();
        threebcad_kernel::mass::mass_properties(&meshes).volume
    }

    fn bodies(&mut self) -> i64 {
        self.doc.borrow().bodies().len() as i64
    }

    pub fn document(&self) -> std::cell::Ref<'_, PartDocument> {
        self.doc.borrow()
    }

    fn save(&mut self, path: &str) -> Fail<()> {
        self.doc
            .borrow_mut()
            .save(Path::new(path))
            .map_err(|e| e.to_string().into())
    }

    /// A path-traced picture of the part on the default sky.
    fn render_png(&mut self, path: &str, width: i64, height: i64, samples: i64) -> Fail<()> {
        use threebcad_render::pathtrace::{write_png, Camera, Environment, Material, Scene, Settings};
        let doc = self.doc.borrow();
        let tris: Vec<[[f64; 3]; 3]> = doc
            .bodies()
            .iter()
            .flat_map(|b| {
                let m = print_mesh(&b.solid, 0.05);
                m.triangles.iter().map(|t| t.map(|i| m.vertices[i])).collect::<Vec<_>>()
            })
            .collect();
        if tris.is_empty() {
            return fail("nothing to render: the part has no bodies");
        }
        let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
        for p in tris.iter().flatten() {
            for i in 0..3 {
                lo[i] = lo[i].min(p[i]);
                hi[i] = hi[i].max(p[i]);
            }
        }
        let c: [f64; 3] = std::array::from_fn(|i| (lo[i] + hi[i]) / 2.0);
        let r = (0..3).map(|i| (hi[i] - lo[i]) / 2.0).map(|h| h * h).sum::<f64>().sqrt();
        let dist = r / 17.5f64.to_radians().sin() * 1.1;
        let eye = [c[0] + dist * 0.5, c[1] - dist * 0.7, c[2] + dist * 0.5];
        let ground = [[-1e5, -1e5, lo[2]], [1e5, -1e5, lo[2]], [1e5, 1e5, lo[2]]];
        let ground2 = [[-1e5, -1e5, lo[2]], [1e5, 1e5, lo[2]], [-1e5, 1e5, lo[2]]];
        let mut all = tris.clone();
        all.extend([ground, ground2]);
        let mut which = vec![0; tris.len()];
        which.extend([1, 1]);
        let scene = Scene::new(
            &all,
            &which,
            vec![
                Material {
                    albedo: [0.8, 0.82, 0.85],
                    metallic: 0.3,
                    roughness: 0.3,
                },
                Material::matte([0.6; 3]),
            ],
            Environment::Sky,
        );
        let s = Settings {
            width: width.clamp(1, 8192) as usize,
            height: height.clamp(1, 8192) as usize,
            samples: samples.clamp(1, 10_000) as usize,
            bounces: 5,
        };
        let img = scene.render(
            &Camera {
                eye,
                target: c,
                fov: 35.0,
            },
            &s,
        );
        write_png(Path::new(path), &img, s.width, s.height).map_err(|e| e.to_string().into())
    }

    fn export_stl(&mut self, path: &str) -> Fail<()> {
        let doc = self.doc.borrow();
        let meshes: Vec<_> = doc.bodies().iter().map(|b| print_mesh(&b.solid, 0.01)).collect();
        let objects: Vec<_> = meshes.iter().map(|m| ("part", m)).collect();
        threebcad_io::write_stl(Path::new(path), &objects).map_err(|e| e.to_string().into())
    }
}

/// A Rhai engine with the 3BCAD API; every part a script makes is pushed on `parts`.
pub fn engine(parts: Rc<RefCell<Vec<Part>>>) -> Engine {
    let mut e = Engine::new();
    e.register_type_with_name::<Part>("Part")
        .register_fn("new_part", move |name: &str| {
            let p = Part::new(name);
            parts.borrow_mut().push(p.clone());
            p
        })
        .register_fn("sketch_rect", Part::sketch_rect)
        .register_fn("sketch_circle", Part::sketch_circle)
        .register_fn("extrude", Part::extrude)
        .register_fn("cut", Part::cut)
        .register_fn("volume", Part::volume)
        .register_fn("bodies", Part::bodies)
        .register_fn("save", Part::save)
        .register_fn("export_stl", Part::export_stl)
        .register_fn("render_png", Part::render_png);
    e
}

/// Runs a script and returns the parts it made.
pub fn run(script: &str) -> Result<Vec<Part>> {
    let parts = Rc::new(RefCell::new(Vec::new()));
    engine(parts.clone())
        .run(script)
        .map_err(|e| anyhow!("script failed: {e}"))?;
    let out = parts.borrow().clone();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(script: &str) -> f64 {
        run(script).unwrap().remove(0).volume()
    }

    #[test]
    fn a_block_with_a_hole() {
        let v = volume(include_str!("../../../macros/block_with_hole.rhai"));
        let want = 40.0 * 20.0 * 10.0 - std::f64::consts::PI * 16.0 * 10.0;
        assert!((v - want).abs() < want * 2e-3, "{v} vs {want}");
    }

    #[test]
    fn a_washer_stack() {
        let v = volume(include_str!("../../../macros/washers.rhai"));
        // Five washers, 12 mm across with a 6 mm hole, 1 mm thick.
        let want = 5.0 * std::f64::consts::PI * (36.0 - 9.0);
        assert!((v - want).abs() < want * 2e-3, "{v} vs {want}");
    }

    #[test]
    fn a_macro_renders_a_picture_that_is_not_empty() {
        let png = std::env::temp_dir().join("3bcad-macro-render.png");
        let script = format!(
            "let p = new_part(\"b\"); let s = p.sketch_rect(\"top\", 10.0, 10.0); p.extrude(s, 5.0); p.render_png({:?}, 48, 32, 8);",
            png.to_string_lossy()
        );
        run(&script).unwrap();
        let img = image_dims(&png);
        assert_eq!(img, (48, 32));
        let _ = std::fs::remove_file(png);
    }

    fn image_dims(path: &std::path::Path) -> (u32, u32) {
        // PNG header: width and height are the first two numbers after the signature and "IHDR".
        let b = std::fs::read(path).unwrap();
        assert_eq!(&b[1..4], b"PNG");
        let n = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        (n(16), n(20))
    }

    #[test]
    fn mistakes_are_reported_not_panicked() {
        let e = run(r#"let p = new_part("x"); p.sketch_rect("middle", 1.0, 1.0);"#)
            .err()
            .unwrap();
        assert!(e.to_string().contains("unknown plane"), "{e}");
        let e = run(r#"let p = new_part("x"); p.extrude(7, 1.0);"#).err().unwrap();
        assert!(e.to_string().contains("no feature"), "{e}");
    }
}
