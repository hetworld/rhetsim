// SPDX-License-Identifier: GPL-2.0
/*
 * Guest-side example for the RhetSim heterogeneous RISC-V SoC.
 *
 * Modes:
 *   ring   - enumerate the PCI function and drive the legacy shared-memory
 *            ring through sysfs resource0 (works without the kernel module).
 *   ioctl  - legacy HETERO_SUBMIT and shared-window mmap through /dev/hetero.
 *   dma    - allocate a coherent buffer, copy 128 KiB to inner DRAM and back,
 *            and verify the round trip.
 *   batch  - submit several legacy ring requests with one doorbell.
 *
 * Build statically for the guest:
 *   gcc -static -O2 -I. -o hetero-test examples/hetero-test.c
 */

#include <dirent.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#include "hetero_uapi.h"

#define DATA_OFF 0x400u

static int read_hex(const char *path, unsigned int *value)
{
	FILE *file = fopen(path, "r");
	int count;

	if (!file)
		return -1;
	count = fscanf(file, "%x", value);
	fclose(file);
	return count == 1 ? 0 : -1;
}

static int ring_test(void)
{
	DIR *dir = opendir("/sys/bus/pci/devices");
	char base[512] = { 0 };
	char path[600];
	struct dirent *entry;
	int fd, i, mask = 0;
	volatile uint8_t *bar;
	volatile uint32_t *regs;
	volatile uint64_t *shared;
	volatile uint64_t *req;
	volatile uint64_t *cmp;
	volatile uint64_t *data;
	volatile uint32_t *req_tail;
	volatile uint32_t *cmp_tail;
	uint32_t tail, cmp_base, out;
	uint32_t doorbell = 0x12345678u;

	if (!dir) {
		printf("HETERO_SYSFS_MISSING\n");
		return 1;
	}
	while ((entry = readdir(dir)) != NULL) {
		unsigned int vendor = 0, device = 0;

		if (entry->d_name[0] == '.')
			continue;
		snprintf(path, sizeof(path),
			 "/sys/bus/pci/devices/%s/vendor", entry->d_name);
		if (read_hex(path, &vendor) != 0)
			continue;
		snprintf(path, sizeof(path),
			 "/sys/bus/pci/devices/%s/device", entry->d_name);
		if (read_hex(path, &device) != 0)
			continue;
		if (vendor == HETERO_PCI_VENDOR_ID &&
		    device == HETERO_PCI_DEVICE_ID) {
			snprintf(base, sizeof(base),
				 "/sys/bus/pci/devices/%s", entry->d_name);
			break;
		}
	}
	closedir(dir);
	if (!base[0]) {
		printf("HETERO_DEVICE_MISSING\n");
		return 1;
	}
	snprintf(path, sizeof(path), "%s/resource0", base);
	fd = open(path, O_RDWR | O_SYNC);
	if (fd < 0) {
		printf("HETERO_OPEN_FAILED\n");
		return 1;
	}
	bar = mmap(NULL, HETERO_BAR_SIZE, PROT_READ | PROT_WRITE,
		   MAP_SHARED, fd, 0);
	if (bar == MAP_FAILED) {
		printf("HETERO_MMAP_FAILED\n");
		return 1;
	}
	regs = (volatile uint32_t *)bar;
	if (regs[HETERO_REG_MAGIC / 4] != HETERO_MAGIC) {
		printf("HETERO_MAGIC_BAD=0x%08x\n",
		       regs[HETERO_REG_MAGIC / 4]);
		return 1;
	}
	printf("HETERO_REG_MAGIC_OK\n");
	shared = (volatile uint64_t *)(bar + HETERO_WINDOW_OFFSET);
	for (i = 0; i < 5000; i++) {
		if (shared[HETERO_WIN_DONE / 8] == HETERO_DONE_MAGIC)
			break;
		usleep(1000);
	}
	if (shared[0] != HETERO_DONE_MAGIC) {
		printf("HETERO_DONE_MISSING\n");
		return 1;
	}
	printf("HETERO_DONE_OK\n");
	for (i = 0; i < HETERO_HART_COUNT; i++) {
		if (shared[2 + i] == 1)
			mask |= 1u << i;
	}
	printf("HETERO_HARTS=0x%x\n", mask);
	if (mask != 0xf)
		return 1;
	regs[HETERO_REG_DOORBELL / 4] = doorbell;
	for (i = 0; i < 5000; i++) {
		if (shared[1] == doorbell)
			break;
		usleep(1000);
	}
	if (shared[1] != doorbell) {
		printf("HETERO_DOORBELL_TIMEOUT\n");
		return 1;
	}
	printf("HETERO_DOORBELL_OK\n");

	req = (volatile uint64_t *)(bar + HETERO_WINDOW_OFFSET +
				    HETERO_WIN_REQ_RING);
	cmp = (volatile uint64_t *)(bar + HETERO_WINDOW_OFFSET +
				    HETERO_WIN_CMP_RING);
	req_tail = (volatile uint32_t *)(bar + HETERO_WINDOW_OFFSET +
					 HETERO_WIN_REQ_TAIL);
	cmp_tail = (volatile uint32_t *)(bar + HETERO_WINDOW_OFFSET +
					 HETERO_WIN_CMP_TAIL);
	data = (volatile uint64_t *)(bar + HETERO_WINDOW_OFFSET + DATA_OFF);
	tail = *req_tail;
	cmp_base = *cmp_tail;
	if ((uint32_t)(tail - cmp_base) + 3 > HETERO_WIN_RING_ENTRIES) {
		printf("HETERO_RING_BUSY\n");
		return 1;
	}
	data[0] = 10;
	data[1] = 20;
	data[2] = 30;
	data[3] = 40;
	req[((tail + 0) & 15) * 4 + 0] = 1;
	req[((tail + 0) & 15) * 4 + 1] = 5;
	req[((tail + 0) & 15) * 4 + 2] = 6;
	req[((tail + 0) & 15) * 4 + 3] = 0;
	req[((tail + 1) & 15) * 4 + 0] = 1;
	req[((tail + 1) & 15) * 4 + 1] = 100;
	req[((tail + 1) & 15) * 4 + 2] = 200;
	req[((tail + 1) & 15) * 4 + 3] = 0;
	req[((tail + 2) & 15) * 4 + 0] = 2;
	req[((tail + 2) & 15) * 4 + 1] = DATA_OFF;
	req[((tail + 2) & 15) * 4 + 2] = 4;
	req[((tail + 2) & 15) * 4 + 3] = 0;
	__sync_synchronize();
	*req_tail = tail + 3;
	__sync_synchronize();
	regs[HETERO_REG_DOORBELL / 4] = 0xAA55;
	for (i = 0; i < 5000; i++) {
		if ((uint32_t)(*cmp_tail - cmp_base) >= 3)
			break;
		usleep(1000);
	}
	out = (cmp_base + 0) & 15;
	if ((uint32_t)(*cmp_tail - cmp_base) < 3 ||
	    cmp[out * 2] != 11 || cmp[out * 2 + 1] != 0) {
		printf("HETERO_RING_BAD\n");
		return 1;
	}
	out = (cmp_base + 1) & 15;
	if (cmp[out * 2] != 300 || cmp[out * 2 + 1] != 0) {
		printf("HETERO_RING_BAD\n");
		return 1;
	}
	out = (cmp_base + 2) & 15;
	if (cmp[out * 2] != 100 || cmp[out * 2 + 1] != 0) {
		printf("HETERO_RING_BAD\n");
		return 1;
	}
	printf("HETERO_RING_OK\n");
	return 0;
}

