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
    #[error("invalid semantic frame tree: {0}")]
    InvalidFrame(String),
}

const MAX_TREE_DEPTH: usize = 256;

/// Validates that a decoded semantic tree has strictly in-bounds `ir_id`/`parent`/`children`
/// indices, consistent parent-child links, no cycles, no shared-child DAG amplification bombs,
/// and bounded nesting depth.
fn validate_tree(nodes: &[crate::SemanticNode], roots: &[u32]) -> Result<(), WireError> {
    let n = nodes.len();
    for (idx, node) in nodes.iter().enumerate() {
        if node.ir_id as usize != idx {
            return Err(WireError::InvalidFrame(format!(
                "node at index {idx} has mismatched ir_id {}",
                node.ir_id
            )));
        }
        if let Some(p) = node.parent {
            let pi = p as usize;
            if pi >= n || pi == idx {
                return Err(WireError::InvalidFrame(format!(
                    "node {idx} has invalid parent index {pi} (nodes={n})"
                )));
            }
        }
        for &c in &node.children {
            let ci = c as usize;
            if ci >= n {
                return Err(WireError::InvalidFrame(format!(
                    "child index {ci} of node {idx} out of bounds (nodes={n})"
                )));
            }
        }
    }

    let mut visited = vec![false; n];
    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(roots.len());
    for &r in roots {
        let idx = r as usize;
        if idx >= n {
            return Err(WireError::InvalidFrame(format!(
                "root index {idx} out of bounds (nodes={n})"
            )));
        }
        if nodes[idx].parent.is_some() {
            return Err(WireError::InvalidFrame(format!(
                "root node {idx} unexpectedly has parent {:?}",
                nodes[idx].parent
            )));
        }
        if visited[idx] {
            return Err(WireError::InvalidFrame(format!(
                "duplicate root or cycle at node {idx}"
            )));
        }
        visited[idx] = true;
        stack.push((idx, 0));
    }
    while let Some((u, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            return Err(WireError::InvalidFrame(format!(
                "tree depth exceeds maximum ({MAX_TREE_DEPTH})"
            )));
        }
        for &c in &nodes[u].children {
            let ci = c as usize;
            if nodes[ci].parent != Some(u as u32) {
                return Err(WireError::InvalidFrame(format!(
                    "child {ci} of node {u} has inconsistent parent {:?}",
                    nodes[ci].parent
                )));
            }
            if visited[ci] {
                return Err(WireError::InvalidFrame(format!(
                    "cycle or DAG sharing detected at node {ci}"
                )));
            }
            visited[ci] = true;
            stack.push((ci, depth + 1));
        }
    }
    // Reject unreachable nodes or parent-pointer cycles in orphaned arena slots.
    if visited.iter().any(|&v| !v) {
        return Err(WireError::InvalidFrame(
            "semantic frame arena contains unreachable nodes".into(),
        ));
    }
    Ok(())
}

