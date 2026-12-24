# VHDX test images

These fixtures were generated from empty 64 MiB raw images. Each contains
`hello.txt` with the bytes `hello from vhdx`. The single-filesystem
images also contain `big.bin`, whose 16,384 bytes repeat values 0 to 250.

* `ext4.vhdx.gz`: created with `mkfs.ext4 -d`, converted to dynamic VHDX
  using QEMU 6.2 `qemu-img convert`.
* `fat.vhdx.gz`: created with `mkfs.fat -F 16` and `mcopy`, converted to
  dynamic VHDX using QEMU.
* `fat32.vhdx.gz`: created similarly with `mkfs.fat -F 32` on a 128 MiB
  raw image.
* `ntfs.vhdx.gz`: created with `mkfs.ntfs` and `ntfscp`, converted to fixed
  VHDX using QEMU.
* `multi.vhdx.gz`: an MBR disk with the FAT and ext4 volumes above and a
  third partition containing an encrypted-volume signature, converted to
  dynamic VHDX using QEMU.

The images are gzip-compressed to keep the repository small.
