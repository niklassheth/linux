/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Copyright (c) The Gravity Linux Contributors */

#undef TRACE_SYSTEM
#define TRACE_SYSTEM appledrm

#if !defined(_APPLEDRM_TRACE_H) || defined(TRACE_HEADER_MULTI_READ)
#define _APPLEDRM_TRACE_H

#include <linux/tracepoint.h>

TRACE_EVENT(appledrm_swap_submit,
	TP_PROTO(u32 crtc, u32 swap_id, u64 start_ticks, u64 submit_ticks, u64 ack_ticks),
	TP_ARGS(crtc, swap_id, start_ticks, submit_ticks, ack_ticks),
	TP_STRUCT__entry(
		__field(u32, crtc)
		__field(u32, swap_id)
		__field(u64, start_ticks)
		__field(u64, submit_ticks)
		__field(u64, ack_ticks)
	),
	TP_fast_assign(
		__entry->crtc = crtc;
		__entry->swap_id = swap_id;
		__entry->start_ticks = start_ticks;
		__entry->submit_ticks = submit_ticks;
		__entry->ack_ticks = ack_ticks;
	),
	TP_printk("crtc=%u id=%u start=%llu submit=%llu ack=%llu",
		  __entry->crtc, __entry->swap_id,
		  __entry->start_ticks, __entry->submit_ticks, __entry->ack_ticks)
);

TRACE_EVENT(appledrm_swap_timing,
	TP_PROTO(u32 crtc, u32 swap_id, u64 counter, u64 clock0, u64 clock2,
		 u64 fw_lead_nclks, u64 fw_period_nclks),
	TP_ARGS(crtc, swap_id, counter, clock0, clock2, fw_lead_nclks, fw_period_nclks),
	TP_STRUCT__entry(
		__field(u32, crtc)
		__field(u32, swap_id)
		__field(u64, counter)
		__field(u64, clock0)
		__field(u64, clock2)
		__field(u64, fw_lead_nclks)
		__field(u64, fw_period_nclks)
	),
	TP_fast_assign(
		__entry->crtc = crtc;
		__entry->swap_id = swap_id;
		__entry->counter = counter;
		__entry->clock0 = clock0;
		__entry->clock2 = clock2;
		__entry->fw_lead_nclks = fw_lead_nclks;
		__entry->fw_period_nclks = fw_period_nclks;
	),
	TP_printk("crtc=%u id=%u counter=%llu clock0=%llu clock2=%llu lead=%llu period=%llu",
		  __entry->crtc, __entry->swap_id,
		  __entry->counter, __entry->clock0, __entry->clock2,
		  __entry->fw_lead_nclks, __entry->fw_period_nclks)
);

#endif /* _APPLEDRM_TRACE_H */

#undef TRACE_INCLUDE_PATH
#define TRACE_INCLUDE_PATH .
#undef TRACE_INCLUDE_FILE
#define TRACE_INCLUDE_FILE trace
#include <trace/define_trace.h>
