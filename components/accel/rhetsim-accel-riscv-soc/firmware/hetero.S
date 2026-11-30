    .section .text
    .globl _start
_start:
    li      a1, 0x80100000      # shared window (inner DRAM + 1 MiB)
    slli    a3, a0, 3
    add     a3, a1, a3
    addi    a2, zero, 1
    sd      a2, 0x10(a3)        # this hart's slot = 1
    bne     a0, zero, spin      # only hart 0 orchestrates
wait1:
    ld      t0, 0x18(a1)
    beq     t0, zero, wait1
wait2:
    ld      t0, 0x20(a1)
    beq     t0, zero, wait2
wait3:
    ld      t0, 0x28(a1)
    beq     t0, zero, wait3
    li      t1, 0x52534f44      # DONE magic
    sd      t1, 0(a1)
    li      a5, 0x91000000      # doorbell page
    addi    t2, zero, 1
    sd      t2, 0(a5)           # ring the host (MSI-X)
poll:
    ld      a4, 8(a5)           # host doorbell value
    beq     a4, zero, poll
    sd      a4, 8(a1)           # echo to the shared window
    sd      t2, 0(a5)           # ring the host again (completion doorbell)
spin:
    j       spin
