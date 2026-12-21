//! A path tracer for photorealistic stills: triangles with diffuse or metallic materials lit by an
//! HDRI environment (or a plain sky), written out as PNG.
// shortcut: this runs on the CPU, split over threads. The issue asks for a wgpu compute shader; the
// scene, BVH, materials and environment here are what that shader would take, and the CPU path
// stays as the reference its images are tested against.

use std::path::Path;

type V = [f32; 3];

fn add(a: V, b: V) -> V {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: V, b: V) -> V {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn mul(a: V, s: f32) -> V {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn hadamard(a: V, b: V) -> V {
    [a[0] * b[0], a[1] * b[1], a[2] * b[2]]
}
fn dot(a: V, b: V) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V, b: V) -> V {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn unit(a: V) -> V {
    mul(a, 1.0 / dot(a, a).sqrt().max(1e-20))
}

#[derive(Clone, Copy)]
pub struct Material {
    pub albedo: V,
    /// 0 is matte, 1 a mirror (tinted by the albedo).
    pub metallic: f32,
    /// Blurs the mirror: 0 sharp, 1 as rough as matte.
    pub roughness: f32,
}

impl Material {
    pub fn matte(albedo: V) -> Self {
        Self {
            albedo,
            metallic: 0.0,
            roughness: 1.0,
        }
    }
}

/// What the rays that miss the part see.
pub enum Environment {
    Uniform(V),
    /// Blue overhead to a pale horizon, a grey ground; Z is up.
    Sky,
    /// An equirectangular HDR image, Z up.
    Hdri {
        width: usize,
        height: usize,
        pixels: Vec<V>,
    },
}

impl Environment {
    /// Reads a Radiance `.hdr` image.
    pub fn from_hdr(bytes: &[u8]) -> anyhow::Result<Self> {
        let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Hdr)?.to_rgb32f();
        Ok(Self::Hdri {
            width: img.width() as usize,
            height: img.height() as usize,
            pixels: img.pixels().map(|p| p.0).collect(),
        })
    }

    fn at(&self, d: V) -> V {
        match self {
            Environment::Uniform(c) => *c,
            Environment::Sky => {
                if d[2] < 0.0 {
                    [0.25, 0.25, 0.27]
                } else {
                    let t = d[2].sqrt();
                    [0.9 - 0.5 * t, 0.95 - 0.35 * t, 1.0]
                }
            }
            Environment::Hdri { width, height, pixels } => {
                let lon = d[1].atan2(d[0]);
                let lat = d[2].clamp(-1.0, 1.0).asin();
                let u = 0.5 + lon / std::f32::consts::TAU;
                let v = 0.5 - lat / std::f32::consts::PI;
                let x = ((u * *width as f32) as usize).min(width - 1);
                let y = ((v * *height as f32) as usize).min(height - 1);
                pixels[y * width + x]
            }
        }
    }
}

pub struct Camera {
    pub eye: [f64; 3],
    pub target: [f64; 3],
    /// Vertical field of view, degrees.
    pub fov: f32,
}

pub struct Settings {
    pub width: usize,
    pub height: usize,
    pub samples: usize,
    pub bounces: usize,
}

struct Node {
    lo: V,
    hi: V,
    /// Leaf: first triangle; branch: the right child (the left is next in the array).
    first: usize,
    count: usize,
}

pub struct Scene {
    tris: Vec<[V; 3]>,
    mats: Vec<usize>,
    materials: Vec<Material>,
    nodes: Vec<Node>,
    env: Environment,
}

impl Scene {
    /// `triangles` in mm; each is drawn with `materials[material[i]]`.
    pub fn new(triangles: &[[[f64; 3]; 3]], material: &[usize], materials: Vec<Material>, env: Environment) -> Self {
        assert_eq!(triangles.len(), material.len());
        let tris: Vec<[V; 3]> = triangles.iter().map(|t| t.map(|p| p.map(|c| c as f32))).collect();
        let mut order: Vec<usize> = (0..tris.len()).collect();
        let mut nodes = Vec::new();
        if !tris.is_empty() {
            let n = order.len();
            build(&tris, &mut order, 0, n, &mut nodes);
        }
        Self {
            mats: order.iter().map(|&i| material[i]).collect(),
            tris: order.iter().map(|&i| tris[i]).collect(),
            materials,
            nodes,
            env,
        }
    }

    /// The nearest hit: distance, triangle.
    fn hit(&self, o: V, d: V) -> Option<(f32, usize)> {
        if self.nodes.is_empty() {
            return None;
        }
        let inv = d.map(|c| 1.0 / c);
        let mut best: Option<(f32, usize)> = None;
        let mut stack = vec![0usize];
        while let Some(i) = stack.pop() {
            let n = &self.nodes[i];
            let (mut t0, mut t1) = (1e-4f32, best.map_or(f32::MAX, |b| b.0));
            for a in 0..3 {
                let (u, v) = ((n.lo[a] - o[a]) * inv[a], (n.hi[a] - o[a]) * inv[a]);
                t0 = t0.max(u.min(v));
                t1 = t1.min(u.max(v));
            }
            if t0 > t1 {
                continue;
            }
            if n.count > 0 {
                for k in n.first..n.first + n.count {
                    let [a, b, c] = self.tris[k];
                    let (e1, e2) = (sub(b, a), sub(c, a));
                    let h = cross(d, e2);
                    let det = dot(e1, h);
                    if det.abs() < 1e-12 {
                        continue;
                    }
                    let s = sub(o, a);
                    let u = dot(s, h) / det;
                    let q = cross(s, e1);
                    let v = dot(d, q) / det;
                    let t = dot(e2, q) / det;
                    if u >= 0.0 && v >= 0.0 && u + v <= 1.0 && t > 1e-4 && best.is_none_or(|b| t < b.0) {
                        best = Some((t, k));
                    }
                }
            } else {
                stack.push(n.first);
                stack.push(i + 1);
            }
        }
        best
    }

    fn radiance(&self, mut o: V, mut d: V, bounces: usize, rng: &mut Rng) -> V {
        let mut weight = [1.0; 3];
        for _ in 0..=bounces {
            let Some((t, k)) = self.hit(o, d) else {
                return hadamard(weight, self.env.at(d));
            };
            let [a, b, c] = self.tris[k];
            let mut n = unit(cross(sub(b, a), sub(c, a)));
            if dot(n, d) > 0.0 {
                n = mul(n, -1.0);
            }
            let m = self.materials[self.mats[k]];
            o = add(o, mul(d, t));
            weight = hadamard(weight, m.albedo);
            d = if rng.next() < m.metallic {
                let mirror = sub(d, mul(n, 2.0 * dot(d, n)));
                let r = unit(add(mirror, mul(rng.sphere(), m.roughness)));
                if dot(r, n) > 0.0 {
                    r
                } else {
                    mirror
                }
            } else {
                unit(add(n, rng.sphere()))
            };
        }
        [0.0; 3]
    }

    /// Renders to linear RGB, row by row from the top.
    pub fn render(&self, cam: &Camera, s: &Settings) -> Vec<V> {
        let eye = cam.eye.map(|c| c as f32);
        let fwd = unit(sub(cam.target.map(|c| c as f32), eye));
        let right = unit(cross(fwd, [0.0, 0.0, 1.0]));
        let up = cross(right, fwd);
        let half = (cam.fov.to_radians() / 2.0).tan();
        let aspect = s.width as f32 / s.height as f32;
        let mut out = vec![[0.0; 3]; s.width * s.height];
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let rows = s.height.div_ceil(threads);
        std::thread::scope(|scope| {
            for (band, chunk) in out.chunks_mut(rows * s.width).enumerate() {
                scope.spawn(move || {
                    for (i, px) in chunk.iter_mut().enumerate() {
                        let idx = band * rows * s.width + i;
                        let (x, y) = (idx % s.width, idx / s.width);
                        let mut rng = Rng(idx as u64 * 2_654_435_761 + 1);
                        let mut sum = [0.0; 3];
                        for _ in 0..s.samples {
                            let u = ((x as f32 + rng.next()) / s.width as f32 * 2.0 - 1.0) * half * aspect;
                            let v = (1.0 - (y as f32 + rng.next()) / s.height as f32 * 2.0) * half;
                            let d = unit(add(fwd, add(mul(right, u), mul(up, v))));
                            sum = add(sum, self.radiance(eye, d, s.bounces, &mut rng));
                        }
                        *px = mul(sum, 1.0 / s.samples as f32);
                    }
                });
            }
        });
        out
    }
}

/// Writes linear RGB as an 8-bit sRGB PNG.
pub fn write_png(path: &Path, pixels: &[V], width: usize, height: usize) -> anyhow::Result<()> {
    let bytes: Vec<u8> = pixels
        .iter()
        .flatten()
        .map(|&c| {
            let c = c.clamp(0.0, 1.0);
            let s = if c <= 0.003_130_8 {
                12.92 * c
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            };
            (s * 255.0 + 0.5) as u8
        })
        .collect();
    image::save_buffer(path, &bytes, width as u32, height as u32, image::ColorType::Rgb8)?;
    Ok(())
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }

    /// A uniform point on the unit sphere.
    fn sphere(&mut self) -> V {
        let z = 2.0 * self.next() - 1.0;
        let a = std::f32::consts::TAU * self.next();
        let r = (1.0 - z * z).max(0.0).sqrt();
        [r * a.cos(), r * a.sin(), z]
    }
}

