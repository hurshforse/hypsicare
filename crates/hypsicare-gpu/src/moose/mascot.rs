//! Hypsi in profile. Control points use the logo's 512-pixel coordinate system,
//! with a third coordinate for depth and two radii for each elliptical section.
use super::mesh::{Mesh, MeshQuality, MooseMeshes, Vertex, pack_color};
use glam::{Vec3, vec3};
use std::f32::consts::{PI, TAU};

type Section = [f32; 5];

const IVORY: u32 = 0xffebbb;
const HONEY: u32 = 0xffc557;
const INK: u32 = 0x08262b;
const JADE: u32 = 0x168c70;

fn rgb(c: u32) -> Vec3 {
    vec3((c >> 16) as f32, ((c >> 8) & 255) as f32, (c & 255) as f32) / 255.
}

fn world(p: Vec3) -> Vec3 {
    (p - vec3(244., 452., 0.)) * vec3(0.0083, -0.0063, 0.0075)
}

// Periodic rings. Use neighboring samples for normals so bent and tapering
// surfaces shade correctly even when the radii change faster than the spine.
fn surface(mesh: &mut Mesh, rows: usize, sides: usize, sample: impl Fn(f32, f32) -> (Vec3, Vec3)) {
    let base = mesh.vertices.len();
    for i in 0..=rows {
        for j in 0..sides {
            let (p, c) = sample(i as f32 / rows as f32, TAU * j as f32 / sides as f32);
            mesh.vertices.push(Vertex {
                pos: world(p).to_array(),
                normal: [0.; 3],
                color: pack_color(c, 1.),
                attr: 0.,
            });
        }
    }
    for i in 0..=rows {
        for j in 0..sides {
            let index = |r: usize, s: usize| base + r * sides + s % sides;
            let point = |r, s| Vec3::from(mesh.vertices[index(r, s)].pos);
            let a = index(i, j);
            let b = index(i, j + 1);
            let du = point((i + 1).min(rows), j) - point(i.saturating_sub(1), j);
            let dv = point(i, j + 1) - point(i, j + sides - 1);
            let n = du.cross(dv).try_normalize().unwrap_or(Vec3::Y);
            mesh.vertices[a].normal = n.to_array();
            if i < rows {
                let [a, b, c, d] = [a, b, a + sides, b + sides].map(|v| v as u32);
                mesh.indices.extend([a, c, b, b, c, d]);
            }
        }
    }
}

fn section(path: &[Section], u: f32) -> Section {
    let last = path.len() - 1;
    let u = u.clamp(0., last as f32);
    let i = (u as usize).min(last - 1);
    let t = u - i as f32;
    let [a, b, c, d] = [i.saturating_sub(1), i, i + 1, (i + 2).min(last)].map(|j| path[j]);
    std::array::from_fn(|k| {
        let (p, q, r, s) = (a[k], b[k], c[k], d[k]);
        q + 0.5 * t * ((r - p) + t * ((2. * p - 5. * q + 4. * r - s) + t * (3. * (q - r) + s - p)))
    })
}

fn skin(path: &[Section], u: f32, v: f32, lift: f32) -> Vec3 {
    let [x, y, z, w, h] = section(path, u);
    let [a, b] = [u - 0.01, u + 0.01].map(|t| section(path, t));
    let lateral = vec3(a[1] - b[1], b[0] - a[0], 0.).normalize_or_zero();
    vec3(x, y, z) + lateral * (w.max(0.03) + lift) * v.cos() + Vec3::Z * (h.max(0.03) + lift) * v.sin()
}

fn loft(m: &mut Mesh, path: &[Section], paint: impl Fn(f32, f32) -> Vec3) {
    let n = path.len() - 1;
    surface(m, n * 6, if n > 5 { 48 } else { 20 }, |t, v| {
        let u = t * n as f32;
        (skin(path, u, v, 0.), paint(u, v.cos()))
    });
}

fn tube(m: &mut Mesh, path: &[Section], c: u32) {
    loft(m, path, |_, side| rgb(c) * (0.92 + side * 0.08));
}

fn oval(m: &mut Mesh, p: Vec3, r: Vec3, c: u32) {
    surface(m, 14, 24, |t, v| {
        let a = (t - 0.5) * (PI - 0.002);
        (p + r * vec3(a.sin(), a.cos() * v.cos(), a.cos() * v.sin()), rgb(c))
    });
}

