use std::io::ErrorKind;
use std::mem;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::thread;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::config::{GroupBinding, RuntimeConfig};
use crate::error::{AppError, Result};
use crate::logging;
use crate::metrics::MetricsHandle;
use crate::net::ResolvedInterface;
use crate::signal;

const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(250);
const ETHERNET_HEADER_LEN: usize = 14;
const MIN_IPV4_HEADER_LEN: usize = 20;
const UDP_HEADER_LEN: usize = 8;
const BPF_ACCEPT_LEN: u32 = 0xffff;

pub(crate) struct WorkerHandle {
    pub binding: GroupBinding,
    pub handle: thread::JoinHandle<Result<()>>,
}

pub(crate) enum WorkerRuntime {
    Udp(UdpWorker),
    Raw(RawWorker),
}

impl WorkerRuntime {
    pub fn binding(&self) -> &GroupBinding {
        match self {
            Self::Udp(worker) => &worker.binding,
            Self::Raw(worker) => &worker.binding,
        }
    }

    pub fn run(self) -> Result<()> {
        match self {
            Self::Udp(worker) => worker.run(),
            Self::Raw(worker) => worker.run(),
        }
    }
}

pub(crate) fn prepare_workers(
    config: &RuntimeConfig,
    inbound: &ResolvedInterface,
    outbound: &ResolvedInterface,
    metrics_handles: &[Option<MetricsHandle>],
) -> Result<Vec<WorkerRuntime>> {
    let mut workers = Vec::with_capacity(config.groups.len());

    for (index, binding) in config.groups.iter().cloned().enumerate() {
        let metrics = metrics_handles.get(index).cloned().flatten();
        let worker = if binding.is_raw_mode() {
            prepare_raw_worker(binding, config, inbound, outbound, metrics)?
        } else {
            prepare_udp_worker(binding, config, inbound, outbound, metrics)?
        };

        workers.push(worker);
    }

    Ok(workers)
}

pub(crate) struct UdpWorker {
    binding: GroupBinding,
    recv_socket: UdpSocket,
    send_socket: UdpSocket,
    membership: Membership,
    stats: WorkerStats,
    buffer_size: usize,
    inbound_iface: String,
}

