/* SPDX-License-Identifier: GPL-2.0-only */
#ifndef _APPLEDRM_NEO_DISPLAY_H_
#define _APPLEDRM_NEO_DISPLAY_H_

#include <linux/types.h>

struct device;

/* Rust helper backed by kernel::soc::apple::second_host */
int appledrm_rs_second_host_encode_queue(bool is_rx, u64 dva, u64 vm_base,
					 u64 *word_out);

/* T8140 retained CPU-domain sideband power sequencer */
int appledrm_neo_pmgr_order_init(struct device *dcp_dev);
int appledrm_neo_pmgr_order_status(void);

/* T8140 protected second-host display transport */
int appledrm_neo_display_transport_init(struct device *dcp_dev);
int appledrm_neo_quiesce_unused_host(struct device *dcp_dev);
int appledrm_neo_resume_unused_host(struct device *dcp_dev);

#endif /* _APPLEDRM_NEO_DISPLAY_H_ */