static int ioctl_test(void)
{
	struct hetero_req req;
	int fd = open("/dev/hetero", O_RDWR);
	void *window;
	volatile uint64_t *data;
	int i;

	if (fd < 0) {
		printf("HETERO_IOCTL_MISSING\n");
		return 1;
	}
	memset(&req, 0, sizeof(req));
	req.op = 1;
	req.a = 20;
	req.b = 22;
	if (ioctl(fd, HETERO_SUBMIT, &req) != 0 || req.result != 42 ||
	    req.status != 0) {
		printf("HETERO_IOCTL_BAD\n");
		return 1;
	}
	memset(&req, 0, sizeof(req));
	req.op = 1;
	req.a = 0x1000;
	req.b = 0x234;
	if (ioctl(fd, HETERO_SUBMIT, &req) != 0 || req.result != 0x1234 ||
	    req.status != 0) {
		printf("HETERO_IOCTL_BAD2\n");
		return 1;
	}
	printf("HETERO_IOCTL_OK\n");

	window = mmap(NULL, 0x1000, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (window == MAP_FAILED) {
		printf("HETERO_IOCTL_MMAP_FAILED\n");
		return 1;
	}
	data = (volatile uint64_t *)((char *)window + DATA_OFF);
	for (i = 0; i < 8; i++)
		data[i] = (uint64_t)(i + 1);
	__sync_synchronize();
	memset(&req, 0, sizeof(req));
	req.op = 2;
	req.a = DATA_OFF;
	req.b = 8;
	if (ioctl(fd, HETERO_SUBMIT, &req) != 0 || req.result != 36 ||
	    req.status != 0) {
		printf("HETERO_SUM_BAD\n");
		return 1;
	}
	printf("HETERO_SUM_OK\n");
	return 0;
}

static void fill_pattern(uint8_t *data, size_t len)
{
	size_t index;

	for (index = 0; index < len; index++)
		data[index] = (uint8_t)(index * 7 + 3);
}

static int dma_test(void)
{
	const size_t len = 128 * 1024;
	const uint64_t inner_off = 0x10000; /* past the ring metadata */
	struct hetero_version version;
	struct hetero_buffer buffer, free_buffer;
	struct hetero_job job;
	uint8_t *expected, *mapped;
	uint64_t buffer_id = 0;
	int fd, ret = 1;

	fd = open("/dev/hetero", O_RDWR);
	if (fd < 0) {
		printf("HETERO_DMA_MISSING\n");
		return 1;
	}
	memset(&version, 0, sizeof(version));
	if (ioctl(fd, HETERO_GET_VERSION, &version) != 0) {
		printf("HETERO_GET_VERSION_BAD\n");
		close(fd);
		return 1;
	}
	printf("HETERO_GET_VERSION_OK uapi=%u device=%u features=0x%x\n",
	       version.uapi_version, version.device_version,
	       version.features);
	if (!(version.features & HETERO_FEATURE_DMA) ||
	    !(version.features & HETERO_FEATURE_WHITELIST) ||
	    version.inner_size < inner_off + len) {
		printf("HETERO_DMA_UNSUPPORTED\n");
		close(fd);
		return 1;
	}

	memset(&buffer, 0, sizeof(buffer));
	buffer.size = len;
	if (ioctl(fd, HETERO_BUFFER_ALLOC, &buffer) != 0) {
		printf("HETERO_BUFFER_ALLOC_BAD\n");
		close(fd);
		return 1;
	}
	printf("HETERO_BUFFER_ALLOC_OK id=%llu dma=0x%llx mmap=%#llx\n",
	       (unsigned long long)buffer.id,
	       (unsigned long long)buffer.dma_addr,
	       (unsigned long long)buffer.mmap_offset);
	buffer_id = buffer.id;

	mapped = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
		      (off_t)buffer.mmap_offset);
	if (mapped == MAP_FAILED) {
		printf("HETERO_BUFFER_MMAP_BAD\n");
		goto out_free;
	}
	expected = malloc(len);
	if (!expected) {
		printf("HETERO_DMA_NOMEM\n");
		munmap(mapped, len);
		goto out_free;
	}
	fill_pattern(mapped, len);
	memcpy(expected, mapped, len);

	memset(&job, 0, sizeof(job));
	job.op = HETERO_JOB_OP_COPY_H2D;
	job.src_id = (uint32_t)buffer.id;
	job.src_off = 0;
	job.dst_off = inner_off;
	job.len = len;
	job.cookie = 0x48443244; /* "HD2D" */
	if (ioctl(fd, HETERO_DMA_SUBMIT, &job) != 0) {
		printf("HETERO_DMA_H2D_IOCTL_BAD\n");
		goto out_expected;
	}
	printf("HETERO_DMA_STATUS=%llu\n", (unsigned long long)job.status);
	if (job.status != HETERO_STATUS_OK || job.xferred != len) {
		printf("HETERO_DMA_H2D_BAD status=%llu xferred=%llu\n",
		       (unsigned long long)job.status,
		       (unsigned long long)job.xferred);
		goto out_expected;
	}
	printf("HETERO_DMA_H2D_OK seq=%u\n", job.seq);

	memset(mapped, 0, len);
	memset(&job, 0, sizeof(job));
	job.op = HETERO_JOB_OP_COPY_D2H;
	job.dst_id = (uint32_t)buffer.id;
	job.src_off = inner_off;
	job.dst_off = 0;
	job.len = len;
	job.cookie = 0x48443255;
	if (ioctl(fd, HETERO_DMA_SUBMIT, &job) != 0) {
		printf("HETERO_DMA_D2H_IOCTL_BAD\n");
		goto out_expected;
	}
	printf("HETERO_DMA_STATUS=%llu\n", (unsigned long long)job.status);
	if (job.status != HETERO_STATUS_OK || job.xferred != len) {
		printf("HETERO_DMA_D2H_BAD status=%llu xferred=%llu\n",
		       (unsigned long long)job.status,
		       (unsigned long long)job.xferred);
		goto out_expected;
	}
	printf("HETERO_DMA_D2H_OK seq=%u\n", job.seq);
	if (memcmp(expected, mapped, len) != 0) {
		printf("HETERO_DMA_MISMATCH\n");
		goto out_expected;
	}
	printf("HETERO_DMA_MATCH\n");
	if (version.msix_vectors >= HETERO_MSIX_VECTORS)
		printf("HETERO_DMA_MSIX_OK vectors=%u\n",
		       version.msix_vectors);
	else
		printf("HETERO_DMA_MSIX_POLL vectors=%u\n",
		       version.msix_vectors);
	ret = 0;

out_expected:
	free(expected);
	munmap(mapped, len);
out_free:
	if (buffer_id) {
		memset(&free_buffer, 0, sizeof(free_buffer));
		free_buffer.id = buffer_id;
		if (ioctl(fd, HETERO_BUFFER_FREE, &free_buffer) == 0)
			printf("HETERO_BUFFER_FREE_OK\n");
		else
			printf("HETERO_BUFFER_FREE_BAD\n");
	}
	close(fd);
	return ret;
}

