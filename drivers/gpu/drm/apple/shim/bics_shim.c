// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * Thin miscdevice shim exposing /dev/apple-dcp-bics for OLED BICS engines.
 * Only registered when ChipConfig::has_bics is true.
 */

#include <linux/fs.h>
#include <linux/kref.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/mutex.h>
#include <linux/rwsem.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <uapi/misc/apple_dcp_bics.h>

#include "bics_shim.h"

#define BICS_MAX_TBICS_BYTES	(64 * 1024)
#define BICS_MAX_CHUNKED_BYTES	(96ULL * 1024 * 1024)
#define BICS_MAX_MACHINE_BYTES	(16 * 1024 * 1024)
#define BICS_CHUNK_DATA_BYTES	4000

struct appledrm_bics_dev {
	struct miscdevice misc;
	struct kref ref;
	struct rw_semaphore rwsem;
	struct mutex ioctl_lock;
	void *ctx;
	struct appledrm_bics_ops ops;
};

static void appledrm_bics_release(struct kref *ref)
{
	struct appledrm_bics_dev *bdev =
		container_of(ref, struct appledrm_bics_dev, ref);

	kfree(bdev);
}

struct bics_dma_copy_ctx {
	void __user *user_dst;
	u64 user_cap;
};

static int bics_dma_copy_to_user(void *user_ctx, const u8 *src, size_t len)
{
	struct bics_dma_copy_ctx *c = user_ctx;

	if (len > c->user_cap)
		return -ENOSPC;
	if (copy_to_user(c->user_dst, src, len))
		return -EFAULT;
	return 0;
}

static long bics_ioctl_cmd(struct appledrm_bics_dev *bdev, void __user *argp)
{
	struct apple_dcp_bics_cmd req;
	int ret;

	if (copy_from_user(&req, argp, sizeof(req)))
		return -EFAULT;
	if (req.argc > 4)
		return -EINVAL;

	ret = bdev->ops.cmd(bdev->ctx, req.cmd, req.argc, req.args, &req.status);
	if (ret)
		return ret;
	if (copy_to_user(argp, &req, sizeof(req)))
		return -EFAULT;
	return 0;
}

static long bics_ioctl_upload(struct appledrm_bics_dev *bdev, void __user *argp)
{
	struct apple_dcp_bics_upload req;
	void __user *udata;
	u8 *kbuf;
	int ret;

	if (copy_from_user(&req, argp, sizeof(req)))
		return -EFAULT;
	if (req.pcnt > 8)
		return -EINVAL;

	udata = u64_to_user_ptr(req.data_ptr);
	req.status = 0;

	switch (req.mode) {
	case APPLE_DCP_BICS_UPLOAD_INLINE:
		if (req.data_len > 0x1000)
			return -EINVAL;
		kbuf = NULL;
		if (req.data_len > 0) {
			kbuf = kmalloc(req.data_len, GFP_KERNEL);
			if (!kbuf)
				return -ENOMEM;
			if (copy_from_user(kbuf, udata, req.data_len)) {
				kfree(kbuf);
				return -EFAULT;
			}
		}
		ret = bdev->ops.upload_inline(bdev->ctx, req.block_id, req.sub,
					      req.pcnt, req.params, kbuf,
					      req.data_len, &req.status);
		kfree(kbuf);
		break;

	case APPLE_DCP_BICS_UPLOAD_TBICS:
		if (req.data_len == 0 || req.data_len > BICS_MAX_TBICS_BYTES)
			return -EINVAL;
		kbuf = kvmalloc(req.data_len, GFP_KERNEL);
		if (!kbuf)
			return -ENOMEM;
		if (copy_from_user(kbuf, udata, req.data_len)) {
			kvfree(kbuf);
			return -EFAULT;
		}
		ret = bdev->ops.upload_tbics(bdev->ctx, req.block_id, kbuf,
					     req.data_len, &req.status);
		kvfree(kbuf);
		break;

	case APPLE_DCP_BICS_UPLOAD_CHUNKED: {
		u64 offset = 0;
		u64 chunk_idx = 0;
		u64 scale_x = req.pcnt >= 2 ? req.params[1] : 1;
		u64 scale_y = req.pcnt >= 3 ? req.params[2] : 1;
		u32 total_nwords;

		if (req.data_len == 0 || (req.data_len & 3) != 0 ||
		    req.data_len > BICS_MAX_CHUNKED_BYTES)
			return -EINVAL;
		total_nwords = (u32)(req.data_len / 4);

		kbuf = kmalloc(BICS_CHUNK_DATA_BYTES, GFP_KERNEL);
		if (!kbuf)
			return -ENOMEM;

		ret = 0;
		while (offset < req.data_len) {
			size_t take = min_t(u64, BICS_CHUNK_DATA_BYTES,
					    req.data_len - offset);

			if (fatal_signal_pending(current)) {
				ret = -EINTR;
				break;
			}
			if (copy_from_user(kbuf, udata + offset, take)) {
				ret = -EFAULT;
				break;
			}
			ret = bdev->ops.upload_chunk(bdev->ctx, req.block_id,
						     req.sub, chunk_idx,
						     scale_x, scale_y,
						     total_nwords, kbuf, take,
						     &req.status);
			if (ret || req.status != 0)
				break;
			offset += take;
			chunk_idx++;
		}
		kfree(kbuf);
		break;
	}

	default:
		return -EINVAL;
	}

	if (ret)
		return ret;
	if (copy_to_user(argp, &req, sizeof(req)))
		return -EFAULT;
	return 0;
}

