#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include <wayland-server.h>
#include "xdg-shell-server-protocol.h"
#include "linux-dmabuf-v1-server-protocol.h"
#include "presentation-time-server-protocol.h"
#include "viewporter-server-protocol.h"
#include "linux-explicit-synchronization-unstable-v1-server-protocol.h"

#define DRM_FORMAT_XRGB8888 0x34325258u
#define DRM_FORMAT_ARGB8888 0x34325241u
#define DRM_FORMAT_XBGR8888 0x34324258u
#define DRM_FORMAT_ABGR8888 0x34324241u

#define MAX_MODIFIERS 64
#define MAX_PENDING_FRAMES 64

typedef struct {
    uint64_t buffer_id;
    int fd;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t offset;
    uint32_t drm_format;
    uint64_t modifier;
    int acquire_fence_fd;
    bool is_shm;
    uint8_t *shm_rgba;
    uint32_t shm_len;
} wl_srv_frame_t;

typedef struct {
    bool active;
    int32_t x;
    int32_t y;
    uint32_t width;
    uint32_t height;
    uint64_t generation;
    const uint8_t *rgba_ptr;
    uint32_t rgba_len;
} wl_srv_overlay_t;

typedef void (*wl_srv_buffer_destroy_cb)(void *user_data, uint64_t buffer_id);

typedef struct wl_srv_state wl_srv_state_t;

typedef struct {
    wl_srv_state_t *srv;
    struct wl_resource *resource;
    uint64_t buffer_id;
    int fd;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t offset;
    uint32_t drm_format;
    uint64_t modifier;
} dmabuf_buffer_t;

typedef struct {
    wl_srv_state_t *srv;
    int fd;
    uint32_t offset;
    uint32_t stride;
    uint64_t modifier;
    bool has_plane0;
} dmabuf_params_t;

typedef struct {
    wl_srv_state_t *srv;
    struct wl_resource *surface_res;
    struct wl_resource *subsurf_res;
    struct wl_resource *sync_res;
    struct wl_resource *pending_buffer;
    struct wl_resource *pending_release;
    int pending_acquire_fence;
    bool is_subsurface;
    bool is_toplevel;
    bool is_cursor;
    int32_t sub_x;
    int32_t sub_y;
    struct wl_list pending_callbacks;
    struct wl_list pending_feedbacks;
} srv_surface_t;

typedef struct {
    struct wl_list link;
    struct wl_resource *resource;
} res_node_t;

typedef struct {
    struct wl_list link;
    struct wl_resource *xdg_surface;
    struct wl_resource *xdg_toplevel;
} toplevel_node_t;

struct wl_srv_state {
    struct wl_display *display;
    struct wl_event_loop *loop;
    char socket_name[128];

    uint32_t guest_width;
    uint32_t guest_height;
    int32_t guest_refresh_mhz;

    uint64_t modifiers[MAX_MODIFIERS];
    uint32_t modifier_count;
    int format_table_fd;
    uint32_t format_table_size;

    uint64_t next_buffer_id;
    uint32_t next_serial;

    wl_srv_frame_t queue[MAX_PENDING_FRAMES];
    struct wl_resource *queue_buffers[MAX_PENDING_FRAMES];
    struct wl_resource *queue_releases[MAX_PENDING_FRAMES];
    uint32_t queue_head;
    uint32_t queue_tail;
    uint32_t queue_count;

    /* Latest wl_shm subsurface overlay (cursor / Android overlay layer) */
    bool overlay_active;
    int32_t overlay_x;
    int32_t overlay_y;
    uint32_t overlay_w;
    uint32_t overlay_h;
    uint64_t overlay_gen;
    uint8_t *overlay_rgba;
    uint32_t overlay_rgba_len;

    struct wl_list active_callbacks;
    struct wl_list active_feedbacks;
    struct wl_list outputs;
    struct wl_list toplevels;
    bool has_subsurfaces;
    dev_t drm_dev;

    struct wl_resource *seat_pointer;
    struct wl_resource *seat_keyboard;
    struct wl_resource *seat_touch;
    struct wl_resource *focused_surface;

    /* Cached host keymap for late-connecting guests */
    int cached_keymap_fd;
    uint32_t cached_keymap_format;
    uint32_t cached_keymap_size;
    int32_t cached_repeat_rate;
    int32_t cached_repeat_delay;

    wl_srv_buffer_destroy_cb destroy_cb;
    void *destroy_user_data;
};

static uint32_t monotonic_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)((uint64_t)ts.tv_sec * 1000ULL + (uint64_t)ts.tv_nsec / 1000000ULL);
}

static void free_res_list(struct wl_list *list) {
    res_node_t *n, *tmp;
    wl_list_for_each_safe(n, tmp, list, link) {
        wl_list_remove(&n->link);
        free(n);
    }
}

/* Convert a wl_shm_buffer into tightly packed RGBA8 pixels (caller frees). */
static uint8_t *copy_shm_buffer_rgba(struct wl_shm_buffer *shm, uint32_t *out_w, uint32_t *out_h,
                                     uint32_t *out_len) {
    int32_t w = wl_shm_buffer_get_width(shm);
    int32_t h = wl_shm_buffer_get_height(shm);
    int32_t stride = wl_shm_buffer_get_stride(shm);
    uint32_t fmt = wl_shm_buffer_get_format(shm);
    if (w <= 0 || h <= 0 || stride < w * 4) return NULL;

    size_t dst_len = (size_t)w * (size_t)h * 4u;
    uint8_t *dst = malloc(dst_len);
    if (!dst) return NULL;

    wl_shm_buffer_begin_access(shm);
    const uint8_t *src = wl_shm_buffer_get_data(shm);
    bool swap_rb = (fmt == WL_SHM_FORMAT_ARGB8888 || fmt == WL_SHM_FORMAT_XRGB8888);
    bool opaque = (fmt == WL_SHM_FORMAT_XRGB8888 || fmt == WL_SHM_FORMAT_XBGR8888);

    for (int32_t y = 0; y < h; y++) {
        const uint8_t *srow = src + (size_t)y * (size_t)stride;
        uint8_t *drow = dst + (size_t)y * (size_t)w * 4u;
        if (!swap_rb && !opaque) {
            memcpy(drow, srow, (size_t)w * 4u);
        } else {
            for (int32_t x = 0; x < w; x++) {
                uint8_t c0 = srow[x * 4 + 0];
                uint8_t c1 = srow[x * 4 + 1];
                uint8_t c2 = srow[x * 4 + 2];
                uint8_t c3 = opaque ? 0xffu : srow[x * 4 + 3];
                if (swap_rb) {
                    drow[x * 4 + 0] = c2;
                    drow[x * 4 + 1] = c1;
                    drow[x * 4 + 2] = c0;
                    drow[x * 4 + 3] = c3;
                } else {
                    drow[x * 4 + 0] = c0;
                    drow[x * 4 + 1] = c1;
                    drow[x * 4 + 2] = c2;
                    drow[x * 4 + 3] = c3;
                }
            }
        }
    }
    wl_shm_buffer_end_access(shm);

    *out_w = (uint32_t)w;
    *out_h = (uint32_t)h;
    *out_len = (uint32_t)dst_len;
    return dst;
}

/* ---------- wl_buffer (dmabuf) ---------- */

static void dmabuf_buffer_destroy_req(struct wl_client *client, struct wl_resource *res) {
    wl_resource_destroy(res);
}
static const struct wl_buffer_interface dmabuf_buffer_iface = {
    .destroy = dmabuf_buffer_destroy_req,
};
static void dmabuf_buffer_res_destroy(struct wl_resource *res) {
    dmabuf_buffer_t *buf = wl_resource_get_user_data(res);
    if (!buf) return;
    if (buf->srv) {
        for (uint32_t i = 0; i < MAX_PENDING_FRAMES; i++) {
            if (buf->srv->queue_buffers[i] == res) {
                buf->srv->queue_buffers[i] = NULL;
            }
        }
        if (buf->srv->destroy_cb) {
            buf->srv->destroy_cb(buf->srv->destroy_user_data, buf->buffer_id);
        }
    }
    if (buf->fd >= 0) close(buf->fd);
    free(buf);
}

