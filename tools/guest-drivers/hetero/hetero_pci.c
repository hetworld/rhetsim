// SPDX-License-Identifier: GPL-2.0
/*
 * RhetSim heterogeneous RISC-V SoC PCIe endpoint driver.
 *
 * The driver exposes /dev/hetero:
 *   - legacy 16-entry request/completion rings through HETERO_SUBMIT and the
 *     shared BAR window mmap (M3, unchanged);
 *   - driver-allocated coherent buffers and asynchronous jobs through the
 *     DMA register block (M4).
 *
 * DMA buffers are the primary path: dma_alloc_coherent() gives the driver a
 * physically contiguous buffer that the endpoint can read and write. The
 * buffer's whitelist slot is registered read/write for the buffer's whole
 * lifetime and invalidated by HETERO_BUFFER_FREE.
 */

#include <linux/bitops.h>
#include <linux/delay.h>
#include <linux/dma-mapping.h>
#include <linux/fs.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/jiffies.h>
#include <linux/limits.h>
#include <linux/list.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <linux/wait.h>

#include "hetero_uapi.h"

#define HETERO_MAX_BUFFERS	8
#define HETERO_MAX_BUFFER_SIZE	(16u * 1024 * 1024)
#define HETERO_RING_TIMEOUT_MS	2000
#define HETERO_DMA_TIMEOUT_MS	5000
#define HETERO_POLL_MS		5

struct hetero_dma_buffer {
	struct list_head list;
	struct hetero_dev *dev;
	u32 id;
	void *cpu;
	dma_addr_t dma;
	size_t size;
	unsigned int wl_slot;
	unsigned int vma_refs;
	bool freed;
};

struct hetero_dev {
	struct pci_dev *pdev;
	void __iomem *bar;
	int irq_ring;
	int irq_dma;
	unsigned int msix_vectors;
	u32 features;
	u32 inner_size;
	u64 inner_base;

	struct mutex lock;		/* rings, DMA, job queues and buffers */
	wait_queue_head_t ring_wait;
	wait_queue_head_t dma_wait;
	wait_queue_head_t job_wait;
	struct list_head buffers;
	u32 next_buffer_id;
	unsigned long wl_used;
	unsigned long open_flag;
	bool gone;
	bool job_stuck;
};

static struct hetero_dev *hetero;
static DEFINE_MUTEX(hetero_global_lock);

static void hetero_wl_program(struct hetero_dev *dev, unsigned int slot,
			      u64 base, u64 size, u32 flags)
{
	void __iomem *entry = dev->bar + HETERO_REG_WHITELIST +
			      slot * HETERO_WHITELIST_ENTRY;

	writeq(base, entry);
	writeq(size, entry + 8);
	iowrite32(0, entry + 20);
	/* VALID is written last so a partially written entry is ignored. */
	wmb();
	iowrite32(flags, entry + 16);
}

static void hetero_wl_clear(struct hetero_dev *dev, unsigned int slot)
{
	void __iomem *entry = dev->bar + HETERO_REG_WHITELIST +
			      slot * HETERO_WHITELIST_ENTRY;

	/* Invalidate first, then drop the range. */
	iowrite32(0, entry + 16);
	wmb();
	writeq(0, entry);
	writeq(0, entry + 8);
}

static bool hetero_dma_supported(struct hetero_dev *dev)
{
	return (dev->features & HETERO_FEATURE_DMA) &&
	       (dev->features & HETERO_FEATURE_WHITELIST);
}

static bool hetero_dma_busy(struct hetero_dev *dev)
{
	return hetero_dma_supported(dev) &&
	       (ioread32(dev->bar + HETERO_REG_DMA_STATUS) &
		HETERO_DMA_STATUS_BUSY);
}

static int hetero_wait_dma_idle(struct hetero_dev *dev)
{
	unsigned long deadline = jiffies + msecs_to_jiffies(HETERO_DMA_TIMEOUT_MS);

	while (time_before(jiffies, deadline)) {
		if (!hetero_dma_busy(dev))
			return 0;
		msleep(1);
	}
	return hetero_dma_busy(dev) ? -EBUSY : 0;
}

static bool hetero_job_supported(struct hetero_dev *dev)
{
	return dev->features & HETERO_FEATURE_INNER_JOB;
}

static void __iomem *hetero_queue_ptr(struct hetero_dev *dev, u32 queue)
{
	return dev->bar + HETERO_WINDOW_OFFSET + HETERO_WIN_JOB_QUEUES +
	       queue * HETERO_JOB_QUEUE_STRIDE;
}

static bool hetero_job_done(struct hetero_dev *dev, u32 queue, u32 cmp,
			    u32 count)
{
	u32 now = readl(hetero_queue_ptr(dev, queue) +
			HETERO_JOB_QUEUE_CMP_TAIL);

	return (u32)(now - cmp) >= count;
}

