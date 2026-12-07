//! The syscall seam: socket policy (dual-stack binding, ephemeral sockets)
//! and batched, non-blocking datagram I/O. Only this module knows which
//! system calls are used (`recvmmsg` and GSO/GRO through `quinn-udp` today).

use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use quinn_udp::{BATCH_SIZE, RecvMeta, Transmit, UdpSocketState};
use socket2::{Domain, Protocol, Type};

use crate::MAX_DATAGRAM;
use crate::error::{Error, SendError};

/// Binds a blocking datagram socket on `addr`. An IPv6 address also accepts
/// IPv4 traffic; senders then show up as IPv4-mapped addresses.
fn bind_std(addr: SocketAddr) -> io::Result<UdpSocket> {
    let sock = socket2::Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        sock.set_only_v6(false)?;
    }
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

/// Opens a blocking socket on an ephemeral local port that can send to
/// `dest`.
pub(crate) fn socket_for(dest: SocketAddr) -> io::Result<UdpSocket> {
    let local: SocketAddr = match dest {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    UdpSocket::bind(local)
}

/// Sends `data` to `dest` as one datagram from a fresh blocking socket with
/// the options of a [`Socket`], returning the number of bytes sent.
pub(crate) fn send_once(dest: SocketAddr, data: &[u8]) -> Result<usize, Error> {
    let sock = socket_for(dest).map_err(Error::fatal)?;
    let state = UdpSocketState::new((&sock).into()).map_err(Error::fatal)?;
    // Setting the options made the socket non-blocking.
    sock.set_nonblocking(false).map_err(Error::fatal)?;
    let transmit = Transmit {
        destination: dest,
        ecn: None,
        contents: data,
        segment_size: None,
        src_ip: None,
    };
    state
        .try_send((&sock).into(), &transmit)
        .map_err(Error::classify)?;
    Ok(data.len())
}

/// A non-blocking UDP socket that receives and sends in batches, with the
/// options described under [Fragmentation](crate#fragmentation).
pub(crate) struct Socket {
    sock: mio::net::UdpSocket,
    state: UdpSocketState,
    /// Whether sends may use segmentation offload.
    segment: bool,
}

impl Socket {
    /// Binds on `addr`, with the dual-stack policy of [`bind_std`]. Sends use
    /// segmentation offload if `segment` is set and the platform has it.
    pub(crate) fn bind(addr: SocketAddr, segment: bool) -> io::Result<Self> {
        Self::new(bind_std(addr)?, segment)
    }

    /// Opens a socket on an ephemeral local port of `peer`'s family that only
    /// exchanges datagrams with `peer`. `segment` as for [`Socket::bind`].
    pub(crate) fn connect(peer: SocketAddr, segment: bool) -> io::Result<Self> {
        let sock = Self::new(socket_for(peer)?, segment)?;
        // Connecting lets the kernel drop datagrams from anyone but `peer`.
        sock.sock.connect(peer)?;
        Ok(sock)
    }

    /// Takes over `sock`, making it non-blocking and enabling receive
    /// coalescing where the platform supports it. `quinn-udp` turns
    /// coalescing on unconditionally and has no option to turn it off; doing
    /// so would take a raw `setsockopt`, which `unsafe_code = "forbid"` rules
    /// out.
    fn new(sock: UdpSocket, segment: bool) -> io::Result<Self> {
        sock.set_nonblocking(true)?;
        let sock = mio::net::UdpSocket::from_std(sock);
        let state = UdpSocketState::new((&sock).into())?;
        Ok(Self {
            sock,
            state,
            segment,
        })
    }

    /// Sets the kernel receive buffer to `bytes`, returning the size granted.
    pub(crate) fn set_recv_buffer(&self, bytes: usize) -> io::Result<usize> {
        self.state
            .set_recv_buffer_size((&self.sock).into(), bytes)?;
        self.state.recv_buffer_size((&self.sock).into())
    }

    /// Sets the kernel send buffer to `bytes`, returning the size granted.
    pub(crate) fn set_send_buffer(&self, bytes: usize) -> io::Result<usize> {
        self.state
            .set_send_buffer_size((&self.sock).into(), bytes)?;
        self.state.send_buffer_size((&self.sock).into())
    }

    pub(crate) fn offload(&self) -> Offload {
        Offload {
            send_segments: self.send_segments(),
            recv_segments: self.state.gro_segments(),
        }
    }

    /// Datagrams one send call may carry right now.
    fn send_segments(&self) -> usize {
        if self.segment {
            self.state.max_gso_segments()
        } else {
            1
        }
    }

    /// The event source to register with the poller.
    pub(crate) fn source(&mut self) -> &mut mio::net::UdpSocket {
        &mut self.sock
    }

    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.sock.local_addr()
    }

    /// Fills `batch` with whatever is queued, replacing its contents.
    /// Returns `false` once the socket has nothing left to read. An
    /// interrupted call is retried.
    pub(crate) fn recv(&self, batch: &mut RecvBatch) -> io::Result<bool> {
        batch.len = 0;
        let mut chunks = batch.buf.as_chunks_mut::<MAX_DATAGRAM>().0.iter_mut();
        let mut bufs: [IoSliceMut<'_>; BATCH_SIZE] = std::array::from_fn(|_| {
            IoSliceMut::new(
                chunks
                    .next()
                    .map(<[u8; MAX_DATAGRAM]>::as_mut_slice)
                    .unwrap_or_default(),
            )
        });
        loop {
            let received = self.sock.try_io(|| {
                self.state
                    .recv((&self.sock).into(), &mut bufs, &mut batch.meta)
            });
            match received {
                Ok(n) => {
                    batch.len = n;
                    return Ok(true);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Sends `data` to `dest` as datagrams of `stride` bytes each, the last
    /// one possibly shorter, from `source` if given. The whole batch goes out
    /// in one system call when segmentation offload can carry it, otherwise
    /// one datagram per call.
    pub(crate) fn send(
        &self,
        source: Option<IpAddr>,
        dest: SocketAddr,
        data: &[u8],
        stride: usize,
    ) -> Result<(), SendError> {
        let stride = stride.max(1);
        let segments = data.len().div_ceil(stride);
        let transmit = |contents, segment_size| Transmit {
            destination: dest,
            ecn: None,
            contents,
            segment_size,
            src_ip: source,
        };
        if segments <= self.send_segments() && data.len() <= MAX_DATAGRAM {
            return self
                .transmit(&transmit(data, (segments > 1).then_some(stride)))
                .map_err(|err| SendError::new(err, 0));
        }
        segments_of(data, stride)
            .enumerate()
            .try_for_each(|(sent, datagram)| {
                self.transmit(&transmit(datagram, None))
                    .map_err(|err| SendError::new(err, sent))
            })
    }

    fn transmit(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        self.sock
            .try_io(|| self.state.try_send((&self.sock).into(), transmit))
    }
}

/// Reusable receive buffers for [`Reactor::recv`](crate::Reactor::recv);
/// allocated once by the caller, so a batch can be read while the reactor
/// sends and the receive path does not allocate.
pub struct RecvBatch {
    buf: Vec<u8>,
    meta: [RecvMeta; BATCH_SIZE],
    len: usize,
}

impl RecvBatch {
    /// Allocates buffers for a full batch of maximum-size datagrams.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: vec![0; BATCH_SIZE * MAX_DATAGRAM],
            meta: [RecvMeta::default(); BATCH_SIZE],
            len: 0,
        }
    }

    /// Empties the batch, for a receive that read nothing.
    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Iterates over what the last receive filled in.
    pub fn iter(&self) -> impl Iterator<Item = Received<'_>> {
        self.buf
            .as_chunks::<MAX_DATAGRAM>()
            .0
            .iter()
            .zip(self.meta.iter().take(self.len))
            .map(|(buf, meta)| Received {
                from: meta.addr,
                local: meta.dst_ip.map(|ip| ip.to_canonical()),
                // A length beyond the buffer would be a fault of the layer
                // below; the whole buffer is then the most that was received.
                data: buf.get(..meta.len).unwrap_or(buf),
                stride: meta.stride,
            })
    }
}

