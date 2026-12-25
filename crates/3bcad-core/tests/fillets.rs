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
    FeatureKind::fillet(edges, radius)
}

/// Volume of a box with every edge and corner rounded.
fn rounded(size: [f64; 3], r: f64) -> f64 {
    let [a, b, c] = size.map(|s| s - 2.0 * r);
    a * b * c + 2.0 * r * (a * b + b * c + c * a) + PI * r * r * (a + b + c) + 4.0 / 3.0 * PI * r.powi(3)
}

/// The area `profile` with a radius of 1 takes off a square corner.
fn corner_area(profile: Profile) -> f64 {
    match profile {
        Profile::Circular => 1.0 - PI / 4.0,
        // A parabola.
        Profile::Conic { rho: 0.5 } => 1.0 / 6.0,
        // The quintic through (1, 0), (2/3, 0), (1/2, 0), (0, 1/2), (0, 2/3), (0, 1).
        Profile::Curvature => {
            let x = |s: f64, t: f64| s.powi(5) + 10.0 / 3.0 * s.powi(4) * t + 5.0 * s.powi(3) * t * t;
            let at = |i: usize| {
                let t = i as f64 / 2000.0;
                [x(1.0 - t, t), x(t, 1.0 - t)]
            };
            let slice = |(a, b): ([f64; 2], [f64; 2])| 0.5 * (a[0] * b[1] - a[1] * b[0]);
            (0..2000).map(|i| slice((at(i), at(i + 1)))).sum()
        }
        Profile::Conic { .. } => unreachable!(),
    }
}

fn with_profile(edges: Vec<EdgeRef>, radius: f64, shape: Profile) -> FeatureKind {
    let mut kind = fillet(edges, radius);
    if let FeatureKind::Fillet { profile, .. } = &mut kind {
        *profile = shape;
    }
    kind
}

const SHAPES: [Profile; 3] = [Profile::Circular, Profile::Conic { rho: 0.5 }, Profile::Curvature];

#[test]
fn a_fillet_has_a_profile() {
    for shape in [Profile::Conic { rho: 0.5 }, Profile::Curvature] {
        let (mut doc, _) = block();
        // Two parallel edges: no corners.
        let along = edges(&doc, |e| (e.mid[0] - 15.0).abs() < 1e-6 && e.mid[2] > 9.0);
        assert_eq!(along.len(), 2);
        doc.edit(|h| h.add(with_profile(along, 3.0, shape)).unwrap());
        let off = 6000.0 - volume(&doc);
        let want = corner_area(shape) * 9.0 * 60.0;
        assert!((off - want).abs() < 0.3, "{shape:?}: {off} vs {want}");
        // Saved in the part.
        let again = PartDocument::from_json(&doc.to_json()).unwrap();
        assert!((6000.0 - volume(&again) - off).abs() < 1e-9);
    }
}

#[test]
fn a_profile_goes_round_rims_and_corners() {
    // A plate with a hole: the hole's rim, then every edge of the top.
    let mut sketch = polygon(&[[0.0, 0.0], [40.0, 0.0], [40.0, 30.0], [0.0, 30.0]]);
    let c = sketch.add_point(20.0, 15.0);
    sketch.add_circle(c, 6.0);
    for shape in SHAPES {
        let (mut doc, _) = part(sketch.clone(), 10.0);
        let v0 = volume(&doc);
        let rim = edges(
            &doc,
            |e| matches!(e.curve, EdgeCurve::Circle { center, .. } if center[2] > 9.0),
        );
        let f = doc.edit(|h| h.add(with_profile(rim, 2.0, shape)).unwrap());
        let off = v0 - volume(&doc);
        // The middle of what is taken off lies between the rim and 2 mm out.
        let area = corner_area(shape) * 4.0;
        assert!(
            off > area * 2.0 * PI * 6.0 && off < area * 2.0 * PI * 8.0,
            "{shape:?}: {off}"
        );
        doc.edit(|h| {
            h.remove(f);
        });
        let top = edges(&doc, |e| e.mid[2] > 9.99);
        doc.edit(|h| h.add(with_profile(top, 2.0, shape)).unwrap());
        assert!(volume(&doc) < v0 - off);
        // Every edge there is, inside and outside corners included.
        let all = edges(&doc, |e| e.mid[2] < 0.01);
        doc.edit(|h| h.add(with_profile(all, 1.0, shape)).unwrap());
        volume(&doc);
    }
}