static int hetero_wait_device_done(struct hetero_dev *dev)
{
	unsigned long deadline = jiffies + msecs_to_jiffies(HETERO_DMA_TIMEOUT_MS);

	while (time_before(jiffies, deadline)) {
		if (ioread32(dev->bar + HETERO_REG_STATUS) &
		    HETERO_DEVICE_STATUS_DONE)
			return 0;
		msleep(1);
	}
	return -ETIMEDOUT;
}

static int hetero_get_job_info_locked(struct hetero_dev *dev,
				      struct hetero_job_info *info)
{
	if (!hetero_job_supported(dev))
		return -EOPNOTSUPP;
	if (ioread32(dev->bar + HETERO_REG_JOB_ID) != HETERO_JOB_ID)
		return -ENODEV;

	memset(info, 0, sizeof(*info));
	info->uapi_version = HETERO_UAPI_VERSION;
	info->job_version = ioread32(dev->bar + HETERO_REG_JOB_VERSION);
	info->queues = ioread32(dev->bar + HETERO_REG_JOB_QUEUE_COUNT);
	info->ring_entries = HETERO_JOB_QUEUE_ENTRIES;
	info->queue_base = readq(dev->bar + HETERO_REG_JOB_QUEUE_BASE);
	info->queue_size = ioread32(dev->bar + HETERO_REG_JOB_QUEUE_SIZE);
	info->caps = readq(dev->bar + HETERO_REG_JOB_CAPS);
	info->completion_vector = HETERO_MSIX_COMPLETION_VECTOR;
	return 0;
}

static int hetero_inner_submit_locked(struct hetero_dev *dev,
				      struct hetero_inner_job *jobs, u32 count)
{
	u32 q_count[HETERO_JOB_QUEUES] = { 0 };
	u32 q_tail[HETERO_JOB_QUEUES];
	u32 q_cmp[HETERO_JOB_QUEUES];
	u32 q_next[HETERO_JOB_QUEUES];
	u32 q_done[HETERO_JOB_QUEUES] = { 0 };
	u32 queue, i;
	int ret;

	if (!hetero_job_supported(dev))
		return -EOPNOTSUPP;
	if (!dev->inner_base)
		return -EOPNOTSUPP;
	if (dev->job_stuck)
		return -ETIMEDOUT;
	if (!count || count > HETERO_JOB_MAX_BATCH)
		return -EINVAL;

	ret = hetero_wait_device_done(dev);
	if (ret)
		return ret;

	for (i = 0; i < count; i++) {
		if (jobs[i].queue >= HETERO_JOB_QUEUES)
			return -EINVAL;
		if (jobs[i].src_off > dev->inner_size ||
		    jobs[i].dst_off > dev->inner_size ||
		    jobs[i].len > dev->inner_size)
			return -EINVAL;
		if (jobs[i].src_off + jobs[i].len < jobs[i].src_off ||
		    jobs[i].dst_off + jobs[i].len < jobs[i].dst_off)
			return -EINVAL;
		q_count[jobs[i].queue]++;
	}

	for (queue = 0; queue < HETERO_JOB_QUEUES; queue++) {
		void __iomem *q = hetero_queue_ptr(dev, queue);
		u32 tail = readl(q + HETERO_JOB_QUEUE_TAIL);
		u32 head = readl(q + HETERO_JOB_QUEUE_HEAD);
		u32 used = tail - head;

		if (used > HETERO_JOB_QUEUE_ENTRIES ||
		    q_count[queue] > HETERO_JOB_QUEUE_ENTRIES - used)
			return -EBUSY;
		q_tail[queue] = tail;
		q_cmp[queue] = readl(q + HETERO_JOB_QUEUE_CMP_TAIL);
		q_next[queue] = tail;
	}

	for (i = 0; i < count; i++) {
		struct hetero_inner_job *job = &jobs[i];
		u32 q = job->queue;
		u32 slot = q_next[q] & (HETERO_JOB_QUEUE_ENTRIES - 1);
		u64 src = dev->inner_base + job->src_off;
		u64 dst = dev->inner_base + job->dst_off;
		void __iomem *desc = hetero_queue_ptr(dev, q) +
				     HETERO_JOB_QUEUE_DESC +
				     slot * HETERO_JOB_DESC_BYTES;

		if (src < dev->inner_base || dst < dev->inner_base)
			return -EOVERFLOW;
		writeq(src, desc + 0);
		writeq(dst, desc + 8);
		writeq(job->len, desc + 16);
		writeq(job->cookie, desc + 24);
		writeq((u64)job->op | ((u64)job->flags << 32), desc + 32);
		writeq(0, desc + 40);
		writeq(0, desc + 48);
		writeq(0, desc + 56);
		q_next[q]++;
	}

	wmb();
	for (queue = 0; queue < HETERO_JOB_QUEUES; queue++) {
		if (!q_count[queue])
			continue;
		writel(q_tail[queue] + q_count[queue],
		       hetero_queue_ptr(dev, queue) + HETERO_JOB_QUEUE_TAIL);
	}
	wmb();
	for (queue = 0; queue < HETERO_JOB_QUEUES; queue++) {
		if (q_count[queue])
			writel(1, dev->bar + HETERO_REG_JOB_DOORBELL + queue * 4);
	}

