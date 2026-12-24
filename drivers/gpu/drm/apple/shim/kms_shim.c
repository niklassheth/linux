// SPDX-License-Identifier: GPL-2.0-or-later
/* Copyright (c) The Gravity Linux Contributors */

/*
 * Razor-thin C DRM KMS shell for the Rust-owned Apple DCP driver.
 *
 * All hardware policy, routing, modesetting, plane surface construction,
 * color pipeline math, and 24 MHz firmware clock conversion live in Rust
 * (`kms/`, `coordinator/`, `engine/`). This file registers DRM objects,
 * handles AMCC-safe GEM DMA scanout buffers, runs the per-CRTC phase-locked
 * vblank grid + hrtimer, and forwards atomic hooks to `appledrm_rs_*`.
 */

#include <linux/aperture.h>
#include <linux/bitops.h>
#include <linux/dma-direct.h>
#include <linux/dma-mapping.h>
#include <linux/hrtimer.h>
#include <linux/ktime.h>
#include <linux/leds.h>
#include <linux/math64.h>
#include <linux/minmax.h>
#include <linux/of.h>
#include <linux/of_address.h>
#include <linux/of_reserved_mem.h>
#include <linux/scatterlist.h>
#include <linux/set_memory.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/workqueue.h>

#include <asm/cacheflush.h>
#include <asm/tlbflush.h>

#include <drm/clients/drm_client_setup.h>
#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_blend.h>
#include <drm/drm_connector.h>
#include <drm/drm_crtc.h>
#include <drm/drm_crtc_helper.h>
#include <drm/drm_drv.h>
#include <drm/drm_edid.h>
#include <drm/drm_encoder.h>
#include <drm/drm_fb_dma_helper.h>
#include <drm/drm_fbdev_dma.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem_dma_helper.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_managed.h>
#include <drm/drm_modes.h>
#include <drm/drm_plane.h>
#include <drm/drm_plane_helper.h>
#include <drm/drm_print.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_vblank.h>

#include "kms_shim.h"

#define CREATE_TRACE_POINTS
#include "trace.h"

static const u32 appledrm_plane_formats[] = {
	DRM_FORMAT_XRGB8888,
	DRM_FORMAT_ARGB8888,
	DRM_FORMAT_XBGR8888,
	DRM_FORMAT_ABGR8888,
	DRM_FORMAT_XRGB2101010,
	DRM_FORMAT_ARGB2101010,
	DRM_FORMAT_ABGR16161616F,
	DRM_FORMAT_NV12,
	DRM_FORMAT_P010,
	DRM_FORMAT_P030,
};

static const u64 appledrm_plane_modifiers[] = {
	DRM_FORMAT_MOD_APPLE_INTERCHANGE,
	DRM_FORMAT_MOD_LINEAR,
	DRM_FORMAT_MOD_INVALID,
};

struct appledrm_crtc {
	struct drm_crtc base;
	u32 idx;
	u32 active_port_id;
	spinlock_t event_lock;
	/*
	 * Page-flip event of the swap identified by pending_swap_id. While
	 * pending_swap_valid is false the swap is still being submitted and
	 * its id is not known yet; completed_swap_id then records a completion
	 * that raced with the submission.
	 */
	struct drm_pending_vblank_event *pending_event;
	bool pending_event_vblank_ref;
	u32 pending_swap_id;
	u32 completed_swap_id;
	bool pending_swap_valid;
	bool completed_swap_valid;
	bool swap_in_flight;
	bool ctm_dirty;

	/* Direct hardware-anchored vblank grid driven by D590/D594 + M3TimingParameters. */
	spinlock_t vblank_lock;
	struct hrtimer vblank_timer;
	bool vblank_enabled;
	bool vblank_synced;
	ktime_t vblank_base;
	u64 vblank_period;
	u64 fw_lead_nclks;
	u64 fw_period_nclks;
	u64 fw_lead_ns;
	u64 fw_period_ns;
	/* Longest frame interval while variable refresh is on, otherwise 0. */
	u64 vrr_max_ns;
	s64 vblank_offset;
	ktime_t vblank_last_ts;
};

struct appledrm_connector {
	struct drm_connector base;
	struct drm_encoder encoder;
	const struct drm_edid *drm_edid;
	u32 port_id;
	u32 width_mm;
	u32 height_mm;
	bool vrr_capable;
};

struct appledrm_kms_handle {
	struct drm_device drm;
	struct work_struct hpd_work;
	struct work_struct vrr_work;
	unsigned long hpd_port_mask;
	struct resource scanout_pool;
	bool scanout_pool_attached;
	u32 nr_crtcs;
	u32 nr_ports;
	struct appledrm_crtc crtcs[APPLEDRM_MAX_CRTCS];
	struct appledrm_connector conns[APPLEDRM_MAX_PORTS];
};

static void appledrm_hpd_work_fn(struct work_struct *work)
{
	struct appledrm_kms_handle *kms =
		container_of(work, struct appledrm_kms_handle, hpd_work);
	unsigned long mask = xchg(&kms->hpd_port_mask, 0);
	unsigned int i;

	for_each_set_bit(i, &mask, kms->nr_ports)
		drm_connector_helper_hpd_irq_event(&kms->conns[i].base);
}

static inline struct appledrm_crtc *to_apple_crtc(struct drm_crtc *c)
{
	return container_of(c, struct appledrm_crtc, base);
}

static inline struct appledrm_connector *to_apple_conn(struct drm_connector *c)
{
	return container_of(c, struct appledrm_connector, base);
}

/*
 * Update the variable refresh properties of a connector from the range that
 * firmware published. Returns whether the capability changed.
 */
static bool appledrm_conn_update_vrr(struct appledrm_connector *ac)
{
	struct drm_connector *conn = &ac->base;
	u32 min_hz = 0, max_hz = 0;
	bool capable, changed;

	lockdep_assert_held(&conn->dev->mode_config.mutex);

	if (!conn->vrr_capable_property)
		return false;

	capable = appledrm_rs_connector_get_vrr_range(ac->port_id, &min_hz, &max_hz);
	if (capable) {
		conn->display_info.monitor_range.min_vfreq = min_hz;
		conn->display_info.monitor_range.max_vfreq = max_hz;
	}
	changed = capable != ac->vrr_capable;
	ac->vrr_capable = capable;
	drm_connector_set_vrr_capable_property(conn, capable);
	return changed;
}

/* Firmware can publish the refresh range after the modes were probed. */
static void appledrm_vrr_work_fn(struct work_struct *work)
{
	struct appledrm_kms_handle *kms =
		container_of(work, struct appledrm_kms_handle, vrr_work);
	u32 i;

	for (i = 0; i < kms->nr_ports; i++) {
		struct appledrm_connector *ac = &kms->conns[i];
		bool changed;

		mutex_lock(&kms->drm.mode_config.mutex);
		changed = appledrm_conn_update_vrr(ac);
		mutex_unlock(&kms->drm.mode_config.mutex);
		if (changed)
			drm_kms_helper_connector_hotplug_event(&ac->base);
	}
}

static u32 find_port_for_crtc_state(struct drm_atomic_commit *state, struct drm_crtc *crtc)
{
	struct drm_connector *conn;
	struct drm_connector_state *conn_state;
	int i;

	for_each_new_connector_in_state(state, conn, conn_state, i) {
		if (conn_state->crtc == crtc)
			return to_apple_conn(conn)->port_id;
	}
	return U32_MAX;
}

static u32 collect_planes(struct drm_crtc *crtc, struct drm_atomic_commit *state,
			  struct appledrm_kms_plane_desc *out)
{
	struct drm_plane *plane;
	struct drm_plane_state *pstate;
	u32 count = 0;

