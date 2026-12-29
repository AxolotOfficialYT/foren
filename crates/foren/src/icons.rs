use eframe::egui::epaint::PathShape;
use eframe::egui::{pos2, vec2, Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, StrokeKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Back,
    Forward,
    Reload,
    Home,
    Plus,
    Minus,
    Copy,
    Close,
    Menu,
    Gear,
    Globe,
    Star,
    StarFilled,
    Search,
    Clock,
    Bookmark,
    Info,
    Shield,
    Sliders,
    Keyboard,
    Check,
    ArrowRight,
    Edit,
    Fullscreen,
}

fn line(painter: &Painter, a: Pos2, b: Pos2, stroke: Stroke) {
    painter.line_segment([a, b], stroke);
}

fn closed_line(painter: &Painter, mut pts: Vec<Pos2>, stroke: Stroke) {
    if let Some(first) = pts.first().copied() {
        pts.push(first);
        painter.add(Shape::line(pts, stroke));
    }
}

fn star_points(c: Pos2, outer: f32, inner: f32) -> Vec<Pos2> {
    let mut pts = Vec::with_capacity(10);
    for i in 0..10 {
        let r = if i % 2 == 0 { outer } else { inner };
        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
        pts.push(pos2(c.x + r * a.cos(), c.y + r * a.sin()));
    }
    pts
}