	for (queue = 0; queue < HETERO_JOB_QUEUES; queue++) {
		unsigned long deadline;

		if (!q_count[queue])
			continue;
		deadline = jiffies + msecs_to_jiffies(HETERO_DMA_TIMEOUT_MS);
		while (time_before(jiffies, deadline)) {
			if (hetero_job_done(dev, queue, q_cmp[queue],
					    q_count[queue]))
				break;
			wait_event_timeout(dev->job_wait,
					   hetero_job_done(dev, queue,
							   q_cmp[queue],
							   q_count[queue]),
					   msecs_to_jiffies(50));
		}
		if (!hetero_job_done(dev, queue, q_cmp[queue], q_count[queue])) {
			dev->job_stuck = true;
			return -ETIMEDOUT;
		}
	}

	rmb();
	for (i = 0; i < count; i++) {
		struct hetero_inner_job *job = &jobs[i];
		u32 q = job->queue;
		u32 slot = (q_cmp[q] + q_done[q]) &
			   (HETERO_JOB_QUEUE_ENTRIES - 1);
		void __iomem *cmp = hetero_queue_ptr(dev, q) +
				    HETERO_JOB_QUEUE_CMP +
				    slot * HETERO_JOB_CMP_BYTES;
		u64 cookie = readq(cmp + 0);
		u64 packed;

		if (cookie != job->cookie) {
			dev->job_stuck = true;
			return -EIO;
		}
		job->result = readq(cmp + 8);
		job->status = readq(cmp + 16);
		packed = readq(cmp + 24);
		job->worker = (u32)packed;
		job->seq = (u32)(packed >> 32);
		q_done[q]++;
	}
	return 0;
}

static irqreturn_t hetero_irq_ring(int irq, void *data)
{
	struct hetero_dev *dev = data;

	(void)irq;
	pr_info_once("hetero: HETERO_MSIX_OK\n");
	wake_up_all(&dev->ring_wait);
	return IRQ_HANDLED;
}

static irqreturn_t hetero_irq_dma(int irq, void *data)
{
	struct hetero_dev *dev = data;

	(void)irq;
	wake_up_all(&dev->dma_wait);
	wake_up_all(&dev->job_wait);
	return IRQ_HANDLED;
}

static bool hetero_ring_done(struct hetero_dev *dev, u32 cmp, u32 count)
{
	return (u32)(ioread32(dev->bar + HETERO_WINDOW_OFFSET +
			      HETERO_WIN_CMP_TAIL) - cmp) >= count;
}

static int hetero_submit_ring_locked(struct hetero_dev *dev,
				     struct hetero_req *reqs, u32 count)
{
	unsigned long deadline;
	u32 tail, cmp, out, i;

	if (!count || count > HETERO_WIN_RING_ENTRIES)
		return -EINVAL;

	tail = ioread32(dev->bar + HETERO_WINDOW_OFFSET + HETERO_WIN_REQ_TAIL);
	cmp = ioread32(dev->bar + HETERO_WINDOW_OFFSET + HETERO_WIN_CMP_TAIL);
	if ((u32)(tail - cmp) + count > HETERO_WIN_RING_ENTRIES)
		return -EBUSY;

	for (i = 0; i < count; i++) {
		void __iomem *entry = dev->bar + HETERO_WINDOW_OFFSET +
				      HETERO_WIN_REQ_RING +
				      ((tail + i) & (HETERO_WIN_RING_ENTRIES - 1)) *
					      HETERO_WIN_REQ_ENTRY;

		writeq(reqs[i].op, entry);
		writeq(reqs[i].a, entry + 8);
		writeq(reqs[i].b, entry + 16);
		writeq(reqs[i].c, entry + 24);
	}
	wmb();
	iowrite32(tail + count,
		  dev->bar + HETERO_WINDOW_OFFSET + HETERO_WIN_REQ_TAIL);
	wmb();
	iowrite32(0x100 + tail, dev->bar + HETERO_REG_DOORBELL);

	deadline = jiffies + msecs_to_jiffies(HETERO_RING_TIMEOUT_MS);
	while (time_before(jiffies, deadline)) {
		if (hetero_ring_done(dev, cmp, count))
			break;
		wait_event_timeout(dev->ring_wait,
				   hetero_ring_done(dev, cmp, count),
				   msecs_to_jiffies(50));
	}
	if (!hetero_ring_done(dev, cmp, count))
		return -ETIMEDOUT;

	for (i = 0; i < count; i++) {
		out = (cmp + i) & (HETERO_WIN_RING_ENTRIES - 1);
		reqs[i].result = readq(dev->bar + HETERO_WINDOW_OFFSET +
				       HETERO_WIN_CMP_RING +
				       out * HETERO_WIN_CMP_ENTRY);
		reqs[i].status = readq(dev->bar + HETERO_WINDOW_OFFSET +
				       HETERO_WIN_CMP_RING +
				       out * HETERO_WIN_CMP_ENTRY + 8);
	}
	return 0;
}