// A feather's curved midrib stands proud of its two vanes. Narrow the
// trailing end progressively, with a darker root under the preceding row.
fn vane(
    m: &mut Mesh,
    detail: MeshQuality,
    spine: impl Fn(f32) -> Vec3,
    normal: impl Fn(f32) -> Vec3,
    width: f32,
    c: u32,
) {
    let (rows, sides) = match detail {
        MeshQuality::Low => (16, 16),
        MeshQuality::Medium => (24, 20),
        MeshQuality::High => (36, 28),
        MeshQuality::Ultra => (56, 36),
    };
    let base = m.vertices.len();
    surface(m, rows, sides, |t, v| {
        let v = -v;
        let tangent = (spine((t + 0.01).min(1.)) - spine((t - 0.01).max(0.))).normalize_or_zero();
        let across = normal(t).cross(tangent).normalize_or_zero();
        let out = tangent.cross(across);
        let w = width * (0.003 + (PI * t).sin().max(0.).sqrt() * (1.32 - 0.95 * t));
        let x = v.cos().abs();
        let ridge = (1. - x).powi(3);
        // The vane splits along the outer edge. Offset the two webs so the
        // notches do not line up like teeth on a comb.
        let phase = 2. * PI * (t * 9. + v.cos() * 0.31 + width * 0.43);
        let notch = phase.cos().max(0.).powi(6) * x.powi(6);
        let rib = 0.095 * (-x * x * 180.).exp();
        let p = spine(t)
            + w * (across * v.cos() * (1. - 0.11 * notch)
                + out * ((0.19 + rib) * v.sin() + 0.20 * ridge + 0.055 * (1. - x)));
        (p, rgb(c) * (0.61 + 0.42 * t + 0.13 * ridge - 0.095 * notch))
    });
    // Keep the vertex stride unchanged. Alpha carries the transverse coordinate,
    // attr stores 1 + distance along the shaft (zero denotes unfeathered skin).
    for (i, vertex) in m.vertices[base..].iter_mut().enumerate() {
        vertex.attr = 1. + (i / sides) as f32 / rows as f32;
        let across = (TAU * (i % sides) as f32 / sides as f32).cos();
        let a = ((across + 1.) * 127.5).round() as u32;
        vertex.color = (vertex.color & 0x00ff_ffff) | (a << 24);
    }
}

fn plume(
    m: &mut Mesh,
    detail: MeshQuality,
    path: &[Section],
    [start, end]: [f32; 2],
    angle: f32,
    drift: f32,
    width: f32,
    c: u32,
) {
    let at = |t: f32, l: f32| skin(path, start + (end - start) * t, angle + drift * t, l);
    vane(m, detail, |t| at(t, width * (0.64 * t - 0.16)), |t| at(t, 1.) - at(t, 0.), width, c);
}

fn tuft(m: &mut Mesh, a: Vec3, b: Vec3, bend: f32, width: f32, c: u32) {
    let d = b - a;
    let lateral = vec3(-d.y, d.x, 0.).normalize_or_zero();
    vane(m, MeshQuality::Low, |t| a.lerp(b, t) + lateral * (4. * t * (1. - t) * bend), |_| Vec3::Z, width, c);
}