impl UdpWorker {
    fn run(self) -> Result<()> {
        logging::info(
            "worker joined multicast group",
            &[
                ("group", self.binding.addr.to_string()),
                ("port", self.binding.port.to_string()),
                ("mode", "udp".to_string()),
                ("interface", self.inbound_iface.clone()),
            ],
        );

        let mut buffer = vec![0_u8; self.buffer_size];
        let mut worker = self;

        loop {
            worker.stats.emit_if_due(&worker.binding);

            if signal::shutdown_requested() {
                worker.leave_group();
                return Ok(());
            }

            match worker.recv_socket.recv_from(&mut buffer) {
                Ok((bytes_read, _)) => {
                    if let Err(error) = worker.send_socket.send_to(
                        &buffer[..bytes_read],
                        SocketAddrV4::new(worker.binding.addr, worker.binding.port),
                    ) {
                        worker.stats.record_error();
                        logging::error(
                            "udp send failed",
                            &[
                                ("group", worker.binding.addr.to_string()),
                                ("port", worker.binding.port.to_string()),
                                ("mode", "udp".to_string()),
                                ("error", error.to_string()),
                            ],
                        );
                        continue;
                    }

                    worker.stats.record_packet(bytes_read);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == ErrorKind::TimedOut => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => {
                    worker.stats.record_error();
                    logging::error(
                        "udp receive failed",
                        &[
                            ("group", worker.binding.addr.to_string()),
                            ("port", worker.binding.port.to_string()),
                            ("mode", "udp".to_string()),
                            ("error", error.to_string()),
                        ],
                    );
                }
            }
        }
    }

    fn leave_group(&mut self) {
        if let Err(error) = drop_membership(self.recv_socket.as_raw_fd(), &self.membership) {
            logging::warn(
                "failed to leave multicast group during shutdown",
                &[
                    ("group", self.binding.addr.to_string()),
                    ("port", self.binding.port.to_string()),
                    ("error", error.to_string()),
                ],
            );
        }
    }
}

pub(crate) struct RawWorker {
    binding: GroupBinding,
    recv_socket: OwnedFd,
    send_socket: UdpSocket,
    stats: WorkerStats,
}

impl RawWorker {
    fn run(self) -> Result<()> {
        logging::info(
            "worker ready for raw multicast forwarding",
            &[
                ("group", self.binding.addr.to_string()),
                ("port", self.binding.port.to_string()),
                ("mode", "raw".to_string()),
            ],
        );

        let mut frame = vec![0_u8; 65_535];
        let mut worker = self;

        loop {
            worker.stats.emit_if_due(&worker.binding);

            if signal::shutdown_requested() {
                return Ok(());
            }

            let bytes_read = match recv_frame(worker.recv_socket.as_raw_fd(), &mut frame) {
                Ok(bytes_read) => bytes_read,
                Err(error) if is_timeout(&error) => continue,
                Err(error) => {
                    worker.stats.record_error();
                    logging::error(
                        "raw frame receive failed",
                        &[
                            ("group", worker.binding.addr.to_string()),
                            ("port", worker.binding.port.to_string()),
                            ("mode", "raw".to_string()),
                            ("error", error.to_string()),
                        ],
                    );
                    continue;
                }
            };

            let (destination_port, payload) =
                match parse_udp_frame(&frame[..bytes_read], worker.binding.addr) {
                    Ok(parts) => parts,
                    Err(ParseFrameError::Skip) => continue,
                    Err(ParseFrameError::Malformed(reason)) => {
                        worker.stats.record_error();
                        logging::warn(
                            "discarded malformed raw frame",
                            &[
                                ("group", worker.binding.addr.to_string()),
                                ("port", worker.binding.port.to_string()),
                                ("mode", "raw".to_string()),
                                ("error", reason),
                            ],
                        );
                        continue;
                    }
                };

            if let Err(error) = worker.send_socket.send_to(
                payload,
                SocketAddrV4::new(worker.binding.addr, destination_port),
            ) {
                worker.stats.record_error();
                logging::error(
                    "raw frame send failed",
                    &[
                        ("group", worker.binding.addr.to_string()),
                        ("port", destination_port.to_string()),
                        ("mode", "raw".to_string()),
                        ("error", error.to_string()),
                    ],
                );
                continue;
            }

            worker.stats.record_packet(payload.len());
        }
    }
}

#[derive(Clone)]
struct Membership {
    group: Ipv4Addr,
    interface_ip: Ipv4Addr,
    interface_index: i32,
}

#[derive(Clone)]
struct WorkerStats {
    stats_interval: Option<Duration>,
    last_stats: Instant,
    packets: u64,
    bytes: u64,
    errors: u64,
    metrics: Option<MetricsHandle>,
}

impl WorkerStats {
    fn new(stats_interval: Option<Duration>, metrics: Option<MetricsHandle>) -> Self {
        Self {
            stats_interval,
            last_stats: Instant::now(),
            packets: 0,
            bytes: 0,
            errors: 0,
            metrics,
        }
    }

    fn record_packet(&mut self, payload_len: usize) {
        self.packets += 1;
        self.bytes += payload_len as u64;
        if let Some(metrics) = &self.metrics {
            metrics.record_packet(payload_len);
        }
    }

    fn record_error(&mut self) {
        self.errors += 1;
        if let Some(metrics) = &self.metrics {
            metrics.record_error();
        }
    }

    fn emit_if_due(&mut self, binding: &GroupBinding) {
        let Some(stats_interval) = self.stats_interval else {
            return;
        };

        if self.last_stats.elapsed() < stats_interval {
            return;
        }

        logging::info(
            "worker stats",
            &[
                ("event", "stats".to_string()),
                ("group", binding.addr.to_string()),
                ("port", binding.port.to_string()),
                ("pkts", self.packets.to_string()),
                ("bytes", self.bytes.to_string()),
                ("errors", self.errors.to_string()),
            ],
        );
        self.last_stats = Instant::now();
    }
}

fn prepare_udp_worker(
    binding: GroupBinding,
    config: &RuntimeConfig,
    inbound: &ResolvedInterface,
    outbound: &ResolvedInterface,
    metrics: Option<MetricsHandle>,
) -> Result<WorkerRuntime> {
    let recv_socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|error| AppError::io("failed to create UDP receive socket", error))?;
    bind_to_device(recv_socket.as_raw_fd(), &inbound.name)?;
    recv_socket
        .set_read_timeout(Some(SHUTDOWN_POLL_INTERVAL))
        .map_err(|error| AppError::io("failed to set UDP receive timeout", error))?;
    recv_socket
        .set_recv_buffer_size(config.buffer_size)
        .map_err(|error| AppError::io("failed to set UDP receive buffer size", error))?;
    recv_socket
        .bind(&SockAddr::from(SocketAddrV4::new(
            Ipv4Addr::UNSPECIFIED,
            binding.port,
        )))
        .map_err(|error| AppError::io("failed to bind UDP receive socket", error))?;

