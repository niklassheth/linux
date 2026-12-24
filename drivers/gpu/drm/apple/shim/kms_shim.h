/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Copyright (c) The Gravity Linux Contributors */

#ifndef _APPLEDRM_KMS_SHIM_H_
#define _APPLEDRM_KMS_SHIM_H_

#include <linux/types.h>

struct device;
struct appledrm_kms_handle;

#define APPLEDRM_MAX_CRTCS	8
#define APPLEDRM_MAX_PORTS	8
#define APPLEDRM_MAX_PLANES	4

/* Plain C mirror of one active plane passed into Rust atomic_check / flush. */
struct appledrm_kms_plane_desc {
	u8 plane_idx;
	u8 num_planes;
	u8 full_range;
	u8 ycbcr_encoding;
	u8 blend_mode;
	u8 _pad[3];
	u32 drm_format;
	u64 modifier;
	u32 fb_width;
	u32 fb_height;
	u32 src_x, src_y, src_w, src_h;
	u32 dst_x, dst_y, dst_w, dst_h;
	u32 pitches[3];
	u32 offsets[3];
	u64 iovas[3];
	u32 buf_size;
};

/* Mode descriptor returned from Rust get_modes into DRM connector. */
struct appledrm_kms_mode_desc {
	u32 clock_khz;
	u16 hdisplay, hsync_start, hsync_end, htotal;
	u16 vdisplay, vsync_start, vsync_end, vtotal;
	u32 timing_mode_id;
	u8 is_preferred;
	u8 _pad[3];
};

/* Topology description passed by Rust DisplayFabric when creating the DRM card. */
struct appledrm_kms_port_info {
	u32 port_id;
	u32 connector_type;
	u32 possible_crtcs;
	u32 width_mm;
	u32 height_mm;
};

struct appledrm_kms_topology {
	u32 nr_crtcs;
	u32 planes_per_crtc;
	u32 nr_ports;
	struct appledrm_kms_port_info ports[APPLEDRM_MAX_PORTS];
};

/* Rust callbacks invoked by kms_shim.c */
extern bool appledrm_rs_connector_detect(u32 port_id);
extern int appledrm_rs_connector_get_edid(u32 port_id, u8 *out_buf, size_t max_len);
extern int appledrm_rs_connector_get_modes(u32 port_id,
					   struct appledrm_kms_mode_desc *out_modes,
					   u32 max_modes);
/* Reports the refresh range in Hz of a panel with a variable refresh mode. */
extern bool appledrm_rs_connector_get_vrr_range(u32 port_id, u32 *min_hz, u32 *max_hz);
extern int appledrm_rs_crtc_atomic_check(u32 crtc_idx, u32 port_id,
					 const struct appledrm_kms_mode_desc *mode,
					 const struct appledrm_kms_plane_desc *planes,
					 u32 nr_planes);
extern int appledrm_rs_crtc_enable(u32 crtc_idx, u32 port_id,
				   const struct appledrm_kms_mode_desc *mode);
extern void appledrm_rs_crtc_disable(u32 crtc_idx, u32 port_id);
/* Longest frame interval of the active mode, or 0 if its refresh rate is fixed. */
extern u64 appledrm_rs_crtc_vrr_max_interval_ns(u32 port_id);
/* Returns the id of the submitted swap, or a negative errno if none was submitted. */
extern s64 appledrm_rs_crtc_flush(u32 crtc_idx, u32 port_id,
				  const struct appledrm_kms_plane_desc *planes,
				  u32 nr_planes, bool vrr, bool ctm_changed,
				  const u64 *ctm9);

/* C KMS lifecycle & event entrypoints called from Rust */
int appledrm_kms_register(struct device *parent,
			  const struct appledrm_kms_topology *topo,
			  struct appledrm_kms_handle **out);
void appledrm_kms_client_setup(struct appledrm_kms_handle *kms);
void appledrm_kms_get(struct appledrm_kms_handle *kms);
void appledrm_kms_put(struct appledrm_kms_handle *kms);
void appledrm_kms_unregister(struct appledrm_kms_handle *kms);
void appledrm_kms_hotplug_event(struct appledrm_kms_handle *kms, u32 port_id);
void appledrm_kms_vrr_caps_changed(struct appledrm_kms_handle *kms);
void appledrm_kms_update_timing(struct appledrm_kms_handle *kms, u32 crtc_idx,
				u64 lead_nclks, u64 period_nclks);
void appledrm_kms_trace_swap_submit(struct appledrm_kms_handle *kms, u32 crtc_idx,
				    u32 swap_id, u64 start_ticks,
				    u64 submit_ticks, u64 ack_ticks);
void appledrm_kms_deliver_vblank(struct appledrm_kms_handle *kms, u32 crtc_idx,
				 u32 swap_id, u64 present_ktime_ns,
				 bool from_hw_ts, u64 counter_ticks,
				 u64 clock0_ticks, u64 clock2_ticks);
void appledrm_kms_crtc_abort_flip(struct appledrm_kms_handle *kms, u32 crtc_idx);
int appledrm_kms_commit_crtc(struct appledrm_kms_handle *kms, u32 crtc_idx);
int appledrm_kms_suspend(struct appledrm_kms_handle *kms);
int appledrm_kms_resume(struct appledrm_kms_handle *kms);

#endif /* _APPLEDRM_KMS_SHIM_H_ */
