// Adapter for the fields read by Kitty v0.51.1 cursor_trail.c.
#pragma once
#include <stdbool.h>
#include <math.h>
#include <string.h>
#include <stdlib.h>

typedef double monotonic_t; // seconds on Tide's monotonic presentation clock
typedef int id_type;
#define monotonic_t_to_s_double(x) (x)
static inline float gl_size(float size, float extent) { return 2.f * size / extent; }
static inline float gl_pos_x(float x, float width) { return gl_size(x, width) - 1.f; }
static inline float gl_pos_y(float y, float height) { return 1.f - gl_size(y, height); }

enum {CURSOR_BLOCK, CURSOR_HOLLOW, CURSOR_BEAM, CURSOR_UNDERLINE};
typedef struct {
    float cursor_beam_thickness, cursor_underline_thickness;
    float cursor_trail_decay_fast, cursor_trail_decay_slow;
    int cursor_trail_start_threshold_x, cursor_trail_start_threshold_y;
    double cursor_trail;
} Options;
static _Thread_local Options options;
#define OPT(x) options.x

typedef struct { double position_changed_by_client_at; } Cursor;
typedef struct {
    struct { int x, y, shape; } cursor_render_info;
    struct { float width, height; } cell_size;
    struct { bool mDECTCEM; } modes;
    struct { double expires_at; } paused_rendering;
    Cursor *cursor;
} Screen;
typedef struct {
    struct { Screen *screen; struct { float left, top; } geometry; } render_data;
    int id;
} Window;
typedef struct {
    struct { bool in_progress; } live_resize;
    float viewport_width, viewport_height;
} OSWindow;

#define CURSOR_TRAIL_HISTORY_SIZE 8

typedef struct CursorMove {
    float from_x[2], from_y[2]; // cursor edges (NDC) before the move
    float to_x[2], to_y[2];     // cursor edges (NDC) after the move
    monotonic_t at;             // zero for an unused entry
} CursorMove;

typedef struct CursorTrail {
    bool needs_render;
    bool target_updated;  // set when cursor moves to a new cell; consumed by child-monitor to fire shader events
    bool prev_edge_valid; // true once cursor_edge_* has been set at least once
    bool window_changed;  // set when the most recent cursor move was into a different window
    id_type window_id;    // the window whose cursor the trail last followed
    monotonic_t updated_at;
    monotonic_t cursor_changed_at; // time of most recent cursor position change (for custom shaders)
    float opacity;
    float corner_x[4];
    float corner_y[4];
    float previous_corner_x[4]; // corner_x as of the previous frame
    float previous_corner_y[4]; // corner_y as of the previous frame
    float cursor_edge_x[2];
    float cursor_edge_y[2];
    float prev_cursor_edge_x[2];                   // cursor_edge_x before the most recent cursor move
    float prev_cursor_edge_y[2];                   // cursor_edge_y before the most recent cursor move
    CursorMove history[CURSOR_TRAIL_HISTORY_SIZE]; // recent cursor moves that started a trail, most recent first
} CursorTrail;

