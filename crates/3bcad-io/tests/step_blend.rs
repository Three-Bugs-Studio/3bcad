//! Fillets and chamfers on the curved edges of imported STEP bodies.

use std::collections::HashMap;
use std::f64::consts::PI;

use threebcad_io::{read_step, write_step};
use threebcad_kernel::blend::{blend, Pick};
use threebcad_kernel::edge_ops::Treatment;
use threebcad_kernel::mass::mass_properties;
use threebcad_kernel::mesher::print_mesh;
use threebcad_kernel::operations::{extrude, ProfileRegion, ProfileSegment};
use threebcad_kernel::topology::{analyze, EdgeCurve};
use threebcad_kernel::{extract_solid, Plane, Solid};

/// Volume of a body whose mesh closes.
fn volume(s: &Solid) -> f64 {
    let m = print_mesh(s, 0.002);
    let mut open: HashMap<(usize, usize), i32> = HashMap::new();
    for t in &m.triangles {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            *open.entry((a.min(b), a.max(b))).or_default() += if a < b { 1 } else { -1 };
        }
    }
    assert_eq!(open.values().filter(|&&n| n != 0).count(), 0, "open mesh edges");
    mass_properties(&[m]).volume
}

/// Rounds and bevels the edges that are neither a line nor a circle, picked by height; `per_mm` is the
/// expected volume taken off per millimetre of them.
fn blend_curves(s: &Solid, pick: impl Fn(f64) -> bool, size: f64, per_mm: Option<[f64; 2]>) {
    let topo = analyze(s, 0.002);
    let edges: Vec<usize> = (0..topo.edges.len())
        .filter(|&e| topo.edges[e].curve == EdgeCurve::Other && pick(topo.edges[e].mid[2]))
        .collect();
    assert!(!edges.is_empty());
    let length: f64 = edges.iter().map(|&e| topo.edges[e].length).sum();
    let v0 = volume(s);
    for (i, treatment) in [
        Treatment::Fillet { radius: size },
        Treatment::Chamfer { d1: size, d2: size },
    ]
    .into_iter()
    .enumerate()
    {
        let picks: Vec<Pick> = edges
            .iter()
            .map(|&edge| Pick {
                edge,
                treatment,
                flip: false,
                setback: [0.0; 2],
            })
            .collect();
        let off = v0 - volume(&blend(s, &topo, &picks).unwrap().solid);
        match per_mm {
            Some(w) => assert!((off / length - w[i]).abs() < 0.05 * w[i], "{off} over {length} mm"),
            None => assert!(off > 0.0, "{off}"),
        }
    }
}

/// The mouths of slanted holes: ellipses with a seam of the hole running into them.
#[test]
fn edges_of_an_opencascade_body() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/occt_drill_points.step");
    let import = read_step(&std::fs::read(path).unwrap()).unwrap();
    blend_curves(&extract_solid(&import.solids[0]).unwrap(), |z| z > 19.9, 0.5, None);
}

#[test]
fn spline_edges_of_an_imported_plate() {
    let line = |from, to| ProfileSegment::Line { from, to };
    let region = ProfileRegion {
        outer: vec![
            line([0.0, 0.0], [40.0, 0.0]),
            ProfileSegment::Bezier([[40.0, 0.0], [45.0, 25.0], [10.0, 5.0], [0.0, 25.0]]),
            line([0.0, 25.0], [0.0, 0.0]),
        ],
        holes: Vec::new(),
    };
    let plate = extrude(&[region], 10.0, &Plane::TOP).unwrap().remove(0);
    let path = std::env::temp_dir().join(format!("3bcad-step-blend-{}.step", std::process::id()));
    write_step(&path, "plate", [&plate], &[]).unwrap();
    let import = read_step(&std::fs::read(&path).unwrap()).unwrap();
    std::fs::remove_file(&path).unwrap();
    let area = (1.0 - PI / 4.0) * 1.5 * 1.5;
    blend_curves(
        &extract_solid(&import.solids[0]).unwrap(),
        |_| true,
        1.5,
        Some([area, 1.125]),
    );
}
