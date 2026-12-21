//! Linear static stress analysis of a closed mesh: voxel tetrahedra, fixtures, loads, Von Mises.
//!
//! Units are mm, N and MPa. The model is the part's volume cut into cubes of side `size`, each
//! split into six tetrahedra; a cube belongs to the part when its centre is inside the surface.
// shortcut: the staircase boundary makes curved and slanted surfaces stiffer and rougher than the
// part, so results near them are estimates; a body-fitted tet mesher would replace `mesh`.

#![allow(clippy::needless_range_loop)] // small dense matrix maths reads best indexed

use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::{bail, ensure, Result};
use threebcad_kernel::mesher::PrintMesh;

pub type P3 = [f64; 3];

/// The six tetrahedra of a cube (corners numbered by bits x=1, y=2, z=4) around its main diagonal.
const KUHN: [[usize; 4]; 6] = [
    [0, 1, 3, 7],
    [0, 1, 5, 7],
    [0, 2, 3, 7],
    [0, 2, 6, 7],
    [0, 4, 5, 7],
    [0, 4, 6, 7],
];

pub struct Material {
    /// Young's modulus, MPa.
    pub youngs: f64,
    pub poisson: f64,
}

impl Material {
    pub const STEEL: Material = Material {
        youngs: 200_000.0,
        poisson: 0.3,
    };
    pub const PLA: Material = Material {
        youngs: 3_500.0,
        poisson: 0.36,
    };
}

pub struct Mesh {
    pub nodes: Vec<P3>,
    pub tets: Vec<[usize; 4]>,
}

/// Where a boundary condition applies: the nodes for which this is true.
pub type Select<'a> = &'a dyn Fn(P3) -> bool;

pub struct Study<'a> {
    pub material: Material,
    /// Nodes held fixed in all three directions.
    pub fixed: Select<'a>,
    /// A force in N shared equally by the nodes it selects.
    pub loads: Vec<(Select<'a>, P3)>,
}

pub struct Result3 {
    pub mesh: Mesh,
    /// Displacement of every node, mm.
    pub displacement: Vec<P3>,
    /// Von Mises stress of every tetrahedron, MPa.
    pub von_mises: Vec<f64>,
}

impl Result3 {
    pub fn max_von_mises(&self) -> f64 {
        self.von_mises.iter().copied().fold(0.0, f64::max)
    }

    pub fn max_displacement(&self) -> f64 {
        self.displacement.iter().map(|d| norm(*d)).fold(0.0, f64::max)
    }

    /// The part's skin as an ASCII PLY with the Von Mises stress as colour (blue low, red high).
    pub fn plot_ply(&self) -> String {
        let top = self.max_von_mises().max(1e-12);
        let mut faces: HashMap<[usize; 3], (usize, usize)> = HashMap::new();
        for (t, tet) in self.mesh.tets.iter().enumerate() {
            for skip in 0..4 {
                let mut f: Vec<usize> = (0..4).filter(|&i| i != skip).map(|i| tet[i]).collect();
                f.sort_unstable();
                let e = faces.entry([f[0], f[1], f[2]]).or_insert((t, 0));
                e.1 += 1;
            }
        }
        let skin: Vec<_> = faces.into_iter().filter(|(_, (_, n))| *n == 1).collect();
        let mut out = format!(
            "ply\nformat ascii 1.0\nelement vertex {}\nproperty float x\nproperty float y\nproperty float z\n\
             property uchar red\nproperty uchar green\nproperty uchar blue\nelement face {}\n\
             property list uchar int vertex_indices\nend_header\n",
            skin.len() * 3,
            skin.len()
        );
        for (corners, (t, _)) in &skin {
            let c = colour(self.von_mises[*t] / top);
            for &n in corners {
                let p = self.mesh.nodes[n];
                let _ = writeln!(out, "{} {} {} {} {} {}", p[0], p[1], p[2], c[0], c[1], c[2]);
            }
        }
        for i in 0..skin.len() {
            let _ = writeln!(out, "3 {} {} {}", 3 * i, 3 * i + 1, 3 * i + 2);
        }
        out
    }
}

/// Blue → cyan → green → yellow → red.
pub fn colour(t: f64) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0) * 4.0;
    let ramp = |x: f64| (255.0 * x.clamp(0.0, 1.0)) as u8;
    let (r, g, b) = match t as usize {
        0 => (0.0, t, 1.0),
        1 => (0.0, 1.0, 2.0 - t),
        2 => (t - 2.0, 1.0, 0.0),
        _ => (1.0, 4.0 - t, 0.0),
    };
    [ramp(r), ramp(g), ramp(b)]
}

