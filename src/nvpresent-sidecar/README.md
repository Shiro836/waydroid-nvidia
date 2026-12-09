# nvpresent-sidecar

Host-side zero-copy `dma-buf` Wayland proxy compositor and Vulkan presenter for Waydroid on NVIDIA GPUs.

## Architecture

```
Waydroid guest (hwcomposer.waydroid.so)
  |  zwp_linux_dmabuf_v1 (v3/v4) + zwp_linux_explicit_synchronization_v1
  |  + wl_compositor + wl_subcompositor + wl_shm + xdg_wm_base + wl_output
  |  + wp_presentation + wp_viewporter + wl_seat (pointer + keyboard + touch)
  v  (Unix Wayland socket, e.g. WAYLAND_DISPLAY=waydroid-nvpresent)
nvpresent-sidecar (host native Rust + Vulkan)
  |-- Zero-copy dma-buf import: VK_EXT_external_memory_dma_buf + VK_EXT_image_drm_format_modifier
  |   (per-wl_buffer Vulkan cache; LINEAR and NVIDIA block-linear modifiers)
  |-- Explicit sync: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT GPU acquire wait
  |   + asynchronous fenced_release export (zero CPU poll stall)
  |-- wl_shm upload & wl_subsurface alpha-over compositing (shaders/overlay_blend.comp)
  |-- Spatial upscaler: single-pass SGSR 1 compute shader (shaders/sgsr1.comp)
  |-- Dynamic xdg_toplevel resize: recreates swapchain/NVOFA & reconfigures guest output/toplevel
  |-- Frame generation:
  |     * --fg smooth-motion : VK_LAYER_NV_present (NVPRESENT_ENABLE_SMOOTH_MOTION=1, RTX 40/50)
  |     * --fg optical-flow  : VK_NV_optical_flow hardware NVOFA + shaders/of_interp.comp
  |                            with adaptive guest-interval EMA pacing (RTX 20-50)
  |     * --fg none          : direct 1:1 presentation
  v  VK_KHR_wayland_surface VkSwapchainKHR
Host Wayland compositor (KWin / wlroots / Mutter)
```

## Build

Requires `cargo`, `gcc`, `glslc`, `wayland-scanner`, `wayland-protocols`, `libwayland-client`, `libwayland-server`, and `libvulkan` (zero crates.io dependencies):

```bash
cd tools/nvpresent-sidecar
cargo build --release --offline
```

## Binaries

- `nvpresent-sidecar`: Wayland proxy compositor + Vulkan SGSR 1 upscaler + frame generator.
- `nvpresent-probe`: Hardware capability and microbenchmark tool (`VK_NV_optical_flow`, SGSR 1 GPU timestamps, `VK_LAYER_NV_present` Smooth Motion).
- `dmabuf-client`: Synthetic Vulkan `dma-buf` + explicit-sync + `wl_shm` subsurface Wayland producer for end-to-end testing.

## Using with Waydroid

### 1-command setup (recommended)

Enable frame generation, SGSR 1 upscaling, and/or driver-injected VRS once:

```bash
sudo waydroid-nvidia-setup --frame-gen auto --upscale sgsr1 --vrs auto
```

Then start Waydroid normally (`waydroid show-full-ui`, `waydroid session start`, or the desktop launcher). `waydroid session start` launches `nvpresent-sidecar` automatically, points the container's Wayland display at it, and stops it cleanly on `waydroid session stop`. Check active settings with `waydroid-nvidia-setup --status`.

### Standalone / manual invocation

1. Start `nvpresent-sidecar` in a terminal on your desktop Wayland session (auto-detects your host display resolution and refresh rate by default and creates `$XDG_RUNTIME_DIR/waydroid-nvpresent`):

```bash
# RTX 40/50: 0.75x Android render resolution + SGSR 1 upscale + NVIDIA Smooth Motion (2x FPS)
./nvpresent-sidecar \
  --socket waydroid-nvpresent \
  --scale 1.3333333 \
  --upscale sgsr1 \
  --fg smooth-motion \
  --present-mode fifo
```

```bash
# RTX 20/30/40/50 open-source fallback: SGSR 1 + hardware VK_NV_optical_flow (adaptive 2x FPS)
./nvpresent-sidecar \
  --socket waydroid-nvpresent \
  --scale 1.3333333 \
  --upscale sgsr1 \
  --fg optical-flow \
  --present-mode mailbox
```

2. Launch the Waydroid session pointed at the sidecar socket (pointer, scroll, keyboard, and touch input are forwarded automatically with coordinate scaling matching `--scale`):

```bash
WAYLAND_DISPLAY=waydroid-nvpresent waydroid session start
WAYLAND_DISPLAY=waydroid-nvpresent waydroid show-full-ui
```

### CLI Options

| Flag | Default | Description |
|---|---|---|
| `--socket <name>` | auto | Wayland socket name created under `$XDG_RUNTIME_DIR` |
| `--width <px> --height <px>` | `0 0` (auto) | Initial host window/swapchain size (`0` auto-detects fastest active `wl_output`) |
| `--scale <factor>` | `1.3333333` | Upscale ratio (`guest = host / scale`, e.g. `1.333` = 0.75x, `1.43` = 0.70x) |
| `--upscale sgsr1\|none` | `sgsr1` | Single-pass SGSR 1 edge-directed upscaler or bilinear passthrough |
| `--sharpness <f>` | `1.5` | SGSR 1 edge detail sharpening gain |
| `--fg none\|smooth-motion\|optical-flow` | `none` | Frame generation backend (also accepts `--smooth-motion`, `--optical-flow`) |
| `--present-mode fifo\|mailbox\|immediate` | `fifo` | Host Vulkan swapchain present mode |
| `--guest-fps <hz>` | `0` (auto) | Guest `wl_output` refresh rate (`0` derives from host `wl_output`, halved for FG) |
| `--timeout-sec <sec>` | `0` (none) | Optional auto-exit timeout in seconds (`0` runs until window close or SIGTERM/SIGINT) |
| `--fixed-pacing` | off | Lock optical-flow midpoint delay to `0.5 / guest-fps` instead of adaptive EMA |
| `--allow-subsurfaces` | off | Advertise `wl_subcompositor` (off by default so Waydroid composes into one surface) |
| `--fullscreen` | off | Request fullscreen on the host Wayland compositor |

## Verified Host Performance (RTX 5090, driver 620.85.02, KWin Wayland)

- **SGSR 1 GPU pass (idle GPU):** 32.0 us (1080p->1440p), 71.5 us (1080p->4K), 71.8 us (1440p->4K).
- **NVOFA bidirectional 4x4 FAST (idle GPU):** 0.973 ms (1080p), 1.648 ms (1440p) on dedicated optical-flow queue family.
- **E2E explicit-sync + `wl_shm` overlay + dynamic resize + Smooth Motion (60->120 FPS):** 120.0 FPS post-resize KWin commits (p50 8.38 ms, p99 8.50 ms, 1% low 117.2 FPS, 120/120 GPU `SYNC_FD` acquires & fenced releases, 0 Xids).
- **E2E explicit-sync + `wl_shm` overlay + dynamic resize + adaptive Optical Flow (45->90 FPS):** EMA converged to 22.221 ms (45.0 FPS), 90.0 FPS post-resize KWin commits (p50 11.21 ms, p99 11.31 ms, 1% low 88.4 FPS, 90/90 GPU `SYNC_FD` acquires & fenced releases, 0 Xids).