	drm_for_each_plane(plane, crtc->dev) {
		struct drm_framebuffer *fb;
		struct drm_gem_dma_object *dma_obj;
		struct appledrm_kms_plane_desc *d;
		unsigned int i;

		if (!(plane->possible_crtcs & drm_crtc_mask(crtc)))
			continue;
		/*
		 * A commit that leaves a plane untouched does not carry its
		 * state; the plane keeps showing what it showed before.
		 */
		pstate = drm_atomic_get_new_plane_state(state, plane);
		if (!pstate)
			pstate = plane->state;
		if (!pstate || pstate->crtc != crtc || !pstate->fb || !pstate->visible)
			continue;
		if (count >= APPLEDRM_MAX_PLANES)
			break;

		fb = pstate->fb;
		dma_obj = drm_fb_dma_get_gem_obj(fb, 0);
		if (!dma_obj)
			continue;

		d = &out[count];
		memset(d, 0, sizeof(*d));
		d->plane_idx = count;
		d->drm_format = fb->format->format;
		d->modifier = fb->modifier;
		d->fb_width = fb->width;
		d->fb_height = fb->height;
		d->src_x = pstate->src.x1 >> 16;
		d->src_y = pstate->src.y1 >> 16;
		d->src_w = drm_rect_width(&pstate->src) >> 16;
		d->src_h = drm_rect_height(&pstate->src) >> 16;
		d->dst_x = pstate->dst.x1;
		d->dst_y = pstate->dst.y1;
		d->dst_w = drm_rect_width(&pstate->dst);
		d->dst_h = drm_rect_height(&pstate->dst);
		d->num_planes = min_t(u8, fb->format->num_planes, 3);
		d->full_range = (pstate->color_range == DRM_COLOR_YCBCR_FULL_RANGE) ? 1 : 0;
		d->ycbcr_encoding = (pstate->color_encoding == DRM_COLOR_YCBCR_BT601) ? 0 :
				    (pstate->color_encoding == DRM_COLOR_YCBCR_BT2020) ? 2 : 1;
		d->blend_mode = (u8)pstate->pixel_blend_mode;
		d->buf_size = (u32)dma_obj->base.size;
		for (i = 0; i < d->num_planes; i++) {
			struct drm_gem_dma_object *pobj = drm_fb_dma_get_gem_obj(fb, i);

			d->pitches[i] = fb->pitches[i];
			d->offsets[i] = fb->offsets[i];
			d->iovas[i] = pobj ? (u64)(pobj->dma_addr + fb->offsets[i]) : 0;
		}
		count++;
	}
	return count;
}

/*
 * Hardware-anchored vblank timing for DCP.
 *
 * DCP raises no AP-visible vblank interrupt when idle, but every swap
 * completion (`D590`/`D594`) carries the exact 24 MHz hardware VBI timestamp
 * in `timestamps[2]`, and `"M3TimingParameters"` (`D413`/`D561`) publishes the
 * exact per-mode `display-lead-time-nclks` and `subframe-duration-nclks` on
 * the same 24 MHz SoC crystal. Each hardware completion anchors `vblank_base`
 * directly with no software PLL, and an absolute hrtimer projects idle ticks
 * on `vblank_base + N * vblank_period`.
 *
 * With variable refresh a frame may be presented at any subframe, so there is
 * no grid to project. Vblanks then follow the hardware completions, and the
 * hrtimer only provides a tick after the longest frame interval.
 */

#define APPLE_FW_CLOCK_HZ		24000000ULL

/* Fallback swap lead time when firmware has not published M3TimingParameters. */
#define DCP_FALLBACK_SWAP_LEAD_NS	(2400 * NSEC_PER_USEC)

/* AP commit + RTKit IPC margin added on top of firmware display-lead-time-nclks. */
#define DCP_IPC_MARGIN_NS		(350 * NSEC_PER_USEC)

/* Re-arm the idle timer immediately if a completion jumps by more than this. */
#define DCP_RESYNC_WINDOW(period)	((period) / 4)

static u64 nclks_to_ns(u64 nclks)
{
	return mul_u64_u32_div(nclks, NSEC_PER_SEC, APPLE_FW_CLOCK_HZ);
}

static s64 irq_snap_margin(u64 period)
{
	return min_t(u64, period / 8, 500 * NSEC_PER_USEC);
}

static u64 mode_period(struct appledrm_crtc *ac)
{
	return drm_crtc_vblank_crtc(&ac->base)->framedur_ns;
}

/*
 * Frame period of the current mode. The firmware value is exact, but it is
 * published asynchronously, so it can still describe the previous mode after a
 * refresh rate switch, or a subframe. Only use it where it agrees with the mode.
 */
static u64 effective_period(struct appledrm_crtc *ac)
{
	u64 mode_ns = mode_period(ac);

	if (!ac->fw_period_ns)
		return mode_ns;
	if (mode_ns && abs_diff(ac->fw_period_ns, mode_ns) > mode_ns / 8)
		return mode_ns;
	return ac->fw_period_ns;
}

/* Interval of the vblanks that the hrtimer generates. */
static u64 timer_period(struct appledrm_crtc *ac)
{
	return ac->vrr_max_ns ? ac->vrr_max_ns : effective_period(ac);
}

/* Forget the firmware timing of the mode that is being left. */
static void appledrm_vblank_clear_fw_timing(struct appledrm_crtc *ac)
{
	unsigned long flags;

	spin_lock_irqsave(&ac->vblank_lock, flags);
	ac->fw_lead_nclks = 0;
	ac->fw_period_nclks = 0;
	ac->fw_lead_ns = 0;
	ac->fw_period_ns = 0;
	ac->vrr_max_ns = 0;
	spin_unlock_irqrestore(&ac->vblank_lock, flags);
}

/* Presentation timestamp minus the reported vblank timestamp of its frame. */
static s64 completion_offset(struct appledrm_crtc *ac)
{
	struct drm_vblank_crtc *vblank = drm_crtc_vblank_crtc(&ac->base);
	const struct drm_display_mode *mode = &vblank->hwmode;
	u64 period = effective_period(ac);
	u64 lead_ns = ac->fw_lead_ns ? (ac->fw_lead_ns + DCP_IPC_MARGIN_NS)
				     : DCP_FALLBACK_SWAP_LEAD_NS;
	s64 max_offset;
	u64 blank;

	if (!period)
		return 0;

	max_offset = period / 3;
	if (!mode->crtc_vtotal)
		return min_t(s64, lead_ns, max_offset);

	blank = div_u64(period * (mode->crtc_vtotal - mode->crtc_vblank_start),
			mode->crtc_vtotal);
	return clamp_t(s64, (s64)lead_ns - (s64)blank, 0, max_offset);
}

/* Largest grid point at or before @t. */
static ktime_t grid_floor(struct appledrm_crtc *ac, ktime_t t)
{
	s64 period = ac->vblank_period;
	s64 since = ktime_to_ns(ktime_sub(t, ac->vblank_base));
	s64 n = div64_s64(since, period);

	if (since < 0 && n * period != since)
		n--;
	return ktime_add_ns(ac->vblank_base, n * period);
}

/* Grid point nearest to @t. */
static ktime_t grid_nearest(struct appledrm_crtc *ac, ktime_t t)
{
	return grid_floor(ac, ktime_add_ns(t, ac->vblank_period / 2));
}

static enum hrtimer_restart appledrm_vblank_timer_fn(struct hrtimer *timer)
{
	struct appledrm_crtc *ac = container_of(timer, struct appledrm_crtc, vblank_timer);
	unsigned long flags;
	ktime_t now, next;

	spin_lock_irqsave(&ac->vblank_lock, flags);
	if (!ac->vblank_enabled || !ac->vblank_period) {
		spin_unlock_irqrestore(&ac->vblank_lock, flags);
		return HRTIMER_NORESTART;
	}
	now = ktime_add_ns(ktime_get(), irq_snap_margin(ac->vblank_period));
	next = ktime_add_ns(grid_floor(ac, now), ac->vblank_period);
	/*
	 * A completion or modeset on another CPU can hrtimer_start() the timer
	 * while this callback runs. It is then already queued with the newer
	 * expiry, and the key of a queued timer must not change. All starts
	 * happen under vblank_lock, so the check cannot race with one.
	 */
	if (!hrtimer_is_queued(timer))
		hrtimer_set_expires(timer, next);
	spin_unlock_irqrestore(&ac->vblank_lock, flags);

	drm_crtc_handle_vblank(&ac->base);
	return HRTIMER_RESTART;
}

