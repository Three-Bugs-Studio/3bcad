//! Sheet metal: base flange, tab, edge flange, sketched bend and the flat pattern, checked against
//! hand calculations.

use std::f64::consts::{FRAC_PI_2, PI};

use threebcad_core::*;
use threebcad_kernel::mass::mass_properties;
use threebcad_kernel::mesher::print_mesh;
use threebcad_kernel::sheet::bend_allowance;
use threebcad_kernel::topology::EdgeCurve;
use threebcad_kernel::Plane;
use threebcad_sketch::Sketch;

const T: f64 = 2.0;
const R: f64 = 3.0;
const K: f64 = 0.44;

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

/// A 40 × 30 plate on the Top plane.
fn plate() -> PartDocument {
    let mut doc = PartDocument::new("sheet");
    let sk = sketch(
        &mut doc,
        polygon(&[[0.0, 0.0], [40.0, 0.0], [40.0, 30.0], [0.0, 30.0]]),
        Plane::TOP,
    );
    add(
        &mut doc,
        FeatureKind::SheetBase {
            sketch: sk,
            thickness: T,
            radius: R,
            k_factor: K,
            reverse: false,
        },
    );
    doc
}

/// The straight edge of the first body whose midpoint is at `mid`.
fn edge_at(doc: &PartDocument, mid: [f64; 3]) -> EdgeRef {
    let e = doc.bodies()[0]
        .topo
        .edges
        .iter()
        .position(|e| matches!(e.curve, EdgeCurve::Line { .. }) && (0..3).all(|i| (e.mid[i] - mid[i]).abs() < 1e-6))
        .expect("edge");
    doc.edge_ref(0, e).unwrap()
}

