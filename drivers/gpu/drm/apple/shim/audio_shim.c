// SPDX-License-Identifier: GPL-2.0-or-later
/* Copyright (c) The Gravity Linux Contributors */

/*
 * Thin ALSA PCM + SIO DMA platform driver (`apple,dpaudio`) bridged to Rust
 * `AvServiceHandler` (`AV_ENDPOINT` 0x29) and Rust `0xd3` audio-element parser.
 */

#include <linux/bitops.h>
#include <linux/device.h>
#include <linux/dmaengine.h>
#include <linux/list.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/of_dma.h>
#include <linux/of_graph.h>
#include <linux/of_platform.h>
#include <linux/platform_device.h>
#include <linux/pm_runtime.h>
#include <linux/slab.h>
#include <linux/unaligned.h>
#include <linux/workqueue.h>
#include <sound/dmaengine_pcm.h>
#include <sound/initval.h>
#include <sound/jack.h>
#include <sound/pcm.h>
#include <sound/pcm_params.h>

#include "../hdmi-codec-chmap.h"
#include "audio_shim.h"

#define DCPAUD_ELEMENTS_MAXSIZE		(256 * 1024)
#define DCPAUD_PRODUCTATTRS_MAXSIZE	1024

struct appledrm_audio_caps {
	bool retain_48k_link;
};

struct appledrm_audio {
	struct list_head list;
	struct device *dev;
	const struct device_node *dcp_np;
	struct device_link *dma_link;
	struct dma_chan *chan;
	bool dma_buffer_configured;
	struct snd_card *card;
	struct snd_jack *jack;
	struct snd_pcm_substream *substream;

	struct mutex lock;
	struct work_struct plug_work;
	u64 pending_plug_seq;
	u64 handled_plug_seq;
	bool pending_plug;
	bool connected;
	bool power_held;
	bool link_started;
	bool retain_48k_link;
	unsigned int open_cookie;
	unsigned int connection_cookie;
	snd_pcm_format_t link_format;
	unsigned int link_channels;

	struct snd_pcm_chmap_elem selected_chmap;
	u8 selected_cookie[24];
	u8 *elements;
	size_t elements_size;
	u8 *productattrs;
};

static DEFINE_MUTEX(appledrm_audio_list_lock);
static LIST_HEAD(appledrm_audio_list);

extern const struct snd_pcm_hw_constraint_list snd_pcm_known_rates;

static const struct snd_pcm_hardware appledrm_pcm_hw = {
	.info = SNDRV_PCM_INFO_MMAP | SNDRV_PCM_INFO_MMAP_VALID |
		SNDRV_PCM_INFO_INTERLEAVED | SNDRV_PCM_INFO_BATCH,
	.formats = SNDRV_PCM_FMTBIT_S16_LE | SNDRV_PCM_FMTBIT_S20_LE |
		   SNDRV_PCM_FMTBIT_S24_LE | SNDRV_PCM_FMTBIT_S32_LE,
	.rates = SNDRV_PCM_RATE_CONTINUOUS,
	.rate_min = 0,
	.rate_max = UINT_MAX,
	.channels_min = 1,
	.channels_max = 16,
	.buffer_bytes_max = SIZE_MAX,
	.period_bytes_min = 4096,
	.period_bytes_max = SIZE_MAX,
	.periods_min = 2,
	.periods_max = UINT_MAX,
};

static u32 alsa_fmt_mask_to_rs(const struct snd_mask *f)
{
	u64 bits = f->bits[0] | ((u64)f->bits[1] << 32);
	u32 out = 0;

	if (bits & SNDRV_PCM_FMTBIT_S16_LE)
		out |= BIT(0);
	if (bits & SNDRV_PCM_FMTBIT_S20_LE)
		out |= BIT(1);
	if (bits & SNDRV_PCM_FMTBIT_S24_LE)
		out |= BIT(2);
	if (bits & SNDRV_PCM_FMTBIT_S32_LE)
		out |= BIT(3);
	return out;
}

