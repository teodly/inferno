use std::{net::Ipv4Addr, time::Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterfaceTraffic {
  pub tx_bytes_per_second: u32,
  pub rx_bytes_per_second: u32,
  pub tx_errors: u32,
  pub rx_errors: u32,
}

#[derive(Clone, Copy)]
struct Counters {
  tx_bytes: u64,
  rx_bytes: u64,
  tx_errors: u64,
  rx_errors: u64,
}

/// Traffic of the whole network interface that owns our IP address, so it includes other programs.
/// Counters come from Linux sysfs. On other systems there is nothing to report.
pub struct InterfaceStats {
  interface_name: Option<String>,
  previous: Option<(Instant, Counters)>,
}

fn per_second(before: u64, now: u64, seconds: f64) -> u32 {
  // float to int casts saturate
  (now.saturating_sub(before) as f64 / seconds).round() as u32
}

fn traffic_between(before: &Counters, now: &Counters, seconds: f64) -> InterfaceTraffic {
  InterfaceTraffic {
    tx_bytes_per_second: per_second(before.tx_bytes, now.tx_bytes, seconds),
    rx_bytes_per_second: per_second(before.rx_bytes, now.rx_bytes, seconds),
    tx_errors: now.tx_errors.min(u32::MAX.into()) as u32,
    rx_errors: now.rx_errors.min(u32::MAX.into()) as u32,
  }
}

impl InterfaceStats {
  pub fn new(ip_address: Ipv4Addr) -> Self {
    let interface_name = netdev::get_interfaces()
      .into_iter()
      .find(|iface| iface.ipv4.iter().any(|network| network.addr() == ip_address))
      .map(|iface| iface.name);
    Self { interface_name, previous: None }
  }

  fn read_counters(&self) -> Option<Counters> {
    let name = self.interface_name.as_ref()?;
    let read = |counter: &str| -> Option<u64> {
      std::fs::read_to_string(format!("/sys/class/net/{name}/statistics/{counter}"))
        .ok()?
        .trim()
        .parse()
        .ok()
    };
    Some(Counters {
      tx_bytes: read("tx_bytes")?,
      rx_bytes: read("rx_bytes")?,
      tx_errors: read("tx_errors")?,
      rx_errors: read("rx_errors")?,
    })
  }

  /// Average since the previous call. None on the first call.
  pub fn poll(&mut self) -> Option<InterfaceTraffic> {
    let counters = self.read_counters()?;
    let now = Instant::now();
    let (before_time, before) = self.previous.replace((now, counters))?;
    let seconds = now.duration_since(before_time).as_secs_f64();
    (seconds > 0.0).then(|| traffic_between(&before, &counters, seconds))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn counters(tx_bytes: u64, rx_bytes: u64) -> Counters {
    Counters { tx_bytes, rx_bytes, tx_errors: 2, rx_errors: u64::MAX }
  }

  #[test]
  fn traffic_is_averaged_over_time() {
    let traffic = traffic_between(&counters(1000, 5000), &counters(3000, 5000), 2.0);
    assert_eq!(
      traffic,
      InterfaceTraffic {
        tx_bytes_per_second: 1000,
        rx_bytes_per_second: 0,
        tx_errors: 2,
        rx_errors: u32::MAX
      }
    );
  }

  #[test]
  fn counter_reset_gives_zero() {
    let traffic = traffic_between(&counters(3000, 3000), &counters(10, 10), 1.0);
    assert_eq!((traffic.tx_bytes_per_second, traffic.rx_bytes_per_second), (0, 0));
  }
}