static struct hetero_dma_buffer *hetero_find_buffer_locked(struct hetero_dev *dev,
						       u32 id)
{
	struct hetero_dma_buffer *buf;

	list_for_each_entry(buf, &dev->buffers, list) {
		if (!buf->freed && buf->id == id)
			return buf;
	}
	return NULL;
}

static void hetero_buffer_release_locked(struct hetero_dma_buffer *buf)
{
	struct hetero_dev *dev = buf->dev;

	hetero_wl_clear(dev, buf->wl_slot);
	dev->wl_used &= ~(1UL << buf->wl_slot);
	list_del(&buf->list);
	dma_free_coherent(&dev->pdev->dev, buf->size, buf->cpu, buf->dma);
	kfree(buf);
}

static int hetero_buffer_free_locked(struct hetero_dev *dev, u32 id)
{
	struct hetero_dma_buffer *buf = hetero_find_buffer_locked(dev, id);
	int ret;

	if (!buf)
		return -ENOENT;
	ret = hetero_wait_dma_idle(dev);
	if (ret)
		return ret;

	buf->freed = true;
	hetero_wl_clear(dev, buf->wl_slot);
	if (!buf->vma_refs)
		hetero_buffer_release_locked(buf);
	return 0;
}

static void hetero_free_all_buffers_locked(struct hetero_dev *dev)
{
	struct hetero_dma_buffer *buf, *tmp;

	list_for_each_entry_safe(buf, tmp, &dev->buffers, list) {
		if (!buf->freed) {
			buf->freed = true;
			hetero_wl_clear(dev, buf->wl_slot);
		}
		if (!buf->vma_refs)
			hetero_buffer_release_locked(buf);
	}
}

static int hetero_buffer_alloc_locked(struct hetero_dev *dev,
				      struct hetero_buffer *request)
{
	struct hetero_dma_buffer *buf;
	unsigned int slot;
	u64 size = request->size;
	int ret;

	if (!hetero_dma_supported(dev))
		return -EOPNOTSUPP;
	if (!size || size > HETERO_MAX_BUFFER_SIZE || (size & ~PAGE_MASK))
		return -EINVAL;
	if (dev->wl_used == ~0UL)
		return -ENOSPC;
	slot = ffz(dev->wl_used);
	if (slot >= HETERO_WHITELIST_SLOTS)
		return -ENOSPC;

	buf = kzalloc(sizeof(*buf), GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	buf->cpu = dma_alloc_coherent(&dev->pdev->dev, size, &buf->dma,
				      GFP_KERNEL);
	if (!buf->cpu) {
		ret = -ENOMEM;
		goto err_free;
	}
	buf->dev = dev;
	buf->size = size;
	if (!dev->next_buffer_id) {
		ret = -EOVERFLOW;
		goto err_dma;
	}
	buf->id = dev->next_buffer_id++;
	buf->wl_slot = slot;

	hetero_wl_program(dev, slot, buf->dma, size,
			  HETERO_WL_VALID | HETERO_WL_HOST_READ |
				  HETERO_WL_HOST_WRITE);
	dev->wl_used |= 1UL << slot;
	list_add_tail(&buf->list, &dev->buffers);

	request->id = buf->id;
	request->dma_addr = buf->dma;
	request->mmap_offset = (u64)(buf->id + 1) << PAGE_SHIFT;
	dev_info(&dev->pdev->dev,
		 "hetero: buffer %u: %llu bytes at %pad (slot %u)\n",
		 buf->id, (unsigned long long)size, &buf->dma, slot);
	return 0;

err_dma:
	dma_free_coherent(&dev->pdev->dev, size, buf->cpu, buf->dma);
err_free:
	kfree(buf);
	return ret;
}

static bool hetero_dma_complete(struct hetero_dev *dev, u32 seq0)
{
	u32 status = ioread32(dev->bar + HETERO_REG_DMA_STATUS);
	u32 seq = ioread32(dev->bar + HETERO_REG_DMA_SEQ);

	return seq != seq0 && !(status & HETERO_DMA_STATUS_BUSY);
}

static int hetero_dma_submit_locked(struct hetero_dev *dev,
				    struct hetero_job *job)
{
	struct hetero_dma_buffer *src = NULL, *dst = NULL;
	unsigned long deadline;
	u64 host, inner, len;
	u32 seq0, status;

	if (!hetero_dma_supported(dev))
		return -EOPNOTSUPP;
	if (job->op != HETERO_JOB_OP_COPY_H2D &&
	    job->op != HETERO_JOB_OP_COPY_D2H)
		return -EOPNOTSUPP;
	if (job->len == 0)
		return -EINVAL;

