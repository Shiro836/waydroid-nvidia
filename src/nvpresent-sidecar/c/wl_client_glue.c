#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"
#include "presentation-time-client-protocol.h"
#include "linux-dmabuf-v1-client-protocol.h"
#include "linux-explicit-synchronization-unstable-v1-client-protocol.h"

#define MAX_PRESENT_EVENTS 4096

typedef struct {
    uint64_t tv_ns;
    uint32_t refresh_ns;
    uint32_t flags;
    uint64_t seq;
    uint64_t commit_ns;
} wl_present_event_t;

typedef struct {
    void (*pointer_enter)(void *ud, double x, double y);
    void (*pointer_leave)(void *ud);
    void (*pointer_motion)(void *ud, double x, double y);
    void (*pointer_button)(void *ud, uint32_t button, uint32_t state);
    void (*pointer_axis)(void *ud, uint32_t axis, double value);
    void (*pointer_axis_source)(void *ud, uint32_t source);
    void (*pointer_axis_stop)(void *ud, uint32_t axis);
    void (*pointer_axis_discrete)(void *ud, uint32_t axis, int32_t discrete);
    void (*pointer_frame)(void *ud);

    void (*keyboard_keymap)(void *ud, uint32_t format, int32_t fd, uint32_t size);
    void (*keyboard_enter)(void *ud);
    void (*keyboard_leave)(void *ud);
    void (*keyboard_key)(void *ud, uint32_t key, uint32_t state);
    void (*keyboard_modifiers)(void *ud, uint32_t depressed, uint32_t latched,
                               uint32_t locked, uint32_t group);
    void (*keyboard_repeat_info)(void *ud, int32_t rate, int32_t delay);

    void (*touch_down)(void *ud, int32_t id, double x, double y);
    void (*touch_up)(void *ud, int32_t id);
    void (*touch_motion)(void *ud, int32_t id, double x, double y);
    void (*touch_frame)(void *ud);
    void (*touch_cancel)(void *ud);
} nvp_input_cbs_t;

typedef struct {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct xdg_wm_base *wm_base;
    struct wp_presentation *presentation;
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *xdg_toplevel;
    struct wl_output *outputs[16];
    uint32_t output_count;
    struct wl_seat *seat;
    struct wl_pointer *pointer;
    struct wl_keyboard *keyboard;
    struct wl_touch *touch;

    nvp_input_cbs_t input_cbs;
    void *input_user_data;

    uint32_t width;
    uint32_t height;
    uint32_t configured_width;
    uint32_t configured_height;
    bool configured;
    bool pending_resize;
    bool closed;
    uint32_t presentation_clock_id;

    int32_t output_width;
    int32_t output_height;
    int32_t output_refresh_mhz;

    wl_present_event_t events[MAX_PRESENT_EVENTS];
    uint32_t event_count;
    uint32_t discarded_count;
} wl_client_window_t;

typedef struct {
    wl_client_window_t *win;
    uint64_t commit_ns;
} feedback_ctx_t;

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void feedback_sync_output(void *data, struct wp_presentation_feedback *fb,
                                 struct wl_output *output) {
    (void)data; (void)fb; (void)output;
}

static void feedback_presented(void *data, struct wp_presentation_feedback *fb,
                               uint32_t tv_sec_hi, uint32_t tv_sec_lo,
                               uint32_t tv_nsec, uint32_t refresh,
                               uint32_t seq_hi, uint32_t seq_lo,
                               uint32_t flags) {
    feedback_ctx_t *ctx = (feedback_ctx_t *)data;
    wl_client_window_t *w = ctx->win;
    if (w->event_count < MAX_PRESENT_EVENTS) {
        uint64_t sec = ((uint64_t)tv_sec_hi << 32) | tv_sec_lo;
        wl_present_event_t *ev = &w->events[w->event_count++];
        ev->tv_ns = sec * 1000000000ULL + tv_nsec;
        ev->refresh_ns = refresh;
        ev->flags = flags;
        ev->seq = ((uint64_t)seq_hi << 32) | seq_lo;
        ev->commit_ns = ctx->commit_ns;
    }
    wp_presentation_feedback_destroy(fb);
    free(ctx);
}

static void feedback_discarded(void *data, struct wp_presentation_feedback *fb) {
    feedback_ctx_t *ctx = (feedback_ctx_t *)data;
    ctx->win->discarded_count++;
    wp_presentation_feedback_destroy(fb);
    free(ctx);
}

static const struct wp_presentation_feedback_listener feedback_listener = {
    .sync_output = feedback_sync_output,
    .presented = feedback_presented,
    .discarded = feedback_discarded,
};

static void presentation_clock_id(void *data, struct wp_presentation *pres, uint32_t clk_id) {
    (void)pres;
    ((wl_client_window_t *)data)->presentation_clock_id = clk_id;
}

static const struct wp_presentation_listener presentation_listener = {
    .clock_id = presentation_clock_id,
};