/* ---------- zwp_linux_dmabuf_v1 ---------- */

static void params_destroy_req(struct wl_client *client, struct wl_resource *res) { wl_resource_destroy(res); }
static void params_res_destroy(struct wl_resource *res) {
    dmabuf_params_t *p = wl_resource_get_user_data(res);
    if (!p) return;
    if (p->fd >= 0) close(p->fd);
    free(p);
}
static void params_add_req(struct wl_client *client, struct wl_resource *res,
                           int32_t fd, uint32_t plane_idx, uint32_t offset,
                           uint32_t stride, uint32_t mod_hi, uint32_t mod_lo) {
    dmabuf_params_t *p = wl_resource_get_user_data(res);
    if (plane_idx == 0) {
        if (p->fd >= 0) close(p->fd);
        p->fd = fd;
        p->offset = offset;
        p->stride = stride;
        p->modifier = ((uint64_t)mod_hi << 32) | (uint64_t)mod_lo;
        p->has_plane0 = true;
    } else {
        close(fd);
    }
}

static struct wl_resource *create_dmabuf_buffer(struct wl_client *client,
                                                struct wl_resource *params_res,
                                                uint32_t buffer_new_id,
                                                int32_t width, int32_t height,
                                                uint32_t format) {
    dmabuf_params_t *p = wl_resource_get_user_data(params_res);
    if (!p->has_plane0 || p->fd < 0 || width <= 0 || height <= 0) return NULL;
    dmabuf_buffer_t *buf = calloc(1, sizeof(*buf));
    if (!buf) return NULL;
    buf->srv = p->srv;
    buf->buffer_id = ++p->srv->next_buffer_id;
    buf->fd = p->fd;
    p->fd = -1;
    p->has_plane0 = false;
    buf->width = (uint32_t)width;
    buf->height = (uint32_t)height;
    buf->stride = p->stride;
    buf->offset = p->offset;
    buf->drm_format = format;
    buf->modifier = p->modifier;

    struct wl_resource *buf_res = wl_resource_create(client, &wl_buffer_interface, 1, buffer_new_id);
    if (!buf_res) {
        close(buf->fd);
        free(buf);
        return NULL;
    }
    buf->resource = buf_res;
    wl_resource_set_implementation(buf_res, &dmabuf_buffer_iface, buf, dmabuf_buffer_res_destroy);
    return buf_res;
}

static void params_create_req(struct wl_client *client, struct wl_resource *res,
                              int32_t width, int32_t height, uint32_t format, uint32_t flags) {
    (void)flags;
    struct wl_resource *buf_res = create_dmabuf_buffer(client, res, 0, width, height, format);
    if (buf_res) zwp_linux_buffer_params_v1_send_created(res, buf_res);
    else zwp_linux_buffer_params_v1_send_failed(res);
}

static void params_create_immed_req(struct wl_client *client, struct wl_resource *res,
                                    uint32_t buffer_id, int32_t width, int32_t height,
                                    uint32_t format, uint32_t flags) {
    (void)flags;
    if (!create_dmabuf_buffer(client, res, buffer_id, width, height, format)) {
        wl_resource_post_error(res, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_INVALID_DIMENSIONS,
                               "failed to import dmabuf");
    }
}

static const struct zwp_linux_buffer_params_v1_interface params_iface = {
    .destroy = params_destroy_req,
    .add = params_add_req,
    .create = params_create_req,
    .create_immed = params_create_immed_req,
};

static void dmabuf_feedback_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static const struct zwp_linux_dmabuf_feedback_v1_interface dmabuf_feedback_iface = {
    .destroy = dmabuf_feedback_destroy_req,
};

/* Locate the NVIDIA DRM render node dev_t so hwcomposer selects same-GPU zero-copy present. */
static dev_t find_nvidia_render_dev(void) {
    DIR *dir = opendir("/sys/class/drm");
    if (dir) {
        struct dirent *ent;
        while ((ent = readdir(dir)) != NULL) {
            if (strncmp(ent->d_name, "renderD", 7) != 0) continue;
            char path[256];
            snprintf(path, sizeof(path), "/sys/class/drm/%s/device/uevent", ent->d_name);
            FILE *f = fopen(path, "r");
            if (!f) continue;
            bool is_nv = false;
            char line[256];
            while (fgets(line, sizeof(line), f)) {
                if (strncmp(line, "DRIVER=nvidia", 13) == 0 &&
                    (line[13] == '\n' || line[13] == '\0')) {
                    is_nv = true;
                    break;
                }
            }
            fclose(f);
            if (is_nv) {
                char devpath[256];
                snprintf(devpath, sizeof(devpath), "/dev/dri/%s", ent->d_name);
                struct stat st;
                if (stat(devpath, &st) == 0) {
                    closedir(dir);
                    return st.st_rdev;
                }
            }
        }
        closedir(dir);
    }
    struct stat st;
    if (stat("/dev/dri/renderD128", &st) == 0) return st.st_rdev;
    return 0;
}

static void send_dmabuf_feedback(wl_srv_state_t *srv, struct wl_resource *fb_res) {
    if (srv->format_table_fd >= 0 && srv->format_table_size > 0) {
        zwp_linux_dmabuf_feedback_v1_send_format_table(fb_res, srv->format_table_fd, srv->format_table_size);
    }
    struct wl_array dev_arr;
    wl_array_init(&dev_arr);
    dev_t dev = srv->drm_dev;
    void *dptr = wl_array_add(&dev_arr, sizeof(dev_t));
    if (dptr) memcpy(dptr, &dev, sizeof(dev_t));
    zwp_linux_dmabuf_feedback_v1_send_main_device(fb_res, &dev_arr);
    zwp_linux_dmabuf_feedback_v1_send_tranche_target_device(fb_res, &dev_arr);
    zwp_linux_dmabuf_feedback_v1_send_tranche_flags(fb_res, 0);

    struct wl_array idx_arr;
    wl_array_init(&idx_arr);
    uint32_t entry_count = srv->format_table_size / 16u;
    for (uint32_t i = 0; i < entry_count; i++) {
        uint16_t *p = wl_array_add(&idx_arr, sizeof(uint16_t));
        if (p) *p = (uint16_t)i;
    }
    zwp_linux_dmabuf_feedback_v1_send_tranche_formats(fb_res, &idx_arr);
    zwp_linux_dmabuf_feedback_v1_send_tranche_done(fb_res);
    zwp_linux_dmabuf_feedback_v1_send_done(fb_res);
    wl_array_release(&idx_arr);
    wl_array_release(&dev_arr);
}

static void dmabuf_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void dmabuf_create_params_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    dmabuf_params_t *p = calloc(1, sizeof(*p));
    if (!p) { wl_client_post_no_memory(c); return; }
    p->srv = srv;
    p->fd = -1;
    struct wl_resource *pr = wl_resource_create(c, &zwp_linux_buffer_params_v1_interface,
                                                wl_resource_get_version(r), id);
    wl_resource_set_implementation(pr, &params_iface, p, params_res_destroy);
}
static void dmabuf_get_default_feedback_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    struct wl_resource *fb = wl_resource_create(c, &zwp_linux_dmabuf_feedback_v1_interface,
                                                wl_resource_get_version(r), id);
    wl_resource_set_implementation(fb, &dmabuf_feedback_iface, srv, NULL);
    send_dmabuf_feedback(srv, fb);
}
static void dmabuf_get_surface_feedback_req(struct wl_client *c, struct wl_resource *r,
                                            uint32_t id, struct wl_resource *surface) {
    (void)surface;
    dmabuf_get_default_feedback_req(c, r, id);
}
static const struct zwp_linux_dmabuf_v1_interface dmabuf_iface = {
    .destroy = dmabuf_destroy_req,
    .create_params = dmabuf_create_params_req,
    .get_default_feedback = dmabuf_get_default_feedback_req,
    .get_surface_feedback = dmabuf_get_surface_feedback_req,
};

