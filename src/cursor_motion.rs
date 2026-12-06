use std::time::Duration;

use eframe::egui::{Color32, Mesh, Painter, Pos2, Rect, Vec2};
use tide_terminal::config::Cursor;

#[derive(Clone, Copy, PartialEq)]
pub struct Grid {
    pub bounds: Rect,
    pub cell: Vec2,
    pub alternate: bool,
    pub viewport: Vec2,
    pub scale: f32,
}

impl Grid {
    pub fn position(self, (row, col): (i32, usize)) -> Pos2 {
        self.bounds.min + Vec2::new(col as f32 * self.cell.x, row as f32 * self.cell.y)
    }
}

fn corners(rect: Rect) -> [Pos2; 4] {
    [
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ]
}

pub struct Motion {
    pub grid: Grid,
    observed: Rect,
    changed_at: f64,
    target: Rect,
    points: [Pos2; 4],
    last_frame: f64,
    active: bool,
    opacity: f32,
}

impl Motion {
    pub fn new(grid: Grid, cursor: Rect, time: f64) -> Self {
        Self {
            grid,
            observed: cursor,
            changed_at: time,
            target: cursor,
            points: corners(cursor),
            last_frame: time,
            active: false,
            opacity: 0.,
        }
    }

    // The head belongs to the terminal. Only the trail tracks a delayed target.
    pub fn update(
        &mut self,
        cursor: Rect,
        shown: bool,
        time: f64,
        config: &Cursor,
    ) -> Option<Duration> {
        if self.observed != cursor {
            self.observed = cursor;
            self.changed_at = time;
        }
        let wait = f64::from(config.trail_delay_ms) / 1000. - (time - self.changed_at);
        if wait <= 0. {
            self.target = cursor;
        }
        let dt = (time - self.last_frame).max(0.) as f32;
        self.last_frame = time;
        let [fast, slow] = config.trail_decay;
        let ends = corners(self.target);
        let distance = ((self.points[0] - ends[0]) / self.grid.cell).round().abs();
        let [x, y] = config.trail_min_cells;
        if (!shown && self.opacity == 0.)
            || (!self.active && distance.x <= f32::from(x) && distance.y <= f32::from(y))
        {
            self.points = ends;
        } else {
            // Measure directions in normalized window coordinates. Cell and
            // viewport aspect ratios both affect the four rates on diagonal moves.
            let center = self.target.center();
            let alignment = std::array::from_fn::<_, 4, _>(|i| {
                let towards = (ends[i] - self.points[i]) / self.grid.viewport;
                let outward = (ends[i] - center) / self.grid.viewport;
                towards.normalized().dot(outward.normalized())
            });
            let lo = alignment.into_iter().fold(f32::INFINITY, f32::min);
            let hi = alignment.into_iter().fold(f32::NEG_INFINITY, f32::max);
            for (i, point) in self.points.iter_mut().enumerate() {
                let decay = if hi > lo {
                    slow + (fast - slow) * (alignment[i] - lo) / (hi - lo)
                } else {
                    slow
                };
                *point += (ends[i] - *point) * (1. - (-10. * dt / decay).exp2());
            }
        }
        self.opacity = (self.opacity + if shown { dt / slow } else { -dt / slow }).clamp(0., 1.);
        self.active = self.points.iter().zip(ends).any(|(p, end)| {
            let delta = (end - *p).abs();
            delta.x.max(delta.y) * self.grid.scale >= 0.5
        });
        if self.active {
            Some(Duration::ZERO)
        } else if self.target != self.observed {
            Some(Duration::from_secs_f64(wait.max(0.)))
        } else {
            None
        }
    }