static u64 rs_fmt_mask_to_alsa(u32 mask)
{
	u64 out = 0;

	if (mask & BIT(0))
		out |= SNDRV_PCM_FMTBIT_S16_LE;
	if (mask & BIT(1))
		out |= SNDRV_PCM_FMTBIT_S20_LE;
	if (mask & BIT(2))
		out |= SNDRV_PCM_FMTBIT_S24_LE;
	if (mask & BIT(3))
		out |= SNDRV_PCM_FMTBIT_S32_LE;
	return out;
}

static void fill_sieve(struct snd_pcm_hw_params *params,
		       struct appledrm_audio_format_mask *sieve)
{
	struct snd_interval *c = hw_param_interval(params, SNDRV_PCM_HW_PARAM_CHANNELS);
	struct snd_interval *r = hw_param_interval(params, SNDRV_PCM_HW_PARAM_RATE);
	struct snd_mask *f = hw_param_mask(params, SNDRV_PCM_HW_PARAM_FORMAT);
	unsigned int i;

	memset(sieve, 0, sizeof(*sieve));
	if (c->min <= 16)
		sieve->nchans = GENMASK(min_t(unsigned int, c->max, 16), c->min);
	sieve->formats = alsa_fmt_mask_to_rs(f);
	for (i = 0; i < snd_pcm_known_rates.count && i < 32; i++) {
		if (snd_interval_test(r, snd_pcm_known_rates.list[i]))
			sieve->rates |= BIT(i);
	}
}

static int dcpaud_read_remote_info(struct appledrm_audio *aud)
{
	int ret;

	ret = appledrm_rs_audio_get_elements(aud->dcp_np, aud->elements, DCPAUD_ELEMENTS_MAXSIZE);
	if (ret < 0)
		return ret;
	if (ret < (int)sizeof(u32) || get_unaligned_le32(aud->elements) != 0xd3)
		return -EINVAL;
	aud->elements_size = (size_t)ret;

	ret = appledrm_rs_audio_get_product_attrs(aud->dcp_np, aud->productattrs,
						  DCPAUD_PRODUCTATTRS_MAXSIZE);
	return ret < 0 ? ret : 0;
}

static int dcpaud_rule_channels(struct snd_pcm_hw_params *params, struct snd_pcm_hw_rule *rule)
{
	struct appledrm_audio *aud = rule->private;
	struct snd_interval *c = hw_param_interval(params, SNDRV_PCM_HW_PARAM_CHANNELS);
	struct appledrm_audio_format_mask sieve, hits = {};
	struct snd_interval range;
	int ret;

	fill_sieve(params, &sieve);
	ret = appledrm_rs_audio_consult_elements(aud->elements, aud->elements_size, &sieve, &hits);
	if (ret < 0)
		return ret;
	if (!hits.nchans)
		return -EINVAL;
	snd_interval_any(&range);
	range.min = __ffs(hits.nchans);
	range.max = __fls(hits.nchans);
	return snd_interval_refine(c, &range);
}

static int dcpaud_rule_format(struct snd_pcm_hw_params *params, struct snd_pcm_hw_rule *rule)
{
	struct appledrm_audio *aud = rule->private;
	struct snd_mask *f = hw_param_mask(params, SNDRV_PCM_HW_PARAM_FORMAT);
	struct appledrm_audio_format_mask sieve, hits = {};
	struct snd_mask mask = {};
	u64 alsa_mask;
	int ret;

	fill_sieve(params, &sieve);
	ret = appledrm_rs_audio_consult_elements(aud->elements, aud->elements_size, &sieve, &hits);
	if (ret < 0)
		return ret;
	alsa_mask = rs_fmt_mask_to_alsa(hits.formats);
	if (!alsa_mask)
		return -EINVAL;
	mask.bits[0] = (u32)alsa_mask;
	mask.bits[1] = (u32)(alsa_mask >> 32);
	return snd_mask_refine(f, &mask);
}

static int dcpaud_rule_rate(struct snd_pcm_hw_params *params, struct snd_pcm_hw_rule *rule)
{
	struct appledrm_audio *aud = rule->private;
	struct snd_interval *r = hw_param_interval(params, SNDRV_PCM_HW_PARAM_RATE);
	struct appledrm_audio_format_mask sieve, hits = {};
	int ret;

	fill_sieve(params, &sieve);
	ret = appledrm_rs_audio_consult_elements(aud->elements, aud->elements_size, &sieve, &hits);
	if (ret < 0)
		return ret;
	return snd_interval_rate_bits(r, hits.rates);
}