static void output_geometry(void *data, struct wl_output *output, int32_t x, int32_t y,
                            int32_t pw, int32_t ph, int32_t subpixel,
                            const char *make, const char *model, int32_t transform) {
    (void)data; (void)output; (void)x; (void)y; (void)pw; (void)ph;
    (void)subpixel; (void)make; (void)model; (void)transform;
}

static void output_mode(void *data, struct wl_output *output, uint32_t flags,
                        int32_t width, int32_t height, int32_t refresh) {
    (void)output;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if ((flags & WL_OUTPUT_MODE_CURRENT) && refresh > w->output_refresh_mhz) {
        w->output_width = width;
        w->output_height = height;
        w->output_refresh_mhz = refresh;
    }
}

static void output_done(void *data, struct wl_output *output) { (void)data; (void)output; }
static void output_scale(void *data, struct wl_output *output, int32_t factor) { (void)data; (void)output; (void)factor; }
static void output_name(void *data, struct wl_output *output, const char *name) { (void)data; (void)output; (void)name; }
static void output_description(void *data, struct wl_output *output, const char *desc) { (void)data; (void)output; (void)desc; }

static const struct wl_output_listener output_listener = {
    .geometry = output_geometry,
    .mode = output_mode,
    .done = output_done,
    .scale = output_scale,
    .name = output_name,
    .description = output_description,
};

static void wm_base_ping(void *data, struct xdg_wm_base *wm_base, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm_base, serial);
}

static const struct xdg_wm_base_listener wm_base_listener = {
    .ping = wm_base_ping,
};

static void xdg_surface_configure(void *data, struct xdg_surface *xdg_surface, uint32_t serial) {
    wl_client_window_t *w = (wl_client_window_t *)data;
    xdg_surface_ack_configure(xdg_surface, serial);
    if (w->configured && w->configured_width > 0 && w->configured_height > 0 &&
        (w->configured_width != w->width || w->configured_height != w->height)) {
        w->width = w->configured_width;
        w->height = w->configured_height;
        w->pending_resize = true;
    }
    w->configured = true;
}

static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void xdg_toplevel_configure(void *data, struct xdg_toplevel *toplevel,
                                   int32_t width, int32_t height, struct wl_array *states) {
    (void)toplevel; (void)states;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (width > 0 && height > 0) {
        w->configured_width = (uint32_t)width;
        w->configured_height = (uint32_t)height;
    }
}

static void xdg_toplevel_close(void *data, struct xdg_toplevel *toplevel) {
    (void)toplevel;
    ((wl_client_window_t *)data)->closed = true;
}

static void xdg_toplevel_configure_bounds(void *data, struct xdg_toplevel *toplevel, int32_t w, int32_t h) {
    (void)data; (void)toplevel; (void)w; (void)h;
}

static void xdg_toplevel_wm_capabilities(void *data, struct xdg_toplevel *toplevel, struct wl_array *caps) {
    (void)data; (void)toplevel; (void)caps;
}

static const struct xdg_toplevel_listener xdg_toplevel_listener = {
    .configure = xdg_toplevel_configure,
    .close = xdg_toplevel_close,
    .configure_bounds = xdg_toplevel_configure_bounds,
    .wm_capabilities = xdg_toplevel_wm_capabilities,
};

/* ---------- Host wl_seat (pointer + keyboard + touch) ---------- */

static void host_ptr_enter(void *data, struct wl_pointer *ptr, uint32_t serial,
                           struct wl_surface *surface, wl_fixed_t sx, wl_fixed_t sy) {
    (void)ptr; (void)serial; (void)surface;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_enter) {
        w->input_cbs.pointer_enter(w->input_user_data, wl_fixed_to_double(sx), wl_fixed_to_double(sy));
    }
}
static void host_ptr_leave(void *data, struct wl_pointer *ptr, uint32_t serial, struct wl_surface *surface) {
    (void)ptr; (void)serial; (void)surface;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_leave) w->input_cbs.pointer_leave(w->input_user_data);
}
static void host_ptr_motion(void *data, struct wl_pointer *ptr, uint32_t time, wl_fixed_t sx, wl_fixed_t sy) {
    (void)ptr; (void)time;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_motion) {
        w->input_cbs.pointer_motion(w->input_user_data, wl_fixed_to_double(sx), wl_fixed_to_double(sy));
    }
}
static void host_ptr_button(void *data, struct wl_pointer *ptr, uint32_t serial, uint32_t time,
                            uint32_t button, uint32_t state) {
    (void)ptr; (void)serial; (void)time;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_button) w->input_cbs.pointer_button(w->input_user_data, button, state);
}
static void host_ptr_axis(void *data, struct wl_pointer *ptr, uint32_t time, uint32_t axis, wl_fixed_t val) {
    (void)ptr; (void)time;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_axis) w->input_cbs.pointer_axis(w->input_user_data, axis, wl_fixed_to_double(val));
}
static void host_ptr_frame(void *data, struct wl_pointer *ptr) {
    (void)ptr;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_frame) w->input_cbs.pointer_frame(w->input_user_data);
}
static void host_ptr_axis_source(void *data, struct wl_pointer *ptr, uint32_t src) {
    (void)ptr;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_axis_source) w->input_cbs.pointer_axis_source(w->input_user_data, src);
}
static void host_ptr_axis_stop(void *data, struct wl_pointer *ptr, uint32_t time, uint32_t axis) {
    (void)ptr; (void)time;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_axis_stop) w->input_cbs.pointer_axis_stop(w->input_user_data, axis);
}
static void host_ptr_axis_discrete(void *data, struct wl_pointer *ptr, uint32_t axis, int32_t disc) {
    (void)ptr;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.pointer_axis_discrete) w->input_cbs.pointer_axis_discrete(w->input_user_data, axis, disc);
}