static int submit_dma_copy(int fd, int d2h, uint64_t buffer_id,
			   uint64_t host_off, uint64_t inner_off, uint64_t len,
			   uint64_t cookie)
{
	struct hetero_job job;

	memset(&job, 0, sizeof(job));
	job.op = d2h ? HETERO_JOB_OP_COPY_D2H : HETERO_JOB_OP_COPY_H2D;
	if (d2h) {
		job.dst_id = (uint32_t)buffer_id;
		job.dst_off = host_off;
		job.src_off = inner_off;
	} else {
		job.src_id = (uint32_t)buffer_id;
		job.src_off = host_off;
		job.dst_off = inner_off;
	}
	job.len = len;
	job.cookie = cookie;
	if (ioctl(fd, HETERO_DMA_SUBMIT, &job) != 0)
		return -1;
	if (job.status != HETERO_STATUS_OK || job.xferred != len)
		return -1;
	return 0;
}

static int inner_test(void)
{
	const size_t len = 1024 * 1024;
	const uint64_t data_off = 0x100000;
	const uint64_t copy_dst = 0x200000;
	const uint64_t copy_len = 4096;
	struct hetero_version version;
	struct hetero_job_info info;
	struct hetero_inner_batch batch;
	struct hetero_inner_job copy_job;
	struct hetero_buffer buffer, free_buffer;
	uint64_t expected[4] = { 0 };
	uint64_t buffer_id = 0;
	uint64_t workers = 0;
	uint8_t expected_copy[4096];
	uint8_t *mapped;
	int fd, i, ret = 1;

	fd = open("/dev/hetero", O_RDWR);
	if (fd < 0) {
		printf("HETERO_INNER_MISSING\n");
		return 1;
	}
	memset(&version, 0, sizeof(version));
	if (ioctl(fd, HETERO_GET_VERSION, &version) != 0 ||
	    !(version.features & HETERO_FEATURE_INNER_JOB) ||
	    !version.inner_base ||
	    version.inner_size < data_off + len ||
	    version.inner_size < copy_dst + copy_len) {
		printf("HETERO_INNER_UNSUPPORTED\n");
		close(fd);
		return 1;
	}
	memset(&info, 0, sizeof(info));
	if (ioctl(fd, HETERO_GET_JOB_INFO, &info) != 0 ||
	    info.queues != HETERO_JOB_QUEUES ||
	    info.ring_entries != HETERO_JOB_QUEUE_ENTRIES) {
		printf("HETERO_GET_JOB_INFO_BAD\n");
		close(fd);
		return 1;
	}
	printf("HETERO_GET_JOB_INFO_OK uapi=%u job=%u queues=%u\n",
	       info.uapi_version, info.job_version, info.queues);

	memset(&buffer, 0, sizeof(buffer));
	buffer.size = len;
	if (ioctl(fd, HETERO_BUFFER_ALLOC, &buffer) != 0) {
		printf("HETERO_BUFFER_ALLOC_BAD\n");
		close(fd);
		return 1;
	}
	buffer_id = buffer.id;
	printf("HETERO_BUFFER_ALLOC_OK id=%llu dma=0x%llx mmap=%#llx\n",
	       (unsigned long long)buffer.id,
	       (unsigned long long)buffer.dma_addr,
	       (unsigned long long)buffer.mmap_offset);

	mapped = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
		      (off_t)buffer.mmap_offset);
	if (mapped == MAP_FAILED) {
		printf("HETERO_BUFFER_MMAP_BAD\n");
		goto out_free;
	}
	for (i = 0; i < (int)(len / 8); i++)
		((uint64_t *)mapped)[i] =
			(uint64_t)i * 0x9e3779b97f4a7c15ull + 0x12345678ull;
	for (i = 0; i < (int)(len / 8); i++) {
		int quarter = i / (int)(len / 8 / 4);

		expected[quarter] += ((uint64_t *)mapped)[i];
	}
	memcpy(expected_copy, mapped, copy_len);

	if (submit_dma_copy(fd, 0, buffer_id, 0, data_off, len, 0x48443244)) {
		printf("HETERO_INNER_H2D_BAD\n");
		goto out_mapped;
	}
	printf("HETERO_INNER_H2D_OK\n");

	memset(&batch, 0, sizeof(batch));
	batch.count = HETERO_JOB_QUEUES;
	batch.cookie = 0x494e4e52; /* "INNR" */
	for (i = 0; i < HETERO_JOB_QUEUES; i++) {
		batch.jobs[i].op = HETERO_JOB_OP_CHECKSUM64;
		batch.jobs[i].queue = (uint32_t)i;
		batch.jobs[i].src_off = data_off + (uint64_t)i * (len / 4);
		batch.jobs[i].len = len / 4;
		batch.jobs[i].cookie = 0x1000 + (uint64_t)i;
	}
	if (ioctl(fd, HETERO_INNER_SUBMIT_BATCH, &batch) != 0) {
		printf("HETERO_INNER_BATCH_IOCTL_BAD\n");
		goto out_mapped;
	}
	for (i = 0; i < HETERO_JOB_QUEUES; i++) {
		uint64_t result = (uint64_t)-1;

		if (batch.jobs[i].status == HETERO_STATUS_OK) {
			result = batch.jobs[i].result;
			workers |= 1ull << batch.jobs[i].worker;
		}
		if (batch.jobs[i].status != HETERO_STATUS_OK ||
		    result != expected[i]) {
			printf("HETERO_INNER_CHECKSUM_BAD q=%d status=%llu result=%llx expected=%llx\n",
			       i, (unsigned long long)batch.jobs[i].status,
			       (unsigned long long)result,
			       (unsigned long long)expected[i]);
			goto out_mapped;
		}
	}
	if (workers != 0xf) {
		printf("HETERO_INNER_WORKERS_BAD=0x%llx\n",
		       (unsigned long long)workers);
		goto out_mapped;
	}
	printf("HETERO_INNER_BATCH_OK\n");
	printf("HETERO_INNER_CHECKSUM_OK\n");
	printf("HETERO_INNER_WORKERS=0x%llx\n", (unsigned long long)workers);

	memset(&copy_job, 0, sizeof(copy_job));
	copy_job.op = HETERO_JOB_OP_COPY64;
	copy_job.queue = 0;
	copy_job.src_off = data_off;
	copy_job.dst_off = copy_dst;
	copy_job.len = copy_len;
	copy_job.cookie = 0x434f5059; /* "COPY" */
	if (ioctl(fd, HETERO_INNER_SUBMIT, &copy_job) != 0 ||
	    copy_job.status != HETERO_STATUS_OK) {
		printf("HETERO_INNER_COPY_BAD status=%llu\n",
		       (unsigned long long)copy_job.status);
		goto out_mapped;
	}
	printf("HETERO_INNER_SUBMIT_OK\n");
	printf("HETERO_INNER_COPY_OK\n");

	if (submit_dma_copy(fd, 1, buffer_id, 0, copy_dst, copy_len, 0x434f5059)) {
		printf("HETERO_INNER_D2H_BAD\n");
		goto out_mapped;
	}
	if (memcmp(expected_copy, mapped, copy_len) != 0) {
		printf("HETERO_INNER_MISMATCH\n");
		goto out_mapped;
	}
	printf("HETERO_INNER_MATCH\n");
	printf("HETERO_INNER_STATUS=0\n");
	if (version.msix_vectors >= HETERO_MSIX_VECTORS)
		printf("HETERO_INNER_MSIX_OK vectors=%u\n",
		       version.msix_vectors);
	else
		printf("HETERO_INNER_MSIX_POLL vectors=%u\n",
		       version.msix_vectors);
	ret = 0;

