//! HandleAdornments, Handles and ArcHandles drawn over the 3D view while
//! playing (the scripts hit-test them in crates/mobilestudio-engine/src/domains/gui_input.luau, with
//! the same geometry): boxes / images / pyramids / cylinders / cones as
//! their faces, spheres as discs, lines as segments, in Color3 at
//! Transparency; Handles a sphere per face (half size + 2 studs out);
//! ArcHandles three rings of radius |half size| + 2 with two spheres each,
//! X red, Y green, Z blue (Studio's look, an offline Studio screenshot 2026-11-08).
//! Drawn over the world without depth (Studio draws AlwaysOnTop ones so;
//! the others it depth-tests).

use egui::{Pos2, Shape, Stroke};
use glam::{Mat3, Vec3};

use super::*;
use rustudio_core::math::Xform;
use rustudio_render::scene::{enum_u32, vec3_of, xform_of};

const HANDLE_R: f32 = 0.55;

pub(super) fn is_adornment(class: &str) -> bool {
    doc::is_a(class, "HandleAdornment")
        || doc::is_a(class, "HandlesBase")
        || matches!(class, "SelectionBox" | "SelectionSphere" | "SurfaceSelection")
}

fn adornee(d: &Document, a: Ref) -> Option<(Xform, Vec3)> {
    let ad = match d.prop(a, "Adornee") {
        Some(Variant::Ref(r)) if r.is_some() && d.exists(r) => r,
        _ => {
            let p = d.dom.get_by_ref(a)?.parent();
            if p.is_some() && d.exists(p) { p } else { return None }
        }
    };
    let class = d.class_of(ad)?;
    if class == "Terrain" {
        return Some((
            Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY },
            vec3_of(d.prop(ad, "Size")).unwrap_or(Vec3::ZERO),
        ));
    }
    if class == "Bone" {
        return Some((rustudio_core::attachment::world(d, ad, true)?, Vec3::ZERO));
    }
    if doc::is_a(&class, "Attachment") {
        return Some((rustudio_core::attachment::world(d, ad, false)?, Vec3::ZERO));
    }
    if doc::is_a(&class, "BasePart") {
        return Some((xform_of(d, ad)?, vec3_of(d.prop(ad, "Size")).unwrap_or(Vec3::ONE)));
    }
    if class == "Model" {
        let rot = match d.prop(ad, "PrimaryPart") {
            Some(Variant::Ref(pp)) if pp.is_some() && d.exists(pp) => {
                xform_of(d, pp).map(|x| x.rot).unwrap_or(Mat3::IDENTITY)
            }
            _ => Mat3::IDENTITY,
        };
        let inv_rot = rot.transpose();
        let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
        for r in d.subtree(ad) {
            if d.class_of(r).is_some_and(|c| doc::is_a(&c, "BasePart")) {
                if let (Some(x), Some(s)) = (xform_of(d, r), vec3_of(d.prop(r, "Size"))) {
                    let p = inv_rot * x.pos;
                    let rel = inv_rot * x.rot;
                    let e = rel.x_axis.abs() * (s.x * 0.5)
                        + rel.y_axis.abs() * (s.y * 0.5)
                        + rel.z_axis.abs() * (s.z * 0.5);
                    lo = lo.min(p - e);
                    hi = hi.max(p + e);
                }
            }
        }
        if lo.x <= hi.x {
            return Some((Xform { pos: rot * ((lo + hi) * 0.5), rot }, hi - lo));
        }
    }
    None
}

fn is_always_on_top(d: &Document, a: Ref) -> bool {
    if boolp(d, a, "AlwaysOnTop", false) {
        return true;
    }
    static ALWAYS_VAL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let always_val = *ALWAYS_VAL.get_or_init(|| {
        doc::enum_item_by_name("AdornShading", "AlwaysOnTop")
            .map(|(_, v)| v)
            .unwrap_or(4)
    });
    enum_u32(d.prop(a, "Shading")) == Some(always_val)
}

fn then(a: &Xform, b: &Xform) -> Xform {
    Xform { pos: a.apply(b.pos), rot: a.rot * b.rot }
}

impl Gui {
    /// Journal-maintained list of active 3D adornment instances (Workspace + CoreGui).
    pub fn adorn_refs(&self) -> &std::collections::HashSet<Ref> {
        &self.adorn_roots
    }