static const struct wl_pointer_listener host_ptr_listener = {
    .enter = host_ptr_enter,
    .leave = host_ptr_leave,
    .motion = host_ptr_motion,
    .button = host_ptr_button,
    .axis = host_ptr_axis,
    .frame = host_ptr_frame,
    .axis_source = host_ptr_axis_source,
    .axis_stop = host_ptr_axis_stop,
    .axis_discrete = host_ptr_axis_discrete,
};

static void host_kbd_keymap(void *data, struct wl_keyboard *kbd, uint32_t format, int32_t fd, uint32_t size) {
    (void)kbd;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.keyboard_keymap) {
        w->input_cbs.keyboard_keymap(w->input_user_data, format, fd, size);
    } else if (fd >= 0) {
        close(fd);
    }
}
static void host_kbd_enter(void *data, struct wl_keyboard *kbd, uint32_t serial,
                           struct wl_surface *surface, struct wl_array *keys) {
    (void)kbd; (void)serial; (void)surface; (void)keys;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.keyboard_enter) w->input_cbs.keyboard_enter(w->input_user_data);
}
static void host_kbd_leave(void *data, struct wl_keyboard *kbd, uint32_t serial, struct wl_surface *surface) {
    (void)kbd; (void)serial; (void)surface;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.keyboard_leave) w->input_cbs.keyboard_leave(w->input_user_data);
}
static void host_kbd_key(void *data, struct wl_keyboard *kbd, uint32_t serial, uint32_t time,
                         uint32_t key, uint32_t state) {
    (void)kbd; (void)serial; (void)time;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.keyboard_key) w->input_cbs.keyboard_key(w->input_user_data, key, state);
}
static void host_kbd_modifiers(void *data, struct wl_keyboard *kbd, uint32_t serial,
                               uint32_t mods_depressed, uint32_t mods_latched,
                               uint32_t mods_locked, uint32_t group) {
    (void)kbd; (void)serial;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.keyboard_modifiers) {
        w->input_cbs.keyboard_modifiers(w->input_user_data, mods_depressed, mods_latched, mods_locked, group);
    }
}
static void host_kbd_repeat_info(void *data, struct wl_keyboard *kbd, int32_t rate, int32_t delay) {
    (void)kbd;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.keyboard_repeat_info) w->input_cbs.keyboard_repeat_info(w->input_user_data, rate, delay);
}

static const struct wl_keyboard_listener host_kbd_listener = {
    .keymap = host_kbd_keymap,
    .enter = host_kbd_enter,
    .leave = host_kbd_leave,
    .key = host_kbd_key,
    .modifiers = host_kbd_modifiers,
    .repeat_info = host_kbd_repeat_info,
};

static void host_touch_down(void *data, struct wl_touch *t, uint32_t serial, uint32_t time,
                            struct wl_surface *surf, int32_t id, wl_fixed_t x, wl_fixed_t y) {
    (void)t; (void)serial; (void)time; (void)surf;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.touch_down) {
        w->input_cbs.touch_down(w->input_user_data, id, wl_fixed_to_double(x), wl_fixed_to_double(y));
    }
}
static void host_touch_up(void *data, struct wl_touch *t, uint32_t serial, uint32_t time, int32_t id) {
    (void)t; (void)serial; (void)time;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.touch_up) w->input_cbs.touch_up(w->input_user_data, id);
}
static void host_touch_motion(void *data, struct wl_touch *t, uint32_t time, int32_t id,
                              wl_fixed_t x, wl_fixed_t y) {
    (void)t; (void)time;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.touch_motion) {
        w->input_cbs.touch_motion(w->input_user_data, id, wl_fixed_to_double(x), wl_fixed_to_double(y));
    }
}
static void host_touch_frame(void *data, struct wl_touch *t) {
    (void)t;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.touch_frame) w->input_cbs.touch_frame(w->input_user_data);
}
static void host_touch_cancel(void *data, struct wl_touch *t) {
    (void)t;
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (w->input_cbs.touch_cancel) w->input_cbs.touch_cancel(w->input_user_data);
}
static void host_touch_shape(void *data, struct wl_touch *t, int32_t id, wl_fixed_t maj, wl_fixed_t min) {
    (void)data; (void)t; (void)id; (void)maj; (void)min;
}
static void host_touch_orientation(void *data, struct wl_touch *t, int32_t id, wl_fixed_t ori) {
    (void)data; (void)t; (void)id; (void)ori;
}