static long bics_ioctl_fetch(struct appledrm_bics_dev *bdev, void __user *argp)
{
	struct apple_dcp_bics_fetch req;
	void __user *uout;
	u8 *kbuf;
	size_t out_len = 0;
	int ret;

	if (copy_from_user(&req, argp, sizeof(req)))
		return -EFAULT;
	if (req.pcnt > 8)
		return -EINVAL;

	uout = u64_to_user_ptr(req.out_ptr);
	req.status = 0;
	req.out_len = 0;

	switch (req.mode) {
	case APPLE_DCP_BICS_FETCH_SINGLE:
		if (req.req_len == 0 || req.req_len > 0x1000)
			return -EINVAL;
		if (req.out_cap < req.req_len)
			return -ENOSPC;
		kbuf = kmalloc(req.req_len, GFP_KERNEL);
		if (!kbuf)
			return -ENOMEM;
		ret = bdev->ops.get_block(bdev->ctx, req.block_id, req.sub,
					  req.pcnt, req.params, req.req_len,
					  kbuf, req.req_len, &out_len,
					  &req.status);
		if (!ret && out_len > 0 && copy_to_user(uout, kbuf, out_len))
			ret = -EFAULT;
		kfree(kbuf);
		break;

	case APPLE_DCP_BICS_FETCH_MACHINE:
		if (req.out_cap == 0 || req.out_cap > BICS_MAX_MACHINE_BYTES)
			return -EINVAL;
		kbuf = kvmalloc(req.out_cap, GFP_KERNEL);
		if (!kbuf)
			return -ENOMEM;
		ret = bdev->ops.fetch_machine(bdev->ctx, req.block_id, req.sub,
					      req.pcnt, req.params, req.req_len,
					      kbuf, req.out_cap, &out_len,
					      &req.status);
		if (!ret && out_len > 0 && copy_to_user(uout, kbuf, out_len))
			ret = -EFAULT;
		kvfree(kbuf);
		break;

	default:
		return -EINVAL;
	}

	if (ret)
		return ret;
	req.out_len = out_len;
	if (copy_to_user(argp, &req, sizeof(req)))
		return -EFAULT;
	return 0;
}

static long bics_ioctl_dma_read(struct appledrm_bics_dev *bdev, void __user *argp)
{
	struct apple_dcp_bics_dma_read req;
	int ret;

	if (copy_from_user(&req, argp, sizeof(req)))
		return -EFAULT;

	req.status = 0;
	req.out_len = 0;

	if (!req.out_ptr) {
		ret = bdev->ops.query_dma_size(bdev->ctx, req.block_id,
					       &req.out_len);
	} else {
		struct bics_dma_copy_ctx cctx = {
			.user_dst = u64_to_user_ptr(req.out_ptr),
			.user_cap = req.out_cap,
		};

		ret = bdev->ops.dma_read(bdev->ctx, req.block_id,
					 bics_dma_copy_to_user, &cctx,
					 &req.out_len);
	}
	if (ret)
		return ret;
	if (copy_to_user(argp, &req, sizeof(req)))
		return -EFAULT;
	return 0;
}

static long bics_ioctl_tbics_read(struct appledrm_bics_dev *bdev, void __user *argp)
{
	struct apple_dcp_bics_tbics_read req;
	void __user *uout;
	u8 *kbuf;
	int ret;

	if (copy_from_user(&req, argp, sizeof(req)))
		return -EFAULT;
	if (req.out_len == 0 || req.out_len > BICS_MAX_TBICS_BYTES)
		return -EINVAL;

	uout = u64_to_user_ptr(req.out_ptr);
	kbuf = kvmalloc(req.out_len, GFP_KERNEL);
	if (!kbuf)
		return -ENOMEM;

	req.status = 0;
	ret = bdev->ops.read_tbics(bdev->ctx, req.block_id, kbuf, req.out_len,
				   &req.status);
	if (!ret && req.status == 0 && copy_to_user(uout, kbuf, req.out_len))
		ret = -EFAULT;
	kvfree(kbuf);
	if (ret)
		return ret;
	if (copy_to_user(argp, &req, sizeof(req)))
		return -EFAULT;
	return 0;
}