fn decode_exact<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, WireError> {
    let mut cursor = std::io::Cursor::new(payload);
    let val: T = rmp_serde::from_read(&mut cursor)?;
    if cursor.position() as usize != payload.len() {
        return Err(WireError::InvalidFrame(format!(
            "trailing bytes after MessagePack payload ({} of {} bytes consumed)",
            cursor.position(),
            payload.len()
        )));
    }
    Ok(val)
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
    let flags = buf[5];
    if flags != 0 {
        return Err(WireError::InvalidFrame(format!(
            "unsupported reserved wire flags: 0x{flags:02x}"
        )));
    }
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
        FrameKind::Snapshot => {
            let f: SemanticFrame = decode_exact(payload)?;
            validate_tree(&f.nodes, &f.roots)?;
            WireMessage::Snapshot(f)
        }
        FrameKind::Diff => {
            let d: SemanticDiff = decode_exact(payload)?;
            for op in &d.ops {
                if let crate::DiffOp::Added { subtree, .. } = op {
                    validate_tree(&subtree.nodes, &[subtree.root_index])?;
                }
            }
            WireMessage::Diff(d)
        }
        FrameKind::Alert => WireMessage::Alert(decode_exact(payload)?),
        FrameKind::Peek => WireMessage::Peek(decode_exact(payload)?),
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

    #[test]
    fn rejects_malformed_oob_cycle_and_dag_bomb_frames() {
        let base_node = |id: u32, children: Vec<u32>| SemanticNode {
            ir_id: id,
            stable_key: u64::from(id) + 1,
            handle: None,
            role: SemanticRole::Text,
            label: "x".into(),
            value: None,
            placeholder: None,
            options: vec![],
            clues: vec![],
            rect_px: Rect::new(0.0, 0.0, 10.0, 10.0),
            z_index: 0,
            stacking_layer: 0,
            state: NodeState::default(),
            href: None,
            frame_origin: None,
            parent: None,
            children,
        };
        let wrap = |nodes: Vec<SemanticNode>, roots: Vec<u32>| SemanticFrame {
            version: 1,
            timestamp_ms: 1,
            url: "https://example.com".into(),
            title: String::new(),
            origin: "https://example.com".into(),
            viewport: ViewportMetrics::default(),
            loading_mode: LoadingMode::Lean,
            nodes,
            roots,
            occluded_regions: vec![],
            offscreen: OffscreenSummary::default(),
            hygiene: HygieneReport::default(),
        };

        let oob = encode_frame(&WireMessage::Snapshot(wrap(
            vec![base_node(0, vec![999])],
            vec![0],
        )))
        .unwrap();
        assert!(matches!(
            decode_frame(&oob),
            Err(WireError::InvalidFrame(_))
        ));

        let cyc = encode_frame(&WireMessage::Snapshot(wrap(
            vec![base_node(0, vec![0])],
            vec![0],
        )))
        .unwrap();
        assert!(matches!(
            decode_frame(&cyc),
            Err(WireError::InvalidFrame(_))
        ));

        let dag_nodes: Vec<SemanticNode> = (0..10)
            .map(|i| {
                let kids = if i < 9 { vec![i + 1, i + 1] } else { vec![] };
                base_node(i, kids)
            })
            .collect();
        let dag = encode_frame(&WireMessage::Snapshot(wrap(dag_nodes, vec![0]))).unwrap();
        assert!(matches!(
            decode_frame(&dag),
            Err(WireError::InvalidFrame(_))
        ));

        // Non-zero reserved flags must be rejected.
        let mut bad_flags = encode_frame(&WireMessage::Snapshot(wrap(
            vec![base_node(0, vec![])],
            vec![0],
        )))
        .unwrap();
        bad_flags[5] = 1;
        assert!(matches!(
            decode_frame(&bad_flags),
            Err(WireError::InvalidFrame(_))
        ));

        // Trailing bytes inside the declared payload length must be rejected.
        let mut trailing = encode_frame(&WireMessage::Snapshot(wrap(
            vec![base_node(0, vec![])],
            vec![0],
        )))
        .unwrap();
        let orig_len = u32::from_be_bytes([trailing[6], trailing[7], trailing[8], trailing[9]]);
        trailing[6..10].copy_from_slice(&(orig_len + 1).to_be_bytes());
        trailing.push(0x00);
        assert!(matches!(
            decode_frame(&trailing),
            Err(WireError::InvalidFrame(_))
        ));

        // Mismatched ir_id must be rejected.
        let mut bad_ir = base_node(0, vec![]);
        bad_ir.ir_id = 7;
        let bad_ir_bytes =
            encode_frame(&WireMessage::Snapshot(wrap(vec![bad_ir], vec![0]))).unwrap();
        assert!(matches!(
            decode_frame(&bad_ir_bytes),
            Err(WireError::InvalidFrame(_))
        ));

        // Inconsistent parent link must be rejected.
        let mut child = base_node(1, vec![]);
        child.parent = None;
        let bad_parent_bytes = encode_frame(&WireMessage::Snapshot(wrap(
            vec![base_node(0, vec![1]), child],
            vec![0],
        )))
        .unwrap();
        assert!(matches!(
            decode_frame(&bad_parent_bytes),
            Err(WireError::InvalidFrame(_))
        ));

        // Unreachable orphan node must be rejected.
        let orphan_bytes = encode_frame(&WireMessage::Snapshot(wrap(
            vec![base_node(0, vec![]), base_node(1, vec![])],
            vec![0],
        )))
        .unwrap();
        assert!(matches!(
            decode_frame(&orphan_bytes),
            Err(WireError::InvalidFrame(_))
        ));
    }
}