    let membership = Membership {
        group: binding.addr,
        interface_ip: inbound.ip,
        interface_index: inbound.index as i32,
    };
    join_multicast(recv_socket.as_raw_fd(), &membership)?;

    let recv_socket: UdpSocket = recv_socket.into();

    let send_socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|error| AppError::io("failed to create UDP send socket", error))?;
    bind_to_device(send_socket.as_raw_fd(), &outbound.name)?;
    send_socket
        .bind(&SockAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)))
        .map_err(|error| AppError::io("failed to bind UDP send socket", error))?;
    send_socket
        .set_multicast_if_v4(&outbound.ip)
        .map_err(|error| AppError::io("failed to set outbound multicast interface", error))?;
    let send_socket: UdpSocket = send_socket.into();
    send_socket
        .set_multicast_ttl_v4(config.ttl as u32)
        .map_err(|error| AppError::io("failed to set multicast TTL", error))?;
    send_socket
        .set_multicast_loop_v4(false)
        .map_err(|error| AppError::io("failed to disable multicast loopback", error))?;

    Ok(WorkerRuntime::Udp(UdpWorker {
        binding,
        recv_socket,
        send_socket,
        membership,
        stats: WorkerStats::new(config.stats_interval, metrics),
        buffer_size: config.buffer_size,
        inbound_iface: inbound.name.clone(),
    }))
}

fn prepare_raw_worker(
    binding: GroupBinding,
    config: &RuntimeConfig,
    inbound: &ResolvedInterface,
    outbound: &ResolvedInterface,
    metrics: Option<MetricsHandle>,
) -> Result<WorkerRuntime> {
    let fd = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            (libc::ETH_P_IP as u16).to_be() as i32,
        )
    };
    if fd < 0 {
        return Err(AppError::io(
            "failed to create raw receive socket",
            std::io::Error::last_os_error(),
        ));
    }
    let recv_socket = unsafe { OwnedFd::from_raw_fd(fd) };
    bind_to_device(recv_socket.as_raw_fd(), &inbound.name)?;
    bind_packet_socket(recv_socket.as_raw_fd(), inbound.index)?;
    set_read_timeout(recv_socket.as_raw_fd(), SHUTDOWN_POLL_INTERVAL)?;
    attach_group_filter(recv_socket.as_raw_fd(), binding.addr)?;

    let send_socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|error| AppError::io("failed to create UDP send socket", error))?;
    bind_to_device(send_socket.as_raw_fd(), &outbound.name)?;
    send_socket
        .bind(&SockAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)))
        .map_err(|error| AppError::io("failed to bind raw-mode send socket", error))?;
    send_socket
        .set_multicast_if_v4(&outbound.ip)
        .map_err(|error| AppError::io("failed to set outbound multicast interface", error))?;
    let send_socket: UdpSocket = send_socket.into();
    send_socket
        .set_multicast_ttl_v4(config.ttl as u32)
        .map_err(|error| AppError::io("failed to set multicast TTL", error))?;
    send_socket
        .set_multicast_loop_v4(false)
        .map_err(|error| AppError::io("failed to disable multicast loopback", error))?;

    Ok(WorkerRuntime::Raw(RawWorker {
        binding,
        recv_socket,
        send_socket,
        stats: WorkerStats::new(config.stats_interval, metrics),
    }))
}

fn bind_to_device(fd: std::os::fd::RawFd, interface: &str) -> Result<()> {
    let interface = std::ffi::CString::new(interface)
        .map_err(|_| AppError::new(format!("invalid interface name {interface}")))?;
    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            interface.as_ptr().cast(),
            interface.as_bytes_with_nul().len() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(AppError::io(
            format!(
                "failed to bind socket to interface {}",
                interface.to_string_lossy()
            ),
            std::io::Error::last_os_error(),
        ));
    }

    Ok(())
}

fn join_multicast(fd: std::os::fd::RawFd, membership: &Membership) -> Result<()> {
    set_membership(fd, libc::IP_ADD_MEMBERSHIP, membership)
}

fn drop_membership(fd: std::os::fd::RawFd, membership: &Membership) -> Result<()> {
    set_membership(fd, libc::IP_DROP_MEMBERSHIP, membership)
}