static const uint32_t advertised_formats[] = {
    DRM_FORMAT_ABGR8888,
    DRM_FORMAT_XBGR8888,
    DRM_FORMAT_ARGB8888,
    DRM_FORMAT_XRGB8888,
};

static void bind_dmabuf(struct wl_client *client, void *data, uint32_t version, uint32_t id) {
    wl_srv_state_t *srv = (wl_srv_state_t *)data;
    uint32_t v = version < 4 ? version : 4;
    struct wl_resource *res = wl_resource_create(client, &zwp_linux_dmabuf_v1_interface, v, id);
    wl_resource_set_implementation(res, &dmabuf_iface, srv, NULL);
    if (v < 4) {
        for (size_t f = 0; f < sizeof(advertised_formats) / sizeof(advertised_formats[0]); f++) {
            zwp_linux_dmabuf_v1_send_format(res, advertised_formats[f]);
            if (v >= 3) {
                for (uint32_t m = 0; m < srv->modifier_count; m++) {
                    uint64_t mod = srv->modifiers[m];
                    zwp_linux_dmabuf_v1_send_modifier(res, advertised_formats[f],
                                                      (uint32_t)(mod >> 32),
                                                      (uint32_t)(mod & 0xffffffffULL));
                }
            }
        }
    }
}

/* ---------- wl_region & wl_surface & wl_compositor ---------- */

static void region_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void region_add_req(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y, int32_t w, int32_t h) {}
static void region_sub_req(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y, int32_t w, int32_t h) {}
static const struct wl_region_interface region_iface = {
    .destroy = region_destroy_req,
    .add = region_add_req,
    .subtract = region_sub_req,
};

static void res_node_res_destroy(struct wl_resource *res) {
    res_node_t *n = wl_resource_get_user_data(res);
    if (!n) return;
    wl_list_remove(&n->link);
    free(n);
}

static void surface_res_destroy(struct wl_resource *res) {
    srv_surface_t *s = wl_resource_get_user_data(res);
    if (!s) return;
    if (s->subsurf_res) {
        wl_resource_set_user_data(s->subsurf_res, NULL);
        s->subsurf_res = NULL;
    }
    if (s->sync_res) {
        wl_resource_set_user_data(s->sync_res, NULL);
        s->sync_res = NULL;
    }
    if (s->srv && s->srv->focused_surface == res) s->srv->focused_surface = NULL;
    if (s->pending_acquire_fence >= 0) close(s->pending_acquire_fence);
    if (s->pending_release) {
        wl_resource_set_user_data(s->pending_release, NULL);
        zwp_linux_buffer_release_v1_send_immediate_release(s->pending_release);
        wl_resource_destroy(s->pending_release);
        s->pending_release = NULL;
    }
    res_node_t *n, *tmp;
    wl_list_for_each_safe(n, tmp, &s->pending_callbacks, link) {
        wl_resource_set_user_data(n->resource, NULL);
        wl_list_remove(&n->link);
        free(n);
    }
    wl_list_for_each_safe(n, tmp, &s->pending_feedbacks, link) {
        wl_resource_set_user_data(n->resource, NULL);
        wl_list_remove(&n->link);
        free(n);
    }
    free(s);
}

static void surface_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void surface_attach_req(struct wl_client *c, struct wl_resource *r, struct wl_resource *buf, int32_t x, int32_t y) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    s->pending_buffer = buf;
}
static void surface_damage_req(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y, int32_t w, int32_t h) {}
static void surface_frame_req(struct wl_client *c, struct wl_resource *r, uint32_t cb_id) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    struct wl_resource *cb = wl_resource_create(c, &wl_callback_interface, 1, cb_id);
    res_node_t *node = calloc(1, sizeof(*node));
    node->resource = cb;
    wl_list_insert(s->pending_callbacks.prev, &node->link);
    wl_resource_set_implementation(cb, NULL, node, res_node_res_destroy);
}
static void surface_set_opaque_req(struct wl_client *c, struct wl_resource *r, struct wl_resource *reg) {}
static void surface_set_input_req(struct wl_client *c, struct wl_resource *r, struct wl_resource *reg) {}

static void surface_commit_req(struct wl_client *c, struct wl_resource *r) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    wl_srv_state_t *srv = s->srv;

    wl_list_insert_list(srv->active_callbacks.prev, &s->pending_callbacks);
    wl_list_init(&s->pending_callbacks);
    wl_list_insert_list(srv->active_feedbacks.prev, &s->pending_feedbacks);
    wl_list_init(&s->pending_feedbacks);

    struct wl_resource *buf_res = s->pending_buffer;
    struct wl_resource *rel_res = s->pending_release;
    int acq_fd = s->pending_acquire_fence;
    s->pending_buffer = NULL;
    s->pending_release = NULL;
    s->pending_acquire_fence = -1;

    if (!buf_res) {
        if (s->is_subsurface) {
            srv->overlay_active = false;
            srv->overlay_gen++;
        }
        if (acq_fd >= 0) close(acq_fd);
        if (rel_res) {
            zwp_linux_buffer_release_v1_send_immediate_release(rel_res);
            wl_resource_destroy(rel_res);
        }
        return;
    }

    if (wl_resource_instance_of(buf_res, &wl_buffer_interface, &dmabuf_buffer_iface)) {
        dmabuf_buffer_t *db = wl_resource_get_user_data(buf_res);
        if (srv->queue_count < MAX_PENDING_FRAMES) {
            uint32_t idx = srv->queue_tail;
            srv->queue[idx] = (wl_srv_frame_t){
                .buffer_id = db->buffer_id,
                .fd = dup(db->fd),
                .width = db->width,
                .height = db->height,
                .stride = db->stride,
                .offset = db->offset,
                .drm_format = db->drm_format,
                .modifier = db->modifier,
                .acquire_fence_fd = acq_fd,
                .is_shm = false,
                .shm_rgba = NULL,
                .shm_len = 0,
            };
            srv->queue_buffers[idx] = buf_res;
            srv->queue_releases[idx] = rel_res;
            srv->queue_tail = (srv->queue_tail + 1) % MAX_PENDING_FRAMES;
            srv->queue_count++;
        } else {
            wl_buffer_send_release(buf_res);
            if (acq_fd >= 0) close(acq_fd);
            if (rel_res) {
                wl_resource_set_user_data(rel_res, NULL);
                zwp_linux_buffer_release_v1_send_immediate_release(rel_res);
                wl_resource_destroy(rel_res);
            }
            wl_client_flush(c);
        }
    } else {
        struct wl_shm_buffer *shm = wl_shm_buffer_get(buf_res);
        if (shm) {
            uint32_t sw = 0, sh = 0, slen = 0;
            uint8_t *rgba = NULL;
            if (!s->is_cursor && (s->is_subsurface || s->is_toplevel)) {
                rgba = copy_shm_buffer_rgba(shm, &sw, &sh, &slen);
            }
            wl_buffer_send_release(buf_res);
            if (acq_fd >= 0) close(acq_fd);
            if (rel_res) {
                wl_resource_set_user_data(rel_res, NULL);
                zwp_linux_buffer_release_v1_send_immediate_release(rel_res);
                wl_resource_destroy(rel_res);
            }
            wl_client_flush(c);
            if (rgba) {
                if (s->is_subsurface) {
                    free(srv->overlay_rgba);
                    srv->overlay_rgba = rgba;
                    srv->overlay_rgba_len = slen;
                    srv->overlay_w = sw;
                    srv->overlay_h = sh;
                    srv->overlay_x = s->sub_x;
                    srv->overlay_y = s->sub_y;
                    srv->overlay_active = true;
                    srv->overlay_gen++;
                } else if (srv->has_subsurfaces && sw <= 2 && sh <= 2) {
                    /* Parent surface 1x1 backing shm buffer used by hwcomposer with subsurfaces. */
                    free(rgba);
                } else if (srv->queue_count < MAX_PENDING_FRAMES) {
                    uint32_t idx = srv->queue_tail;
                    srv->queue[idx] = (wl_srv_frame_t){
                        .buffer_id = 0,
                        .fd = -1,
                        .width = sw,
                        .height = sh,
                        .stride = sw * 4u,
                        .offset = 0,
                        .drm_format = DRM_FORMAT_ABGR8888,
                        .modifier = 0,
                        .acquire_fence_fd = -1,
                        .is_shm = true,
                        .shm_rgba = rgba,
                        .shm_len = slen,
                    };
                    srv->queue_buffers[idx] = NULL;
                    srv->queue_releases[idx] = NULL;
                    srv->queue_tail = (srv->queue_tail + 1) % MAX_PENDING_FRAMES;
                    srv->queue_count++;
                } else {
                    free(rgba);
                }
            }
        } else {
            wl_buffer_send_release(buf_res);
            if (acq_fd >= 0) close(acq_fd);
            if (rel_res) {
                wl_resource_set_user_data(rel_res, NULL);
                zwp_linux_buffer_release_v1_send_immediate_release(rel_res);
                wl_resource_destroy(rel_res);
            }
            wl_client_flush(c);
        }
    }
}

