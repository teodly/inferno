use crate::{common::*, device_info::DeviceInfo};
use std::{
  collections::BTreeMap,
  error::Error,
  io,
  net::{Ipv4Addr, SocketAddr, SocketAddrV4},
  pin::pin,
  str::{self},
  sync::Arc,
  time::Duration,
};

use futures::{
  future::{select, Either},
  FutureExt,
};
use searchfire::{
  discovery::DiscoveryBuilder,
  dns::{
    op::DnsResponse,
    rr::{Name, RecordType},
  },
  net::{IpVersion, TargetInterface},
};

pub type TxtEntries = BTreeMap<String, String>;

#[derive(Debug)]
pub struct AdvertisedService {
  pub addr: SocketAddr,
  pub properties: TxtEntries,
}

#[derive(Debug, Clone)]
pub struct PointerToMulticast {
  pub tx_hostname: String,
  pub bundle_id: usize,
  pub channel_in_bundle: usize,
}

#[derive(Debug, Clone)]
pub struct AdvertisedBundle {
  pub tx_channels_per_flow: usize,
  pub tx_bundle_id: u16,
  pub bits_per_sample: u32,
  pub fpp: u16,
  pub min_rx_latency_ns: usize,
  pub media_addr: SocketAddr,
}

#[derive(Debug, Clone)]
pub struct AdvertisedChannel {
  pub addr: SocketAddr,
  pub tx_channels_per_flow: usize,
  pub tx_channel_id: u16,
  pub bits_per_sample: u32,
  pub dbcp1: u16,
  /// minimum Frames Per Packet supported by transmitter (Frame = single samples of all channels)
  pub fpp_min: u16,
  /// maximum Frames Per Packet supported by transmitter (Frame = single samples of all channels)
  pub fpp_max: u16,
  pub min_rx_latency_ns: usize,
  /// transmitter accepts flow requests with destinations in both primary and secondary network
  pub redundant: bool,
  pub multicast: Option<PointerToMulticast>,
}

pub fn self_origin_from_self_info(self_info: &DeviceInfo) -> Vec<u8> {
  (hex::encode(self_info.factory_device_id) + "," + &self_info.process_id.to_string()).into()
}

pub struct MdnsClient {
  listen_ip: Ipv4Addr,
  self_origin: Vec<u8>,
  self_info: Arc<DeviceInfo>,
}

impl MdnsClient {
  pub fn new(self_info: Arc<DeviceInfo>) -> Self {
    Self {
      listen_ip: self_info.ip_address,
      self_origin: self_origin_from_self_info(&self_info),
      self_info,
    }
  }
  async fn do_single_query(
    &self,
    listen_ip: Ipv4Addr,
    types: &[RecordType],
    fqdn: &Name,
    timeout: Duration,
  ) -> Result<DnsResponse, Box<dyn Error>> {
    DiscoveryBuilder::new()
      .interface_v4(TargetInterface::Specific(listen_ip))
      .loopback()
      .build(IpVersion::V4)
      .map_err(|e| Box::new(e))?
      .single_query(types, fqdn, timeout, |origin_addr, response| {
        if let (Some(_), std::net::IpAddr::V4(addr)) = (&self.self_info.secondary, origin_addr.ip()) {
          // socket bound to 0.0.0.0 receives multicasts from all networks joined by any process
          if self.self_info.local_ip_towards(addr) != listen_ip {
            debug!("ignoring response from {addr}, it's in the other network than {listen_ip}");
            return false;
          }
        }
        let is_local = match origin_addr.ip() {
          std::net::IpAddr::V4(addr) => addr.is_loopback() || addr == listen_ip,
          _ => false,
        };
        if is_local {
          let response_origin_fqdn = Name::from_labels(["_inferno-response-origin", "local"]).unwrap();
          for rr in response.additionals() {
            if rr.name() == &response_origin_fqdn {
              if let Some(data) = rr.data() {
                if let Some(txt) = data.as_txt() {
                  if let Some(data) = txt.txt_data().get(0) {
                    if data.eq_ignore_ascii_case(&self.self_origin) {
                      debug!("got answer from self, ignoring this response");
                      return false;
                    } else {
                      debug!("got local answer from other instance, considering");
                      return true;
                    }
                  }
                }
              }
            }
          }
          true
        } else {
          true
        }
      })
      .await
      .map_err(|e| Box::new(e).into())
  }
  async fn a_record_exists_single_check(
    &self,
    fqdn_parts: &[&str],
    timeout: Duration,
  ) -> Result<bool, Box<dyn Error>> {
    let fqdn = Name::from_labels(fqdn_parts.iter().map(|&s| s.as_bytes())).map_err(|e| Box::new(e))?;
    match self.do_single_query(self.listen_ip, &[RecordType::A], &fqdn, timeout).await {
      Ok(response) => {
        for record in response.answers() {
          if record.name().to_lowercase() == fqdn.to_lowercase() {
            return Ok(true);
          }
        }
        Ok(true)
      }
      Err(_e) => Ok(false), // TODO: sometimes error may be other than timeout, handle that
    }
  }
  pub async fn a_record_exists(&self, fqdn_parts: &[&str]) -> Result<bool, Box<dyn Error>> {
    debug!("checking if A record exists: {fqdn_parts:?}");
    for _ in 0..3 {
      let r = self.a_record_exists_single_check(fqdn_parts, Duration::from_millis(400)).await?;
      if r {
        return Ok(r);
      };
    }
    Ok(false)
  }
  pub async fn is_multicast_ip_already_used(&self, addr: Ipv4Addr) -> Result<bool, Box<dyn Error>> {
    let octets = addr.octets();
    let name = [
      &octets[3].to_string(),
      &octets[2].to_string(),
      &octets[1].to_string(),
      &octets[0].to_string(),
      "in-addr",
      "local",
    ];
    self.a_record_exists(&name).await
  }

