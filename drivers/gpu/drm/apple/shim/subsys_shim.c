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
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/gpio/consumer.h>
#include <linux/interrupt.h>
#include <linux/iommu.h>
#include <linux/irqflags.h>
#include <linux/ktime.h>
#include <linux/mfd/syscon.h>
#include <linux/mutex.h>
#include <linux/mux/apple-display-crossbar.h>
#include <linux/mux/consumer.h>
#include <linux/of.h>
#include <linux/of_address.h>
#include <linux/of_device.h>
#include <linux/of_graph.h>
#include <linux/of_platform.h>
#include <linux/phy/phy.h>
#include <linux/phy/phy-dp.h>
#include <linux/platform_device.h>
#include <linux/pm_domain.h>
#include <linux/pm_runtime.h>
#include <linux/regmap.h>
#include <linux/regulator/consumer.h>
#include <linux/scatterlist.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/soc/apple/dart.h>
#include <linux/soc/apple/pmp-report.h>
#include <linux/usb/typec_dp.h>
#include <linux/usb/typec_mux.h>
#include <linux/workqueue.h>
#include <asm/sysreg.h>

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

static void appledrm_piodma_destroy_action(void *data)
{
	struct device *piodma_dev = data;

	of_platform_device_destroy(piodma_dev, NULL);
}

static void appledrm_piodma_put_action(void *data)
{
	struct device *piodma_dev = data;

	put_device(piodma_dev);
}

struct device *appledrm_subsys_get_piodma_dev(struct device *dev)
{
	struct device_node *np;
	struct platform_device *pdev;
	bool created = false;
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
		created = true;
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

	ret = devm_add_action_or_reset(dev,
				       created ? appledrm_piodma_destroy_action
					       : appledrm_piodma_put_action,
				       &pdev->dev);
	if (ret)
		return NULL;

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
	if (mapped < 0)
		return (int)mapped;
	if ((size_t)mapped != size) {
		if (mapped > 0)
			iommu_unmap(pio_dom, (unsigned long)dva, mapped);
		return -EIO;
	}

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
#define APPLEDRM_SHARED_REQUEST		0x4000	/* active engine mask */
#define APPLEDRM_SHARED_COUNT		0x9c14	/* number of active engines */
#define APPLEDRM_SHARED_POWER		0xc020	/* per-engine power bits */
#define APPLEDRM_SHARED_CTRL		0xc024	/* shared lifecycle control (boot-once) */
#define APPLEDRM_SHARED_ENABLE		0xc028	/* active engine mask | BASE */
#define APPLEDRM_SHARED_CTRL_EN		GENMASK(1, 0)
#define APPLEDRM_SHARED_ENABLE_BASE	BIT(3)
#define APPLEDRM_SHARED_ENGINES		GENMASK(2, 0)

static DEFINE_MUTEX(appledrm_shared_pmgr_lock);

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

	guard(mutex)(&appledrm_shared_pmgr_lock);
	{
		unsigned int c024 = 0;

		ret = regmap_read(map, out->shared_base + APPLEDRM_SHARED_CTRL, &c024);
		if (ret)
			return ret;
		if ((c024 & APPLEDRM_SHARED_CTRL_EN) != APPLEDRM_SHARED_CTRL_EN) {
			unsigned int c028 = 0, r4000 = 0, r9c14 = 0, c020 = 0;

			regmap_read(map, out->shared_base + APPLEDRM_SHARED_ENABLE, &c028);
			regmap_read(map, out->shared_base + APPLEDRM_SHARED_REQUEST, &r4000);
			regmap_read(map, out->shared_base + APPLEDRM_SHARED_COUNT, &r9c14);
			regmap_read(map, out->shared_base + APPLEDRM_SHARED_POWER, &c020);
			dev_info(dev,
				 "shared PMGR init: c028=%#x 4000=%#x 9c14=%#x c020=%#x c024=%#x\n",
				 c028, r4000, r9c14, c020, c024);

			/*
			 * Program 0xc024 |= 0x3 only when hardware does not already
			 * have it set; runtime wake/retire only touch 0xc028..0xc020.
			 */
			ret = regmap_update_bits(map, out->shared_base + APPLEDRM_SHARED_CTRL,
						 APPLEDRM_SHARED_CTRL_EN,
						 APPLEDRM_SHARED_CTRL_EN);
			if (ret)
				return ret;
		}
	}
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
	unsigned int enable = 0, req = 0;
	u32 base, bit;
	int ret;