static int dcpaud_request_dma(struct appledrm_audio *aud)
{
	struct dma_chan *chan;

	if (aud->chan)
		return 0;

	chan = of_dma_request_slave_channel(aud->dev->of_node, "tx");
	if (!chan)
		return -ENXIO;
	if (IS_ERR(chan))
		return PTR_ERR(chan) == -EPROBE_DEFER ? -ENXIO : PTR_ERR(chan);

	aud->chan = chan;
	return 0;
}

static bool dcpaud_connection_up(struct appledrm_audio *aud)
{
	bool up;

	mutex_lock(&aud->lock);
	up = aud->connected && aud->open_cookie == aud->connection_cookie;
	mutex_unlock(&aud->lock);
	return up;
}

static int dcpaud_pcm_open(struct snd_pcm_substream *substream)
{
	struct appledrm_audio *aud = substream->pcm->private_data;
	struct snd_dmaengine_dai_dma_data dma_data = {
		.flags = SND_DMAENGINE_PCM_DAI_FLAG_PACK,
	};
	struct snd_pcm_hardware hw;
	int ret;

	mutex_lock(&aud->lock);
	ret = dcpaud_request_dma(aud);
	if (ret < 0) {
		mutex_unlock(&aud->lock);
		return ret;
	}
	if (!aud->dma_buffer_configured) {
		snd_pcm_set_managed_buffer(aud->substream, SNDRV_DMA_TYPE_DEV_IRAM,
					   aud->chan->device->dev, 1024 * 1024, SIZE_MAX);
		aud->dma_buffer_configured = true;
	}
	if (!aud->connected) {
		mutex_unlock(&aud->lock);
		return -ENXIO;
	}
	aud->open_cookie = aud->connection_cookie;
	mutex_unlock(&aud->lock);

	ret = dcpaud_read_remote_info(aud);
	if (ret < 0)
		return ret;

	snd_pcm_hw_rule_add(substream->runtime, 0, SNDRV_PCM_HW_PARAM_FORMAT,
			    dcpaud_rule_format, aud,
			    SNDRV_PCM_HW_PARAM_CHANNELS, SNDRV_PCM_HW_PARAM_RATE, -1);
	snd_pcm_hw_rule_add(substream->runtime, 0, SNDRV_PCM_HW_PARAM_CHANNELS,
			    dcpaud_rule_channels, aud,
			    SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_HW_PARAM_RATE, -1);
	snd_pcm_hw_rule_add(substream->runtime, 0, SNDRV_PCM_HW_PARAM_RATE,
			    dcpaud_rule_rate, aud,
			    SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_HW_PARAM_CHANNELS, -1);

	hw = appledrm_pcm_hw;
	hw.period_bytes_min = 256;
	hw.fifo_size = 16;
	ret = snd_dmaengine_pcm_refine_runtime_hwparams(substream, &dma_data, &hw, aud->chan);
	if (ret)
		return ret;
	substream->runtime->hw = hw;

	ret = snd_dmaengine_pcm_open(substream, aud->chan);
	if (ret)
		return ret;

	if (aud->retain_48k_link) {
		ret = snd_pcm_hw_constraint_single(substream->runtime,
						   SNDRV_PCM_HW_PARAM_RATE, 48000);
		if (ret < 0)
			goto err_close;
		if (aud->link_started) {
			ret = snd_pcm_hw_constraint_mask64(substream->runtime,
							   SNDRV_PCM_HW_PARAM_FORMAT,
							   BIT_ULL(aud->link_format));
			if (ret < 0)
				goto err_close;
			ret = snd_pcm_hw_constraint_single(substream->runtime,
							   SNDRV_PCM_HW_PARAM_CHANNELS,
							   aud->link_channels);
			if (ret < 0)
				goto err_close;
		}
		ret = snd_pcm_hw_constraint_step(substream->runtime, 0,
						 SNDRV_PCM_HW_PARAM_PERIOD_BYTES, SZ_4K);
		if (ret)
			goto err_close;
	}
	return 0;

err_close:
	snd_dmaengine_pcm_close(substream);
	return ret;
}

