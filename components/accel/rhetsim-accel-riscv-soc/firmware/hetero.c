/*
 * RhetSim heterogeneous SoC inner firmware.
 *
 * Four RV64 harts share 16 MiB of DRAM at 0x8000_0000. Hart h services job
 * queue h; hart 0 also keeps the M1-M3 mailbox ring and the host doorbell
 * echo. Queue doorbells are level sources on an inner PLIC; the firmware
 * polls the pending word and lowers each source after acking it, so a
 * doorbell raised while a queue is being drained is never lost.
 */

typedef unsigned long long u64;
typedef unsigned int u32;

#define INNER_BASE 0x80000000ULL
#define SHARED_BASE 0x80100000ULL
#define SHARED_SIZE 0xff000ULL
#define SAFE_END 0x81000000ULL
#define DOORBELL_BASE 0x91000000ULL
#define PLIC_BASE 0x92000000ULL

#define WINDOW ((volatile u64 *)SHARED_BASE)
#define REQ_HEAD (*(volatile u32 *)(SHARED_BASE + 0x30))
#define REQ_TAIL (*(volatile u32 *)(SHARED_BASE + 0x34))
#define CMP_TAIL (*(volatile u32 *)(SHARED_BASE + 0x3c))
#define REQ_RING ((volatile u64 *)(SHARED_BASE + 0x40))
#define CMP_RING ((volatile u64 *)(SHARED_BASE + 0x240))

#define DOORBELL_RING (*(volatile u64 *)(DOORBELL_BASE + 0x00))
#define DOORBELL_COMPLETION (*(volatile u32 *)(DOORBELL_BASE + 0x04))
#define DOORBELL_HOST (*(volatile u64 *)(DOORBELL_BASE + 0x08))
#define DOORBELL_QUEUE_ACK(q) (*(volatile u32 *)(DOORBELL_BASE + 0x20 + (q) * 4))
#define DOORBELL_LEGACY_ACK (*(volatile u32 *)(DOORBELL_BASE + 0x30))

#define PLIC_PENDING (*(volatile u32 *)(PLIC_BASE + 0x1000))
#define PLIC_PRIORITY(src) (*(volatile u32 *)(PLIC_BASE + (src) * 4))
#define PLIC_ENABLE(ctx) (*(volatile u32 *)(PLIC_BASE + 0x2000 + (ctx) * 0x80))
#define PLIC_THRESHOLD(ctx) (*(volatile u32 *)(PLIC_BASE + 0x200000 + (ctx) * 0x1000))

#define JOBS_BASE (SHARED_BASE + 0x80000ULL)
#define JOB_QUEUE(q) (JOBS_BASE + (q) * 0x800ULL)
#define JOB_QUEUE_END (JOBS_BASE + 4 * 0x800ULL)
#define Q_TAIL(q) (*(volatile u32 *)(JOB_QUEUE(q) + 0x00))
#define Q_HEAD(q) (*(volatile u32 *)(JOB_QUEUE(q) + 0x04))
#define Q_CMP_TAIL(q) (*(volatile u32 *)(JOB_QUEUE(q) + 0x08))
#define Q_DESC(q, slot) ((volatile u64 *)(JOB_QUEUE(q) + 0x40 + (slot) * 64))
#define Q_CMP(q, slot) ((volatile u64 *)(JOB_QUEUE(q) + 0x440 + (slot) * 32))

#define RESERVED_HEAD_END (SHARED_BASE + 0x1000ULL)

#define JOB_CHECKSUM64 1
#define JOB_COPY64 2
#define STATUS_OK 0
#define STATUS_EINVAL 1
#define STATUS_EOPNOTSUPP 2
#define STATUS_ERANGE 4

#define DONE 0x52534f44ULL

static inline void fence(void)
{
	asm volatile ("fence rw, rw" ::: "memory");
}

static inline void wfi(void)
{
	asm volatile ("wfi" ::: "memory");
}

static void cpu_enable_meie(void)
{
	u64 meie = 1ULL << 11;

	asm volatile ("csrs mie, %0" ::"r"(meie) : "memory");
	asm volatile ("csrci mstatus, 8" ::: "memory");
}

static void plic_setup(u64 hart)
{
	u32 ctx = (u32)hart * 2;
	u32 mask = 1u << ((u32)hart + 1);

	PLIC_PRIORITY((u32)hart + 1) = 1;
	if (hart == 0) {
		PLIC_PRIORITY(5) = 2;
		mask |= 1u << 5;
	}
	PLIC_ENABLE(ctx) = mask;
	PLIC_THRESHOLD(ctx) = 0;
	cpu_enable_meie();
}

static void queue_init(u64 hart)
{
	Q_TAIL(hart) = 0;
	Q_HEAD(hart) = 0;
	Q_CMP_TAIL(hart) = 0;
}

static int overlaps(u64 addr, u64 end, u64 base, u64 limit)
{
	return addr < limit && base < end;
}

static int reserved_range(u64 addr, u64 len)
{
	u64 end = addr + len;

	if (end < addr)
		return 1;
	return overlaps(addr, end, SHARED_BASE, RESERVED_HEAD_END) ||
	       overlaps(addr, end, JOBS_BASE, JOB_QUEUE_END);
}