fn sub(a: P3, b: P3) -> P3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn dot(a: P3, b: P3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: P3, b: P3) -> P3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn norm(a: P3) -> f64 {
    dot(a, a).sqrt()
}

/// Whether `p` is inside the closed surface: crossings of a ray (slightly skewed, to miss edges).
fn inside(surface: &PrintMesh, p: P3) -> bool {
    let d = [1.0, 0.000_173_2, 0.000_291_7];
    let mut hits = 0;
    for t in &surface.triangles {
        let [a, b, c] = t.map(|i| surface.vertices[i]);
        let (e1, e2) = (sub(b, a), sub(c, a));
        let h = cross(d, e2);
        let det = dot(e1, h);
        if det.abs() < 1e-14 {
            continue;
        }
        let s = sub(p, a);
        let u = dot(s, h) / det;
        let q = cross(s, e1);
        let v = dot(d, q) / det;
        if u >= 0.0 && v >= 0.0 && u + v <= 1.0 && dot(e2, q) / det > 0.0 {
            hits += 1;
        }
    }
    hits % 2 == 1
}

/// Cuts the volume inside `surface` into tetrahedra of about `size` mm.
pub fn mesh(surface: &PrintMesh, size: f64) -> Result<Mesh> {
    ensure!(size > 0.0, "the element size must be positive");
    ensure!(!surface.triangles.is_empty(), "nothing to mesh");
    let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
    for v in &surface.vertices {
        for i in 0..3 {
            lo[i] = lo[i].min(v[i]);
            hi[i] = hi[i].max(v[i]);
        }
    }
    let n: Vec<usize> = (0..3)
        .map(|i| (((hi[i] - lo[i]) / size).ceil() as usize).max(1))
        .collect();
    ensure!(
        n[0] * n[1] * n[2] <= 2_000_000,
        "too many elements: use a larger element size"
    );
    let step: Vec<f64> = (0..3).map(|i| (hi[i] - lo[i]) / n[i] as f64).collect();
    let at = |i: usize, j: usize, k: usize| {
        [
            lo[0] + i as f64 * step[0],
            lo[1] + j as f64 * step[1],
            lo[2] + k as f64 * step[2],
        ]
    };
    let mut ids: HashMap<(usize, usize, usize), usize> = HashMap::new();
    let (mut nodes, mut tets) = (Vec::new(), Vec::new());
    for k in 0..n[2] {
        for j in 0..n[1] {
            for i in 0..n[0] {
                let c = at(i, j, k);
                let centre = [c[0] + step[0] / 2.0, c[1] + step[1] / 2.0, c[2] + step[2] / 2.0];
                if !inside(surface, centre) {
                    continue;
                }
                let mut corner = [0; 8];
                for (b, slot) in corner.iter_mut().enumerate() {
                    let key = (i + (b & 1), j + ((b >> 1) & 1), k + (b >> 2));
                    *slot = *ids.entry(key).or_insert_with(|| {
                        nodes.push(at(key.0, key.1, key.2));
                        nodes.len() - 1
                    });
                }
                tets.extend(KUHN.iter().map(|t| t.map(|b| corner[b])));
            }
        }
    }
    if tets.is_empty() {
        bail!("the element size is too large for this part");
    }
    Ok(Mesh { nodes, tets })
}

type M3 = [[f64; 3]; 3];

fn inverse(m: M3) -> (M3, f64) {
    let c = [cross(m[1], m[2]), cross(m[2], m[0]), cross(m[0], m[1])];
    let det = dot(m[0], c[0]);
    let mut inv = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            inv[i][j] = c[j][i] / det;
        }
    }
    (inv, det)
}