static const struct wl_touch_listener host_touch_listener = {
    .down = host_touch_down,
    .up = host_touch_up,
    .motion = host_touch_motion,
    .frame = host_touch_frame,
    .cancel = host_touch_cancel,
    .shape = host_touch_shape,
    .orientation = host_touch_orientation,
};

static void host_seat_caps(void *data, struct wl_seat *seat, uint32_t caps) {
    wl_client_window_t *w = (wl_client_window_t *)data;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !w->pointer) {
        w->pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(w->pointer, &host_ptr_listener, w);
    }
    if ((caps & WL_SEAT_CAPABILITY_KEYBOARD) && !w->keyboard) {
        w->keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(w->keyboard, &host_kbd_listener, w);
    }
    if ((caps & WL_SEAT_CAPABILITY_TOUCH) && !w->touch) {
        w->touch = wl_seat_get_touch(seat);
        wl_touch_add_listener(w->touch, &host_touch_listener, w);
    }
}
static void host_seat_name(void *data, struct wl_seat *seat, const char *name) {
    (void)data; (void)seat; (void)name;
}
static const struct wl_seat_listener host_seat_listener = {
    .capabilities = host_seat_caps,
    .name = host_seat_name,
};

static void registry_global(void *data, struct wl_registry *reg, uint32_t name,
                            const char *iface, uint32_t version) {
    wl_client_window_t *w = (wl_client_window_t *)data;
    if (strcmp(iface, wl_compositor_interface.name) == 0) {
        uint32_t v = version < 4 ? version : 4;
        w->compositor = wl_registry_bind(reg, name, &wl_compositor_interface, v);
    } else if (strcmp(iface, xdg_wm_base_interface.name) == 0) {
        uint32_t v = version < 2 ? version : 2;
        w->wm_base = wl_registry_bind(reg, name, &xdg_wm_base_interface, v);
        xdg_wm_base_add_listener(w->wm_base, &wm_base_listener, w);
    } else if (strcmp(iface, wp_presentation_interface.name) == 0) {
        w->presentation = wl_registry_bind(reg, name, &wp_presentation_interface, 1);
        wp_presentation_add_listener(w->presentation, &presentation_listener, w);
    } else if (strcmp(iface, wl_output_interface.name) == 0 && w->output_count < 16) {
        uint32_t v = version < 4 ? version : 4;
        struct wl_output *out = wl_registry_bind(reg, name, &wl_output_interface, v);
        w->outputs[w->output_count++] = out;
        wl_output_add_listener(out, &output_listener, w);
    } else if (strcmp(iface, wl_seat_interface.name) == 0 && !w->seat) {
        uint32_t v = version < 7 ? version : 7;
        w->seat = wl_registry_bind(reg, name, &wl_seat_interface, v);
        wl_seat_add_listener(w->seat, &host_seat_listener, w);
    }
}

static void registry_global_remove(void *data, struct wl_registry *reg, uint32_t name) {
    (void)data; (void)reg; (void)name;
}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

wl_client_window_t *nvp_wl_win_create(const char *display_name, const char *title,
                                      uint32_t width, uint32_t height, bool fullscreen) {
    wl_client_window_t *w = calloc(1, sizeof(*w));
    if (!w) return NULL;
    w->width = width;
    w->height = height;
    w->presentation_clock_id = UINT32_MAX;

    w->display = wl_display_connect(display_name);
    if (!w->display) {
        free(w);
        return NULL;
    }

    w->registry = wl_display_get_registry(w->display);
    wl_registry_add_listener(w->registry, &registry_listener, w);
    wl_display_roundtrip(w->display);
    wl_display_roundtrip(w->display);

    if (!w->compositor || !w->wm_base) {
        for (uint32_t i = 0; i < w->output_count; i++) wl_output_destroy(w->outputs[i]);
        if (w->registry) wl_registry_destroy(w->registry);
        wl_display_disconnect(w->display);
        free(w);
        return NULL;
    }

    /* Auto-detect initial window size from the fastest active host output when 0 is requested. */
    if (w->width == 0 || w->height == 0) {
        w->width = w->output_width > 0 ? (uint32_t)w->output_width : 1920u;
        w->height = w->output_height > 0 ? (uint32_t)w->output_height : 1080u;
    }

    w->surface = wl_compositor_create_surface(w->compositor);
    w->xdg_surface = xdg_wm_base_get_xdg_surface(w->wm_base, w->surface);
    xdg_surface_add_listener(w->xdg_surface, &xdg_surface_listener, w);

    w->xdg_toplevel = xdg_surface_get_toplevel(w->xdg_surface);
    xdg_toplevel_add_listener(w->xdg_toplevel, &xdg_toplevel_listener, w);
    xdg_toplevel_set_title(w->xdg_toplevel, title ? title : "nvpresent-sidecar");
    xdg_toplevel_set_app_id(w->xdg_toplevel, "nvpresent-sidecar");
    if (fullscreen) {
        xdg_toplevel_set_fullscreen(w->xdg_toplevel, NULL);
    }

    wl_surface_commit(w->surface);
    wl_display_roundtrip(w->display);

    int tries = 0;
    while (!w->configured && tries++ < 50) {
        wl_display_dispatch(w->display);
    }

    if (w->configured_width > 0 && w->configured_height > 0 && fullscreen) {
        w->width = w->configured_width;
        w->height = w->configured_height;
    }
    w->pending_resize = false;

    return w;
}

