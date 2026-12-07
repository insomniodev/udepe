//! Measuring tools for udepe: the payload header shared by the load
//! generator and its reports, and the pieces the generator is built from.
//!
//! Nothing here depends on udepe itself: the tools measure it from outside,
//! over the network, as any other client and upstream would.

pub mod args;
pub mod cli;
pub mod histogram;
pub mod load;
pub mod window;

/// First four bytes of every generated payload.
pub const MAGIC: [u8; 4] = *b"UDPB";

/// Length of the encoded [`Header`]; payloads are never shorter.
pub const HEADER_LEN: usize = 24;

/// The start of every generated payload, big-endian on the wire:
/// magic (4) | client id u32 | sequence u64 | send time u64. Zero padding
/// follows up to the payload size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Which generator client sent the datagram.
    pub client: u32,
    /// Position of the datagram in its client's stream, from 0.
    pub seq: u64,
    /// Nanoseconds since the generator started, on its monotonic clock.
    pub sent_ns: u64,
}

impl Header {
    /// Encodes the header.
    #[must_use]
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0; HEADER_LEN];
        out[..4].copy_from_slice(&MAGIC);
        out[4..8].copy_from_slice(&self.client.to_be_bytes());
        out[8..16].copy_from_slice(&self.seq.to_be_bytes());
        out[16..24].copy_from_slice(&self.sent_ns.to_be_bytes());
        out
    }

    /// Decodes the header at the start of `payload`, ignoring what follows
    /// it. Returns `None` if the payload is too short or the magic is wrong.
    #[must_use]
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (head, _) = payload.split_first_chunk::<HEADER_LEN>()?;
        if head[..4] != MAGIC {
            return None;
        }
        let (client, rest) = head[4..].split_first_chunk::<4>()?;
        let (seq, rest) = rest.split_first_chunk::<8>()?;
        let (sent_ns, _) = rest.split_first_chunk::<8>()?;
        Some(Self {
            client: u32::from_be_bytes(*client),
            seq: u64::from_be_bytes(*seq),
            sent_ns: u64::from_be_bytes(*sent_ns),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: Header = Header {
        client: 0x0102_0304,
        seq: 0x0506_0708_090a_0b0c,
        sent_ns: 0x0d0e_0f10_1112_1314,
    };

    #[test]
    fn encodes_big_endian_after_the_magic() {
        let expected: [u8; HEADER_LEN] = [
            b'U', b'D', b'P', b'B', 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
            19, 20,
        ];
        assert_eq!(SAMPLE.encode(), expected);
    }

    #[test]
    fn decodes_what_it_encodes_ignoring_padding() {
        let mut payload = SAMPLE.encode().to_vec();
        assert_eq!(Header::decode(&payload), Some(SAMPLE));
        payload.extend_from_slice(&[0; 40]);
        assert_eq!(Header::decode(&payload), Some(SAMPLE));
    }

    #[test]
    fn rejects_short_payloads_and_wrong_magic() {
        let payload = SAMPLE.encode();
        assert_eq!(Header::decode(&payload[..HEADER_LEN - 1]), None);
        assert_eq!(Header::decode(&[]), None);
        let mut wrong = payload;
        wrong[0] = b'X';
        assert_eq!(Header::decode(&wrong), None);
    }
}