static int dcpaud_pcm_close(struct snd_pcm_substream *substream)
{
	struct appledrm_audio *aud = substream->pcm->private_data;

	aud->selected_chmap.channels = 0;
	return snd_dmaengine_pcm_close(substream);
}

static int dcpaud_pcm_hw_params(struct snd_pcm_substream *substream,
				struct snd_pcm_hw_params *params)
{
	struct appledrm_audio *aud = substream->pcm->private_data;
	struct appledrm_audio_format_mask sieve;
	struct appledrm_audio_chmap chmap = {};
	struct dma_slave_config slave_config = {};
	struct dma_chan *chan = snd_dmaengine_pcm_get_chan(substream);
	bool acquired_power = false;
	bool just_powered = false;
	unsigned int i;
	int ret;

	if (!dcpaud_connection_up(aud))
		return -ENXIO;

	if (aud->link_started &&
	    (params_format(params) != aud->link_format ||
	     params_channels(params) != aud->link_channels))
		return -EINVAL;

	fill_sieve(params, &sieve);
	ret = appledrm_rs_audio_select_cookie(aud->elements, aud->elements_size, &sieve,
					      &chmap, aud->selected_cookie);
	if (ret <= 0)
		return ret < 0 ? ret : -EINVAL;

	aud->selected_chmap.channels = min_t(unsigned int, chmap.channels,
					     ARRAY_SIZE(aud->selected_chmap.map));
	for (i = 0; i < aud->selected_chmap.channels; i++)
		aud->selected_chmap.map[i] = chmap.map[i];

	if (!aud->power_held) {
		ret = pm_runtime_get_if_active(aud->dev);
		if (ret < 0)
			return ret;
		if (!ret) {
			if (aud->retain_48k_link) {
				ret = appledrm_rs_audio_close(aud->dcp_np);
				if (ret < 0)
					return ret;
			}
			ret = pm_runtime_resume_and_get(aud->dev);
			if (ret < 0)
				return ret;
			just_powered = true;
		}
		acquired_power = true;
		aud->power_held = true;
	}

	ret = snd_hwparams_to_dma_slave_config(substream, params, &slave_config);
	if (ret < 0)
		goto err_rpm;

	slave_config.direction = DMA_MEM_TO_DEV;
	slave_config.dst_addr_width = DMA_SLAVE_BUSWIDTH_4_BYTES;
	ret = dmaengine_slave_config(chan, &slave_config);
	if (ret < 0)
		goto err_rpm;

	if (just_powered && aud->retain_48k_link) {
		ret = appledrm_rs_audio_open(aud->dcp_np);
		if (ret < 0)
			goto err_rpm;
	}
	return 0;

err_rpm:
	if (acquired_power) {
		pm_runtime_mark_last_busy(aud->dev);
		pm_runtime_put_autosuspend(aud->dev);
		aud->power_held = false;
	}
	return ret;
}

static int dcpaud_pcm_hw_free(struct snd_pcm_substream *substream)
{
	struct appledrm_audio *aud = substream->pcm->private_data;

	if (aud->retain_48k_link && aud->link_started)
		return 0;
	if (dcpaud_connection_up(aud))
		return appledrm_rs_audio_unprepare(aud->dcp_np);
	return 0;
}

static int dcpaud_pcm_prepare(struct snd_pcm_substream *substream)
{
	struct appledrm_audio *aud = substream->pcm->private_data;

	if (!dcpaud_connection_up(aud))
		return -ENXIO;
	if (aud->retain_48k_link)
		return 0;
	return appledrm_rs_audio_prepare(aud->dcp_np, aud->selected_cookie);
}

