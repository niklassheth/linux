/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
#ifndef _LINUX_MUX_APPLE_DISPLAY_CROSSBAR_H_
#define _LINUX_MUX_APPLE_DISPLAY_CROSSBAR_H_

struct device_node;
struct mux_control;

struct mux_control *apple_dpxbar_get_mux_control(struct device_node *np,
						 unsigned int idx);

#endif /* _LINUX_MUX_APPLE_DISPLAY_CROSSBAR_H_ */
