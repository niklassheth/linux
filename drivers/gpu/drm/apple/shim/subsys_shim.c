// SPDX-License-Identifier: GPL-2.0-or-later
/* Copyright (c) The Gravity Linux Contributors */

/*
 * Razor-thin C consumer wrappers for kernel subsystems without upstream Rust
 * bindings in 7.3.9 (DMA/PIODMA, PM domains, PMP report, PHY, Mux, GPIO,
 * Type-C mux, Backlight, and ARM64 CNTVCT/ktime). All policy & state live in
 * Rust.
 */

#include <linux/backlight.h>
#include <linux/clk.h>
#include <linux/delay.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/gpio/consumer.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/iommu.h>
#include <linux/ktime.h>
#include <linux/mux/consumer.h>
#include <linux/of.h>
#include <linux/of_address.h>
#include <linux/of_device.h>
#include <linux/of_platform.h>
#include <linux/phy/phy.h>
#include <linux/phy/phy-dp.h>
#include <linux/platform_device.h>
#include <linux/pm_domain.h>
#include <linux/pm_runtime.h>
#include <linux/scatterlist.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/soc/apple/pmp-report.h>
#include <linux/usb/typec_dp.h>
#include <linux/usb/typec_mux.h>
#include <linux/workqueue.h>
#include <asm/arch_timer.h>

#include "subsys_shim.h"

void *appledrm_subsys_dma_alloc(struct device *dev, size_t size, u64 *dva_out)
{
	dma_addr_t dma_handle = 0;
	void *cpu;

	if (!dev || !size || !dva_out)
		return NULL;

	cpu = dma_alloc_coherent(dev, size, &dma_handle, GFP_KERNEL);
	if (!cpu)
		return NULL;

	*dva_out = (u64)dma_handle;
	return cpu;
}

void appledrm_subsys_dma_free(struct device *dev, size_t size, void *cpu_ptr, u64 dva)
{
	if (dev && cpu_ptr && size)
		dma_free_coherent(dev, size, cpu_ptr, (dma_addr_t)dva);
}

void *appledrm_subsys_rtkit_map_iova(struct device *dev, u64 iova, size_t size)
{
	struct iommu_domain *dom;
	phys_addr_t paddr;

	if (!dev || !iova || !size)
		return NULL;

	dom = iommu_get_domain_for_dev(dev);
	if (!dom)
		return NULL;

	paddr = iommu_iova_to_phys(dom, (dma_addr_t)iova);
	if (!paddr)
		return NULL;

	/* Map write-combined to avoid WB AMCC directory state faults on DCP RAM. */
	return memremap(paddr, size, MEMREMAP_WC);
}

void appledrm_subsys_rtkit_unmap_iova(void *cpu_ptr)
{
	if (cpu_ptr)
		memunmap(cpu_ptr);
}

int appledrm_subsys_dma_map_reg(struct device *dev, u64 paddr, size_t size, u64 *dva_out)
{
	dma_addr_t dva;

	if (!dev || !size || !dva_out)
		return -EINVAL;

	dva = dma_map_resource(dev, (phys_addr_t)paddr, size, DMA_BIDIRECTIONAL, 0);
	if (dma_mapping_error(dev, dva))
		return -ENOMEM;

	*dva_out = (u64)dva;
	return 0;
}

void appledrm_subsys_dma_unmap_reg(struct device *dev, u64 dva, size_t size)
{
	if (dev && size)
		dma_unmap_resource(dev, (dma_addr_t)dva, size, DMA_BIDIRECTIONAL, 0);
}

struct device *appledrm_subsys_get_piodma_dev(struct device *dev)
{
	struct device_node *np;
	struct platform_device *pdev;
	int ret;

	if (!dev || !dev->of_node)
		return NULL;

	np = of_parse_phandle(dev->of_node, "apple,piodma", 0);
	if (!np)
		np = of_get_child_by_name(dev->of_node, "piodma");
	if (!np)
		return NULL;