pub fn draw(painter: &Painter, icon: Icon, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s <= 0.0 {
        return;
    }
    let c = rect.center();
    let h = s * 0.5;
    let sw = (s * 0.095).clamp(1.3, 2.2);
    let stroke = Stroke::new(sw, color);
    let pt = |x: f32, y: f32| pos2(c.x + x * h, c.y + y * h);

    match icon {
        Icon::Back => {
            line(painter, pt(-0.12, -0.72), pt(-0.78, 0.0), stroke);
            line(painter, pt(-0.78, 0.0), pt(-0.12, 0.72), stroke);
        }
        Icon::Forward => {
            line(painter, pt(0.12, -0.72), pt(0.78, 0.0), stroke);
            line(painter, pt(0.78, 0.0), pt(0.12, 0.72), stroke);
        }
        Icon::Reload => {
            let r = 0.62 * h;
            let start = (-50.0_f32).to_radians();
            let sweep = 300.0_f32.to_radians();
            let steps = 28;
            let mut pts = Vec::with_capacity(steps + 1);
            for i in 0..=steps {
                let a = start + sweep * (i as f32 / steps as f32);
                pts.push(pos2(c.x + r * a.cos(), c.y + r * a.sin()));
            }
            let end_angle = start + sweep;
            let tip = *pts.last().unwrap();
            painter.add(Shape::line(pts, stroke));
            let tangent = vec2(-end_angle.sin(), end_angle.cos());
            let normal = vec2(-tangent.y, tangent.x);
            let back = tip - tangent * (0.42 * h);
            let wing = 0.28 * h;
            line(painter, tip, back + normal * wing, stroke);
            line(painter, tip, back - normal * wing, stroke);
        }
        Icon::Home => {
            painter.add(Shape::line(
                vec![pt(-0.82, -0.02), pt(0.0, -0.78), pt(0.82, -0.02)],
                stroke,
            ));
            painter.add(Shape::line(
                vec![
                    pt(-0.58, -0.02),
                    pt(-0.58, 0.76),
                    pt(0.58, 0.76),
                    pt(0.58, -0.02),
                ],
                stroke,
            ));
        }
        Icon::Plus => {
            line(painter, pt(-0.65, 0.0), pt(0.65, 0.0), stroke);
            line(painter, pt(0.0, -0.65), pt(0.0, 0.65), stroke);
        }
        Icon::Copy => {
            let r1 = Rect::from_min_max(pt(-0.62, -0.62), pt(0.22, 0.38));
            let r2 = Rect::from_min_max(pt(-0.18, -0.18), pt(0.66, 0.72));
            painter.rect_stroke(r1, CornerRadius::same(2), stroke, StrokeKind::Inside);
            painter.rect_stroke(r2, CornerRadius::same(2), stroke, StrokeKind::Inside);
        }
        Icon::Minus => {
            line(painter, pt(-0.65, 0.0), pt(0.65, 0.0), stroke);
        }
        Icon::Close => {
            line(painter, pt(-0.6, -0.6), pt(0.6, 0.6), stroke);
            line(painter, pt(0.6, -0.6), pt(-0.6, 0.6), stroke);
        }
        Icon::Menu => {
            for y in [-0.55, 0.0, 0.55] {
                line(painter, pt(-0.7, y), pt(0.7, y), stroke);
            }
        }
        Icon::Gear => {
            painter.circle_stroke(c, 0.36 * h, stroke);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let d = vec2(a.cos(), a.sin());
                line(painter, c + d * (0.48 * h), c + d * (0.78 * h), stroke);
            }
            painter.circle_filled(c, 0.10 * h, color);
        }
        Icon::Globe => {
            let r = 0.72 * h;
            painter.circle_stroke(c, r, stroke);
            let mut pts = Vec::with_capacity(33);
            for i in 0..=32 {
                let a = std::f32::consts::TAU * i as f32 / 32.0;
                pts.push(pos2(c.x + 0.34 * h * a.sin(), c.y - r * a.cos()));
            }
            painter.add(Shape::line(pts, stroke));
            line(painter, pt(-0.72, 0.0), pt(0.72, 0.0), stroke);
        }
        Icon::Star => {
            closed_line(painter, star_points(c, 0.78 * h, 0.34 * h), stroke);
        }
        Icon::StarFilled => {
            painter.add(Shape::Path(PathShape {
                points: star_points(c, 0.8 * h, 0.35 * h),
                closed: true,
                fill: color,
                stroke: Stroke::NONE.into(),
            }));
        }
        Icon::Search => {
            painter.circle_stroke(pt(-0.14, -0.14), 0.46 * h, stroke);
            line(painter, pt(0.2, 0.2), pt(0.68, 0.68), stroke);
        }
        Icon::Clock => {
            painter.circle_stroke(c, 0.74 * h, stroke);
            line(painter, pt(0.0, 0.0), pt(0.0, -0.42), stroke);
            line(painter, pt(0.0, 0.0), pt(0.34, 0.12), stroke);
        }
        Icon::Bookmark => {
            closed_line(
                painter,
                vec![
                    pt(-0.45, -0.76),
                    pt(0.45, -0.76),
                    pt(0.45, 0.78),
                    pt(0.0, 0.4),
                    pt(-0.45, 0.78),
                ],
                stroke,
            );
        }
        Icon::Info => {
            painter.circle_stroke(c, 0.74 * h, stroke);
            painter.circle_filled(pt(0.0, -0.36), 0.09 * h, color);
            line(painter, pt(0.0, -0.08), pt(0.0, 0.46), stroke);
        }
        Icon::Shield => {
            closed_line(
                painter,
                vec![
                    pt(0.0, -0.82),
                    pt(0.68, -0.58),
                    pt(0.68, 0.02),
                    pt(0.52, 0.42),
                    pt(0.0, 0.82),
                    pt(-0.52, 0.42),
                    pt(-0.68, 0.02),
                    pt(-0.68, -0.58),
                ],
                stroke,
            );
        }
        Icon::Sliders => {
            for (y, knob_x) in [(-0.52, 0.28), (0.0, -0.3), (0.52, 0.12)] {
                line(painter, pt(-0.78, y), pt(0.78, y), stroke);
                painter.circle_filled(pt(knob_x, y), 0.16 * h, color);
            }
        }
        Icon::Keyboard => {
            let body = Rect::from_center_size(c, vec2(1.55 * h, 1.0 * h));
            let radius = (0.16 * h).max(1.0) as u8;
            painter.rect_stroke(body, CornerRadius::same(radius), stroke, StrokeKind::Inside);
            for row in 0..2 {
                for col in 0..4 {
                    let x = -0.48 + col as f32 * 0.32;
                    let y = -0.2 + row as f32 * 0.26;
                    painter.circle_filled(pt(x, y), 0.06 * h, color);
                }
            }
            line(painter, pt(-0.2, 0.3), pt(0.2, 0.3), stroke);
        }
        Icon::Check => {
            painter.add(Shape::line(
                vec![pt(-0.62, 0.04), pt(-0.18, 0.46), pt(0.66, -0.5)],
                Stroke::new(sw * 1.15, color),
            ));
        }
        Icon::ArrowRight => {
            line(painter, pt(-0.62, 0.0), pt(0.62, 0.0), stroke);
            line(painter, pt(0.22, -0.42), pt(0.64, 0.0), stroke);
            line(painter, pt(0.22, 0.42), pt(0.64, 0.0), stroke);
        }
        Icon::Edit => {
            // Pencil tilted at 45 degrees with a small eraser cap and tip.
            painter.add(Shape::line(
                vec![
                    pt(-0.34, -0.62),
                    pt(-0.62, -0.34),
                    pt(0.34, 0.62),
                    pt(0.62, 0.34),
                    pt(-0.34, -0.62),
                ],
                stroke,
            ));
            line(painter, pt(-0.08, -0.36), pt(0.36, 0.08), stroke);
            line(painter, pt(-0.62, -0.34), pt(-0.76, -0.5), stroke);
            line(painter, pt(-0.76, -0.5), pt(-0.5, -0.76), stroke);
            line(painter, pt(-0.5, -0.76), pt(-0.34, -0.62), stroke);
        }
        Icon::Fullscreen => {
            for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = pt(0.72 * sx, 0.72 * sy);
                line(painter, corner, pt(0.72 * sx - 0.42 * sx, 0.72 * sy), stroke);
                line(painter, corner, pt(0.72 * sx, 0.72 * sy - 0.42 * sy), stroke);
            }
        }
    }
}

pub fn paint_logo(painter: &Painter, rect: Rect, bg: Color32, fg: Color32) {
    let radius = (rect.width().min(rect.height()) * 0.28).max(1.0) as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), bg);
    let s = rect.width().min(rect.height());
    let c = rect.center();
    let h = s * 0.5;
    let sw = (s * 0.115).clamp(1.5, 3.4);
    let stroke = Stroke::new(sw, fg);
    let pt = |x: f32, y: f32| pos2(c.x + x * h, c.y + y * h);
    line(painter, pt(-0.3, -0.52), pt(-0.3, 0.52), stroke);
    line(painter, pt(-0.3, -0.52), pt(0.42, -0.52), stroke);
    line(painter, pt(-0.3, 0.0), pt(0.28, 0.0), stroke);
}
