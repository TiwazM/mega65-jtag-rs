//! SD card access over the MEGA65's Ethernet port.
//!
//! This speaks the protocol of mega65-tools' `mega65_ftp -e` (written by
//! Robert Steffens and the MEGA65 team, GPL-3):
//!
//! 1. With "remote control" on (DIP switch 2, then SHIFT+£ on the MEGA65; the
//!    power light blinks), the MEGA65 announces itself as a 6-byte UDP packet
//!    `mega65` to `ff02::1` port 4510 about once a second. [`discover`] waits
//!    for one and so learns the machine's IPv6 link-local address. No IP setup
//!    is needed on either side.
//! 2. A UDP packet carrying the magic key code `$8000` makes the Hypervisor
//!    load `ETHLOAD.M65` from the SD card root. From then on each packet that
//!    arrives is a small machine-code program ("ethlet") that the loader runs
//!    from the Ethernet buffer.
//! 3. The `dma_load` ethlet copies 1 KB of the packet to memory and echoes the
//!    packet back as its acknowledgement; that uploads the `remotesd_eth`
//!    helper to $0801. The `all_done_basic2` ethlet then resets into C64 mode
//!    and RUNs it.
//! 4. The helper answers `mreq` request packets with `mrsp` replies: read
//!    sectors (one reply per sector, up to 128 per request), write sectors
//!    (single, or batches of 2..128 consecutive sectors that become one SD
//!    multi-sector write, verified by the helper after writing), read memory,
//!    mount an image, quit.
//!
//! Every request carries a 16-bit sequence number. Several requests may be in
//! flight at once (the "window"); any that is not answered in time is sent
//! again. The window matters a lot: mega65_ftp uses 28 on models it knows to
//! have the larger Ethernet receive buffers and 3 on every other model, which
//! made uploads to an R6 latency-bound (~100 KB/s over Wi-Fi). We use 28 on
//! every model with the big FPGA.

use std::collections::BTreeMap;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::time::{Duration, Instant};

use crate::sdcard::{BlockDevice, SECTOR};
use crate::{Error, Result};

/// UDP port the MEGA65 side uses for everything.
pub const PORT: u16 = 4510;
/// Local port we send from, so a later run can talk to a helper left running.
pub const LOCAL_PORT: u16 = 4511;

/// The `remotesd_eth` helper (GPL-3, mega65-tools `src/utilities/remotesd_eth.c`) as a C64 PRG.
pub const REMOTESD_ETH_PRG: &[u8] = include_bytes!("../assets/remotesd_eth.prg");
/// The same helper with a lighter write check: after each write batch it reads
/// back only the first and last sector instead of all of them. Source and
/// patch in `third_party/remotesd_eth_light/`.
pub const REMOTESD_ETH_LIGHT_PRG: &[u8] = include_bytes!("../assets/remotesd_eth_light.prg");
/// Ethlets from mega65-tools `src/tools/etherload/*.a65`, assembled.
const ETHLET_DMA_LOAD: &[u8] = include_bytes!("../assets/ethlet_dma_load.bin");
const ETHLET_ECHO: &[u8] = include_bytes!("../assets/ethlet_echo.bin");
const ETHLET_ALL_DONE_BASIC2: &[u8] = include_bytes!("../assets/ethlet_all_done_basic2.bin");

// Offsets inside the ethlets (from their .a65 sources; the program sits at
// $6840 in the Ethernet buffer, after the 2-byte length and the Ethernet, IPv6
// and UDP headers).
const DMA_LOAD_LEN: usize = 1280;
const DMA_ROM_WRITE_ENABLE: usize = 19 + 1;
const DMA_DEST_MB: usize = 36;
const DMA_BYTE_COUNT: usize = 39;
const DMA_DEST_ADDRESS: usize = 44;
const DMA_DEST_BANK: usize = 46;
const DMA_SEQ: usize = 0xbe;
const DMA_DATA: usize = 0xc0;
const SINGLE_LEN: usize = 1024;
const SINGLE_SEQ: usize = 1022;
const BASIC2_CART_SIGNATURE: usize = 524;
const BASIC2_DATA_END: usize = 654;
const BASIC2_DO_RUN: usize = 656;

const MREQ: &[u8; 4] = b"mreq";
const MRSP: &[u8; 4] = b"mrsp";
const OP_WRITE: u8 = 0x02;
const OP_READ: u8 = 0x04;
const OP_READ_MEM: u8 = 0x11;
const OP_MOUNT: u8 = 0x12;
const OP_HELLO: u8 = 0xfd;
const OP_QUIT: u8 = 0xff;

/// Most sectors the helper takes in one read request or one write batch
/// (its write cache is $40000-$5FFFF).
pub const MAX_BATCH: usize = 128;