static long bics_ioctl_set_serial(struct appledrm_bics_dev *bdev, void __user *argp)
{
	struct apple_dcp_bics_serial req;

	if (copy_from_user(&req, argp, sizeof(req)))
		return -EFAULT;
	if (req.len > sizeof(req.serial))
		return -EINVAL;
	return bdev->ops.set_serial(bdev->ctx, req.serial, req.len);
}

static int bics_open(struct inode *inode, struct file *filp)
{
	struct appledrm_bics_dev *bdev =
		container_of(filp->private_data, struct appledrm_bics_dev, misc);

	/*
	 * misc_open() holds misc_mtx across the list lookup and f_op->open(),
	 * and misc_deregister() takes misc_mtx before returning. Because
	 * appledrm_bics_unregister() drops its initial kref only after
	 * misc_deregister() completes, bdev->ref is guaranteed >= 1 here.
	 */
	kref_get(&bdev->ref);
	return 0;
}

static int bics_release(struct inode *inode, struct file *filp)
{
	struct appledrm_bics_dev *bdev =
		container_of(filp->private_data, struct appledrm_bics_dev, misc);

	kref_put(&bdev->ref, appledrm_bics_release);
	return 0;
}

static long bics_unlocked_ioctl(struct file *filp, unsigned int cmd,
				unsigned long arg)
{
	struct appledrm_bics_dev *bdev =
		container_of(filp->private_data, struct appledrm_bics_dev, misc);
	void __user *argp = (void __user *)arg;
	long ret;

	down_read(&bdev->rwsem);
	if (!bdev->ctx) {
		ret = -ENODEV;
		goto out_unlock_rwsem;
	}

	ret = mutex_lock_killable(&bdev->ioctl_lock);
	if (ret)
		goto out_unlock_rwsem;

	switch (cmd) {
	case APPLE_DCP_BICS_IOC_CMD:
		ret = bics_ioctl_cmd(bdev, argp);
		break;
	case APPLE_DCP_BICS_IOC_UPLOAD:
		ret = bics_ioctl_upload(bdev, argp);
		break;
	case APPLE_DCP_BICS_IOC_FETCH:
		ret = bics_ioctl_fetch(bdev, argp);
		break;
	case APPLE_DCP_BICS_IOC_DMA_READ:
		ret = bics_ioctl_dma_read(bdev, argp);
		break;
	case APPLE_DCP_BICS_IOC_TBICS_READ:
		ret = bics_ioctl_tbics_read(bdev, argp);
		break;
	case APPLE_DCP_BICS_IOC_SET_SERIAL:
		ret = bics_ioctl_set_serial(bdev, argp);
		break;
	default:
		ret = -ENOTTY;
		break;
	}

	mutex_unlock(&bdev->ioctl_lock);
out_unlock_rwsem:
	up_read(&bdev->rwsem);
	return ret;
}

static const struct file_operations bics_fops = {
	.owner		= THIS_MODULE,
	.open		= bics_open,
	.release	= bics_release,
	.unlocked_ioctl	= bics_unlocked_ioctl,
	.compat_ioctl	= compat_ptr_ioctl,
};

struct appledrm_bics_dev *appledrm_bics_register(void *ctx,
						 const struct appledrm_bics_ops *ops)
{
	struct appledrm_bics_dev *bdev;
	int ret;

	if (!ctx || !ops)
		return NULL;

	bdev = kzalloc(sizeof(*bdev), GFP_KERNEL);
	if (!bdev)
		return NULL;

	kref_init(&bdev->ref);
	init_rwsem(&bdev->rwsem);
	mutex_init(&bdev->ioctl_lock);
	bdev->ctx = ctx;
	bdev->ops = *ops;
	bdev->misc.minor = MISC_DYNAMIC_MINOR;
	bdev->misc.name = "apple-dcp-bics";
	bdev->misc.fops = &bics_fops;
	bdev->misc.mode = 0600;

	ret = misc_register(&bdev->misc);
	if (ret) {
		kfree(bdev);
		return NULL;
	}

	return bdev;
}

void appledrm_bics_unregister(struct appledrm_bics_dev *bdev)
{
	if (!bdev)
		return;
	misc_deregister(&bdev->misc);
	down_write(&bdev->rwsem);
	bdev->ctx = NULL;
	up_write(&bdev->rwsem);
	kref_put(&bdev->ref, appledrm_bics_release);
}
