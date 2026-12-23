//! The CSI source: nl80211 **vendor event** consumption over generic netlink.
//!
//! This is the one place `csid` talks to the kernel on the hot path, and the
//! reason the daemon exists at all — it replaces the upstream `iaxcsi` reader.
//!
//! ## How delivery actually works
//!
//! CSI is **not** broadcast on a multicast group. The driver
//! (`iwl_mvm_send_csi_event`) sends each event *unicast* to a single registered
//! netlink portid:
//!
//! ```text
//!  1. userspace sends NL80211_CMD_VENDOR                    ─┐  registration
//!       vendor_id = INTEL_OUI, subcmd = CSI_EVENT            │
//!  2. iwl_mvm_vendor_csi_register() records the sender's     │
//!       portid in mvm->csi_portid                           ─┘
//!  3. every CSI event → cfg80211_vendor_event_alloc_ucast(…, csi_portid, …)
//! ```
//!
//! Two consequences shape this module: the registration **must be sent from the
//! very socket that will receive** (the portid is the socket's), and there is
//! exactly **one CSI consumer per node** — `csid` owns that registration for the
//! session's lifetime.
//!
//! The event carries the header and matrix as attributes nested inside
//! `NL80211_ATTR_VENDOR_DATA`.
//!
//! Implemented on raw `AF_NETLINK` sockets rather than a netlink crate: the
//! protocol surface used here is small (resolve one family, send one command,
//! walk attributes) and every byte on the hot path stays explicit and auditable.

use anyhow::Result;

/// One CSI vendor event: the driver's fixed header blob plus the CSI matrix
/// blob, exactly as the kernel delivered them.
#[derive(Debug, Clone)]
pub struct RawCsiMessage {
    /// Driver header (272 bytes on iax/AX210).
    pub hdr: Vec<u8>,
    /// Interleaved `i16` I/Q CSI matrix.
    pub csi: Vec<u8>,
    /// Host wallclock stamped at delivery (the NTP-disciplined anchor).
    pub unix_ts_ns: u64,
}

/// A polling source of CSI messages, consumed on a dedicated thread.
pub trait CsiSource: Send {
    /// Wait up to an internal poll interval for the next CSI message.
    ///
    /// Returns `Ok(None)` when nothing arrived in that window — the caller uses
    /// those gaps to observe the stop flag, so a session always tears down
    /// promptly even on a silent channel.
    fn recv(&mut self) -> Result<Option<RawCsiMessage>>;

    /// What the kernel dropped before this source could read it.
    ///
    /// A source that cannot lose a message (a test double) keeps the default.
    fn stats(&mut self) -> SourceStats {
        SourceStats::default()
    }
}

/// Loss between the driver and this process, as the kernel accounts for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceStats {
    /// The receive buffer the kernel granted, in its own bookkeeping bytes.
    /// Linux doubles the requested value to cover `sk_buff` overhead, so a
    /// request of 8 MiB that was honoured reads back as 16 MiB.
    pub buffer_bytes: u64,
    /// Overflow EPISODES: how many times `recv` returned `ENOBUFS`.
    pub overflows: u64,
    /// Messages the kernel dropped on this socket (`sk_drops`).
    ///
    /// Not the same number as `overflows`. After one overflow netlink marks the
    /// socket congested and refuses every message until the reader has drained
    /// the queue to empty (`netlink_attachskb`, `netlink_rcv_wake`), so one
    /// episode costs as many messages as arrive during the drain.
    pub lost: u64,
}

#[cfg(target_os = "linux")]
pub use linux::{open, set_country};
/// Shared with the packet sockets of [`crate::rawsock`], which have the same
/// two needs: a buffer the kernel does not silently cap, and a drop counter.
#[cfg(target_os = "linux")]
pub(crate) use linux::{set_receive_buffer, socket_drops};

#[cfg(not(target_os = "linux"))]
pub use portable::{open, set_country};