	len = job->len;
	if (job->op == HETERO_JOB_OP_COPY_H2D) {
		src = hetero_find_buffer_locked(dev, job->src_id);
		if (!src)
			return -ENOENT;
		if (job->src_off > src->size || len > src->size - job->src_off)
			return -EINVAL;
		if (job->dst_off > dev->inner_size ||
		    len > dev->inner_size - job->dst_off)
			return -EINVAL;
		host = src->dma + job->src_off;
		inner = dev->inner_base + job->dst_off;
	} else {
		dst = hetero_find_buffer_locked(dev, job->dst_id);
		if (!dst)
			return -ENOENT;
		if (job->dst_off > dst->size || len > dst->size - job->dst_off)
			return -EINVAL;
		if (job->src_off > dev->inner_size ||
		    len > dev->inner_size - job->src_off)
			return -EINVAL;
		host = dst->dma + job->dst_off;
		inner = dev->inner_base + job->src_off;
	}
	if (host + len < host || inner + len < inner)
		return -EOVERFLOW;
	if (hetero_dma_busy(dev))
		return -EBUSY;

	seq0 = ioread32(dev->bar + HETERO_REG_DMA_SEQ);
	writeq(host, dev->bar + HETERO_REG_DMA_HOST_ADDR);
	writeq(inner, dev->bar + HETERO_REG_DMA_INNER_ADDR);
	iowrite32((u32)len, dev->bar + HETERO_REG_DMA_LEN);
	iowrite32(job->op, dev->bar + HETERO_REG_DMA_OP);
	wmb();
	iowrite32(HETERO_DMA_CTRL_START | HETERO_DMA_CTRL_IRQ_EN,
		  dev->bar + HETERO_REG_DMA_CTRL);

	deadline = jiffies + msecs_to_jiffies(HETERO_DMA_TIMEOUT_MS);
	while (time_before(jiffies, deadline)) {
		if (hetero_dma_complete(dev, seq0))
			break;
		wait_event_timeout(dev->dma_wait, hetero_dma_complete(dev, seq0),
				   msecs_to_jiffies(50));
	}
	if (!hetero_dma_complete(dev, seq0))
		return -ETIMEDOUT;

