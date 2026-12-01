    .section .text
    .globl _start
_start:
    li      sp, 0x80fff000
    j       hetero_main