/* Reset the grid and monotonic guard for a new mode. */
static void appledrm_vblank_reset(struct appledrm_crtc *ac)
{
	unsigned long flags;

	spin_lock_irqsave(&ac->vblank_lock, flags);
	ac->vblank_synced = false;
	ac->vblank_last_ts = 0;
	ac->vblank_period = timer_period(ac);
	ac->vblank_offset = completion_offset(ac);
	ac->vblank_base = ktime_get();
	if (ac->vblank_enabled && ac->vblank_period) {
		ktime_t next = ktime_add_ns(grid_floor(ac, ktime_get()),
					    ac->vblank_period);
		hrtimer_start(&ac->vblank_timer, next, HRTIMER_MODE_ABS);
	}
	spin_unlock_irqrestore(&ac->vblank_lock, flags);
}

static int appledrm_crtc_enable_vblank(struct drm_crtc *crtc)
{
	struct appledrm_crtc *ac = to_apple_crtc(crtc);
	unsigned long flags;
	ktime_t next;

	spin_lock_irqsave(&ac->vblank_lock, flags);
	if (!ac->vblank_period) {
		ac->vblank_period = timer_period(ac);
		ac->vblank_offset = completion_offset(ac);
		ac->vblank_last_ts = 0;
		ac->vblank_base = ktime_get();
	}
	if (!ac->vblank_period) {
		spin_unlock_irqrestore(&ac->vblank_lock, flags);
		return -EINVAL;
	}
	ac->vblank_enabled = true;
	next = ktime_add_ns(grid_floor(ac, ktime_get()), ac->vblank_period);
	hrtimer_start(&ac->vblank_timer, next, HRTIMER_MODE_ABS);
	spin_unlock_irqrestore(&ac->vblank_lock, flags);

	return 0;
}

static void appledrm_crtc_disable_vblank(struct drm_crtc *crtc)
{
	struct appledrm_crtc *ac = to_apple_crtc(crtc);
	unsigned long flags;

	/*
	 * Called under the DRM vblank spinlocks, which the timer callback
	 * takes in drm_crtc_handle_vblank(): waiting for a running callback
	 * here would deadlock. A callback that is running sees vblank_enabled
	 * cleared and does not rearm.
	 */
	spin_lock_irqsave(&ac->vblank_lock, flags);
	ac->vblank_enabled = false;
	hrtimer_try_to_cancel(&ac->vblank_timer);
	spin_unlock_irqrestore(&ac->vblank_lock, flags);
}

static bool appledrm_get_vblank_timestamp(struct drm_crtc *crtc, int *max_error,
					  ktime_t *vblank_time, bool in_vblank_irq)
{
	struct appledrm_crtc *ac = to_apple_crtc(crtc);
	unsigned long flags;
	ktime_t now, ts;
	bool ok;

	spin_lock_irqsave(&ac->vblank_lock, flags);
	ok = ac->vblank_period != 0;
	if (ok) {
		now = ktime_get();
		if (in_vblank_irq)
			now = ktime_add_ns(now, irq_snap_margin(ac->vblank_period));
		ts = grid_floor(ac, now);
		/*
		 * drm_update_vblank_count() computes an unsigned diff against
		 * vblank->time, so never let a grid adjustment move the
		 * reported timestamp backwards.
		 */
		if (ac->vblank_last_ts && ktime_before(ts, ac->vblank_last_ts))
			ts = ac->vblank_last_ts;
		else
			ac->vblank_last_ts = ts;
		*vblank_time = ts;
	}
	spin_unlock_irqrestore(&ac->vblank_lock, flags);

	return ok;
}

/*
 * Switch between the fixed grid (@max_interval_ns = 0) and variable refresh.
 * The last hardware anchor stays valid across the switch.
 */
static void appledrm_vblank_set_vrr(struct appledrm_crtc *ac, u64 max_interval_ns)
{
	unsigned long flags;

	spin_lock_irqsave(&ac->vblank_lock, flags);
	if (ac->vrr_max_ns != max_interval_ns) {
		ac->vrr_max_ns = max_interval_ns;
		ac->vblank_period = timer_period(ac);
		if (ac->vblank_enabled && ac->vblank_period) {
			ktime_t next = ktime_add_ns(grid_floor(ac, ktime_get()),
						    ac->vblank_period);
			hrtimer_start(&ac->vblank_timer, next, HRTIMER_MODE_ABS);
		}
	}
	spin_unlock_irqrestore(&ac->vblank_lock, flags);
}

/* Anchor the grid to a swap completion with presentation time @present. */
static void appledrm_vblank_completion(struct appledrm_crtc *ac, ktime_t present,
				       bool from_hw_ts)
{
	ktime_t seen, expected;
	unsigned long flags;
	s64 error;
	u64 period;

	spin_lock_irqsave(&ac->vblank_lock, flags);
	period = ac->vblank_period;
	if (!period) {
		spin_unlock_irqrestore(&ac->vblank_lock, flags);
		return;
	}

	seen = ktime_sub_ns(present, ac->vblank_offset);
	expected = grid_nearest(ac, seen);
	error = ktime_to_ns(ktime_sub(seen, expected));

	if (!ac->vblank_synced || ac->vrr_max_ns || abs(error) > (s64)DCP_RESYNC_WINDOW(period)) {
		ac->vblank_synced = true;
		ac->vblank_base = seen;
		if (ac->vblank_enabled) {
			ktime_t next = ktime_add_ns(grid_floor(ac, ktime_get()),
						    ac->vblank_period);
			hrtimer_start(&ac->vblank_timer, next, HRTIMER_MODE_ABS);
		}
		goto out;
	}

	if (from_hw_ts) {
		/*
		 * Hardware VBI timestamps (`timestamps[2]`) have ~42-83 ns
		 * jitter on the shared 24 MHz crystal: anchor directly.
		 */
		ac->vblank_base = seen;
	} else {
		/*
		 * AP arrival timestamps can be late but never early, so trust
		 * early samples immediately and damp late ones.
		 */
		ac->vblank_base = ktime_add_ns(expected,
					       error < 0 ? error : error / 16);
	}
out:
	spin_unlock_irqrestore(&ac->vblank_lock, flags);
}

/* Sends @ev immediately and drops @put_vblank_ref if held. */
static void appledrm_crtc_send_event(struct appledrm_crtc *ac,
				     struct drm_pending_vblank_event *ev,
				     bool put_vblank_ref)
{
	unsigned long flags;

	if (ev) {
		spin_lock_irqsave(&ac->base.dev->event_lock, flags);
		drm_crtc_send_vblank_event(&ac->base, ev);
		spin_unlock_irqrestore(&ac->base.dev->event_lock, flags);
	}
	if (put_vblank_ref)
		drm_crtc_vblank_put(&ac->base);
}

/* Arms @ev for the next vblank if @has_vblank_ref, or sends it immediately. */
static void appledrm_crtc_arm_or_send_event(struct appledrm_crtc *ac,
					    struct drm_pending_vblank_event *ev,
					    bool has_vblank_ref)
{
	unsigned long flags;

	if (!ev) {
		if (has_vblank_ref)
			drm_crtc_vblank_put(&ac->base);
		return;
	}
	spin_lock_irqsave(&ac->base.dev->event_lock, flags);
	if (has_vblank_ref)
		drm_crtc_arm_vblank_event(&ac->base, ev);
	else
		drm_crtc_send_vblank_event(&ac->base, ev);
	spin_unlock_irqrestore(&ac->base.dev->event_lock, flags);
}

static void appledrm_crtc_drain_pending_event(struct appledrm_crtc *ac)
{
	struct drm_pending_vblank_event *ev;
	bool put;
	unsigned long flags;

	spin_lock_irqsave(&ac->event_lock, flags);
	ev = ac->pending_event;
	put = ac->pending_event_vblank_ref;
	ac->pending_event = NULL;
	ac->pending_event_vblank_ref = false;
	ac->pending_swap_valid = false;
	ac->completed_swap_valid = false;
	ac->swap_in_flight = false;
	spin_unlock_irqrestore(&ac->event_lock, flags);

	appledrm_crtc_send_event(ac, ev, put);
}

/* ---- CRTC helpers ---- */

static void fill_mode_desc(const struct drm_display_mode *m,
			   struct appledrm_kms_mode_desc *out)
{
	memset(out, 0, sizeof(*out));
	out->clock_khz = m->clock;
	out->hdisplay = m->hdisplay;
	out->hsync_start = m->hsync_start;
	out->hsync_end = m->hsync_end;
	out->htotal = m->htotal;
	out->vdisplay = m->vdisplay;
	out->vsync_start = m->vsync_start;
	out->vsync_end = m->vsync_end;
	out->vtotal = m->vtotal;
}