	status = ioread32(dev->bar + HETERO_REG_DMA_STATUS);
	job->xferred = ioread32(dev->bar + HETERO_REG_DMA_XFERRED);
	job->err_addr = readq(dev->bar + HETERO_REG_DMA_ERR_ADDR);
	job->seq = ioread32(dev->bar + HETERO_REG_DMA_SEQ);
	if (status & HETERO_DMA_STATUS_ERROR)
		job->status = HETERO_DMA_STATUS_CODE(status);
	else if (status & HETERO_DMA_STATUS_DONE)
		job->status = HETERO_STATUS_OK;
	else
		return -EIO;
	return 0;
}

static int hetero_get_version(struct hetero_dev *dev,
			      struct hetero_version *version)
{
	memset(version, 0, sizeof(*version));
	version->uapi_version = HETERO_UAPI_VERSION;
	version->device_version = ioread32(dev->bar + HETERO_REG_VERSION);
	version->features = ioread32(dev->bar + HETERO_REG_FEATURES);
	version->whitelist_slots = HETERO_WHITELIST_SLOTS;
	version->msix_vectors = dev->msix_vectors;
	if (version->features & HETERO_FEATURE_INNER_INFO) {
		version->inner_base = readq(dev->bar +
					    HETERO_REG_DMA_INNER_BASE);
		version->inner_size = ioread32(dev->bar +
					       HETERO_REG_DMA_INNER_SIZE);
	}
	return 0;
}

static int hetero_open(struct inode *inode, struct file *file)
{
	struct hetero_dev *dev;
	int ret = 0;

	(void)inode;
	mutex_lock(&hetero_global_lock);
	dev = hetero;
	if (!dev || dev->gone)
		ret = -ENODEV;
	else if (test_and_set_bit(0, &dev->open_flag))
		ret = -EBUSY;
	mutex_unlock(&hetero_global_lock);
	if (ret)
		return ret;
	file->private_data = dev;
	return 0;
}

static int hetero_release(struct inode *inode, struct file *file)
{
	struct hetero_dev *dev = file->private_data;

	(void)inode;
	if (!dev)
		return 0;
	mutex_lock(&dev->lock);
	if (!hetero_wait_dma_idle(dev))
		hetero_free_all_buffers_locked(dev);
	else
		dev_warn(&dev->pdev->dev,
			 "hetero: DMA still busy at release; retaining buffers\n");
	mutex_unlock(&dev->lock);
	clear_bit(0, &dev->open_flag);
	return 0;
}

static void hetero_vm_open(struct vm_area_struct *vma)
{
	struct hetero_dma_buffer *buf = vma->vm_private_data;

	mutex_lock(&buf->dev->lock);
	buf->vma_refs++;
	mutex_unlock(&buf->dev->lock);
}

static void hetero_vm_close(struct vm_area_struct *vma)
{
	struct hetero_dma_buffer *buf = vma->vm_private_data;
	struct hetero_dev *dev = buf->dev;

	mutex_lock(&dev->lock);
	if (buf->vma_refs)
		buf->vma_refs--;
	if (!buf->vma_refs && buf->freed)
		hetero_buffer_release_locked(buf);
	mutex_unlock(&dev->lock);
}

static const struct vm_operations_struct hetero_vm_ops = {
	.open = hetero_vm_open,
	.close = hetero_vm_close,
};

static int hetero_mmap(struct file *file, struct vm_area_struct *vma)
{
	struct hetero_dev *dev = file->private_data;
	unsigned long size = vma->vm_end - vma->vm_start;
	struct hetero_dma_buffer *buf;
	unsigned long pgoff = vma->vm_pgoff;
	unsigned long phys;
	u32 id;
	int ret;

	if (!dev || !dev->pdev || dev->gone)
		return -ENODEV;

	if (pgoff == 0) {
		if (!size || size > HETERO_WINDOW_SIZE)
			return -EINVAL;
		phys = pci_resource_start(dev->pdev, 0) + HETERO_WINDOW_OFFSET;
		vma->vm_page_prot = pgprot_noncached(vma->vm_page_prot);
		vm_flags_set(vma, VM_IO | VM_PFNMAP | VM_DONTEXPAND |
				  VM_DONTDUMP);
		return remap_pfn_range(vma, vma->vm_start, phys >> PAGE_SHIFT,
				       size, vma->vm_page_prot);
	}

	if (pgoff > U32_MAX)
		return -EINVAL;
	id = (u32)(pgoff - 1);
	mutex_lock(&dev->lock);
	buf = hetero_find_buffer_locked(dev, id);
	if (!buf || size > buf->size) {
		mutex_unlock(&dev->lock);
		return -EINVAL;
	}
	buf->vma_refs++;
	mutex_unlock(&dev->lock);

	/* dma_mmap_coherent() treats vm_pgoff as an offset into the buffer. */
	vma->vm_pgoff = 0;
	vma->vm_ops = &hetero_vm_ops;
	vma->vm_private_data = buf;
	ret = dma_mmap_coherent(&dev->pdev->dev, vma, buf->cpu, buf->dma,
				size);
	if (ret) {
		mutex_lock(&dev->lock);
		buf->vma_refs--;
		if (!buf->vma_refs && buf->freed)
			hetero_buffer_release_locked(buf);
		mutex_unlock(&dev->lock);
	}
	return ret;
}

static long hetero_ioctl(struct file *file, unsigned int cmd,
			 unsigned long arg)
{
	struct hetero_dev *dev = file->private_data;
	struct hetero_version version;
	struct hetero_job_info info;
	struct hetero_buffer buffer;
	struct hetero_job job;
	struct hetero_inner_job inner_job;
	struct hetero_inner_batch *inner_batch;
	struct hetero_batch *batch;
	struct hetero_req req;
	int ret = 0;

	if (!dev || dev->gone)
		return -ENODEV;

	switch (cmd) {
	case HETERO_SUBMIT:
		if (copy_from_user(&req, (void __user *)arg, sizeof(req)))
			return -EFAULT;
		if (mutex_lock_interruptible(&dev->lock))
			return -ERESTARTSYS;
		ret = hetero_submit_ring_locked(dev, &req, 1);
		mutex_unlock(&dev->lock);
		if (ret)
			return ret;
		if (copy_to_user((void __user *)arg, &req, sizeof(req)))
			return -EFAULT;
		return 0;

	case HETERO_GET_VERSION:
		mutex_lock(&dev->lock);
		ret = hetero_get_version(dev, &version);
		mutex_unlock(&dev->lock);
		if (ret)
			return ret;
		if (copy_to_user((void __user *)arg, &version, sizeof(version)))
			return -EFAULT;
		return 0;

	case HETERO_BUFFER_ALLOC:
		if (copy_from_user(&buffer, (void __user *)arg, sizeof(buffer)))
			return -EFAULT;
		if (mutex_lock_interruptible(&dev->lock))
			return -ERESTARTSYS;
		ret = hetero_buffer_alloc_locked(dev, &buffer);
		mutex_unlock(&dev->lock);
		if (ret)
			return ret;
		if (copy_to_user((void __user *)arg, &buffer, sizeof(buffer)))
			return -EFAULT;
		return 0;

	case HETERO_BUFFER_FREE:
		if (copy_from_user(&buffer, (void __user *)arg, sizeof(buffer)))
			return -EFAULT;
		if (mutex_lock_interruptible(&dev->lock))
			return -ERESTARTSYS;
		ret = hetero_buffer_free_locked(dev, (u32)buffer.id);
		mutex_unlock(&dev->lock);
		return ret;

	case HETERO_DMA_REGISTER:
	case HETERO_DMA_UNREGISTER:
		return -EOPNOTSUPP;

	case HETERO_DMA_SUBMIT:
		if (copy_from_user(&job, (void __user *)arg, sizeof(job)))
			return -EFAULT;
		if (mutex_lock_interruptible(&dev->lock))
			return -ERESTARTSYS;
		ret = hetero_dma_submit_locked(dev, &job);
		mutex_unlock(&dev->lock);
		if (ret)
			return ret;
		if (copy_to_user((void __user *)arg, &job, sizeof(job)))
			return -EFAULT;
		return 0;

	case HETERO_SUBMIT_BATCH:
		batch = memdup_user((void __user *)arg, sizeof(*batch));
		if (IS_ERR(batch))
			return PTR_ERR(batch);
		if (batch->count == 0 ||
		    batch->count > HETERO_WIN_RING_ENTRIES) {
			kfree(batch);
			return -EINVAL;
		}
		if (mutex_lock_interruptible(&dev->lock)) {
			kfree(batch);
			return -ERESTARTSYS;
		}
		ret = hetero_submit_ring_locked(dev, batch->reqs, batch->count);
		mutex_unlock(&dev->lock);
		if (!ret &&
		    copy_to_user((void __user *)arg, batch, sizeof(*batch)))
			ret = -EFAULT;
		kfree(batch);
		return ret;

	case HETERO_GET_JOB_INFO:
		if (mutex_lock_interruptible(&dev->lock))
			return -ERESTARTSYS;
		ret = hetero_get_job_info_locked(dev, &info);
		mutex_unlock(&dev->lock);
		if (ret)
			return ret;
		if (copy_to_user((void __user *)arg, &info, sizeof(info)))
			return -EFAULT;
		return 0;

	case HETERO_INNER_SUBMIT:
		if (copy_from_user(&inner_job, (void __user *)arg,
				   sizeof(inner_job)))
			return -EFAULT;
		if (mutex_lock_interruptible(&dev->lock))
			return -ERESTARTSYS;
		ret = hetero_inner_submit_locked(dev, &inner_job, 1);
		mutex_unlock(&dev->lock);
		if (ret)
			return ret;
		if (copy_to_user((void __user *)arg, &inner_job,
				 sizeof(inner_job)))
			return -EFAULT;
		return 0;

	case HETERO_INNER_SUBMIT_BATCH:
		inner_batch = memdup_user((void __user *)arg, sizeof(*inner_batch));
		if (IS_ERR(inner_batch))
			return PTR_ERR(inner_batch);
		if (inner_batch->count == 0 ||
		    inner_batch->count > HETERO_JOB_MAX_BATCH) {
			kfree(inner_batch);
			return -EINVAL;
		}
		if (mutex_lock_interruptible(&dev->lock)) {
			kfree(inner_batch);
			return -ERESTARTSYS;
		}
		ret = hetero_inner_submit_locked(dev, inner_batch->jobs,
						 inner_batch->count);
		mutex_unlock(&dev->lock);
		if (!ret && copy_to_user((void __user *)arg, inner_batch,
					 sizeof(*inner_batch)))
			ret = -EFAULT;
		kfree(inner_batch);
		return ret;

	default:
		return -ENOTTY;
	}
}

static const struct file_operations hetero_fops = {
	.owner = THIS_MODULE,
	.open = hetero_open,
	.release = hetero_release,
	.unlocked_ioctl = hetero_ioctl,
	.mmap = hetero_mmap,
};

static struct miscdevice hetero_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "hetero",
	.fops = &hetero_fops,
};