static void surface_set_transform_req(struct wl_client *c, struct wl_resource *r, int32_t t) {}
static void surface_set_scale_req(struct wl_client *c, struct wl_resource *r, int32_t scale) {}
static void surface_damage_buffer_req(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y, int32_t w, int32_t h) {}
static void surface_offset_req(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y) {}

static const struct wl_surface_interface surface_iface = {
    .destroy = surface_destroy_req,
    .attach = surface_attach_req,
    .damage = surface_damage_req,
    .frame = surface_frame_req,
    .set_opaque_region = surface_set_opaque_req,
    .set_input_region = surface_set_input_req,
    .commit = surface_commit_req,
    .set_buffer_transform = surface_set_transform_req,
    .set_buffer_scale = surface_set_scale_req,
    .damage_buffer = surface_damage_buffer_req,
    .offset = surface_offset_req,
};

static void compositor_create_surface_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    srv_surface_t *s = calloc(1, sizeof(*s));
    s->srv = srv;
    s->pending_acquire_fence = -1;
    wl_list_init(&s->pending_callbacks);
    wl_list_init(&s->pending_feedbacks);
    struct wl_resource *sr = wl_resource_create(c, &wl_surface_interface, wl_resource_get_version(r), id);
    s->surface_res = sr;
    wl_resource_set_implementation(sr, &surface_iface, s, surface_res_destroy);
    if (!srv->focused_surface) {
        srv->focused_surface = sr;
    }
}

static void compositor_create_region_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    struct wl_resource *rr = wl_resource_create(c, &wl_region_interface, 1, id);
    wl_resource_set_implementation(rr, &region_iface, NULL, NULL);
}

static const struct wl_compositor_interface compositor_iface = {
    .create_surface = compositor_create_surface_req,
    .create_region = compositor_create_region_req,
};

static void bind_compositor(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    uint32_t v = version < 5 ? version : 5;
    struct wl_resource *r = wl_resource_create(c, &wl_compositor_interface, v, id);
    wl_resource_set_implementation(r, &compositor_iface, data, NULL);
}

/* ---------- wl_subcompositor ---------- */

static void subsurf_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void subsurf_set_pos(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    if (s) {
        s->sub_x = x;
        s->sub_y = y;
        if (s->srv && s->srv->overlay_active) {
            s->srv->overlay_x = x;
            s->srv->overlay_y = y;
            s->srv->overlay_gen++;
        }
    }
}
static void subsurf_place_above(struct wl_client *c, struct wl_resource *r, struct wl_resource *s) {}
static void subsurf_place_below(struct wl_client *c, struct wl_resource *r, struct wl_resource *s) {}
static void subsurf_set_sync(struct wl_client *c, struct wl_resource *r) {}
static void subsurf_set_desync(struct wl_client *c, struct wl_resource *r) {}
static const struct wl_subsurface_interface subsurf_iface = {
    .destroy = subsurf_destroy_req,
    .set_position = subsurf_set_pos,
    .place_above = subsurf_place_above,
    .place_below = subsurf_place_below,
    .set_sync = subsurf_set_sync,
    .set_desync = subsurf_set_desync,
};
static void subsurf_res_destroy(struct wl_resource *r) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    if (!s) return;
    s->subsurf_res = NULL;
    if (s->srv) {
        s->srv->overlay_active = false;
        s->srv->overlay_gen++;
    }
}

static void subcomp_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void subcomp_get_subsurface_req(struct wl_client *c, struct wl_resource *r, uint32_t id,
                                       struct wl_resource *surf, struct wl_resource *parent) {
    (void)parent;
    srv_surface_t *s = wl_resource_get_user_data(surf);
    struct wl_resource *sr = wl_resource_create(c, &wl_subsurface_interface, 1, id);
    if (s) {
        s->is_subsurface = true;
        s->subsurf_res = sr;
        if (s->srv) s->srv->has_subsurfaces = true;
    }
    wl_resource_set_implementation(sr, &subsurf_iface, s, subsurf_res_destroy);
}
static const struct wl_subcompositor_interface subcomp_iface = {
    .destroy = subcomp_destroy_req,
    .get_subsurface = subcomp_get_subsurface_req,
};
static void bind_subcompositor(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    struct wl_resource *r = wl_resource_create(c, &wl_subcompositor_interface, 1, id);
    wl_resource_set_implementation(r, &subcomp_iface, data, NULL);
}

/* ---------- xdg_wm_base ---------- */

static void xdg_toplevel_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void xdg_toplevel_noop_str(struct wl_client *c, struct wl_resource *r, const char *s) {}
static void xdg_toplevel_noop_res(struct wl_client *c, struct wl_resource *r, struct wl_resource *p) {}
static void xdg_toplevel_noop_void(struct wl_client *c, struct wl_resource *r) {}
static void xdg_toplevel_noop_2i(struct wl_client *c, struct wl_resource *r, int32_t a, int32_t b) {}
static void xdg_toplevel_noop_seat_u(struct wl_client *c, struct wl_resource *r, struct wl_resource *s, uint32_t u) {}
static void xdg_toplevel_noop_seat_u2i(struct wl_client *c, struct wl_resource *r, struct wl_resource *s, uint32_t u, int32_t x, int32_t y) {}
static void xdg_toplevel_noop_seat_2u(struct wl_client *c, struct wl_resource *r, struct wl_resource *s, uint32_t u, uint32_t e) {}

static const struct xdg_toplevel_interface xdg_toplevel_iface = {
    .destroy = xdg_toplevel_destroy_req,
    .set_parent = xdg_toplevel_noop_res,
    .set_title = xdg_toplevel_noop_str,
    .set_app_id = xdg_toplevel_noop_str,
    .show_window_menu = xdg_toplevel_noop_seat_u2i,
    .move = xdg_toplevel_noop_seat_u,
    .resize = xdg_toplevel_noop_seat_2u,
    .set_max_size = xdg_toplevel_noop_2i,
    .set_min_size = xdg_toplevel_noop_2i,
    .set_maximized = xdg_toplevel_noop_void,
    .unset_maximized = xdg_toplevel_noop_void,
    .set_fullscreen = xdg_toplevel_noop_res,
    .unset_fullscreen = xdg_toplevel_noop_void,
    .set_minimized = xdg_toplevel_noop_void,
};

static void toplevel_res_destroy(struct wl_resource *r) {
    toplevel_node_t *tn = wl_resource_get_user_data(r);
    if (!tn) return;
    wl_list_remove(&tn->link);
    free(tn);
}