	pdev = of_find_device_by_node(np);
	if (!pdev) {
		pdev = of_platform_device_create(np, NULL, dev);
		if (!pdev) {
			of_node_put(np);
			return NULL;
		}
		ret = dma_set_mask_and_coherent(&pdev->dev, DMA_BIT_MASK(42));
		if (ret) {
			of_platform_device_destroy(&pdev->dev, NULL);
			of_node_put(np);
			return NULL;
		}
		ret = of_dma_configure(&pdev->dev, np, true);
		if (ret) {
			of_platform_device_destroy(&pdev->dev, NULL);
			of_node_put(np);
			return NULL;
		}
	}
	of_node_put(np);
	return &pdev->dev;
}

int appledrm_subsys_piodma_map(struct device *piodma_dev, struct device *dcp_dev,
			       void *cpu_ptr, u64 dva, size_t size, u64 *iova_out)
{
	struct iommu_domain *pio_dom;
	struct sg_table sgt;
	ssize_t mapped;
	int ret;

	if (!iova_out || !size || !cpu_ptr)
		return -EINVAL;

	/* If no distinct PIODMA domain exists, the DART DVA is directly usable. */
	if (!piodma_dev || !dcp_dev) {
		*iova_out = dva;
		return 0;
	}

	pio_dom = iommu_get_domain_for_dev(piodma_dev);
	if (!pio_dom || pio_dom == iommu_get_domain_for_dev(dcp_dev)) {
		*iova_out = dva;
		return 0;
	}

	ret = dma_get_sgtable(dcp_dev, &sgt, cpu_ptr, (dma_addr_t)dva, size);
	if (ret)
		return ret;

	mapped = iommu_map_sgtable(pio_dom, (unsigned long)dva, &sgt,
				   IOMMU_READ | IOMMU_WRITE);
	sg_free_table(&sgt);
	if (mapped < 0 || (size_t)mapped != size)
		return mapped < 0 ? (int)mapped : -EIO;

	*iova_out = dva;
	return 0;
}

void appledrm_subsys_piodma_unmap(struct device *piodma_dev, u64 iova, size_t size)
{
	struct iommu_domain *pio_dom;

	if (!piodma_dev || !size)
		return;

	pio_dom = iommu_get_domain_for_dev(piodma_dev);
	if (pio_dom)
		iommu_unmap(pio_dom, iova, size);
}

int appledrm_subsys_pm_attach(struct device *dev, bool allow_cpu_domain,
			      struct appledrm_pm_handles *out)
{
	struct device *pd;
	struct device_node *pmp_np;

	if (!dev || !out)
		return -EINVAL;

	memset(out, 0, sizeof(*out));

	pd = dev_pm_domain_attach_by_name(dev, "fe");
	if (!IS_ERR_OR_NULL(pd)) {
		if (pm_runtime_resume_and_get(pd) < 0) {
			dev_pm_domain_detach(pd, false);
		} else {
			device_link_add(dev, pd, DL_FLAG_STATELESS);
			out->fe_dev = pd;
		}
	}

	if (allow_cpu_domain) {
		pd = dev_pm_domain_attach_by_name(dev, "cpu");
		if (!IS_ERR_OR_NULL(pd)) {
			if (pm_runtime_resume_and_get(pd) < 0) {
				dev_pm_domain_detach(pd, false);
			} else {
				device_link_add(dev, pd, DL_FLAG_STATELESS);
				out->cpu_dev = pd;
			}
		}
	}

	pmp_np = of_parse_phandle(dev->of_node, "apple,pmp-report", 0);
	if (!pmp_np)
		pmp_np = of_parse_phandle(dev->of_node, "apple,retirement-report", 0);
	if (pmp_np) {
		struct device *pmp_dev = devm_apple_pmp_report_idle_owner(dev, pmp_np);

		of_node_put(pmp_np);
		if (!IS_ERR_OR_NULL(pmp_dev))
			out->pmp_dev = pmp_dev;
	}

	return 0;
}

int appledrm_subsys_pm_power(struct device *pd_dev, bool on)
{
	if (!pd_dev)
		return 0;
	if (on)
		return pm_runtime_resume_and_get(pd_dev);
	return pm_runtime_put_sync(pd_dev);
}

int appledrm_subsys_pmp_set(struct device *pmp_dev, bool active)
{
	if (!pmp_dev)
		return 0;
	if (active)
		return pm_runtime_resume_and_get(pmp_dev);
	return pm_runtime_put_sync(pmp_dev);
}