/// Strain-displacement matrix (6 × 12) and volume of a tetrahedron.
fn strain_matrix(p: [P3; 4]) -> ([[f64; 12]; 6], f64) {
    // Rows of the edge matrix; its inverse gives the shape function gradients.
    let e = [sub(p[1], p[0]), sub(p[2], p[0]), sub(p[3], p[0])];
    let (inv, det) = inverse(e);
    // grad N_i (i = 1..3) is column i-1 of the inverse of the edge matrix with edges as rows.
    let mut grad = [[0.0; 3]; 4];
    for i in 0..3 {
        for d in 0..3 {
            grad[i + 1][d] = inv[d][i];
        }
    }
    grad[0] = [
        -(grad[1][0] + grad[2][0] + grad[3][0]),
        -(grad[1][1] + grad[2][1] + grad[3][1]),
        -(grad[1][2] + grad[2][2] + grad[3][2]),
    ];
    let mut b = [[0.0; 12]; 6];
    for (n, g) in grad.iter().enumerate() {
        let c = 3 * n;
        b[0][c] = g[0];
        b[1][c + 1] = g[1];
        b[2][c + 2] = g[2];
        b[3][c + 1] = g[2];
        b[3][c + 2] = g[1];
        b[4][c] = g[2];
        b[4][c + 2] = g[0];
        b[5][c] = g[1];
        b[5][c + 1] = g[0];
    }
    (b, det.abs() / 6.0)
}

fn elasticity(m: &Material) -> [[f64; 6]; 6] {
    let (e, v) = (m.youngs, m.poisson);
    let f = e / ((1.0 + v) * (1.0 - 2.0 * v));
    let mut d = [[0.0; 6]; 6];
    for i in 0..3 {
        for j in 0..3 {
            d[i][j] = f * if i == j { 1.0 - v } else { v };
        }
        d[i + 3][i + 3] = f * (1.0 - 2.0 * v) / 2.0;
    }
    d
}