static void send_toplevel_configure(wl_srv_state_t *srv, toplevel_node_t *tn) {
    if (!tn->xdg_surface || !tn->xdg_toplevel) return;
    struct wl_array states;
    wl_array_init(&states);
    uint32_t *st = wl_array_add(&states, sizeof(uint32_t));
    if (st) *st = XDG_TOPLEVEL_STATE_ACTIVATED;
    xdg_toplevel_send_configure(tn->xdg_toplevel, (int32_t)srv->guest_width, (int32_t)srv->guest_height, &states);
    wl_array_release(&states);
    xdg_surface_send_configure(tn->xdg_surface, ++srv->next_serial);
}

static void xdg_surface_res_destroy(struct wl_resource *r) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    if (!srv) return;
    toplevel_node_t *tn;
    wl_list_for_each(tn, &srv->toplevels, link) {
        if (tn->xdg_surface == r) tn->xdg_surface = NULL;
    }
}

static void xdg_surface_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void xdg_surface_get_toplevel_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    struct wl_resource *tl = wl_resource_create(c, &xdg_toplevel_interface, wl_resource_get_version(r), id);
    toplevel_node_t *tn = calloc(1, sizeof(*tn));
    tn->xdg_surface = r;
    tn->xdg_toplevel = tl;
    wl_list_insert(srv->toplevels.prev, &tn->link);
    wl_resource_set_implementation(tl, &xdg_toplevel_iface, tn, toplevel_res_destroy);
    send_toplevel_configure(srv, tn);
}
static void xdg_surface_get_popup_req(struct wl_client *c, struct wl_resource *r, uint32_t id,
                                      struct wl_resource *parent, struct wl_resource *pos) {
    wl_resource_post_error(r, XDG_SURFACE_ERROR_NOT_CONSTRUCTED, "popups unused");
}
static void xdg_surface_set_geom_req(struct wl_client *c, struct wl_resource *r, int32_t x, int32_t y, int32_t w, int32_t h) {}
static void xdg_surface_ack_cfg_req(struct wl_client *c, struct wl_resource *r, uint32_t serial) {}

static const struct xdg_surface_interface xdg_surface_iface = {
    .destroy = xdg_surface_destroy_req,
    .get_toplevel = xdg_surface_get_toplevel_req,
    .get_popup = xdg_surface_get_popup_req,
    .set_window_geometry = xdg_surface_set_geom_req,
    .ack_configure = xdg_surface_ack_cfg_req,
};

static void wm_base_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void wm_base_create_pos_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {}
static void wm_base_get_xdg_surface_req(struct wl_client *c, struct wl_resource *r, uint32_t id, struct wl_resource *surf) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    if (surf) {
        srv->focused_surface = surf;
        srv_surface_t *s = wl_resource_get_user_data(surf);
        if (s) s->is_toplevel = true;
    }
    struct wl_resource *xs = wl_resource_create(c, &xdg_surface_interface, wl_resource_get_version(r), id);
    wl_resource_set_implementation(xs, &xdg_surface_iface, srv, xdg_surface_res_destroy);
}
static void wm_base_pong_req(struct wl_client *c, struct wl_resource *r, uint32_t serial) {}

static const struct xdg_wm_base_interface wm_base_iface = {
    .destroy = wm_base_destroy_req,
    .create_positioner = wm_base_create_pos_req,
    .get_xdg_surface = wm_base_get_xdg_surface_req,
    .pong = wm_base_pong_req,
};
static void bind_wm_base(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    uint32_t v = version < 2 ? version : 2;
    struct wl_resource *r = wl_resource_create(c, &xdg_wm_base_interface, v, id);
    wl_resource_set_implementation(r, &wm_base_iface, data, NULL);
}

/* ---------- wl_output ---------- */

static void output_release_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static const struct wl_output_interface output_iface = { .release = output_release_req };
static void output_res_destroy(struct wl_resource *r) {
    res_node_t *n = wl_resource_get_user_data(r);
    if (!n) return;
    wl_list_remove(&n->link);
    free(n);
}

static void bind_output(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    wl_srv_state_t *srv = (wl_srv_state_t *)data;
    uint32_t v = version < 4 ? version : 4;
    struct wl_resource *r = wl_resource_create(c, &wl_output_interface, v, id);
    res_node_t *n = calloc(1, sizeof(*n));
    n->resource = r;
    wl_list_insert(srv->outputs.prev, &n->link);
    wl_resource_set_implementation(r, &output_iface, n, output_res_destroy);
    wl_output_send_geometry(r, 0, 0, 600, 340, WL_OUTPUT_SUBPIXEL_UNKNOWN,
                            "nvpresent", "nvpresent-sidecar", WL_OUTPUT_TRANSFORM_NORMAL);
    wl_output_send_mode(r, WL_OUTPUT_MODE_CURRENT | WL_OUTPUT_MODE_PREFERRED,
                        (int32_t)srv->guest_width, (int32_t)srv->guest_height, srv->guest_refresh_mhz);
    if (v >= 2) {
        wl_output_send_scale(r, 1);
        wl_output_send_done(r);
    }
}

/* ---------- wp_presentation ---------- */

static void pres_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void pres_feedback_req(struct wl_client *c, struct wl_resource *r,
                              struct wl_resource *surface, uint32_t id) {
    srv_surface_t *s = wl_resource_get_user_data(surface);
    struct wl_resource *fb = wl_resource_create(c, &wp_presentation_feedback_interface, 1, id);
    res_node_t *node = calloc(1, sizeof(*node));
    node->resource = fb;
    wl_list_insert(s->pending_feedbacks.prev, &node->link);
    wl_resource_set_implementation(fb, NULL, node, res_node_res_destroy);
}
static const struct wp_presentation_interface pres_iface = {
    .destroy = pres_destroy_req,
    .feedback = pres_feedback_req,
};
static void bind_presentation(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    struct wl_resource *r = wl_resource_create(c, &wp_presentation_interface, 1, id);
    wl_resource_set_implementation(r, &pres_iface, data, NULL);
    wp_presentation_send_clock_id(r, CLOCK_MONOTONIC);
}

/* ---------- wp_viewporter ---------- */

static void vp_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void vp_set_src_req(struct wl_client *c, struct wl_resource *r, wl_fixed_t x, wl_fixed_t y, wl_fixed_t w, wl_fixed_t h) {}
static void vp_set_dst_req(struct wl_client *c, struct wl_resource *r, int32_t w, int32_t h) {}
static const struct wp_viewport_interface viewport_iface = {
    .destroy = vp_destroy_req,
    .set_source = vp_set_src_req,
    .set_destination = vp_set_dst_req,
};
static void viewporter_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void viewporter_get_vp_req(struct wl_client *c, struct wl_resource *r, uint32_t id, struct wl_resource *surf) {
    struct wl_resource *vp = wl_resource_create(c, &wp_viewport_interface, 1, id);
    wl_resource_set_implementation(vp, &viewport_iface, NULL, NULL);
}
static const struct wp_viewporter_interface viewporter_iface = {
    .destroy = viewporter_destroy_req,
    .get_viewport = viewporter_get_vp_req,
};
static void bind_viewporter(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    struct wl_resource *r = wl_resource_create(c, &wp_viewporter_interface, 1, id);
    wl_resource_set_implementation(r, &viewporter_iface, data, NULL);
}

/* ---------- zwp_linux_explicit_synchronization_v1 ---------- */

static void release_res_destroy(struct wl_resource *r) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    if (!srv) return;
    for (uint32_t i = 0; i < MAX_PENDING_FRAMES; i++) {
        if (srv->queue_releases[i] == r) {
            srv->queue_releases[i] = NULL;
        }
    }
}

