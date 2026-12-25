//! Fillets through the feature tree: corners, setbacks, curved edges and imported bodies.

use std::collections::HashMap;
use std::f64::consts::PI;

use threebcad_core::*;
use threebcad_kernel::mass::mass_properties;
use threebcad_kernel::mesher::print_mesh;
use threebcad_kernel::topology::EdgeCurve;
use threebcad_kernel::Plane;
use threebcad_sketch::Sketch;

fn polygon(points: &[[f64; 2]]) -> Sketch {
    let mut s = Sketch::default();
    let p: Vec<_> = points.iter().map(|p| s.add_point(p[0], p[1])).collect();
    for i in 0..p.len() {
        s.add_line(p[i], p[(i + 1) % p.len()]);
    }
    s
}

fn part(sketch: Sketch, depth: f64) -> (PartDocument, FeatureId) {
    let mut doc = PartDocument::new("Part");
    let boss = doc.edit(|h| {
        let s = h.add_sketch(sketch, Plane::TOP);
        h.add(FeatureKind::Extrude(Extrude::boss(s, depth))).unwrap()
    });
    (doc, boss)
}

fn block() -> (PartDocument, FeatureId) {
    part(polygon(&[[0.0, 0.0], [30.0, 0.0], [30.0, 20.0], [0.0, 20.0]]), 10.0)
}

/// Volume of the part, after checking that its mesh closes.
fn volume(doc: &PartDocument) -> f64 {
    assert!(doc.errors().is_empty(), "{:?}", doc.errors());
    let meshes: Vec<_> = doc.bodies().iter().map(|b| print_mesh(&b.solid, 0.002)).collect();
    for m in &meshes {
        let mut open: HashMap<(usize, usize), i32> = HashMap::new();
        for t in &m.triangles {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                *open.entry((a.min(b), a.max(b))).or_default() += if a < b { 1 } else { -1 };
            }
        }
        assert_eq!(open.values().filter(|&&n| n != 0).count(), 0, "open mesh edges");
    }
    mass_properties(&meshes).volume
}

fn edges(doc: &PartDocument, pick: impl Fn(&threebcad_kernel::topology::TopoEdge) -> bool) -> Vec<EdgeRef> {
    let topo = &doc.bodies()[0].topo;
    (0..topo.edges.len())
        .filter(|&e| pick(&topo.edges[e]))
        .map(|e| doc.edge_ref(0, e).unwrap())
        .collect()
}

fn fillet(edges: Vec<EdgeRef>, radius: f64) -> FeatureKind {
    FeatureKind::Fillet {
        edges,
        radius,
        propagate: true,
        setbacks: Vec::new(),
    }
}

/// Volume of a box with every edge and corner rounded.
fn rounded(size: [f64; 3], r: f64) -> f64 {
    let [a, b, c] = size.map(|s| s - 2.0 * r);
    a * b * c + 2.0 * r * (a * b + b * c + c * a) + PI * r * r * (a + b + c) + 4.0 / 3.0 * PI * r.powi(3)
}

#[test]
fn every_edge_of_a_box() {
    let (mut doc, boss) = block();
    let all = edges(&doc, |_| true);
    assert_eq!(all.len(), 12);
    let f = doc.edit(|h| h.add(fillet(all, 2.0)).unwrap());
    let v = volume(&doc);
    assert!((v - rounded([30.0, 20.0, 10.0], 2.0)).abs() < 0.5, "{v}");
    assert_eq!(doc.built().corners[&f].len(), 8);
    // The rounded faces have names of their own, the rest keep theirs.
    let tags = &doc.bodies()[0].tags;
    assert_eq!(tags.iter().filter(|t| t.feature == f).count(), 20);
    assert_eq!(tags.iter().filter(|t| t.feature == boss).count(), 6);
    // Taller: the corners follow.
    doc.edit(|h| {
        if let Some(FeatureKind::Extrude(e)) = h.get_mut(boss).map(|f| &mut f.kind) {
            e.end = End::Blind(14.0);
        }
    });
    let v = volume(&doc);
    assert!((v - rounded([30.0, 20.0, 14.0], 2.0)).abs() < 0.5, "{v}");
    // Too large: the error says where, and the box is left alone.
    doc.edit(|h| {
        if let Some(FeatureKind::Fillet { radius, .. }) = h.get_mut(f).map(|f| &mut f.kind) {
            *radius = 8.0;
        }
    });
    let error = &doc.errors()[&f];
    assert!(error.contains("(30, 0, 0)") && error.contains("too large"), "{error}");
    assert_eq!(doc.bodies()[0].topo.faces.len(), 6);
}

