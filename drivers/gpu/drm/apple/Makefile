# SPDX-License-Identifier: GPL-2.0-or-later

appledrm-y := dcp_main.o
appledrm-y += shim/subsys_shim.o
appledrm-y += shim/kms_shim.o
appledrm-y += shim/bics_shim.o
appledrm-y += shim/neo_display_power.o
appledrm-y += shim/neo_display_host.o
appledrm-$(CONFIG_DRM_APPLE_AUDIO) += shim/audio_shim.o

CFLAGS_shim/kms_shim.o := -I$(src)/shim
CFLAGS_shim/bics_shim.o := -I$(src)/shim
CFLAGS_shim/neo_display_power.o := -I$(src)/shim
CFLAGS_shim/neo_display_host.o := -I$(src)/shim

obj-$(CONFIG_DRM_APPLE) += appledrm.o