static int appledrm_crtc_atomic_check(struct drm_crtc *crtc, struct drm_atomic_commit *state)
{
	struct appledrm_crtc *ac = to_apple_crtc(crtc);
	struct drm_crtc_state *new_state = drm_atomic_get_new_crtc_state(state, crtc);
	struct appledrm_kms_plane_desc planes[APPLEDRM_MAX_PLANES];
	struct appledrm_kms_mode_desc mode_desc;
	const struct appledrm_kms_mode_desc *mode_ptr = NULL;
	u32 nr_planes;
	u32 port_id;

	if (!new_state->active)
		return 0;

	port_id = find_port_for_crtc_state(state, crtc);
	if (port_id == U32_MAX)
		port_id = ac->active_port_id;

	if (new_state->mode_changed || new_state->active_changed) {
		fill_mode_desc(&new_state->adjusted_mode, &mode_desc);
		mode_ptr = &mode_desc;
	}

	nr_planes = collect_planes(crtc, state, planes);
	return appledrm_rs_crtc_atomic_check(ac->idx, port_id, mode_ptr, planes, nr_planes);
}

/*
 * LEDs on the "backlight" trigger (e.g. the lid logo light) follow the internal
 * panel. The trigger is only fed by fbdev otherwise, which may not be built.
 */
static void appledrm_notify_backlight_leds(struct appledrm_kms_handle *kms, u32 port_id, bool blank)
{
	u32 i;

	for (i = 0; i < kms->nr_ports; i++) {
		if (kms->conns[i].port_id == port_id &&
		    kms->conns[i].base.connector_type == DRM_MODE_CONNECTOR_eDP) {
			ledtrig_backlight_blank(blank);
			break;
		}
	}
}

static void appledrm_crtc_atomic_enable(struct drm_crtc *crtc, struct drm_atomic_commit *state)
{
	struct appledrm_crtc *ac = to_apple_crtc(crtc);
	struct appledrm_kms_handle *kms =
		container_of(crtc->dev, struct appledrm_kms_handle, drm);
	struct drm_crtc_state *cstate = crtc->state;
	struct appledrm_kms_mode_desc mode_desc;
	u32 port_id = find_port_for_crtc_state(state, crtc);
	int ret;

	if (port_id != U32_MAX)
		ac->active_port_id = port_id;

	fill_mode_desc(&cstate->adjusted_mode, &mode_desc);
	ret = appledrm_rs_crtc_enable(ac->idx, ac->active_port_id, &mode_desc);
	if (ret < 0)
		drm_err(crtc->dev, "crtc %u port %u enable failed: %d\n",
			ac->idx, ac->active_port_id, ret);
	appledrm_notify_backlight_leds(kms, ac->active_port_id, false);
	ac->ctm_dirty = true;
	appledrm_vblank_reset(ac);
	drm_crtc_vblank_on(crtc);
}

static void appledrm_crtc_atomic_disable(struct drm_crtc *crtc, struct drm_atomic_commit *state)
{
	struct appledrm_crtc *ac = to_apple_crtc(crtc);
	struct appledrm_kms_handle *kms =
		container_of(crtc->dev, struct appledrm_kms_handle, drm);
	unsigned long flags;

	/*
	 * Blank and power down hardware first: iomfb.blank() submits a clear
	 * swap and waits for its VBI swap_complete before powering off the
	 * pipe, ensuring DISP0 has retired the old scanout buffers before
	 * flip_done unblocks plane cleanup.
	 */
	appledrm_rs_crtc_disable(ac->idx, ac->active_port_id);

	/* Flush any pending event before turning vblank off so its ref drops. */
	appledrm_crtc_drain_pending_event(ac);

	drm_crtc_vblank_off(crtc);
	/* No DRM vblank lock is held here, so a running callback can be waited for. */
	hrtimer_cancel(&ac->vblank_timer);
	appledrm_vblank_clear_fw_timing(ac);
	appledrm_notify_backlight_leds(kms, ac->active_port_id, true);

	/*
	 * Only send the commit event when the CRTC stays off; on an in-place
	 * mode switch (active -> active), atomic_flush owns the event for the
	 * new mode's first swap.
	 */
	spin_lock_irqsave(&crtc->dev->event_lock, flags);
	if (crtc->state->event && !crtc->state->active) {
		drm_crtc_send_vblank_event(crtc, crtc->state->event);
		crtc->state->event = NULL;
	}
	spin_unlock_irqrestore(&crtc->dev->event_lock, flags);
}

static void appledrm_crtc_atomic_flush(struct drm_crtc *crtc, struct drm_atomic_commit *state)
{
	struct appledrm_crtc *ac = to_apple_crtc(crtc);
	struct appledrm_kms_plane_desc planes[APPLEDRM_MAX_PLANES];
	u32 nr_planes;
	struct drm_pending_vblank_event *new_ev = NULL, *ev = NULL, *stale;
	bool new_ev_ref = false, ev_ref = false, stale_ref = false;
	u64 vrr_max_ns = 0;
	u64 ctm9[9];
	bool ctm_changed = false;
	bool has_ctm = false;
	unsigned long flags;
	s64 swap;

	if (!crtc->state->active)
		return;

	if (crtc->state->color_mgmt_changed || ac->ctm_dirty) {
		ctm_changed = true;
		if (crtc->state->ctm && crtc->state->ctm->data) {
			const struct drm_color_ctm *ctm = crtc->state->ctm->data;

			memcpy(ctm9, ctm->matrix, sizeof(ctm9));
			has_ctm = true;
		}
	}

	nr_planes = collect_planes(crtc, state, planes);

	if (crtc->state->vrr_enabled)
		vrr_max_ns = appledrm_rs_crtc_vrr_max_interval_ns(ac->active_port_id);
	appledrm_vblank_set_vrr(ac, vrr_max_ns);

	if (crtc->state->event) {
		/* Keep vblanks counting until the event is retired. */
		new_ev_ref = drm_crtc_vblank_get(crtc) == 0;
		new_ev = crtc->state->event;
		crtc->state->event = NULL;
	}

	spin_lock_irqsave(&ac->event_lock, flags);
	/*
	 * Commits on one CRTC are serialized, so an event still pending here
	 * belongs to a swap the firmware never completed.
	 */
	stale = ac->pending_event;
	stale_ref = ac->pending_event_vblank_ref;
	ac->pending_event = new_ev;
	ac->pending_event_vblank_ref = new_ev_ref;
	ac->pending_swap_valid = false;
	ac->completed_swap_valid = false;
	ac->swap_in_flight = true;
	spin_unlock_irqrestore(&ac->event_lock, flags);

	appledrm_crtc_send_event(ac, stale, stale_ref);

	swap = appledrm_rs_crtc_flush(ac->idx, ac->active_port_id, planes, nr_planes,
				      vrr_max_ns != 0, ctm_changed, has_ctm ? ctm9 : NULL);
	if (ctm_changed && swap >= 0)
		ac->ctm_dirty = false;

	spin_lock_irqsave(&ac->event_lock, flags);
	if (swap < 0 || !ac->swap_in_flight ||
	    (ac->completed_swap_valid && ac->completed_swap_id == (u32)swap)) {
		/*
		 * Nothing was submitted, teardown already aborted this flip,
		 * or the swap already completed.
		 */
		ev = ac->pending_event;
		ev_ref = ac->pending_event_vblank_ref;
		ac->pending_event = NULL;
		ac->pending_event_vblank_ref = false;
		ac->swap_in_flight = false;
	} else {
		ac->pending_swap_id = (u32)swap;
		ac->pending_swap_valid = true;
	}
	spin_unlock_irqrestore(&ac->event_lock, flags);

	if (swap < 0)
		appledrm_crtc_arm_or_send_event(ac, ev, ev_ref);
	else
		appledrm_crtc_send_event(ac, ev, ev_ref);
}

static const struct drm_crtc_funcs appledrm_crtc_funcs = {
	.reset = drm_atomic_helper_crtc_reset,
	.set_config = drm_atomic_helper_set_config,
	.page_flip = drm_atomic_helper_page_flip,
	.atomic_duplicate_state = drm_atomic_helper_crtc_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_crtc_destroy_state,
	.enable_vblank = appledrm_crtc_enable_vblank,
	.disable_vblank = appledrm_crtc_disable_vblank,
	.get_vblank_timestamp = appledrm_get_vblank_timestamp,
};

