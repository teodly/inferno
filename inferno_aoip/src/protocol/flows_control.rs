/*
start_code = 0x1102 = dbcp1

error responses:
opcode2 = 0103 = stream expired (i.e. no keepalives)
opcode2 = 0315 = too many tx flows
opcode2 = 0301 = sample rate mismatch
*/

use log::{error, warn};
use std::{
  error::Error,
  io::ErrorKind,
  net::{IpAddr, SocketAddr, SocketAddrV4},
  sync::{
    atomic::{AtomicU16, Ordering},
    Arc,
  },
  time::Duration,
};

use crate::device_info::DeviceInfo;
use crate::net_utils::MTU;
use bytebuffer::ByteBuffer;
use thiserror::Error;
use tokio::{
  net::UdpSocket,
  time::{timeout_at, Instant},
};

use super::req_resp::{make_packet, req_resp_packet, HEADER_LENGTH};

pub const PORT: u16 = 4455;

#[derive(Error, Debug)]
pub enum FlowControlError {
  #[error("flow not found")]
  FlowNotFound = 0x0103,
  #[error("too many TX flows")]
  TooManyTXFlows = 0x0315,
  #[error("sample rate mismatch")]
  SampleRateMismatch = 0x0301,
}

/// Content of the "request flow" packet (opcode 0x0100)
#[derive(Debug)]
pub struct FlowRequest {
  pub rx_hostname: String,
  pub rx_flow_name: String,
  pub sample_rate: u32,
  pub bits_per_sample: u32,
  pub fpp: u16,
  pub channel_indices: Vec<Option<usize>>,
  /// first is in the primary network, second (only in redundant flows) in the secondary
  pub destinations: Vec<SocketAddrV4>,
}

impl FlowRequest {
  /// Offsets in the packet are relative to its beginning so `packet` must include the header.
  pub fn parse(packet: &[u8]) -> Option<Self> {
    let read_u16 =
      |offset: usize| Some(u16::from_be_bytes(packet.get(offset..offset + 2)?.try_into().ok()?));
    let read_u32 =
      |offset: usize| Some(u32::from_be_bytes(packet.get(offset..offset + 4)?.try_into().ok()?));
    let read_str = |offset: usize| {
      let bytes = packet.get(offset..)?;
      let len = bytes.iter().position(|&b| b == 0)?;
      Some(std::str::from_utf8(&bytes[..len]).ok()?.to_owned())
    };
    let destinations_count = read_u16(HEADER_LENGTH + 10)? as usize;
    let channels_count = read_u16(HEADER_LENGTH + 12)? as usize;
    let destinations_offset = HEADER_LENGTH + 14;
    let channels_offset = destinations_offset + destinations_count * 2;
    let descriptor_offset = read_u16(channels_offset + channels_count * 2)? as usize;

    let destinations = (0..destinations_count)
      .map(|i| {
        let offset = read_u16(destinations_offset + i * 2)? as usize;
        let descriptor_type = read_u16(offset)?;
        if descriptor_type != 0x0802 {
          warn!("expected 0x0802, got {descriptor_type:#06x}");
        }
        Some(SocketAddrV4::new(read_u32(offset + 4)?.into(), read_u16(offset + 2)?))
      })
      .collect::<Option<Vec<_>>>()?;
    if destinations.is_empty() {
      return None;
    }
    Some(Self {
      rx_hostname: read_str(read_u16(HEADER_LENGTH)? as usize)?,
      rx_flow_name: read_str(read_u16(descriptor_offset + 6)? as usize)?,
      sample_rate: read_u32(HEADER_LENGTH + 2)?,
      bits_per_sample: read_u32(HEADER_LENGTH + 6)?,
      fpp: read_u16(descriptor_offset + 4)?,
      channel_indices: (0..channels_count)
        .map(|i| Some((read_u16(channels_offset + i * 2)? as usize).checked_sub(1)))
        .collect::<Option<Vec<_>>>()?,
      destinations,
    })
  }
}

pub struct FlowsControlClient {
  seqnum: AtomicU16,
  self_info: Arc<DeviceInfo>,
}

pub type FlowHandle = [u8; 6];

