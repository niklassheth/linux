/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Copyright (c) The Gravity Linux Contributors */

#ifndef _APPLEDRM_AUDIO_SHIM_H_
#define _APPLEDRM_AUDIO_SHIM_H_

#include <linux/types.h>

struct appledrm_audio_format_mask {
	u32 formats;
	u32 rates;
	u32 nchans;
};

struct appledrm_audio_chmap {
	u8 channels;
	u8 map[16];
};

/* Rust callbacks invoked by audio_shim.c */
extern int appledrm_rs_audio_open(const void *dcp_of_node);
extern int appledrm_rs_audio_close(const void *dcp_of_node);
extern int appledrm_rs_audio_prepare(const void *dcp_of_node, const u8 *cookie24);
extern int appledrm_rs_audio_start_link(const void *dcp_of_node, const u8 *cookie24);
extern int appledrm_rs_audio_stop_link(const void *dcp_of_node);
extern int appledrm_rs_audio_unprepare(const void *dcp_of_node);
extern int appledrm_rs_audio_get_elements(const void *dcp_of_node, u8 *out_buf, size_t max_len);
extern int appledrm_rs_audio_get_product_attrs(const void *dcp_of_node, u8 *out_buf,
					       size_t max_len);
extern int appledrm_rs_audio_consult_elements(const u8 *blob, size_t len,
					      const struct appledrm_audio_format_mask *sieve,
					      struct appledrm_audio_format_mask *hits);
extern int appledrm_rs_audio_select_cookie(const u8 *blob, size_t len,
					   const struct appledrm_audio_format_mask *sieve,
					   struct appledrm_audio_chmap *chmap_out,
					   u8 *cookie24_out);

/* C entrypoints called from Rust */
int appledrm_audio_register(void);
void appledrm_audio_unregister(void);
void appledrm_audio_notify_plug(const void *dcp_of_node, bool connected);

#endif /* _APPLEDRM_AUDIO_SHIM_H_ */
