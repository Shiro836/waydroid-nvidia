#!/usr/bin/env python3
"""Replay the recorded contract against the exact public NVIDIA revision.
Requires gcc, objcopy, Linux UAPI headers and multilib C headers.
CC and CPPFLAGS may select a compiler and additional include directories.
"""
import argparse
import os
from pathlib import Path
import shlex
import struct
import subprocess
import tempfile

REVISION = "a4b95f6a2db0bba10ccaccef79190a3c18dcf14a"
HEADERS = """#include <stddef.h>
#include <sys/ioctl.h>
#include <linux/sync_file.h>
#include <stdint.h>
#include <nvmisc.h>
#include <nvos.h>
#include <alloc/alloc_channel.h>
#include <class/cl0005.h>
#include <class/cl003e.h>
#include <class/cl0040.h>
#include <class/cl0070.h>
#include <class/cl0080.h>
#include <class/cl00da.h>
#include <class/cl2080.h>
#include <class/cl2080_notification.h>
#include <class/cl902d.h>
#include <class/cl9067.h>
#include <class/cl90f1.h>
#include <class/cla06c.h>
#include <class/cla06fsw.h>
#include <class/cla140.h>
#include <class/cla16fsw.h>
#include <class/clb06fsw.h>
#include <class/clb0b5sw.h>
#include <class/clc06fsw.h>
#include <class/clc0b5sw.h>
#include <class/clc1b5sw.h>
#include <class/clc361.h>
#include <class/clc36fsw.h>
#include <class/clc46fsw.h>
#include <class/clc56fsw.h>
#include <class/clc661.h>
#include <class/clc761.h>
#include <class/clc86fsw.h>
#include <class/clc96f.h>
#include <class/clc96fsw.h>
#include <class/clc9b5.h>
#include <class/clca6f.h>
#include <class/clca6fsw.h>
#include <class/clcab5.h>
#include <class/clcd40.h>
#include <class/clcd97.h>
#include <class/clcdc0.h>
#include <class/clce97.h>
#include <class/clcec0.h>
#include <ctrl/ctrl0000/ctrl0000client.h>
#include <ctrl/ctrl0000/ctrl0000gpu.h>
#include <ctrl/ctrl0000/ctrl0000unix.h>
#include <ctrl/ctrl0080/ctrl0080fifo.h>
#include <ctrl/ctrl0080/ctrl0080gpu.h>
#include <ctrl/ctrl0080/ctrl0080nvdec.h>
#include <ctrl/ctrl00da.h>
#include <ctrl/ctrl2080/ctrl2080event.h>
#include <ctrl/ctrl2080/ctrl2080fb.h>
#include <ctrl/ctrl2080/ctrl2080gpu.h>
#include <ctrl/ctrl2080/ctrl2080gr.h>
#include <ctrl/ctrl2080/ctrl2080mc.h>
#include <ctrl/ctrl2080/ctrl2080perf.h>
#include <ctrl/ctrl2080/ctrl2080tmr.h>
#include <ctrl/ctrla06c.h>
#include <ctrl/ctrla06f/ctrla06fgpfifo.h>
#include <ctrl/ctrlc36f.h>
#include <nv-ioctl-numbers.h>
#include <nv-ioctl.h>
#include <nv-unix-nvos-params-wrappers.h>
#include <nv_drm_common_ioctl.h>
#include <nv_escape.h>
#include <nvgputypes.h>
#include <nvkms-api-types.h>
#include <nvkms-kapi-private.h>
#include <nvlimits.h>
#include <swref/published/rubin/gr100/dev_mmu.h>"""
INCLUDE_DIRS = [
    "src/common/sdk/nvidia/inc", "src/common/inc", "src/nvidia/arch/nvalloc/unix/include",
    "kernel-open/common/inc", "src/nvidia-modeset/kapi/interface", "src/nvidia-modeset/interface",
    "kernel-open/nvidia-drm", "src/common/unix/common/inc",
]
EXPRESSIONS = {'ADDR_SPACE_TYPE_SYSMEM': 'NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE_SYSMEM',
 'ADDR_SPACE_TYPE_VIDMEM': 'NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE_VIDMEM',
 'LAYOUT_CAPS_64BIT_SEMAPHORES_SUPPORTED': 'NV2080_CTRL_FB_GET_SEMAPHORE_SURFACE_LAYOUT_CAPS_64BIT_SEMAPHORES_SUPPORTED',
 'LAYOUT_CAPS_MONITORED_FENCE_SUPPORTED': 'NV2080_CTRL_FB_GET_SEMAPHORE_SURFACE_LAYOUT_CAPS_MONITORED_FENCE_SUPPORTED',
 'NVC96F_GP_ENTRY1_LENGTH_shift': 'DRF_SHIFT(NVC96F_GP_ENTRY1_LENGTH)',
 'NVC96F_GP_ENTRY1_LEVEL_shift': 'DRF_SHIFT(NVC96F_GP_ENTRY1_LEVEL)',
 'NVC96F_GP_ENTRY1_SYNC_shift': 'DRF_SHIFT(NVC96F_GP_ENTRY1_SYNC)',
 'NVC96F_MEM_OP_D_OPERATION_shift': 'DRF_SHIFT(NVC96F_MEM_OP_D_OPERATION)',
 'NVC96F_SEM_EXECUTE_PAYLOAD_SIZE_shift': 'DRF_SHIFT(NVC96F_SEM_EXECUTE_PAYLOAD_SIZE)',
 'NVC96F_SEM_EXECUTE_RELEASE_WFI_shift': 'DRF_SHIFT(NVC96F_SEM_EXECUTE_RELEASE_WFI)',
 'NVOS32_ATTR2_GPU_CACHEABLE_NO': '(NVOS32_ATTR2_GPU_CACHEABLE_NO << DRF_SHIFT(NVOS32_ATTR2_GPU_CACHEABLE))',
 'NVOS32_ATTR2_GPU_CACHEABLE_YES': '(NVOS32_ATTR2_GPU_CACHEABLE_YES << '
                                   'DRF_SHIFT(NVOS32_ATTR2_GPU_CACHEABLE))',
 'NVOS32_ATTR_COHERENCY_CACHED': '(NVOS32_ATTR_COHERENCY_CACHED << DRF_SHIFT(NVOS32_ATTR_COHERENCY))',
 'NVOS32_ATTR_LOCATION_PCI': '(NVOS32_ATTR_LOCATION_PCI << DRF_SHIFT(NVOS32_ATTR_LOCATION))',
 'NVOS32_ATTR_PHYSICALITY_ALLOW_NONCONTIGUOUS': '(NVOS32_ATTR_PHYSICALITY_ALLOW_NONCONTIGUOUS << '
                                                'DRF_SHIFT(NVOS32_ATTR_PHYSICALITY))',
 'NVOS32_ATTR_PHYSICALITY_CONTIGUOUS': '(NVOS32_ATTR_PHYSICALITY_CONTIGUOUS << '
                                       'DRF_SHIFT(NVOS32_ATTR_PHYSICALITY))',
 'NVOS33_FLAGS_MAPPING_MASK': 'DRF_SHIFTMASK(NVOS33_FLAGS_MAPPING)',
 'NVOS33_FLAGS_MAPPING_REFLECTED_ENCODED': 'DRF_DEF(OS33,_FLAGS,_MAPPING,_REFLECTED)',
 'NVOS46_FLAGS_CACHE_SNOOP_ENABLE': '(NVOS46_FLAGS_CACHE_SNOOP_ENABLE << '
                                    'DRF_SHIFT(NVOS46_FLAGS_CACHE_SNOOP))',
 'NVOS46_FLAGS_DMA_OFFSET_FIXED_TRUE': '(NVOS46_FLAGS_DMA_OFFSET_FIXED_TRUE << '
                                       'DRF_SHIFT(NVOS46_FLAGS_DMA_OFFSET_FIXED))',
 'NVOS46_FLAGS_PAGE_KIND_OVERRIDE_YES': '(NVOS46_FLAGS_PAGE_KIND_OVERRIDE_YES << '
                                        'DRF_SHIFT(NVOS46_FLAGS_PAGE_KIND_OVERRIDE))',
 'NVOS46_FLAGS_PAGE_SIZE_4KB': '(NVOS46_FLAGS_PAGE_SIZE_4KB << DRF_SHIFT(NVOS46_FLAGS_PAGE_SIZE))',
 'NV_CHANNELGPFIFO_NOTIFICATION_STATUS_IN_PROGRESS_bit': 'DRF_SHIFT(NV_CHANNELGPFIFO_NOTIFICATION_STATUS_IN_PROGRESS)',
 'NV_CTXSHARE_SUBCONTEXT_ASYNC': 'NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_ASYNC',
 'NV_CTXSHARE_SUBCONTEXT_SYNC': 'NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_SYNC',
 'PERF_BOOST_ASYNC_FLAG': 'DRF_DEF(2080,_CTRL_PERF_BOOST_FLAGS,_ASYNC,_YES)',
 'ioctl_card_info_64': "_IOWR('F', NV_ESC_CARD_INFO, nv_ioctl_card_info_t[64])",
 'ioctl_check_version': "_IOWR('F', NV_ESC_CHECK_VERSION_STR, nv_ioctl_rm_api_version_t)",
 'ioctl_register_fd': "_IOWR('F', NV_ESC_REGISTER_FD, nv_ioctl_register_fd_t)",
 'ioctl_rm_alloc': "_IOWR('F', NV_ESC_RM_ALLOC, NVOS21_PARAMETERS)",
 'ioctl_rm_control': "_IOWR('F', NV_ESC_RM_CONTROL, NVOS54_PARAMETERS)",
 'ioctl_rm_free': "_IOWR('F', NV_ESC_RM_FREE, NVOS00_PARAMETERS)",
 'ioctl_rm_map_memory': "_IOWR('F', NV_ESC_RM_MAP_MEMORY, nv_ioctl_nvos33_parameters_with_fd)",
 'ioctl_rm_map_memory_dma': "_IOWR('F', NV_ESC_RM_MAP_MEMORY_DMA, NVOS46_PARAMETERS)",
 'ioctl_rm_unmap_memory': "_IOWR('F', NV_ESC_RM_UNMAP_MEMORY, NVOS34_PARAMETERS)",
 'ioctl_rm_unmap_memory_dma': "_IOWR('F', NV_ESC_RM_UNMAP_MEMORY_DMA, NVOS47_PARAMETERS)"}