void *appledrm_subsys_ioremap_res0(struct device *dev)
{
	struct platform_device *pdev;
	void __iomem *base;

	if (!dev)
		return NULL;

	pdev = to_platform_device(dev);
	base = devm_platform_ioremap_resource(pdev, 0);
	return IS_ERR(base) ? NULL : (__force void *)base;
}

static const struct of_device_id appledrm_count_engines[] = {
	{ .compatible = "apple,t8132-dcp" },
	{ .compatible = "apple,t8132-dcpext" },
	{ .compatible = "apple,t8132-dcp-panel" },
	{ .compatible = "apple,t6040-dcp" },
	{ .compatible = "apple,t6040-dcpext" },
	{ .compatible = "apple,t6041-dcp" },
	{ .compatible = "apple,t6041-dcpext" },
	{ .compatible = "apple,t8142-dcp" },
	{ .compatible = "apple,t8142-dcpext" },
	{ .compatible = "apple,t6050-dcp" },
	{ .compatible = "apple,t6050-dcpext" },
	{}
};

static const struct of_device_id appledrm_count_ports[] = {
	{ .compatible = "apple,display-port-hdmi" },
	{ .compatible = "apple,display-port-typec" },
	{ .compatible = "apple,t8132-fixed-dp" },
	{ .compatible = "apple,t8142-fixed-dp" },
	{ .compatible = "apple,floating-dp" },
	{ .compatible = "apple,display-port-edp" },
	{ .compatible = "apple,display-port-oled" },
	{}
};

void appledrm_subsys_expected_counts(u32 *nr_engines_out, u32 *nr_ports_out)
{
	struct device_node *np;
	u32 ne = 0, np_cnt = 0;

	for_each_matching_node(np, appledrm_count_engines) {
		if (of_device_is_available(np))
			ne++;
	}
	for_each_matching_node(np, appledrm_count_ports) {
		if (of_device_is_available(np))
			np_cnt++;
	}
	if (nr_engines_out)
		*nr_engines_out = ne;
	if (nr_ports_out)
		*nr_ports_out = np_cnt;
}

const void *appledrm_subsys_dev_of_node(struct device *dev)
{
	return dev ? dev->of_node : NULL;
}

const void *appledrm_subsys_of_parse_phandle(struct device *dev, const char *prop, int index)
{
	struct device_node *np;

	if (!dev || !dev->of_node || !prop)
		return NULL;

	np = of_parse_phandle(dev->of_node, prop, index);
	if (!np)
		return NULL;
	/* Static DT node pointer used strictly as an opaque identity key. */
	of_node_put(np);
	return np;
}

bool appledrm_subsys_of_has_prop(struct device *dev, const char *prop)
{
	if (!dev || !dev->of_node || !prop)
		return false;
	return of_property_read_bool(dev->of_node, prop);
}

int appledrm_subsys_of_read_u32_index(struct device *dev, const char *prop, u32 index, u32 *out)
{
	if (!dev || !dev->of_node || !prop || !out)
		return -EINVAL;
	return of_property_read_u32_index(dev->of_node, prop, index, out);
}

int appledrm_subsys_of_read_prop(struct device *dev, const char *name,
				 u8 *out_buf, size_t max_len)
{
	struct property *prop;
	struct device_node *disp_np;
	size_t copy_len;

	if (!dev || !dev->of_node || !name || !out_buf)
		return -EINVAL;

	prop = of_find_property(dev->of_node, name, NULL);
	if (!prop) {
		disp_np = of_get_child_by_name(dev->of_node, "disp");
		if (disp_np) {
			prop = of_find_property(disp_np, name, NULL);
			of_node_put(disp_np);
		}
	}
	if (!prop || !prop->value)
		return -ENOENT;

	copy_len = min_t(size_t, prop->length, max_len);
	memcpy(out_buf, prop->value, copy_len);
	return (int)copy_len;
}

