use eframe::egui::{Color32, Mesh, Painter, Pos2, Rect, Vec2};
use tide_terminal::config::Cursor;

#[derive(Clone, Copy, PartialEq)]
pub struct Grid {
    pub bounds: Rect,
    pub cell: Vec2,
    pub alternate: bool,
}

impl Grid {
    pub fn position(self, (row, col): (i32, usize)) -> Pos2 {
        self.bounds.min + Vec2::new(col as f32 * self.cell.x, row as f32 * self.cell.y)
    }
}

pub struct Motion {
    pub grid: Grid,
    cell: (i32, usize),
    position: Pos2,
    since: f64,
    trail: Option<Trail>,
}

struct Trail {
    origin: Pos2,
    start: f64,
    duration: f64,
}

pub struct Frame {
    pub position: Pos2,
    pub moving: bool,
    pub trail: Option<(Pos2, f32)>,
}

impl Motion {
    pub fn new(grid: Grid, cell: (i32, usize), time: f64) -> Self {
        Self {
            grid,
            cell,
            position: grid.position(cell),
            since: time,
            trail: None,
        }
    }

    pub fn frame(&mut self, cell: (i32, usize), time: f64, dt: f32, config: &Cursor) -> Frame {
        if config.trail_delay_ms == 0 {
            self.trail = None;
        }
        if cell != self.cell {
            let (rows, columns) = (cell.0.abs_diff(self.cell.0), cell.1.abs_diff(self.cell.1));
            let [min_x, min_y] = config.trail_min_cells;
            if rows >= u32::from(min_y) || columns >= usize::from(min_x) {
                let dwell = time - self.since;
                self.trail = (config.trail_delay_ms > 0
                    && dwell >= f64::from(config.trail_delay_ms) / 1000.)
                    .then(|| {
                        let [fast, slow] = config.trail_decay;
                        let distance = (rows as f32).hypot(columns as f32);
                        let weight = (distance / 24.).min(1.);
                        Trail {
                            origin: self.position,
                            start: time,
                            duration: f64::from(fast + (slow - fast) * weight),
                        }
                    });
            }
            self.cell = cell;
            self.since = time;
        }
        let target = self.grid.position(cell);
        self.position = self
            .position
            .lerp(target, 1. - (-22. * dt.clamp(0., 0.1)).exp());
        let moving = self.position.distance(target) > 0.3;
        if !moving {
            self.position = target;
        }
        let trail = self.trail.as_ref().and_then(|trail| {
            let progress = ((time - trail.start) / trail.duration) as f32;
            (progress < 1.).then(|| {
                let remaining = (1. - progress).powi(2);
                (self.position.lerp(trail.origin, remaining), remaining)
            })
        });
        if trail.is_none() {
            self.trail = None;
        }
        Frame {
            position: self.position,
            moving,
            trail,
        }
    }
}

pub fn paint_trail(painter: &Painter, cursor: Rect, tail: Pos2, opacity: f32, color: Color32) {
    let head = cursor.center();
    let direction = head - tail;
    if direction.length_sq() < 0.25 {
        return;
    }
    let normal = direction.rot90().normalized();
    let width = (normal.x.abs() * cursor.width() + normal.y.abs() * cursor.height()) * 0.48;
    let edge = normal * width;
    let mut mesh = Mesh::default();
    mesh.colored_vertex(tail - edge * 0.1, Color32::TRANSPARENT);
    mesh.colored_vertex(tail + edge * 0.1, Color32::TRANSPARENT);
    mesh.colored_vertex(head - edge, color.gamma_multiply(opacity * 0.55));
    mesh.colored_vertex(head + edge, color.gamma_multiply(opacity * 0.55));
    mesh.add_triangle(0, 2, 1);
    mesh.add_triangle(1, 2, 3);
    painter.add(mesh);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Grid {
        Grid {
            bounds: Rect::from_min_size(Pos2::ZERO, Vec2::new(800., 600.)),
            cell: Vec2::new(10., 20.),
            alternate: false,
        }
    }

    #[test]
    fn trail_waits_for_a_stable_cursor_and_a_large_enough_jump() {
        let mut motion = Motion::new(grid(), (0, 0), 0.);
        let config = Cursor::default();
        assert!(motion.frame((0, 7), 0.02, 0.016, &config).trail.is_none());
        assert!(motion.frame((0, 8), 0.5, 0.016, &config).trail.is_none());
        assert!(motion.frame((0, 16), 0.6, 0.016, &config).trail.is_some());
        assert!(motion.frame((3, 2), 0.62, 0.016, &config).trail.is_none());
    }

    #[test]
    fn trail_recedes_fades_and_stops_painting() {
        let config = Cursor::default();
        let mut motion = Motion::new(grid(), (1, 24), 0.);
        let first = motion.frame((1, 0), 1., 0.016, &config);
        let middle = motion.frame((1, 0), 1.15, 0.1, &config);
        let (start, start_opacity) = first.trail.unwrap();
        let (tail, opacity) = middle.trail.unwrap();
        assert!(tail.x < start.x && tail.x > middle.position.x && opacity < start_opacity);
        for time in [1.3, 1.45, 1.6] {
            motion.frame((1, 0), time, 0.1, &config);
        }
        let end = motion.frame((1, 0), 1.75, 0.1, &config);
        assert!(!end.moving && end.trail.is_none());
        assert_eq!(end.position, grid().position((1, 0)));
    }
}
