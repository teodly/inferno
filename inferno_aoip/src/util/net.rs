use log::{error, info};

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tokio::{net::UdpSocket, select, sync::broadcast::Receiver};

pub const MTU: usize = 1500;
const PACKET_BUFFER_SIZE: usize = MTU;
pub const MAX_PAYLOAD_BYTES: usize = 1400; // ???

pub struct ReceiveBuffer {
  buff: [u8; PACKET_BUFFER_SIZE],
  secondary_buff: [u8; PACKET_BUFFER_SIZE],
}

impl ReceiveBuffer {
  pub fn new() -> Self {
    Self { buff: [0u8; PACKET_BUFFER_SIZE], secondary_buff: [0u8; PACKET_BUFFER_SIZE] }
  }
}

async fn recv_from_optional(
  socket: &Option<UdpSocket>,
  buff: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
  match socket {
    Some(socket) => socket.recv_from(buff).await,
    None => std::future::pending().await,
  }
}

/// UDP server listening on our primary address and, if we have one, also on the secondary address
pub struct UdpSocketWrapper {
  socket: Option<UdpSocket>,
  secondary_socket: Option<UdpSocket>,
  /// whether the last packet was received by the secondary socket, so that we know where to send the response
  last_received_by_secondary: bool,
  listen_addr: Ipv4Addr,
  listen_port: u16,
  shutdown: Receiver<()>,
  dowork: bool,
  recv_buff: [u8; PACKET_BUFFER_SIZE],
}

impl UdpSocketWrapper {
  pub async fn new(
    listen_addr: Option<Ipv4Addr>,
    secondary_listen_addr: Option<Ipv4Addr>,
    listen_port: u16,
    shutdown: Receiver<()>,
  ) -> UdpSocketWrapper {
    let listen_addr = listen_addr.unwrap_or(Ipv4Addr::new(0, 0, 0, 0));
    let socket_opt =
      UdpSocket::bind(SocketAddr::new(std::net::IpAddr::V4(listen_addr), listen_port)).await;
    let socket = socket_opt.expect("error starting really needed listener");
    // TODO MAY PANIC: this error should be non-fatal because some apps may use Inferno as an optional audio I/O
    let listen_port = socket.local_addr().unwrap().port();
    let secondary_socket = match secondary_listen_addr {
      Some(addr) => UdpSocket::bind(SocketAddr::new(IpAddr::V4(addr), listen_port))
        .await
        .map_err(|e| error!("unable to listen on secondary address {addr}:{listen_port}: {e:?}"))
        .ok(),
      None => None,
    };
    UdpSocketWrapper {
      listen_addr,
      socket: Some(socket),
      secondary_socket,
      last_received_by_secondary: false,
      listen_port,
      shutdown,
      dowork: true,
      recv_buff: [0; PACKET_BUFFER_SIZE],
    }
  }

  pub fn should_work(&self) -> bool {
    self.dowork
  }

  pub fn port(&self) -> u16 {
    self.listen_port
  }

  pub async fn recv<'a>(&mut self, recv_buff: &'a mut ReceiveBuffer) -> Option<(SocketAddr, &'a [u8])> {
    let socket = match &self.socket {
      Some(s) => s,
      None => {
        return None;
      }
    };
    let ReceiveBuffer { buff, secondary_buff } = recv_buff;
    let (result, buff, by_secondary) = select! {
      r = socket.recv_from(buff) => (r, buff, false),
      r = recv_from_optional(&self.secondary_socket, secondary_buff) => (r, secondary_buff, true),
      _ = self.shutdown.recv() => {
        self.dowork = false;
        return None;
      }
    };
    match result {
      Ok((len_recv, src)) => {
        self.last_received_by_secondary = by_secondary;
        Some((src, &buff[..len_recv]))
      }
      Err(e) => {
        error!("error receiving from socket: {e:?}");
        None
      }
    }
  }

  /// Send a response to the last received packet, using the network it came from
  pub async fn respond(&self, dst: &SocketAddr, packet: &[u8]) {
    let socket = if self.last_received_by_secondary { &self.secondary_socket } else { &self.socket };
    Self::send_using(socket, dst, packet).await;
  }

  /// Send a (multicast) packet to both networks
  pub async fn send_to_all_networks(&self, dst: &SocketAddr, packet: &[u8]) {
    Self::send_using(&self.socket, dst, packet).await;
    if self.secondary_socket.is_some() {
      Self::send_using(&self.secondary_socket, dst, packet).await;
    }
  }

  async fn send_using(socket: &Option<UdpSocket>, dst: &SocketAddr, packet: &[u8]) {
    let socket = match socket {
      Some(s) => s,
      None => {
        info!("shutting down, discarding message to send");
        return;
      }
    };
    if let Err(e) = socket.send_to(packet, dst).await {
      error!("send error (ignoring): {e:?}");
    }
  }
}

pub async fn create_tokio_udp_socket(self_ip: Ipv4Addr) -> tokio::io::Result<(UdpSocket, u16)> {
  let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(self_ip), 0)).await?;
  let port = socket.local_addr()?.port();
  return Ok((socket, port));
}

/// Create a nonblocking socket for a flow which uses both networks.
/// On Linux it's possible even if the network is down and `self_ip` isn't assigned to the interface at the moment.
/// The socket will start working when the address comes back.
pub fn create_redundant_udp_socket(self_ip: Ipv4Addr) -> std::io::Result<std::net::UdpSocket> {
  let socket =
    socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
  #[cfg(target_os = "linux")]
  socket.set_freebind(true)?;
  socket.set_nonblocking(true)?;
  socket.bind(&SocketAddr::new(IpAddr::V4(self_ip), 0).into())?;
  Ok(socket.into())
}

pub fn create_mio_udp_socket(self_ip: Ipv4Addr) -> std::io::Result<(mio::net::UdpSocket, u16)> {
  let socket = mio::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(self_ip), 0))?;
  let port = socket.local_addr()?.port();
  return Ok((socket, port));
}