fn set_membership(
    fd: std::os::fd::RawFd,
    option: libc::c_int,
    membership: &Membership,
) -> Result<()> {
    let request = libc::ip_mreqn {
        imr_multiaddr: in_addr(membership.group),
        imr_address: in_addr(membership.interface_ip),
        imr_ifindex: membership.interface_index,
    };

    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            option,
            (&request as *const libc::ip_mreqn).cast(),
            mem::size_of::<libc::ip_mreqn>() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(AppError::io(
            "failed to configure multicast membership",
            std::io::Error::last_os_error(),
        ));
    }

    Ok(())
}

fn in_addr(ip: Ipv4Addr) -> libc::in_addr {
    libc::in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    }
}

fn bind_packet_socket(fd: std::os::fd::RawFd, index: u32) -> Result<()> {
    let mut address = unsafe { mem::zeroed::<libc::sockaddr_ll>() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = (libc::ETH_P_IP as u16).to_be();
    address.sll_ifindex = index as i32;

    let result = unsafe {
        libc::bind(
            fd,
            (&address as *const libc::sockaddr_ll).cast(),
            mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(AppError::io(
            "failed to bind raw packet socket",
            std::io::Error::last_os_error(),
        ));
    }

    Ok(())
}

fn set_read_timeout(fd: std::os::fd::RawFd, timeout: Duration) -> Result<()> {
    let tv_sec = timeout
        .as_secs()
        .try_into()
        .map_err(|_| AppError::new("socket timeout seconds exceeded libc::timeval range"))?;
    let tv_usec = timeout.subsec_micros().into();
    let timeout = libc::timeval { tv_sec, tv_usec };

    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&timeout as *const libc::timeval).cast(),
            mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(AppError::io(
            "failed to set socket receive timeout",
            std::io::Error::last_os_error(),
        ));
    }

    Ok(())
}

fn recv_frame(fd: std::os::fd::RawFd, buffer: &mut [u8]) -> std::io::Result<usize> {
    let received = unsafe { libc::recv(fd, buffer.as_mut_ptr().cast(), buffer.len(), 0) };
    if received < 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(received as usize)
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

fn attach_group_filter(fd: std::os::fd::RawFd, group: Ipv4Addr) -> Result<()> {
    let group_word = u32::from_be_bytes(group.octets());
    let mut filter = [
        sock_filter(
            libc::BPF_LD as u16 | libc::BPF_H as u16 | libc::BPF_ABS as u16,
            0,
            0,
            12,
        ),
        sock_filter(
            libc::BPF_JMP as u16 | libc::BPF_JEQ as u16 | libc::BPF_K as u16,
            0,
            5,
            libc::ETH_P_IP as u32,
        ),
        sock_filter(
            libc::BPF_LD as u16 | libc::BPF_B as u16 | libc::BPF_ABS as u16,
            0,
            0,
            23,
        ),
        sock_filter(
            libc::BPF_JMP as u16 | libc::BPF_JEQ as u16 | libc::BPF_K as u16,
            0,
            3,
            libc::IPPROTO_UDP as u32,
        ),
        sock_filter(
            libc::BPF_LD as u16 | libc::BPF_W as u16 | libc::BPF_ABS as u16,
            0,
            0,
            30,
        ),
        sock_filter(
            libc::BPF_JMP as u16 | libc::BPF_JEQ as u16 | libc::BPF_K as u16,
            0,
            1,
            group_word,
        ),
        sock_filter(
            libc::BPF_RET as u16 | libc::BPF_K as u16,
            0,
            0,
            BPF_ACCEPT_LEN,
        ),
        sock_filter(libc::BPF_RET as u16 | libc::BPF_K as u16, 0, 0, 0),
    ];

    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };

    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            (&program as *const libc::sock_fprog).cast(),
            mem::size_of::<libc::sock_fprog>() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(AppError::io(
            "failed to attach raw socket BPF filter",
            std::io::Error::last_os_error(),
        ));
    }

    Ok(())
}

