// SPDX-License-Identifier: GPL-2.0-or-later
/* Copyright (c) The Gravity Linux Contributors */

/*
 * Razor-thin C consumer wrappers for kernel subsystems without upstream Rust
 * bindings in 7.3.9 (DMA/PIODMA, PM domains, PMP report, PHY, Mux, GPIO,
 * Type-C mux, Backlight, and ARM64 CNTVCT/ktime). All policy & state live in
 * Rust.
 */

#include <linux/backlight.h>
#include <linux/bitops.h>
#include <linux/clk.h>
#include <linux/debugfs.h>
#include <linux/delay.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/gpio/consumer.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/iommu.h>
#include <linux/ktime.h>
#include <linux/mfd/syscon.h>
#include <linux/mutex.h>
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
#include <linux/regmap.h>
#include <linux/scatterlist.h>
#include <linux/seq_file.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/soc/apple/dart.h>
#include <linux/soc/apple/pmp-report.h>
#include <linux/uaccess.h>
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
			       void *cpu_ptr, u64 dva, size_t size, u64 *iova_out,
			       bool *mapped_out)
{
	struct iommu_domain *pio_dom;
	struct sg_table sgt;
	ssize_t mapped;
	int ret;

	if (!iova_out || !mapped_out || !size || !cpu_ptr)
		return -EINVAL;

	*mapped_out = false;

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
	*mapped_out = true;
	return 0;
}

void appledrm_subsys_piodma_unmap(struct device *piodma_dev, struct device *dcp_dev,
				  u64 iova, size_t size)
{
	struct iommu_domain *pio_dom;

	if (!piodma_dev || !size)
		return;

	pio_dom = iommu_get_domain_for_dev(piodma_dev);
	if (pio_dom && (!dcp_dev || pio_dom != iommu_get_domain_for_dev(dcp_dev)))
		iommu_unmap(pio_dom, iova, size);
}

/*
 * Shared display power-manager block. Offsets are relative to the block base
 * given in `apple,display-shared-pmgr`.
 */
#define APPLEDRM_SHARED_REQUEST	0x4000	/* active engine mask */
#define APPLEDRM_SHARED_COUNT	0x9c14	/* number of active engines */
#define APPLEDRM_SHARED_POWER	0xc020	/* per-engine power bits */
#define APPLEDRM_SHARED_ENABLE	0xc028	/* active engine mask | BASE */
#define APPLEDRM_SHARED_ENABLE_BASE	BIT(3)
#define APPLEDRM_SHARED_ENGINES	GENMASK(2, 0)

static DEFINE_MUTEX(appledrm_shared_pmgr_lock);
static struct regmap *appledrm_debug_shared_pmgr;
static u32 appledrm_debug_shared_base;

int appledrm_subsys_mapping_context_init(struct device *dev)
{
	int ret;

	if (!dev || pm_runtime_enabled(dev))
		return 0;

	/*
	 * Enable runtime PM in the suspended state before driver bind finishes
	 * so apple-dart's BUS_NOTIFY_BOUND_DRIVER notifier does not pin every
	 * display-subsystem DART (including retired external engines) active.
	 */
	ret = pm_runtime_set_suspended(dev);
	if (ret)
		return ret;
	return devm_pm_runtime_enable(dev);
}

struct appledrm_pmp_vote {
	struct platform_device *pdev;
};

static void appledrm_pmp_vote_release(void *data)
{
	struct appledrm_pmp_vote *v = data;

	pm_runtime_disable(&v->pdev->dev);
	pm_genpd_remove_device(&v->pdev->dev);
	platform_device_unregister(v->pdev);
}

static struct device *appledrm_attach_pmp_vote(struct device *dev,
					       struct device_node *pmp_np)
{
	struct platform_device *provider;
	struct of_phandle_args pd_args = {};
	struct appledrm_pmp_vote *v;
	int ret;

	if (!pmp_np || !of_device_is_available(pmp_np))
		return NULL;
	if (pmp_np->parent && !of_device_is_available(pmp_np->parent))
		return NULL;