	if (!pm || !pm->has_shared_pmgr || !pm->shared_pmgr)
		return 0;
	map = pm->shared_pmgr;
	base = pm->shared_base;
	bit = BIT(pm->shared_mask_bit);

	guard(mutex)(&appledrm_shared_pmgr_lock);

	ret = regmap_read(map, base + APPLEDRM_SHARED_ENABLE, &enable);
	if (!ret)
		ret = regmap_read(map, base + APPLEDRM_SHARED_REQUEST, &req);
	if (ret)
		return ret;

	enable |= APPLEDRM_SHARED_ENABLE_BASE;
	if (active) {
		enable |= bit;
		req |= bit;
	} else {
		enable &= ~bit;
		req &= ~bit;
	}

	ret = regmap_write(map, base + APPLEDRM_SHARED_ENABLE, enable);
	if (!ret)
		ret = regmap_write(map, base + APPLEDRM_SHARED_REQUEST, req);
	if (!ret)
		ret = regmap_write(map, base + APPLEDRM_SHARED_COUNT,
				   hweight32(req & APPLEDRM_SHARED_ENGINES));
	if (!ret)
		ret = regmap_update_bits(map, base + APPLEDRM_SHARED_POWER,
					 BIT(pm->shared_pwr_bit),
					 active ? BIT(pm->shared_pwr_bit) : 0);
	return ret;
}

int appledrm_subsys_shared_pmgr_read(const struct appledrm_pm_handles *pm,
				     u32 *c028_out, u32 *r4000_out,
				     u32 *r9c14_out, u32 *c020_out,
				     u32 *c024_out)
{
	struct regmap *map;
	unsigned int c028 = 0, r4000 = 0, r9c14 = 0, c020 = 0, c024 = 0;
	u32 base;
	int ret;

	if (!pm || !pm->has_shared_pmgr || !pm->shared_pmgr)
		return -ENODEV;
	map = pm->shared_pmgr;
	base = pm->shared_base;

	guard(mutex)(&appledrm_shared_pmgr_lock);

	ret = regmap_read(map, base + APPLEDRM_SHARED_ENABLE, &c028);
	if (!ret)
		ret = regmap_read(map, base + APPLEDRM_SHARED_REQUEST, &r4000);
	if (!ret)
		ret = regmap_read(map, base + APPLEDRM_SHARED_COUNT, &r9c14);
	if (!ret)
		ret = regmap_read(map, base + APPLEDRM_SHARED_POWER, &c020);
	if (!ret)
		ret = regmap_read(map, base + APPLEDRM_SHARED_CTRL, &c024);
	if (ret)
		return ret;

	if (c028_out)
		*c028_out = c028;
	if (r4000_out)
		*r4000_out = r4000;
	if (r9c14_out)
		*r9c14_out = r9c14;
	if (c020_out)
		*c020_out = c020;
	if (c024_out)
		*c024_out = c024;
	return 0;
}

int appledrm_subsys_dart_retained_streams(struct device *dcp_dev,
					  struct device *piodma_dev,
					  bool enable)
{
#if IS_REACHABLE(CONFIG_APPLE_DART)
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
#endif
	return 0;
}

u32 appledrm_subsys_count_available_of(const struct of_device_id *matches)
{
	struct device_node *np;
	u32 count = 0;

	if (!matches)
		return 0;
	for_each_matching_node(np, matches) {
		if (of_device_is_available(np))
			count++;
	}
	return count;
}

struct device_node *appledrm_subsys_dev_of_node(struct device *dev)
{
	return dev ? dev->of_node : NULL;
}

/* Whether the panel linked to engine @dev's video-out port@0 is marked OLED. */
bool appledrm_subsys_of_engine_has_oled_panel(struct device *dev)
{
	struct device_node *ep, *remote;
	bool is_oled = false;

	if (!dev || !dev->of_node)
		return false;

	ep = of_graph_get_endpoint_by_regs(dev->of_node, 0, -1);
	if (!ep)
		return false;

	remote = of_graph_get_remote_port_parent(ep);
	of_node_put(ep);
	if (remote) {
		if (of_device_is_available(remote))
			is_oled = of_property_read_bool(remote, "apple,oled-panel");
		of_node_put(remote);
	}
	return is_oled;
}