void *nvp_wl_win_get_display(wl_client_window_t *w) { return w ? w->display : NULL; }
void *nvp_wl_win_get_surface(wl_client_window_t *w) { return w ? w->surface : NULL; }
uint32_t nvp_wl_win_get_width(wl_client_window_t *w) { return w ? w->width : 0; }
uint32_t nvp_wl_win_get_height(wl_client_window_t *w) { return w ? w->height : 0; }
int32_t nvp_wl_win_get_output_width(wl_client_window_t *w) { return w ? w->output_width : 0; }
int32_t nvp_wl_win_get_output_height(wl_client_window_t *w) { return w ? w->output_height : 0; }
int32_t nvp_wl_win_get_output_refresh_mhz(wl_client_window_t *w) { return w ? w->output_refresh_mhz : 0; }
uint32_t nvp_wl_win_get_presentation_clock_id(wl_client_window_t *w) { return w ? w->presentation_clock_id : UINT32_MAX; }
bool nvp_wl_win_is_closed(wl_client_window_t *w) { return !w || w->closed; }

bool nvp_wl_win_take_resize(wl_client_window_t *w, uint32_t *out_w, uint32_t *out_h) {
    if (!w || !w->pending_resize) return false;
    w->pending_resize = false;
    if (out_w) *out_w = w->width;
    if (out_h) *out_h = w->height;
    return true;
}

void nvp_wl_win_arm_presentation_feedback(wl_client_window_t *w) {
    if (!w || !w->presentation || !w->surface) return;
    feedback_ctx_t *ctx = calloc(1, sizeof(*ctx));
    if (!ctx) return;
    ctx->win = w;
    ctx->commit_ns = monotonic_ns();
    struct wp_presentation_feedback *fb = wp_presentation_feedback(w->presentation, w->surface);
    wp_presentation_feedback_add_listener(fb, &feedback_listener, ctx);
    wl_display_flush(w->display);
}

int nvp_wl_win_dispatch_nonblock(wl_client_window_t *w) {
    if (!w || !w->display) return -1;
    wl_display_dispatch_pending(w->display);
    wl_display_flush(w->display);
    if (wl_display_prepare_read(w->display) == 0) {
        struct pollfd pfd = {
            .fd = wl_display_get_fd(w->display),
            .events = POLLIN,
        };
        if (poll(&pfd, 1, 0) > 0 && (pfd.revents & POLLIN)) {
            wl_display_read_events(w->display);
        } else {
            wl_display_cancel_read(w->display);
        }
        wl_display_dispatch_pending(w->display);
    }
    return 0;
}

void nvp_wl_win_roundtrip(wl_client_window_t *w) {
    if (w && w->display) wl_display_roundtrip(w->display);
}

uint32_t nvp_wl_win_get_present_events(wl_client_window_t *w, wl_present_event_t *out, uint32_t cap) {
    if (!w || !out) return 0;
    uint32_t n = w->event_count < cap ? w->event_count : cap;
    memcpy(out, w->events, n * sizeof(wl_present_event_t));
    return n;
}

uint32_t nvp_wl_win_get_discarded_count(wl_client_window_t *w) {
    return w ? w->discarded_count : 0;
}

void nvp_wl_win_set_input_callbacks(wl_client_window_t *w, const nvp_input_cbs_t *cbs, void *user_data) {
    if (!w) return;
    if (cbs) {
        w->input_cbs = *cbs;
    } else {
        memset(&w->input_cbs, 0, sizeof(w->input_cbs));
    }
    w->input_user_data = user_data;
}