	if (of_property_read_bool(pmp_np, "apple,always-on")) {
#if IS_REACHABLE(CONFIG_APPLE_PMP_REPORT)
		return devm_apple_pmp_report_idle_owner(dev, pmp_np);
#else
		return NULL;
#endif
	}

	provider = of_find_device_by_node(pmp_np);
	if (!provider)
		return ERR_PTR(-EPROBE_DEFER);
	if (!platform_get_drvdata(provider)) {
		put_device(&provider->dev);
		return ERR_PTR(-EPROBE_DEFER);
	}

	v = devm_kzalloc(dev, sizeof(*v), GFP_KERNEL);
	if (!v) {
		put_device(&provider->dev);
		return ERR_PTR(-ENOMEM);
	}

	v->pdev = platform_device_alloc("appledrm-pmp-vote", PLATFORM_DEVID_AUTO);
	if (!v->pdev) {
		put_device(&provider->dev);
		return ERR_PTR(-ENOMEM);
	}

	v->pdev->dev.parent = &provider->dev;
	put_device(&provider->dev);
	ret = platform_device_add(v->pdev);
	if (ret) {
		platform_device_put(v->pdev);
		return ERR_PTR(ret);
	}

	pd_args.np = pmp_np;
	pd_args.args_count = 0;
	ret = of_genpd_add_device(&pd_args, &v->pdev->dev);
	if (ret) {
		if (ret == -ENOENT)
			ret = -EPROBE_DEFER;
		platform_device_unregister(v->pdev);
		return ERR_PTR(ret);
	}

	pm_runtime_enable(&v->pdev->dev);
	ret = pm_runtime_resume_and_get(&v->pdev->dev);
	if (ret < 0) {
		pm_runtime_disable(&v->pdev->dev);
		pm_genpd_remove_device(&v->pdev->dev);
		platform_device_unregister(v->pdev);
		return ERR_PTR(ret);
	}

	ret = devm_add_action_or_reset(dev, appledrm_pmp_vote_release, v);
	if (ret)
		return ERR_PTR(ret);

	return &v->pdev->dev;
}

struct appledrm_engine_pm_cleanup {
	struct device *dev;
	struct device *piodma_dev;
	struct device *fe_dev;
	struct device *cpu_dev;
};

static void appledrm_engine_pm_release(void *data)
{
	struct appledrm_engine_pm_cleanup *c = data;

	if (c->piodma_dev && pm_runtime_enabled(c->piodma_dev))
		pm_runtime_disable(c->piodma_dev);
	if (c->dev && pm_runtime_enabled(c->dev))
		pm_runtime_disable(c->dev);
	if (c->cpu_dev)
		dev_pm_domain_detach(c->cpu_dev, false);
	if (c->fe_dev)
		dev_pm_domain_detach(c->fe_dev, false);
}

static int appledrm_parse_shared_pmgr(struct device *dev,
				      struct appledrm_pm_handles *out)
{
	struct of_phandle_args args = {};
	struct regmap *map;
	int max_register;
	int ret;

	if (!dev || !dev->of_node ||
	    !of_property_present(dev->of_node, "apple,display-shared-pmgr"))
		return 0;

	/* <&syscon block-offset engine-mask-bit engine-power-bit> */
	ret = of_parse_phandle_with_fixed_args(dev->of_node,
					       "apple,display-shared-pmgr",
					       3, 0, &args);
	if (ret)
		return ret;

	map = syscon_node_to_regmap(args.np);
	of_node_put(args.np);
	if (IS_ERR(map))
		return PTR_ERR(map);
	max_register = regmap_get_max_register(map);
	if (max_register < 0)
		return max_register;
	if ((args.args[0] & 3) || args.args[1] > 2 || args.args[2] > 31 ||
	    args.args[0] > max_register ||
	    APPLEDRM_SHARED_ENABLE > max_register - args.args[0])
		return -EINVAL;

	out->shared_pmgr = map;
	out->shared_base = args.args[0];
	out->shared_mask_bit = args.args[1];
	out->shared_pwr_bit = args.args[2];
	out->has_shared_pmgr = true;
	WRITE_ONCE(appledrm_debug_shared_base, args.args[0]);
	WRITE_ONCE(appledrm_debug_shared_pmgr, map);
	return 0;
}