static const struct drm_crtc_helper_funcs appledrm_crtc_helper_funcs = {
	.atomic_check = appledrm_crtc_atomic_check,
	.atomic_enable = appledrm_crtc_atomic_enable,
	.atomic_disable = appledrm_crtc_atomic_disable,
	.atomic_flush = appledrm_crtc_atomic_flush,
};

/* ---- Plane helpers ---- */

#define APPLEDRM_FRAC_16_16(mult, div) (((mult) << 16) / (div))

static int appledrm_plane_atomic_check(struct drm_plane *plane, struct drm_atomic_commit *state)
{
	struct drm_plane_state *new_pstate = drm_atomic_get_new_plane_state(state, plane);
	struct drm_crtc_state *new_cstate;
	struct drm_framebuffer *fb;
	unsigned int i;
	int ret;

	if (!new_pstate->crtc)
		return 0;

	new_cstate = drm_atomic_get_new_crtc_state(state, new_pstate->crtc);
	if (WARN_ON(!new_cstate))
		return -EINVAL;

	/* DCP hardware supports 0.5x downscale to 4x upscale. */
	ret = drm_atomic_helper_check_plane_state(new_pstate, new_cstate,
						  APPLEDRM_FRAC_16_16(1, 2),
						  APPLEDRM_FRAC_16_16(4, 1),
						  true, true);
	if (ret < 0)
		return ret;

	if (!new_pstate->visible)
		return 0;

	/* DCP crashes if any visible blended surface is smaller than 32x32. */
	if (drm_rect_width(&new_pstate->dst) < 32 || drm_rect_height(&new_pstate->dst) < 32)
		return -EINVAL;

	fb = new_pstate->fb;
	if (!fb)
		return -EINVAL;

	/* Multi-planar YUV surfaces currently require a single backing BO. */
	if (fb->format->num_planes > 1) {
		const struct drm_gem_object *first = fb->obj[0];

		for (i = 1; i < fb->format->num_planes; i++) {
			if (fb->obj[i] && fb->obj[i] != first)
				return -EINVAL;
		}
	}

	/* Linear surfaces require 64-byte pitch alignment; reject unknown modifiers. */
	switch (fb->modifier) {
	case DRM_FORMAT_MOD_APPLE_INTERCHANGE:
		break;
	case DRM_FORMAT_MOD_LINEAR:
	case DRM_FORMAT_MOD_INVALID:
		for (i = 0; i < fb->format->num_planes; i++) {
			if (fb->pitches[i] & 63)
				return -EINVAL;
		}
		break;
	default:
		return -EINVAL;
	}

	return 0;
}

static bool appledrm_plane_format_mod_supported(struct drm_plane *plane,
						u32 format, u64 modifier)
{
	switch (modifier) {
	case DRM_FORMAT_MOD_LINEAR:
	case DRM_FORMAT_MOD_APPLE_INTERCHANGE:
		return true;
	default:
		return false;
	}
}

static void appledrm_plane_atomic_update(struct drm_plane *plane, struct drm_atomic_commit *state)
{
	/* Multi-plane submission happens atomically in crtc_atomic_flush. */
}

static const struct drm_plane_funcs appledrm_plane_funcs = {
	.update_plane = drm_atomic_helper_update_plane,
	.disable_plane = drm_atomic_helper_disable_plane,
	.reset = drm_atomic_helper_plane_reset,
	.atomic_duplicate_state = drm_atomic_helper_plane_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_plane_destroy_state,
	.format_mod_supported = appledrm_plane_format_mod_supported,
};

static const struct drm_plane_helper_funcs appledrm_plane_helper_funcs = {
	.atomic_check = appledrm_plane_atomic_check,
	.atomic_update = appledrm_plane_atomic_update,
};

/* ---- Connector & Encoder helpers ---- */

static enum drm_connector_status appledrm_conn_detect(struct drm_connector *conn, bool force)
{
	struct appledrm_connector *ac = to_apple_conn(conn);

	if (appledrm_rs_connector_detect(ac->port_id))
		return connector_status_connected;

	if (ac->drm_edid) {
		drm_edid_free(ac->drm_edid);
		ac->drm_edid = NULL;
		drm_edid_connector_update(conn, NULL);
	}
	return connector_status_disconnected;
}

static int appledrm_conn_get_modes(struct drm_connector *conn)
{
	struct appledrm_connector *ac = to_apple_conn(conn);
	struct appledrm_kms_mode_desc *descs;
	int count, i, added = 0;

	if (!ac->drm_edid) {
		u8 *edid_buf = kzalloc(2048, GFP_KERNEL);

		if (edid_buf) {
			int edid_len = appledrm_rs_connector_get_edid(ac->port_id, edid_buf, 2048);

			if (edid_len > 0)
				ac->drm_edid = drm_edid_alloc(edid_buf, edid_len);
			kfree(edid_buf);
		}
	}
	if (ac->drm_edid)
		drm_edid_connector_update(conn, ac->drm_edid);

	descs = kcalloc(64, sizeof(*descs), GFP_KERNEL);
	if (!descs)
		return 0;

	count = appledrm_rs_connector_get_modes(ac->port_id, descs, 64);
	for (i = 0; i < count; i++) {
		struct drm_display_mode *mode = drm_mode_create(conn->dev);

		if (!mode)
			break;
		mode->clock = descs[i].clock_khz;
		mode->hdisplay = descs[i].hdisplay;
		mode->hsync_start = descs[i].hsync_start;
		mode->hsync_end = descs[i].hsync_end;
		mode->htotal = descs[i].htotal;
		mode->vdisplay = descs[i].vdisplay;
		mode->vsync_start = descs[i].vsync_start;
		mode->vsync_end = descs[i].vsync_end;
		mode->vtotal = descs[i].vtotal;
		mode->type = DRM_MODE_TYPE_DRIVER |
			     (descs[i].is_preferred ? DRM_MODE_TYPE_PREFERRED : 0);
		drm_mode_set_name(mode);
		drm_mode_probed_add(conn, mode);
		added++;
	}

	if (ac->width_mm && ac->height_mm) {
		conn->display_info.width_mm = ac->width_mm;
		conn->display_info.height_mm = ac->height_mm;
	}
	/* The EDID update above reset the range. */
	appledrm_conn_update_vrr(ac);

	kfree(descs);
	return added;
}

static const struct drm_connector_funcs appledrm_conn_funcs = {
	.detect = appledrm_conn_detect,
	.fill_modes = drm_helper_probe_single_connector_modes,
	.reset = drm_atomic_helper_connector_reset,
	.atomic_duplicate_state = drm_atomic_helper_connector_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_connector_destroy_state,
};

static const struct drm_connector_helper_funcs appledrm_conn_helper_funcs = {
	.get_modes = appledrm_conn_get_modes,
};

static const struct drm_mode_config_funcs appledrm_mode_config_funcs = {
	.fb_create = drm_gem_fb_create,
	.atomic_check = drm_atomic_helper_check,
	.atomic_commit = drm_atomic_helper_commit,
};

static void appledrm_atomic_commit_tail(struct drm_atomic_commit *state)
{
	struct drm_device *dev = state->dev;

	drm_atomic_helper_commit_modeset_disables(dev, state);
	drm_atomic_helper_commit_modeset_enables(dev, state);
	drm_atomic_helper_commit_planes(dev, state, DRM_PLANE_COMMIT_ACTIVE_ONLY);
	drm_atomic_helper_fake_vblank(state);
	drm_atomic_helper_commit_hw_done(state);

	/*
	 * DCP has no hardware vblank interrupt and retires scanout surfaces
	 * asynchronously via swap_complete (D590/D594). Waiting on synthetic
	 * hrtimer vblanks can return before firmware switches DISP0 off the old
	 * framebuffers (and lets blocking modesets return before flip_done).
	 */
	drm_atomic_helper_wait_for_flip_done(dev, state);
	drm_atomic_helper_cleanup_planes(dev, state);
}

static const struct drm_mode_config_helper_funcs appledrm_mode_config_helper_funcs = {
	.atomic_commit_tail = appledrm_atomic_commit_tail,
};

