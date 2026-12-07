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

// Mirror adapter.c's two plain-data frame records. Kitty's persistent state
// is opaque: only its allocator, frame function and destructor touch it.
#[repr(C)]
struct Input {
    viewport: [f32; 2],
    cell: [f32; 2],
    origin: [f32; 2],
    thickness: [f32; 2],
    decay: [f32; 2],
    threshold: [i32; 2],
    shape: i32,
    visible: i32,
    delay: f64,
    moved_at: f64,
    now: f64,
}
#[repr(C)]
#[derive(Default)]
struct Output {
    corners: [f32; 8],
    mask: [f32; 4],
    opacity: f32,
    active: i32,
}

unsafe extern "C" {
    fn tide_trail_new() -> *mut std::ffi::c_void;
    fn tide_trail_free(state: *mut std::ffi::c_void);
    fn tide_trail_frame(state: *mut std::ffi::c_void, input: &Input, output: &mut Output);
}

// A key repeat can enqueue several spaces before the next PTY snapshot.
struct PendingSpaces {
    from: usize,
    end: usize,
    pressed_at: f64,
}

pub struct Motion {
    pub grid: Grid,
    state: std::ptr::NonNull<std::ffi::c_void>,
    pending_spaces: Option<PendingSpaces>,
    target: Rect,
    points: [Pos2; 4],
    opacity: f32,
    active: bool,
}

impl Drop for Motion {
    fn drop(&mut self) {
        // This Motion exclusively owns the allocation from tide_trail_new.
        unsafe { tide_trail_free(self.state.as_ptr()) };
    }
}

impl Motion {
    pub fn new(grid: Grid, cursor: Rect, time: f64) -> Self {
        let state =
            std::ptr::NonNull::new(unsafe { tide_trail_new() }).expect("cursor trail allocation");
        let mut motion = Self {
            grid,
            state,
            pending_spaces: None,
            target: cursor,
            points: [cursor.min; 4],
            opacity: 0.,
            active: false,
        };
        motion.update(cursor, 0, true, time, time, &Cursor::default());
        motion
    }

    pub fn note_input(&mut self, cell: usize, space: bool, time: f64) {
        if !space {
            self.pending_spaces = None;
            return;
        }
        let pending = self.pending_spaces.get_or_insert(PendingSpaces {
            from: cell,
            end: cell,
            pressed_at: time,
        });
        if time - pending.pressed_at > 1. || !(pending.from..=pending.end).contains(&cell) {
            pending.end = cell;
        }
        pending.from = cell;
        pending.end += 1;
        pending.pressed_at = time;
    }

