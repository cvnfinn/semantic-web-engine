use crate::{PeekImageFrame, SemanticAlert, SemanticDiff, SemanticFrame};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 4-byte wire magic header (`SWE1`: Semantic Web Engine v1).
pub const WIRE_MAGIC: [u8; 4] = *b"SWE1";
pub const HEADER_LEN: usize = 10; // 4 magic + 1 kind + 1 flags + 4 payload_len
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Snapshot = 1,
    Diff = 2,
    Alert = 3,
    Peek = 4,
}

impl TryFrom<u8> for FrameKind {
    type Error = WireError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Snapshot),
            2 => Ok(Self::Diff),
            3 => Ok(Self::Alert),
            4 => Ok(Self::Peek),
            other => Err(WireError::UnknownFrameKind(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "wire_type", content = "payload", rename_all = "snake_case")]
pub enum WireMessage {
    Snapshot(SemanticFrame),
    Diff(SemanticDiff),
    Alert(SemanticAlert),
    Peek(PeekImageFrame),
}

impl WireMessage {
    pub fn kind(&self) -> FrameKind {
        match self {
            Self::Snapshot(_) => FrameKind::Snapshot,
            Self::Diff(_) => FrameKind::Diff,
            Self::Alert(_) => FrameKind::Alert,
            Self::Peek(_) => FrameKind::Peek,
        }
    }
}

#[derive(Debug, Error)]
pub enum WireError {
    #[error("incomplete frame: expected at least {expected} bytes, got {actual}")]
    Incomplete { expected: usize, actual: usize },
    #[error("invalid wire magic header")]
    InvalidMagic,
    #[error("unknown frame kind: {0}")]
    UnknownFrameKind(u8),
    #[error("frame payload length {0} exceeds maximum allowed {MAX_FRAME_BYTES}")]
    PayloadTooLarge(usize),
    #[error("messagepack encode error: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    #[error("messagepack decode error: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
}

/// Encode a `WireMessage` into a length-prefixed binary frame:
/// `[4B magic "SWE1"][1B kind][1B flags=0][4B big-endian length][MessagePack payload]`.
pub fn encode_frame(msg: &WireMessage) -> Result<Vec<u8>, WireError> {
    let payload = match msg {
        WireMessage::Snapshot(f) => rmp_serde::to_vec_named(f)?,
        WireMessage::Diff(d) => rmp_serde::to_vec_named(d)?,
        WireMessage::Alert(a) => rmp_serde::to_vec_named(a)?,
        WireMessage::Peek(p) => rmp_serde::to_vec_named(p)?,
    };
    if payload.len() > MAX_FRAME_BYTES {
        return Err(WireError::PayloadTooLarge(payload.len()));
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&WIRE_MAGIC);
    out.push(msg.kind() as u8);
    out.push(0u8); // flags reserved
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a single binary frame from the front of `buf`, returning `(message, bytes_consumed)`.
pub fn decode_frame(buf: &[u8]) -> Result<(WireMessage, usize), WireError> {
    if buf.len() < HEADER_LEN {
        return Err(WireError::Incomplete {
            expected: HEADER_LEN,
            actual: buf.len(),
        });
    }
    if buf[0..4] != WIRE_MAGIC {
        return Err(WireError::InvalidMagic);
    }
    let kind = FrameKind::try_from(buf[4])?;
    let _flags = buf[5];
    let payload_len = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as usize;
    if payload_len > MAX_FRAME_BYTES {
        return Err(WireError::PayloadTooLarge(payload_len));
    }
    let total = HEADER_LEN + payload_len;
    if buf.len() < total {
        return Err(WireError::Incomplete {
            expected: total,
            actual: buf.len(),
        });
    }
    let payload = &buf[HEADER_LEN..total];
    let msg = match kind {
        FrameKind::Snapshot => WireMessage::Snapshot(rmp_serde::from_slice(payload)?),
        FrameKind::Diff => WireMessage::Diff(rmp_serde::from_slice(payload)?),
        FrameKind::Alert => WireMessage::Alert(rmp_serde::from_slice(payload)?),
        FrameKind::Peek => WireMessage::Peek(rmp_serde::from_slice(payload)?),
    };
    Ok((msg, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    #[test]
    fn roundtrip_snapshot_and_streaming_buffer() {
        let frame = SemanticFrame {
            version: 1,
            timestamp_ms: 1000,
            url: "https://shop.example/cart".into(),
            title: "Checkout".into(),
            origin: "https://shop.example".into(),
            viewport: ViewportMetrics::default(),
            loading_mode: LoadingMode::Lean,
            nodes: vec![SemanticNode {
                ir_id: 0,
                stable_key: 42,
                handle: Some(1),
                role: SemanticRole::Button,
                label: "Buy".into(),
                value: None,
                placeholder: None,
                options: vec![],
                clues: vec![],
                rect_px: Rect::new(10.0, 20.0, 100.0, 40.0),
                z_index: 0,
                stacking_layer: 1,
                state: NodeState {
                    primary: true,
                    ..Default::default()
                },
                href: None,
                frame_origin: None,
                parent: None,
                children: vec![],
            }],
            roots: vec![0],
            occluded_regions: vec![],
            offscreen: OffscreenSummary::default(),
            hygiene: HygieneReport::default(),
        };

        let alert = SemanticAlert {
            kind: AlertKind::ModalOpened,
            message: "Verify Address".into(),
            related_handle: None,
        };

        let mut stream = encode_frame(&WireMessage::Snapshot(frame.clone())).unwrap();
        let b2 = encode_frame(&WireMessage::Alert(alert.clone())).unwrap();
        stream.extend_from_slice(&b2);

        let (m1, n1) = decode_frame(&stream).unwrap();
        assert_eq!(m1, WireMessage::Snapshot(frame));
        let (m2, n2) = decode_frame(&stream[n1..]).unwrap();
        assert_eq!(m2, WireMessage::Alert(alert));
        assert_eq!(n1 + n2, stream.len());
    }

    #[test]
    fn rejects_corrupt_truncated_and_oversized_frames() {
        assert!(matches!(
            decode_frame(b"BAD1\x01\x00\x00\x00\x00\x00"),
            Err(WireError::InvalidMagic)
        ));
        assert!(matches!(
            decode_frame(b"SWE1\x01"),
            Err(WireError::Incomplete { .. })
        ));
        assert!(matches!(
            decode_frame(b"SWE1\x7f\x00\x00\x00\x00\x00"),
            Err(WireError::UnknownFrameKind(0x7f))
        ));
        // Payload length 0x7fffffff > MAX_FRAME_BYTES
        assert!(matches!(
            decode_frame(b"SWE1\x01\x00\x7f\xff\xff\xff"),
            Err(WireError::PayloadTooLarge(_))
        ));
    }
}