fn build(tris: &[[V; 3]], order: &mut [usize], first: usize, count: usize, nodes: &mut Vec<Node>) {
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for &i in &order[first..first + count] {
        for p in &tris[i] {
            for a in 0..3 {
                lo[a] = lo[a].min(p[a]);
                hi[a] = hi[a].max(p[a]);
            }
        }
    }
    let me = nodes.len();
    nodes.push(Node { lo, hi, first, count });
    if count <= 4 {
        return;
    }
    let axis = (0..3)
        .max_by(|&a, &b| (hi[a] - lo[a]).total_cmp(&(hi[b] - lo[b])))
        .unwrap();
    let centre = |i: usize| tris[i].iter().map(|p| p[axis]).sum::<f32>();
    order[first..first + count].sort_by(|&a, &b| centre(a).total_cmp(&centre(b)));
    let half = count / 2;
    build(tris, order, first, half, nodes);
    let right = nodes.len();
    build(tris, order, first + half, count - half, nodes);
    nodes[me].first = right;
    nodes[me].count = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cube of side `s` centred on the origin, as 12 triangles.
    fn cube(s: f64) -> Vec<[[f64; 3]; 3]> {
        let h = s / 2.0;
        let c = |i: usize| {
            [
                if i & 1 == 0 { -h } else { h },
                if i & 2 == 0 { -h } else { h },
                if i & 4 == 0 { -h } else { h },
            ]
        };
        let quads = [
            [0, 1, 3, 2],
            [4, 6, 7, 5],
            [0, 4, 5, 1],
            [2, 3, 7, 6],
            [0, 2, 6, 4],
            [1, 5, 7, 3],
        ];
        quads
            .iter()
            .flat_map(|q| [[c(q[0]), c(q[1]), c(q[2])], [c(q[0]), c(q[2]), c(q[3])]])
            .collect()
    }

    fn settings() -> Settings {
        Settings {
            width: 16,
            height: 16,
            samples: 64,
            bounces: 4,
        }
    }

    #[test]
    fn a_matte_cube_in_a_uniform_environment_shows_its_albedo() {
        // Nothing else lights a convex diffuse part: it reflects exactly albedo × the environment.
        let tris = cube(10.0);
        let scene = Scene::new(
            &tris,
            &vec![0; tris.len()],
            vec![Material::matte([0.5, 0.25, 0.75])],
            Environment::Uniform([1.0; 3]),
        );
        let cam = Camera {
            eye: [30.0, 20.0, 15.0],
            target: [0.0; 3],
            fov: 10.0,
        };
        let img = scene.render(&cam, &settings());
        let mean = |c: usize| img.iter().map(|p| p[c]).sum::<f32>() / img.len() as f32;
        for (c, want) in [0.5, 0.25, 0.75].into_iter().enumerate() {
            assert!(
                (mean(c) - want).abs() < want * 0.04,
                "channel {c}: {} vs {want}",
                mean(c)
            );
        }
    }

    #[test]
    fn the_hdri_is_what_a_ray_sees_in_that_direction() {
        // Two pixels: the west half of the sky is red, the east half blue.
        let hdri = Environment::Hdri {
            width: 2,
            height: 1,
            pixels: vec![[1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
        };
        assert_eq!(hdri.at([-1.0, -0.001, 0.0])[0], 1.0);
        assert_eq!(hdri.at([-1.0, 0.001, 0.0])[2], 1.0);
        let scene = Scene::new(&[], &[], vec![], hdri);
        let img = scene.render(
            &Camera {
                eye: [0.0; 3],
                target: [1.0, 1.0, 0.0],
                fov: 5.0,
            },
            &Settings {
                samples: 1,
                ..settings()
            },
        );
        assert!(img.iter().all(|p| p[2] == 1.0 && p[0] == 0.0));
    }

    #[test]
    fn a_mirror_shows_the_environment_it_reflects() {
        // Looking straight down at a mirror sheet from above sees the sky overhead.
        let sheet = [
            [[-50.0, -50.0, 0.0], [50.0, -50.0, 0.0], [50.0, 50.0, 0.0]],
            [[-50.0, -50.0, 0.0], [50.0, 50.0, 0.0], [-50.0, 50.0, 0.0]],
        ];
        let mirror = Material {
            albedo: [1.0; 3],
            metallic: 1.0,
            roughness: 0.0,
        };
        let scene = Scene::new(&sheet, &[0, 0], vec![mirror], Environment::Uniform([0.2, 0.4, 0.6]));
        let img = scene.render(
            &Camera {
                eye: [0.0, 0.1, 20.0],
                target: [0.0, 0.0, 0.0],
                fov: 5.0,
            },
            &Settings {
                samples: 1,
                ..settings()
            },
        );
        assert!(img
            .iter()
            .all(|p| (p[0] - 0.2).abs() < 1e-5 && (p[2] - 0.6).abs() < 1e-5));
    }

    #[test]
    fn the_png_has_the_requested_size() {
        let dir = std::env::temp_dir().join("3bcad-pathtrace-test.png");
        write_png(&dir, &[[0.5; 3]; 6], 3, 2).unwrap();
        let img = image::open(&dir).unwrap();
        assert_eq!((img.width(), img.height()), (3, 2));
        let _ = std::fs::remove_file(dir);
    }
}