int appledrm_subsys_of_get_bw_scratch(struct device *dev, u64 *res_start_out, u64 *res_size_out,
				      u32 *disp_idx_out, u32 *offset_out)
{
	struct of_phandle_args args;
	struct resource res;
	int ret;

	if (!dev || !dev->of_node || !res_start_out || !res_size_out ||
	    !disp_idx_out || !offset_out)
		return -EINVAL;

	ret = of_parse_phandle_with_args(dev->of_node, "apple,bw-scratch",
					 "#apple,bw-scratch-cells", 0, &args);
	if (ret == 0 && args.args_count == 3) {
		ret = of_address_to_resource(args.np, args.args[0], &res);
		of_node_put(args.np);
		if (ret)
			return ret;
		*res_start_out = (u64)res.start;
		*res_size_out = (u64)resource_size(&res);
		*disp_idx_out = args.args[1];
		*offset_out = args.args[2];
		return 0;
	}
	if (ret == 0)
		of_node_put(args.np);

	return -ENOENT;
}

u64 appledrm_subsys_clk_get_rate(struct device *dev)
{
	struct clk *clk;
	unsigned long rate;

	if (!dev)
		return 24000000ULL;

	clk = devm_clk_get_optional(dev, NULL);
	if (IS_ERR_OR_NULL(clk))
		return 24000000ULL;

	rate = clk_get_rate(clk);
	return rate ? (u64)rate : 24000000ULL;
}

u64 appledrm_subsys_cntvct(void)
{
	return __arch_counter_get_cntvct();
}

u64 appledrm_subsys_ktime_get_ns(void)
{
	return ktime_get_ns();
}

void appledrm_subsys_msleep(u32 msecs)
{
	msleep(msecs);
}

struct phy *appledrm_subsys_phy_get(struct device *dev, const char *name)
{
	struct phy *phy = devm_phy_optional_get(dev, name);

	return IS_ERR(phy) ? NULL : phy;
}

int appledrm_subsys_phy_get_required(struct device *dev, const char *name, struct phy **out)
{
	struct phy *phy = devm_phy_get(dev, name);

	if (IS_ERR(phy))
		return PTR_ERR(phy);
	*out = phy;
	return 0;
}

int appledrm_subsys_phy_power(struct phy *phy, bool on)
{
	if (!phy)
		return 0;
	if (on) {
		int ret = phy_init(phy);

		if (ret)
			return ret;
		return phy_power_on(phy);
	}
	phy_power_off(phy);
	phy_exit(phy);
	return 0;
}

int appledrm_subsys_phy_set_mode(struct phy *phy, bool dp_mode, int submode)
{
	if (!phy)
		return 0;
	return phy_set_mode_ext(phy, dp_mode ? PHY_MODE_DP : PHY_MODE_INVALID, submode);
}

int appledrm_subsys_phy_dp_configure(struct phy *phy, u32 link_rate_mbps, u32 lanes,
				     bool set_rate, bool set_lanes)
{
	union phy_configure_opts opts = {};

	if (!phy)
		return 0;

	opts.dp.link_rate = link_rate_mbps;
	opts.dp.lanes = lanes;
	opts.dp.set_rate = set_rate;
	opts.dp.set_lanes = set_lanes;
	return phy_configure(phy, &opts);
}

int appledrm_subsys_phy_dp_caps(struct phy *phy, u32 *max_rate_mbps, u32 *max_lanes)
{
	union phy_configure_opts opts = {};
	int ret;

	if (!phy || !max_rate_mbps || !max_lanes)
		return -EINVAL;

	opts.dp.link_rate = 8100;
	opts.dp.set_rate = 1;
	ret = phy_validate(phy, PHY_MODE_DP, 0, &opts);
	if (ret < 0) {
		*max_rate_mbps = 8100;
		*max_lanes = 4;
		return 0;
	}
	*max_rate_mbps = opts.dp.link_rate ? opts.dp.link_rate : 8100;
	*max_lanes = opts.dp.lanes >= 2 ? opts.dp.lanes : 4;
	return 0;
}

struct mux_control *appledrm_subsys_mux_get(struct device *dev, const char *name)
{
	struct mux_control *mux = devm_mux_control_get(dev, name);

	return IS_ERR(mux) ? NULL : mux;
}

int appledrm_subsys_mux_get_required(struct device *dev, const char *name,
				     struct mux_control **out)
{
	struct mux_control *mux = devm_mux_control_get(dev, name);

	if (IS_ERR(mux))
		return PTR_ERR(mux);
	*out = mux;
	return 0;
}