impl FlowsControlClient {
  pub fn new(self_info: Arc<DeviceInfo>) -> Self {
    Self { seqnum: AtomicU16::new(1), self_info }
  }
  async fn connect(&self, rem_addr: &SocketAddr) -> tokio::io::Result<UdpSocket> {
    let local_ip = match rem_addr.ip() {
      IpAddr::V4(remote_ip) => self.self_info.local_ip_towards(remote_ip),
      IpAddr::V6(_) => self.self_info.ip_address,
    };
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(local_ip), 0)).await?;
    socket.connect(rem_addr).await?;
    return Ok(socket);
  }
  fn write_channels(buffer: &mut ByteBuffer, channels: &[Option<u16>]) {
    for ch in channels {
      buffer.write_u16(ch.unwrap_or(0));
    }
  }
  async fn send_and_wait_for_reply<'a>(
    &self,
    recvbuf: &'a mut [u8],
    socket: &UdpSocket,
    _start_code: u16, // looks like version number, so we don't use it, forcing our version instead
    opcode1: u16,
    content: &[u8],
  ) -> Result<req_resp_packet::View<&'a [u8]>, Box<dyn Error>> {
    let send_seqnum = self.seqnum.fetch_add(1, Ordering::AcqRel);
    let pkt_to_send = make_packet(recvbuf, /*start_code*/ 0x1102, send_seqnum, opcode1, 0, content);
    socket.send(pkt_to_send).await?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
      let recv_size = match timeout_at(deadline, socket.recv(recvbuf)).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
          return Err(Box::new(e));
        }
        Err(_) => {
          return Err(Box::new(std::io::Error::from(ErrorKind::TimedOut)));
        }
      };
      if recv_size < HEADER_LENGTH {
        return Err(Box::new(std::io::Error::from(ErrorKind::UnexpectedEof)));
      }
      {
        let resp = req_resp_packet::View::new(&recvbuf[..recv_size]);
        if resp.opcode1().read() == opcode1 && resp.seqnum().read() == send_seqnum {
          if resp.opcode2().read() == 1 {
            return Ok(req_resp_packet::View::new(&recvbuf[..recv_size]));
            // creating another View is necessary because https://users.rust-lang.org/t/solved-borrow-doesnt-drop-returning-this-value-requires-that/24182
          } else {
            error!("server returned error: {}", hex::encode(&resp.into_storage()));
            return Err(Box::new(std::io::Error::from(ErrorKind::InvalidData)));
          }
        } else {
          warn!("received spurious packet: {}", hex::encode(&resp.into_storage()));
        }
      }
    }
  }
  /// `destinations` - our media sockets: a single one, or primary & secondary (in this order) for a redundant flow
  fn make_flow_request(
    &self,
    sample_rate: u32,
    bits_per_sample: u32,
    fpp: u16,
    channels: &[Option<u16>],
    destinations: &[SocketAddrV4],
    rx_flow_name: &str,
  ) -> Vec<u8> {
    let mut body = ByteBuffer::new();
    let mut strings = ByteBuffer::new();
    let mut descriptor_offset = 0x1a + (destinations.len() + channels.len()) * 2;
    if destinations.len() > 1 {
      descriptor_offset = descriptor_offset.next_multiple_of(4);
    }
    let strings_offset = descriptor_offset + 20;
    body.write_u16(strings_offset as u16);
    strings.write_bytes(self.self_info.friendly_hostname.as_bytes());
    strings.write_u8(0);
    let rx_flow_name_offset = (strings.get_wpos() + strings_offset) as u16;
    strings.write_bytes(rx_flow_name.as_bytes());
    strings.write_u8(0);
    body.write_u32(sample_rate);
    body.write_u32(bits_per_sample);
    body.write_u16(destinations.len() as u16);
    body.write_u16(channels.len() as u16);
    while (strings.get_wpos() + strings_offset) % 8 != 0 {
      strings.write_u8(0);
    }
    for destination in destinations {
      body.write_u16((strings.get_wpos() + strings_offset) as u16);
      strings.write_u16(0x0802);
      strings.write_u16(destination.port());
      strings.write_bytes(&destination.ip().octets());
    }
    Self::write_channels(&mut body, channels);
    body.write_u16(descriptor_offset as u16);
    while body.get_wpos() + HEADER_LENGTH < descriptor_offset {
      body.write_u8(0);
    }
    body.write_u16(0x0a00);
    body.write_u16(0x0002);
    body.write_u16(fpp);
    body.write_u16(rx_flow_name_offset);
    /* for _ in 0..6 {
      body.write_u16(self.self_info.process_id); // XXX testing
    } */
    body.write_bytes(&[0; 12]); // XXX testing
    assert_eq!(body.get_wpos(), strings_offset - HEADER_LENGTH);
    body.write_bytes(strings.as_bytes());
    body.into_vec()
  }

  pub async fn request_flow(
    &self,
    rem_addr: &SocketAddr,
    dbcp1: u16,
    sample_rate: u32,
    bits_per_sample: u32,
    fpp: u16,
    channels: &[Option<u16>],
    destinations: &[SocketAddrV4],
    rx_flow_name: &str,
  ) -> Result<FlowHandle, Box<dyn Error>> {
    let socket = self.connect(rem_addr).await?;
    let body =
      self.make_flow_request(sample_rate, bits_per_sample, fpp, channels, destinations, rx_flow_name);
    let mut recvbuf = [0; MTU];
    let resp = self.send_and_wait_for_reply(&mut recvbuf, &socket, dbcp1, 0x0100, &body).await?;
    if resp.content().len() < 6 {
      return Err(Box::new(std::io::Error::from(ErrorKind::UnexpectedEof)));
    }
    let mut handle = [0u8; 6];
    handle.copy_from_slice(&resp.content()[0..6]);
    return Ok(handle);
  }

  pub async fn update_flow(
    &self,
    rem_addr: &SocketAddr,
    dbcp1: u16,
    handle: FlowHandle,
    channels: &[Option<u16>],
  ) -> Result<(), Box<dyn Error>> {
    let socket = self.connect(rem_addr).await?;
    let mut body = ByteBuffer::new();
    body.write_bytes(&handle);
    body.write_u16(channels.len() as u16);
    Self::write_channels(&mut body, channels);
    let mut recvbuf = [0; MTU];
    return self
      .send_and_wait_for_reply(&mut recvbuf, &socket, dbcp1, 0x0102, body.as_bytes())
      .await
      .map(|_| ());
  }

  pub async fn stop_flow(
    &self,
    rem_addr: &SocketAddr,
    dbcp1: u16,
    handle: FlowHandle,
  ) -> Result<(), Box<dyn Error>> {
    let socket = self.connect(rem_addr).await?;
    let mut body = ByteBuffer::new();
    body.write_bytes(&handle);
    let mut recvbuf = [0; MTU];
    return self
      .send_and_wait_for_reply(&mut recvbuf, &socket, dbcp1, 0x0101, body.as_bytes())
      .await
      .map(|_| ());
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use netdev::mac::MacAddr;
  use std::net::Ipv4Addr;

  fn minimal_device_info() -> DeviceInfo {
    DeviceInfo {
      ip_address: Ipv4Addr::new(127, 0, 0, 1),
      netmask: Ipv4Addr::new(0, 0, 0, 0),
      gateway: Ipv4Addr::new(0, 0, 0, 0),
      mac_address: MacAddr::zero(),
      link_speed: 0,
      secondary: None,
      board_name: String::new(),
      manufacturer: String::new(),
      model_name: String::new(),
      model_number: String::new(),
      factory_device_id: [0; 8],
      process_id: 0,
      vendor_string: String::new(),
      friendly_hostname: String::new(),
      factory_hostname: String::new(),
      rx_channels: Vec::new(),
      tx_channels: Vec::new(),
      bits_per_sample: 0,
      pcm_type: 0,
      latency_ns: 0,
      sample_rate: 0,
      arc_port: 0,
      cmc_port: 0,
      flows_control_port: 0,
      info_request_port: 0,
    }
  }

  #[test]
  fn write_channels_empty_writes_nothing() {
    let _client = FlowsControlClient::new(Arc::new(minimal_device_info()));
    let mut buffer = ByteBuffer::new();
    FlowsControlClient::write_channels(&mut buffer, &[]);
    assert_eq!(buffer.as_bytes(), &[]);
  }

  #[test]
  fn write_channels_some_none() {
    let _client = FlowsControlClient::new(Arc::new(minimal_device_info()));
    let mut buffer = ByteBuffer::new();
    FlowsControlClient::write_channels(&mut buffer, &[Some(1), Some(2), None, Some(4)]);
    assert_eq!(buffer.as_bytes(), &[0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x04]);
  }

  #[test]
  fn write_channels_many() {
    let _client = FlowsControlClient::new(Arc::new(minimal_device_info()));
    let mut buffer = ByteBuffer::new();
    let channels: Vec<Option<u16>> = (0..100).map(|i| Some(i)).collect();
    FlowsControlClient::write_channels(&mut buffer, &channels);
    assert_eq!(buffer.get_wpos(), 200);
  }

  fn round_trip(channels: &[Option<u16>], destinations: &[SocketAddrV4]) {
    let client = FlowsControlClient::new(Arc::new(minimal_device_info()));
    let body = client.make_flow_request(48000, 24, 16, channels, destinations, "5_0");
    let mut buffer = [0; MTU];
    let packet = make_packet(&mut buffer, 0x1102, 1, 0x0100, 0, &body);
    let request = FlowRequest::parse(packet).unwrap();
    assert_eq!(request.sample_rate, 48000);
    assert_eq!(request.bits_per_sample, 24);
    assert_eq!(request.fpp, 16);
    assert_eq!(request.rx_flow_name, "5_0");
    assert_eq!(request.destinations, destinations);
    let expected: Vec<Option<usize>> = channels.iter().map(|ch| ch.map(|id| id as usize - 1)).collect();
    assert_eq!(request.channel_indices, expected);
  }

  #[test]
  fn flow_request_round_trip() {
    let primary = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 14340);
    let secondary = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 14341);
    for channels in [&[Some(1)][..], &[Some(3), None], &[Some(1), None, Some(2)]] {
      round_trip(channels, &[primary]);
      round_trip(channels, &[primary, secondary]);
    }
  }

  // Requests captured from a Dante mixer (names and addresses changed), for 1 of 2 channels
  const CAPTURED_SINGLE: &str = "11020064000b0100000000480000bb800000001800010002005c00010000002014000002002000580000000000000000000000000003000000000000000000000000000000010000726564756e64616e742d6d6978657200350000000802\
    3811c0000201";
  const CAPTURED_REDUNDANT: &str = "11020070000501000000004c0000bb800000001800020002006000680001000000240000140000020020005c0000000000000000000000000003000000000000000000000000000000010000726564756e64616e742d6d697865720035000000\
    0802380dc00002010802380dc6336401";

  #[test]
  fn parse_captured_flow_requests() {
    let primary = Ipv4Addr::new(192, 0, 2, 1);
    let request = FlowRequest::parse(&hex::decode(CAPTURED_SINGLE).unwrap()).unwrap();
    assert_eq!(request.destinations, [SocketAddrV4::new(primary, 0x3811)]);
    assert_eq!(request.channel_indices, [Some(0), None]);
    assert_eq!(request.fpp, 32);

    let request = FlowRequest::parse(&hex::decode(CAPTURED_REDUNDANT).unwrap()).unwrap();
    assert_eq!(request.rx_hostname, "redundant-mixer");
    assert_eq!(request.rx_flow_name, "5");
    assert_eq!(request.channel_indices, [Some(0), None]);
    assert_eq!(request.fpp, 32);
    let secondary = Ipv4Addr::new(198, 51, 100, 1);
    assert_eq!(
      request.destinations,
      [SocketAddrV4::new(primary, 0x380d), SocketAddrV4::new(secondary, 0x380d)]
    );
  }

  #[test]
  fn truncated_flow_requests_are_rejected() {
    let packet = hex::decode(CAPTURED_REDUNDANT).unwrap();
    for len in 0..packet.len() {
      assert!(FlowRequest::parse(&packet[..len]).is_none(), "length {len}");
    }
  }
}