  /// Resolve a service in the primary network, or in the secondary one if it isn't available in the primary
  pub async fn query(&self, fqdn_parts: &[&str]) -> Result<AdvertisedService, Box<dyn Error>> {
    let secondary_ip = match self.self_info.secondary_ip() {
      Some(ip) => ip,
      None => return self.query_in_network(self.listen_ip, fqdn_parts).await,
    };
    // Ask in both networks at once, so that a failure of the primary network doesn't double the waiting time
    let in_primary =
      self.query_in_network(self.listen_ip, fqdn_parts).map(|r| r.map_err(|e| e.to_string()));
    let in_secondary =
      self.query_in_network(secondary_ip, fqdn_parts).map(|r| r.map_err(|e| e.to_string()));
    match select(pin!(in_primary), pin!(in_secondary)).await {
      Either::Left((Ok(service), _)) => Ok(service),
      Either::Left((Err(_), in_secondary)) => in_secondary.await.map_err(|e| e.into()),
      Either::Right((secondary_result, in_primary)) => {
        in_primary.await.or(secondary_result).map_err(|e| e.into())
      }
    }
  }

  async fn query_in_network(
    &self,
    listen_ip: Ipv4Addr,
    fqdn_parts: &[&str],
  ) -> Result<AdvertisedService, Box<dyn Error>> {
    debug!("resolving {fqdn_parts:?} using {listen_ip}");
    let fqdn = Name::from_labels(fqdn_parts.iter().map(|&s| s.as_bytes())).map_err(|e| Box::new(e))?;
    let response = self
      .do_single_query(listen_ip, &[RecordType::SRV, RecordType::TXT], &fqdn, Duration::from_secs(3))
      .await?;
    let mut target = None;
    let mut properties = BTreeMap::new();
    for record in response.answers() {
      if record.name().to_lowercase() != fqdn.to_lowercase() {
        continue;
      }
      if let Some(rdata) = record.data() {
        if let Some(srv) = rdata.as_srv() {
          target = Some((srv.target(), srv.port()));
        } else if let Some(txt) = rdata.as_txt() {
          for txtbytes in txt.txt_data().iter() {
            let s = str::from_utf8(txtbytes).map_err(Box::new)?;
            if let Some((key, value)) = s.split_once("=") {
              properties.insert(key.to_owned(), value.to_owned());
            }
          }
        }
      }
    }
    if let Some((name, port)) = target {
      for record in response.additionals() {
        if record.name().to_lowercase() != name.to_lowercase() {
          continue;
        }
        if let Some(rdata) = record.data() {
          if let Some(a) = rdata.as_a() {
            return Ok(AdvertisedService {
              addr: SocketAddr::new(std::net::IpAddr::V4(*a), port),
              properties,
            });
          }
        }
      }
      // if at this point we haven't returned from this method,
      // it means that additional A record wasn't contained in the response
      let a_response =
        self.do_single_query(listen_ip, &[RecordType::A], &name, Duration::from_secs(3)).await?;
      for record in a_response.answers() {
        if record.name().to_lowercase() != name.to_lowercase() {
          continue;
        }
        if let Some(rdata) = record.data() {
          if let Some(a) = rdata.as_a() {
            return Ok(AdvertisedService {
              addr: SocketAddr::new(std::net::IpAddr::V4(*a), port),
              properties,
            });
          }
        }
      }
    }
    return Err(Box::new(io::Error::from(io::ErrorKind::NotFound)));
  }