static void execute_job(u64 op, u64 src, u64 dst, u64 len, u64 *result,
			u64 *status)
{
	u64 i;
	u64 end;

	*result = 0;
	*status = 0;

	if (op == JOB_CHECKSUM64) {
		if (len == 0 || (len & 7) || (src & 7)) {
			*status = STATUS_EINVAL;
			return;
		}
		if (src < SHARED_BASE || src > SAFE_END) {
			*status = STATUS_ERANGE;
			return;
		}
		end = src + len;
		if (end < src || end > SAFE_END) {
			*status = STATUS_ERANGE;
			return;
		}
		for (i = 0; i < (len >> 3); i++)
			*result += ((volatile u64 *)src)[i];
		return;
	}

	if (op == JOB_COPY64) {
		if (len == 0 || (len & 7) || (src & 7) || (dst & 7)) {
			*status = STATUS_EINVAL;
			return;
		}
		if (src < SHARED_BASE || src > SAFE_END ||
		    dst < SHARED_BASE || dst > SAFE_END) {
			*status = STATUS_ERANGE;
			return;
		}
		end = src + len;
		if (end < src || end > SAFE_END) {
			*status = STATUS_ERANGE;
			return;
		}
		end = dst + len;
		if (end < dst || end > SAFE_END || reserved_range(dst, len)) {
			*status = STATUS_ERANGE;
			return;
		}
		for (i = 0; i < (len >> 3); i++) {
			if (dst > src && dst < src + len)
				((volatile u64 *)dst)[len / 8 - 1 - i] =
					((volatile u64 *)src)[len / 8 - 1 - i];
			else
				((volatile u64 *)dst)[i] = ((volatile u64 *)src)[i];
		}
		return;
	}

	*status = STATUS_EOPNOTSUPP;
}

static void queue_process(u64 hart)
{
	u32 head = Q_HEAD(hart);
	u32 tail = Q_TAIL(hart);
	u32 cmp_tail = Q_CMP_TAIL(hart);
	u32 done = 0;

	while (head != tail) {
		volatile u64 *desc = Q_DESC(hart, head & 15);
		u64 src = desc[0];
		u64 dst = desc[1];
		u64 len = desc[2];
		u64 cookie = desc[3];
		u64 op = desc[4] & 0xffffffffULL;
		u64 result;
		u64 status;
		volatile u64 *cmp = Q_CMP(hart, cmp_tail & 15);

		execute_job(op, src, dst, len, &result, &status);
		cmp[0] = cookie;
		cmp[1] = result;
		cmp[2] = status;
		cmp[3] = (hart & 0xffffffffULL) | ((u64)cmp_tail << 32);
		head++;
		cmp_tail++;
		Q_HEAD(hart) = head;
		Q_CMP_TAIL(hart) = cmp_tail;
		done = 1;
	}
	if (done) {
		fence();
		DOORBELL_COMPLETION = 1;
	}
}

static void legacy_process(void)
{
	u32 head = REQ_HEAD;
	u32 tail = REQ_TAIL;
	u32 cmp_tail = CMP_TAIL;

	WINDOW[1] = DOORBELL_HOST;
	DOORBELL_RING = 1;

	while (head != tail) {
		u32 slot = head & 15;
		u64 op = REQ_RING[slot * 4];
		u64 a = REQ_RING[slot * 4 + 1];
		u64 b = REQ_RING[slot * 4 + 2];
		u64 result = 0;
		u64 status = 0;
		u64 i;

		if (op == 1) {
			result = a + b;
		} else if (op == 2) {
			if (a <= SHARED_SIZE && b <= (SHARED_SIZE - a) >> 3) {
				volatile u64 *p = (volatile u64 *)(SHARED_BASE + a);

				for (i = 0; i < b; i++)
					result += p[i];
			} else {
				status = 2;
			}
		} else {
			status = 1;
		}
		CMP_RING[(cmp_tail & 15) * 2] = result;
		CMP_RING[(cmp_tail & 15) * 2 + 1] = status;
		head++;
		cmp_tail++;
	}
	if (head != REQ_HEAD || cmp_tail != CMP_TAIL) {
		REQ_HEAD = head;
		CMP_TAIL = cmp_tail;
		fence();
		DOORBELL_RING = 1;
	}
}

static void worker(u64 hart)
{
	u32 bit = 1u << ((u32)hart + 1);

	for (;;) {
		u32 pending = PLIC_PENDING;
		int did_work = 0;

		if (hart == 0 && (pending & (1u << 5))) {
			DOORBELL_LEGACY_ACK = 1;
			legacy_process();
			did_work = 1;
		}
		if (pending & bit) {
			DOORBELL_QUEUE_ACK(hart) = 1;
			queue_process(hart);
			did_work = 1;
		}
		if (!did_work) {
			if (Q_TAIL(hart) != Q_HEAD(hart)) {
				queue_process(hart);
				did_work = 1;
			} else if (hart == 0 && REQ_TAIL != REQ_HEAD) {
				legacy_process();
				did_work = 1;
			}
		}
		if (!did_work)
			wfi();
	}
}

void hetero_main(void)
{
	u64 hart;

	asm volatile ("mv %0, a0" : "=r"(hart));
	if (hart == 0) {
		REQ_HEAD = 0;
		REQ_TAIL = 0;
		CMP_TAIL = 0;
	}
	queue_init(hart);
	plic_setup(hart);
	WINDOW[2 + hart] = 1;

	if (hart == 0) {
		while (!(WINDOW[3] && WINDOW[4] && WINDOW[5]))
			;
		WINDOW[0] = DONE;
		DOORBELL_RING = 1;
	}
	worker(hart);
}