out_mapped:
	munmap(mapped, len);
out_free:
	if (buffer_id) {
		memset(&free_buffer, 0, sizeof(free_buffer));
		free_buffer.id = buffer_id;
		if (ioctl(fd, HETERO_BUFFER_FREE, &free_buffer) == 0)
			printf("HETERO_BUFFER_FREE_OK\n");
		else
			printf("HETERO_BUFFER_FREE_BAD\n");
	}
	close(fd);
	return ret;
}

static int batch_test(void)
{
	struct hetero_batch batch;
	void *window;
	int fd, i;

	fd = open("/dev/hetero", O_RDWR);
	if (fd < 0) {
		printf("HETERO_BATCH_MISSING\n");
		return 1;
	}
	window = mmap(NULL, 0x1000, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (window == MAP_FAILED) {
		printf("HETERO_BATCH_MMAP_BAD\n");
		close(fd);
		return 1;
	}
	for (i = 0; i < 8; i++)
		*(volatile uint64_t *)((char *)window + DATA_OFF + i * 8) =
			(uint64_t)(i + 1);
	__sync_synchronize();

	memset(&batch, 0, sizeof(batch));
	batch.count = 3;
	batch.cookie = 0x42415443;
	batch.reqs[0].op = 1;
	batch.reqs[0].a = 7;
	batch.reqs[0].b = 8;
	batch.reqs[1].op = 1;
	batch.reqs[1].a = 100;
	batch.reqs[1].b = 200;
	batch.reqs[2].op = 2;
	batch.reqs[2].a = DATA_OFF;
	batch.reqs[2].b = 8;
	if (ioctl(fd, HETERO_SUBMIT_BATCH, &batch) != 0 ||
	    batch.reqs[0].result != 15 || batch.reqs[0].status != 0 ||
	    batch.reqs[1].result != 300 || batch.reqs[1].status != 0 ||
	    batch.reqs[2].result != 36 || batch.reqs[2].status != 0) {
		printf("HETERO_BATCH_BAD\n");
		close(fd);
		return 1;
	}
	printf("HETERO_BATCH_OK\n");
	close(fd);
	return 0;
}

int main(int argc, char **argv)
{
	if (argc > 1 && strcmp(argv[1], "ioctl") == 0)
		return ioctl_test();
	if (argc > 1 && strcmp(argv[1], "dma") == 0)
		return dma_test();
	if (argc > 1 && strcmp(argv[1], "inner") == 0)
		return inner_test();
	if (argc > 1 && strcmp(argv[1], "batch") == 0)
		return batch_test();
	return ring_test();
}