/// Non-Linux builds keep the whole daemon compiling (config, sinks, export,
/// CLI are all portable) but cannot capture — netlink is Linux-only.
#[cfg(not(target_os = "linux"))]
mod portable {
    use super::*;
    use crate::config::DriverConfig;

    /// Always fails: capture requires Linux.
    pub fn open(_driver: &DriverConfig, _wiphy: u32) -> Result<Box<dyn CsiSource>> {
        anyhow::bail!(
            "CSI capture requires Linux (nl80211 vendor events over netlink); \
             this build is for development only"
        )
    }

    /// Always fails: the vendor command requires Linux.
    pub fn set_country(_driver: &DriverConfig, _iface: &str, _alpha2: &str) -> Result<()> {
        anyhow::bail!("setting the firmware country requires Linux (nl80211 vendor command)")
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::config::DriverConfig;
    use crate::util::now_unix_ns;
    use std::io;
    use std::os::unix::io::RawFd;

    // -- generic netlink ------------------------------------------------------
    const GENL_ID_CTRL: u16 = 16;
    const CTRL_CMD_GETFAMILY: u8 = 3;
    const CTRL_ATTR_FAMILY_ID: u16 = 1;
    const CTRL_ATTR_FAMILY_NAME: u16 = 2;

    const NLM_F_REQUEST: u16 = 0x01;
    const NLM_F_ACK: u16 = 0x04;
    const NLMSG_ERROR: u16 = 0x02;
    const NLMSG_DONE: u16 = 0x03;

    // -- nl80211 (values computed from the target's uapi/linux/nl80211.h) -----
    const NL80211_CMD_VENDOR: u8 = 103;
    const NL80211_ATTR_WIPHY: u16 = 1;
    const NL80211_ATTR_IFINDEX: u16 = 3;
    const NL80211_ATTR_VENDOR_ID: u16 = 195;
    const NL80211_ATTR_VENDOR_SUBCMD: u16 = 196;
    const NL80211_ATTR_VENDOR_DATA: u16 = 197;

    const NLA_TYPE_MASK: u16 = 0x3fff;
    const NLA_F_NESTED: u16 = 0x8000;

    // -- iwlmvm vendor ABI (`iwl-vendor-cmd.h` of the iax tree) ---------------
    /// "set a new mcc regulatory information". The driver refuses it with
    /// `EOPNOTSUPP` unless LAR is enabled (`lar_disable=0`, iax patch 0024).
    const IWL_MVM_VENDOR_CMD_SET_COUNTRY: u32 = 0x08;
    const IWL_MVM_VENDOR_ATTR_COUNTRY: u16 = 0x07;

    const NLMSG_HDR_LEN: usize = 16;
    const GENL_HDR_LEN: usize = 4;

    /// Receive buffer: sized well above the largest CSI message (1992 tones ×
    /// 4 chains × 4 bytes ≈ 32 KB) so a single `recv` never truncates.
    const RECV_BUF: usize = 256 * 1024;

    /// Socket receive buffer. This is the shock absorber that lets the RX
    /// thread hand off without the kernel dropping events during a scheduling
    /// hiccup (measured p99.9 delivery stall: 5.4 ms).
    ///
    /// Requested with `SO_RCVBUFFORCE`, because a plain `SO_RCVBUF` is silently
    /// capped at `net.core.rmem_max`.
    const SO_RCVBUF_BYTES: libc::c_int = 8 * 1024 * 1024;

    /// `SO_MEMINFO` (Linux 4.12): an array of `u32` socket counters.
    const SO_MEMINFO: libc::c_int = 55;
    /// Index of `SK_MEMINFO_DROPS` in that array, and the array's length.
    const SK_MEMINFO_DROPS: usize = 8;
    const SK_MEMINFO_VARS: usize = 9;

    /// Ask for a receive buffer of `want` bytes and return what was granted, in
    /// the kernel's doubled bookkeeping bytes.
    ///
    /// `SO_RCVBUFFORCE` ignores `rmem_max` and needs `CAP_NET_ADMIN`, which the
    /// `csid@` unit grants. Without it the plain option is the fallback, and
    /// the value read back says how much of the request survived.
    pub(crate) fn set_receive_buffer(fd: RawFd, want: libc::c_int) -> io::Result<u64> {
        let set = |opt: libc::c_int| unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                &want as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set(libc::SO_RCVBUFFORCE) != 0 && set(libc::SO_RCVBUF) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut got: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                &mut got as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(got.max(0) as u64)
    }

    /// Messages the kernel has dropped on `fd` since it was opened, or `None`
    /// where the kernel cannot say.
    pub(crate) fn socket_drops(fd: RawFd) -> Option<u64> {
        let mut info = [0u32; SK_MEMINFO_VARS];
        let mut len = std::mem::size_of_val(&info) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                SO_MEMINFO,
                info.as_mut_ptr() as *mut libc::c_void,
                &mut len,
            )
        };
        let read = len as usize / std::mem::size_of::<u32>();
        (rc == 0 && read > SK_MEMINFO_DROPS).then(|| u64::from(info[SK_MEMINFO_DROPS]))
    }

    /// One `recv`. `Ok(None)` on poll timeout (`SO_RCVTIMEO` expiry).
    ///
    /// `ENOBUFS` is not a broken socket. It is the kernel saying, once, that
    /// messages were dropped because the buffer was full. The messages already
    /// queued are intact and the next `recv` returns them, so the episode is
    /// counted and the read goes on. Ending the session here would turn a gap
    /// of milliseconds into the loss of every remaining hour.
    pub(super) fn recv_into(
        fd: RawFd,
        buf: &mut [u8],
        overflows: &mut u64,
    ) -> Result<Option<usize>> {
        loop {
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
            if n >= 0 {
                return Ok(Some(n as usize));
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOBUFS) {
                *overflows += 1;
                continue;
            }
            match e.kind() {
                io::ErrorKind::Interrupted => continue, // EINTR: retry
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => return Ok(None),
                _ => anyhow::bail!("netlink recv: {e}"),
            }
        }
    }

    /// How long `recv` waits before returning `Ok(None)` so the capture thread
    /// can check its stop flag.
    const RECV_TIMEOUT_MS: i64 = 250;

    #[inline]
    fn nla_align(len: usize) -> usize {
        (len + 3) & !3
    }

    /// Iterate a netlink attribute stream, yielding `(type, payload)`.
    fn iter_attrs(mut buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
        std::iter::from_fn(move || {
            if buf.len() < 4 {
                return None;
            }
            let len = u16::from_ne_bytes([buf[0], buf[1]]) as usize;
            let ty = u16::from_ne_bytes([buf[2], buf[3]]) & NLA_TYPE_MASK;
            if len < 4 || len > buf.len() {
                return None;
            }
            let payload = &buf[4..len];
            let advance = nla_align(len).min(buf.len());
            buf = &buf[advance..];
            Some((ty, payload))
        })
    }

    fn push_attr(out: &mut Vec<u8>, ty: u16, payload: &[u8]) {
        let len = 4 + payload.len();
        out.extend_from_slice(&(len as u16).to_ne_bytes());
        out.extend_from_slice(&ty.to_ne_bytes());
        out.extend_from_slice(payload);
        out.resize(nla_align(out.len()), 0);
    }

    fn push_u32(out: &mut Vec<u8>, ty: u16, value: u32) {
        push_attr(out, ty, &value.to_ne_bytes());
    }

    /// Build `nlmsghdr + genlmsghdr + payload`.
    fn build_message(ty: u16, flags: u16, seq: u32, cmd: u8, payload: &[u8]) -> Vec<u8> {
        let total = NLMSG_HDR_LEN + GENL_HDR_LEN + payload.len();
        let mut m = Vec::with_capacity(total);
        m.extend_from_slice(&(total as u32).to_ne_bytes());
        m.extend_from_slice(&ty.to_ne_bytes());
        m.extend_from_slice(&flags.to_ne_bytes());
        m.extend_from_slice(&seq.to_ne_bytes());
        m.extend_from_slice(&0u32.to_ne_bytes()); // pid: kernel fills in
        m.push(cmd);
        m.push(1); // genl version
        m.extend_from_slice(&0u16.to_ne_bytes()); // reserved
        m.extend_from_slice(payload);
        m
    }

    /// The netlink socket, the resolved nl80211 family id, and the driver ABI.
    pub struct NetlinkSource {
        fd: RawFd,
        family_id: u16,
        driver: DriverConfig,
        buf: Vec<u8>,
        stats: SourceStats,
    }

    impl NetlinkSource {
        /// Open the socket and resolve `nl80211`. Registers nothing.
        fn connect(driver: &DriverConfig) -> Result<Self> {
            let fd = unsafe {
                libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    libc::NETLINK_GENERIC,
                )
            };
            if fd < 0 {
                anyhow::bail!(
                    "opening AF_NETLINK/NETLINK_GENERIC socket: {}",
                    io::Error::last_os_error()
                );
            }

            // Enlarge the kernel-side receive buffer before anything can flow.
            // Never fatal: a small buffer is a risk of loss, and the loss is
            // now counted. A session that does not start loses everything.
            let buffer_bytes = set_receive_buffer(fd, SO_RCVBUF_BYTES).unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not size the CSI socket receive buffer");
                0
            });
            if buffer_bytes < 2 * SO_RCVBUF_BYTES as u64 {
                tracing::warn!(
                    requested = SO_RCVBUF_BYTES,
                    granted = buffer_bytes / 2,
                    "the kernel capped the CSI socket receive buffer (CAP_NET_ADMIN missing?); \
                     a stall of the RX thread loses records sooner"
                );
            }

            // nl_pid = 0 asks the kernel to assign this socket's portid — the
            // very portid the driver will later unicast CSI events to.
            let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            let rc = unsafe {
                libc::bind(
                    fd,
                    &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                )
            };
            if rc < 0 {
                let e = io::Error::last_os_error();
                unsafe { libc::close(fd) };
                anyhow::bail!("binding netlink socket: {e}");
            }

            // Bounded receive wait so the capture thread can observe its stop
            // flag between polls.
            let tv = libc::timeval {
                tv_sec: RECV_TIMEOUT_MS / 1000,
                tv_usec: (RECV_TIMEOUT_MS % 1000) * 1000,
            };
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    &tv as *const _ as *const libc::c_void,
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                );
            }

            let mut src = NetlinkSource {
                fd,
                family_id: 0,
                driver: driver.clone(),
                buf: vec![0u8; RECV_BUF],
                stats: SourceStats {
                    buffer_bytes,
                    ..SourceStats::default()
                },
            };

            src.family_id = src.resolve_family("nl80211")?;
            Ok(src)
        }

        /// Open the socket, resolve `nl80211`, and register for CSI events.
        pub fn new(driver: &DriverConfig, wiphy: u32) -> Result<Self> {
            let mut src = Self::connect(driver)?;
            src.register_csi(wiphy)?;

            tracing::info!(
                family_id = src.family_id,
                wiphy,
                oui = format_args!("0x{:06x}", driver.vendor_oui),
                subcmd = format_args!("0x{:02x}", driver.csi_event_subcmd),
                receive_buffer = src.stats.buffer_bytes,
                "registered for CSI vendor events (unicast to this socket)"
            );
            Ok(src)
        }

        /// `CTRL_CMD_GETFAMILY` → the nl80211 family id.
        fn resolve_family(&mut self, name: &str) -> Result<u16> {
            let mut payload = Vec::new();
            let mut name_z = name.as_bytes().to_vec();
            name_z.push(0);
            push_attr(&mut payload, CTRL_ATTR_FAMILY_NAME, &name_z);

            let msg = build_message(GENL_ID_CTRL, NLM_F_REQUEST, 1, CTRL_CMD_GETFAMILY, &payload);
            self.send(&msg)?;

            let n = self
                .recv_raw()?
                .ok_or_else(|| anyhow::anyhow!("timed out resolving the nl80211 family"))?;
            let genl_payload = parse_single_message(&self.buf[..n])?;

            for (ty, val) in iter_attrs(genl_payload) {
                if ty == CTRL_ATTR_FAMILY_ID && val.len() >= 2 {
                    return Ok(u16::from_ne_bytes([val[0], val[1]]));
                }
            }
            anyhow::bail!("kernel returned no nl80211 family id — is cfg80211 loaded?")
        }

        /// Send the vendor command that registers this socket's portid as the
        /// CSI recipient, and wait for the kernel's ACK.
        fn register_csi(&mut self, wiphy: u32) -> Result<()> {
            let mut payload = Vec::new();
            push_u32(&mut payload, NL80211_ATTR_WIPHY, wiphy);
            push_u32(&mut payload, NL80211_ATTR_VENDOR_ID, self.driver.vendor_oui);
            push_u32(
                &mut payload,
                NL80211_ATTR_VENDOR_SUBCMD,
                self.driver.csi_event_subcmd,
            );

            let msg = build_message(
                self.family_id,
                NLM_F_REQUEST | NLM_F_ACK,
                2,
                NL80211_CMD_VENDOR,
                &payload,
            );
            self.send(&msg)?;

            // Expect an ACK (NLMSG_ERROR with error == 0).
            let n = self
                .recv_raw()?
                .ok_or_else(|| anyhow::anyhow!("timed out awaiting the CSI registration ACK"))?;
            expect_ack(&self.buf[..n]).map_err(|e| {
                anyhow::anyhow!(
                    "CSI registration rejected by the driver ({e}) — check [driver] \
                     vendor_oui/csi_event_subcmd against the loaded driver"
                )
            })
        }

        /// Send `IWL_MVM_VENDOR_CMD_SET_COUNTRY` and wait for the kernel's ACK.
        ///
        /// The payload is one attribute, `IWL_MVM_VENDOR_ATTR_COUNTRY`, inside
        /// `NL80211_ATTR_VENDOR_DATA`. Kernel 6.8 validates that outer attribute
        /// as a nest (`expected nested data` otherwise), so it carries
        /// `NLA_F_NESTED`. `iw vendor send` does not set the flag, which is why
        /// this call lives here.
        ///
        /// Addressed by interface index: the driver declares the command
        /// `WIPHY_VENDOR_CMD_NEED_NETDEV | NEED_RUNNING`, so a wiphy index alone
        /// is refused with `EINVAL`, and the interface must be up.
        fn set_country(&mut self, ifindex: u32, alpha2: &str) -> Result<()> {
            let mut nested = Vec::new();
            push_attr(&mut nested, IWL_MVM_VENDOR_ATTR_COUNTRY, alpha2.as_bytes());

            let mut payload = Vec::new();
            push_u32(&mut payload, NL80211_ATTR_IFINDEX, ifindex);
            push_u32(&mut payload, NL80211_ATTR_VENDOR_ID, self.driver.vendor_oui);
            push_u32(
                &mut payload,
                NL80211_ATTR_VENDOR_SUBCMD,
                IWL_MVM_VENDOR_CMD_SET_COUNTRY,
            );
            push_attr(
                &mut payload,
                NL80211_ATTR_VENDOR_DATA | NLA_F_NESTED,
                &nested,
            );

            let msg = build_message(
                self.family_id,
                NLM_F_REQUEST | NLM_F_ACK,
                3,
                NL80211_CMD_VENDOR,
                &payload,
            );
            self.send(&msg)?;
            let n = self
                .recv_raw()?
                .ok_or_else(|| anyhow::anyhow!("timed out awaiting the set-country ACK"))?;
            expect_ack(&self.buf[..n])
        }

        fn send(&self, data: &[u8]) -> Result<()> {
            let sent =
                unsafe { libc::send(self.fd, data.as_ptr() as *const libc::c_void, data.len(), 0) };
            if sent < 0 {
                anyhow::bail!("netlink send: {}", io::Error::last_os_error());
            }
            Ok(())
        }

        /// `Ok(None)` on poll timeout (`SO_RCVTIMEO` expiry).
        fn recv_raw(&mut self) -> Result<Option<usize>> {
            recv_into(self.fd, &mut self.buf, &mut self.stats.overflows)
        }

        /// Extract the CSI header/matrix blobs from one vendor-event message.
        ///
        /// The blobs live in attributes nested inside `NL80211_ATTR_VENDOR_DATA`
        /// (the nest `cfg80211_vendor_event_alloc_ucast` opens).
        fn extract_csi(&self, genl_payload: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
            let mut vendor_id = None;
            let mut subcmd = None;
            let mut data: Option<&[u8]> = None;

            for (ty, val) in iter_attrs(genl_payload) {
                match ty {
                    NL80211_ATTR_VENDOR_ID if val.len() >= 4 => {
                        vendor_id = Some(u32::from_ne_bytes([val[0], val[1], val[2], val[3]]));
                    }
                    NL80211_ATTR_VENDOR_SUBCMD if val.len() >= 4 => {
                        subcmd = Some(u32::from_ne_bytes([val[0], val[1], val[2], val[3]]));
                    }
                    NL80211_ATTR_VENDOR_DATA => data = Some(val),
                    _ => {}
                }
            }

            if vendor_id? != self.driver.vendor_oui || subcmd? != self.driver.csi_event_subcmd {
                return None;
            }

            let mut hdr = None;
            let mut csi = None;
            for (ty, val) in iter_attrs(data?) {
                if ty == self.driver.attr_csi_hdr {
                    hdr = Some(val.to_vec());
                } else if ty == self.driver.attr_csi_data {
                    csi = Some(val.to_vec());
                }
            }
            Some((hdr?, csi?))
        }
    }

    impl CsiSource for NetlinkSource {
        fn recv(&mut self) -> Result<Option<RawCsiMessage>> {
            loop {
                let Some(n) = self.recv_raw()? else {
                    return Ok(None); // poll timeout — let the caller check its stop flag
                };
                // Stamp as close to delivery as possible.
                let unix_ts_ns = now_unix_ns();

                // A netlink datagram may carry several messages back to back.
                let mut off = 0usize;
                while off + NLMSG_HDR_LEN <= n {
                    let buf = &self.buf[off..n];
                    let len = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                    let ty = u16::from_ne_bytes([buf[4], buf[5]]);
                    if len < NLMSG_HDR_LEN || len > buf.len() {
                        break;
                    }
                    if ty == self.family_id && len >= NLMSG_HDR_LEN + GENL_HDR_LEN {
                        let cmd = buf[NLMSG_HDR_LEN];
                        if cmd == NL80211_CMD_VENDOR {
                            let payload = &buf[NLMSG_HDR_LEN + GENL_HDR_LEN..len];
                            if let Some((hdr, csi)) = self.extract_csi(payload) {
                                return Ok(Some(RawCsiMessage {
                                    hdr,
                                    csi,
                                    unix_ts_ns,
                                }));
                            }
                        }
                    }
                    off += nla_align(len);
                }
                // Nothing of ours in this datagram — keep listening.
            }
        }

        fn stats(&mut self) -> SourceStats {
            if let Some(lost) = socket_drops(self.fd) {
                self.stats.lost = lost;
            }
            self.stats
        }
    }

    impl Drop for NetlinkSource {
        fn drop(&mut self) {
            // Closing the socket drops the portid; the driver notices via its
            // netlink notifier and clears mvm->csi_portid.
            unsafe { libc::close(self.fd) };
        }
    }

    /// Validate one response message and return its generic-netlink payload.
    fn parse_single_message(buf: &[u8]) -> Result<&[u8]> {
        if buf.len() < NLMSG_HDR_LEN {
            anyhow::bail!("short netlink response ({} bytes)", buf.len());
        }
        let len = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let ty = u16::from_ne_bytes([buf[4], buf[5]]);
        if ty == NLMSG_ERROR {
            return Err(netlink_error(buf));
        }
        if ty == NLMSG_DONE {
            anyhow::bail!("netlink DONE where a payload was expected");
        }
        let end = len.min(buf.len());
        if end < NLMSG_HDR_LEN + GENL_HDR_LEN {
            anyhow::bail!("netlink message too short for a generic-netlink header");
        }
        Ok(&buf[NLMSG_HDR_LEN + GENL_HDR_LEN..end])
    }

    /// Accept an ACK (`NLMSG_ERROR` carrying error code 0).
    fn expect_ack(buf: &[u8]) -> Result<()> {
        if buf.len() < NLMSG_HDR_LEN + 4 {
            anyhow::bail!("short ACK ({} bytes)", buf.len());
        }
        let ty = u16::from_ne_bytes([buf[4], buf[5]]);
        if ty != NLMSG_ERROR {
            // Some kernels answer a vendor command with a reply message rather
            // than a bare ACK; either means the command was accepted.
            return Ok(());
        }
        let code = i32::from_ne_bytes([
            buf[NLMSG_HDR_LEN],
            buf[NLMSG_HDR_LEN + 1],
            buf[NLMSG_HDR_LEN + 2],
            buf[NLMSG_HDR_LEN + 3],
        ]);
        if code == 0 {
            return Ok(());
        }
        Err(anyhow::anyhow!("{}", io::Error::from_raw_os_error(-code)))
    }

    fn netlink_error(buf: &[u8]) -> anyhow::Error {
        if buf.len() < NLMSG_HDR_LEN + 4 {
            return anyhow::anyhow!("truncated netlink error");
        }
        let code = i32::from_ne_bytes([
            buf[NLMSG_HDR_LEN],
            buf[NLMSG_HDR_LEN + 1],
            buf[NLMSG_HDR_LEN + 2],
            buf[NLMSG_HDR_LEN + 3],
        ]);
        if code == 0 {
            anyhow::anyhow!("netlink ACK where a payload was expected")
        } else {
            anyhow::anyhow!("netlink error: {}", io::Error::from_raw_os_error(-code))
        }
    }

    /// Open the platform CSI source for a given wiphy index.
    pub fn open(driver: &DriverConfig, wiphy: u32) -> Result<Box<dyn CsiSource>> {
        Ok(Box::new(NetlinkSource::new(driver, wiphy)?))
    }

    /// Tell the AX210 firmware which country it is in (two-letter code).
    ///
    /// The firmware answers with the channel flags for that country, which the
    /// driver installs as the self-managed regulatory domain of the wiphy.
    ///
    /// Measured on monad02, 2026-12-02: a country set this way survived a
    /// down/up of the last interface (a firmware restart), because the driver
    /// replays the last country with its stored source
    /// (`iwl_mvm_init_fw_regd`, source `MCC_API`). A country the firmware
    /// learned from a scan did not survive the same cycle (source `WIFI`). A
    /// reboot clears both.
    pub fn set_country(driver: &DriverConfig, iface: &str, alpha2: &str) -> Result<()> {
        let ifindex: u32 = std::fs::read_to_string(format!("/sys/class/net/{iface}/ifindex"))
            .map_err(|e| anyhow::anyhow!("reading the interface index of {iface}: {e}"))?
            .trim()
            .parse()
            .map_err(|e| anyhow::anyhow!("the interface index of {iface} is not a number: {e}"))?;
        let mut src = NetlinkSource::connect(driver)?;
        src.set_country(ifindex, alpha2).map_err(|e| {
            anyhow::anyhow!(
                "the driver refused country {alpha2:?} on {iface} ({e}) — the interface must \
                 be up and LAR enabled (`options iwlwifi lar_disable=0`, iax patch 0024)"
            )
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const GROUP: u32 = 1 << 4;

        /// A `NETLINK_USERSOCK` socket: the netlink receive path with no driver
        /// behind it, so a full buffer can be produced on any Linux machine.
        /// `None` when the process may not join a multicast group.
        fn usersock(groups: u32) -> Option<RawFd> {
            unsafe {
                let fd = libc::socket(
                    libc::AF_NETLINK,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    libc::NETLINK_USERSOCK,
                );
                assert!(fd >= 0, "{}", io::Error::last_os_error());
                let mut addr: libc::sockaddr_nl = std::mem::zeroed();
                addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
                addr.nl_groups = groups;
                let rc = libc::bind(
                    fd,
                    &addr as *const _ as *const libc::sockaddr,
                    std::mem::size_of_val(&addr) as libc::socklen_t,
                );
                if rc != 0 {
                    let e = io::Error::last_os_error();
                    assert_eq!(e.raw_os_error(), Some(libc::EPERM), "{e}");
                    libc::close(fd);
                    return None;
                }
                let tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 20_000,
                };
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    &tv as *const _ as *const libc::c_void,
                    std::mem::size_of_val(&tv) as libc::socklen_t,
                );
                Some(fd)
            }
        }

        /// Multicast, because the kernel raises `ENOBUFS` for a full receiver
        /// there and for kernel senders. A userspace unicast sender is told
        /// `EAGAIN` instead, and the receiver never learns of it.
        fn publish(fd: RawFd, n: usize) {
            let msg = [7u8; 1024];
            unsafe {
                let mut dst: libc::sockaddr_nl = std::mem::zeroed();
                dst.nl_family = libc::AF_NETLINK as libc::sa_family_t;
                dst.nl_groups = GROUP;
                for _ in 0..n {
                    libc::sendto(
                        fd,
                        msg.as_ptr() as *const libc::c_void,
                        msg.len(),
                        0,
                        &dst as *const _ as *const libc::sockaddr,
                        std::mem::size_of_val(&dst) as libc::socklen_t,
                    );
                }
            }
        }

        fn drain(fd: RawFd, overflows: &mut u64) -> u64 {
            let mut buf = vec![0u8; 4096];
            let mut n = 0;
            while recv_into(fd, &mut buf, overflows).unwrap().is_some() {
                n += 1;
            }
            n
        }

        #[test]
        fn an_overflow_is_counted_and_the_socket_keeps_delivering() {
            let Some(rx) = usersock(GROUP) else {
                eprintln!("SKIPPED: joining a netlink group needs CAP_NET_ADMIN");
                return;
            };
            let tx = usersock(0).unwrap();
            let granted = set_receive_buffer(rx, 32 * 1024).unwrap();
            assert_eq!(granted, 64 * 1024, "Linux doubles a request below the cap");

            publish(tx, 500);
            let mut overflows = 0;
            let received = drain(rx, &mut overflows);
            let lost = socket_drops(rx).unwrap();
            assert!(received > 0 && lost > 0, "received {received}, lost {lost}");
            assert_eq!(received + lost, 500, "every message is accounted for");
            // One episode, many messages: the reason both are counted.
            assert_eq!(overflows, 1);

            // The session goes on. Before the fix the first ENOBUFS ended it.
            publish(tx, 5);
            assert_eq!(drain(rx, &mut overflows), 5);
            assert_eq!((overflows, socket_drops(rx).unwrap()), (1, lost));
            unsafe {
                libc::close(rx);
                libc::close(tx);
            }
        }

        /// With `CAP_NET_ADMIN` the full request must survive `rmem_max`.
        /// Without it the readback must admit the cap instead of hiding it.
        #[test]
        fn the_granted_buffer_is_what_the_kernel_says() {
            let fd = usersock(0).unwrap();
            let granted = set_receive_buffer(fd, SO_RCVBUF_BYTES).unwrap();
            let max: u64 = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let full = 2 * SO_RCVBUF_BYTES as u64;
            eprintln!("granted {granted}, full request {full}, rmem_max {max}");
            assert!(granted == full || granted == 2 * max, "granted {granted}");
            unsafe { libc::close(fd) };
        }
    }
}