static int dcpaud_pcm_trigger(struct snd_pcm_substream *substream, int cmd)
{
	struct appledrm_audio *aud = substream->pcm->private_data;
	int ret;

	switch (cmd) {
	case SNDRV_PCM_TRIGGER_START:
		if (!dcpaud_connection_up(aud))
			return -ENXIO;
		if (aud->retain_48k_link) {
			ret = snd_dmaengine_pcm_trigger(substream, cmd);
			if (ret < 0)
				return ret;
			if (aud->link_started)
				return 0;
			ret = appledrm_rs_audio_prepare(aud->dcp_np, aud->selected_cookie);
			if (ret < 0)
				goto stop_dma;
			ret = appledrm_rs_audio_start_link(aud->dcp_np, aud->selected_cookie);
			if (ret < 0)
				goto stop_dma;
			aud->link_format = substream->runtime->format;
			aud->link_channels = substream->runtime->channels;
			aud->link_started = true;
			return 0;
		}
		ret = appledrm_rs_audio_start_link(aud->dcp_np, aud->selected_cookie);
		if (ret < 0)
			return ret;
		return snd_dmaengine_pcm_trigger(substream, cmd);

	case SNDRV_PCM_TRIGGER_RESUME:
		if (!dcpaud_connection_up(aud))
			return -ENXIO;
		ret = appledrm_rs_audio_start_link(aud->dcp_np, aud->selected_cookie);
		if (ret < 0)
			return ret;
		return snd_dmaengine_pcm_trigger(substream, cmd);

	case SNDRV_PCM_TRIGGER_STOP:
	case SNDRV_PCM_TRIGGER_SUSPEND:
		ret = snd_dmaengine_pcm_trigger(substream, cmd);
		if (ret < 0)
			return ret;
		if (aud->retain_48k_link && aud->link_started)
			return 0;
		return appledrm_rs_audio_stop_link(aud->dcp_np);

	default:
		return -EINVAL;
	}

stop_dma:
	snd_dmaengine_pcm_trigger(substream, SNDRV_PCM_TRIGGER_STOP);
	return ret;
}

static const struct snd_pcm_ops appledrm_pcm_ops = {
	.open = dcpaud_pcm_open,
	.close = dcpaud_pcm_close,
	.hw_params = dcpaud_pcm_hw_params,
	.hw_free = dcpaud_pcm_hw_free,
	.prepare = dcpaud_pcm_prepare,
	.trigger = dcpaud_pcm_trigger,
	.sync_stop = snd_dmaengine_pcm_sync_stop,
	.pointer = snd_dmaengine_pcm_pointer,
};

static int dcpaud_chmap_ctl_get(struct snd_kcontrol *kcontrol,
				struct snd_ctl_elem_value *ucontrol)
{
	struct snd_pcm_chmap *info = snd_kcontrol_chip(kcontrol);
	struct appledrm_audio *aud = info->private_data;
	unsigned int i;

	for (i = 0; i < info->max_channels; i++)
		ucontrol->value.integer.value[i] =
			(i < aud->selected_chmap.channels) ?
			aud->selected_chmap.map[i] : SNDRV_CHMAP_UNKNOWN;
	return 0;
}

static void appledrm_audio_plug_work_fn(struct work_struct *work)
{
	struct appledrm_audio *aud = container_of(work, struct appledrm_audio, plug_work);
	struct snd_pcm_substream *substream = aud->substream;

	for (;;) {
		bool connected, was_connected;
		u64 seq;

		mutex_lock(&aud->lock);
		if (!aud->card || aud->handled_plug_seq == aud->pending_plug_seq) {
			mutex_unlock(&aud->lock);
			return;
		}
		seq = aud->pending_plug_seq;
		connected = aud->pending_plug;
		was_connected = aud->connected;
		mutex_unlock(&aud->lock);

		/*
		 * If an unplug+replug was coalesced into a newer generation
		 * while connected, first tear down the previous session so
		 * open PCM streams see XRUN and jack state transitions cleanly.
		 */
		if (connected && was_connected) {
			snd_jack_report(aud->jack, 0);
			snd_pcm_stream_lock(substream);
			if (substream->runtime)
				snd_pcm_stop(substream, SNDRV_PCM_STATE_XRUN);
			snd_pcm_stream_unlock(substream);

			mutex_lock(&aud->lock);
			aud->connected = false;
			aud->link_started = false;
			mutex_unlock(&aud->lock);
		}

		if (connected) {
			int ret = appledrm_rs_audio_open(aud->dcp_np);

			if (ret < 0) {
				dev_warn(aud->dev, "appledrm audio open failed: %d\n", ret);
				mutex_lock(&aud->lock);
				aud->handled_plug_seq = seq;
				mutex_unlock(&aud->lock);
				continue;
			}
		}

		mutex_lock(&aud->lock);
		if (!aud->card) {
			mutex_unlock(&aud->lock);
			return;
		}
		aud->handled_plug_seq = seq;
		if (aud->connected == connected) {
			mutex_unlock(&aud->lock);
			continue;
		}
		aud->connected = connected;
		if (connected)
			aud->connection_cookie++;
		mutex_unlock(&aud->lock);

		snd_jack_report(aud->jack, connected ? SND_JACK_AVOUT : 0);

		if (!connected) {
			snd_pcm_stream_lock(substream);
			if (substream->runtime)
				snd_pcm_stop(substream, SNDRV_PCM_STATE_XRUN);
			snd_pcm_stream_unlock(substream);

			mutex_lock(&aud->lock);
			aud->link_started = false;
			mutex_unlock(&aud->lock);

			appledrm_rs_audio_close(aud->dcp_np);
		}
	}
}