int appledrm_subsys_mux_select(struct mux_control *mux, u32 state)
{
	if (!mux)
		return 0;
	return mux_control_select(mux, state);
}

void appledrm_subsys_mux_deselect(struct mux_control *mux)
{
	if (mux)
		mux_control_deselect(mux);
}

struct gpio_desc *appledrm_subsys_gpio_get(struct device *dev, const char *con_id, bool output,
					   bool init_high)
{
	enum gpiod_flags flags = output ? (init_high ? GPIOD_OUT_HIGH : GPIOD_OUT_LOW) : GPIOD_IN;
	struct gpio_desc *desc = devm_gpiod_get_optional(dev, con_id, flags);

	return IS_ERR(desc) ? NULL : desc;
}

int appledrm_subsys_gpio_get_val(struct gpio_desc *desc)
{
	if (!desc)
		return 0;
	return gpiod_get_value_cansleep(desc);
}

void appledrm_subsys_gpio_set_val(struct gpio_desc *desc, bool high)
{
	if (desc)
		gpiod_set_value_cansleep(desc, high ? 1 : 0);
}

struct appledrm_hpd_irq_ctx {
	struct gpio_desc *desc;
	appledrm_hpd_cb_t cb;
	void *ctx;
};

static irqreturn_t appledrm_hpd_irq_thread(int irq, void *data)
{
	struct appledrm_hpd_irq_ctx *h = data;
	bool connected;

	if (!h || !h->desc || !h->cb)
		return IRQ_HANDLED;

	connected = gpiod_get_value_cansleep(h->desc) > 0;
	if (connected) {
		msleep(500);
		connected = gpiod_get_value_cansleep(h->desc) > 0;
	}
	h->cb(h->ctx, connected);
	return IRQ_HANDLED;
}

int appledrm_subsys_gpio_request_irq(struct device *dev, struct gpio_desc *desc,
				     appledrm_hpd_cb_t cb, void *ctx)
{
	struct appledrm_hpd_irq_ctx *h;
	int irq;

	if (!dev || !desc || !cb)
		return -EINVAL;

	irq = gpiod_to_irq(desc);
	if (irq < 0)
		return irq;

	h = devm_kzalloc(dev, sizeof(*h), GFP_KERNEL);
	if (!h)
		return -ENOMEM;
	h->desc = desc;
	h->cb = cb;
	h->ctx = ctx;

	return devm_request_threaded_irq(dev, irq, NULL, appledrm_hpd_irq_thread,
					 IRQF_ONESHOT | IRQF_TRIGGER_RISING |
					 IRQF_TRIGGER_FALLING,
					 "appledrm-hpd", h);
}

struct appledrm_typec_ctx {
	appledrm_typec_cb_t cb;
	void *ctx;
	spinlock_t lock;
	struct work_struct work;
	bool hpd;
	bool irq;
	u32 dp_max_lanes;
	u32 seq;
};

static void appledrm_typec_work_fn(struct work_struct *work)
{
	struct appledrm_typec_ctx *tc =
		container_of(work, struct appledrm_typec_ctx, work);
	unsigned long flags;
	bool hpd, irq;
	u32 dp_max_lanes, seq;

	for (;;) {
		spin_lock_irqsave(&tc->lock, flags);
		hpd = tc->hpd;
		irq = tc->irq;
		tc->irq = false;
		dp_max_lanes = tc->dp_max_lanes;
		seq = tc->seq;
		spin_unlock_irqrestore(&tc->lock, flags);

		if (tc->cb)
			tc->cb(tc->ctx, hpd, irq, dp_max_lanes);

		spin_lock_irqsave(&tc->lock, flags);
		if (seq == tc->seq) {
			spin_unlock_irqrestore(&tc->lock, flags);
			break;
		}
		spin_unlock_irqrestore(&tc->lock, flags);
	}
}