impl Default for RecvBatch {
    fn default() -> Self {
        Self::new()
    }
}

/// How many datagrams one system call can move on a socket; 1 means no
/// offload.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offload {
    /// Datagrams one send call can carry through segmentation offload. It can
    /// fall at run time when the kernel refuses segmentation.
    pub send_segments: usize,
    /// Datagrams one receive buffer can hold through receive coalescing.
    pub recv_segments: usize,
}

/// One or more datagrams from one sender. The kernel may coalesce a burst
/// into one buffer; `stride` marks the boundaries.
#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub struct Received<'a> {
    /// Who sent the datagrams.
    pub from: SocketAddr,
    /// The local address they were sent to, which for a socket bound to a
    /// wildcard address tells which of the host's addresses the sender used;
    /// IPv4 also on a dual-stack socket. `None` where the platform does not
    /// report it. Replies sent from it with
    /// [`Reactor::send_from`](crate::Reactor::send_from) reach the sender
    /// from the address it sent to.
    pub local: Option<IpAddr>,
    /// The datagrams, back to back.
    pub data: &'a [u8],
    /// Size of each datagram in `data`; the last one may be shorter.
    pub stride: usize,
}

impl<'a> Received<'a> {
    /// Iterates over the individual datagrams.
    pub fn datagrams(&self) -> impl Iterator<Item = &'a [u8]> + use<'a> {
        segments_of(self.data, self.stride)
    }
}

/// Splits `data` into datagrams of `stride` bytes. Empty data is one empty
/// datagram, which is valid UDP.
fn segments_of(data: &[u8], stride: usize) -> impl Iterator<Item = &[u8]> {
    std::iter::once(data)
        .filter(|data| data.is_empty())
        .chain(data.chunks(stride.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_coalesced_data_at_the_stride() {
        let split = |data: &'static [u8], stride| segments_of(data, stride).collect::<Vec<_>>();
        assert_eq!(split(b"", 0), [b""]);
        assert_eq!(split(b"", 3), [b""]);
        assert_eq!(split(b"abc", 3), [b"abc"]);
        assert_eq!(split(b"abcdefg", 3), [&b"abc"[..], b"def", b"g"]);
    }

    /// Every length up to 40 at every stride: the pieces are the data, in
    /// order, each a full stride except possibly the last, and there is
    /// always at least one.
    #[test]
    fn segments_cover_the_data_at_every_stride() {
        let bytes: Vec<u8> = (0..40).collect();
        for len in 0..=bytes.len() {
            for stride in 0..=len + 2 {
                let data = &bytes[..len];
                let segments: Vec<&[u8]> = segments_of(data, stride).collect();
                let size = stride.max(1);
                assert_eq!(segments.concat(), data, "{len} bytes at {stride}");
                assert_eq!(segments.len(), len.div_ceil(size).max(1));
                let (last, full) = segments.split_last().unwrap();
                assert!(full.iter().all(|segment| segment.len() == size));
                assert!(last.len() <= size && last.is_empty() == data.is_empty());
            }
        }
    }
}
