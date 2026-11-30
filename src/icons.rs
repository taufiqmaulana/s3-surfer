//! Vector icons painted with egui shapes, so the UI does not depend on which
//! emoji/symbol fonts happen to be installed. Each icon is drawn on a unit
//! square mapped onto the target rect.

use std::f32::consts::{PI, TAU};

use eframe::egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, Vec2, pos2, vec2};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Back,
    Forward,
    Up,
    Refresh,
    Upload,
    Download,
    Folder,
    FolderPlus,
    File,
    Trash,
    Search,
    Sun,
    Moon,
    Monitor,
    Sliders,
    Link,
    Copy,
    Bucket,
    Server,
    Close,
    ChevronDown,
    ChevronRight,
    Edit,
    Info,
    Plus,
    Power,
    Open,
    Minimize,
    Maximize,
    Restore,
    GitHub,
}

struct Pen<'a> {
    painter: &'a Painter,
    rect: Rect,
    stroke: Stroke,
}

impl Pen<'_> {
    fn p(&self, x: f32, y: f32) -> Pos2 {
        pos2(self.rect.left() + x * self.rect.width(), self.rect.top() + y * self.rect.height())
    }
    fn s(&self, v: f32) -> f32 {
        v * self.rect.width()
    }
    fn line(&self, pts: &[(f32, f32)]) {
        let pts: Vec<Pos2> = pts.iter().map(|&(x, y)| self.p(x, y)).collect();
        self.painter.add(Shape::line(pts, self.stroke));
    }
    fn closed(&self, pts: &[(f32, f32)]) {
        let pts: Vec<Pos2> = pts.iter().map(|&(x, y)| self.p(x, y)).collect();
        self.painter.add(Shape::closed_line(pts, self.stroke));
    }
    fn filled(&self, pts: &[(f32, f32)], fill: Color32) {
        let pts: Vec<Pos2> = pts.iter().map(|&(x, y)| self.p(x, y)).collect();
        self.painter.add(Shape::convex_polygon(pts, fill, Stroke::NONE));
    }
    fn circle(&self, x: f32, y: f32, r: f32) {
        self.painter.circle_stroke(self.p(x, y), self.s(r), self.stroke);
    }
    fn dot(&self, x: f32, y: f32, r: f32) {
        self.painter.circle_filled(self.p(x, y), self.s(r), self.stroke.color);
    }
    /// Arc from angle `a0` to `a1` (radians, screen coordinates: y down).
    fn arc_pts(&self, x: f32, y: f32, r: f32, a0: f32, a1: f32) -> Vec<Pos2> {
        let n = ((a1 - a0).abs() / TAU * 40.0).ceil().max(4.0) as usize;
        (0..=n)
            .map(|i| {
                let a = a0 + (a1 - a0) * i as f32 / n as f32;
                self.p(x + r * a.cos(), y + r * a.sin())
            })
            .collect()
    }
    fn arc(&self, x: f32, y: f32, r: f32, a0: f32, a1: f32) {
        self.painter.add(Shape::line(self.arc_pts(x, y, r, a0, a1), self.stroke));
    }
    fn rrect(&self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) {
        let rect = Rect::from_min_max(self.p(x0, y0), self.p(x1, y1));
        self.painter.rect_stroke(rect, self.s(r), self.stroke, eframe::egui::StrokeKind::Middle);
    }
}