void nvp_wl_win_destroy(wl_client_window_t *w) {
    if (!w) return;
    if (w->touch) wl_touch_destroy(w->touch);
    if (w->keyboard) wl_keyboard_destroy(w->keyboard);
    if (w->pointer) wl_pointer_destroy(w->pointer);
    if (w->seat) wl_seat_destroy(w->seat);
    if (w->xdg_toplevel) xdg_toplevel_destroy(w->xdg_toplevel);
    if (w->xdg_surface) xdg_surface_destroy(w->xdg_surface);
    if (w->surface) wl_surface_destroy(w->surface);
    if (w->presentation) wp_presentation_destroy(w->presentation);
    for (uint32_t i = 0; i < w->output_count; i++) {
        if (w->outputs[i]) wl_output_destroy(w->outputs[i]);
    }
    if (w->wm_base) xdg_wm_base_destroy(w->wm_base);
    if (w->compositor) wl_compositor_destroy(w->compositor);
    if (w->registry) wl_registry_destroy(w->registry);
    if (w->display) wl_display_disconnect(w->display);
    free(w);
}

/* ---------- Synthetic dma-buf + explicit-sync + wl_shm subsurface producer ---------- */

typedef struct {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_compositor *compositor;
    struct wl_subcompositor *subcompositor;
    struct wl_shm *shm;
    struct xdg_wm_base *wm_base;
    struct zwp_linux_dmabuf_v1 *dmabuf;
    struct zwp_linux_explicit_synchronization_v1 *explicit_sync;
    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *xdg_toplevel;
    struct zwp_linux_surface_synchronization_v1 *surface_sync;

    struct wl_surface *sub_surface;
    struct wl_subsurface *subsurface;
    struct wl_buffer *sub_shm_buf;

    bool configured;
    bool closed;
    uint32_t format_count;
    uint32_t configured_width;
    uint32_t configured_height;
    uint32_t configure_count;
    uint32_t fenced_releases;
    uint32_t immediate_releases;
} dmabuf_producer_t;

static void prod_wm_ping(void *data, struct xdg_wm_base *wm, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm, serial);
}
static const struct xdg_wm_base_listener prod_wm_listener = { .ping = prod_wm_ping };

static void prod_xdg_surf_cfg(void *data, struct xdg_surface *s, uint32_t serial) {
    dmabuf_producer_t *p = (dmabuf_producer_t *)data;
    xdg_surface_ack_configure(s, serial);
    p->configured = true;
    p->configure_count++;
}
static const struct xdg_surface_listener prod_xdg_surf_listener = { .configure = prod_xdg_surf_cfg };

static void prod_toplevel_cfg(void *data, struct xdg_toplevel *t, int32_t w, int32_t h, struct wl_array *st) {
    (void)t; (void)st;
    dmabuf_producer_t *p = (dmabuf_producer_t *)data;
    if (w > 0 && h > 0) {
        p->configured_width = (uint32_t)w;
        p->configured_height = (uint32_t)h;
    }
}
static void prod_toplevel_close(void *data, struct xdg_toplevel *t) {
    (void)t;
    ((dmabuf_producer_t *)data)->closed = true;
}
static void prod_toplevel_bounds(void *data, struct xdg_toplevel *t, int32_t w, int32_t h) {
    (void)data; (void)t; (void)w; (void)h;
}
static void prod_toplevel_caps(void *data, struct xdg_toplevel *t, struct wl_array *c) {
    (void)data; (void)t; (void)c;
}
static const struct xdg_toplevel_listener prod_toplevel_listener = {
    .configure = prod_toplevel_cfg,
    .close = prod_toplevel_close,
    .configure_bounds = prod_toplevel_bounds,
    .wm_capabilities = prod_toplevel_caps,
};

static void prod_dmabuf_fmt(void *data, struct zwp_linux_dmabuf_v1 *d, uint32_t fmt) {
    (void)d; (void)fmt;
    ((dmabuf_producer_t *)data)->format_count++;
}
static void prod_dmabuf_mod(void *data, struct zwp_linux_dmabuf_v1 *d, uint32_t fmt, uint32_t hi, uint32_t lo) {
    (void)d; (void)fmt; (void)hi; (void)lo;
    ((dmabuf_producer_t *)data)->format_count++;
}
static const struct zwp_linux_dmabuf_v1_listener prod_dmabuf_listener = {
    .format = prod_dmabuf_fmt,
    .modifier = prod_dmabuf_mod,
};

static void prod_release_fenced(void *data, struct zwp_linux_buffer_release_v1 *rel, int32_t fence_fd) {
    dmabuf_producer_t *p = (dmabuf_producer_t *)data;
    p->fenced_releases++;
    if (fence_fd >= 0) close(fence_fd);
    zwp_linux_buffer_release_v1_destroy(rel);
}
static void prod_release_immed(void *data, struct zwp_linux_buffer_release_v1 *rel) {
    dmabuf_producer_t *p = (dmabuf_producer_t *)data;
    p->immediate_releases++;
    zwp_linux_buffer_release_v1_destroy(rel);
}
static const struct zwp_linux_buffer_release_v1_listener prod_release_listener = {
    .fenced_release = prod_release_fenced,
    .immediate_release = prod_release_immed,
};