void appledrm_audio_notify_plug(const void *dcp_of_node, bool connected)
{
	struct appledrm_audio *aud;

	if (!dcp_of_node)
		return;

	guard(mutex)(&appledrm_audio_list_lock);
	list_for_each_entry(aud, &appledrm_audio_list, list) {
		if (aud->dcp_np == dcp_of_node) {
			mutex_lock(&aud->lock);
			aud->pending_plug = connected;
			aud->pending_plug_seq++;
			mutex_unlock(&aud->lock);
			schedule_work(&aud->plug_work);
		}
	}
}

static void dcpaud_free_elements(void *data)
{
	kvfree(data);
}

static int appledrm_audio_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct appledrm_audio *aud;
	struct device_node *endpoint, *dcp_np = NULL;
	struct of_phandle_args dma_spec;
	struct platform_device *dma_pdev;
	struct snd_pcm *pcm;
	struct snd_pcm_chmap *chmap_info;
	int index, ret;

	aud = devm_kzalloc(dev, sizeof(*aud), GFP_KERNEL);
	if (!aud)
		return -ENOMEM;

	aud->elements = kvzalloc(DCPAUD_ELEMENTS_MAXSIZE, GFP_KERNEL);
	if (!aud->elements)
		return -ENOMEM;
	ret = devm_add_action_or_reset(dev, dcpaud_free_elements, aud->elements);
	if (ret)
		return ret;

	aud->productattrs = devm_kzalloc(dev, DCPAUD_PRODUCTATTRS_MAXSIZE, GFP_KERNEL);
	if (!aud->productattrs)
		return -ENOMEM;

	const struct appledrm_audio_caps *caps = device_get_match_data(dev);

	aud->dev = dev;
	aud->retain_48k_link = caps ? caps->retain_48k_link : false;
	mutex_init(&aud->lock);
	INIT_WORK(&aud->plug_work, appledrm_audio_plug_work_fn);
	platform_set_drvdata(pdev, aud);

	if (aud->retain_48k_link) {
		ret = dcpaud_request_dma(aud);
		if (ret == -ENXIO)
			ret = -EPROBE_DEFER;
		if (ret)
			return dev_err_probe(dev, ret, "waiting for SIO DMA provider\n");
	}

	endpoint = of_graph_get_endpoint_by_regs(dev->of_node, 0, 0);
	if (endpoint) {
		dcp_np = of_graph_get_remote_port_parent(endpoint);
		of_node_put(endpoint);
	}
	if (!dcp_np || !of_device_is_available(dcp_np)) {
		of_node_put(dcp_np);
		return -ENODEV;
	}
	aud->dcp_np = dcp_np;
	of_node_put(dcp_np);

	index = of_property_match_string(dev->of_node, "dma-names", "tx");
	if (index >= 0 &&
	    of_parse_phandle_with_args(dev->of_node, "dmas", "#dma-cells", index, &dma_spec) == 0 &&
	    dma_spec.np) {
		dma_pdev = of_find_device_by_node(dma_spec.np);
		of_node_put(dma_spec.np);
		if (dma_pdev) {
			aud->dma_link = device_link_add(dev, &dma_pdev->dev,
							DL_FLAG_PM_RUNTIME |
							DL_FLAG_RPM_ACTIVE |
							DL_FLAG_STATELESS);
			put_device(&dma_pdev->dev);
		}
	}

	pm_runtime_get_noresume(dev);
	pm_runtime_set_active(dev);
	ret = devm_pm_runtime_enable(dev);
	if (ret)
		return ret;

	ret = snd_card_new(dev, SNDRV_DEFAULT_IDX1, SNDRV_DEFAULT_STR1, THIS_MODULE, 0,
			   &aud->card);
	if (ret)
		goto err_rpm;

	strscpy(aud->card->driver, "apple_dcp", sizeof(aud->card->driver));
	strscpy(aud->card->longname, "Apple DisplayPort", sizeof(aud->card->longname));
	strscpy(aud->card->shortname, "Apple DisplayPort", sizeof(aud->card->shortname));

	ret = snd_pcm_new(aud->card, aud->card->shortname, 0, 1, 0, &pcm);
	if (ret)
		goto err_card;

	snd_pcm_set_ops(pcm, SNDRV_PCM_STREAM_PLAYBACK, &appledrm_pcm_ops);
	aud->substream = pcm->streams[SNDRV_PCM_STREAM_PLAYBACK].substream;
	pcm->nonatomic = true;
	pcm->private_data = aud;
	strscpy(pcm->name, aud->card->shortname, sizeof(pcm->name));

	ret = snd_pcm_add_chmap_ctls(pcm, SNDRV_PCM_STREAM_PLAYBACK, NULL,
				     appledrm_pcm_hw.channels_max, 0, &chmap_info);
	if (ret < 0)
		goto err_card;
	chmap_info->kctl->get = dcpaud_chmap_ctl_get;
	chmap_info->chmap = hdmi_codec_8ch_chmaps;
	chmap_info->private_data = aud;

	ret = snd_jack_new(aud->card, "HDMI/DP", SND_JACK_AVOUT, &aud->jack, true, false);
	if (ret)
		goto err_card;

	ret = snd_card_register(aud->card);
	if (ret)
		goto err_card;

	mutex_lock(&appledrm_audio_list_lock);
	list_add_tail(&aud->list, &appledrm_audio_list);
	mutex_unlock(&appledrm_audio_list_lock);

	pm_runtime_put(dev);
	return 0;

