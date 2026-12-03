# SPDX-License-Identifier: GPL-2.0
#
# Out-of-tree build for the RhetSim heterogeneous SoC guest driver. The
# dev-platform build script copies this directory into its content-addressed
# cache first; do not build inside the rhetsim source tree.

KDIR ?= /lib/modules/$(shell uname -r)/build
CC ?= gcc
CFLAGS ?= -O2 -static -Wall -Wextra
obj-m := hetero_pci.o
ccflags-y += -I$(src)

.PHONY: all module example uapi clean

all: module example uapi

module: hetero_pci.ko

hetero_pci.ko: hetero_pci.c hetero_uapi.h
	$(MAKE) -C $(KDIR) M=$(CURDIR) modules

example: hetero-test

hetero-test: examples/hetero-test.c hetero_uapi.h
	$(CC) $(CFLAGS) -I. -o $@ $<

uapi: uapi_assert

uapi_assert: tests/uapi_assert.c hetero_uapi.h
	$(CC) $(CFLAGS) -I. -o $@ $<

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean
	rm -f hetero-test uapi_assert