static int appledrm_add_route(struct appledrm_of_port *p,
			      struct device_node *engine_np, u32 ufp_index)
{
	u32 i;

	for (i = 0; i < p->num_routes; i++) {
		if (p->routes[i].engine_np == engine_np)
			return 0;
	}
	if (p->num_routes >= APPLEDRM_MAX_OF_ROUTES)
		return -ENOSPC;
	p->routes[p->num_routes].engine_np = engine_np;
	p->routes[p->num_routes].ufp_index = ufp_index;
	p->num_routes++;
	return 0;
}

u32 appledrm_subsys_discover_ports(struct device_node *const *engine_nps,
				   u32 num_engines,
				   struct appledrm_of_port *out,
				   u32 max_ports)
{
	u32 count = 0;
	u32 ei;

	if (!engine_nps || !out || !max_ports)
		return 0;

	for (ei = 0; ei < num_engines; ei++) {
		struct device_node *eng_np = engine_nps[ei];
		struct device_node *ep = NULL;

		if (!eng_np || !of_device_is_available(eng_np))
			continue;

		for_each_endpoint_of_node(eng_np, ep) {
			struct of_endpoint ep_info = {};
			struct of_endpoint rem_ep_info = {};
			struct device_node *rem_ep, *rem_np;

			if (of_graph_parse_endpoint(ep, &ep_info) != 0)
				continue;
			/* port@0 is video out; port@1 is DP audio. */
			if (ep_info.port != 0)
				continue;

			rem_ep = of_graph_get_remote_endpoint(ep);
			if (!rem_ep)
				continue;
			of_graph_parse_endpoint(rem_ep, &rem_ep_info);
			of_node_put(rem_ep);

			rem_np = of_graph_get_remote_port_parent(ep);
			if (!rem_np || !of_device_is_available(rem_np)) {
				of_node_put(rem_np);
				continue;
			}

			if (of_property_present(rem_np, "#mux-control-cells")) {
				/* Crossbar path: engine -> xbar -> atcphy -> sink */
				struct device_node *xbar_out_ep, *phy_np, *phy_out_ep, *sink_np;
				u32 ufp_idx = rem_ep_info.id;
				u32 pi;
				bool found = false;

				for (pi = 0; pi < count; pi++) {
					if (out[pi].xbar_np == rem_np) {
						appledrm_add_route(&out[pi], eng_np, ufp_idx);
						found = true;
						break;
					}
				}
				if (found) {
					of_node_put(rem_np);
					continue;
				}
				if (count >= max_ports) {
					of_node_put(rem_np);
					continue;
				}

				xbar_out_ep = of_graph_get_endpoint_by_regs(rem_np, 1, -1);
				if (!xbar_out_ep) {
					of_node_put(rem_np);
					continue;
				}
				phy_np = of_graph_get_remote_port_parent(xbar_out_ep);
				of_node_put(xbar_out_ep);
				if (!phy_np || !of_device_is_available(phy_np)) {
					of_node_put(phy_np);
					of_node_put(rem_np);
					continue;
				}

				phy_out_ep = of_graph_get_endpoint_by_regs(phy_np, 0, -1);
				if (!phy_out_ep) {
					of_node_put(phy_np);
					of_node_put(rem_np);
					continue;
				}
				sink_np = of_graph_get_remote_port_parent(phy_out_ep);
				of_node_put(phy_out_ep);
				of_node_put(phy_np);
				if (!sink_np || !of_device_is_available(sink_np)) {
					of_node_put(sink_np);
					of_node_put(rem_np);
					continue;
				}

				u32 kind;
				if (of_device_is_compatible(sink_np, "usb-c-connector")) {
					kind = APPLEDRM_PORT_TYPEC_DP;
				} else if (of_device_is_compatible(sink_np, "hdmi-connector")) {
					kind = APPLEDRM_PORT_FIXED_HDMI;
				} else {
					of_node_put(sink_np);
					of_node_put(rem_np);
					continue;
				}

				struct appledrm_of_port *p = &out[count++];

				memset(p, 0, sizeof(*p));
				p->kind = kind;
				p->dptx_atc = (u8)ep_info.id;
				p->standalone_dptx_phy = false;
				p->phy_owner_np = rem_np;
				p->xbar_np = rem_np;
				p->sink_np = sink_np;
				appledrm_add_route(p, eng_np, ufp_idx);
				of_node_put(sink_np);
				of_node_put(rem_np);
			} else if (of_device_is_compatible(rem_np, "hdmi-connector")) {
				/* Direct engine -> dptxphy -> hdmi-connector */
				if (count < max_ports) {
					struct appledrm_of_port *p = &out[count++];

					memset(p, 0, sizeof(*p));
					p->kind = APPLEDRM_PORT_FIXED_HDMI;
					p->dptx_atc = ep_info.id ? (u8)ep_info.id : 4;
					p->standalone_dptx_phy = true;
					p->phy_owner_np = eng_np;
					p->xbar_np = NULL;
					p->sink_np = rem_np;
					appledrm_add_route(p, eng_np, 0);
				}
				of_node_put(rem_np);
			} else if (of_device_is_compatible(rem_np, "apple,panel") ||
				   of_node_name_eq(rem_np, "panel")) {
				/* Direct engine -> (dptxphy) -> internal panel */
				if (count < max_ports) {
					struct appledrm_of_port *p = &out[count++];

					memset(p, 0, sizeof(*p));
					p->kind = APPLEDRM_PORT_EDP_PANEL;
					p->dptx_atc = 4;
					p->standalone_dptx_phy = true;
					p->is_oled_hint =
						of_property_read_bool(rem_np, "apple,oled-panel");
					p->phy_owner_np = eng_np;
					p->xbar_np = NULL;
					p->sink_np = rem_np;
					appledrm_add_route(p, eng_np, 0);
				}
				of_node_put(rem_np);
			} else {
				of_node_put(rem_np);
			}
		}
	}

	return count;
}

