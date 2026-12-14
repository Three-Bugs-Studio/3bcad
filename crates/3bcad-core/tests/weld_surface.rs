//! Weldments and surfaces, checked against hand calculations.

use std::f64::consts::{PI, TAU};

use threebcad_core::*;
use threebcad_kernel::mass::mass_properties;
use threebcad_kernel::mesher::print_mesh;
use threebcad_kernel::Plane;
use threebcad_sketch::Sketch;

fn polygon(points: &[[f64; 2]]) -> Sketch {
    let mut s = Sketch::default();
    let ids: Vec<_> = points.iter().map(|p| s.add_point(p[0], p[1])).collect();
    for i in 0..ids.len() {
        s.add_line(ids[i], ids[(i + 1) % ids.len()]);
    }
    s
}
fn add(doc: &mut PartDocument, kind: FeatureKind) -> FeatureId {
    doc.edit(|h| h.add(kind).unwrap())
}
fn sketch(doc: &mut PartDocument, s: Sketch, plane: Plane) -> FeatureId {
    add(
        doc,
        FeatureKind::Sketch {
            sketch: s,
            plane,
            on: None,
        },
    )
}

/// No errors, this many bodies, this total volume, every mesh watertight.
fn check(doc: &PartDocument, bodies: usize, volume: f64) {
    assert!(doc.errors().is_empty(), "{:?}", doc.errors());
    assert_eq!(doc.bodies().len(), bodies);
    let meshes: Vec<_> = doc.bodies().iter().map(|b| print_mesh(&b.solid, 0.005)).collect();
    let v = mass_properties(&meshes).volume;
    assert!((v - volume).abs() < volume * 3e-3, "{v} vs {volume}");
    for mesh in &meshes {
        let mut edges = std::collections::HashMap::new();
        for t in &mesh.triangles {
            for k in 0..3 {
                *edges.entry((t[k], t[(k + 1) % 3])).or_insert(0) += 1;
            }
        }
        for (&(a, b), &n) in &edges {
            assert!(n == 1 && edges.get(&(b, a)) == Some(&1), "not watertight at {a}-{b}");
        }
    }
}

fn frame(profile: &str) -> PartDocument {
    let mut doc = PartDocument::new("frame");
    let sk = sketch(
        &mut doc,
        polygon(&[[0.0, 0.0], [200.0, 0.0], [200.0, 100.0], [0.0, 100.0]]),
        Plane::TOP,
    );
    add(
        &mut doc,
        FeatureKind::Weldment {
            sketch: sk,
            profile: profile.into(),
        },
    );
    doc
}

#[test]
fn a_mitred_frame() {
    // Mitres keep the volume at section area times centreline length.
    let doc = frame("Square tube 20x20x2");
    check(&doc, 4, (400.0 - 256.0) * 600.0);
    let csv = doc.cut_list_csv().unwrap();
    assert!(csv.contains("2,Square tube 20x20x2,220.0,45.0,45.0"), "{csv}");
    assert!(csv.contains("2,Square tube 20x20x2,120.0,45.0,45.0"), "{csv}");
    let top = doc.bodies().iter().map(|b| print_mesh(&b.solid, 0.01));
    let xs: Vec<f64> = top.flat_map(|m| m.vertices).map(|v| v[0]).collect();
    assert!((xs.iter().copied().fold(f64::MAX, f64::min) + 10.0).abs() < 1e-6);
    assert!((xs.iter().copied().fold(f64::MIN, f64::max) - 210.0).abs() < 1e-6);
}

#[test]
fn a_round_tube_frame() {
    let (r, i): (f64, f64) = (21.3 / 2.0, 21.3 / 2.0 - 2.0);
    check(&frame("Round tube 21.3x2"), 4, PI * (r * r - i * i) * 600.0);
}

fn line(a: [f64; 2], b: [f64; 2]) -> Sketch {
    let mut s = Sketch::default();
    let (a, b) = (s.add_point(a[0], a[1]), s.add_point(b[0], b[1]));
    s.add_line(a, b);
    s
}