/// Errors none, one body, this volume, and a watertight mesh.
fn check(doc: &PartDocument, volume: f64) {
    assert!(doc.errors().is_empty(), "{:?}", doc.errors());
    assert_eq!(doc.bodies().len(), 1);
    let mesh = print_mesh(&doc.bodies()[0].solid, 0.005);
    let v = mass_properties(std::slice::from_ref(&mesh)).volume;
    assert!((v - volume).abs() < volume * 2e-3, "{v} vs {volume}");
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

/// Width and height of the flat pattern's cut lines, smallest first.
fn flat_size(doc: &PartDocument) -> [f64; 2] {
    let flat = doc.flat_pattern().unwrap();
    let pts: Vec<[f64; 2]> = flat.cuts.iter().flatten().copied().collect();
    let size = |i: usize| {
        pts.iter().map(|p| p[i]).fold(f64::MIN, f64::max) - pts.iter().map(|p| p[i]).fold(f64::MAX, f64::min)
    };
    let mut out = [size(0), size(1)];
    out.sort_by(f64::total_cmp);
    out
}

fn assert_size(doc: &PartDocument, mut want: [f64; 2]) {
    want.sort_by(f64::total_cmp);
    let got = flat_size(doc);
    assert!(
        (got[0] - want[0]).abs() < 1e-3 && (got[1] - want[1]).abs() < 1e-3,
        "{got:?} vs {want:?}"
    );
}

/// Volume of a flange `width` wide turning `angle` with a wall `len` long.
fn flange(width: f64, angle: f64, len: f64) -> f64 {
    width * (angle / 2.0 * ((R + T).powi(2) - R * R) + len * T)
}

#[test]
fn base_flange_and_edge_flanges() {
    let mut doc = plate();
    check(&doc, 40.0 * 30.0 * T);
    let edge = edge_at(&doc, [40.0, 15.0, T]);
    add(
        &mut doc,
        FeatureKind::EdgeFlange {
            edge,
            angle: FRAC_PI_2,
            length: 10.0,
        },
    );
    check(&doc, 2400.0 + flange(30.0, FRAC_PI_2, 10.0));
    // A second flange, downwards from the bottom face's edge at the other end.
    let edge = edge_at(&doc, [0.0, 15.0, 0.0]);
    add(
        &mut doc,
        FeatureKind::EdgeFlange {
            edge,
            angle: PI / 3.0,
            length: 8.0,
        },
    );
    check(
        &doc,
        2400.0 + flange(30.0, FRAC_PI_2, 10.0) + flange(30.0, PI / 3.0, 8.0),
    );
    let flat = 40.0 + bend_allowance(R, T, K, FRAC_PI_2) + 10.0 + bend_allowance(R, T, K, PI / 3.0) + 8.0;
    assert_size(&doc, [flat, 30.0]);
    assert_eq!(doc.flat_pattern().unwrap().bends.len(), 2);
}

#[test]
fn a_tab_shares_an_edge() {
    let mut doc = plate();
    let sk = sketch(
        &mut doc,
        polygon(&[[40.0, 0.0], [55.0, 0.0], [55.0, 30.0], [40.0, 30.0]]),
        Plane::TOP,
    );
    add(
        &mut doc,
        FeatureKind::SheetBase {
            sketch: sk,
            thickness: T,
            radius: R,
            k_factor: K,
            reverse: false,
        },
    );
    check(&doc, 55.0 * 30.0 * T);
}

#[test]
fn a_sketched_bend_keeps_the_flat_length() {
    let mut doc = plate();
    let top = (0..doc.bodies()[0].topo.faces.len())
        .find(|&f| doc.bodies()[0].topo.faces[f].plane.is_some_and(|p| p.normal()[2] > 0.9))
        .unwrap();
    let face = doc.face_ref(0, top).unwrap();
    let mut line = Sketch::default();
    let (a, b) = (line.add_point(25.0, -5.0), line.add_point(25.0, 35.0));
    line.add_line(a, b);
    let mut plane = Plane::TOP;
    plane.origin = [0.0, 0.0, T];
    let sk = sketch(&mut doc, line, plane);
    add(
        &mut doc,
        FeatureKind::SketchedBend {
            face,
            sketch: sk,
            angle: FRAC_PI_2,
            flip: false,
        },
    );
    let ba = bend_allowance(R, T, K, FRAC_PI_2);
    let flats = (40.0 - ba) * 30.0 * T;
    check(&doc, flats + flange(30.0, FRAC_PI_2, 0.0));
    assert_size(&doc, [40.0, 30.0]);
}

#[test]
fn a_flange_needs_a_sheet_and_the_part_reopens() {
    let mut doc = plate();
    let edge = edge_at(&doc, [40.0, 15.0, T]);
    add(
        &mut doc,
        FeatureKind::EdgeFlange {
            edge,
            angle: FRAC_PI_2,
            length: 10.0,
        },
    );
    let again = PartDocument::from_json(&doc.to_json()).unwrap();
    check(&again, 2400.0 + flange(30.0, FRAC_PI_2, 10.0));
}

fn top_face(doc: &PartDocument) -> FaceRef {
    let faces = &doc.bodies()[0].topo.faces;
    let top = (0..faces.len())
        .filter(|&f| faces[f].plane.is_some_and(|p| p.normal()[2] > 0.9))
        .max_by(|&a, &b| faces[a].area.total_cmp(&faces[b].area))
        .unwrap();
    doc.face_ref(0, top).unwrap()
}

/// A Through All hole of radius 2 at (`x`, 15), drilled from above the top face.
fn hole(doc: &mut PartDocument, x: f64) {
    let mut circle = Sketch::default();
    let c = circle.add_point(x, 15.0);
    circle.add_circle(c, 2.0);
    let mut plane = Plane::TOP;
    plane.origin = [0.0, 0.0, T];
    let sk = sketch(doc, circle, plane);
    let id = doc.edit(|h| h.add_extrude(sk, 2.0 * T).unwrap());
    let mut kind = doc.history().get(id).unwrap().kind.clone();
    if let FeatureKind::Extrude(e) = &mut kind {
        (e.cut, e.end) = (true, End::ThroughAll);
    }
    doc.edit(|h| h.get_mut(id).unwrap().kind = kind);
}

/// Bends the plate up along x = 20.
fn bend(doc: &mut PartDocument) -> FeatureId {
    let face = top_face(doc);
    let mut line = Sketch::default();
    let (a, b) = (line.add_point(20.0, -5.0), line.add_point(20.0, 35.0));
    line.add_line(a, b);
    let mut plane = Plane::TOP;
    plane.origin = [0.0, 0.0, T];
    let sk = sketch(doc, line, plane);
    add(
        doc,
        FeatureKind::SketchedBend {
            face,
            sketch: sk,
            angle: FRAC_PI_2,
            flip: false,
        },
    )
}

#[test]
fn holes_after_a_bend_are_in_the_flat_pattern() {
    let mut doc = plate();
    bend(&mut doc);
    hole(&mut doc, 8.0);
    let ba = bend_allowance(R, T, K, FRAC_PI_2);
    let bent = (40.0 - ba) * 30.0 * T + flange(30.0, FRAC_PI_2, 0.0);
    check(&doc, bent - PI * 4.0 * T);
    assert_size(&doc, [40.0, 30.0]);
    assert_eq!(doc.flat_pattern().unwrap().circles.len(), 1);
}

#[test]
fn a_bend_after_a_hole_is_refused_not_hung() {
    let mut doc = plate();
    hole(&mut doc, 8.0);
    let id = bend(&mut doc);
    let message = doc.errors().get(&id).expect("an error");
    assert!(message.contains("before cutting"), "{message}");
}
