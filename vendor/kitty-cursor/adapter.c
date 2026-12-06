// Tide supplies physical pixels. Kitty owns the entire persistent trail state
// and computes the vertices, target, visibility and half-pixel stopping rule.
#include "cursor_trail.c"

typedef struct {
    float viewport[2], cell[2], origin[2], thickness[2], decay[2];
    int threshold[2], shape, visible;
    double delay, moved_at, now;
} TideCursorInput;

typedef struct {
    float corners[8], mask[4], opacity;
    int active;
} TideCursorOutput;

CursorTrail *tide_trail_new(void) { return calloc(1, sizeof(CursorTrail)); }
void tide_trail_free(CursorTrail *trail) { free(trail); }

void tide_trail_frame(CursorTrail *trail, const TideCursorInput *in, TideCursorOutput *out) {
    options = (Options){
        .cursor_beam_thickness = in->thickness[0], .cursor_underline_thickness = in->thickness[1],
        .cursor_trail_decay_fast = in->decay[0], .cursor_trail_decay_slow = in->decay[1],
        .cursor_trail_start_threshold_x = in->threshold[0], .cursor_trail_start_threshold_y = in->threshold[1],
        .cursor_trail = in->delay
    };
    Cursor cursor = {.position_changed_by_client_at = in->moved_at};
    Screen screen = {.cursor = &cursor, .cursor_render_info.shape = in->shape,
        .cell_size = {in->cell[0], in->cell[1]}, .modes.mDECTCEM = in->visible};
    Window window = {.render_data = {.screen = &screen, .geometry = {in->origin[0], in->origin[1]}}, .id = 1};
    OSWindow os = {.viewport_width = in->viewport[0], .viewport_height = in->viewport[1]};
    if (!trail->prev_edge_valid) {
        // Seed from the first visible cell, even if the shell moved just now.
        os.live_resize.in_progress = true;
        trail->opacity = in->visible ? 1.f : 0.f;
        cursor.position_changed_by_client_at = in->now - in->delay - 1.;
    } else if (!trail->needs_render && in->moved_at > trail->updated_at) {
        // egui sleeps at an idle prompt. Idle wall time predates this movement.
        trail->updated_at = in->moved_at;
    }
    update_cursor_trail(trail, &window, in->now, &os);
    const float half_w = in->viewport[0] * .5f, half_h = in->viewport[1] * .5f;
    for (int i = 0; i < 4; i++) {
        out->corners[i*2] = (1.f + trail->corner_x[i]) * half_w;
        out->corners[i*2+1] = (1.f - trail->corner_y[i]) * half_h;
    }
    out->mask[0] = (1.f + trail->cursor_edge_x[0]) * half_w;
    out->mask[1] = (1.f - trail->cursor_edge_y[0]) * half_h;
    out->mask[2] = (1.f + trail->cursor_edge_x[1]) * half_w;
    out->mask[3] = (1.f - trail->cursor_edge_y[1]) * half_h;
    out->opacity = trail->opacity;
    out->active = trail->needs_render;
}
