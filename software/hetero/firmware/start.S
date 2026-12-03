    .section .text.entry
    .globl _start
_start:
    li      t0, 0x800ff000
    li      t1, 0x4000
    mul     t1, t1, a0
    sub     sp, t0, t1
    j       hetero_main