#define APPLEDRM_DART_PAGE_SIZE 16384

struct appledrm_gem_object {
	struct drm_gem_dma_object dma;
	struct sg_table *scanout_sgt;
	dma_addr_t pool_dma_addr;
	bool pool_fixed_iova;
};

static void appledrm_gem_restore_direct_map(struct appledrm_gem_object *obj)
{
	struct scatterlist *sg;
	unsigned int i;

	if (!obj->scanout_sgt)
		return;

	for_each_sg(obj->scanout_sgt->sgl, sg, obj->scanout_sgt->orig_nents, i) {
		struct page *page = sg_page(sg);
		unsigned int nr_pages = PAGE_ALIGN(sg->offset + sg->length) >> PAGE_SHIFT;
		unsigned int j;

		for (j = 0; j < nr_pages; j++)
			set_direct_map_default_noflush(page + j);
	}

	flush_tlb_all();
	sg_free_table(obj->scanout_sgt);
	kfree(obj->scanout_sgt);
	obj->scanout_sgt = NULL;
}

static void appledrm_gem_free(struct drm_gem_object *gem_obj)
{
	struct appledrm_gem_object *obj =
		container_of(to_drm_gem_dma_obj(gem_obj), struct appledrm_gem_object, dma);

	if (obj->pool_fixed_iova) {
		obj->dma.dma_addr = obj->pool_dma_addr;
		obj->pool_fixed_iova = false;
	}

	appledrm_gem_restore_direct_map(obj);
	drm_gem_dma_free(&obj->dma);
}

static const struct drm_gem_object_funcs appledrm_gem_funcs = {
	.free = appledrm_gem_free,
	.print_info = drm_gem_dma_object_print_info,
	.get_sg_table = drm_gem_dma_object_get_sg_table,
	.vmap = drm_gem_dma_object_vmap,
	.mmap = drm_gem_dma_object_mmap,
	.vm_ops = &drm_gem_dma_vm_ops,
};

static struct drm_gem_object *appledrm_gem_create_object(struct drm_device *drm, size_t size)
{
	struct appledrm_gem_object *obj = kzalloc(sizeof(*obj), GFP_KERNEL);

	if (!obj)
		return ERR_PTR(-ENOMEM);
	obj->dma.base.funcs = &appledrm_gem_funcs;
	return &obj->dma.base;
}

static int appledrm_gem_remove_direct_map(struct drm_gem_dma_object *dma_obj)
{
	struct appledrm_gem_object *obj =
		container_of(dma_obj, struct appledrm_gem_object, dma);
	struct scatterlist *sg;
	unsigned int i;
	int ret = 0;

	if (!can_set_direct_map())
		return -EOPNOTSUPP;

	obj->scanout_sgt = drm_gem_dma_get_sg_table(dma_obj);
	if (IS_ERR(obj->scanout_sgt)) {
		ret = PTR_ERR(obj->scanout_sgt);
		obj->scanout_sgt = NULL;
		return ret;
	}

	for_each_sg(obj->scanout_sgt->sgl, sg, obj->scanout_sgt->orig_nents, i) {
		struct page *page = sg_page(sg);
		unsigned int nr_pages = PAGE_ALIGN(sg->offset + sg->length) >> PAGE_SHIFT;
		unsigned int j;

		for (j = 0; j < nr_pages; j++) {
			unsigned long start = (unsigned long)page_address(page + j);

			/* Retire AMCC cache-directory entries before removing linear WB alias. */
			dcache_clean_inval_poc(start, start + PAGE_SIZE);
			ret = set_direct_map_invalid_noflush(page + j);
			if (ret)
				goto err_restore;
		}
	}

	flush_tlb_all();
	return 0;

err_restore:
	appledrm_gem_restore_direct_map(obj);
	return ret;
}

static int appledrm_gem_map_nomap_pool(struct drm_gem_dma_object *dma_obj)
{
	struct appledrm_gem_object *obj =
		container_of(dma_obj, struct appledrm_gem_object, dma);
	struct appledrm_kms_handle *kms =
		container_of(dma_obj->base.dev, struct appledrm_kms_handle, drm);
	struct device *dev = dma_obj->base.dev->dev;
	dma_addr_t pool_dma = dma_obj->dma_addr;
	phys_addr_t phys = dma_to_phys(dev, pool_dma);
	resource_size_t size = dma_obj->base.size;
	u64 iova_base;

	if (!kms->scanout_pool_attached ||
	    phys < kms->scanout_pool.start ||
	    size > resource_size(&kms->scanout_pool) ||
	    phys - kms->scanout_pool.start >
		resource_size(&kms->scanout_pool) - size) {
		dev_err(dev,
			"scanout allocation %pa+%pa is outside no-map pool %pr\n",
			&phys, &size, &kms->scanout_pool);
		return -ERANGE;
	}

	if (of_property_read_u64(dev->of_node, "apple,scanout-iova-base",
				 &iova_base))
		return -EINVAL;

	obj->pool_dma_addr = pool_dma;
	obj->pool_fixed_iova = true;
	dma_obj->dma_addr = iova_base + (phys - kms->scanout_pool.start);
	return 0;
}

static int appledrm_gem_dumb_create(struct drm_file *file_priv, struct drm_device *drm,
				    struct drm_mode_create_dumb *args)
{
	struct drm_gem_dma_object *dma_obj;
	int ret;

	args->pitch = ALIGN(DIV_ROUND_UP(args->width * args->bpp, 8), 64);
	args->size = round_up(args->pitch * args->height, APPLEDRM_DART_PAGE_SIZE);

	dma_obj = drm_gem_dma_create(drm, args->size);
	if (IS_ERR(dma_obj))
		return PTR_ERR(dma_obj);

	if (of_property_read_bool(drm->dev->of_node, "apple,scanout-memory-is-nomap"))
		ret = appledrm_gem_map_nomap_pool(dma_obj);
	else
		ret = appledrm_gem_remove_direct_map(dma_obj);
	if (ret) {
		drm_gem_object_put(&dma_obj->base);
		return ret;
	}

	ret = drm_gem_handle_create(file_priv, &dma_obj->base, &args->handle);
	drm_gem_object_put(&dma_obj->base);
	return ret;
}

DEFINE_DRM_GEM_DMA_FOPS(appledrm_fops);

static const struct drm_driver appledrm_driver = {
	.driver_features = DRIVER_MODESET | DRIVER_GEM | DRIVER_ATOMIC |
			   DRIVER_SYNCOBJ | DRIVER_SYNCOBJ_TIMELINE,
	.fops = &appledrm_fops,
	.name = "apple",
	.desc = "Apple Silicon Rust DCP DRM driver",
	.major = 2,
	.minor = 0,
	.gem_create_object = appledrm_gem_create_object,
	DRM_GEM_DMA_DRIVER_OPS_VMAP_WITH_DUMB_CREATE(appledrm_gem_dumb_create),
	DRM_FBDEV_DMA_DRIVER_OPS,
};

/* Optional simplefb aperture handoff — succeeds cleanly even when /vram is absent (Goal #4). */
static void appledrm_remove_optional_boot_fb(struct device *parent)
{
	struct device_node *fb_np = NULL;
	struct resource res;
	int idx;

	if (parent && parent->of_node) {
		idx = of_property_match_string(parent->of_node, "memory-region-names",
					       "framebuffer");
		if (idx >= 0)
			fb_np = of_parse_phandle(parent->of_node, "memory-region", idx);
	}
	if (!fb_np)
		fb_np = of_find_node_by_path("/reserved-memory/framebuffer");
	if (!fb_np)
		fb_np = of_find_compatible_node(NULL, NULL, "simple-framebuffer");
	if (!fb_np)
		return;
	if (of_address_to_resource(fb_np, 0, &res) == 0)
		aperture_remove_conflicting_devices(res.start, resource_size(&res),
						    appledrm_driver.name);
	of_node_put(fb_np);
}

static int appledrm_get_scanout_pool_resource(struct device *dev,
					      struct resource *pool_r)
{
	struct device_node *node;
	int idx, ret = -ENODEV;

	idx = of_property_match_string(dev->of_node, "memory-region-names",
				       "scanout-pool");
	if (idx < 0)
		return idx;

