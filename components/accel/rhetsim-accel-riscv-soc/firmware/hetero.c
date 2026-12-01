typedef unsigned long long u64;
typedef unsigned int u32;

#define SHARED_BASE 0x80100000ULL
#define WINDOW ((volatile u64 *)SHARED_BASE)
#define REQ_HEAD (*(volatile u32 *)(SHARED_BASE + 0x30))
#define REQ_TAIL (*(volatile u32 *)(SHARED_BASE + 0x34))
#define CMP_TAIL (*(volatile u32 *)(SHARED_BASE + 0x3c))
#define REQ_RING ((volatile u64 *)(SHARED_BASE + 0x40))
#define CMP_RING ((volatile u64 *)(SHARED_BASE + 0x140))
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
                u32 index = head & 15;
                u64 a = REQ_RING[index * 2];
                u64 b = REQ_RING[index * 2 + 1];
                u32 out = cmp_tail & 15;
                CMP_RING[out * 2] = a + b;
                CMP_RING[out * 2 + 1] = 0;
                head++;
                cmp_tail++;
            }
            REQ_HEAD = head;
            CMP_TAIL = cmp_tail;
            DOORBELL[0] = 1;
        }
    }
}