    pub fn paint(&self, painter: &Painter, color: Color32) {
        if !self.active || self.opacity <= 0. {
            return;
        }
        let mut mesh = Mesh::default();
        for pos in self.points {
            mesh.colored_vertex(pos, color.gamma_multiply(self.opacity));
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);

        // Leave the glyph under the translucent cursor untouched. Clip the
        // two triangles to the part of the trail outside the target rectangle.
        let bounds = mesh.calc_bounds().intersect(painter.clip_rect());
        let mask = self.target;
        if !bounds.intersects(mask) {
            painter.add(mesh);
            return;
        }
        let middle = mask.y_range().intersection(bounds.y_range());
        for clip in [
            Rect::from_x_y_ranges(bounds.x_range(), bounds.top()..=mask.top()),
            Rect::from_x_y_ranges(bounds.x_range(), mask.bottom()..=bounds.bottom()),
            Rect::from_x_y_ranges(bounds.left()..=mask.left(), middle),
            Rect::from_x_y_ranges(mask.right()..=bounds.right(), middle),
        ] {
            let clip = bounds.intersect(clip);
            if clip.is_positive() {
                painter.with_clip_rect(clip).add(mesh.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2};

    fn grid() -> Grid {
        let viewport = vec2(800., 600.);
        Grid {
            bounds: Rect::from_min_size(Pos2::ZERO, viewport),
            cell: vec2(10., 20.),
            alternate: false,
            viewport,
            scale: 1.,
        }
    }

    fn block(col: usize, row: i32) -> Rect {
        Rect::from_min_size(grid().position((row, col)), grid().cell)
    }

    #[test]
    fn diagonal_jump_and_midflight_reversal_match_kitty_0_51_1() {
        // Recorded from update_cursor_trail in Kitty v0.51.1 with identical
        // viewport, cell metrics, timestamps, 1 ms dwell and 0.1/0.4 s decay.
        let mut motion = Motion::new(grid(), block(0, 0), 10.);
        let config = Cursor::default();
        let check = |motion: &Motion, expected: [(f32, f32); 4]| {
            for (p, (x, y)) in motion.points.iter().zip(expected) {
                assert!(p.distance(pos2(x, y)) < 0.01, "{p:?} vs ({x}, {y})");
            }
        };
        let jump = block(20, 4);
        motion.update(jump, true, 11., &config);
        motion.update(jump, true, 11.016, &config);
        check(
            &motion,
            [
                (76.1518, 26.4607),
                (144.0246, 73.6099),
                (78.1382, 51.2553),
                (48.4283, 19.3713),
            ],
        );
        motion.update(jump, true, 11.032, &config);
        let reverse = block(3, 7);
        motion.update(reverse, true, 11.048, &config);
        motion.update(reverse, true, 11.064, &config);
        check(
            &motion,
            [
                (123.4035, 76.3556),
                (139.8238, 121.4539),
                (71.1547, 134.2377),
                (90.1739, 71.2096),
            ],
        );
        assert!(motion.update(reverse, true, 12., &config).is_none());
    }

    #[test]
    fn destination_dwell_filters_transient_cells_and_threshold_is_inclusive() {
        let config = Cursor {
            trail_delay_ms: 45,
            ..Default::default()
        };
        let start = block(0, 0);
        let small = block(2, 2);
        let large = block(2, 5);
        let mut motion = Motion::new(grid(), start, 0.);
        motion.update(block(20, 4), true, 1., &config);
        motion.update(small, true, 1.02, &config);
        assert_eq!(motion.target, start);
        assert!(motion.update(small, true, 1.07, &config).is_none());
        assert_eq!(motion.points, corners(small));
        motion.update(large, true, 1.08, &config);
        assert_eq!(
            motion.update(large, true, 1.13, &config),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn beam_and_underline_keep_their_thickness_during_axial_moves() {
        let config = Cursor::default();
        for (size, delta) in [
            (vec2(2., 20.), vec2(0., 100.)),
            (vec2(10., 2.), vec2(100., 0.)),
        ] {
            let start = Rect::from_min_size(Pos2::ZERO, size);
            let target = start.translate(delta);
            let mut motion = Motion::new(grid(), start, 0.);
            motion.update(target, true, 1., &config);
            motion.update(target, true, 1.016, &config);
            let bounds = Rect::from_points(&motion.points);
            if delta.x == 0. {
                assert_eq!(bounds.width(), size.x);
            } else {
                assert_eq!(bounds.height(), size.y);
            }
            assert!(motion.active);
            motion.update(target, false, 1.032, &config);
            assert!(motion.opacity < 1. && motion.opacity > 0.);
            assert!(motion.update(target, false, 2., &config).is_none());
            assert_eq!(motion.opacity, 0.);
        }
    }
}