int appledrm_subsys_pm_attach(struct device *dev, struct device *piodma_dev,
			      struct appledrm_pm_handles *out)
{
	struct appledrm_engine_pm_cleanup *cleanup;
	struct device_node *pmp_np;
	struct device *pd;
	int ret;

	if (!dev || !out)
		return -EINVAL;

	memset(out, 0, sizeof(*out));

	ret = appledrm_parse_shared_pmgr(dev, out);
	if (ret)
		return ret;

	if (dev->of_node &&
	    of_property_match_string(dev->of_node, "power-domain-names", "fe") >= 0) {
		pd = dev_pm_domain_attach_by_name(dev, "fe");
		if (IS_ERR(pd))
			return PTR_ERR(pd);
		if (pd) {
			ret = pm_runtime_resume_and_get(pd);
			if (ret < 0) {
				dev_pm_domain_detach(pd, false);
				return ret;
			}
			out->fe_dev = pd;
		}
	}

	if (dev->of_node &&
	    of_property_match_string(dev->of_node, "power-domain-names", "cpu") >= 0) {
		pd = dev_pm_domain_attach_by_name(dev, "cpu");
		if (IS_ERR(pd)) {
			ret = PTR_ERR(pd);
			goto err_fe;
		}
		if (pd) {
			ret = pm_runtime_resume_and_get(pd);
			if (ret < 0) {
				dev_pm_domain_detach(pd, false);
				goto err_fe;
			}
			out->cpu_dev = pd;
		}
	}

	pmp_np = of_parse_phandle(dev->of_node, "apple,pmp-report", 0);
	if (pmp_np) {
		struct device *pmp_dev = appledrm_attach_pmp_vote(dev, pmp_np);

		of_node_put(pmp_np);
		if (IS_ERR(pmp_dev)) {
			ret = PTR_ERR(pmp_dev);
			goto err_cpu;
		}
		out->pmp_dev = pmp_dev;
	}

	/*
	 * Enable runtime PM on both the engine device and its PIODMA child so
	 * apple-dart uses balanced RPM device links rather than permanently
	 * pinning dcp_dart / disp_dart active across engine retirement.
	 */
	if (!pm_runtime_enabled(dev)) {
		pm_runtime_get_noresume(dev);
		ret = pm_runtime_set_active(dev);
		if (ret < 0) {
			pm_runtime_put_noidle(dev);
			goto err_cpu;
		}
		pm_runtime_enable(dev);
	} else {
		ret = pm_runtime_resume_and_get(dev);
		if (ret < 0)
			goto err_cpu;
	}

	if (piodma_dev) {
		if (!pm_runtime_enabled(piodma_dev)) {
			pm_runtime_get_noresume(piodma_dev);
			ret = pm_runtime_set_active(piodma_dev);
			if (ret < 0) {
				pm_runtime_put_noidle(piodma_dev);
				pm_runtime_put_sync(dev);
				pm_runtime_disable(dev);
				goto err_cpu;
			}
			pm_runtime_enable(piodma_dev);
		} else {
			ret = pm_runtime_resume_and_get(piodma_dev);
			if (ret < 0) {
				pm_runtime_put_sync(dev);
				pm_runtime_disable(dev);
				goto err_cpu;
			}
		}
	}

	cleanup = devm_kzalloc(dev, sizeof(*cleanup), GFP_KERNEL);
	if (!cleanup) {
		ret = -ENOMEM;
		goto err_rpm;
	}
	cleanup->dev = dev;
	cleanup->piodma_dev = piodma_dev;
	cleanup->fe_dev = out->fe_dev;
	cleanup->cpu_dev = out->cpu_dev;
	ret = devm_add_action_or_reset(dev, appledrm_engine_pm_release, cleanup);
	if (ret)
		return ret;