err_card:
	snd_card_free(aud->card);
	aud->card = NULL;
err_rpm:
	pm_runtime_put(dev);
	return ret;
}

static void appledrm_audio_remove(struct platform_device *pdev)
{
	struct appledrm_audio *aud = platform_get_drvdata(pdev);

	mutex_lock(&appledrm_audio_list_lock);
	list_del_init(&aud->list);
	mutex_unlock(&appledrm_audio_list_lock);

	cancel_work_sync(&aud->plug_work);
	if (aud->card) {
		snd_card_free(aud->card);
		aud->card = NULL;
	}

	if (aud->link_started) {
		appledrm_rs_audio_stop_link(aud->dcp_np);
		appledrm_rs_audio_unprepare(aud->dcp_np);
		aud->link_started = false;
	}
	if (aud->power_held) {
		pm_runtime_put_sync(aud->dev);
		aud->power_held = false;
	}
	if (aud->chan) {
		dma_release_channel(aud->chan);
		aud->chan = NULL;
	}
	if (aud->dma_link) {
		device_link_del(aud->dma_link);
		aud->dma_link = NULL;
	}
}

static const struct appledrm_audio_caps appledrm_audio_caps_default = {
	.retain_48k_link = false,
};

static const struct appledrm_audio_caps appledrm_audio_caps_t8132 = {
	.retain_48k_link = true,
};

static const struct of_device_id appledrm_audio_of_match[] = {
	{ .compatible = "apple,t8132-dpaudio", .data = &appledrm_audio_caps_t8132 },
	{ .compatible = "apple,dpaudio", .data = &appledrm_audio_caps_default },
	{}
};

static struct platform_driver appledrm_audio_driver = {
	.driver = {
		.name = "appledrm-dp-audio",
		.of_match_table = appledrm_audio_of_match,
	},
	.probe = appledrm_audio_probe,
	.remove = appledrm_audio_remove,
};

int appledrm_audio_register(void)
{
	return platform_driver_register(&appledrm_audio_driver);
}

void appledrm_audio_unregister(void)
{
	platform_driver_unregister(&appledrm_audio_driver);
}