static void surf_sync_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void surf_sync_res_destroy(struct wl_resource *r) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    if (s && s->sync_res == r) s->sync_res = NULL;
}
static void surf_sync_set_acquire_req(struct wl_client *c, struct wl_resource *r, int32_t fd) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    if (!s) {
        if (fd >= 0) close(fd);
        return;
    }
    if (s->pending_acquire_fence >= 0) close(s->pending_acquire_fence);
    s->pending_acquire_fence = fd;
}
static void surf_sync_get_release_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    srv_surface_t *s = wl_resource_get_user_data(r);
    struct wl_resource *rel = wl_resource_create(c, &zwp_linux_buffer_release_v1_interface, 1, id);
    if (!s) {
        zwp_linux_buffer_release_v1_send_immediate_release(rel);
        wl_resource_destroy(rel);
        return;
    }
    wl_resource_set_implementation(rel, NULL, s->srv, release_res_destroy);
    if (s->pending_release) {
        wl_resource_set_user_data(s->pending_release, NULL);
        zwp_linux_buffer_release_v1_send_immediate_release(s->pending_release);
        wl_resource_destroy(s->pending_release);
    }
    s->pending_release = rel;
}
static const struct zwp_linux_surface_synchronization_v1_interface surf_sync_iface = {
    .destroy = surf_sync_destroy_req,
    .set_acquire_fence = surf_sync_set_acquire_req,
    .get_release = surf_sync_get_release_req,
};
static void exp_sync_destroy_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static void exp_sync_get_sync_req(struct wl_client *c, struct wl_resource *r, uint32_t id, struct wl_resource *surf) {
    srv_surface_t *s = wl_resource_get_user_data(surf);
    struct wl_resource *ss = wl_resource_create(c, &zwp_linux_surface_synchronization_v1_interface,
                                                wl_resource_get_version(r), id);
    if (s) s->sync_res = ss;
    wl_resource_set_implementation(ss, &surf_sync_iface, s, surf_sync_res_destroy);
}
static const struct zwp_linux_explicit_synchronization_v1_interface exp_sync_iface = {
    .destroy = exp_sync_destroy_req,
    .get_synchronization = exp_sync_get_sync_req,
};
static void bind_explicit_sync(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    uint32_t v = version < 2 ? version : 2;
    struct wl_resource *r = wl_resource_create(c, &zwp_linux_explicit_synchronization_v1_interface, v, id);
    wl_resource_set_implementation(r, &exp_sync_iface, data, NULL);
}

/* ---------- wl_seat (pointer + keyboard + touch forwarding) ---------- */

static void ptr_set_cursor_req(struct wl_client *c, struct wl_resource *r, uint32_t serial, struct wl_resource *surf, int32_t hx, int32_t hy) {
    (void)c; (void)r; (void)serial; (void)hx; (void)hy;
    if (surf) {
        srv_surface_t *s = wl_resource_get_user_data(surf);
        if (s) s->is_cursor = true;
    }
}
static void ptr_release_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static const struct wl_pointer_interface ptr_iface = {
    .set_cursor = ptr_set_cursor_req,
    .release = ptr_release_req,
};
static void ptr_res_destroy(struct wl_resource *r) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    if (srv && srv->seat_pointer == r) srv->seat_pointer = NULL;
}

static void kbd_release_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static const struct wl_keyboard_interface kbd_iface = { .release = kbd_release_req };
static void kbd_res_destroy(struct wl_resource *r) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    if (srv && srv->seat_keyboard == r) srv->seat_keyboard = NULL;
}

static void touch_release_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static const struct wl_touch_interface touch_iface = { .release = touch_release_req };
static void touch_res_destroy(struct wl_resource *r) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    if (srv && srv->seat_touch == r) srv->seat_touch = NULL;
}

static void seat_get_pointer_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    struct wl_resource *pr = wl_resource_create(c, &wl_pointer_interface, wl_resource_get_version(r), id);
    wl_resource_set_implementation(pr, &ptr_iface, srv, ptr_res_destroy);
    srv->seat_pointer = pr;
}
static void seat_get_keyboard_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    uint32_t ver = wl_resource_get_version(r);
    struct wl_resource *kr = wl_resource_create(c, &wl_keyboard_interface, ver, id);
    wl_resource_set_implementation(kr, &kbd_iface, srv, kbd_res_destroy);
    srv->seat_keyboard = kr;
    if (srv->cached_keymap_fd >= 0 && srv->cached_keymap_size > 0) {
        wl_keyboard_send_keymap(kr, srv->cached_keymap_format, srv->cached_keymap_fd, srv->cached_keymap_size);
    }
    if (ver >= 4 && srv->cached_repeat_rate > 0) {
        wl_keyboard_send_repeat_info(kr, srv->cached_repeat_rate, srv->cached_repeat_delay);
    }
}
static void seat_get_touch_req(struct wl_client *c, struct wl_resource *r, uint32_t id) {
    wl_srv_state_t *srv = wl_resource_get_user_data(r);
    struct wl_resource *tr = wl_resource_create(c, &wl_touch_interface, wl_resource_get_version(r), id);
    wl_resource_set_implementation(tr, &touch_iface, srv, touch_res_destroy);
    srv->seat_touch = tr;
}
static void seat_release_req(struct wl_client *c, struct wl_resource *r) { wl_resource_destroy(r); }
static const struct wl_seat_interface seat_iface = {
    .get_pointer = seat_get_pointer_req,
    .get_keyboard = seat_get_keyboard_req,
    .get_touch = seat_get_touch_req,
    .release = seat_release_req,
};
static void bind_seat(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    uint32_t v = version < 7 ? version : 7;
    struct wl_resource *r = wl_resource_create(c, &wl_seat_interface, v, id);
    wl_resource_set_implementation(r, &seat_iface, data, NULL);
    wl_seat_send_capabilities(r, WL_SEAT_CAPABILITY_POINTER | WL_SEAT_CAPABILITY_KEYBOARD | WL_SEAT_CAPABILITY_TOUCH);
    if (v >= 2) wl_seat_send_name(r, "seat0");
}

/* ---------- Format table memfd for zwp_linux_dmabuf_v1 v4 ---------- */

static void build_format_table(wl_srv_state_t *srv) {
    size_t n_fmts = sizeof(advertised_formats) / sizeof(advertised_formats[0]);
    size_t total = n_fmts * srv->modifier_count;
    if (total == 0) return;

    size_t sz = total * 16u;
    int fd = memfd_create("nvpresent-dmabuf-formats", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) return;
    if (ftruncate(fd, (off_t)sz) < 0) { close(fd); return; }
    uint8_t *map = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) { close(fd); return; }
    size_t idx = 0;
    for (size_t f = 0; f < n_fmts; f++) {
        for (uint32_t m = 0; m < srv->modifier_count; m++) {
            uint8_t *e = map + idx * 16;
            uint32_t fmt = advertised_formats[f];
            uint32_t pad = 0;
            uint64_t mod = srv->modifiers[m];
            memcpy(e + 0, &fmt, 4);
            memcpy(e + 4, &pad, 4);
            memcpy(e + 8, &mod, 8);
            idx++;
        }
    }
    munmap(map, sz);
    fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE);
    srv->format_table_fd = fd;
    srv->format_table_size = (uint32_t)sz;
}

/* ---------- Public C API consumed by Rust ---------- */