pub fn paint(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let width = (rect.width() / 11.0).clamp(1.3, 2.4);
    let pen = Pen { painter, rect, stroke: Stroke::new(width, color) };
    let p = &pen;
    match icon {
        Icon::Back => p.line(&[(0.62, 0.22), (0.34, 0.5), (0.62, 0.78)]),
        Icon::Forward => p.line(&[(0.38, 0.22), (0.66, 0.5), (0.38, 0.78)]),
        Icon::ChevronRight => p.line(&[(0.4, 0.28), (0.62, 0.5), (0.4, 0.72)]),
        Icon::ChevronDown => p.line(&[(0.28, 0.4), (0.5, 0.62), (0.72, 0.4)]),
        Icon::Up => {
            p.line(&[(0.5, 0.8), (0.5, 0.2)]);
            p.line(&[(0.26, 0.44), (0.5, 0.2), (0.74, 0.44)]);
        }
        Icon::Refresh => {
            // Clockwise arc with the gap at the top right, ending in an arrowhead
            // that follows the arc's tangent.
            let (c, r) = (0.5, 0.3);
            let (a0, a1) = (35f32.to_radians(), 280f32.to_radians());
            p.arc(c, c, r, a0, a1);
            let (n, t) = ((a1.cos(), a1.sin()), (-a1.sin(), a1.cos())); // outward normal, tangent
            let base = (c + r * n.0, c + r * n.1);
            let (head, half) = (0.24, 0.17);
            p.filled(
                &[
                    (base.0 + t.0 * head, base.1 + t.1 * head),
                    (base.0 + n.0 * half, base.1 + n.1 * half),
                    (base.0 - n.0 * half, base.1 - n.1 * half),
                ],
                p.stroke.color,
            );
        }
        Icon::Upload | Icon::Download => {
            p.line(&[(0.18, 0.6), (0.18, 0.82), (0.82, 0.82), (0.82, 0.6)]);
            if icon == Icon::Upload {
                p.line(&[(0.5, 0.64), (0.5, 0.16)]);
                p.line(&[(0.3, 0.36), (0.5, 0.16), (0.7, 0.36)]);
            } else {
                p.line(&[(0.5, 0.16), (0.5, 0.64)]);
                p.line(&[(0.3, 0.44), (0.5, 0.64), (0.7, 0.44)]);
            }
        }
        Icon::Folder | Icon::FolderPlus => {
            p.closed(&[(0.12, 0.24), (0.4, 0.24), (0.5, 0.34), (0.88, 0.34), (0.88, 0.8), (0.12, 0.8)]);
            if icon == Icon::FolderPlus {
                p.line(&[(0.5, 0.46), (0.5, 0.7)]);
                p.line(&[(0.38, 0.58), (0.62, 0.58)]);
            }
        }
        Icon::File => {
            p.closed(&[(0.24, 0.12), (0.58, 0.12), (0.78, 0.32), (0.78, 0.88), (0.24, 0.88)]);
            p.line(&[(0.58, 0.12), (0.58, 0.32), (0.78, 0.32)]);
        }
        Icon::Trash => {
            p.line(&[(0.18, 0.26), (0.82, 0.26)]);
            p.line(&[(0.38, 0.26), (0.4, 0.14), (0.6, 0.14), (0.62, 0.26)]);
            p.line(&[(0.26, 0.26), (0.31, 0.86), (0.69, 0.86), (0.74, 0.26)]);
            p.line(&[(0.43, 0.42), (0.44, 0.7)]);
            p.line(&[(0.57, 0.42), (0.56, 0.7)]);
        }
        Icon::Search => {
            p.circle(0.44, 0.44, 0.24);
            p.line(&[(0.62, 0.62), (0.84, 0.84)]);
        }
        Icon::Sun => {
            p.circle(0.5, 0.5, 0.15);
            for i in 0..8 {
                let a = i as f32 * TAU / 8.0;
                let (c, s) = (a.cos(), a.sin());
                p.line(&[(0.5 + 0.27 * c, 0.5 + 0.27 * s), (0.5 + 0.38 * c, 0.5 + 0.38 * s)]);
            }
        }
        Icon::Moon => moon(p),
        Icon::Monitor => {
            p.rrect(0.14, 0.2, 0.86, 0.66, 0.06);
            p.line(&[(0.5, 0.66), (0.5, 0.8)]);
            p.line(&[(0.32, 0.82), (0.68, 0.82)]);
        }
        Icon::Sliders => {
            for (y, x) in [(0.28, 0.64), (0.5, 0.34), (0.72, 0.58)] {
                p.line(&[(0.14, y), (0.86, y)]);
                p.painter.circle(p.p(x, y), p.s(0.09), p.stroke.color, Stroke::NONE);
            }
        }
        Icon::Link => {
            capsule(p, (0.36, 0.64), 0.12, 0.13);
            capsule(p, (0.64, 0.36), 0.12, 0.13);
        }
        Icon::Copy => {
            p.rrect(0.34, 0.34, 0.84, 0.84, 0.08);
            p.line(&[(0.18, 0.66), (0.18, 0.16), (0.66, 0.16)]);
        }
        Icon::Bucket => {
            let (x0, x1, top, bot, ry) = (0.18, 0.82, 0.28, 0.74, 0.1);
            let ellipse = |cy: f32, a0: f32, a1: f32| -> Vec<Pos2> {
                let n = 24;
                (0..=n)
                    .map(|i| {
                        let a = a0 + (a1 - a0) * i as f32 / n as f32;
                        p.p(0.5 + (x1 - 0.5) * a.cos(), cy + ry * a.sin())
                    })
                    .collect()
            };
            p.painter.add(Shape::closed_line(ellipse(top, 0.0, TAU), p.stroke));
            p.painter.add(Shape::line(ellipse(bot, 0.0, PI), p.stroke));
            p.painter.add(Shape::line(ellipse(0.51, 0.0, PI), Stroke::new(p.stroke.width, p.stroke.color.gamma_multiply(0.6))));
            p.line(&[(x0, top), (x0, bot)]);
            p.line(&[(x1, top), (x1, bot)]);
        }
        Icon::Server => {
            p.rrect(0.16, 0.18, 0.84, 0.46, 0.08);
            p.rrect(0.16, 0.54, 0.84, 0.82, 0.08);
            p.dot(0.3, 0.32, 0.04);
            p.dot(0.3, 0.68, 0.04);
            p.line(&[(0.5, 0.32), (0.7, 0.32)]);
            p.line(&[(0.5, 0.68), (0.7, 0.68)]);
        }
        Icon::Close => {
            p.line(&[(0.26, 0.26), (0.74, 0.74)]);
            p.line(&[(0.74, 0.26), (0.26, 0.74)]);
        }
        Icon::Plus => {
            p.line(&[(0.5, 0.2), (0.5, 0.8)]);
            p.line(&[(0.2, 0.5), (0.8, 0.5)]);
        }
        Icon::Edit => {
            p.closed(&[(0.2, 0.8), (0.24, 0.62), (0.64, 0.22), (0.78, 0.36), (0.38, 0.76)]);
            p.line(&[(0.56, 0.3), (0.7, 0.44)]);
        }
        Icon::Info => {
            p.circle(0.5, 0.5, 0.36);
            p.line(&[(0.5, 0.46), (0.5, 0.7)]);
            p.dot(0.5, 0.32, 0.045);
        }
        Icon::Power => {
            p.arc(0.5, 0.54, 0.3, -PI * 0.3, PI * 1.3);
            p.line(&[(0.5, 0.14), (0.5, 0.48)]);
        }
        Icon::Minimize => p.line(&[(0.25, 0.5), (0.75, 0.5)]),
        Icon::Maximize => p.rrect(0.27, 0.27, 0.73, 0.73, 0.04),
        Icon::Restore => {
            p.rrect(0.25, 0.35, 0.65, 0.75, 0.04);
            p.line(&[(0.35, 0.35), (0.35, 0.25), (0.75, 0.25), (0.75, 0.65), (0.65, 0.65)]);
        }
        Icon::GitHub => github(p),
        Icon::Open => {
            p.line(&[(0.46, 0.2), (0.2, 0.2), (0.2, 0.8), (0.8, 0.8), (0.8, 0.54)]);
            p.line(&[(0.5, 0.5), (0.82, 0.18)]);
            p.line(&[(0.58, 0.18), (0.82, 0.18), (0.82, 0.42)]);
        }
    }
}