/// Wait for a MEGA65 in remote-control mode to announce itself.
///
/// `iface` limits the search to one network interface (its index, see
/// [`interface_index`]). The announcement goes to the all-nodes multicast
/// group, which every IPv6 host receives, so no group needs joining; we still
/// join it on each interface we can, as mega65_ftp does.
pub fn discover(timeout: Duration, iface: Option<u32>) -> Result<SocketAddrV6> {
    let sock = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT))).map_err(|e| {
        Error::Other(format!(
            "cannot listen on UDP port {PORT} to find the MEGA65 ({e}); is mega65_ftp or M65Connect running?"
        ))
    })?;
    let all_nodes: Ipv6Addr = "ff02::1".parse().unwrap();
    match iface {
        Some(i) => {
            let _ = sock.join_multicast_v6(&all_nodes, i);
        }
        None => {
            for i in 1..64 {
                let _ = sock.join_multicast_v6(&all_nodes, i);
            }
        }
    }
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1600];
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        sock.set_read_timeout(Some(left.min(Duration::from_millis(200))))?;
        match sock.recv_from(&mut buf) {
            Ok((n, SocketAddr::V6(src))) if &buf[..n] == b"mega65" => {
                if iface.map_or(true, |i| src.scope_id() == i) {
                    return Ok(src);
                }
            }
            Ok(_) => {}
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Timeout(
        "a MEGA65 on the network: turn on remote control with SHIFT+\u{a3} (the power light blinks; needs DIP switch 2)"
            .into(),
    ))
}

/// Index of a network interface given its name (`en0`) or its number.
pub fn interface_index(name: &str) -> Option<u32> {
    if let Ok(n) = name.parse::<u32>() {
        return Some(n);
    }
    #[cfg(unix)]
    {
        let c = std::ffi::CString::new(name).ok()?;
        // SAFETY: c is a valid NUL-terminated string for the duration of the call.
        let i = unsafe { libc::if_nametoindex(c.as_ptr()) };
        if i != 0 {
            return Some(i);
        }
    }
    None
}