static void prod_reg_global(void *data, struct wl_registry *reg, uint32_t name,
                            const char *iface, uint32_t version) {
    dmabuf_producer_t *p = (dmabuf_producer_t *)data;
    if (strcmp(iface, wl_compositor_interface.name) == 0) {
        p->compositor = wl_registry_bind(reg, name, &wl_compositor_interface, version < 4 ? version : 4);
    } else if (strcmp(iface, wl_subcompositor_interface.name) == 0) {
        p->subcompositor = wl_registry_bind(reg, name, &wl_subcompositor_interface, 1);
    } else if (strcmp(iface, wl_shm_interface.name) == 0) {
        p->shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    } else if (strcmp(iface, xdg_wm_base_interface.name) == 0) {
        p->wm_base = wl_registry_bind(reg, name, &xdg_wm_base_interface, version < 2 ? version : 2);
        xdg_wm_base_add_listener(p->wm_base, &prod_wm_listener, p);
    } else if (strcmp(iface, zwp_linux_dmabuf_v1_interface.name) == 0) {
        uint32_t v = version < 3 ? version : 3;
        p->dmabuf = wl_registry_bind(reg, name, &zwp_linux_dmabuf_v1_interface, v);
        zwp_linux_dmabuf_v1_add_listener(p->dmabuf, &prod_dmabuf_listener, p);
    } else if (strcmp(iface, zwp_linux_explicit_synchronization_v1_interface.name) == 0) {
        uint32_t v = version < 2 ? version : 2;
        p->explicit_sync = wl_registry_bind(reg, name, &zwp_linux_explicit_synchronization_v1_interface, v);
    }
}
static void prod_reg_remove(void *data, struct wl_registry *reg, uint32_t name) {
    (void)data; (void)reg; (void)name;
}
static const struct wl_registry_listener prod_reg_listener = {
    .global = prod_reg_global,
    .global_remove = prod_reg_remove,
};

dmabuf_producer_t *dmabuf_producer_connect(const char *socket_name) {
    dmabuf_producer_t *p = calloc(1, sizeof(*p));
    if (!p) return NULL;
    p->display = wl_display_connect(socket_name);
    if (!p->display) {
        free(p);
        return NULL;
    }
    p->registry = wl_display_get_registry(p->display);
    wl_registry_add_listener(p->registry, &prod_reg_listener, p);
    wl_display_roundtrip(p->display);
    wl_display_roundtrip(p->display);
    if (!p->compositor || !p->dmabuf) {
        wl_display_disconnect(p->display);
        free(p);
        return NULL;
    }
    p->surface = wl_compositor_create_surface(p->compositor);
    if (p->wm_base) {
        p->xdg_surface = xdg_wm_base_get_xdg_surface(p->wm_base, p->surface);
        xdg_surface_add_listener(p->xdg_surface, &prod_xdg_surf_listener, p);
        p->xdg_toplevel = xdg_surface_get_toplevel(p->xdg_surface);
        xdg_toplevel_add_listener(p->xdg_toplevel, &prod_toplevel_listener, p);
        xdg_toplevel_set_title(p->xdg_toplevel, "Waydroid Synthetic Producer");
    }
    if (p->explicit_sync) {
        p->surface_sync = zwp_linux_explicit_synchronization_v1_get_synchronization(
            p->explicit_sync, p->surface);
    }
    wl_surface_commit(p->surface);
    wl_display_roundtrip(p->display);
    return p;
}

void *dmabuf_producer_create_buffer(dmabuf_producer_t *p, int fd, uint32_t width, uint32_t height,
                                    uint32_t stride, uint32_t offset, uint32_t drm_format,
                                    uint64_t modifier) {
    if (!p || !p->dmabuf) return NULL;
    struct zwp_linux_buffer_params_v1 *params = zwp_linux_dmabuf_v1_create_params(p->dmabuf);
    zwp_linux_buffer_params_v1_add(params, fd, 0, offset, stride,
                                   (uint32_t)(modifier >> 32),
                                   (uint32_t)(modifier & 0xffffffffULL));
    struct wl_buffer *buf = zwp_linux_buffer_params_v1_create_immed(
        params, (int32_t)width, (int32_t)height, drm_format, 0);
    zwp_linux_buffer_params_v1_destroy(params);
    wl_display_roundtrip(p->display);
    return buf;
}

