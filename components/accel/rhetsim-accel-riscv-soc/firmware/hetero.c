typedef unsigned long long u64;
typedef unsigned int u32;

#define SHARED_BASE 0x80100000ULL
#define SHARED_SIZE 0xff000ULL
#define WINDOW ((volatile u64 *)SHARED_BASE)
#define REQ_HEAD (*(volatile u32 *)(SHARED_BASE + 0x30))
#define REQ_TAIL (*(volatile u32 *)(SHARED_BASE + 0x34))
#define CMP_TAIL (*(volatile u32 *)(SHARED_BASE + 0x3c))
#define REQ_RING ((volatile u64 *)(SHARED_BASE + 0x40))
#define CMP_RING ((volatile u64 *)(SHARED_BASE + 0x240))
#define DOORBELL ((volatile u64 *)0x91000000ULL)

#define DONE 0x52534f44ULL

void hetero_main(void)
{
    u64 hart;
    asm volatile ("mv %0, a0" : "=r"(hart));
    WINDOW[2 + hart] = 1;
    if (hart != 0) {
        for (;;) {
            asm volatile ("wfi");
        }
    }
    while (!(WINDOW[3] && WINDOW[4] && WINDOW[5])) {
    }
    WINDOW[0] = DONE;
    DOORBELL[0] = 1;

    u64 last_db = 0;
    u32 head = 0;
    u32 cmp_tail = 0;
    for (;;) {
        u64 db = DOORBELL[1];
        if (db != last_db) {
            last_db = db;
            WINDOW[1] = db;
            DOORBELL[0] = 1;
        }
        u32 tail = REQ_TAIL;
        if (head != tail) {
            while (head != tail) {
                u32 slot = head & 15;
                u64 op = REQ_RING[slot * 4];
                u64 a = REQ_RING[slot * 4 + 1];
                u64 b = REQ_RING[slot * 4 + 2];
                u64 result = 0;
                u64 status = 0;
                if (op == 1) {
                    result = a + b;
                } else if (op == 2) {
                    if (a <= SHARED_SIZE && b <= (SHARED_SIZE - a) >> 3) {
                        volatile u64 *p = (volatile u64 *)(SHARED_BASE + a);
                        u64 i;
                        for (i = 0; i < b; i++) {
                            result += p[i];
                        }
                    } else {
                        status = 2;
                    }
                } else {
                    status = 1;
                }
                u32 out = cmp_tail & 15;
                CMP_RING[out * 2] = result;
                CMP_RING[out * 2 + 1] = status;
                head++;
                cmp_tail++;
            }
            REQ_HEAD = head;
            CMP_TAIL = cmp_tail;
            DOORBELL[0] = 1;
        }
    }
}