	node = of_parse_phandle(dev->of_node, "memory-region", idx);
	if (!node)
		return -ENODEV;

	if (!of_device_is_available(node) ||
	    !of_device_is_compatible(node, "shared-dma-pool") ||
	    !of_property_read_bool(node, "no-map")) {
		dev_err(dev, "scanout-pool must be an available no-map shared-dma-pool\n");
		goto out_put;
	}

	ret = of_address_to_resource(node, 0, pool_r);

out_put:
	of_node_put(node);
	return ret;
}

int appledrm_kms_register(struct device *parent,
			  const struct appledrm_kms_topology *topo,
			  struct appledrm_kms_handle **out)
{
	struct appledrm_kms_handle *kms;
	u32 i, p;
	int ret;

	if (!parent || !topo || !out || topo->nr_crtcs == 0 ||
	    topo->nr_crtcs > APPLEDRM_MAX_CRTCS ||
	    topo->nr_ports > APPLEDRM_MAX_PORTS)
		return -EINVAL;

	*out = NULL;
	appledrm_remove_optional_boot_fb(parent);

	ret = dma_set_mask_and_coherent(parent, DMA_BIT_MASK(42));
	if (ret)
		return ret;

	kms = devm_drm_dev_alloc(parent, &appledrm_driver, struct appledrm_kms_handle, drm);
	if (IS_ERR(kms))
		return PTR_ERR(kms);

	if (parent->of_node &&
	    of_property_read_bool(parent->of_node, "apple,scanout-memory-is-nomap")) {
		ret = appledrm_get_scanout_pool_resource(parent, &kms->scanout_pool);
		if (ret)
			return ret;
		ret = of_reserved_mem_device_init_by_name(parent, parent->of_node,
							  "scanout-pool");
		if (ret)
			return ret;
		kms->scanout_pool_attached = true;
	}

	kms->nr_crtcs = topo->nr_crtcs;
	kms->nr_ports = topo->nr_ports;
	INIT_WORK(&kms->hpd_work, appledrm_hpd_work_fn);
	INIT_WORK(&kms->vrr_work, appledrm_vrr_work_fn);

	ret = drmm_mode_config_init(&kms->drm);
	if (ret)
		return ret;

	kms->drm.mode_config.min_width = 32;
	kms->drm.mode_config.min_height = 32;
	kms->drm.mode_config.max_width = 7680;
	kms->drm.mode_config.max_height = 4320;
	kms->drm.mode_config.funcs = &appledrm_mode_config_funcs;
	kms->drm.mode_config.helper_private = &appledrm_mode_config_helper_funcs;
	kms->drm.mode_config.async_page_flip = false;

	for (i = 0; i < topo->nr_crtcs; i++) {
		struct appledrm_crtc *ac = &kms->crtcs[i];
		struct drm_plane *primary = NULL;
		u32 nplanes = clamp_t(u32, topo->planes_per_crtc, 1, APPLEDRM_MAX_PLANES);

		ac->idx = i;
		ac->active_port_id = U32_MAX;
		spin_lock_init(&ac->event_lock);
		spin_lock_init(&ac->vblank_lock);
		hrtimer_setup(&ac->vblank_timer, appledrm_vblank_timer_fn,
			      CLOCK_MONOTONIC, HRTIMER_MODE_ABS);

		for (p = 0; p < nplanes; p++) {
			enum drm_plane_type ptype = (p == 0) ? DRM_PLANE_TYPE_PRIMARY
							     : DRM_PLANE_TYPE_OVERLAY;
			struct drm_plane *plane;

			plane = drmm_universal_plane_alloc(&kms->drm, struct drm_plane, dev,
							   BIT(i), &appledrm_plane_funcs,
							   appledrm_plane_formats,
							   ARRAY_SIZE(appledrm_plane_formats),
							   appledrm_plane_modifiers, ptype,
							   "dcp%u-plane%u", i, p);
			if (IS_ERR(plane))
				return PTR_ERR(plane);

			drm_plane_helper_add(plane, &appledrm_plane_helper_funcs);
			drm_plane_create_blend_mode_property(plane,
							     BIT(DRM_MODE_BLEND_PREMULTI) |
							     BIT(DRM_MODE_BLEND_COVERAGE) |
							     BIT(DRM_MODE_BLEND_PIXEL_NONE));
			drm_plane_create_color_properties(plane,
							  (1 << DRM_COLOR_ENCODING_MAX) - 1,
							  (1 << DRM_COLOR_RANGE_MAX) - 1,
							  DRM_COLOR_YCBCR_BT709,
							  DRM_COLOR_YCBCR_LIMITED_RANGE);
			if (p == 0)
				primary = plane;
		}

		ret = drmm_crtc_init_with_planes(&kms->drm, &ac->base, primary, NULL,
						 &appledrm_crtc_funcs, "dcp-crtc-%u", i);
		if (ret)
			return ret;

		drm_crtc_helper_add(&ac->base, &appledrm_crtc_helper_funcs);
		drm_crtc_enable_color_mgmt(&ac->base, 0, true, 0);
	}

	for (i = 0; i < topo->nr_ports; i++) {
		const struct appledrm_kms_port_info *pi = &topo->ports[i];
		struct appledrm_connector *ac = &kms->conns[i];

		ac->port_id = pi->port_id;
		ac->width_mm = pi->width_mm;
		ac->height_mm = pi->height_mm;

		ac->encoder.possible_crtcs = pi->possible_crtcs;
		ret = drmm_encoder_init(&kms->drm, &ac->encoder, NULL, DRM_MODE_ENCODER_TMDS,
					"dcp-enc-%u", pi->port_id);
		if (ret)
			return ret;

		ret = drmm_connector_init(&kms->drm, &ac->base, &appledrm_conn_funcs,
					  pi->connector_type, NULL);
		if (ret)
			return ret;

		drm_connector_helper_add(&ac->base, &appledrm_conn_helper_funcs);
		ac->base.polled = DRM_CONNECTOR_POLL_HPD;
		drm_connector_attach_encoder(&ac->base, &ac->encoder);

		if (pi->connector_type == DRM_MODE_CONNECTOR_eDP) {
			ret = drm_connector_attach_vrr_capable_property(&ac->base);
			if (ret)
				return ret;
		}
	}

	ret = drm_vblank_init(&kms->drm, topo->nr_crtcs);
	if (ret)
		return ret;

	drm_mode_config_reset(&kms->drm);

	ret = drm_dev_register(&kms->drm, 0);
	if (ret)
		return ret;

	drm_kms_helper_poll_init(&kms->drm);
	*out = kms;
	return 0;
}

/*
 * Sets up the in-kernel clients (fbdev). This probes and enables the connected
 * outputs right away, and a built-in panel always counts as connected, so its
 * engine has to be running by now.
 */
void appledrm_kms_client_setup(struct appledrm_kms_handle *kms)
{
	int idx;

	if (!kms || !drm_dev_enter(&kms->drm, &idx))
		return;
	drm_client_setup(&kms->drm, NULL);
	drm_dev_exit(idx);
}

void appledrm_kms_get(struct appledrm_kms_handle *kms)
{
	if (kms)
		drm_dev_get(&kms->drm);
}

void appledrm_kms_put(struct appledrm_kms_handle *kms)
{
	if (kms)
		drm_dev_put(&kms->drm);
}

void appledrm_kms_unregister(struct appledrm_kms_handle *kms)
{
	u32 i;

	if (!kms)
		return;

	drm_kms_helper_poll_fini(&kms->drm);
	/*
	 * Unplug first so every concurrent drm_dev_enter() reader (vblank,
	 * hotplug, timing, crash, brightness) completes and future ones see
	 * unplugged before we tear down workqueues and hrtimers.
	 */
	drm_dev_unplug(&kms->drm);
	cancel_work_sync(&kms->hpd_work);
	cancel_work_sync(&kms->vrr_work);
	drm_atomic_helper_shutdown(&kms->drm);
	for (i = 0; i < kms->nr_crtcs; i++) {
		appledrm_crtc_drain_pending_event(&kms->crtcs[i]);
		hrtimer_cancel(&kms->crtcs[i].vblank_timer);
	}
	for (i = 0; i < kms->nr_ports; i++) {
		drm_edid_free(kms->conns[i].drm_edid);
		kms->conns[i].drm_edid = NULL;
	}
	if (kms->scanout_pool_attached) {
		of_reserved_mem_device_release(kms->drm.dev);
		kms->scanout_pool_attached = false;
	}
}