static int appledrm_typec_mux_set(struct typec_mux_dev *mux, struct typec_mux_state *state)
{
	struct appledrm_typec_ctx *tc = typec_mux_get_drvdata(mux);
	const struct typec_displayport_data *dp = state->data;
	unsigned long flags;
	bool hpd = false;
	bool irq = false;
	u32 dp_max_lanes = 0;

	if (!tc || !tc->cb)
		return 0;

	if (state->alt && state->alt->svid == USB_TYPEC_DP_SID && dp &&
	    (state->mode == TYPEC_DP_STATE_C || state->mode == TYPEC_DP_STATE_D ||
	     state->mode == TYPEC_DP_STATE_E)) {
		hpd = !!(dp->status & DP_STATUS_HPD_STATE);
		irq = hpd && !!(dp->status & DP_STATUS_IRQ_HPD);
		dp_max_lanes = (state->mode == TYPEC_DP_STATE_D) ? 2 : 4;
	}

	spin_lock_irqsave(&tc->lock, flags);
	tc->hpd = hpd;
	tc->irq |= irq;
	tc->dp_max_lanes = dp_max_lanes;
	tc->seq++;
	spin_unlock_irqrestore(&tc->lock, flags);

	queue_work(system_dfl_wq, &tc->work);
	return 0;
}

struct typec_mux_dev *appledrm_subsys_typec_mux_register(struct device *dev,
							 appledrm_typec_cb_t cb,
							 void *ctx)
{
	struct typec_mux_desc desc = {};
	struct appledrm_typec_ctx *tc;
	struct typec_mux_dev *mux;

	if (!dev || !cb)
		return NULL;

	tc = devm_kzalloc(dev, sizeof(*tc), GFP_KERNEL);
	if (!tc)
		return NULL;
	tc->cb = cb;
	tc->ctx = ctx;
	spin_lock_init(&tc->lock);
	INIT_WORK(&tc->work, appledrm_typec_work_fn);

	desc.drvdata = tc;
	desc.fwnode = dev_fwnode(dev);
	desc.set = appledrm_typec_mux_set;

	mux = typec_mux_register(dev, &desc);
	return IS_ERR(mux) ? NULL : mux;
}

void appledrm_subsys_typec_mux_unregister(struct typec_mux_dev *mux)
{
	struct appledrm_typec_ctx *tc;

	if (!mux)
		return;
	tc = typec_mux_get_drvdata(mux);
	typec_mux_unregister(mux);
	if (tc)
		cancel_work_sync(&tc->work);
}

struct appledrm_bl_ctx {
	appledrm_bl_set_cb_t set_cb;
	appledrm_bl_get_cb_t get_cb;
	void *ctx;
};

static int appledrm_bl_update_status(struct backlight_device *bd)
{
	struct appledrm_bl_ctx *bl = bl_get_data(bd);
	u32 target = backlight_is_blank(bd) ? 0 : bd->props.brightness;

	if (!bl || !bl->set_cb)
		return 0;
	/* Strictly non-blocking: stages target nits for smooth async ramp. */
	return bl->set_cb(bl->ctx, target);
}

static int appledrm_bl_get_brightness(struct backlight_device *bd)
{
	struct appledrm_bl_ctx *bl = bl_get_data(bd);

	if (!bl || !bl->get_cb)
		return bd->props.brightness;
	return (int)bl->get_cb(bl->ctx);
}

static const struct backlight_ops appledrm_bl_ops = {
	.update_status = appledrm_bl_update_status,
	.get_brightness = appledrm_bl_get_brightness,
};

struct backlight_device *appledrm_subsys_backlight_register(struct device *dev,
							    const char *name,
							    u32 max_nits,
							    appledrm_bl_set_cb_t set_cb,
							    appledrm_bl_get_cb_t get_cb,
							    void *ctx)
{
	struct backlight_properties props = {};
	struct appledrm_bl_ctx *bl;
	struct backlight_device *bd;

	if (!dev || !name || !max_nits)
		return NULL;

	bl = devm_kzalloc(dev, sizeof(*bl), GFP_KERNEL);
	if (!bl)
		return NULL;
	bl->set_cb = set_cb;
	bl->get_cb = get_cb;
	bl->ctx = ctx;

	props.type = BACKLIGHT_RAW;
	props.max_brightness = max_nits;
	props.brightness = max_nits / 2;

	bd = backlight_device_register(name, dev, bl, &appledrm_bl_ops, &props);
	return IS_ERR(bd) ? NULL : bd;
}

void appledrm_subsys_backlight_unregister(struct backlight_device *bd)
{
	if (bd)
		backlight_device_unregister(bd);
}