int appledrm_subsys_of_read_u32(struct device_node *np, const char *prop, u32 *out)
{
	if (!np || !prop || !out)
		return -EINVAL;
	return of_property_read_u32(np, prop, out);
}

int appledrm_subsys_of_read_prop(struct device *dev, const char *name,
				 u8 *out_buf, size_t max_len)
{
	static const char *const child_names[] = {
		"apple,provider-properties",
		"disp",
		"panel",
	};
	struct property *prop;
	struct device_node *child;
	size_t copy_len;
	unsigned int i;

	if (!dev || !dev->of_node || !name || !out_buf)
		return -EINVAL;

	prop = of_find_property(dev->of_node, name, NULL);
	for (i = 0; !prop && i < ARRAY_SIZE(child_names); i++) {
		child = of_get_child_by_name(dev->of_node, child_names[i]);
		if (child) {
			prop = of_find_property(child, name, NULL);
			of_node_put(child);
		}
	}
	if (!prop && of_chosen)
		prop = of_find_property(of_chosen, name, NULL);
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

int appledrm_subsys_of_get_bw_doorbell(struct device *dev, u64 *res_start_out, u64 *res_size_out,
				       u32 *disp_idx_out)
{
	struct of_phandle_args args;
	struct resource res;
	int ret;

	if (!dev || !dev->of_node || !res_start_out || !res_size_out || !disp_idx_out)
		return -EINVAL;

	ret = of_parse_phandle_with_args(dev->of_node, "apple,bw-doorbell",
					 "#apple,bw-doorbell-cells", 0, &args);
	if (ret == 0 && args.args_count == 2) {
		ret = of_address_to_resource(args.np, args.args[0], &res);
		of_node_put(args.np);
		if (ret)
			return ret;
		*res_start_out = (u64)res.start;
		*res_size_out = (u64)resource_size(&res);
		*disp_idx_out = args.args[1];
		return 0;
	}
	if (ret == 0)
		of_node_put(args.np);

	return -ENOENT;
}

/*
 * DCP firmware uses Apple's 24 MHz timebase register (S3_4_C15_C10_6),
 * independent of CNTFRQ_EL0 / CNTVOFF_EL2 (CNTVCT_EL0 runs at 1 GHz on M4+).
 */
static inline u64 appledrm_read_fw_time(void)
{
	return read_sysreg_s(sys_reg(3, 4, 15, 10, 6));
}

u64 appledrm_subsys_cntvct(void)
{
	return appledrm_read_fw_time();
}

void appledrm_subsys_fw_clock_snapshot(u64 *ktime_ns_out, u64 *fw_ticks_out)
{
	unsigned long irqflags;
	u64 now_ns, ticks;

	local_irq_save(irqflags);
	now_ns = ktime_get_ns();
	ticks = appledrm_read_fw_time();
	local_irq_restore(irqflags);

	if (ktime_ns_out)
		*ktime_ns_out = now_ns;
	if (fw_ticks_out)
		*fw_ticks_out = ticks;
}

int appledrm_subsys_of_phy_get(struct device *dev, struct device_node *np,
			       const char *name, bool optional, struct phy **out)
{
	struct phy *phy;

	if (!dev || !np || !out)
		return -EINVAL;

	if (!of_property_present(np, "phys")) {
		*out = NULL;
		return optional ? 0 : -ENODEV;
	}

	int idx = 0;
	if (name) {
		idx = of_property_match_string(np, "phy-names", name);
		if (idx < 0) {
			if (!of_property_present(np, "phy-names")) {
				name = NULL;
				idx = 0;
			} else {
				*out = NULL;
				return optional ? 0 : -ENODEV;
			}
		}
	}

	struct of_phandle_args args;

	if (of_parse_phandle_with_args(np, "phys", "#phy-cells", idx, &args) == 0) {
		bool avail = of_device_is_available(args.np);

		of_node_put(args.np);
		if (!avail) {
			*out = NULL;
			return optional ? 0 : -ENODEV;
		}
	}

	phy = devm_of_phy_get(dev, np, name);
	if (IS_ERR(phy)) {
		int err = PTR_ERR(phy);

		if (optional && (err == -ENODEV || err == -ENOENT)) {
			*out = NULL;
			return 0;
		}
		return err;
	}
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

static void appledrm_mux_put_action(void *data)
{
	mux_control_put(data);
}

int appledrm_subsys_of_mux_get(struct device *dev, struct device_node *xbar_np,
			       struct mux_control **out)
{
	struct mux_control *mux;
	int ret;

	if (!dev || !xbar_np || !out)
		return -EINVAL;

	mux = apple_dpxbar_get_mux_control(xbar_np, 0);
	if (IS_ERR(mux))
		return PTR_ERR(mux);

	ret = devm_add_action_or_reset(dev, appledrm_mux_put_action, mux);
	if (ret)
		return ret;

	*out = mux;
	return 0;
}

int appledrm_subsys_mux_select(struct mux_control *mux, u32 state)
{
	if (!mux)
		return 0;
	return mux_control_try_select(mux, state);
}

void appledrm_subsys_mux_deselect(struct mux_control *mux)
{
	if (mux)
		mux_control_deselect(mux);
}

int appledrm_subsys_of_gpio_get_optional(struct device *dev, struct device_node *np,
					 const char *con_id, bool output,
					 bool init_high, struct gpio_desc **out)
{
	enum gpiod_flags flags = output ? (init_high ? GPIOD_OUT_HIGH : GPIOD_OUT_LOW) : GPIOD_IN;
	struct gpio_desc *desc;

	if (!dev || !np || !out)
		return -EINVAL;

	desc = devm_fwnode_gpiod_get_index(dev, of_fwnode_handle(np), con_id, 0,
					   flags, con_id);
	if (IS_ERR(desc)) {
		int err = PTR_ERR(desc);

		if (err == -ENOENT || err == -ENOSYS) {
			*out = NULL;
			return 0;
		}
		return err;
	}
	*out = desc;
	return 0;
}

static void appledrm_reg_disable_put_action(void *data)
{
	struct regulator *reg = data;

	regulator_disable(reg);
	regulator_put(reg);
}

int appledrm_subsys_of_regulator_enable_optional(struct device *dev, struct device_node *np,
						 const char *supply, bool *enabled_out)
{
	char prop_name[48];
	struct platform_device *pdev;
	struct regulator *reg;
	int ret;

	if (!dev || !np || !supply || !enabled_out)
		return -EINVAL;

	*enabled_out = false;
	snprintf(prop_name, sizeof(prop_name), "%s-supply", supply);
	if (!of_property_present(np, prop_name))
		return 0;

	pdev = of_find_device_by_node(np);
	if (!pdev)
		return -EPROBE_DEFER;

	reg = regulator_get_optional(&pdev->dev, supply);
	put_device(&pdev->dev);
	if (IS_ERR(reg)) {
		int err = PTR_ERR(reg);

		if (err == -ENODEV)
			return 0;
		return err;
	}

	ret = regulator_enable(reg);
	if (ret) {
		regulator_put(reg);
		return ret;
	}

	ret = devm_add_action_or_reset(dev, appledrm_reg_disable_put_action, reg);
	if (ret)
		return ret;

	*enabled_out = true;
	return 0;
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

struct typec_mux_dev *appledrm_subsys_of_typec_mux_register(struct device *dev,
							    struct device_node *fwnode_np,
							    appledrm_typec_cb_t cb,
							    void *ctx)
{
	struct typec_mux_desc desc = {};
	struct appledrm_typec_ctx *tc;
	struct typec_mux_dev *mux;

	if (!dev || !fwnode_np || !cb)
		return NULL;

	tc = devm_kzalloc(dev, sizeof(*tc), GFP_KERNEL);
	if (!tc)
		return NULL;
	tc->cb = cb;
	tc->ctx = ctx;
	spin_lock_init(&tc->lock);
	INIT_WORK(&tc->work, appledrm_typec_work_fn);

	desc.drvdata = tc;
	desc.fwnode = of_fwnode_handle(fwnode_np);
	desc.name = of_node_full_name(fwnode_np);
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

/*
 * Wait one frame (~16 ms) before issuing a fallback atomic commit for a
 * backlight sysfs write. When a compositor is actively flipping (e.g. OSD or
 * fade), its own atomic_flush delivers the staged brightness with zero
 * modeset-lock contention and the delayed work bails out immediately.
 */
#define APPLEDRM_BL_FLUSH_DELAY_MS 16

struct appledrm_bl_ctx {
	appledrm_bl_set_cb_t set_cb;
	appledrm_bl_get_cb_t get_cb;
	appledrm_bl_flush_cb_t flush_cb;
	void *ctx;
	struct delayed_work flush_work;
};

static void appledrm_bl_flush_work_fn(struct work_struct *work)
{
	struct appledrm_bl_ctx *bl =
		container_of(to_delayed_work(work), struct appledrm_bl_ctx,
			     flush_work);

	if (bl->flush_cb && bl->flush_cb(bl->ctx) == -EBUSY)
		schedule_delayed_work(&bl->flush_work,
				      msecs_to_jiffies(APPLEDRM_BL_FLUSH_DELAY_MS));
}

static int appledrm_bl_update_status(struct backlight_device *bd)
{
	struct appledrm_bl_ctx *bl = bl_get_data(bd);
	int ret;

	if (!bl || !bl->set_cb)
		return 0;
	/*
	 * Panel blanking/power is owned by DRM CRTC atomic_disable/enable;
	 * do not clobber the saved brightness to 0 when the backlight device
	 * is blanked.
	 */
	if (backlight_is_blank(bd))
		return 0;
	/* Strictly non-blocking: stages target level and queues delayed fallback flush. */
	ret = bl->set_cb(bl->ctx, bd->props.brightness);
	if (!ret && bl->flush_cb)
		schedule_delayed_work(&bl->flush_work,
				      msecs_to_jiffies(APPLEDRM_BL_FLUSH_DELAY_MS));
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
							    u32 max_brightness,
							    u32 initial_brightness,
							    appledrm_bl_set_cb_t set_cb,
							    appledrm_bl_get_cb_t get_cb,
							    appledrm_bl_flush_cb_t flush_cb,
							    void *ctx)
{
	struct backlight_properties props = {};
	struct appledrm_bl_ctx *bl;
	struct backlight_device *bd;

	if (!dev || !name || !max_brightness)
		return NULL;

	bl = devm_kzalloc(dev, sizeof(*bl), GFP_KERNEL);
	if (!bl)
		return NULL;
	bl->set_cb = set_cb;
	bl->get_cb = get_cb;
	bl->flush_cb = flush_cb;
	bl->ctx = ctx;
	INIT_DELAYED_WORK(&bl->flush_work, appledrm_bl_flush_work_fn);

	props.type = BACKLIGHT_RAW;
	props.scale = BACKLIGHT_SCALE_LINEAR;
	props.max_brightness = max_brightness;
	props.brightness = min(initial_brightness, max_brightness);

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
		cancel_delayed_work_sync(&bl->flush_work);
}