fn plumage(m: &mut Mesh, detail: MeshQuality) {
    let back = &[
        [419., 206., 0., 1., 1.],
        [402., 213., 0., 38., 35.],
        [374., 224., 0., 52., 48.],
        [330., 251., 0., 64., 57.],
        [286., 273., 0., 59., 56.],
        [244., 290., 0., 39., 38.],
        [195., 322., 0., 35., 31.],
        [145., 347., 0., 33., 25.],
        [93., 361., 0., 31., 18.],
        [50., 378., 0., 22., 12.],
        [22., 407., 0., 0., 0.],
    ];
    loft(m, back, |u, v| {
        if v < -0.38 && u < 6.5 { rgb(IVORY) * (0.72 - 0.26 * v) } else { rgb(0x07584c).lerp(rgb(0x23ac88), v.max(0.)) }
    });
    for i in 0..12 {
        let start = 1.05 + i as f32 * 0.64;
        for j in -4i32..=4 {
            let a = j as f32 * 0.42 + if i % 2 == 0 { 0.09 } else { -0.09 };
            let c = match j.abs() {
                0 => 0x52dca6,
                1 => 0x2bb88c,
                2 => 0x109577,
                3 => 0x087664,
                _ => 0x046356,
            };
            let w = section(back, start + 0.5)[3] * 0.30;
            plume(m, detail, back, [start, start + 1.38], a, j as f32 * 0.075, w, c);
        }
    }
    for (y, b) in [(383., -8.), (404., -6.), (421., 0.), (432., 6.)] {
        tuft(m, vec3(93., 350., 0.), vec3(12. + (y - 383.) * 0.4, y, 0.), b, 16., JADE);
    }
    let neck = &[
        [410., 81., 0., 15., 17.],
        [396., 100., 0., 32., 31.],
        [395., 123., 0., 25., 28.],
        [407., 150., 0., 25., 29.],
        [411., 179., 0., 31., 33.],
        [404., 207., 0., 36., 34.],
        [387., 230., 0., 32., 29.],
        [369., 244., 0., 0., 0.],
    ];
    loft(m, neck, |_, v| if v < -0.12 { rgb(IVORY) } else { rgb(0x08745f) });
    for i in 0..6 {
        let u = 0.8 + i as f32 * 0.8;
        for j in -6i32..=6 {
            let a = j as f32 * 0.5 + 0.07 * (i % 2) as f32;
            let c = match j.abs() {
                0 | 1 => 0x148f79,
                2 => 0x066858,
                3 => 0x51b67a,
                4 => 0xffdfa1,
                _ => 0xffefc6,
            };
            plume(m, detail, neck, [u, u + 1.25], a, 0.22 * a.sin(), 10., c);
        }
    }
    for s in [-1., 1.] {
        for (x, y, z) in [(374., 182., 31.), (365., 178., 25.), (351., 179., 24.)] {
            tuft(m, vec3(x, y, s * z), vec3(x - 62., y + 13., s * (z + 10.)), 5., 6., HONEY);
        }
    }
}

fn head(body: &mut Mesh, m: &mut Mesh) {
    let skull = &[
        [369., 91., 0., 0., 0.],
        [389., 85., 0., 24., 25.],
        [413., 82., 0., 25., 27.],
        [433., 82., 0., 22., 21.],
        [453., 86., 0., 15., 14.],
        [466., 90., 0., 10., 9.],
        [473., 95., 0., 0., 0.],
    ];
    loft(m, skull, |u, v| {
        if u > 4.5 {
            rgb(0xb5a18a)
        } else if v > 0.61 {
            rgb(IVORY)
        } else {
            rgb(0x0d7471).lerp(rgb(0x29b59a), (-v).max(0.))
        }
    });
    for (x, y, b) in [(383., 33., 5.), (356., 42., -2.), (345., 60., -7.)] {
        tuft(m, vec3(420., 67., 0.), vec3(x, y, 0.), b, 7., HONEY);
    }
    for s in [-1., 1.] {
        for (i, c) in [0x36c7a2, 0x149087, 0x11716a, 0x09615b, 0x219b74].into_iter().enumerate() {
            let f = i as f32;
            tuft(
                body,
                vec3(415., 62. + 8. * f, s * (12. + 3. * f)),
                vec3(356. + f * 1.1, 86. + 11. * f, s * 13.),
                5.,
                11.,
                c,
            );
        }
        for i in 0..3 {
            let f = i as f32;
            tuft(
                body,
                vec3(436., 91. + 3. * f, s * 18.),
                vec3(388. + 6. * f, 101. + 5. * f, s * 24.),
                4.,
                7.,
                0x42b762,
            );
        }
        tube(
            m,
            &[
                [426., 94., s * 19., 0., 0.],
                [448., 92., s * 16., 1.4, 1.4],
                [463., 92., s * 11., 1.3, 1.3],
                [472., 96., s * 2., 0., 0.],
            ],
            INK,
        );
        oval(m, vec3(464., 84., s * 9.), vec3(2.9, 1.8, 1.4), INK);
        for (x, y, z, w, h, d, c) in [
            (424., 78., 24., 12., 10., 4., INK),
            (424., 78., 26., 9., 8.5, 4., 0xfca827),
            (425., 77., 29., 5.7, 6.4, 3., 0x180f11),
            (427., 74., 32., 2.3, 2.3, 0.9, 0xfffdf0),
            (422., 80., 32., 0.95, 0.95, 0.6, 0xffee96),
        ] {
            oval(m, vec3(x, y, s * z), vec3(w, h, d), c);
        }
        tube(
            m,
            &[
                [384., 79., s * 24., 0., 0.],
                [409., 69., s * 26., 3.8, 3.],
                [426., 67., s * 26., 3., 3.],
                [442., 77., s * 20., 0., 0.],
            ],
            IVORY,
        );
    }
}