/// Solves the study on a mesh of `surface` with elements of about `size` mm.
pub fn solve(surface: &PrintMesh, size: f64, study: &Study) -> Result<Result3> {
    let mesh = mesh(surface, size)?;
    let ndof = 3 * mesh.nodes.len();
    let d = elasticity(&study.material);
    ensure!(
        study.material.youngs > 0.0 && (0.0..0.5).contains(&study.material.poisson),
        "the material needs a positive modulus and a Poisson ratio below 0.5"
    );

    let fixed: Vec<bool> = mesh.nodes.iter().map(|&p| (study.fixed)(p)).collect();
    ensure!(
        fixed.iter().any(|&f| f),
        "no node of the part is fixed: the fixture selects nothing"
    );
    let mut force = vec![0.0; ndof];
    for (select, f) in &study.loads {
        let hit: Vec<usize> = (0..mesh.nodes.len()).filter(|&i| select(mesh.nodes[i])).collect();
        ensure!(!hit.is_empty(), "a load selects no node of the part");
        for &i in &hit {
            for c in 0..3 {
                force[3 * i + c] += f[c] / hit.len() as f64;
            }
        }
    }

    // Stiffness in rows: (column, value) pairs.
    let mut rows: Vec<HashMap<usize, f64>> = vec![HashMap::new(); ndof];
    let mut strains = Vec::with_capacity(mesh.tets.len());
    for tet in &mesh.tets {
        let (b, vol) = strain_matrix(tet.map(|i| mesh.nodes[i]));
        let mut db = [[0.0; 12]; 6];
        for i in 0..6 {
            for j in 0..12 {
                db[i][j] = (0..6).map(|k| d[i][k] * b[k][j]).sum();
            }
        }
        for a in 0..12 {
            for c in 0..12 {
                let k: f64 = (0..6).map(|r| b[r][a] * db[r][c]).sum::<f64>() * vol;
                *rows[3 * tet[a / 3] + a % 3]
                    .entry(3 * tet[c / 3] + c % 3)
                    .or_insert(0.0) += k;
            }
        }
        strains.push((b, db));
    }
    let rows: Vec<Vec<(usize, f64)>> = rows.into_iter().map(|r| r.into_iter().collect()).collect();
    let free: Vec<bool> = (0..ndof).map(|i| !fixed[i / 3]).collect();

    // Conjugate gradients on the free degrees of freedom, Jacobi preconditioned.
    let diag: Vec<f64> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| r.iter().find(|c| c.0 == i).map_or(1.0, |c| c.1))
        .collect();
    let apply = |x: &[f64]| -> Vec<f64> {
        (0..ndof)
            .map(|i| {
                if free[i] {
                    rows[i].iter().filter(|c| free[c.0]).map(|&(j, k)| k * x[j]).sum()
                } else {
                    0.0
                }
            })
            .collect()
    };
    let mut x = vec![0.0; ndof];
    let mut r: Vec<f64> = (0..ndof).map(|i| if free[i] { force[i] } else { 0.0 }).collect();
    let mut z: Vec<f64> = (0..ndof).map(|i| r[i] / diag[i]).collect();
    let mut p = z.clone();
    let mut rz: f64 = r.iter().zip(&z).map(|(a, b)| a * b).sum();
    let r0 = r.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-300);
    for _ in 0..20 * ndof.max(100) {
        if r.iter().map(|v| v * v).sum::<f64>().sqrt() < 1e-10 * r0 {
            break;
        }
        let ap = apply(&p);
        let alpha = rz / p.iter().zip(&ap).map(|(a, b)| a * b).sum::<f64>();
        for i in 0..ndof {
            x[i] += alpha * p[i];
            r[i] -= alpha * ap[i];
            z[i] = r[i] / diag[i];
        }
        let next: f64 = r.iter().zip(&z).map(|(a, b)| a * b).sum();
        let beta = next / rz;
        rz = next;
        for i in 0..ndof {
            p[i] = z[i] + beta * p[i];
        }
    }
    ensure!(
        r.iter().map(|v| v * v).sum::<f64>().sqrt() < 1e-6 * r0,
        "the solver did not converge: the part may not be fully held by its fixtures"
    );

    let von_mises = mesh
        .tets
        .iter()
        .zip(&strains)
        .map(|(tet, (_, db))| {
            let u: Vec<f64> = tet
                .iter()
                .flat_map(|&n| (0..3).map(move |c| 3 * n + c))
                .map(|i| x[i])
                .collect();
            let s: Vec<f64> = (0..6).map(|i| (0..12).map(|j| db[i][j] * u[j]).sum()).collect();
            let (a, b, c) = (s[0] - s[1], s[1] - s[2], s[2] - s[0]);
            (0.5 * (a * a + b * b + c * c) + 3.0 * (s[3] * s[3] + s[4] * s[4] + s[5] * s[5])).sqrt()
        })
        .collect();
    let displacement = (0..mesh.nodes.len())
        .map(|i| [x[3 * i], x[3 * i + 1], x[3 * i + 2]])
        .collect();
    Ok(Result3 {
        mesh,
        displacement,
        von_mises,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use threebcad_kernel::{mesher::print_mesh, operations::extrude_polygon};

    fn bar(l: f64, w: f64) -> PrintMesh {
        print_mesh(
            &extrude_polygon(&[[0.0, 0.0], [l, 0.0], [l, w], [0.0, w]], w).unwrap(),
            0.01,
        )
    }

    #[test]
    fn a_bar_in_tension_stretches_by_force_times_length_over_area_times_modulus() {
        // 40 × 10 × 10 mm steel, 1000 N: 10 MPa and 0.002 mm.
        let surface = bar(40.0, 10.0);
        let r = solve(
            &surface,
            2.5,
            &Study {
                material: Material::STEEL,
                fixed: &|p| p[0] < 1e-6,
                loads: vec![(&|p| p[0] > 40.0 - 1e-6, [1000.0, 0.0, 0.0])],
            },
        )
        .unwrap();
        let tip = r
            .mesh
            .nodes
            .iter()
            .zip(&r.displacement)
            .filter(|(p, _)| p[0] > 40.0 - 1e-6)
            .map(|(_, d)| d[0])
            .sum::<f64>()
            / r.mesh.nodes.iter().filter(|p| p[0] > 40.0 - 1e-6).count() as f64;
        assert!((tip - 0.002).abs() < 0.002 * 0.05, "tip {tip}");
        // Away from the clamp the stress is the force over the area.
        let mid: Vec<f64> = r
            .mesh
            .tets
            .iter()
            .zip(&r.von_mises)
            .filter(|(t, _)| t.iter().all(|&n| (r.mesh.nodes[n][0] - 25.0).abs() < 6.0))
            .map(|(_, v)| *v)
            .collect();
        let mean = mid.iter().sum::<f64>() / mid.len() as f64;
        assert!((mean - 10.0).abs() < 0.3, "mean stress {mean}");
        let ply = r.plot_ply();
        assert!(ply.starts_with("ply\n") && ply.contains("end_header"));
    }

    #[test]
    fn a_free_part_is_refused() {
        let e = solve(
            &bar(20.0, 10.0),
            5.0,
            &Study {
                material: Material::PLA,
                fixed: &|p| p[0] < -1.0,
                loads: vec![],
            },
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("fixed"), "{e}");
    }
}
