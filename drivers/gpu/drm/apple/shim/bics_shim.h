/* SPDX-License-Identifier: GPL-2.0-or-later */
#ifndef _APPLEDRM_BICS_SHIM_H
#define _APPLEDRM_BICS_SHIM_H

#include <linux/types.h>

typedef int (*appledrm_bics_copy_cb)(void *user_ctx, const u8 *src, size_t len);

struct appledrm_bics_ops {
	int (*cmd)(void *ctx, u32 cmd, u32 argc, const u64 *args, u32 *status_out);
	int (*upload_inline)(void *ctx, u32 block_id, u32 sub, u32 pcnt,
			     const u64 *params, const u8 *data, size_t len,
			     u32 *status_out);
	int (*upload_tbics)(void *ctx, u32 block_id, const u8 *data, size_t len,
			    u32 *status_out);
	int (*upload_chunk)(void *ctx, u32 block_id, u32 sub, u64 chunk_idx,
			    u64 scale_x, u64 scale_y, u32 total_nwords,
			    const u8 *chunk_data, size_t chunk_len,
			    u32 *status_out);
	int (*get_block)(void *ctx, u32 block_id, u32 sub, u32 pcnt,
			 const u64 *params, u32 req_len, u8 *out_buf,
			 size_t out_cap, size_t *out_len, u32 *status_out);
	int (*fetch_machine)(void *ctx, u32 block_id, u32 sub, u32 pcnt,
			     const u64 *params, u32 req_len, u8 *out_buf,
			     size_t out_cap, size_t *out_len, u32 *status_out);
	int (*query_dma_size)(void *ctx, u32 block_id, u64 *size_out);
	int (*dma_read)(void *ctx, u32 block_id, appledrm_bics_copy_cb copy_cb,
			void *user_ctx, u64 *len_out);
	int (*read_tbics)(void *ctx, u32 block_id, u8 *out_buf, size_t len,
			  u32 *status_out);
	int (*set_serial)(void *ctx, const u8 *serial, size_t len);
};

struct appledrm_bics_dev;

struct appledrm_bics_dev *appledrm_bics_register(void *ctx,
						 const struct appledrm_bics_ops *ops);
void appledrm_bics_unregister(struct appledrm_bics_dev *bdev);

#endif /* _APPLEDRM_BICS_SHIM_H */
