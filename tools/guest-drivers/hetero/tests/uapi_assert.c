// SPDX-License-Identifier: GPL-2.0
/* Compile-time assertions for the heterogeneous SoC UAPI. */

#include <stddef.h>

#include "hetero_uapi.h"

_Static_assert(sizeof(struct hetero_req) == 48, "legacy request ABI");
_Static_assert(offsetof(struct hetero_req, result) == 32, "legacy result");
_Static_assert(offsetof(struct hetero_req, status) == 40, "legacy status");

_Static_assert(sizeof(struct hetero_version) == 40, "version ABI");
_Static_assert(offsetof(struct hetero_version, inner_base) == 16,
	       "version inner base");
_Static_assert(offsetof(struct hetero_version, msix_vectors) == 32,
	       "version MSI-X count");

_Static_assert(sizeof(struct hetero_buffer) == 32, "buffer ABI");
_Static_assert(sizeof(struct hetero_dma_region) == 24, "region ABI");
_Static_assert(sizeof(struct hetero_job) == 80, "job ABI");
_Static_assert(offsetof(struct hetero_job, cookie) == 40, "job cookie");
_Static_assert(offsetof(struct hetero_job, status) == 48, "job status");
_Static_assert(offsetof(struct hetero_job, seq) == 72, "job sequence");

_Static_assert(sizeof(struct hetero_batch) == 784, "batch ABI");
_Static_assert(offsetof(struct hetero_batch, reqs) == 16, "batch requests");

_Static_assert(HETERO_WINDOW_OFFSET + HETERO_WINDOW_SIZE == HETERO_BAR_SIZE,
	       "window fills BAR0");
_Static_assert(HETERO_REG_WHITELIST + HETERO_WHITELIST_BYTES ==
		       HETERO_MSIX_TABLE_OFFSET,
	       "whitelist ends at the MSI-X table");
_Static_assert(HETERO_MSIX_TABLE_OFFSET +
			       HETERO_MSIX_VECTORS * 16 <=
		       HETERO_MSIX_PBA_OFFSET,
	       "MSI-X table precedes PBA");
_Static_assert(HETERO_WIN_REQ_RING + HETERO_WIN_RING_ENTRIES *
					 HETERO_WIN_REQ_ENTRY ==
		       HETERO_WIN_CMP_RING,
	       "ring layout");
_Static_assert(HETERO_DMA_STATUS_CODE(HETERO_DMA_STATUS_ERROR |
				      (HETERO_STATUS_ENODEV <<
				       HETERO_DMA_STATUS_CODE_SHIFT)) ==
		       HETERO_STATUS_ENODEV,
	       "status decoding");

int main(void)
{
	return 0;
}
