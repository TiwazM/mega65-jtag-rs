# remotesd_eth, light-check variant

`remotesd_eth.c` here is mega65-tools' `src/utilities/remotesd_eth.c`
(GPL-3, commit `44c63d2`) with one change, shown in `remotesd_eth_light.patch`:
after each multi-sector write batch it reads back and compares only the first
and the last sector, where the original reads back every sector. Single-sector
writes are still verified in full. The title line on the MEGA65's screen says
"m65rs light check" so the variant can be told apart.

`assets/remotesd_eth_light.prg` is built from it. It is used only with
`m65rs sd --eth --eth-light-check`; the default is the unmodified helper.

To rebuild (the unmodified source built this way is byte-identical to the
helper in the official `mega65_ftp`):

1. cc65 at commit `79018fd4` (the version mega65-tools pins): `make bin` and
   `make -C libsrc c64`, then put its `bin` on `PATH` and set `CC65_HOME`.
2. mega65-libc at commit `f1e784b0`: `make -C cc65 USE_LOCAL_CC65=1`.
3. With mega65-tools' `remotesd_eth_asm.s`, `checksum.s`, `ip_checksum_recv.s`
   and `remotesd_eth_cl65.cfg` next to this file:

       cl65 --config remotesd_eth_cl65.cfg -I $LIBC/cc65/include -O -g \
         -o remotesd_eth_light.prg --add-source remotesd_eth_asm.s checksum.s \
         ip_checksum_recv.s remotesd_eth.c $LIBC/cc65/libmega65.a