def measurements():
    for line in Path(__file__).with_name("probe.tsv").read_text().splitlines():
        name, spec = line.split("\t")
        if spec.startswith("0x"):
            yield name, EXPRESSIONS.get(name, name), int(spec, 16)
            continue
        typename, _, member = name.partition(".")
        if typename.startswith(("drm_", "NvKmsKapiPriv")):
            typename = "struct " + typename
        if not member:
            yield name, f"sizeof({typename})", int(spec.removeprefix("size="))
            continue
        offset, length = (int(value.split("=")[1]) for value in spec.split())
        yield name + ".offset", f"offsetof({typename}, {member})", offset
        yield name + ".len", f"sizeof((({typename} *)0)->{member})", length


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="clean NVIDIA/open-gpu-kernel-modules checkout")
    root = parser.parse_args().source.resolve()
    head = subprocess.check_output(["git", "-C", root, "rev-parse", "HEAD"], text=True).strip()
    if head != REVISION:
        raise SystemExit(f"expected {REVISION}, found {head}")
    subprocess.run(["git", "-C", root, "diff", "--quiet", "HEAD", "--"], check=True)
    rows = list(measurements())
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        program = HEADERS + '\nconst unsigned long long values[] __attribute__((section(".measure"))) = {\n'
        program += ",\n".join(expression for _, expression, _ in rows) + "\n};\n"
        (work / "measure.c").write_text(program)
        for bits in (32, 64):
            subprocess.run([os.getenv("CC", "cc"), f"-m{bits}", "-std=gnu11",
                            *["-I" + str(root / d) for d in INCLUDE_DIRS],
                            *shlex.split(os.getenv("CPPFLAGS", "")), "-c", "measure.c", "-o", "measure.o"],
                           cwd=work, check=True)
            subprocess.run(["objcopy", "--dump-section", ".measure=values", "measure.o"], cwd=work, check=True)
            actual = struct.unpack(f"<{len(rows)}Q", (work / "values").read_bytes())
            for (name, _, expected), got in zip(rows, actual):
                if got != expected:
                    raise SystemExit(f"m{bits} {name}: measured {got}, recorded {expected}")
            print(f"m{bits}: all {len(rows)} measurements match")


if __name__ == "__main__":
    main()