	return 0;

err_rpm:
	if (piodma_dev) {
		pm_runtime_put_sync(piodma_dev);
		pm_runtime_disable(piodma_dev);
	}
	pm_runtime_put_sync(dev);
	pm_runtime_disable(dev);
err_cpu:
	if (out->cpu_dev) {
		pm_runtime_put_sync(out->cpu_dev);
		dev_pm_domain_detach(out->cpu_dev, false);
		out->cpu_dev = NULL;
	}
err_fe:
	if (out->fe_dev) {
		pm_runtime_put_sync(out->fe_dev);
		dev_pm_domain_detach(out->fe_dev, false);
		out->fe_dev = NULL;
	}
	return ret;
}

int appledrm_subsys_pm_power(struct device *pd_dev, bool on)
{
	if (!pd_dev)
		return 0;
	if (on)
		return pm_runtime_resume_and_get(pd_dev);
	return pm_runtime_put_sync_suspend(pd_dev);
}

int appledrm_subsys_pmp_set(struct device *pmp_dev, bool active)
{
	if (!pmp_dev)
		return 0;
	if (active)
		return pm_runtime_resume_and_get(pmp_dev);
	return pm_runtime_put_sync_suspend(pmp_dev);
}

int appledrm_subsys_dev_rpm_power(struct device *dev, bool on)
{
	if (!dev || !pm_runtime_enabled(dev))
		return 0;
	if (on)
		return pm_runtime_resume_and_get(dev);
	return pm_runtime_put_sync_suspend(dev);
}

/*
 * Update the shared display power-manager block for one engine. The four
 * words are written in the captured order: enable mask, request mask, engine
 * count, power bits. The power word shares its register with other owners
 * (the PMP report driver toggles a bit in it through the same syscon), so
 * only this engine's bit is changed there. Software state is committed only
 * after every write succeeded; a failed update is retried in full next time.
 */
int appledrm_subsys_shared_pmgr_set(const struct appledrm_pm_handles *pm, bool active)
{
	struct regmap *map;
	unsigned int req = 0;
	u32 base, mask;
	int ret;

	if (!pm || !pm->has_shared_pmgr || !pm->shared_pmgr)
		return 0;
	map = pm->shared_pmgr;
	base = pm->shared_base;

	guard(mutex)(&appledrm_shared_pmgr_lock);

	ret = regmap_read(map, base + APPLEDRM_SHARED_REQUEST, &req);
	if (ret)
		return ret;

	mask = req & APPLEDRM_SHARED_ENGINES;
	if (active)
		mask |= BIT(pm->shared_mask_bit);
	else
		mask &= ~BIT(pm->shared_mask_bit);

	ret = regmap_write(map, base + APPLEDRM_SHARED_ENABLE,
			   mask | APPLEDRM_SHARED_ENABLE_BASE);
	if (!ret)
		ret = regmap_write(map, base + APPLEDRM_SHARED_REQUEST, mask);
	if (!ret)
		ret = regmap_write(map, base + APPLEDRM_SHARED_COUNT, hweight32(mask));
	if (!ret)
		ret = regmap_update_bits(map, base + APPLEDRM_SHARED_POWER,
					 BIT(pm->shared_pwr_bit),
					 active ? BIT(pm->shared_pwr_bit) : 0);
	return ret;
}