/*
 * Runs an otherwise empty atomic commit on an active CRTC, so that state
 * staged outside DRM (the panel brightness) reaches the firmware through the
 * normal flush path with the planes' current framebuffers.
 */
int appledrm_kms_commit_crtc(struct appledrm_kms_handle *kms, u32 crtc_idx)
{
	struct drm_modeset_acquire_ctx ctx;
	struct drm_atomic_commit *state;
	struct drm_crtc_state *cstate;
	int idx, ret;

	if (!kms || crtc_idx >= kms->nr_crtcs)
		return -EINVAL;
	if (!drm_dev_enter(&kms->drm, &idx))
		return -ENODEV;

	state = drm_atomic_commit_alloc(&kms->drm);
	if (!state) {
		drm_dev_exit(idx);
		return -ENOMEM;
	}

	drm_modeset_acquire_init(&ctx, 0);
	state->acquire_ctx = &ctx;
retry:
	cstate = drm_atomic_get_crtc_state(state, &kms->crtcs[crtc_idx].base);
	if (IS_ERR(cstate))
		ret = PTR_ERR(cstate);
	else if (!cstate->active)
		ret = -ENOLINK;
	else {
		ret = drm_atomic_add_affected_planes(state, &kms->crtcs[crtc_idx].base);
		if (!ret)
			ret = drm_atomic_nonblocking_commit(state);
	}
	if (ret == -EDEADLK) {
		drm_atomic_commit_clear(state);
		drm_modeset_backoff(&ctx);
		goto retry;
	}

	drm_atomic_commit_put(state);
	drm_modeset_drop_locks(&ctx);
	drm_modeset_acquire_fini(&ctx);
	drm_dev_exit(idx);
	return ret;
}

int appledrm_kms_suspend(struct appledrm_kms_handle *kms)
{
	int idx, ret;

	if (!kms || !drm_dev_enter(&kms->drm, &idx))
		return 0;
	ret = drm_mode_config_helper_suspend(&kms->drm);
	drm_dev_exit(idx);
	return ret;
}

int appledrm_kms_resume(struct appledrm_kms_handle *kms)
{
	int idx, ret;

	if (!kms || !drm_dev_enter(&kms->drm, &idx))
		return 0;
	ret = drm_mode_config_helper_resume(&kms->drm);
	drm_dev_exit(idx);
	return ret;
}

void appledrm_kms_hotplug_event(struct appledrm_kms_handle *kms, u32 port_id)
{
	int idx;
	u32 i;

	if (!kms || !drm_dev_enter(&kms->drm, &idx))
		return;

	if (port_id == U32_MAX) {
		for (i = 0; i < kms->nr_ports; i++)
			set_bit(i, &kms->hpd_port_mask);
	} else {
		for (i = 0; i < kms->nr_ports; i++) {
			if (kms->conns[i].port_id == port_id) {
				set_bit(i, &kms->hpd_port_mask);
				break;
			}
		}
	}
	schedule_work(&kms->hpd_work);
	drm_dev_exit(idx);
}

void appledrm_kms_vrr_caps_changed(struct appledrm_kms_handle *kms)
{
	int idx;

	if (!kms || !drm_dev_enter(&kms->drm, &idx))
		return;
	schedule_work(&kms->vrr_work);
	drm_dev_exit(idx);
}

void appledrm_kms_update_timing(struct appledrm_kms_handle *kms, u32 crtc_idx,
				u64 lead_nclks, u64 period_nclks)
{
	struct appledrm_crtc *ac;
	unsigned long flags;
	int idx;

	if (!kms || crtc_idx >= kms->nr_crtcs)
		return;
	if (!drm_dev_enter(&kms->drm, &idx))
		return;

	ac = &kms->crtcs[crtc_idx];
	spin_lock_irqsave(&ac->vblank_lock, flags);
	ac->fw_lead_nclks = lead_nclks;
	ac->fw_period_nclks = period_nclks;
	ac->fw_lead_ns = lead_nclks ? nclks_to_ns(lead_nclks) : 0;
	ac->fw_period_ns = period_nclks ? nclks_to_ns(period_nclks) : 0;
	if (ac->vblank_period || ac->fw_period_ns) {
		ac->vblank_period = timer_period(ac);
		ac->vblank_offset = completion_offset(ac);
	}
	spin_unlock_irqrestore(&ac->vblank_lock, flags);
	drm_dev_exit(idx);
}

void appledrm_kms_trace_swap_submit(struct appledrm_kms_handle *kms, u32 crtc_idx,
				    u32 swap_id, u64 start_ticks,
				    u64 submit_ticks, u64 ack_ticks)
{
	int idx;

	if (!kms || crtc_idx >= kms->nr_crtcs)
		return;
	if (!drm_dev_enter(&kms->drm, &idx))
		return;

	trace_appledrm_swap_submit(crtc_idx, swap_id, start_ticks, submit_ticks, ack_ticks);
	drm_dev_exit(idx);
}

void appledrm_kms_deliver_vblank(struct appledrm_kms_handle *kms, u32 crtc_idx, u32 swap_id,
				 u64 present_ktime_ns, bool from_hw_ts,
				 u64 counter_ticks, u64 clock0_ticks, u64 clock2_ticks)
{
	struct appledrm_crtc *ac;
	struct drm_pending_vblank_event *ev = NULL;
	bool ev_ref = false;
	unsigned long flags;
	u64 fw_lead_nclks, fw_period_nclks;
	int idx;

	if (!kms || crtc_idx >= kms->nr_crtcs)
		return;
	if (!drm_dev_enter(&kms->drm, &idx))
		return;

	ac = &kms->crtcs[crtc_idx];
	spin_lock_irqsave(&ac->vblank_lock, flags);
	fw_lead_nclks = ac->fw_lead_nclks;
	fw_period_nclks = ac->fw_period_nclks;
	spin_unlock_irqrestore(&ac->vblank_lock, flags);

	trace_appledrm_swap_timing(crtc_idx, swap_id, counter_ticks, clock0_ticks,
				   clock2_ticks, fw_lead_nclks, fw_period_nclks);

	appledrm_vblank_completion(ac, ns_to_ktime(present_ktime_ns), from_hw_ts);
	drm_crtc_handle_vblank(&ac->base);

	spin_lock_irqsave(&ac->event_lock, flags);
	if (!ac->swap_in_flight) {
		/* Completion of a swap nobody waits for any more. */
	} else if (!ac->pending_swap_valid) {
		/* The submitter has not learned its swap id yet; leave it a note. */
		ac->completed_swap_id = swap_id;
		ac->completed_swap_valid = true;
	} else if (ac->pending_swap_id == swap_id) {
		ev = ac->pending_event;
		ev_ref = ac->pending_event_vblank_ref;
		ac->pending_event = NULL;
		ac->pending_event_vblank_ref = false;
		ac->pending_swap_valid = false;
		ac->swap_in_flight = false;
	}
	spin_unlock_irqrestore(&ac->event_lock, flags);

	appledrm_crtc_send_event(ac, ev, ev_ref);
	drm_dev_exit(idx);
}

void appledrm_kms_crtc_abort_flip(struct appledrm_kms_handle *kms, u32 crtc_idx)
{
	struct appledrm_crtc *ac;
	unsigned long flags;
	int idx;

	if (!kms || crtc_idx >= kms->nr_crtcs)
		return;
	if (!drm_dev_enter(&kms->drm, &idx))
		return;

	ac = &kms->crtcs[crtc_idx];
	appledrm_crtc_drain_pending_event(ac);
	/*
	 * Keep the vblank grid free-running on the mode period while DRM still
	 * considers vblank enabled so any subsequent failed flip's armed event
	 * still fires. Clearing vblank_synced re-anchors on the next healthy
	 * swap completion; atomic_enable resets the full grid on re-modeset.
	 */
	spin_lock_irqsave(&ac->vblank_lock, flags);
	ac->vblank_synced = false;
	ac->vrr_max_ns = 0;
	ac->vblank_period = timer_period(ac);
	spin_unlock_irqrestore(&ac->vblank_lock, flags);
	drm_dev_exit(idx);
}