static int hetero_probe(struct pci_dev *pdev, const struct pci_device_id *id)
{
	struct hetero_dev *dev;
	u16 control;
	int ret, cap;

	(void)id;
	ret = pci_enable_device(pdev);
	if (ret)
		return ret;
	pci_set_master(pdev);
	ret = pci_request_region(pdev, 0, "hetero-riscv-soc");
	if (ret)
		goto err_disable;
	ret = dma_set_mask_and_coherent(&pdev->dev, DMA_BIT_MASK(64));
	if (ret)
		ret = dma_set_mask_and_coherent(&pdev->dev, DMA_BIT_MASK(32));
	if (ret)
		goto err_region;

	dev = devm_kzalloc(&pdev->dev, sizeof(*dev), GFP_KERNEL);
	if (!dev) {
		ret = -ENOMEM;
		goto err_region;
	}
	dev->pdev = pdev;
	dev->bar = pci_iomap(pdev, 0, HETERO_BAR_SIZE);
	if (!dev->bar) {
		ret = -ENOMEM;
		goto err_region;
	}
	if (ioread32(dev->bar + HETERO_REG_MAGIC) != HETERO_MAGIC) {
		dev_err(&pdev->dev, "hetero: bad BAR magic\n");
		ret = -ENODEV;
		goto err_unmap;
	}

	dev->features = ioread32(dev->bar + HETERO_REG_FEATURES);
	if (dev->features & HETERO_FEATURE_INNER_INFO) {
		dev->inner_base = readq(dev->bar + HETERO_REG_DMA_INNER_BASE);
		dev->inner_size = ioread32(dev->bar +
					   HETERO_REG_DMA_INNER_SIZE);
	}
	dev->next_buffer_id = 1;
	mutex_init(&dev->lock);
	init_waitqueue_head(&dev->ring_wait);
	init_waitqueue_head(&dev->dma_wait);
	init_waitqueue_head(&dev->job_wait);
	INIT_LIST_HEAD(&dev->buffers);
	memset_io(dev->bar + HETERO_REG_WHITELIST, 0,
		  HETERO_WHITELIST_BYTES);

	/*
	 * Drop the startup doorbell pending bit before the kernel enables
	 * MSI-X: the firmware rings once when it reaches DONE, and that event
	 * predates request_irq(). config_write clears the PBA when MSI-X is
	 * disabled.
	 */
	cap = pci_find_capability(pdev, PCI_CAP_ID_MSIX);
	if (cap) {
		pci_read_config_word(pdev, cap + PCI_MSIX_FLAGS, &control);
		control &= ~PCI_MSIX_FLAGS_ENABLE;
		pci_write_config_word(pdev, cap + PCI_MSIX_FLAGS, control);
	}

	ret = pci_alloc_irq_vectors(pdev, HETERO_MSIX_VECTORS,
				    HETERO_MSIX_VECTORS, PCI_IRQ_MSIX);
	if (ret == HETERO_MSIX_VECTORS) {
		dev->msix_vectors = HETERO_MSIX_VECTORS;
	} else {
		ret = pci_alloc_irq_vectors(pdev, 1, 1, PCI_IRQ_MSIX);
		if (ret < 1) {
			dev_err(&pdev->dev,
				"hetero: MSI-X allocation failed: %d\n", ret);
			goto err_unmap;
		}
		dev->msix_vectors = 1;
	}
	dev->irq_ring = pci_irq_vector(pdev, HETERO_MSIX_RING_VECTOR);
	dev->irq_dma = dev->msix_vectors > 1 ?
			       pci_irq_vector(pdev, HETERO_MSIX_DMA_VECTOR) :
			       -1;
	ret = request_irq(dev->irq_ring, hetero_irq_ring, 0, "hetero-ring",
			  dev);
	if (ret)
		goto err_vectors;
	if (dev->irq_dma >= 0) {
		ret = request_irq(dev->irq_dma, hetero_irq_dma, 0, "hetero-dma",
				  dev);
		if (ret)
			goto err_ring_irq;
	}

	ret = misc_register(&hetero_misc);
	if (ret)
		goto err_dma_irq;
	mutex_lock(&hetero_global_lock);
	hetero = dev;
	mutex_unlock(&hetero_global_lock);
	pci_set_drvdata(pdev, dev);

	dev_info(&pdev->dev,
		 "hetero: version %u features %#x, %u MSI-X vector(s), inner %#llx+%#x\n",
		 ioread32(dev->bar + HETERO_REG_VERSION), dev->features,
		 dev->msix_vectors, (unsigned long long)dev->inner_base,
		 dev->inner_size);
	dev_info(&pdev->dev, "hetero: /dev/hetero ready\n");
	return 0;

err_dma_irq:
	if (dev->irq_dma >= 0)
		free_irq(dev->irq_dma, dev);
err_ring_irq:
	free_irq(dev->irq_ring, dev);
err_vectors:
	pci_free_irq_vectors(pdev);
err_unmap:
	pci_iounmap(pdev, dev->bar);
err_region:
	pci_release_region(pdev, 0);
err_disable:
	pci_disable_device(pdev);
	return ret;
}