/// Folder glyph for listings: tinted fill plus outline.
pub fn folder_filled(painter: &Painter, rect: Rect, color: Color32) {
    let pen = Pen { painter, rect, stroke: Stroke::new(1.4, color) };
    pen.filled(&[(0.12, 0.34), (0.88, 0.34), (0.88, 0.8), (0.12, 0.8)], color.gamma_multiply(0.22));
    pen.filled(&[(0.12, 0.24), (0.4, 0.24), (0.5, 0.34), (0.12, 0.34)], color.gamma_multiply(0.22));
    paint(painter, rect, Icon::Folder, color);
}

/// File glyph for listings, with a tiny coloured band to hint at the type.
pub fn file_badge(painter: &Painter, rect: Rect, color: Color32, band: Color32) {
    let pen = Pen { painter, rect, stroke: Stroke::new(1.4, color) };
    paint(painter, rect, Icon::File, color);
    pen.filled(&[(0.34, 0.56), (0.68, 0.56), (0.68, 0.66), (0.34, 0.66)], band);
}

/// Hexagonal brand mark with an accent gradient core.
pub fn logo(painter: &Painter, rect: Rect, a: Color32, b: Color32) {
    let c = rect.center();
    let r = rect.width() * 0.5;
    let hex = |r: f32| -> Vec<Pos2> { (0..6).map(|i| c + Vec2::angled(TAU * i as f32 / 6.0 - PI / 2.0) * r).collect() };
    let outer = hex(r);
    let mut mesh = eframe::egui::Mesh::default();
    mesh.colored_vertex(c, a.lerp_to_gamma(b, 0.5));
    for (i, pt) in outer.iter().enumerate() {
        let t = (pt.x - rect.left()) / rect.width();
        let _ = i;
        mesh.colored_vertex(*pt, a.lerp_to_gamma(b, t));
    }
    for i in 0..6u32 {
        mesh.add_triangle(0, 1 + i, 1 + (i + 1) % 6);
    }
    painter.add(mesh);
    let inner = hex(r * 0.42);
    painter.add(Shape::convex_polygon(inner, Color32::from_black_alpha(90), Stroke::NONE));
    painter.add(Shape::closed_line(hex(r * 0.42), Stroke::new(1.5, Color32::from_white_alpha(220))));
}