int appledrm_subsys_dart_retained_streams(struct device *dcp_dev,
					  struct device *piodma_dev,
					  bool enable)
{
	int ret;

	if (dcp_dev) {
		ret = apple_dart_retained_streams(dcp_dev, enable);
		if (ret && ret != -ENODEV && ret != -EOPNOTSUPP)
			return ret;
	}
	if (piodma_dev) {
		ret = apple_dart_retained_streams(piodma_dev, enable);
		if (ret && ret != -ENODEV && ret != -EOPNOTSUPP)
			return ret;
	}
	return 0;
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

/* Coprocessor CPU control: one word, RUN is the only bit software sets. */
#define APPLEDRM_ASC_CPU_CONTROL	0x44
#define APPLEDRM_ASC_CPU_CONTROL_RUN	BIT(4)

bool appledrm_subsys_asc_cpu_is_running(void *base)
{
	void __iomem *asc = (void __iomem *)base;

	return asc && (readl(asc + APPLEDRM_ASC_CPU_CONTROL) & APPLEDRM_ASC_CPU_CONTROL_RUN);
}

/*
 * Whole-word writes as captured: RUN alone to start, zero written twice to
 * stop. The read-back confirms the CPU took the request before the caller
 * goes on to change its power votes.
 */
int appledrm_subsys_asc_cpu_run(void *base, bool run)
{
	void __iomem *asc = (void __iomem *)base;

	if (!asc)
		return -ENXIO;
	if (run) {
		writel(APPLEDRM_ASC_CPU_CONTROL_RUN, asc + APPLEDRM_ASC_CPU_CONTROL);
	} else {
		writel(0, asc + APPLEDRM_ASC_CPU_CONTROL);
		writel(0, asc + APPLEDRM_ASC_CPU_CONTROL);
	}
	if (appledrm_subsys_asc_cpu_is_running(base) != run)
		return -EIO;
	return 0;
}

static const struct of_device_id appledrm_count_engines[] = {
	{ .compatible = "apple,t8132-dcp" },
	{ .compatible = "apple,t8132-dcpext" },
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

int appledrm_subsys_of_parse_route(struct device *dev, int index,
				   const void **engine_np_out, u32 *mux_out)
{
	struct of_phandle_args args = {};
	int ret;

	if (!dev || !dev->of_node || !engine_np_out || !mux_out)
		return -EINVAL;

	ret = of_parse_phandle_with_fixed_args(dev->of_node,
					       "apple,display-routes",
					       1, index, &args);
	if (ret)
		return ret;

	*engine_np_out = args.np;
	*mux_out = args.args[0];
	of_node_put(args.np);
	return 0;
}

int appledrm_subsys_of_node_read_u32(const void *np_raw, const char *prop, u32 *out)
{
	const struct device_node *np = np_raw;

	if (!np || !prop || !out)
		return -EINVAL;
	return of_property_read_u32(np, prop, out);
}

int appledrm_subsys_of_alias_read_u32(const char *alias, const char *prop, u32 *out)
{
	struct device_node *np;
	int ret;

	if (!alias || !prop || !out)
		return -EINVAL;

	np = of_find_node_by_path(alias);
	if (!np)
		return -ENOENT;
	ret = of_property_read_u32(np, prop, out);
	of_node_put(np);
	return ret;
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
	struct delayed_work debounce_work;
};

static void appledrm_hpd_debounce_work_fn(struct work_struct *work)
{
	struct appledrm_hpd_irq_ctx *h =
		container_of(to_delayed_work(work), struct appledrm_hpd_irq_ctx, debounce_work);
	bool connected;

	if (!h->desc || !h->cb)
		return;

	connected = gpiod_get_value_cansleep(h->desc) > 0;
	h->cb(h->ctx, connected);
}

static void appledrm_hpd_irq_cleanup(void *data)
{
	struct appledrm_hpd_irq_ctx *h = data;

	cancel_delayed_work_sync(&h->debounce_work);
}

static irqreturn_t appledrm_hpd_irq_thread(int irq, void *data)
{
	struct appledrm_hpd_irq_ctx *h = data;
	bool connected;

	if (!h || !h->desc || !h->cb)
		return IRQ_HANDLED;

	connected = gpiod_get_value_cansleep(h->desc) > 0;
	mod_delayed_work(system_dfl_wq, &h->debounce_work,
			 connected ? msecs_to_jiffies(500) : 0);
	return IRQ_HANDLED;
}

int appledrm_subsys_gpio_request_irq(struct device *dev, struct gpio_desc *desc,
				     appledrm_hpd_cb_t cb, void *ctx,
				     u32 initial_delay_ms)
{
	struct appledrm_hpd_irq_ctx *h;
	int irq, ret;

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
	INIT_DELAYED_WORK(&h->debounce_work, appledrm_hpd_debounce_work_fn);

	ret = devm_add_action_or_reset(dev, appledrm_hpd_irq_cleanup, h);
	if (ret)
		return ret;

	ret = devm_request_threaded_irq(dev, irq, NULL, appledrm_hpd_irq_thread,
					IRQF_ONESHOT | IRQF_TRIGGER_RISING |
					IRQF_TRIGGER_FALLING,
					"appledrm-hpd", h);
	if (ret)
		return ret;

	if (initial_delay_ms > 0)
		mod_delayed_work(system_dfl_wq, &h->debounce_work,
				 msecs_to_jiffies(initial_delay_ms));
	return 0;
}

struct appledrm_typec_ctx {
	appledrm_typec_cb_t cb;
	void *ctx;
	spinlock_t lock;
	struct work_struct work;
	bool hpd;
	bool hpd_dropped;
	bool irq;
	u32 dp_max_lanes;
	u32 seq;
};

static void appledrm_typec_work_fn(struct work_struct *work)
{
	struct appledrm_typec_ctx *tc =
		container_of(work, struct appledrm_typec_ctx, work);
	unsigned long flags;
	bool hpd, hpd_dropped, irq;
	u32 dp_max_lanes, seq;

	for (;;) {
		spin_lock_irqsave(&tc->lock, flags);
		hpd = tc->hpd;
		hpd_dropped = tc->hpd_dropped;
		tc->hpd_dropped = false;
		irq = tc->irq;
		tc->irq = false;
		dp_max_lanes = tc->dp_max_lanes;
		seq = tc->seq;
		spin_unlock_irqrestore(&tc->lock, flags);

		if (tc->cb) {
			/*
			 * If HPD dropped and re-asserted before this worker
			 * ran, deliver the disconnect first so the coordinator
			 * tears down and re-trains instead of coalescing.
			 */
			if (hpd_dropped && hpd)
				tc->cb(tc->ctx, false, false, 0);
			tc->cb(tc->ctx, hpd, irq, dp_max_lanes);
		}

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

	if (state->alt && state->alt->svid == USB_TYPEC_DP_SID && dp) {
		switch (state->mode) {
		case TYPEC_DP_STATE_A:
		case TYPEC_DP_STATE_C:
		case TYPEC_DP_STATE_E:
			hpd = !!(dp->status & DP_STATUS_HPD_STATE);
			irq = hpd && !!(dp->status & DP_STATUS_IRQ_HPD);
			dp_max_lanes = 4;
			break;
		case TYPEC_DP_STATE_B:
		case TYPEC_DP_STATE_D:
		case TYPEC_DP_STATE_F:
			hpd = !!(dp->status & DP_STATUS_HPD_STATE);
			irq = hpd && !!(dp->status & DP_STATUS_IRQ_HPD);
			dp_max_lanes = 2;
			break;
		default:
			break;
		}
	}

	spin_lock_irqsave(&tc->lock, flags);
	if (!hpd)
		tc->hpd_dropped = true;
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
	appledrm_bl_flush_cb_t flush_cb;
	void *ctx;
	struct work_struct flush_work;
};

static void appledrm_bl_flush_work_fn(struct work_struct *work)
{
	struct appledrm_bl_ctx *bl =
		container_of(work, struct appledrm_bl_ctx, flush_work);

	if (bl->flush_cb)
		bl->flush_cb(bl->ctx);
}

static int appledrm_bl_update_status(struct backlight_device *bd)
{
	struct appledrm_bl_ctx *bl = bl_get_data(bd);
	u32 target = backlight_is_blank(bd) ? 0 : bd->props.brightness;
	int ret;

	if (!bl || !bl->set_cb)
		return 0;
	/* Strictly non-blocking: stages target nits and queues async flush. */
	ret = bl->set_cb(bl->ctx, target);
	if (!ret && bl->flush_cb)
		schedule_work(&bl->flush_work);
	return ret;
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
							    appledrm_bl_flush_cb_t flush_cb,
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
	bl->flush_cb = flush_cb;
	bl->ctx = ctx;
	INIT_WORK(&bl->flush_work, appledrm_bl_flush_work_fn);

	props.type = BACKLIGHT_RAW;
	props.scale = BACKLIGHT_SCALE_LINEAR;
	props.max_brightness = max_nits;
	props.brightness = max_nits / 2;

	bd = backlight_device_register(name, dev, bl, &appledrm_bl_ops, &props);
	return IS_ERR(bd) ? NULL : bd;
}

void appledrm_subsys_backlight_unregister(struct backlight_device *bd)
{
	struct appledrm_bl_ctx *bl;

	if (!bd)
		return;
	bl = bl_get_data(bd);
	backlight_device_unregister(bd);
	if (bl)
		cancel_work_sync(&bl->flush_work);
}

/* Rust diagnostic & lifecycle callbacks exported by `coordinator/mod.rs` */
extern size_t appledrm_rs_debug_status(char *buf, size_t max_len);
extern int appledrm_rs_debug_port_hpd(u32 port_id, bool hpd);
extern void appledrm_rs_retire_idle_engines(void);

static void appledrm_boot_retire_work_fn(struct work_struct *work)
{
	appledrm_rs_retire_idle_engines();
}

static DECLARE_DELAYED_WORK(appledrm_boot_retire_dwork, appledrm_boot_retire_work_fn);

void appledrm_subsys_schedule_boot_retire(void)
{
	mod_delayed_work(system_unbound_wq, &appledrm_boot_retire_dwork,
			 msecs_to_jiffies(1500));
}

static int appledrm_dbg_status_show(struct seq_file *m, void *unused)
{
	struct regmap *shared_map;
	char *buf;
	size_t n;

	buf = kzalloc(4096, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	n = appledrm_rs_debug_status(buf, 4095);
	seq_write(m, buf, min_t(size_t, n, 4095));
	kfree(buf);

	shared_map = READ_ONCE(appledrm_debug_shared_pmgr);
	if (shared_map) {
		unsigned int c028 = 0, r4000 = 0, r9c14 = 0, c020 = 0;
		u32 base = READ_ONCE(appledrm_debug_shared_base);

		regmap_read(shared_map, base + APPLEDRM_SHARED_ENABLE, &c028);
		regmap_read(shared_map, base + APPLEDRM_SHARED_REQUEST, &r4000);
		regmap_read(shared_map, base + APPLEDRM_SHARED_COUNT, &r9c14);
		regmap_read(shared_map, base + APPLEDRM_SHARED_POWER, &c020);
		seq_printf(m, "pmgr_disp_shared: c028=%#x 4000=%#x 9c14=%#x c020=%#x\n",
			   c028, r4000, r9c14, c020);
	}
	return 0;
}
DEFINE_SHOW_ATTRIBUTE(appledrm_dbg_status);

static ssize_t appledrm_dbg_port_hpd_write(struct file *file,
					   const char __user *ubuf,
					   size_t count, loff_t *ppos)
{
	char kbuf[32];
	unsigned int port_id = 0, hpd_val = 0;
	size_t n = min_t(size_t, count, sizeof(kbuf) - 1);
	int ret;

	if (copy_from_user(kbuf, ubuf, n))
		return -EFAULT;
	kbuf[n] = '\0';
	if (sscanf(kbuf, "%u %u", &port_id, &hpd_val) != 2)
		return -EINVAL;
	ret = appledrm_rs_debug_port_hpd(port_id, hpd_val != 0);
	return ret < 0 ? ret : (ssize_t)count;
}

static const struct file_operations appledrm_dbg_port_hpd_fops = {
	.owner = THIS_MODULE,
	.write = appledrm_dbg_port_hpd_write,
	.llseek = noop_llseek,
};

void *appledrm_subsys_debugfs_init(void)
{
	struct dentry *dir = debugfs_create_dir("appledrm", NULL);

	if (IS_ERR_OR_NULL(dir))
		return NULL;
	debugfs_create_file("status", 0444, dir, NULL, &appledrm_dbg_status_fops);
	debugfs_create_file("port_hpd", 0200, dir, NULL, &appledrm_dbg_port_hpd_fops);
	return dir;
}

void appledrm_subsys_debugfs_fini(void *dir)
{
	cancel_delayed_work_sync(&appledrm_boot_retire_dwork);
	if (dir)
		debugfs_remove_recursive(dir);
}