wl_srv_state_t *wl_srv_create(const char *socket_name, uint32_t guest_w, uint32_t guest_h,
                              int32_t guest_refresh_mhz, const uint64_t *modifiers,
                              uint32_t modifier_count, bool advertise_subcompositor,
                              wl_srv_buffer_destroy_cb destroy_cb, void *user_data) {
    wl_srv_state_t *srv = calloc(1, sizeof(*srv));
    if (!srv) return NULL;
    srv->guest_width = guest_w;
    srv->guest_height = guest_h;
    srv->guest_refresh_mhz = guest_refresh_mhz > 0 ? guest_refresh_mhz : 60000;
    srv->format_table_fd = -1;
    srv->cached_keymap_fd = -1;
    srv->drm_dev = find_nvidia_render_dev();
    srv->destroy_cb = destroy_cb;
    srv->destroy_user_data = user_data;
    wl_list_init(&srv->active_callbacks);
    wl_list_init(&srv->active_feedbacks);
    wl_list_init(&srv->outputs);
    wl_list_init(&srv->toplevels);

    uint32_t mc = modifier_count < MAX_MODIFIERS ? modifier_count : MAX_MODIFIERS;
    for (uint32_t i = 0; i < mc; i++) srv->modifiers[i] = modifiers[i];
    if (mc == 0) {
        srv->modifiers[0] = 0;
        mc = 1;
    }
    srv->modifier_count = mc;
    build_format_table(srv);

    srv->display = wl_display_create();
    if (!srv->display) {
        if (srv->format_table_fd >= 0) close(srv->format_table_fd);
        free(srv);
        return NULL;
    }
#if WAYLAND_VERSION_MAJOR > 1 || (WAYLAND_VERSION_MAJOR == 1 && WAYLAND_VERSION_MINOR >= 23)
    /* Raise outgoing client ring buffer above libwayland's 4096 B default so
     * presentation/release bursts during guest shader-compile stalls do not
     * trigger "Data too big for buffer" and disconnect hwcomposer. */
    wl_display_set_default_max_buffer_size(srv->display, 256 * 1024);
#endif
    srv->loop = wl_display_get_event_loop(srv->display);

    wl_display_init_shm(srv->display);
    wl_display_add_shm_format(srv->display, WL_SHM_FORMAT_ABGR8888);
    wl_display_add_shm_format(srv->display, WL_SHM_FORMAT_XBGR8888);

    wl_global_create(srv->display, &wl_compositor_interface, 5, srv, bind_compositor);
    if (advertise_subcompositor) {
        wl_global_create(srv->display, &wl_subcompositor_interface, 1, srv, bind_subcompositor);
    }
    wl_global_create(srv->display, &xdg_wm_base_interface, 2, srv, bind_wm_base);
    wl_global_create(srv->display, &wl_output_interface, 4, srv, bind_output);
    wl_global_create(srv->display, &zwp_linux_dmabuf_v1_interface, 4, srv, bind_dmabuf);
    wl_global_create(srv->display, &wp_presentation_interface, 1, srv, bind_presentation);
    wl_global_create(srv->display, &wp_viewporter_interface, 1, srv, bind_viewporter);
    wl_global_create(srv->display, &zwp_linux_explicit_synchronization_v1_interface, 2, srv, bind_explicit_sync);
    wl_global_create(srv->display, &wl_seat_interface, 7, srv, bind_seat);

    if (socket_name && socket_name[0] != '\0') {
        if (wl_display_add_socket(srv->display, socket_name) != 0) {
            wl_display_destroy(srv->display);
            if (srv->format_table_fd >= 0) close(srv->format_table_fd);
            free(srv);
            return NULL;
        }
        snprintf(srv->socket_name, sizeof(srv->socket_name), "%s", socket_name);
    } else {
        const char *auto_name = wl_display_add_socket_auto(srv->display);
        if (!auto_name) {
            wl_display_destroy(srv->display);
            if (srv->format_table_fd >= 0) close(srv->format_table_fd);
            free(srv);
            return NULL;
        }
        snprintf(srv->socket_name, sizeof(srv->socket_name), "%s", auto_name);
    }
    return srv;
}

const char *wl_srv_socket_name(wl_srv_state_t *srv) { return srv ? srv->socket_name : ""; }

int wl_srv_dispatch(wl_srv_state_t *srv, int timeout_ms) {
    if (!srv) return -1;
    wl_display_flush_clients(srv->display);
    int r = wl_event_loop_dispatch(srv->loop, timeout_ms);
    wl_display_flush_clients(srv->display);
    return r;
}

bool wl_srv_pop_frame(wl_srv_state_t *srv, wl_srv_frame_t *out, void **out_wl_buf_res,
                      void **out_release_res) {
    if (!srv || srv->queue_count == 0) return false;
    uint32_t idx = srv->queue_head;
    *out = srv->queue[idx];
    if (out_wl_buf_res) *out_wl_buf_res = srv->queue_buffers[idx];
    if (out_release_res) *out_release_res = srv->queue_releases[idx];
    srv->queue_buffers[idx] = NULL;
    srv->queue_releases[idx] = NULL;
    srv->queue_head = (srv->queue_head + 1) % MAX_PENDING_FRAMES;
    srv->queue_count--;
    return true;
}

void wl_srv_free_shm_pixels(uint8_t *ptr) { free(ptr); }

void wl_srv_get_overlay(wl_srv_state_t *srv, wl_srv_overlay_t *out) {
    if (!srv || !out) return;
    out->active = srv->overlay_active && srv->overlay_rgba != NULL;
    out->x = srv->overlay_x;
    out->y = srv->overlay_y;
    out->width = srv->overlay_w;
    out->height = srv->overlay_h;
    out->generation = srv->overlay_gen;
    out->rgba_ptr = srv->overlay_rgba;
    out->rgba_len = srv->overlay_rgba_len;
}

void wl_srv_release_buffer(wl_srv_state_t *srv, void *wl_buf_res) {
    if (!srv || !wl_buf_res) return;
    wl_buffer_send_release((struct wl_resource *)wl_buf_res);
    wl_display_flush_clients(srv->display);
}

void wl_srv_send_fenced_release(wl_srv_state_t *srv, void *release_res, int32_t fence_fd) {
    if (!srv || !release_res) {
        if (fence_fd >= 0) close(fence_fd);
        return;
    }
    struct wl_resource *r = (struct wl_resource *)release_res;
    wl_resource_set_user_data(r, NULL);
    if (fence_fd >= 0) {
        zwp_linux_buffer_release_v1_send_fenced_release(r, fence_fd);
        close(fence_fd);
    } else {
        zwp_linux_buffer_release_v1_send_immediate_release(r);
    }
    wl_resource_destroy(r);
    wl_display_flush_clients(srv->display);
}

void wl_srv_reconfigure(wl_srv_state_t *srv, uint32_t guest_w, uint32_t guest_h) {
    if (!srv || guest_w == 0 || guest_h == 0) return;
    srv->guest_width = guest_w;
    srv->guest_height = guest_h;

    res_node_t *on;
    wl_list_for_each(on, &srv->outputs, link) {
        wl_output_send_mode(on->resource, WL_OUTPUT_MODE_CURRENT | WL_OUTPUT_MODE_PREFERRED,
                            (int32_t)guest_w, (int32_t)guest_h, srv->guest_refresh_mhz);
        if (wl_resource_get_version(on->resource) >= 2) {
            wl_output_send_done(on->resource);
        }
    }
    toplevel_node_t *tn;
    wl_list_for_each(tn, &srv->toplevels, link) {
        send_toplevel_configure(srv, tn);
    }
    wl_display_flush_clients(srv->display);
}

void wl_srv_notify_presented(wl_srv_state_t *srv, uint64_t tv_ns, uint32_t refresh_ns, uint64_t seq) {
    if (!srv) return;
    uint32_t ms = monotonic_ms();
    res_node_t *n, *tmp;
    uint32_t flushed = 0;
    wl_list_for_each_safe(n, tmp, &srv->active_callbacks, link) {
        wl_resource_set_user_data(n->resource, NULL);
        wl_callback_send_done(n->resource, ms);
        wl_resource_destroy(n->resource);
        wl_list_remove(&n->link);
        free(n);
        if (++flushed >= 16) {
            wl_display_flush_clients(srv->display);
            flushed = 0;
        }
    }
    uint64_t sec = tv_ns / 1000000000ULL;
    uint32_t nsec = (uint32_t)(tv_ns % 1000000000ULL);
    wl_list_for_each_safe(n, tmp, &srv->active_feedbacks, link) {
        wl_resource_set_user_data(n->resource, NULL);
        wp_presentation_feedback_send_presented(
            n->resource,
            (uint32_t)(sec >> 32), (uint32_t)(sec & 0xffffffffULL), nsec,
            refresh_ns,
            (uint32_t)(seq >> 32), (uint32_t)(seq & 0xffffffffULL),
            WP_PRESENTATION_FEEDBACK_KIND_VSYNC | WP_PRESENTATION_FEEDBACK_KIND_HW_CLOCK);
        wl_resource_destroy(n->resource);
        wl_list_remove(&n->link);
        free(n);
        if (++flushed >= 16) {
            wl_display_flush_clients(srv->display);
            flushed = 0;
        }
    }
    wl_display_flush_clients(srv->display);
}