/// Octocat outline (head, ears and tail), traced from cubic Béziers on a 24-unit grid.
fn github(p: &Pen<'_>) {
    type Pt = (f32, f32);
    fn trace(start: Pt, curves: &[[Pt; 3]]) -> Vec<(f32, f32)> {
        let mut pts = vec![start];
        let mut a = start;
        for &[b, c, d] in curves {
            for i in 1..=8 {
                let t = i as f32 / 8.0;
                let u = 1.0 - t;
                let w = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
                pts.push((
                    w[0] * a.0 + w[1] * b.0 + w[2] * c.0 + w[3] * d.0,
                    w[0] * a.1 + w[1] * b.1 + w[2] * c.1 + w[3] * d.1,
                ));
            }
            a = d;
        }
        pts.iter().map(|&(x, y)| (x / 24.0, y / 24.0)).collect()
    }
    let mut head = vec![(15.0 / 24.0, 22.0 / 24.0)];
    head.extend(trace(
        (15.0, 18.0),
        &[
            [(15.0, 16.7), (14.6, 15.4), (14.0, 14.5)],
            [(17.0, 14.5), (20.0, 12.5), (20.0, 9.0)],
            [(20.08, 7.75), (19.73, 6.52), (19.0, 5.5)],
            [(19.28, 4.35), (19.28, 3.15), (19.0, 2.0)],
            [(19.0, 2.0), (18.0, 2.0), (16.0, 3.5)],
            [(13.36, 3.0), (10.64, 3.0), (8.0, 3.5)],
            [(6.0, 2.0), (5.0, 2.0), (5.0, 2.0)],
            [(4.7, 3.15), (4.7, 4.35), (5.0, 5.5)],
            [(4.35, 6.5), (4.0, 7.75), (4.0, 9.0)],
            [(4.0, 12.5), (7.0, 14.5), (10.0, 14.5)],
            [(9.61, 14.99), (9.32, 15.55), (9.15, 16.15)],
            [(8.98, 16.75), (8.93, 17.38), (9.0, 18.0)],
        ],
    ));
    head.push((9.0 / 24.0, 22.0 / 24.0));
    p.line(&head);
    p.line(&trace((9.0, 18.0), &[[(4.49, 20.0), (4.0, 16.0), (2.0, 16.0)]]));
}

fn moon(p: &Pen<'_>) {
    // Crescent = outer circle minus an offset inner circle, traced as one outline.
    let (o, ro) = (vec2(0.48, 0.52), 0.32);
    let (c, rc) = (vec2(0.66, 0.36), 0.26);
    let inside = |pt: Vec2, ctr: Vec2, r: f32| (pt - ctr).length() < r;
    let dir_oc = (c - o).angle();
    let outer: Vec<Vec2> = (0..=72)
        .map(|i| dir_oc + TAU * i as f32 / 72.0)
        .map(|a| o + Vec2::angled(a) * ro)
        .filter(|pt| !inside(*pt, c, rc))
        .collect();
    let dir_co = (o - c).angle();
    let mut inner: Vec<Vec2> = (0..=72)
        .map(|i| dir_co - PI + TAU * i as f32 / 72.0)
        .map(|a| c + Vec2::angled(a) * rc)
        .filter(|pt| inside(*pt, o, ro))
        .collect();
    if let (Some(last), Some(first), Some(end)) = (outer.last(), inner.first(), inner.last())
        && (*last - *first).length() > (*last - *end).length()
    {
        inner.reverse();
    }
    let pts: Vec<(f32, f32)> = outer.into_iter().chain(inner).map(|v| (v.x, v.y)).collect();
    p.closed(&pts);
}

fn capsule(p: &Pen<'_>, center: (f32, f32), half: f32, r: f32) {
    // capsule along the 45° diagonal (bottom-left to top-right)
    let axis = vec2(1.0, -1.0).normalized();
    let c = vec2(center.0, center.1);
    let (a, b) = (c - axis * half, c + axis * half);
    let base = axis.angle();
    let mut pts: Vec<Pos2> = Vec::new();
    pts.extend(p.arc_pts(b.x, b.y, r, base - PI / 2.0, base + PI / 2.0));
    pts.extend(p.arc_pts(a.x, a.y, r, base + PI / 2.0, base + PI * 1.5));
    p.painter.add(Shape::closed_line(pts, p.stroke));
}