#[test]
fn setbacks_are_saved_and_move_the_corner() {
    let (mut doc, _) = block();
    let all = edges(&doc, |_| true);
    let f = doc.edit(|h| h.add(fillet(all, 1.5)).unwrap());
    let sharp = volume(&doc);
    let corner = doc.built().corners[&f][0].clone();
    assert_eq!(corner.edges.len(), 3);
    doc.edit(|h| {
        if let Some(FeatureKind::Fillet { setbacks, .. }) = h.get_mut(f).map(|f| &mut f.kind) {
            *setbacks = corner
                .edges
                .iter()
                .zip([3.0, 3.5, 4.0])
                .map(|((e, _), distance)| Setback {
                    vertex: corner.vertex.clone(),
                    edge: e.clone(),
                    distance,
                })
                .collect();
        }
    });
    let set_back = volume(&doc);
    assert!((set_back - sharp).abs() > 0.05, "{set_back} vs {sharp}");
    let again = PartDocument::from_json(&doc.to_json()).unwrap();
    assert!((volume(&again) - set_back).abs() < 1e-3);
    // One that does not fit is an error, and can still be edited.
    doc.edit(|h| {
        if let Some(FeatureKind::Fillet { setbacks, .. }) = h.get_mut(f).map(|f| &mut f.kind) {
            setbacks[0].distance = 40.0;
        }
    });
    assert!(doc.errors()[&f].contains("too large"), "{:?}", doc.errors());
    assert_eq!(doc.built().corners[&f].len(), 8);
}

#[test]
fn a_part_saved_without_setbacks_still_opens() {
    let (mut doc, _) = block();
    let one = edges(&doc, |e| e.mid[2] > 9.9 && e.mid[1] < 0.1);
    doc.edit(|h| h.add(fillet(one, 2.0)).unwrap());
    let text = doc.to_json();
    assert!(!text.contains("setbacks"));
    assert!((volume(&PartDocument::from_json(&text).unwrap()) - volume(&doc)).abs() < 1e-3);
}

/// A corner and a plain edge far from it in one fillet: the corner is built directly, the edge by
/// its own tool.
#[test]
fn a_corner_and_a_lone_edge() {
    let (mut doc, _) = block();
    let near = |p: [f64; 3]| p.iter().all(|c| c.abs() < 1e-6);
    let topo = doc.bodies()[0].topo.clone();
    let mut picks = edges(&doc, |e| e.vertices.iter().any(|&v| near(topo.vertices[v])));
    assert_eq!(picks.len(), 3);
    picks.extend(edges(&doc, |e| e.mid[0] > 29.9 && e.mid[1] > 19.9));
    assert_eq!(picks.len(), 4);
    let r = 2.0f64;
    doc.edit(|h| h.add(fillet(picks, r)).unwrap());
    let q = (1.0 - PI / 4.0) * r * r;
    let ball = r.powi(3) * (1.0 - PI / 6.0);
    let want = 6000.0 - q * (30.0 + 20.0 + 10.0 - 3.0 * r) - ball - q * 10.0;
    let v = volume(&doc);
    assert!((v - want).abs() < 0.3, "{v} vs {want}");
}

const GENTLE: [[f64; 2]; 2] = [[44.0, 8.0], [37.0, 17.0]];

/// A plate with a wavy side through two points.
fn wavy(through: [[f64; 2]; 2]) -> PartDocument {
    let mut s = Sketch::default();
    let p: Vec<_> = [[40.0, 25.0], [0.0, 25.0], [0.0, 0.0], [40.0, 0.0]]
        .iter()
        .map(|p| s.add_point(p[0], p[1]))
        .collect();
    for i in 0..3 {
        s.add_line(p[i], p[i + 1]);
    }
    let through = through.map(|q| s.add_point(q[0], q[1]));
    s.add_spline(vec![p[3], through[0], through[1], p[0]]);
    part(s, 8.0).0
}

#[test]
fn fillet_and_chamfer_a_spline_edge() {
    let doc = wavy(GENTLE);
    let v0 = volume(&doc);
    let top = edges(&doc, |e| e.curve == EdgeCurve::Other && e.mid[2] > 7.9);
    assert!(!top.is_empty());
    let length: f64 = doc.bodies()[0]
        .topo
        .edges
        .iter()
        .filter(|e| e.curve == EdgeCurve::Other && e.mid[2] > 7.9)
        .map(|e| e.length)
        .sum();
    let chamfer = FeatureKind::Chamfer {
        edges: top.clone(),
        kind: ChamferKind::EqualDistance,
        d1: 1.5,
        d2: 1.5,
        angle: 0.0,
        flip: false,
    };
    for (kind, area) in [(fillet(top, 1.5), (1.0 - PI / 4.0) * 2.25), (chamfer, 1.125)] {
        let mut doc = wavy(GENTLE);
        doc.edit(|h| h.add(kind).unwrap());
        let removed = v0 - volume(&doc);
        assert!(
            (removed - area * length).abs() < 0.05 * area * length,
            "{removed} vs {}",
            area * length
        );
    }
    // Every edge of the plate but the smooth seams of its wavy wall.
    let mut doc = doc;
    let seam = |p: [f64; 3]| {
        [[44.0, 8.0], [37.0, 17.0]]
            .iter()
            .any(|q| (p[0] - q[0]).hypot(p[1] - q[1]) < 1e-6)
    };
    let all = edges(&doc, |e| !seam(e.mid));
    doc.edit(|h| h.add(fillet(all, 1.5)).unwrap());
    assert!(volume(&doc) < v0);
}

#[test]
fn a_bend_tighter_than_the_radius_is_refused() {
    let mut doc = wavy([[50.0, 8.0], [36.0, 14.0]]);
    let top = edges(&doc, |e| e.curve == EdgeCurve::Other && e.mid[2] > 7.9);
    let f = doc.edit(|h| h.add(fillet(top, 2.0)).unwrap());
    let error = &doc.errors()[&f];
    assert!(
        error.contains("too large") && error.contains("bends more tightly"),
        "{error}"
    );
}