    /// Adornments the scripts made, under the LocalPlayer's PlayerGui and in
    /// Workspace (found with `sync_roots`' scan: `adorn_roots`).
    pub(super) fn draw_adornments(&mut self, d: &Document, cam: &Camera, rect: Rect, painter: &egui::Painter) {
        let mut list: Vec<Ref> = self.adorn_roots.iter().copied().filter(|r| d.exists(*r)).collect();
        // The LocalPlayer's PlayerGui's, in tree order (`sync_roots` keeps
        // the set from the journal; the order is found again when it changes).
        if !self.adorn_pg.is_empty() {
            if self.adorn_pg_order.is_none() {
                self.adorn_pg_order = Some(match self.adorn_pg_of {
                    Some(pg) => d.subtree(pg).into_iter().filter(|r| self.adorn_pg.contains(r)).collect(),
                    None => Vec::new(),
                });
            }
            list.extend(self.adorn_pg_order.iter().flatten().copied().filter(|r| d.exists(*r)));
        }
        list.sort_by_key(|&a| (is_always_on_top(d, a), num(d, a, "ZIndex", 0.0) as i32));
        let proj = |p: Vec3| cam.project(rect, p);
        for a in list {
            let Some(class) = d.class_of(a) else { continue };
            if !boolp(d, a, "Visible", true) {
                continue;
            }
            let Some((cf, size)) = adornee(d, a) else { continue };
            let default_rgb = [13.0 / 255.0, 105.0 / 255.0, 172.0 / 255.0];
            let rgb = color(d, a, "Color3", default_rgb);
            let alpha = (1.0 - num(d, a, "Transparency", 0.0)).clamp(0.0, 1.0);
            let col = rgba(rgb, alpha);
            let sphere = |c: Vec3, r: f32, colour: Color32| {
                if let Some(p) = proj(c) {
                    let px = r / cam.world_per_px(rect, c);
                    painter.circle_filled(p, px, colour);
                }
            };
            let draw_box = |frame: &Xform, s: Vec3, off: Vec3, colour: Color32| {
                let h = s * 0.5;
                let c = |x: f32, y: f32, z: f32| frame.apply(off + Vec3::new(x * h.x, y * h.y, z * h.z));
                let quads = [
                    [c(1., -1., -1.), c(1., 1., -1.), c(1., 1., 1.), c(1., -1., 1.)],
                    [c(-1., -1., -1.), c(-1., -1., 1.), c(-1., 1., 1.), c(-1., 1., -1.)],
                    [c(-1., 1., -1.), c(-1., 1., 1.), c(1., 1., 1.), c(1., 1., -1.)],
                    [c(-1., -1., -1.), c(1., -1., -1.), c(1., -1., 1.), c(-1., -1., 1.)],
                    [c(-1., -1., 1.), c(1., -1., 1.), c(1., 1., 1.), c(-1., 1., 1.)],
                    [c(-1., -1., -1.), c(-1., 1., -1.), c(1., 1., -1.), c(1., -1., -1.)],
                ];
                // Faces turned to the camera, far first.
                let mut faces: Vec<(f32, [Vec3; 4])> = quads
                    .iter()
                    .filter(|q| {
                        let n = (q[1] - q[0]).cross(q[2] - q[0]);
                        n.dot(cam.pos - q[0]) > 0.0
                    })
                    .map(|q| (((q[0] + q[2]) * 0.5 - cam.pos).length_squared(), *q))
                    .collect();
                faces.sort_by(|a, b| b.0.total_cmp(&a.0));
                for (_, q) in faces {
                    let p: Option<Vec<Pos2>> = q.iter().map(|v| proj(*v)).collect();
                    if let Some(mut p) = p {
                        // One screen winding for egui's fill.
                        let area: f32 = (0..p.len())
                            .map(|i| {
                                let (a, b) = (p[i], p[(i + 1) % p.len()]);
                                a.x * b.y - b.x * a.y
                            })
                            .sum();
                        if area < 0.0 {
                            p.reverse();
                        }
                        painter.add(Shape::convex_polygon(p, colour, Stroke::NONE));
                    }
                }
            };
            match class.as_str() {
                "SelectionBox" => {
                    let surf_alpha = (1.0 - num(d, a, "SurfaceTransparency", 1.0)).clamp(0.0, 1.0);
                    if surf_alpha > 0.0 {
                        let surf_col = rgba(color(d, a, "SurfaceColor3", default_rgb), surf_alpha);
                        draw_box(&cf, size, Vec3::ZERO, surf_col);
                    }
                    let line_thickness = num(d, a, "LineThickness", 0.15).max(0.0);
                    if alpha > 0.0 && line_thickness > 0.0 {
                        let stroke_px = (line_thickness / cam.world_per_px(rect, cf.pos).max(1e-4)).clamp(1.0, 24.0);
                        let stroke = Stroke::new(stroke_px, col);
                        let h = size * 0.5;
                        let c = |x: f32, y: f32, z: f32| cf.apply(Vec3::new(x * h.x, y * h.y, z * h.z));
                        let corners = [
                            c(-1., -1., -1.), c(1., -1., -1.), c(1., 1., -1.), c(-1., 1., -1.),
                            c(-1., -1., 1.),  c(1., -1., 1.),  c(1., 1., 1.),  c(-1., 1., 1.),
                        ];
                        const EDGES: [(usize, usize); 12] = [
                            (0, 1), (1, 2), (2, 3), (3, 0),
                            (4, 5), (5, 6), (6, 7), (7, 4),
                            (0, 4), (1, 5), (2, 6), (3, 7),
                        ];
                        for (i, j) in EDGES {
                            if let (Some(p0), Some(p1)) = (proj(corners[i]), proj(corners[j])) {
                                painter.line_segment([p0, p1], stroke);
                            }
                        }
                    }
                }
                "SelectionSphere" => {
                    let radius = (size * 0.5).length();
                    let surf_alpha = (1.0 - num(d, a, "SurfaceTransparency", 1.0)).clamp(0.0, 1.0);
                    if let Some(p) = proj(cf.pos) {
                        let px = radius / cam.world_per_px(rect, cf.pos).max(1e-4);
                        if surf_alpha > 0.0 {
                            let surf_col = rgba(color(d, a, "SurfaceColor3", default_rgb), surf_alpha);
                            painter.circle_filled(p, px, surf_col);
                        }
                        if alpha > 0.0 {
                            painter.circle_stroke(p, px, Stroke::new(1.5, col));
                        }
                    }
                    if alpha > 0.0 {
                        let stroke = Stroke::new(1.0, col);
                        for (u, v) in [(Vec3::X, Vec3::Y), (Vec3::X, Vec3::Z), (Vec3::Y, Vec3::Z)] {
                            let mut prev: Option<Pos2> = None;
                            for i in 0..=48 {
                                let t = i as f32 / 48.0 * std::f32::consts::TAU;
                                let cur = proj(cf.apply((u * t.cos() + v * t.sin()) * radius));
                                if let (Some(p0), Some(p1)) = (prev, cur) {
                                    painter.line_segment([p0, p1], stroke);
                                }
                                prev = cur;
                            }
                        }
                    }
                }
                "SurfaceSelection" => {
                    if alpha > 0.0 {
                        let h = size * 0.5;
                        let c = |x: f32, y: f32, z: f32| cf.apply(Vec3::new(x * h.x, y * h.y, z * h.z));
                        let face = match enum_u32(d.prop(a, "TargetSurface")).unwrap_or(0) {
                            0 => [c(1., -1., -1.), c(1., 1., -1.), c(1., 1., 1.), c(1., -1., 1.)],
                            1 => [c(-1., 1., -1.), c(-1., 1., 1.), c(1., 1., 1.), c(1., 1., -1.)],
                            2 => [c(-1., -1., 1.), c(1., -1., 1.), c(1., 1., 1.), c(-1., 1., 1.)],
                            3 => [c(-1., -1., -1.), c(-1., -1., 1.), c(-1., 1., 1.), c(-1., 1., -1.)],
                            4 => [c(-1., -1., -1.), c(1., -1., -1.), c(1., -1., 1.), c(-1., -1., 1.)],
                            _ => [c(-1., -1., -1.), c(-1., 1., -1.), c(1., 1., -1.), c(1., -1., -1.)],
                        };
                        let stroke = Stroke::new(2.0, col);
                        if let Some(mut p) = face.iter().map(|v| proj(*v)).collect::<Option<Vec<Pos2>>>() {
                            let area: f32 = (0..p.len())
                                .map(|i| {
                                    let (a, b) = (p[i], p[(i + 1) % p.len()]);
                                    a.x * b.y - b.x * a.y
                                })
                                .sum();
                            if area < 0.0 {
                                p.reverse();
                            }
                            let fill = rgba(rgb, (alpha * 0.25).clamp(0.0, 1.0));
                            painter.add(Shape::convex_polygon(p, fill, stroke));
                        } else {
                            for i in 0..4 {
                                if let (Some(p0), Some(p1)) = (proj(face[i]), proj(face[(i + 1) % 4])) {
                                    painter.line_segment([p0, p1], stroke);
                                }
                            }
                        }
                    }
                }
                "Handles" => {
                    let faces = match d.prop(a, "Faces") {
                        Some(Variant::Faces(f)) => f,
                        _ => rbx_dom_weak::types::Faces::all(),
                    };
                    use rbx_dom_weak::types::Faces as F;
                    for (flag, n) in [
                        (F::RIGHT, Vec3::X),
                        (F::LEFT, -Vec3::X),
                        (F::TOP, Vec3::Y),
                        (F::BOTTOM, -Vec3::Y),
                        (F::BACK, Vec3::Z),
                        (F::FRONT, -Vec3::Z),
                    ] {
                        if faces.contains(flag) {
                            let out = (n * size).abs().max_element() * 0.5 + 2.0;
                            sphere(cf.apply(n * out), HANDLE_R, col);
                        }
                    }
                }
                "ArcHandles" => {
                    let radius = (size * 0.5).length() + 2.0;
                    let axes = match d.prop(a, "Axes") {
                        Some(Variant::Axes(x)) => x,
                        _ => rbx_dom_weak::types::Axes::all(),
                    };
                    use rbx_dom_weak::types::Axes as A;
                    for (flag, u, v, c) in [
                        (A::X, Vec3::Y, Vec3::Z, Color32::from_rgb(220, 30, 30)),
                        (A::Y, Vec3::X, Vec3::Z, Color32::from_rgb(40, 200, 40)),
                        (A::Z, Vec3::X, Vec3::Y, Color32::from_rgb(40, 40, 230)),
                    ] {
                        if !axes.contains(flag) {
                            continue;
                        }
                        let ring_stroke = Stroke::new(2.5, c);
                        let mut seg: Vec<Pos2> = Vec::with_capacity(48);
                        const RING_STEPS: usize = 40;
                        for i in 0..=RING_STEPS {
                            let t = i as f32 / RING_STEPS as f32 * std::f32::consts::TAU;
                            if let Some(p) = proj(cf.apply((u * t.cos() + v * t.sin()) * radius)) {
                                seg.push(p);
                            } else if seg.len() >= 2 {
                                painter.add(Shape::line(std::mem::take(&mut seg), ring_stroke));
                            } else {
                                seg.clear();
                            }
                        }
                        if seg.len() >= 2 {
                            painter.add(Shape::line(seg, ring_stroke));
                        }
                        let spot = if flag == A::X { Vec3::Z } else if flag == A::Y { Vec3::X } else { Vec3::Y };
                        sphere(cf.apply(spot * radius), HANDLE_R, c);
                        sphere(cf.apply(-spot * radius), HANDLE_R, c);
                    }
                }
                _ => {
                    let local = match d.prop(a, "CFrame") {
                        Some(Variant::CFrame(c)) => Xform::from_cframe(&c),
                        _ => Xform { pos: Vec3::ZERO, rot: Mat3::IDENTITY },
                    };
                    let rel = vec3_of(d.prop(a, "SizeRelativeOffset")).unwrap_or(Vec3::ZERO);
                    let base = then(&Xform { pos: cf.apply(size * rel * 0.5), rot: cf.rot }, &local);
                    let boxed = |s: Vec3, off: Vec3| draw_box(&base, s, off, col);
                    match class.as_str() {
                        "SphereHandleAdornment" => sphere(base.pos, num(d, a, "Radius", 1.0), col),
                        "BoxHandleAdornment" => boxed(vec3_of(d.prop(a, "Size")).unwrap_or(Vec3::ONE), Vec3::ZERO),
                        "ImageHandleAdornment" => {
                            let s = match d.prop(a, "Size") {
                                Some(Variant::Vector2(v)) => Vec3::new(v.x, v.y, 0.05),
                                _ => Vec3::new(1.0, 1.0, 0.05),
                            };
                            boxed(s, Vec3::ZERO)
                        }
                        "CylinderHandleAdornment" => {
                            let r = num(d, a, "Radius", 1.0).max(0.0);
                            let inner_r = num(d, a, "InnerRadius", 0.0).max(0.0);
                            let h = num(d, a, "Height", 1.0).max(0.0);
                            let angle_deg = num(d, a, "Angle", 360.0).clamp(0.0, 360.0);
                            if r > 1e-5 && inner_r < r - 1e-5 && angle_deg > 1e-4 {
                                let hz = h * 0.5;
                                let mut polys: Vec<Vec<Vec3>> = Vec::new();
                                if inner_r > 1e-4 || angle_deg < 359.9 {
                                    let segs = ((angle_deg / 360.0 * 32.0).ceil() as usize).clamp(4, 36);
                                    let angle_rad = angle_deg.to_radians();
                                    let pt = |rad: f32, t: f32, z: f32| {
                                        base.apply(Vec3::new(rad * t.cos(), rad * t.sin(), z))
                                    };
                                    let c_top = base.apply(Vec3::new(0.0, 0.0, hz));
                                    let c_bot = base.apply(Vec3::new(0.0, 0.0, -hz));
                                    for i in 0..segs {
                                        let t0 = (i as f32 / segs as f32) * angle_rad;
                                        let t1 = ((i + 1) as f32 / segs as f32) * angle_rad;
                                        let o0_top = pt(r, t0, hz);
                                        let o1_top = pt(r, t1, hz);
                                        let o0_bot = pt(r, t0, -hz);
                                        let o1_bot = pt(r, t1, -hz);
                                        if h > 1e-4 {
                                            polys.push(vec![o0_bot, o1_bot, o1_top, o0_top]);
                                        }
                                        if inner_r > 1e-4 {
                                            let i0_top = pt(inner_r, t0, hz);
                                            let i1_top = pt(inner_r, t1, hz);
                                            let i0_bot = pt(inner_r, t0, -hz);
                                            let i1_bot = pt(inner_r, t1, -hz);
                                            if h > 1e-4 {
                                                polys.push(vec![i1_bot, i0_bot, i0_top, i1_top]);
                                            }
                                            polys.push(vec![i0_top, o0_top, o1_top, i1_top]);
                                            polys.push(vec![i1_bot, o1_bot, o0_bot, i0_bot]);
                                        } else {
                                            polys.push(vec![c_top, o0_top, o1_top]);
                                            polys.push(vec![c_bot, o1_bot, o0_bot]);
                                        }
                                    }
                                    if angle_deg < 359.9 && h > 1e-4 {
                                        polys.push(vec![
                                            pt(inner_r, 0.0, -hz),
                                            pt(r, 0.0, -hz),
                                            pt(r, 0.0, hz),
                                            pt(inner_r, 0.0, hz),
                                        ]);
                                        polys.push(vec![
                                            pt(r, angle_rad, -hz),
                                            pt(inner_r, angle_rad, -hz),
                                            pt(inner_r, angle_rad, hz),
                                            pt(r, angle_rad, hz),
                                        ]);
                                    }
                                } else {
                                    const SEGS: usize = 24;
                                    let mut top = Vec::with_capacity(SEGS);
                                    let mut bot = Vec::with_capacity(SEGS);
                                    for i in 0..SEGS {
                                        let t = i as f32 / SEGS as f32 * std::f32::consts::TAU;
                                        let (cx, sy) = (r * t.cos(), r * t.sin());
                                        top.push(base.apply(Vec3::new(cx, sy, hz)));
                                        bot.push(base.apply(Vec3::new(cx, sy, -hz)));
                                    }
                                    if h > 1e-4 {
                                        for i in 0..SEGS {
                                            let j = (i + 1) % SEGS;
                                            polys.push(vec![bot[i], bot[j], top[j], top[i]]);
                                        }
                                    }
                                    polys.push(top);
                                    bot.reverse();
                                    polys.push(bot);
                                }
                                let mut faces: Vec<(f32, Vec<Vec3>)> = polys
                                    .into_iter()
                                    .filter(|q| {
                                        q.len() >= 3 && {
                                            let n = (q[1] - q[0]).cross(q[2] - q[0]);
                                            n.dot(cam.pos - q[0]) > 0.0
                                        }
                                    })
                                    .map(|q| {
                                        let center = q.iter().copied().sum::<Vec3>() / q.len() as f32;
                                        ((center - cam.pos).length_squared(), q)
                                    })
                                    .collect();
                                faces.sort_by(|a, b| b.0.total_cmp(&a.0));
                                for (_, q) in faces {
                                    let p: Option<Vec<Pos2>> = q.iter().map(|v| proj(*v)).collect();
                                    if let Some(mut p) = p {
                                        let area: f32 = (0..p.len())
                                            .map(|i| {
                                                let (pa, pb) = (p[i], p[(i + 1) % p.len()]);
                                                pa.x * pb.y - pb.x * pa.y
                                            })
                                            .sum();
                                        if area < 0.0 {
                                            p.reverse();
                                        }
                                        painter.add(Shape::convex_polygon(p, col, Stroke::NONE));
                                    }
                                }
                            }
                        }
                        "ConeHandleAdornment" => {
                            let r = num(d, a, "Radius", 1.0).max(0.0);
                            let h = num(d, a, "Height", 1.0).max(0.0);
                            if r > 1e-5 {
                                const SEGS: usize = 24;
                                let apex = base.apply(Vec3::new(0.0, 0.0, -h));
                                let ring: Vec<Vec3> = (0..SEGS)
                                    .map(|i| {
                                        let t = i as f32 / SEGS as f32 * std::f32::consts::TAU;
                                        base.apply(Vec3::new(r * t.cos(), r * t.sin(), 0.0))
                                    })
                                    .collect();
                                let mut polys: Vec<Vec<Vec3>> = Vec::with_capacity(SEGS + 1);
                                if h > 1e-5 {
                                    for i in 0..SEGS {
                                        let j = (i + 1) % SEGS;
                                        polys.push(vec![ring[i], apex, ring[j]]);
                                    }
                                }
                                polys.push(ring);
                                let mut faces: Vec<(f32, Vec<Vec3>)> = polys
                                    .into_iter()
                                    .filter(|q| {
                                        q.len() >= 3 && {
                                            let n = (q[1] - q[0]).cross(q[2] - q[0]);
                                            n.dot(cam.pos - q[0]) > 0.0
                                        }
                                    })
                                    .map(|q| {
                                        let center = q.iter().copied().sum::<Vec3>() / q.len() as f32;
                                        ((center - cam.pos).length_squared(), q)
                                    })
                                    .collect();
                                faces.sort_by(|a, b| b.0.total_cmp(&a.0));
                                for (_, q) in faces {
                                    let p: Option<Vec<Pos2>> = q.iter().map(|v| proj(*v)).collect();
                                    if let Some(mut p) = p {
                                        let area: f32 = (0..p.len())
                                            .map(|i| {
                                                let (pa, pb) = (p[i], p[(i + 1) % p.len()]);
                                                pa.x * pb.y - pb.x * pa.y
                                            })
                                            .sum();
                                        if area < 0.0 {
                                            p.reverse();
                                        }
                                        painter.add(Shape::convex_polygon(p, col, Stroke::NONE));
                                    }
                                }
                            }
                        }
                        "PyramidHandleAdornment" => {
                            let h = num(d, a, "Height", 1.0);
                            let s = num(d, a, "Size", 1.0);
                            boxed(Vec3::new(s, s, h), Vec3::new(0.0, 0.0, -h * 0.5))
                        }
                        "LineHandleAdornment" => {
                            let l = num(d, a, "Length", 5.0);
                            if let (Some(p0), Some(p1)) = (proj(base.pos), proj(base.apply(Vec3::new(0.0, 0.0, -l)))) {
                                painter.line_segment([p0, p1], Stroke::new(num(d, a, "Thickness", 1.0).max(1.0), col));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}