fn sock_filter(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

#[derive(Debug)]
enum ParseFrameError {
    Skip,
    Malformed(String),
}

fn parse_udp_frame(
    frame: &[u8],
    expected_group: Ipv4Addr,
) -> std::result::Result<(u16, &[u8]), ParseFrameError> {
    if frame.len() < ETHERNET_HEADER_LEN + MIN_IPV4_HEADER_LEN + UDP_HEADER_LEN {
        return Err(ParseFrameError::Malformed(
            "frame shorter than minimum IPv4 UDP packet".to_string(),
        ));
    }

    let ether_type = u16::from_be_bytes([frame[12], frame[13]]);
    if ether_type != libc::ETH_P_IP as u16 {
        return Err(ParseFrameError::Skip);
    }

    let ip_offset = ETHERNET_HEADER_LEN;
    let version = frame[ip_offset] >> 4;
    if version != 4 {
        return Err(ParseFrameError::Skip);
    }

    let ihl = ((frame[ip_offset] & 0x0f) as usize) * 4;
    if ihl < MIN_IPV4_HEADER_LEN {
        return Err(ParseFrameError::Malformed(
            "IPv4 header length was smaller than 20 bytes".to_string(),
        ));
    }

    let total_length = u16::from_be_bytes([frame[ip_offset + 2], frame[ip_offset + 3]]) as usize;
    if total_length < ihl + UDP_HEADER_LEN {
        return Err(ParseFrameError::Malformed(
            "IPv4 total length was smaller than the UDP header".to_string(),
        ));
    }

    if frame.len() < ETHERNET_HEADER_LEN + total_length {
        return Err(ParseFrameError::Malformed(
            "frame truncated before IPv4 total length".to_string(),
        ));
    }

    if frame[ip_offset + 9] != libc::IPPROTO_UDP as u8 {
        return Err(ParseFrameError::Skip);
    }

    let destination = Ipv4Addr::new(
        frame[ip_offset + 16],
        frame[ip_offset + 17],
        frame[ip_offset + 18],
        frame[ip_offset + 19],
    );
    if destination != expected_group {
        return Err(ParseFrameError::Skip);
    }

    let udp_offset = ip_offset + ihl;
    let udp_length = u16::from_be_bytes([frame[udp_offset + 4], frame[udp_offset + 5]]) as usize;
    if udp_length < UDP_HEADER_LEN {
        return Err(ParseFrameError::Malformed(
            "UDP length was smaller than the header length".to_string(),
        ));
    }

    let payload_start = udp_offset + UDP_HEADER_LEN;
    let payload_end = udp_offset + udp_length;
    if payload_end > ETHERNET_HEADER_LEN + total_length || payload_end > frame.len() {
        return Err(ParseFrameError::Malformed(
            "UDP length exceeded the received frame".to_string(),
        ));
    }

    let destination_port = u16::from_be_bytes([frame[udp_offset + 2], frame[udp_offset + 3]]);

    Ok((destination_port, &frame[payload_start..payload_end]))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use crate::relay::{parse_udp_frame, ParseFrameError};

    #[test]
    fn parse_udp_frame_extracts_destination_port_and_payload() {
        let frame = [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0x08, 0x00, 0x45, 0x00, 0x00, 0x20, 0x00, 0x01,
            0x00, 0x00, 0x01, 0x11, 0x00, 0x00, 10, 0, 0, 2, 239, 1, 1, 1, 0x13, 0x88, 0x1f, 0x40,
            0x00, 0x0c, 0x00, 0x00, b't', b'e', b's', b't',
        ];

        let (port, payload) =
            parse_udp_frame(&frame, Ipv4Addr::new(239, 1, 1, 1)).expect("frame should parse");

        assert_eq!(port, 8000);
        assert_eq!(payload, b"test");
    }

    #[test]
    fn parse_udp_frame_rejects_non_matching_group() {
        let frame = [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0x08, 0x00, 0x45, 0x00, 0x00, 0x20, 0x00, 0x01,
            0x00, 0x00, 0x01, 0x11, 0x00, 0x00, 10, 0, 0, 2, 239, 1, 1, 2, 0x13, 0x88, 0x1f, 0x40,
            0x00, 0x0c, 0x00, 0x00, b't', b'e', b's', b't',
        ];

        let error = parse_udp_frame(&frame, Ipv4Addr::new(239, 1, 1, 1))
            .expect_err("wrong group should skip");

        assert!(matches!(error, ParseFrameError::Skip));
    }

    #[test]
    fn parse_udp_frame_rejects_malformed_udp_length() {
        let frame = [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0x08, 0x00, 0x45, 0x00, 0x00, 0x1c, 0x00, 0x01,
            0x00, 0x00, 0x01, 0x11, 0x00, 0x00, 10, 0, 0, 2, 239, 1, 1, 1, 0x13, 0x88, 0x1f, 0x40,
            0x00, 0x04, 0x00, 0x00,
        ];

        let error = parse_udp_frame(&frame, Ipv4Addr::new(239, 1, 1, 1))
            .expect_err("short UDP payload should fail");

        assert!(matches!(error, ParseFrameError::Malformed(_)));
    }
}