/* ---------- Input forwarding API ---------- */

void wl_srv_forward_pointer_enter(wl_srv_state_t *srv, double gx, double gy) {
    if (!srv || !srv->seat_pointer || !srv->focused_surface) return;
    wl_pointer_send_enter(srv->seat_pointer, ++srv->next_serial, srv->focused_surface,
                          wl_fixed_from_double(gx), wl_fixed_from_double(gy));
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_pointer_leave(wl_srv_state_t *srv) {
    if (!srv || !srv->seat_pointer || !srv->focused_surface) return;
    wl_pointer_send_leave(srv->seat_pointer, ++srv->next_serial, srv->focused_surface);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_pointer_motion(wl_srv_state_t *srv, double gx, double gy) {
    if (!srv || !srv->seat_pointer) return;
    wl_pointer_send_motion(srv->seat_pointer, monotonic_ms(),
                           wl_fixed_from_double(gx), wl_fixed_from_double(gy));
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_pointer_button(wl_srv_state_t *srv, uint32_t button, uint32_t state) {
    if (!srv || !srv->seat_pointer) return;
    wl_pointer_send_button(srv->seat_pointer, ++srv->next_serial, monotonic_ms(), button, state);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_pointer_axis(wl_srv_state_t *srv, uint32_t axis, double value) {
    if (!srv || !srv->seat_pointer) return;
    wl_pointer_send_axis(srv->seat_pointer, monotonic_ms(), axis, wl_fixed_from_double(value));
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_pointer_axis_source(wl_srv_state_t *srv, uint32_t source) {
    if (!srv || !srv->seat_pointer) return;
    if (wl_resource_get_version(srv->seat_pointer) >= 5) {
        wl_pointer_send_axis_source(srv->seat_pointer, source);
    }
}
void wl_srv_forward_pointer_axis_stop(wl_srv_state_t *srv, uint32_t axis) {
    if (!srv || !srv->seat_pointer) return;
    if (wl_resource_get_version(srv->seat_pointer) >= 5) {
        wl_pointer_send_axis_stop(srv->seat_pointer, monotonic_ms(), axis);
    }
}
void wl_srv_forward_pointer_axis_discrete(wl_srv_state_t *srv, uint32_t axis, int32_t discrete) {
    if (!srv || !srv->seat_pointer) return;
    if (wl_resource_get_version(srv->seat_pointer) >= 5) {
        wl_pointer_send_axis_discrete(srv->seat_pointer, axis, discrete);
    }
}
void wl_srv_forward_pointer_frame(wl_srv_state_t *srv) {
    if (!srv || !srv->seat_pointer) return;
    if (wl_resource_get_version(srv->seat_pointer) >= 5) {
        wl_pointer_send_frame(srv->seat_pointer);
    }
    wl_display_flush_clients(srv->display);
}

void wl_srv_forward_keyboard_keymap(wl_srv_state_t *srv, uint32_t format, int32_t fd, uint32_t size) {
    if (!srv) {
        if (fd >= 0) close(fd);
        return;
    }
    if (srv->cached_keymap_fd >= 0) close(srv->cached_keymap_fd);
    srv->cached_keymap_fd = fd;
    srv->cached_keymap_format = format;
    srv->cached_keymap_size = size;
    if (srv->seat_keyboard && fd >= 0 && size > 0) {
        wl_keyboard_send_keymap(srv->seat_keyboard, format, fd, size);
        wl_display_flush_clients(srv->display);
    }
}
void wl_srv_forward_keyboard_enter(wl_srv_state_t *srv) {
    if (!srv || !srv->seat_keyboard || !srv->focused_surface) return;
    struct wl_array empty;
    wl_array_init(&empty);
    wl_keyboard_send_enter(srv->seat_keyboard, ++srv->next_serial, srv->focused_surface, &empty);
    wl_array_release(&empty);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_keyboard_leave(wl_srv_state_t *srv) {
    if (!srv || !srv->seat_keyboard || !srv->focused_surface) return;
    wl_keyboard_send_leave(srv->seat_keyboard, ++srv->next_serial, srv->focused_surface);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_keyboard_key(wl_srv_state_t *srv, uint32_t key, uint32_t state) {
    if (!srv || !srv->seat_keyboard) return;
    wl_keyboard_send_key(srv->seat_keyboard, ++srv->next_serial, monotonic_ms(), key, state);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_keyboard_modifiers(wl_srv_state_t *srv, uint32_t depressed, uint32_t latched,
                                       uint32_t locked, uint32_t group) {
    if (!srv || !srv->seat_keyboard) return;
    wl_keyboard_send_modifiers(srv->seat_keyboard, ++srv->next_serial, depressed, latched, locked, group);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_keyboard_repeat_info(wl_srv_state_t *srv, int32_t rate, int32_t delay) {
    if (!srv) return;
    srv->cached_repeat_rate = rate;
    srv->cached_repeat_delay = delay;
    if (srv->seat_keyboard && wl_resource_get_version(srv->seat_keyboard) >= 4) {
        wl_keyboard_send_repeat_info(srv->seat_keyboard, rate, delay);
        wl_display_flush_clients(srv->display);
    }
}

void wl_srv_forward_touch_down(wl_srv_state_t *srv, int32_t id, double gx, double gy) {
    if (!srv || !srv->seat_touch || !srv->focused_surface) return;
    wl_touch_send_down(srv->seat_touch, ++srv->next_serial, monotonic_ms(), srv->focused_surface,
                       id, wl_fixed_from_double(gx), wl_fixed_from_double(gy));
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_touch_up(wl_srv_state_t *srv, int32_t id) {
    if (!srv || !srv->seat_touch) return;
    wl_touch_send_up(srv->seat_touch, ++srv->next_serial, monotonic_ms(), id);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_touch_motion(wl_srv_state_t *srv, int32_t id, double gx, double gy) {
    if (!srv || !srv->seat_touch) return;
    wl_touch_send_motion(srv->seat_touch, monotonic_ms(), id,
                         wl_fixed_from_double(gx), wl_fixed_from_double(gy));
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_touch_frame(wl_srv_state_t *srv) {
    if (!srv || !srv->seat_touch) return;
    wl_touch_send_frame(srv->seat_touch);
    wl_display_flush_clients(srv->display);
}
void wl_srv_forward_touch_cancel(wl_srv_state_t *srv) {
    if (!srv || !srv->seat_touch) return;
    wl_touch_send_cancel(srv->seat_touch);
    wl_display_flush_clients(srv->display);
}

void wl_srv_destroy(wl_srv_state_t *srv) {
    if (!srv) return;
    for (uint32_t i = 0; i < srv->queue_count; i++) {
        uint32_t idx = (srv->queue_head + i) % MAX_PENDING_FRAMES;
        if (srv->queue[idx].fd >= 0) close(srv->queue[idx].fd);
        if (srv->queue[idx].acquire_fence_fd >= 0) close(srv->queue[idx].acquire_fence_fd);
        free(srv->queue[idx].shm_rgba);
    }
    free(srv->overlay_rgba);
    free_res_list(&srv->active_callbacks);
    free_res_list(&srv->active_feedbacks);
    if (srv->cached_keymap_fd >= 0) close(srv->cached_keymap_fd);
    if (srv->format_table_fd >= 0) close(srv->format_table_fd);
    if (srv->display) wl_display_destroy(srv->display);
    free(srv);
}
