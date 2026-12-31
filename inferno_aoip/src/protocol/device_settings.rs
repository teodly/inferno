use crate::protocol::req_resp::HEADER_LENGTH;

pub const OPCODE: u16 = 0x1100;

pub const SAMPLE_RATE: u16 = 0x8020;
pub const CONFIGURED_LATENCY_NS: u16 = 0x8205;
pub const ACTIVE_LATENCY_NS: u16 = 0x8301;

/// The request is either empty (all settings wanted) or a number of items (u16) and that many setting IDs (u16).
/// The response is the number of items twice (u8), a (setting ID, offset of its u32 value in the packet) pair
/// for each of them, padding and values. A setting that is not available is answered with a (0, setting ID) pair.
pub fn make_response(request: &[u8], available: &[(u16, u32)]) -> Vec<u8> {
  let ids: Vec<u16> = if request.len() >= 2 {
    let count: usize = u16::from_be_bytes([request[0], request[1]]).into();
    request[2..].chunks_exact(2).take(count.min(255)).map(|b| u16::from_be_bytes([b[0], b[1]])).collect()
  } else {
    available.iter().map(|(id, _)| *id).collect()
  };

  let mut values_offset = HEADER_LENGTH + 2 + ids.len() * 4;
  values_offset = values_offset.next_multiple_of(4);

  let mut response = vec![ids.len() as u8, ids.len() as u8];
  let mut values = vec![];
  for id in ids {
    let (first, second) = match available.iter().find(|(available_id, _)| *available_id == id) {
      Some((_, value)) => {
        let offset = values_offset + values.len();
        values.extend_from_slice(&value.to_be_bytes());
        (id, offset as u16)
      }
      None => (0, id),
    };
    response.extend_from_slice(&first.to_be_bytes());
    response.extend_from_slice(&second.to_be_bytes());
  }
  response.resize(values_offset - HEADER_LENGTH, 0);
  response.extend_from_slice(&values);
  response
}

#[cfg(test)]
mod tests {
  use super::*;

  const AVAILABLE: [(u16, u32); 2] = [(SAMPLE_RATE, 48000), (CONFIGURED_LATENCY_NS, 1_000_000)];

  #[test]
  fn empty_request_returns_everything() {
    assert_eq!(
      make_response(&[], &AVAILABLE),
      [2, 2, 0x80, 0x20, 0, 20, 0x82, 0x05, 0, 24, 0, 0, 0xbb, 0x80, 0x00, 0x0f, 0x42, 0x40]
    );
  }

  #[test]
  fn requested_order_is_kept_and_unavailable_is_marked() {
    assert_eq!(
      make_response(&[0, 2, 0x82, 0x18, 0x82, 0x05], &AVAILABLE),
      [2, 2, 0, 0, 0x82, 0x18, 0x82, 0x05, 0, 20, 0x00, 0x0f, 0x42, 0x40]
    );
  }

  #[test]
  fn truncated_request_does_not_panic() {
    assert_eq!(make_response(&[0, 9, 0x82, 0x18, 0x82], &AVAILABLE), [1, 1, 0, 0, 0x82, 0x18]);
  }
}