bool dmabuf_producer_attach_shm_subsurface(dmabuf_producer_t *p, int32_t x, int32_t y,
                                           uint32_t width, uint32_t height) {
    if (!p || !p->compositor || !p->subcompositor || !p->shm || !p->surface) return false;
    size_t stride = (size_t)width * 4u;
    size_t sz = stride * (size_t)height;
    int fd = memfd_create("nvpresent-sub-shm", MFD_CLOEXEC);
    if (fd < 0) return false;
    if (ftruncate(fd, (off_t)sz) < 0) {
        close(fd);
        return false;
    }
    uint32_t *pix = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (pix == MAP_FAILED) {
        close(fd);
        return false;
    }
    /* Premultiplied ARGB8888 semi-transparent cursor/badge pattern */
    for (uint32_t py = 0; py < height; py++) {
        for (uint32_t px = 0; px < width; px++) {
            bool border = (px < 3 || py < 3 || px + 3 >= width || py + 3 >= height);
            pix[py * width + px] = border ? 0xff00ff88u : 0xb0103060u;
        }
    }
    munmap(pix, sz);

    struct wl_shm_pool *pool = wl_shm_create_pool(p->shm, fd, (int32_t)sz);
    close(fd);
    p->sub_shm_buf = wl_shm_pool_create_buffer(pool, 0, (int32_t)width, (int32_t)height,
                                               (int32_t)stride, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);

    p->sub_surface = wl_compositor_create_surface(p->compositor);
    p->subsurface = wl_subcompositor_get_subsurface(p->subcompositor, p->sub_surface, p->surface);
    wl_subsurface_set_position(p->subsurface, x, y);
    wl_subsurface_set_desync(p->subsurface);
    wl_surface_attach(p->sub_surface, p->sub_shm_buf, 0, 0);
    wl_surface_damage_buffer(p->sub_surface, 0, 0, (int32_t)width, (int32_t)height);
    wl_surface_commit(p->sub_surface);
    wl_display_roundtrip(p->display);
    return true;
}

void dmabuf_producer_commit(dmabuf_producer_t *p, void *wl_buffer, uint32_t width, uint32_t height,
                            int32_t acquire_fence_fd, bool request_release) {
    if (!p || !p->surface) return;
    wl_surface_attach(p->surface, (struct wl_buffer *)wl_buffer, 0, 0);
    wl_surface_damage_buffer(p->surface, 0, 0, (int32_t)width, (int32_t)height);
    if (p->surface_sync) {
        if (acquire_fence_fd >= 0) {
            zwp_linux_surface_synchronization_v1_set_acquire_fence(p->surface_sync, acquire_fence_fd);
        }
        if (request_release) {
            struct zwp_linux_buffer_release_v1 *rel =
                zwp_linux_surface_synchronization_v1_get_release(p->surface_sync);
            zwp_linux_buffer_release_v1_add_listener(rel, &prod_release_listener, p);
        }
    }
    wl_surface_commit(p->surface);
    wl_display_flush(p->display);

    /* Non-blocking dispatch so configure & release events arrive continuously */
    wl_display_dispatch_pending(p->display);
    if (wl_display_prepare_read(p->display) == 0) {
        struct pollfd pfd = { .fd = wl_display_get_fd(p->display), .events = POLLIN };
        if (poll(&pfd, 1, 0) > 0 && (pfd.revents & POLLIN)) {
            wl_display_read_events(p->display);
        } else {
            wl_display_cancel_read(p->display);
        }
        wl_display_dispatch_pending(p->display);
    }
}

void dmabuf_producer_get_stats(dmabuf_producer_t *p, uint32_t *out_cfg_w, uint32_t *out_cfg_h,
                               uint32_t *out_cfg_count, uint32_t *out_fenced_rel,
                               uint32_t *out_immed_rel) {
    if (!p) return;
    wl_display_roundtrip(p->display);
    if (out_cfg_w) *out_cfg_w = p->configured_width;
    if (out_cfg_h) *out_cfg_h = p->configured_height;
    if (out_cfg_count) *out_cfg_count = p->configure_count;
    if (out_fenced_rel) *out_fenced_rel = p->fenced_releases;
    if (out_immed_rel) *out_immed_rel = p->immediate_releases;
}

void dmabuf_producer_destroy_buffer(void *wl_buffer) {
    if (wl_buffer) wl_buffer_destroy((struct wl_buffer *)wl_buffer);
}

void dmabuf_producer_destroy(dmabuf_producer_t *p) {
    if (!p) return;
    if (p->subsurface) wl_subsurface_destroy(p->subsurface);
    if (p->sub_surface) wl_surface_destroy(p->sub_surface);
    if (p->sub_shm_buf) wl_buffer_destroy(p->sub_shm_buf);
    if (p->surface_sync) zwp_linux_surface_synchronization_v1_destroy(p->surface_sync);
    if (p->explicit_sync) zwp_linux_explicit_synchronization_v1_destroy(p->explicit_sync);
    if (p->xdg_toplevel) xdg_toplevel_destroy(p->xdg_toplevel);
    if (p->xdg_surface) xdg_surface_destroy(p->xdg_surface);
    if (p->surface) wl_surface_destroy(p->surface);
    if (p->dmabuf) zwp_linux_dmabuf_v1_destroy(p->dmabuf);
    if (p->wm_base) xdg_wm_base_destroy(p->wm_base);
    if (p->shm) wl_shm_destroy(p->shm);
    if (p->subcompositor) wl_subcompositor_destroy(p->subcompositor);
    if (p->compositor) wl_compositor_destroy(p->compositor);
    if (p->registry) wl_registry_destroy(p->registry);
    if (p->display) wl_display_disconnect(p->display);
    free(p);
}