fn limbs(body: &mut Mesh, m: &mut Mesh, s: f32, detail: MeshQuality) {
    let dx = if s > 0. { 0. } else { 98. };
    let z = s * 41.;
    let k = if s > 0. { 0. } else { -3. };
    let thigh = &[
        [294. + dx * 0.21, 222., z, 0., 0.],
        [290. + dx * 0.35, 255., z, 36., 31.],
        [295. + dx * 0.59, 299., z, 44., 37.],
        [295. + dx * 0.72, 330., z, 29., 27.],
        [263. + dx * 0.92, 361., z, 16., 16.],
        [241. + dx, 389., z, 13., 11.],
        [238. + dx, 398., z, 0., 0.],
    ];
    loft(body, thigh, |_, v| rgb(if v > 0.53 { 0xb8ca8c } else { 0x127357 }));
    for i in 0..3 {
        for j in -4i32..=4 {
            let u = 0.62 + i as f32 * 0.75;
            let angle = s * (1.65 + j as f32 * 0.36 + 0.11 * (i % 2) as f32);
            plume(body, detail, thigh, [u, u + 1.47], angle, -0.26 * s, 12., if j > 1 { 0x097462 } else { 0x239065 });
        }
    }
    let foot = 232. + dx * 1.44;
    let scale = 0x948564;
    tube(
        m,
        &[
            [244. + dx, 375., z, 0., 0.],
            [241. + dx, 389., z, 12., 11.],
            [(241. + dx + foot) * 0.5, 410. + k, z, 8., 8.],
            [foot, 432. + k, z, 13., 12.],
            [foot, 447. + k, z, 0., 0.],
        ],
        scale,
    );
    for i in -1..=1 {
        let f = i as f32;
        let x = foot
            + if i == 0 {
                36.
            } else if i > 0 {
                22.
            } else {
                44.
            };
        let depth = z + f * 15.;
        tube(
            m,
            &[
                [foot - 9., 430. + k, z, 0., 0.],
                [foot, 437. + k, z + f * 6., 9., 7.],
                [foot + 13., 442. + k, depth, 7., 6.],
                [x, 443. + k, depth, 5., 5.],
                [x + 4., 445. + k, depth, 0., 0.],
            ],
            scale,
        );
        tube(
            m,
            &[
                [x - 4., 444. + k, depth, 0., 0.],
                [x, 442. + k, depth, 5., 5.],
                [x + 7., 444. + k, depth, 3., 3.],
                [x + 11., 450. + k, depth, 0., 0.],
            ],
            0xeed8ae,
        );
    }
    let x = dx * 0.32;
    let z = s * 44.;
    tube(
        body,
        &[
            [391. + x * 0.3, 195., z, 0., 0.],
            [388. + x * 0.36, 217., z, 16., 15.],
            [368. + x, 249., z, 12., 11.],
            [384. + x, 258., z, 11., 10.],
            [410. + x, 274., z, 6., 6.],
            [416. + x, 279., z, 0., 0.],
        ],
        JADE,
    );
    for i in -1..=1 {
        let f = i as f32;
        let x = 410. + x + f * 4.;
        let z = z + f * 4.;
        tube(
            m,
            &[
                [x - 6., 269., z, 0., 0.],
                [x, 275., z, 4., 4.],
                [x + 6., 288., z, 3., 3.],
                [x + 5., 294., z, 2., 2.],
                [x - 1., 303., z, 0., 0.],
            ],
            0xb4aa83,
        );
    }
    for i in 0..3 {
        let f = i as f32;
        tuft(
            body,
            vec3(400. + x * 0.3 - f * 6., 190., z),
            vec3(400. + x * 0.3 - f * 12., 214. + f * 3., z + s * 14.),
            -5.,
            7.,
            HONEY,
        );
    }
}

/// Generates the feathered mascot and its smooth details separately.
#[must_use]
pub(super) fn meshes(detail: MeshQuality) -> MooseMeshes {
    let mut model = MooseMeshes::default();
    let body = &mut model.body;
    let details = &mut model.antlers;
    plumage(body, detail);
    head(body, details);
    for s in [-1., 1.] {
        limbs(body, details, s, detail);
    }
    model
}