#[test]
fn rho_has_limits() {
    for rho in [0.0, 0.04, 0.96, 1.0] {
        let (mut doc, _) = block();
        let one = edges(&doc, |e| e.mid[2] > 9.0)[..1].to_vec();
        let f = doc.edit(|h| h.add(with_profile(one, 2.0, Profile::Conic { rho })).unwrap());
        assert!(doc.errors()[&f].contains("rho"), "{:?}", doc.errors());
    }
}

#[test]
fn a_variable_fillet_round_a_rim_survives_changes() {
    let mut sketch = Sketch::default();
    let c = sketch.add_point(5.0, 5.0);
    sketch.add_circle(c, 12.0);
    let (mut doc, boss) = part(sketch, 20.0);
    let v0 = volume(&doc);
    let rim = edges(
        &doc,
        |e| matches!(e.curve, EdgeCurve::Circle { center, .. } if center[2] > 19.0),
    );
    let f = doc.edit(|h| {
        h.add(FeatureKind::VariableFillet {
            edge: rim[0].clone(),
            radii: vec![[0.0, 2.0], [0.25, 4.0], [0.5, 2.0], [0.75, 4.0]],
        })
        .unwrap()
    });
    let off = v0 - volume(&doc);
    assert!(doc.built().rims.contains(&f));
    let k = (1.0 - PI / 4.0) * 2.0 * PI * 11.5;
    assert!(off > 4.0 * k && off < 16.0 * k, "{off}");
    // The same rim when the rod is longer.
    doc.edit(|h| {
        if let Some(FeatureKind::Extrude(e)) = h.get_mut(boss).map(|f| &mut f.kind) {
            *e = Extrude::boss(e.sketch, 35.0);
        }
    });
    let longer = v0 * 35.0 / 20.0 - volume(&doc);
    assert!((longer - off).abs() < 0.2, "{longer} vs {off}");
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

/// A corner and a plain edge far from it in one fillet.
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

#[test]
fn plain_fillets_close_in_a_fine_mesh() {
    for r in [1.0, 3.0] {
        for count in [1, 2] {
            let (mut doc, _) = block();
            let mut picks = edges(&doc, |e| (e.mid[0] - 15.0).abs() < 1e-6 && e.mid[2] > 9.9);
            assert_eq!(picks.len(), 2);
            picks.truncate(count);
            doc.edit(|h| h.add(fillet(picks, r)).unwrap());
            near(volume(&doc), 6000.0 - off(r, 30.0 * count as f64));
        }
    }
}

#[test]
fn a_fillet_ends_at_a_round_notch() {
    // As large as the notch, the wall of which it could also meet on the far side.
    let (mut doc, _) = block();
    let mut hole = Sketch::default();
    let c = hole.add_point(12.0, 1.0);
    hole.add_circle(c, 3.0);
    let top = Plane {
        origin: [0.0, 0.0, 10.0],
        ..Plane::TOP
    };
    doc.edit(|h| {
        let s = h.add_sketch(hole, top);
        h.add(FeatureKind::Extrude(Extrude::cut(s, 10.0))).unwrap()
    });
    let sharp = volume(&doc);
    let picks = edges(&doc, |e| e.mid[0] < 9.0 && e.mid[1].abs() < 1e-6 && e.mid[2] > 9.9);
    assert_eq!(picks.len(), 1);
    let r = 3.0f64;
    doc.edit(|h| h.add(fillet(picks, r)).unwrap());
    let strip = |y: f64| (r - (r * r - (r - y).powi(2)).sqrt()) * (12.0 - (9.0 - (y - 1.0).powi(2)).sqrt());
    let want: f64 = (0..3000).map(|i| strip((i as f64 + 0.5) / 1000.0) / 1000.0).sum();
    near(sharp - volume(&doc), want);
}

/// Shell replays the tools of the features before it.
#[test]
fn a_part_with_chamfered_edges_can_be_shelled() {
    let (mut doc, _) = block();
    let picks = edges(&doc, |e| (e.mid[2] - 5.0).abs() < 1e-6);
    assert_eq!(picks.len(), 4);
    let d = 2.0;
    doc.edit(|h| {
        h.add(FeatureKind::Chamfer {
            edges: picks,
            kind: ChamferKind::EqualDistance,
            d1: d,
            d2: d,
            angle: 0.0,
            flip: false,
        })
        .unwrap()
    });
    let solid = volume(&doc);
    near(solid, 6000.0 - d * d / 2.0 * 40.0);
    let open = facing(&doc, [0.0, 0.0, -1.0]);
    doc.edit(|h| {
        h.add(FeatureKind::Shell {
            faces: vec![open],
            thickness: 1.0,
            outward: false,
        })
        .unwrap()
    });
    // The walls are 1 mm thick at the chamfers too.
    let inner = d - (2.0 - 2f64.sqrt());
    near(volume(&doc), solid - (28.0 * 18.0 - 2.0 * inner * inner) * 9.0);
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

/// What rounding `length` of a square edge by `r` takes away.
fn off(r: f64, length: f64) -> f64 {
    (1.0 - PI / 4.0) * r * r * length
}

fn near(a: f64, b: f64) {
    // The mesh is up to 0.002 mm inside the curves.
    assert!((a - b).abs() < 0.4, "{a} instead of {b}");
}

fn round(faces: Vec<FaceRef>, features: Vec<FeatureId>, radius: f64) -> FeatureKind {
    let mut kind = fillet(Vec::new(), radius);
    if let FeatureKind::Fillet {
        faces: f, features: g, ..
    } = &mut kind
    {
        (*f, *g) = (faces, features);
    }
    kind
}

fn rect(x: [f64; 2], y: [f64; 2]) -> Sketch {
    polygon(&[[x[0], y[0]], [x[1], y[0]], [x[1], y[1]], [x[0], y[1]]])
}

/// A 40 x 30 x 5 plate with a 12 x 10 x 8 block on it and a 6 mm hole through the plate.
fn plate() -> (PartDocument, [FeatureId; 3]) {
    let (mut doc, base) = part(rect([0.0, 40.0], [0.0, 30.0]), 5.0);
    let [block, hole] = doc.edit(|h| {
        let mut top = Plane::TOP;
        top.origin[2] = 5.0;
        let s = h.add_sketch(rect([5.0, 17.0], [10.0, 20.0]), top);
        let block = h.add(FeatureKind::Extrude(Extrude::boss(s, 8.0))).unwrap();
        let mut c = Sketch::default();
        let m = c.add_point(30.0, 15.0);
        c.add_circle(m, 3.0);
        let s = h.add_sketch(c, Plane::TOP);
        let mut cut = Extrude::cut(s, 5.0);
        cut.end = End::ThroughAll;
        cut.reverse = true;
        [block, h.add(FeatureKind::Extrude(cut)).unwrap()]
    });
    (doc, [base, block, hole])
}

#[test]
fn a_selected_face_rounds_all_its_edges_after_a_change_too() {
    let (mut doc, boss) = block();
    let topo = doc.bodies()[0].topo.clone();
    let up = |f: &threebcad_kernel::topology::TopoFace| f.plane.is_some_and(|p| p.normal()[2] > 0.5);
    let top = topo.faces.iter().position(up).unwrap();
    let top = doc.face_ref(0, top).unwrap();
    let f = doc.edit(|h| h.add(round(vec![top], Vec::new(), 2.0)).unwrap());
    assert_eq!(doc.built().rounded[&f].len(), 4);
    // As with the same edges picked one by one.
    let by_face = volume(&doc);
    let (mut other, _) = block();
    let rim = edges(&other, |e| e.mid[2] > 9.9);
    other.edit(|h| h.add(fillet(rim, 2.0)).unwrap());
    near(by_face, volume(&other));
    // An L instead of the rectangle: the face has six edges now, all rounded.
    doc.edit(|h| {
        let FeatureKind::Extrude(e) = &h.get(boss).unwrap().kind else {
            unreachable!()
        };
        let s = e.sketch;
        if let Some(FeatureKind::Sketch { sketch, .. }) = h.get_mut(s).map(|f| &mut f.kind) {
            *sketch = polygon(&[
                [0.0, 0.0],
                [30.0, 0.0],
                [30.0, 10.0],
                [15.0, 10.0],
                [15.0, 20.0],
                [0.0, 20.0],
            ]);
        }
    });
    volume(&doc);
    assert_eq!(doc.built().rounded[&f].len(), 6);
}

#[test]
fn a_selected_feature_rounds_the_edges_it_made() {
    // The hole made its two rims.
    let (mut doc, [_, _, hole]) = plate();
    let sharp = volume(&doc);
    let f = doc.edit(|h| h.add(round(Vec::new(), vec![hole], 1.0)).unwrap());
    // Pappus: the section off the corner of the rim, at its centroid's radius.
    let section = 1.0 - PI / 4.0;
    let c = (0.5 - (PI / 4.0 - 1.0 / 3.0)) / section;
    near(sharp - volume(&doc), 2.0 * section * 2.0 * PI * (3.0 + c));
    // The feature is a parent of the fillet.
    assert!(doc.history().get(f).unwrap().kind.references().contains(&hole));

    // The block: its four corners, its top and where it meets the plate, but not the plate's edges.
    let (mut doc, [_, block, _]) = plate();
    let f = doc.edit(|h| h.add(round(Vec::new(), vec![block], 1.0)).unwrap());
    volume(&doc);
    let edges = &doc.built().rounded[&f];
    assert_eq!(edges.len(), 12);
    assert!(edges.iter().all(|e| e.1[0] < 17.1 && e.1[2] > 4.9), "{edges:?}");
}

#[test]
fn edges_with_their_own_radius() {
    let (mut doc, _) = block();
    let sharp = volume(&doc);
    let upright = edges(&doc, |e| (e.mid[2] - 5.0).abs() < 0.1);
    let mut kind = fillet(upright.clone(), 2.0);
    if let FeatureKind::Fillet { radii, .. } = &mut kind {
        for (edge, radius) in [(&upright[1], 4.0), (&upright[2], 1.0)] {
            let edge = edge.clone();
            radii.push(EdgeRadius { edge, radius });
        }
    }
    let f = doc.edit(|h| h.add(kind).unwrap());
    near(sharp - volume(&doc), off(2.0, 20.0) + off(4.0, 10.0) + off(1.0, 10.0));
    let again = PartDocument::from_json(&doc.to_json()).unwrap();
    near(volume(&again), volume(&doc));
    // An equation can drive them.
    let name = format!("D2@{}", doc.history().get(f).unwrap().name);
    doc.edit(|h| h.set_equations(vec![Equation::new(&name, "1.5 * 2")]));
    near(sharp - volume(&doc), off(2.0, 20.0) + off(3.0, 10.0) + off(1.0, 10.0));
}

#[test]
fn mixed_radii_meet_at_a_corner() {
    let (mut doc, _) = block();
    let all = edges(&doc, |_| true);
    let mut kind = fillet(all.clone(), 2.0);
    if let FeatureKind::Fillet { radii, .. } = &mut kind {
        let edge = all[0].clone();
        radii.push(EdgeRadius { edge, radius: 3.0 });
    }
    doc.edit(|h| h.add(kind).unwrap());
    let mixed = volume(&doc);
    let (mut same, _) = block();
    same.edit(|h| h.add(fillet(all, 2.0)).unwrap());
    assert!(mixed < volume(&same) - 5.0, "{mixed}");
}

#[test]
fn an_own_radius_goes_on_along_a_smooth_edge() {
    // A slot shape: two lines and two arcs run into each other all round the top.
    let mut s = Sketch::default();
    let p: Vec<_> = [[0.0, 0.0], [20.0, 0.0], [20.0, 10.0], [0.0, 10.0]]
        .iter()
        .map(|p| s.add_point(p[0], p[1]))
        .collect();
    let (a, b) = (s.add_point(20.0, 5.0), s.add_point(0.0, 5.0));
    s.add_line(p[0], p[1]);
    s.add_arc(a, p[1], p[2]);
    s.add_line(p[2], p[3]);
    s.add_arc(b, p[3], p[0]);
    let (mut doc, _) = part(s, 6.0);
    let top = edges(&doc, |e| e.mid[2] > 5.9);
    let volume_of = |doc: &mut PartDocument, radius: f64, own: Option<f64>| {
        let mut kind = fillet(top.clone(), radius);
        if let (FeatureKind::Fillet { radii, .. }, Some(radius)) = (&mut kind, own) {
            let edge = top[0].clone();
            radii.push(EdgeRadius { edge, radius });
        }
        let f = doc.edit(|h| h.add(kind).unwrap());
        let v = volume(doc);
        doc.edit(|h| h.remove(f));
        v
    };
    let whole = volume_of(&mut doc, 2.0, None);
    near(volume_of(&mut doc, 1.0, Some(2.0)), whole);
}

#[test]
fn one_larger_edge_round_the_foot_of_a_block() {
    let (mut doc, _) = part(rect([0.0, 40.0], [0.0, 40.0]), 6.0);
    doc.edit(|h| {
        let top = Plane {
            origin: [0.0, 0.0, 6.0],
            ..Plane::TOP
        };
        let s = h.add_sketch(rect([10.0, 30.0], [10.0, 30.0]), top);
        h.add(FeatureKind::Extrude(Extrude::boss(s, 12.0))).unwrap();
    });
    let foot = edges(&doc, |e| {
        (e.mid[2] - 6.0).abs() < 0.01 && e.mid[0] > 9.0 && e.mid[0] < 31.0 && e.mid[1] > 9.0 && e.mid[1] < 31.0
    });
    assert_eq!(foot.len(), 4);
    let before = volume(&doc);
    let mut kind = fillet(foot.clone(), 2.0);
    if let FeatureKind::Fillet { radii, .. } = &mut kind {
        let edge = foot[0].clone();
        radii.push(EdgeRadius { edge, radius: 5.0 });
    }
    doc.edit(|h| h.add(kind).unwrap());
    // At a corner outside the block each slice gains a rectangle: one blend's reach by the other's.
    let reach = |r: f64, z: f64| r - (r * r - (r - z) * (r - z)).max(0.0).sqrt();
    let corner = |r: f64| {
        (0..2000)
            .map(|i| (i as f64 + 0.5) / 1000.0)
            .map(|z| reach(r, z) * reach(2.0, z) / 1000.0)
            .sum::<f64>()
    };
    let gained = 3.0 * off(2.0, 20.0) + off(5.0, 20.0) + 2.0 * corner(2.0) + 2.0 * corner(5.0);
    near(volume(&doc) - before, gained);
}

#[test]
fn an_own_radius_covers_the_whole_rim_of_a_hole() {
    // The rim is a few arcs; any of them can carry the radius.
    let rim = |doc: &PartDocument| {
        edges(doc, |e| {
            matches!(e.curve, EdgeCurve::Circle { radius, .. } if (radius - 3.0).abs() < 0.01) && e.mid[2] > 4.9
        })
    };
    let with = |own: Option<usize>, radius: f64| {
        let (mut doc, _) = plate();
        let arcs = rim(&doc);
        assert!(arcs.len() > 1);
        let edge = own.map(|i| arcs[i].clone());
        let mut kind = fillet(arcs, radius);
        if let FeatureKind::Fillet { radii, .. } = &mut kind {
            radii.extend(edge.map(|edge| EdgeRadius { edge, radius: 2.0 }));
        }
        doc.edit(|h| h.add(kind).unwrap());
        volume(&doc)
    };
    let want = with(None, 2.0);
    for i in 0..rim(&plate().0).len() {
        near(with(Some(i), 1.0), want);
    }
    assert!((with(None, 1.0) - want).abs() > 5.0);
}

/// The flat face of the first body with this outward normal that is furthest along it.
fn facing(doc: &PartDocument, n: [f64; 3]) -> FaceRef {
    let topo = &doc.bodies()[0].topo;
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let len = dot(n, n).sqrt();
    let n = n.map(|v| v / len);
    let far = |f: usize| {
        let p = topo.faces[f].plane.filter(|p| dot(p.normal(), n) > 1.0 - 1e-6)?;
        Some(dot(p.origin, n))
    };
    let best = (0..topo.faces.len())
        .filter(|&f| far(f).is_some())
        .max_by(|&a, &b| far(a).unwrap().total_cmp(&far(b).unwrap()));
    doc.face_ref(0, best.unwrap()).unwrap()
}

/// Adds a full round on the faces with these normals, and gives the volume before and after.
fn full_round(doc: &mut PartDocument, [a, center, b]: [[f64; 3]; 3]) -> [f64; 2] {
    let before = volume(doc);
    let [a, center, b] = [a, center, b].map(|n| facing(doc, n));
    doc.edit(|h| h.add(FeatureKind::FullRound { a, center, b }).unwrap());
    [before, volume(doc)]
}

/// What a half round of width `t` takes off a square end, per length.
fn half_round(t: f64) -> f64 {
    let r = t / 2.0;
    t * r - PI * r * r / 2.0
}

#[test]
fn a_full_round_on_a_rib_follows_its_thickness() {
    // A 4 mm rib standing on a plate.
    let (mut doc, _) = part(rect([0.0, 40.0], [0.0, 30.0]), 5.0);
    let rib = doc.edit(|h| {
        let mut top = Plane::TOP;
        top.origin[2] = 5.0;
        let s = h.add_sketch(rect([5.0, 35.0], [10.0, 14.0]), top);
        h.add(FeatureKind::Extrude(Extrude::boss(s, 12.0))).unwrap();
        s
    });
    let up = [0.0, 0.0, 1.0];
    let topo = &doc.bodies()[0].topo;
    let at = |y: f64| {
        let hit = |f: &threebcad_kernel::topology::TopoFace| (f.sample[1] - y).abs() < 1e-6 && f.sample[2] > 5.0;
        doc.face_ref(0, topo.faces.iter().position(hit).unwrap()).unwrap()
    };
    let (a, center, b) = (at(10.0), facing(&doc, up), at(14.0));
    let sharp = volume(&doc);
    doc.edit(|h| h.add(FeatureKind::FullRound { a, center, b }).unwrap());
    near(sharp - volume(&doc), 30.0 * half_round(4.0));
    // A thicker rib takes a larger round, also after saving.
    let mut doc = PartDocument::from_json(&doc.to_json()).unwrap();
    doc.edit(|h| {
        let Some(FeatureKind::Sketch { sketch, .. }) = h.get_mut(rib).map(|f| &mut f.kind) else {
            panic!("not a sketch");
        };
        *sketch = rect([5.0, 35.0], [10.0, 19.0]);
    });
    near(volume(&doc) - 6000.0, 30.0 * (9.0 * 12.0 - half_round(9.0)));
}

#[test]
fn a_full_round_runs_into_walls() {
    // A gusset in the corner of an L: its slanted face ends on the floor and on the wall.
    let mut doc = PartDocument::new("Part");
    let ell = polygon(&[
        [0.0, 0.0],
        [40.0, 0.0],
        [40.0, 5.0],
        [5.0, 5.0],
        [5.0, 40.0],
        [0.0, 40.0],
    ]);
    let web = polygon(&[[3.0, 3.0], [37.0, 3.0], [3.0, 37.0]]);
    doc.edit(|h| {
        let s = h.add_sketch(ell, Plane::TOP);
        h.add(FeatureKind::Extrude(Extrude::boss(s, 20.0))).unwrap();
        let mut at = Plane::TOP;
        at.origin[2] = 8.0;
        let s = h.add_sketch(web, at);
        h.add(FeatureKind::Extrude(Extrude::boss(s, 4.0))).unwrap();
    });
    let topo = &doc.bodies()[0].topo;
    let at = |z: f64| {
        let hit = |f: &threebcad_kernel::topology::TopoFace| (f.sample[2] - z).abs() < 1e-6;
        doc.face_ref(0, topo.faces.iter().position(hit).unwrap()).unwrap()
    };
    let (a, center, b) = (at(8.0), facing(&doc, [1.0, 1.0, 0.0]), at(12.0));
    let sharp = volume(&doc);
    doc.edit(|h| h.add(FeatureKind::FullRound { a, center, b }).unwrap());
    // By slices across the web: at height z the slanted face moves back by d, and its length on
    // the way from floor to wall shrinks by 2 d (45° at both ends).
    let long = (40.0 - 10.0) * 2f64.sqrt();
    let n = 4000;
    let want: f64 = (0..n)
        .map(|i| (i as f64 + 0.5) / n as f64 * 4.0 - 2.0)
        .map(|z| 2.0 - (4.0 - z * z).sqrt())
        .map(|d| (long * d - d * d) * 4.0 / n as f64)
        .sum();
    near(sharp - volume(&doc), want);
}

#[test]
fn a_full_round_between_faces_that_are_not_parallel() {
    // A wall that is 8 mm thick at one end and 4 mm at the other.
    let (mut doc, _) = part(polygon(&[[0.0, 0.0], [40.0, 2.0], [40.0, 6.0], [0.0, 8.0]]), 20.0);
    let [sharp, round] = full_round(&mut doc, [[1.0, -20.0, 0.0], [0.0, 0.0, 1.0], [1.0, 20.0, 0.0]]);
    let mean: f64 = (0..1000)
        .map(|i| half_round(8.0 - 4.0 * (i as f64 + 0.5) / 1000.0))
        .sum::<f64>()
        / 1000.0;
    let off = sharp - round;
    assert!(
        (off - 40.0 * mean).abs() < 0.02 * off,
        "{off} instead of about {}",
        40.0 * mean
    );
    // A wedge standing on its wide side: drafted sides.
    let (mut doc, _) = part(polygon(&[[0.0, 0.0], [12.0, 0.0], [8.0, 20.0], [4.0, 20.0]]), 30.0);
    let [sharp, round] = full_round(&mut doc, [[-20.0, 4.0, 0.0], [0.0, 1.0, 0.0], [20.0, 4.0, 0.0]]);
    // The circle in the corner between the slants and the top: tangent lengths and sectors.
    let half = PI / 2.0 - 20f64.atan2(4.0) / 2.0;
    let r = 2.0 * half.tan();
    let sector = PI / 2.0 - half;
    near(sharp - round, 30.0 * 2.0 * (2.0 * r - sector * r * r));
}

#[test]
fn a_full_round_at_the_bottom_of_a_groove() {
    let groove = polygon(&[
        [0.0, 0.0],
        [30.0, 0.0],
        [30.0, 20.0],
        [19.0, 20.0],
        [19.0, 8.0],
        [11.0, 8.0],
        [11.0, 20.0],
        [0.0, 20.0],
    ]);
    let (mut doc, _) = part(groove, 25.0);
    let topo = &doc.bodies()[0].topo;
    let at = |i: usize, v: f64| {
        let hit = |f: &threebcad_kernel::topology::TopoFace| (f.sample[i] - v).abs() < 1e-6;
        doc.face_ref(0, topo.faces.iter().position(hit).unwrap()).unwrap()
    };
    let (a, center, b) = (at(0, 11.0), at(1, 8.0), at(0, 19.0));
    let sharp = volume(&doc);
    doc.edit(|h| h.add(FeatureKind::FullRound { a, center, b }).unwrap());
    near(volume(&doc) - sharp, 25.0 * half_round(8.0));
}

#[test]
fn a_full_round_needs_a_strip_between_its_sides() {
    let (mut doc, _) = plate();
    let faces = [[0.0, -1.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]].map(|n| facing(&doc, n));
    let [a, center, b] = faces;
    doc.edit(|h| h.add(FeatureKind::FullRound { a, center, b }).unwrap());
    let error = doc.errors().values().next().unwrap().to_string();
    assert!(error.contains("center face"), "{error}");
}