    pub fn update(
        &mut self,
        cursor: Rect,
        cell: usize,
        shown: bool,
        time: f64,
        moved_at: f64,
        config: &Cursor,
    ) -> Option<Duration> {
        let grid = self.grid;
        let mut origin = cursor.min;
        let shape = if cursor.height() < grid.cell.y - 0.01 {
            origin.y = cursor.bottom() - grid.cell.y;
            3 // underline
        } else if cursor.width() < grid.cell.x - 0.01 {
            2 // beam
        } else {
            0
        }; // block
        let delay = f64::from(config.trail_delay_ms) / 1000.;
        let mut threshold = config.trail_min_cells.map(i32::from);
        if let Some(spaces) = &mut self.pending_spaces {
            // Only animate an observed advance. A program may consume Space
            // without moving its cursor (for example at a password prompt).
            if !shown
                || cell < spaces.from
                || cell > spaces.end
                || moved_at - spaces.pressed_at > 1.
                || (cell == spaces.from && time - spaces.pressed_at > 1.)
            {
                self.pending_spaces = None;
            } else if cell > spaces.from && time - moved_at >= delay {
                threshold = [0, 0];
                spaces.from = cell;
                if cell == spaces.end {
                    self.pending_spaces = None;
                }
            }
        }
        let input = Input {
            viewport: (grid.viewport * grid.scale).into(),
            cell: (grid.cell * grid.scale).into(),
            origin: (origin.to_vec2() * grid.scale).into(),
            thickness: (cursor.size() * grid.scale).into(),
            decay: config.trail_decay,
            threshold,
            visible: i32::from(shown),
            shape,
            delay,
            moved_at,
            now: time,
        };
        let mut output = Output::default();
        // Kitty only borrows the frame records during this synchronous call.
        unsafe { tide_trail_frame(self.state.as_ptr(), &input, &mut output) };
        let pos = |x, y| Pos2::new(x / grid.scale, y / grid.scale);
        self.points =
            std::array::from_fn(|i| pos(output.corners[2 * i], output.corners[2 * i + 1]));
        let [left, top, right, bottom] = output.mask;
        self.target = Rect::from_min_max(pos(left, top), pos(right, bottom));
        self.active = output.active != 0;
        self.opacity = output.opacity;
        let wait = delay - (time - moved_at);
        if self.active {
            Some(Duration::ZERO)
        } else if wait > 0. {
            Some(Duration::from_secs_f64(wait))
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
        motion.update(jump, 0, true, 11., 11., &config);
        motion.update(jump, 0, true, 11.016, 11., &config);
        check(
            &motion,
            [
                (76.1518, 26.4607),
                (144.0246, 73.6099),
                (78.1382, 51.2553),
                (48.4283, 19.3713),
            ],
        );
        motion.update(jump, 0, true, 11.032, 11., &config);
        let reverse = block(3, 7);
        motion.update(reverse, 0, true, 11.048, 11.048, &config);
        motion.update(reverse, 0, true, 11.064, 11.048, &config);
        check(
            &motion,
            [
                (123.4035, 76.3556),
                (139.8238, 121.4539),
                (71.1547, 134.2377),
                (90.1739, 71.2096),
            ],
        );
        assert!(
            motion
                .update(reverse, 0, true, 12., 11.048, &config)
                .is_none()
        );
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
        motion.update(block(20, 4), 0, true, 1., 1., &config);
        motion.update(small, 0, true, 1.02, 1.02, &config);
        assert!(motion.target.min.distance(start.min) < 0.001);
        assert!(motion.update(small, 0, true, 1.07, 1.02, &config).is_none());
        assert!(motion.points[0].distance(small.right_top()) < 0.001);
        motion.update(large, 0, true, 1.08, 1.08, &config);
        assert_eq!(
            motion.update(large, 0, true, 1.13, 1.08, &config),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn space_starts_short_trails_after_dwell_including_key_repeat() {
        let mut motion = Motion::new(grid(), block(0, 0), 10.);
        let config = Cursor::default();
        motion.note_input(0, true, 11.);
        motion.note_input(0, true, 11.);
        motion.update(block(0, 0), 0, true, 11.02, 10., &config);
        assert!(!motion.active);
        motion.update(block(2, 0), 2, true, 11.03, 11.03, &config);
        assert!(!motion.active);
        motion.update(block(2, 0), 2, true, 11.046, 11.03, &config);
        assert!(motion.active);
        assert!(motion.pending_spaces.is_none());
        motion.update(block(2, 0), 2, true, 12., 11.03, &config);
        motion.note_input(2, true, 12.);
        motion.update(block(3, 0), 3, true, 12.016, 12., &config);
        assert!(motion.active);
    }

    #[test]
    fn unacknowledged_space_does_not_bypass_threshold_for_other_moves() {
        let config = Cursor::default();
        for (cancel, elapsed, col, shown) in [
            (true, 0.02, 1, true),   // another key, paste or IME commit
            (false, 1.5, 1, true),   // late program output
            (false, 0.02, 2, true),  // unrelated jump
            (false, 0.02, 1, false), // hidden cursor
        ] {
            let mut motion = Motion::new(grid(), block(0, 0), 10.);
            motion.note_input(0, true, 11.);
            if cancel {
                motion.note_input(0, false, 11.01);
            }
            motion.update(
                block(col, 0),
                col,
                shown,
                11.01 + elapsed,
                11. + elapsed,
                &config,
            );
            assert!(!motion.active);
            assert!(motion.pending_spaces.is_none());
        }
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
            motion.update(target, 0, true, 1., 1., &config);
            motion.update(target, 0, true, 1.016, 1., &config);
            let bounds = Rect::from_points(&motion.points);
            if delta.x == 0. {
                assert!((bounds.width() - size.x).abs() < 0.001);
            } else {
                assert!((bounds.height() - size.y).abs() < 0.001);
            }
            assert!(motion.active);
            motion.update(target, 0, false, 1.032, 1., &config);
            assert!(motion.opacity < 1. && motion.opacity > 0.);
            assert!(motion.update(target, 0, false, 2., 1., &config).is_none());
            assert_eq!(motion.opacity, 0.);
        }
    }
}