static void hetero_remove(struct pci_dev *pdev)
{
	struct hetero_dev *dev = pci_get_drvdata(pdev);

	if (!dev)
		return;
	pci_set_drvdata(pdev, NULL);
	mutex_lock(&hetero_global_lock);
	if (hetero == dev)
		hetero = NULL;
	dev->gone = true;
	mutex_unlock(&hetero_global_lock);
	misc_deregister(&hetero_misc);

	mutex_lock(&dev->lock);
	if (!hetero_wait_dma_idle(dev))
		hetero_free_all_buffers_locked(dev);
	else
		dev_warn(&pdev->dev,
			 "hetero: DMA still busy at remove; retaining buffers\n");
	mutex_unlock(&dev->lock);

	if (dev->irq_dma >= 0)
		free_irq(dev->irq_dma, dev);
	free_irq(dev->irq_ring, dev);
	pci_free_irq_vectors(pdev);
	pci_iounmap(pdev, dev->bar);
	pci_release_region(pdev, 0);
	pci_disable_device(pdev);
}

static const struct pci_device_id hetero_ids[] = {
	{ PCI_DEVICE(HETERO_PCI_VENDOR_ID, HETERO_PCI_DEVICE_ID) },
	{ 0 }
};
MODULE_DEVICE_TABLE(pci, hetero_ids);

static struct pci_driver hetero_driver = {
	.name = "hetero-riscv-soc",
	.id_table = hetero_ids,
	.probe = hetero_probe,
	.remove = hetero_remove,
};
module_pci_driver(hetero_driver);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("RhetSim heterogeneous RISC-V SoC PCIe endpoint driver");
