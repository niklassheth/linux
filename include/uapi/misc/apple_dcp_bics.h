/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
#ifndef _UAPI_MISC_APPLE_DCP_BICS_H
#define _UAPI_MISC_APPLE_DCP_BICS_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define APPLE_DCP_BICS_IOC_MAGIC	'B'

/* A500: BICS control / task command (e.g. 0x1b session lock, 0x05 update_bic) */
struct apple_dcp_bics_cmd {
	__u32 cmd;
	__u32 argc;
	__u64 args[4];
	__u32 status;
	__u32 pad;
};

/* A491: Upload block modes */
#define APPLE_DCP_BICS_UPLOAD_INLINE	0
#define APPLE_DCP_BICS_UPLOAD_TBICS	1
#define APPLE_DCP_BICS_UPLOAD_CHUNKED	2

struct apple_dcp_bics_upload {
	__u32 block_id;
	__u32 mode;
	__u32 sub;
	__u32 pcnt;
	__u64 params[8];
	__u64 data_ptr;
	__u64 data_len;
	__u32 status;
	__u32 pad;
};

/* A492: Fetch modes */
#define APPLE_DCP_BICS_FETCH_SINGLE	0
#define APPLE_DCP_BICS_FETCH_MACHINE	1

struct apple_dcp_bics_fetch {
	__u32 block_id;
	__u32 mode;
	__u32 sub;
	__u32 pcnt;
	__u64 params[8];
	__u32 req_len;
	__u32 status;
	__u64 out_ptr;
	__u64 out_cap;
	__u64 out_len;
};

/* A498 + A497 + A495 + D453: Large-block async DMA read-back (e.g. blk 158) */
struct apple_dcp_bics_dma_read {
	__u32 block_id;
	__u32 status;
	__u64 out_ptr;		/* NULL to query exact byte size only */
	__u64 out_cap;
	__u64 out_len;
};

/* A494: Synchronous TBICS DMA read-back (dir=1, e.g. blks 136, 137) */
struct apple_dcp_bics_tbics_read {
	__u32 block_id;
	__u32 status;
	__u64 out_ptr;
	__u64 out_len;
};

/* Optional fallback coverglass serial for D400 when absent from DT */
struct apple_dcp_bics_serial {
	__u32 len;
	__u32 pad;
	__u8  serial[64];
};

#define APPLE_DCP_BICS_IOC_CMD \
	_IOWR(APPLE_DCP_BICS_IOC_MAGIC, 1, struct apple_dcp_bics_cmd)
#define APPLE_DCP_BICS_IOC_UPLOAD \
	_IOWR(APPLE_DCP_BICS_IOC_MAGIC, 2, struct apple_dcp_bics_upload)
#define APPLE_DCP_BICS_IOC_FETCH \
	_IOWR(APPLE_DCP_BICS_IOC_MAGIC, 3, struct apple_dcp_bics_fetch)
#define APPLE_DCP_BICS_IOC_DMA_READ \
	_IOWR(APPLE_DCP_BICS_IOC_MAGIC, 4, struct apple_dcp_bics_dma_read)
#define APPLE_DCP_BICS_IOC_TBICS_READ \
	_IOWR(APPLE_DCP_BICS_IOC_MAGIC, 5, struct apple_dcp_bics_tbics_read)
#define APPLE_DCP_BICS_IOC_SET_SERIAL \
	_IOW(APPLE_DCP_BICS_IOC_MAGIC, 6, struct apple_dcp_bics_serial)

#endif /* _UAPI_MISC_APPLE_DCP_BICS_H */
