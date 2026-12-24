/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Copyright (c) The Gravity Linux Contributors */

#ifndef _APPLEDRM_SUBSYS_SHIM_H_
#define _APPLEDRM_SUBSYS_SHIM_H_

#include <linux/types.h>

struct device;
struct phy;
struct mux_control;
struct gpio_desc;
struct typec_mux_dev;
struct backlight_device;

struct regmap;

struct appledrm_pm_handles {
	struct device *fe_dev;
	struct device *cpu_dev;
	struct device *pmp_dev;
	struct regmap *shared_pmgr;
	u32 shared_base;
	u32 shared_mask_bit;
	u32 shared_pwr_bit;
	bool has_shared_pmgr;
};

/* DMA & PIODMA helpers */
void *appledrm_subsys_dma_alloc(struct device *dev, size_t size, u64 *dva_out);
void appledrm_subsys_dma_free(struct device *dev, size_t size, void *cpu_ptr, u64 dva);
void *appledrm_subsys_rtkit_map_iova(struct device *dev, u64 iova, size_t size);
void appledrm_subsys_rtkit_unmap_iova(void *cpu_ptr);
int appledrm_subsys_piodma_map(struct device *piodma_dev, struct device *dcp_dev,
			       void *cpu_ptr, u64 dva, size_t size, u64 *iova_out,
			       bool *mapped_out);
void appledrm_subsys_piodma_unmap(struct device *piodma_dev, struct device *dcp_dev,
				  u64 iova, size_t size);
struct device *appledrm_subsys_get_piodma_dev(struct device *dev);

/* Power domains, PMP report, shared display PMGR & DART retention helpers */
int appledrm_subsys_mapping_context_init(struct device *dev);
int appledrm_subsys_pm_attach(struct device *dev, struct device *piodma_dev,
			      struct appledrm_pm_handles *out);
int appledrm_subsys_pm_power(struct device *pd_dev, bool on);
int appledrm_subsys_pmp_set(struct device *pmp_dev, bool active);
int appledrm_subsys_shared_pmgr_set(const struct appledrm_pm_handles *pm, bool active);
int appledrm_subsys_shared_pmgr_read(const struct appledrm_pm_handles *pm,
				     u32 *c028_out, u32 *r4000_out,
				     u32 *r9c14_out, u32 *c020_out,
				     u32 *c024_out);
int appledrm_subsys_dart_retained_streams(struct device *dcp_dev, struct device *piodma_dev,
					  bool enable);
int appledrm_subsys_dev_rpm_power(struct device *dev, bool on);

struct of_device_id;

/* Device Tree & ARM64 counter helpers */
u32 appledrm_subsys_count_available_of(const struct of_device_id *matches);
int appledrm_subsys_of_alias_read_u32(const char *alias, const char *prop, u32 *out);
bool appledrm_subsys_of_routes_oled_panel(struct device *dev);
int appledrm_subsys_of_read_prop(struct device *dev, const char *name,
				 u8 *out_buf, size_t max_len);
int appledrm_subsys_of_get_bw_scratch(struct device *dev, u64 *res_start_out, u64 *res_size_out,
				      u32 *disp_idx_out, u32 *offset_out);
u64 appledrm_subsys_cntvct(void);
void appledrm_subsys_fw_clock_snapshot(u64 *ktime_ns_out, u64 *fw_ticks_out);

/* PHY / Mux / GPIO helpers (Layer-2 physical output ports) */
int appledrm_subsys_phy_get_optional(struct device *dev, const char *name, struct phy **out);
int appledrm_subsys_phy_get_required(struct device *dev, const char *name, struct phy **out);
int appledrm_subsys_phy_power(struct phy *phy, bool on);
int appledrm_subsys_phy_set_mode(struct phy *phy, bool dp_mode, int submode);
int appledrm_subsys_phy_dp_configure(struct phy *phy, u32 link_rate_mbps, u32 lanes,
				     bool set_rate, bool set_lanes);
int appledrm_subsys_phy_dp_caps(struct phy *phy, u32 *max_rate_mbps, u32 *max_lanes);

int appledrm_subsys_mux_get_optional(struct device *dev, const char *name,
				     struct mux_control **out);
int appledrm_subsys_mux_get_required(struct device *dev, const char *name,
				     struct mux_control **out);
int appledrm_subsys_mux_select(struct mux_control *mux, u32 state);
void appledrm_subsys_mux_deselect(struct mux_control *mux);

typedef void (*appledrm_hpd_cb_t)(void *ctx, bool connected);
int appledrm_subsys_gpio_get_optional(struct device *dev, const char *con_id, bool output,
				      bool init_high, struct gpio_desc **out);
int appledrm_subsys_gpio_get_val(struct gpio_desc *desc);
void appledrm_subsys_gpio_set_val(struct gpio_desc *desc, bool high);
int appledrm_subsys_gpio_request_irq(struct device *dev, struct gpio_desc *desc,
				     appledrm_hpd_cb_t cb, void *ctx,
				     u32 initial_delay_ms);

/* Type-C DP Alt-Mode mux consumer callback */
typedef void (*appledrm_typec_cb_t)(void *ctx, bool hpd, bool irq, u32 dp_mode);
struct typec_mux_dev *appledrm_subsys_typec_mux_register(struct device *dev,
							 appledrm_typec_cb_t cb,
							 void *ctx);
void appledrm_subsys_typec_mux_unregister(struct typec_mux_dev *mux);

/* Non-blocking backlight device wrapper (never sleeps in update_status) */
typedef int (*appledrm_bl_set_cb_t)(void *ctx, u32 level);
typedef u32 (*appledrm_bl_get_cb_t)(void *ctx);
typedef int (*appledrm_bl_flush_cb_t)(void *ctx);
struct backlight_device *appledrm_subsys_backlight_register(struct device *dev,
							    const char *name,
							    u32 max_brightness,
							    u32 initial_brightness,
							    appledrm_bl_set_cb_t set_cb,
							    appledrm_bl_get_cb_t get_cb,
							    appledrm_bl_flush_cb_t flush_cb,
							    void *ctx);
void appledrm_subsys_backlight_unregister(struct backlight_device *bd);

#endif /* _APPLEDRM_SUBSYS_SHIM_H_ */