#[test]
fn surfaces_knit_into_a_solid() {
    // A 20 × 10 outline swept up 5, capped top and bottom.
    let mut doc = PartDocument::new("knit");
    let outline = || polygon(&[[0.0, 0.0], [20.0, 0.0], [20.0, 10.0], [0.0, 10.0]]);
    let bottom = sketch(&mut doc, outline(), Plane::TOP);
    let mut up = Plane::TOP;
    up.origin = [0.0, 0.0, 5.0];
    let top = sketch(&mut doc, outline(), up);
    let surfaces = vec![
        add(
            &mut doc,
            FeatureKind::SurfaceExtrude {
                sketch: bottom,
                depth: 5.0,
            },
        ),
        add(&mut doc, FeatureKind::PlanarSurface { sketch: bottom }),
        add(&mut doc, FeatureKind::PlanarSurface { sketch: top }),
    ];
    assert!(doc.errors().is_empty(), "{:?}", doc.errors());
    assert_eq!((doc.built().surfaces.len(), doc.bodies().len()), (3, 0));
    add(&mut doc, FeatureKind::Knit { surfaces });
    check(&doc, 1, 1000.0);
    assert!(doc.built().surfaces.is_empty());
}

#[test]
fn an_extruded_surface_thickens() {
    let mut doc = PartDocument::new("thicken");
    let sk = sketch(&mut doc, line([0.0, 0.0], [30.0, 0.0]), Plane::TOP);
    let s = add(&mut doc, FeatureKind::SurfaceExtrude { sketch: sk, depth: 8.0 });
    add(
        &mut doc,
        FeatureKind::Thicken {
            surface: s,
            thickness: 2.0,
            reverse: false,
        },
    );
    check(&doc, 1, 30.0 * 8.0 * 2.0);
}

#[test]
fn a_revolved_surface_thickens() {
    let mut doc = PartDocument::new("revolve");
    // A vertical line at x = 10, turned about the y axis: a cylinder of radius 10.
    let mut s = line([10.0, 0.0], [10.0, 20.0]);
    let (a, b) = (s.add_point(0.0, 0.0), s.add_point(0.0, 1.0));
    let axis = s.add_line(a, b);
    s.set_construction(axis, true);
    let sk = sketch(&mut doc, s, Plane::TOP);
    let surface = add(&mut doc, FeatureKind::SurfaceRevolve { sketch: sk, angle: TAU });
    assert!(doc.errors().is_empty(), "{:?}", doc.errors());
    let area: f64 = {
        let m = &doc.built().surfaces[0].2;
        m.triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| m.vertices[i]);
                let (u, v) = (
                    threebcad_kernel::topology::sub(b, a),
                    threebcad_kernel::topology::sub(c, a),
                );
                threebcad_kernel::topology::norm(threebcad_kernel::topology::cross(u, v)) / 2.0
            })
            .sum()
    };
    assert!((area - TAU * 10.0 * 20.0).abs() < 5.0, "{area}");
    add(
        &mut doc,
        FeatureKind::Thicken {
            surface,
            thickness: 2.0,
            reverse: false,
        },
    );
    assert!(doc.errors().is_empty(), "{:?}", doc.errors());
    let outer = doc.bodies()[0].topo.edges.len();
    assert!(outer > 0);
}

#[test]
fn a_lofted_surface_spans_two_sketches() {
    let mut doc = PartDocument::new("loft");
    let a = sketch(&mut doc, line([0.0, 0.0], [10.0, 0.0]), Plane::TOP);
    let mut up = Plane::TOP;
    up.origin = [0.0, 0.0, 6.0];
    let b = sketch(&mut doc, line([0.0, 0.0], [10.0, 0.0]), up);
    add(&mut doc, FeatureKind::SurfaceLoft { from: a, to: b });
    assert!(doc.errors().is_empty(), "{:?}", doc.errors());
    let z = doc.built().surfaces[0]
        .2
        .vertices
        .iter()
        .map(|v| v[2])
        .fold(0.0, f64::max);
    assert!((z - 6.0).abs() < 1e-6);
}