/// Parse `fe80::1234%en0` (or `%14`) into an address on [`PORT`].
pub fn parse_peer(s: &str) -> Result<SocketAddrV6> {
    let (ip, scope) = match s.split_once('%') {
        Some((ip, ifc)) => {
            let idx = interface_index(ifc).ok_or_else(|| Error::Other(format!("unknown network interface '{ifc}'")))?;
            (ip, idx)
        }
        None => (s, 0),
    };
    let ip: Ipv6Addr = ip.parse().map_err(|_| Error::Other(format!("bad IPv6 address '{s}'")))?;
    Ok(SocketAddrV6::new(ip, PORT, 0, scope))
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

// ------------------------------------------------------------------ link

/// Where a packet keeps its sequence number.
#[derive(Clone, Copy)]
enum SeqAt {
    Offset(usize),
}

/// A UDP socket with sequence numbers, a send window and retransmission.
struct Link {
    sock: UdpSocket,
    peer: SocketAddr,
    seq: u16,
    srtt: Option<f64>,
    rttvar: f64,
    retransmits: u64,
    /// The last send that failed (see `send_raw`).
    send_error: Option<String>,
    /// Give up after this long without any matching reply.
    idle_timeout: Duration,
    buf: Vec<u8>,
}

struct Pending {
    pkt: Vec<u8>,
    sent: Option<Instant>,
    first_sent: Option<Instant>,
    resent: bool,
    done: bool,
}

impl Link {
    fn new(sock: UdpSocket, peer: SocketAddr) -> Self {
        Self { sock, peer, seq: 0, srtt: None, rttvar: 0.0, retransmits: 0, send_error: None, idle_timeout: Duration::from_secs(4), buf: vec![0; 2048] }
    }

    /// Retransmission timeout, TCP style, never below 40 ms (mega65_ftp uses 50).
    fn rto(&self) -> Duration {
        match self.srtt {
            None => Duration::from_millis(60),
            Some(s) => Duration::from_secs_f64((s + 4.0 * self.rttvar).clamp(0.040, 1.0)),
        }
    }

    fn sample(&mut self, rtt: Duration) {
        let r = rtt.as_secs_f64();
        match self.srtt {
            None => {
                self.srtt = Some(r);
                self.rttvar = r / 2.0;
            }
            Some(s) => {
                self.rttvar = 0.75 * self.rttvar + 0.25 * (s - r).abs();
                self.srtt = Some(0.875 * s + 0.125 * r);
            }
        }
    }

    /// Send a packet. "No route to host" and the like count as a lost packet:
    /// they happen while the MEGA65 resets and stops answering neighbour
    /// discovery, and the resend timer deals with them. The last such error is
    /// kept for the timeout message.
    fn send_raw(&mut self, pkt: &[u8], to: SocketAddr) -> Result<()> {
        use std::io::ErrorKind as K;
        loop {
            match self.sock.send_to(pkt, to) {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == K::WouldBlock => std::thread::sleep(Duration::from_micros(200)),
                Err(e)
                    if matches!(
                        e.kind(),
                        K::HostUnreachable | K::NetworkUnreachable | K::ConnectionRefused | K::AddrNotAvailable | K::NetworkDown
                    ) =>
                {
                    self.send_error = Some(e.to_string());
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Receive one packet from the peer, or `None` after `wait`.
    fn recv(&mut self, wait: Duration) -> Result<Option<usize>> {
        self.sock.set_read_timeout(Some(wait.max(Duration::from_micros(500))))?;
        loop {
            match self.sock.recv_from(&mut self.buf) {
                Ok((n, src)) => {
                    if src.ip() == self.peer.ip() && src.port() == self.peer.port() {
                        return Ok(Some(n));
                    }
                }
                Err(e) if is_timeout(&e) => return Ok(None),
                // Windows reports an ICMP "port unreachable" from an earlier send this way.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Send every packet in `pkts` (numbering them), at most `window` unanswered
    /// at a time, resending any that stays unanswered, until each has a reply
    /// for which `matches(request, reply)` holds. `on_reply(index, reply)` sees
    /// each accepted reply once.
    fn exchange(
        &mut self,
        pkts: Vec<Vec<u8>>,
        seq_at: SeqAt,
        window: usize,
        what: &str,
        matches: &dyn Fn(&[u8], &[u8]) -> bool,
        on_reply: &mut dyn FnMut(usize, &[u8]),
    ) -> Result<()> {
        let window = window.max(1);
        let mut reqs: Vec<Pending> = pkts
            .into_iter()
            .map(|mut pkt| {
                let SeqAt::Offset(o) = seq_at;
                pkt[o..o + 2].copy_from_slice(&self.seq.to_le_bytes());
                self.seq = self.seq.wrapping_add(1);
                Pending { pkt, sent: None, first_sent: None, resent: false, done: false }
            })
            .collect();
        let total = reqs.len();
        let mut done = 0;
        let mut next = 0; // first never-sent request
        let mut inflight = 0;
        let mut last_progress = Instant::now();
        while done < total {
            while inflight < window && next < total {
                self.send_raw(&reqs[next].pkt, self.peer)?;
                let now = Instant::now();
                reqs[next].sent = Some(now);
                reqs[next].first_sent = Some(now);
                inflight += 1;
                next += 1;
            }
            // Wait until the oldest unanswered request is due for resending.
            let rto = self.rto();
            let now = Instant::now();
            let due = reqs[..next]
                .iter()
                .filter(|r| !r.done)
                .filter_map(|r| r.sent)
                .map(|t| (t + rto).saturating_duration_since(now))
                .min()
                .unwrap_or(Duration::from_millis(1));
            if let Some(n) = self.recv(due)? {
                let reply = self.buf[..n].to_vec();
                if let Some(i) = (0..next).find(|&i| !reqs[i].done && matches(&reqs[i].pkt, &reply)) {
                    reqs[i].done = true;
                    done += 1;
                    inflight -= 1;
                    last_progress = Instant::now();
                    if !reqs[i].resent {
                        if let Some(t) = reqs[i].first_sent {
                            self.sample(t.elapsed());
                        }
                    }
                    on_reply(i, &reply);
                }
                continue;
            }
            let now = Instant::now();
            if now.duration_since(last_progress) > self.idle_timeout {
                let why = match &self.send_error {
                    Some(e) => format!("; sending failed: {e}. On a Mac, check that MEGA65 Studio or Terminal is allowed under System Settings > Privacy & Security > Local Network"),
                    None => String::new(),
                };
                return Err(Error::Timeout(format!("{what} (no reply from the MEGA65 for {:?}{why})", self.idle_timeout)));
            }
            let rto = self.rto();
            for r in reqs[..next].iter_mut().filter(|r| !r.done) {
                if r.sent.map_or(false, |t| now.duration_since(t) >= rto) {
                    self.send_raw(&r.pkt, self.peer)?;
                    r.sent = Some(Instant::now());
                    r.resent = true;
                    self.retransmits += 1;
                }
            }
        }
        Ok(())
    }

    fn single(&mut self, what: &str, req: Vec<u8>, matches: &dyn Fn(&[u8], &[u8]) -> bool) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.exchange(vec![req], SeqAt::Offset(4), 1, what, matches, &mut |_, r| out = r.to_vec())?;
        Ok(out)
    }
}

fn mreq(op: u8, extra: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(7 + extra.len());
    p.extend_from_slice(MREQ);
    p.extend_from_slice(&[0, 0, op]);
    p.extend_from_slice(extra);
    p
}

fn is_reply(r: &[u8], op: u8) -> bool {
    r.len() >= 7 && &r[..4] == MRSP && r[6] == op
}

// --------------------------------------------------------------- session

/// How to reach the MEGA65.
#[derive(Clone, Debug)]
pub struct EthOptions {
    /// The MEGA65's address (from [`discover`] or the user).
    pub peer: SocketAddr,
    /// Where to send the wake-up packet: `ff02::1` on the MEGA65's interface.
    pub trigger: SocketAddr,
    /// Requests in flight at once; `None` picks by hardware model.
    pub window: Option<usize>,
    /// Local UDP port; `None` = [`LOCAL_PORT`], falling back to any free port.
    pub local_port: Option<u16>,
    /// Use [`REMOTESD_ETH_LIGHT_PRG`] instead of the official helper.
    pub light_check: bool,
}

impl EthOptions {
    pub fn for_peer(peer: SocketAddrV6) -> Self {
        let trigger = SocketAddrV6::new("ff02::1".parse().unwrap(), PORT, 0, peer.scope_id());
        Self { peer: SocketAddr::V6(peer), trigger: SocketAddr::V6(trigger), window: None, local_port: None, light_check: false }
    }
}

/// Transfer statistics for the user.
#[derive(Clone, Copy, Debug, Default)]
pub struct EthStats {
    pub window: usize,
    pub model: u8,
    pub retransmits: u64,
    pub srtt_ms: f64,
}

/// The SD card through the `remotesd_eth` helper, over Ethernet.
pub struct EthSd {
    link: Link,
    pending: BTreeMap<u32, Vec<u8>>,
    window: usize,
    /// The helper's current write batch counter (it starts at $FF).
    counter: u8,
    model: u8,
}

/// Window for a hardware model id ($D629). The big-FPGA boards have the
/// larger Ethernet receive buffers.
pub fn default_window(model: u8) -> usize {
    match model {
        0x01 | 0x03..=0x06 | 0x21 => 28,
        _ => 3,
    }
}

impl EthSd {
    fn socket(opts: &EthOptions) -> Result<UdpSocket> {
        let any: SocketAddr = match opts.peer {
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
        };
        let port = opts.local_port.unwrap_or(LOCAL_PORT);
        let mut a = any;
        a.set_port(port);
        match UdpSocket::bind(a) {
            Ok(s) => Ok(s),
            Err(_) if opts.local_port.is_none() => Ok(UdpSocket::bind(any)?),
            Err(e) => Err(e.into()),
        }
    }

    /// Wake the MEGA65 (it must be in remote-control mode), upload the helper
    /// and start it. This resets the MEGA65: whatever was in memory is lost.
    pub fn start(opts: &EthOptions) -> Result<Self> {
        let sock = Self::socket(opts)?;
        let mut link = Link::new(sock, opts.peer);

        // Ethernet "key code" $8000 traps into the Hypervisor, which loads ETHLOAD.M65.
        // The magic is $65 'G' 'S' "KEYCODE" then the key code, little-endian.
        let mut trigger = [0u8; 128];
        let magic: [u8; 12] = [0x65, b'G', b'S', b'K', b'E', b'Y', b'C', b'O', b'D', b'E', 0x00, 0x80];
        trigger[0x24..0x24 + 12].copy_from_slice(&magic);
        link.send_raw(&trigger, opts.trigger)?;
        std::thread::sleep(Duration::from_millis(10));

        // Ping the loader until it answers.
        link.idle_timeout = Duration::from_secs(3);
        let mut echo = ETHLET_ECHO.to_vec();
        echo.resize(SINGLE_LEN, 0);
        link.exchange(vec![echo], SeqAt::Offset(SINGLE_SEQ), 1, "the Ethernet loader", &|_, r| r.len() == SINGLE_LEN, &mut |_, _| {})
            .map_err(|_| {
                Error::Timeout(
                    "the MEGA65's Ethernet loader: is remote control on (SHIFT+\u{a3}, blinking light) and ETHLOAD.M65 in the SD card's root?"
                        .into(),
                )
            })?;

        // Upload the helper to $0801 in 1 KB packets.
        link.idle_timeout = Duration::from_secs(4);
        let prg = if opts.light_check { REMOTESD_ETH_LIGHT_PRG } else { REMOTESD_ETH_PRG };
        let body = &prg[2..];
        let mut pkts = Vec::new();
        for (i, chunk) in body.chunks(1024).enumerate() {
            let addr = 0x0801u32 + (i * 1024) as u32;
            let mut p = ETHLET_DMA_LOAD.to_vec();
            p.resize(DMA_LOAD_LEN, 0);
            p[DMA_ROM_WRITE_ENABLE] = 0;
            p[DMA_DEST_ADDRESS] = addr as u8;
            p[DMA_DEST_ADDRESS + 1] = (addr >> 8) as u8;
            p[DMA_DEST_BANK] = ((addr >> 16) & 0x0f) as u8;
            p[DMA_DEST_MB] = (addr >> 20) as u8;
            p[DMA_BYTE_COUNT..DMA_BYTE_COUNT + 2].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
            p[DMA_DATA..DMA_DATA + chunk.len()].copy_from_slice(chunk);
            pkts.push(p);
        }
        link.exchange(pkts, SeqAt::Offset(DMA_SEQ), 4, "helper upload", &|q, r| q == r, &mut |_, _| {})?;

        // Reset to C64 mode and RUN it.
        let mut done = ETHLET_ALL_DONE_BASIC2.to_vec();
        done.resize(SINGLE_LEN, 0);
        done[BASIC2_DATA_END] = 0x01;
        done[BASIC2_DATA_END + 1] = 0x08;
        done[BASIC2_DO_RUN] = 1;
        done[BASIC2_CART_SIGNATURE] = 0;
        link.exchange(vec![done], SeqAt::Offset(SINGLE_SEQ), 1, "starting the helper", &|_, r| r.len() == SINGLE_LEN, &mut |_, _| {})?;

        let mut me = Self { link, pending: BTreeMap::new(), window: 1, counter: 0xff, model: 0 };
        me.link.idle_timeout = Duration::from_secs(6);
        me.hello()?;
        me.finish_setup(opts)?;
        Ok(me)
    }

    /// Talk to a helper an earlier run left running (`counter` = its write
    /// batch counter then). Needs the same local port as before: the helper
    /// only answers the port that said hello first. (It ignores a second
    /// hello from that port, so a memory read is the probe.)
    pub fn attach(opts: &EthOptions, counter: u8) -> Result<Self> {
        let sock = Self::socket(opts)?;
        let mut me = Self { link: Link::new(sock, opts.peer), pending: BTreeMap::new(), window: 1, counter, model: 0 };
        me.link.idle_timeout = Duration::from_millis(1500);
        me.finish_setup(opts)?;
        Ok(me)
    }

    fn hello(&mut self) -> Result<()> {
        self.link.single("the SD helper to start", mreq(OP_HELLO, &[]), &|_, r| r.len() == 7 && is_reply(r, OP_HELLO))?;
        Ok(())
    }

    fn finish_setup(&mut self, opts: &EthOptions) -> Result<()> {
        self.model = self.read_memory(0xffd3629, 1)?[0];
        self.window = opts.window.unwrap_or_else(|| default_window(self.model)).clamp(1, MAX_BATCH);
        self.link.idle_timeout = Duration::from_secs(4);
        // Count only the transfer's resends, not the waiting for things to start.
        self.link.retransmits = 0;
        Ok(())
    }

    /// Read up to 256 bytes of MEGA65 memory (28-bit address).
    pub fn read_memory(&mut self, addr: u32, len: usize) -> Result<Vec<u8>> {
        let len = len.clamp(1, 256);
        let mut extra = vec![(len - 1) as u8];
        extra.extend_from_slice(&addr.to_le_bytes());
        let r = self.link.single("a memory read", mreq(OP_READ_MEM, &extra), &|q, r| {
            r.len() >= 12 && is_reply(r, OP_READ_MEM) && r[7..12] == q[7..12]
        })?;
        if r.len() < 12 + len {
            return Err(Error::Protocol("short memory read reply".into()));
        }
        Ok(r[12..12 + len].to_vec())
    }

    pub fn stats(&self) -> EthStats {
        EthStats { window: self.window, model: self.model, retransmits: self.link.retransmits, srtt_ms: self.link.srtt.unwrap_or(0.0) * 1000.0 }
    }

    /// The helper's write batch counter, for a later [`EthSd::attach`].
    pub fn counter(&self) -> u8 {
        self.counter
    }

    pub fn local_port(&self) -> Option<u16> {
        self.link.sock.local_addr().ok().map(|a| a.port())
    }

    /// Ask the Hypervisor to mount a disk image from the SD card root.
    pub fn mount(&mut self, name: &str) -> Result<()> {
        self.flush()?;
        let mut extra: Vec<u8> = name.bytes().take(63).map(|b| if b.is_ascii_alphabetic() { b ^ 0x20 } else { b }).collect();
        extra.push(0);
        let r = self.link.single("the mount request", mreq(OP_MOUNT, &extra), &|q, r| {
            r.len() == 8 && is_reply(r, OP_MOUNT) && r[4..6] == q[4..6]
        })?;
        if r[7] != 0 {
            return Err(Error::Other(format!("the Hypervisor could not mount {name} (status {})", r[7])));
        }
        Ok(())
    }

    /// Stop the helper; it resets the MEGA65.
    pub fn quit(&mut self) -> Result<()> {
        self.flush()?;
        // The helper resets the machine right after answering, so a lost
        // answer is never repeated: a quiet second means it has gone.
        self.link.idle_timeout = Duration::from_millis(1200);
        match self.link.single("the quit request", mreq(OP_QUIT, &[]), &|_, r| r.len() == 7 && is_reply(r, OP_QUIT)) {
            Ok(_) | Err(Error::Timeout(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Read `n` (≤ 128) consecutive sectors with one request; returns what arrived.
    fn read_batch(&mut self, first: u32, n: usize, out: &mut BTreeMap<u32, Vec<u8>>) -> Result<bool> {
        let mut extra = vec![(n - 1) as u8, 0];
        extra.extend_from_slice(&first.to_le_bytes());
        let mut pkt = mreq(OP_READ, &extra);
        pkt[4..6].copy_from_slice(&self.link.seq.to_le_bytes());
        self.link.seq = self.link.seq.wrapping_add(n as u16);
        let sent = Instant::now();
        self.link.send_raw(&pkt, self.link.peer)?;
        let mut got = 0;
        let mut last = Instant::now();
        // The helper streams the sectors as fast as the card reads them. Stop
        // when all are in, or when it has gone quiet (it has finished the batch).
        while got < n {
            let quiet = if got == 0 { self.link.rto() * 3 } else { (self.link.rto() * 2).max(Duration::from_millis(60)) };
            let gap = quiet.saturating_sub(last.elapsed());
            if gap.is_zero() {
                break;
            }
            if let Some(len) = self.link.recv(gap)? {
                let r = self.link.buf[..len].to_vec();
                let r = &r[..];
                if len == 13 + SECTOR && is_reply(r, OP_READ) {
                    let s = u32::from_le_bytes([r[9], r[10], r[11], r[12]]);
                    if s >= first && s < first + n as u32 && !out.contains_key(&s) {
                        if got == 0 {
                            self.link.sample(sent.elapsed());
                        }
                        out.insert(s, r[13..].to_vec());
                        got += 1;
                        last = Instant::now();
                    }
                }
            }
        }
        Ok(got == n)
    }

    /// Write one run of consecutive sectors: a helper batch if 2 or more.
    fn write_run(&mut self, first: u32, data: &[&Vec<u8>]) -> Result<()> {
        let n = data.len();
        let (counter, size) = if n >= 2 {
            self.counter = self.counter.wrapping_add(1);
            (self.counter, (n - 1) as u8)
        } else {
            // Single writes keep the current counter (an older one is fatal to the helper).
            (self.counter, 0)
        };
        let pkts: Vec<Vec<u8>> = data
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let mut extra = vec![counter, size, if n >= 2 { i as u8 } else { 0 }];
                extra.extend_from_slice(&first.to_le_bytes());
                extra.extend_from_slice(d);
                mreq(OP_WRITE, &extra)
            })
            .collect();
        let window = self.window;
        self.link.exchange(
            pkts,
            SeqAt::Offset(4),
            window,
            "an SD card write",
            &|q, r| r.len() == 14 && is_reply(r, OP_WRITE) && r[7..14] == q[7..14],
            &mut |_, _| {},
        )
    }

    fn write_singles(&mut self, items: &[(u32, &Vec<u8>)]) -> Result<()> {
        let counter = self.counter;
        let pkts: Vec<Vec<u8>> = items
            .iter()
            .map(|(s, d)| {
                let mut extra = vec![counter, 0, 0];
                extra.extend_from_slice(&s.to_le_bytes());
                extra.extend_from_slice(d);
                mreq(OP_WRITE, &extra)
            })
            .collect();
        let window = self.window;
        self.link.exchange(
            pkts,
            SeqAt::Offset(4),
            window,
            "an SD card write",
            &|q, r| r.len() == 14 && is_reply(r, OP_WRITE) && r[7..14] == q[7..14],
            &mut |_, _| {},
        )
    }
}

impl BlockDevice for EthSd {
    fn read_sectors(&mut self, first: u32, count: usize) -> Result<Vec<u8>> {
        self.flush()?;
        let mut got: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        let end = first + count as u32;
        let mut s = first;
        while s < end {
            let n = ((end - s) as usize).min(MAX_BATCH);
            self.read_batch(s, n, &mut got)?;
            s += n as u32;
        }
        // Ask again for anything lost on the way, a run at a time.
        let mut tries = 0;
        loop {
            let missing: Vec<u32> = (first..end).filter(|s| !got.contains_key(s)).collect();
            if missing.is_empty() {
                break;
            }
            tries += 1;
            if tries > 20 {
                return Err(Error::Timeout(format!("SD sector {} (no reply from the MEGA65)", missing[0])));
            }
            let start = missing[0];
            let mut n = 1;
            while n < missing.len() && n < MAX_BATCH && missing[n] == start + n as u32 {
                n += 1;
            }
            self.link.retransmits += 1;
            if self.read_batch(start, n, &mut got)? {
                tries = 0;
            }
        }
        let mut out = Vec::with_capacity(count * SECTOR);
        for s in first..end {
            out.extend_from_slice(&got[&s]);
        }
        Ok(out)
    }

    fn write_sector(&mut self, sector: u32, data: &[u8]) -> Result<()> {
        let mut buf = data.to_vec();
        buf.resize(SECTOR, 0);
        self.pending.insert(sector, buf);
        if self.pending.len() >= MAX_BATCH {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let writes = std::mem::take(&mut self.pending);
        let entries: Vec<(u32, &Vec<u8>)> = writes.iter().map(|(s, d)| (*s, d)).collect();
        let mut singles: Vec<(u32, &Vec<u8>)> = Vec::new();
        let mut i = 0;
        while i < entries.len() {
            let mut run = 1;
            while i + run < entries.len() && run < MAX_BATCH && entries[i + run].0 == entries[i].0 + run as u32 {
                run += 1;
            }
            if run >= 2 {
                if !singles.is_empty() {
                    self.write_singles(&std::mem::take(&mut singles))?;
                }
                let data: Vec<&Vec<u8>> = entries[i..i + run].iter().map(|e| e.1).collect();
                self.write_run(entries[i].0, &data)?;
            } else {
                singles.push(entries[i]);
            }
            i += run;
        }
        if !singles.is_empty() {
            self.write_singles(&singles)?;
        }
        Ok(())
    }

    fn preferred_batch(&self) -> usize {
        MAX_BATCH
    }

    fn close(&mut self) -> Result<()> {
        self.flush()
    }
}

#[cfg(test)]
mod tests {
    //! A pretend MEGA65 on localhost: the Ethernet loader, then the helper,
    //! dropping some packets in both directions.
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        mem: HashMap<u32, u8>,
        disk: HashMap<u32, Vec<u8>>,
        helper: bool,
        counter: u8,
        batch: Option<(u8, u32, Vec<Option<Vec<u8>>>)>,
        quit: bool,
        rx: u64,
        tx: u64,
        writes: u64,
    }

    fn spawn(drop_every: u64) -> (SocketAddr, Arc<Mutex<Fake>>) {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        let state = Arc::new(Mutex::new(Fake { counter: 0xff, ..Default::default() }));
        let st = state.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            while let Ok((n, src)) = sock.recv_from(&mut buf) {
                let p = buf[..n].to_vec();
                let mut f = st.lock().unwrap();
                f.rx += 1;
                if drop_every > 0 && f.rx % drop_every == 0 {
                    continue;
                }
                let mut replies: Vec<Vec<u8>> = Vec::new();
                if !f.helper {
                    if n == 128 {
                        // wake-up packet
                    } else if n == SINGLE_LEN && p[..4] == ETHLET_ALL_DONE_BASIC2[..4] && p[BASIC2_DO_RUN] == 1 {
                        replies.push(p.clone());
                        f.helper = true;
                    } else if n == SINGLE_LEN {
                        replies.push(p.clone());
                    } else if n == DMA_LOAD_LEN {
                        let a = p[DMA_DEST_ADDRESS] as u32
                            | (p[DMA_DEST_ADDRESS + 1] as u32) << 8
                            | (p[DMA_DEST_BANK] as u32 & 0xf) << 16
                            | (p[DMA_DEST_MB] as u32) << 20;
                        let len = u16::from_le_bytes([p[DMA_BYTE_COUNT], p[DMA_BYTE_COUNT + 1]]) as usize;
                        for i in 0..len {
                            f.mem.insert(a + i as u32, p[DMA_DATA + i]);
                        }
                        replies.push(p.clone());
                    }
                } else if n >= 7 && &p[..4] == MREQ {
                    let mut head = p[..7].to_vec();
                    head[..4].copy_from_slice(MRSP);
                    match p[6] {
                        OP_HELLO | OP_QUIT => {
                            if p[6] == OP_QUIT {
                                f.quit = true;
                            }
                            replies.push(head);
                        }
                        OP_READ_MEM => {
                            let mut r = p[..12].to_vec();
                            r[..4].copy_from_slice(MRSP);
                            let a = u32::from_le_bytes([p[8], p[9], p[10], p[11]]);
                            for i in 0..=p[7] as u32 {
                                r.push(if a + i == 0xffd3629 { 6 } else { 0 });
                            }
                            replies.push(r);
                        }
                        OP_READ => {
                            let first = u32::from_le_bytes([p[9], p[10], p[11], p[12]]);
                            let mut seq = u16::from_le_bytes([p[4], p[5]]);
                            for s in first..=first + p[7] as u32 {
                                let mut r = p[..13].to_vec();
                                r[..4].copy_from_slice(MRSP);
                                r[4..6].copy_from_slice(&seq.to_le_bytes());
                                r[7] = 0;
                                r[9..13].copy_from_slice(&s.to_le_bytes());
                                r.extend(f.disk.get(&s).cloned().unwrap_or_else(|| vec![0; SECTOR]));
                                replies.push(r);
                                seq = seq.wrapping_add(1);
                            }
                        }
                        OP_WRITE => {
                            assert_eq!(n, 526);
                            let (ctr, size, slot) = (p[7], p[8], p[9]);
                            let start = u32::from_le_bytes([p[10], p[11], p[12], p[13]]);
                            let data = p[14..].to_vec();
                            if size == 0 {
                                assert!(f.batch.is_none(), "single/multi write conflict");
                                let behind = f.counter.wrapping_sub(ctr);
                                assert!(behind == 0 || behind >= 0x80, "outdated batch counter");
                                f.counter = ctr;
                                f.disk.insert(start + slot as u32, data);
                                f.writes += 1;
                            } else {
                                assert!(size >= 1 && size < 128, "batch size out of bounds");
                                if f.batch.is_none() && ctr != f.counter {
                                    f.counter = ctr;
                                    f.batch = Some((ctr, start, vec![None; size as usize + 1]));
                                }
                                let mut finished = false;
                                if let Some((bc, bs, slots)) = f.batch.as_mut() {
                                    if *bc == ctr {
                                        assert_eq!(*bs, start);
                                        if let Some(old) = &slots[slot as usize] {
                                            assert_eq!(old, &data, "duplicate packet with different data");
                                        }
                                        slots[slot as usize] = Some(data);
                                        finished = slots.iter().all(|s| s.is_some());
                                    }
                                }
                                if finished {
                                    let (_, bs, slots) = f.batch.take().unwrap();
                                    for (i, d) in slots.into_iter().enumerate() {
                                        f.disk.insert(bs + i as u32, d.unwrap());
                                        f.writes += 1;
                                    }
                                }
                            }
                            let mut r = p[..14].to_vec();
                            r[..4].copy_from_slice(MRSP);
                            replies.push(r);
                        }
                        _ => {}
                    }
                }
                for r in replies {
                    f.tx += 1;
                    if drop_every > 0 && f.tx % (drop_every + 2) == 0 {
                        continue;
                    }
                    let _ = sock.send_to(&r, src);
                }
                if f.quit {
                    break;
                }
            }
        });
        (addr, state)
    }

    fn opts(addr: SocketAddr) -> EthOptions {
        EthOptions { peer: addr, trigger: addr, window: None, local_port: Some(0), light_check: false }
    }

    fn pattern(s: u32) -> Vec<u8> {
        (0..SECTOR).map(|i| (i as u32 * 7 + s * 13) as u8).collect()
    }

    fn roundtrip(drop_every: u64) {
        let (addr, state) = spawn(drop_every);
        let mut sd = EthSd::start(&opts(addr)).unwrap();
        {
            let f = state.lock().unwrap();
            let body = &REMOTESD_ETH_PRG[2..];
            for (i, b) in body.iter().enumerate() {
                assert_eq!(f.mem.get(&(0x0801 + i as u32)), Some(b), "helper byte {i}");
            }
        }
        assert_eq!(sd.stats().model, 6);
        assert_eq!(sd.stats().window, 28);
        // A long run (crosses batches), scattered singles, then a short run.
        for s in 1000..1300 {
            sd.write_sector(s, &pattern(s)).unwrap();
        }
        for s in [5, 77, 2000, 9] {
            sd.write_sector(s, &pattern(s)).unwrap();
        }
        sd.flush().unwrap();
        for s in 50..53 {
            sd.write_sector(s, &pattern(s)).unwrap();
        }
        sd.flush().unwrap();
        let back = sd.read_sectors(990, 320).unwrap();
        for (i, chunk) in back.chunks(SECTOR).enumerate() {
            let s = 990 + i as u32;
            if (1000..1300).contains(&s) {
                assert_eq!(chunk, &pattern(s)[..], "sector {s}");
            } else {
                assert!(chunk.iter().all(|&b| b == 0), "sector {s}");
            }
        }
        assert_eq!(sd.read_sectors(77, 1).unwrap(), pattern(77));
        assert_eq!(sd.read_sectors(50, 3).unwrap()[SECTOR..2 * SECTOR], pattern(51)[..]);
        if drop_every > 0 {
            assert!(sd.stats().retransmits > 0);
        }
        // A later run picks up the helper left running (--keep).
        let (counter, port) = (sd.counter(), sd.local_port().unwrap());
        drop(sd);
        let mut o = opts(addr);
        o.local_port = Some(port);
        let mut sd = EthSd::attach(&o, counter).unwrap();
        for s in 3000..3010 {
            sd.write_sector(s, &pattern(s)).unwrap();
        }
        sd.flush().unwrap();
        assert_eq!(sd.read_sectors(3004, 1).unwrap(), pattern(3004));
        sd.quit().unwrap();
        assert!(state.lock().unwrap().quit);
    }

    #[test]
    fn roundtrip_clean() {
        roundtrip(0);
    }

    #[test]
    fn roundtrip_with_losses() {
        roundtrip(9);
    }

    #[test]
    fn parses_peer() {
        let p = parse_peer("fe80::18f6:35ff:fe6b:801f%3").unwrap();
        assert_eq!(p.scope_id(), 3);
        assert_eq!(p.port(), PORT);
    }
}