  fn parse_int_from_dict(dict: &BTreeMap<String, String>, key: &str) -> Result<usize, Box<dyn Error>> {
    match dict.get(key) {
      Some(s) => {
        let result =
          if s.starts_with("0x") { usize::from_str_radix(&s[2..], 16) } else { s.parse::<usize>() };
        match result {
          Ok(v) => Ok(v),
          Err(e) => {
            error!("unable to parse {key}={s}");
            return Err(Box::new(e));
          }
        }
      }
      None => {
        error!("{key} not found in dns response");
        return Err(Box::new(io::Error::from(io::ErrorKind::NotFound)));
      }
    }
  }

  pub async fn query_chan(
    &self,
    tx_hostname: &str,
    tx_channel_name: &str,
  ) -> Result<AdvertisedChannel, Box<dyn Error>> {
    let full_name = format!("{}@{}", tx_channel_name, tx_hostname);
    let fqdn = [&full_name, "_netaudio-chan", "_udp", "local"];
    let result = self.query(&fqdn).await?;
    let parse_int =
      |key| -> Result<usize, Box<dyn Error>> { Self::parse_int_from_dict(&result.properties, key) };
    let mut multicast = None;
    for (key, value) in &result.properties {
      if key.starts_with("b.") {
        multicast = Some(PointerToMulticast {
          tx_hostname: tx_hostname.to_owned(),
          bundle_id: match key[2..].parse::<usize>() {
            Ok(v) => v,
            Err(_e) => {
              error!("Unable to parse multicast bundle key {key}");
              break;
            }
          },
          channel_in_bundle: match value.parse::<usize>() {
            Ok(v) if v > 0 => v - 1,
            _ => {
              error!("Unable to parse multicast bundle value {value}");
              break;
            }
          },
        });
        break;
      }
    }
    let (fpp1, fpp2) = result
      .properties
      .get("fpp")
      .ok_or(Box::new(io::Error::from(io::ErrorKind::NotFound)))?
      .split_once(",")
      .ok_or(Box::new(io::Error::from(io::ErrorKind::InvalidData)))?;
    return Ok(AdvertisedChannel {
      addr: result.addr,
      tx_channels_per_flow: parse_int("nchan")?,
      tx_channel_id: parse_int("id")? as u16,
      bits_per_sample: parse_int("enc").or_else(|_| parse_int("en"))? as u32,
      dbcp1: parse_int("dbcp1")? as u16,
      fpp_min: fpp2.parse()?,
      fpp_max: fpp1.parse()?,
      min_rx_latency_ns: parse_int("latency_ns")?,
      redundant: result.properties.contains_key("nred") && parse_int("nred")? > 0,
      multicast,
    });
  }

  pub async fn query_bund(&self, full_name: &str) -> Result<AdvertisedBundle, Box<dyn Error>> {
    let fqdn = [full_name, "_netaudio-bund", "_udp", "local"];
    let result = self.query(&fqdn).await?;
    let parse_int =
      |key| -> Result<usize, Box<dyn Error>> { Self::parse_int_from_dict(&result.properties, key) };
    let ip =
      result.properties.get("a.0").ok_or(Box::new(io::Error::from(io::ErrorKind::NotFound)))?.parse()?;
    let port =
      result.properties.get("p.0").ok_or(Box::new(io::Error::from(io::ErrorKind::NotFound)))?.parse()?;
    let media_addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
    return Ok(AdvertisedBundle {
      tx_channels_per_flow: parse_int("nchan")?,
      tx_bundle_id: parse_int("id")? as u16,
      bits_per_sample: parse_int("enc").or_else(|_| parse_int("en"))? as u32,
      fpp: parse_int("fpp")? as u16,
      min_rx_latency_ns: parse_int("latency_ns")?,
      media_addr,
    });
  }
}
