//! Control-plane message encoding / decoding.
//!
//! All multi-byte integers are **big-endian** (matching the rest of the wire
//! protocol).  Every `encode` method returns a fixed-size byte array (no heap
//! allocation); every `decode` method takes a `&[u8]` slice and returns
//! `Err(UbError::Internal)` on length or magic / version mismatch.

use std::net::Ipv4Addr;
use ub_error::UbError;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const CTRL_MAGIC: u32 = 0x5542_5443; // "UBTC"
pub const CTRL_VERSION: u8 = 1;
pub const CTRL_HDR_LEN: usize = 16;

// Message body sizes (bytes)
pub const HELLO_LEN: usize = 24;
pub const HELLO_ACK_LEN: usize = 16;
pub const HEARTBEAT_LEN: usize = 16;
pub const MEMBER_LEN: usize = 20;

// ---------------------------------------------------------------------------
// Message type enum
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgType {
    Hello          = 0x01,
    HelloAck       = 0x02,
    Heartbeat      = 0x03,
    HeartbeatAck   = 0x04,
    MemberUp       = 0x05,
    MemberDown     = 0x06,
    MemberSnapshot = 0x07,
    // M2+
    MrPublish      = 0x10,
    MrRevoke       = 0x11,
}

impl MsgType {
    pub fn from_u8(v: u8) -> Result<Self, UbError> {
        match v {
            0x01 => Ok(Self::Hello),
            0x02 => Ok(Self::HelloAck),
            0x03 => Ok(Self::Heartbeat),
            0x04 => Ok(Self::HeartbeatAck),
            0x05 => Ok(Self::MemberUp),
            0x06 => Ok(Self::MemberDown),
            0x07 => Ok(Self::MemberSnapshot),
            0x10 => Ok(Self::MrPublish),
            0x11 => Ok(Self::MrRevoke),
            other => Err(UbError::Internal(format!("unknown ctrl msg type 0x{other:02x}"))),
        }
    }
}

// ---------------------------------------------------------------------------
// Control-plane frame header  (16 bytes)
//
// offset  len  field
//      0    4  Magic (0x55425443)
//      4    1  Version (1)
//      5    1  MsgType
//      6    2  Reserved
//      8    4  PayloadLen
//     12    4  Reserved
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtrlHeader {
    pub msg_type:    MsgType,
    pub payload_len: u32,
}

impl CtrlHeader {
    pub fn new(msg_type: MsgType, payload_len: u32) -> Self {
        Self { msg_type, payload_len }
    }

    pub fn encode(&self) -> [u8; CTRL_HDR_LEN] {
        let mut buf = [0u8; CTRL_HDR_LEN];
        buf[0..4].copy_from_slice(&CTRL_MAGIC.to_be_bytes());
        buf[4] = CTRL_VERSION;
        buf[5] = self.msg_type as u8;
        // buf[6..8] = reserved (already 0)
        buf[8..12].copy_from_slice(&self.payload_len.to_be_bytes());
        // buf[12..16] = reserved (already 0)
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, UbError> {
        if buf.len() < CTRL_HDR_LEN {
            return Err(UbError::Internal(format!(
                "ctrl header too short: {} < {CTRL_HDR_LEN}",
                buf.len()
            )));
        }
        let magic = u32::from_be_bytes(buf[0..4].try_into().unwrap());
        if magic != CTRL_MAGIC {
            return Err(UbError::Internal(format!(
                "bad ctrl magic: 0x{magic:08x}"
            )));
        }
        let version = buf[4];
        if version != CTRL_VERSION {
            return Err(UbError::Internal(format!(
                "unsupported ctrl version: {version}"
            )));
        }
        let msg_type    = MsgType::from_u8(buf[5])?;
        let payload_len = u32::from_be_bytes(buf[8..12].try_into().unwrap());
        Ok(Self { msg_type, payload_len })
    }
}

// ---------------------------------------------------------------------------
// HELLO  (24 bytes)
//
// offset  len  field
//      0    2  PodID
//      2    2  NodeID
//      4    4  LocalEpoch
//      8    2  CtrlListenPort
//     10    2  DataPort          (M2, fill 0)
//     12    4  InitialCredits    (M2, fill 0)
//     16    4  Reserved
//     20    4  Reserved
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloMsg {
    pub pod_id:          u16,
    pub node_id:         u16,
    pub local_epoch:     u32,
    /// Port on which this node listens for control-plane connections.
    /// Peer IP is obtained from the TCP connection itself.
    pub ctrl_listen_port: u16,
    /// Data-plane listen port (M2+).  Set to 0 in M1.
    pub data_port:       u16,
    /// Initial flow-control credits (M2+).  Set to 0 in M1.
    pub initial_credits: u32,
}

impl HelloMsg {
    pub fn encode(&self) -> [u8; HELLO_LEN] {
        let mut buf = [0u8; HELLO_LEN];
        buf[0..2].copy_from_slice(&self.pod_id.to_be_bytes());
        buf[2..4].copy_from_slice(&self.node_id.to_be_bytes());
        buf[4..8].copy_from_slice(&self.local_epoch.to_be_bytes());
        buf[8..10].copy_from_slice(&self.ctrl_listen_port.to_be_bytes());
        buf[10..12].copy_from_slice(&self.data_port.to_be_bytes());
        buf[12..16].copy_from_slice(&self.initial_credits.to_be_bytes());
        // buf[16..24] = reserved
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, UbError> {
        check_len(buf, HELLO_LEN, "HELLO")?;
        Ok(Self {
            pod_id:           u16::from_be_bytes(buf[0..2].try_into().unwrap()),
            node_id:          u16::from_be_bytes(buf[2..4].try_into().unwrap()),
            local_epoch:      u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            ctrl_listen_port: u16::from_be_bytes(buf[8..10].try_into().unwrap()),
            data_port:        u16::from_be_bytes(buf[10..12].try_into().unwrap()),
            initial_credits:  u32::from_be_bytes(buf[12..16].try_into().unwrap()),
        })
    }
}

// ---------------------------------------------------------------------------
// HELLO_ACK  (16 bytes)
//
// offset  len  field
//      0    2  ResponderNodeID
//      2    2  ResponderPodID
//      4    4  ResponderEpoch
//      8    2  AssignedNodeID   (seed: hub-assigned; static: echo of HELLO.NodeID)
//     10    2  HubNodeID        (0 = full-mesh, no hub)
//     12    4  Reserved
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAckMsg {
    pub responder_node_id: u16,
    pub responder_pod_id:  u16,
    pub responder_epoch:   u32,
    pub assigned_node_id:  u16,
    pub hub_node_id:       u16,
}

impl HelloAckMsg {
    pub fn encode(&self) -> [u8; HELLO_ACK_LEN] {
        let mut buf = [0u8; HELLO_ACK_LEN];
        buf[0..2].copy_from_slice(&self.responder_node_id.to_be_bytes());
        buf[2..4].copy_from_slice(&self.responder_pod_id.to_be_bytes());
        buf[4..8].copy_from_slice(&self.responder_epoch.to_be_bytes());
        buf[8..10].copy_from_slice(&self.assigned_node_id.to_be_bytes());
        buf[10..12].copy_from_slice(&self.hub_node_id.to_be_bytes());
        // buf[12..16] = reserved
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, UbError> {
        check_len(buf, HELLO_ACK_LEN, "HELLO_ACK")?;
        Ok(Self {
            responder_node_id: u16::from_be_bytes(buf[0..2].try_into().unwrap()),
            responder_pod_id:  u16::from_be_bytes(buf[2..4].try_into().unwrap()),
            responder_epoch:   u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            assigned_node_id:  u16::from_be_bytes(buf[8..10].try_into().unwrap()),
            hub_node_id:       u16::from_be_bytes(buf[10..12].try_into().unwrap()),
        })
    }
}

// ---------------------------------------------------------------------------
// HEARTBEAT / HEARTBEAT_ACK  (16 bytes)
//
// offset  len  field
//      0    8  SenderTimestampNs
//      8    8  EchoTimestampNs   (0 for request; mirror for ack)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatMsg {
    pub sender_ts_ns: u64,
    /// Set to 0 for a heartbeat request; mirror `sender_ts_ns` from the
    /// peer's request when sending an ack.
    pub echo_ts_ns:   u64,
}

impl HeartbeatMsg {
    pub fn request(sender_ts_ns: u64) -> Self {
        Self { sender_ts_ns, echo_ts_ns: 0 }
    }

    pub fn ack(echo_ts_ns: u64, our_ts_ns: u64) -> Self {
        Self { sender_ts_ns: our_ts_ns, echo_ts_ns }
    }

    pub fn encode(&self) -> [u8; HEARTBEAT_LEN] {
        let mut buf = [0u8; HEARTBEAT_LEN];
        buf[0..8].copy_from_slice(&self.sender_ts_ns.to_be_bytes());
        buf[8..16].copy_from_slice(&self.echo_ts_ns.to_be_bytes());
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, UbError> {
        check_len(buf, HEARTBEAT_LEN, "HEARTBEAT")?;
        Ok(Self {
            sender_ts_ns: u64::from_be_bytes(buf[0..8].try_into().unwrap()),
            echo_ts_ns:   u64::from_be_bytes(buf[8..16].try_into().unwrap()),
        })
    }
}

// ---------------------------------------------------------------------------
// MEMBER_UP / MEMBER_DOWN  (20 bytes, IPv4-only first version)
//
// offset  len  field
//      0    2  NodeID
//      2    1  State    (0 = DOWN, 1 = ACTIVE)
//      3    1  Reserved
//      4    4  Epoch
//      8    4  CtrlIpv4 (u32 big-endian)
//     12    2  CtrlPort
//     14    2  DataPort  (M2+, fill 0)
//     16    4  Reserved
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NodeState {
    Down   = 0,
    Active = 1,
}

impl NodeState {
    fn from_u8(v: u8) -> Result<Self, UbError> {
        match v {
            0 => Ok(Self::Down),
            1 => Ok(Self::Active),
            other => Err(UbError::Internal(format!("unknown node state: {other}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberMsg {
    pub node_id:   u16,
    pub state:     NodeState,
    pub epoch:     u32,
    pub ctrl_ip:   Ipv4Addr,
    pub ctrl_port: u16,
    /// Data-plane port (M2+).  Set to 0 in M1.
    pub data_port: u16,
}

impl MemberMsg {
    pub fn encode(&self) -> [u8; MEMBER_LEN] {
        let mut buf = [0u8; MEMBER_LEN];
        buf[0..2].copy_from_slice(&self.node_id.to_be_bytes());
        buf[2] = self.state as u8;
        // buf[3] = reserved
        buf[4..8].copy_from_slice(&self.epoch.to_be_bytes());
        buf[8..12].copy_from_slice(&self.ctrl_ip.octets());
        buf[12..14].copy_from_slice(&self.ctrl_port.to_be_bytes());
        buf[14..16].copy_from_slice(&self.data_port.to_be_bytes());
        // buf[16..20] = reserved
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, UbError> {
        check_len(buf, MEMBER_LEN, "MEMBER")?;
        Ok(Self {
            node_id:   u16::from_be_bytes(buf[0..2].try_into().unwrap()),
            state:     NodeState::from_u8(buf[2])?,
            epoch:     u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            ctrl_ip:   Ipv4Addr::from(<[u8; 4]>::try_from(&buf[8..12]).unwrap()),
            ctrl_port: u16::from_be_bytes(buf[12..14].try_into().unwrap()),
            data_port: u16::from_be_bytes(buf[14..16].try_into().unwrap()),
        })
    }
}

// ---------------------------------------------------------------------------
// MEMBER_SNAPSHOT  (variable: 2-byte count + count × MEMBER_LEN bytes)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberSnapshotMsg {
    pub members: Vec<MemberMsg>,
}

impl MemberSnapshotMsg {
    pub fn encode(&self) -> Vec<u8> {
        let count = self.members.len() as u16;
        let mut buf = Vec::with_capacity(2 + self.members.len() * MEMBER_LEN);
        buf.extend_from_slice(&count.to_be_bytes());
        for m in &self.members {
            buf.extend_from_slice(&m.encode());
        }
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, UbError> {
        if buf.len() < 2 {
            return Err(UbError::Internal(
                "MEMBER_SNAPSHOT too short for count field".into(),
            ));
        }
        let count = u16::from_be_bytes(buf[0..2].try_into().unwrap()) as usize;
        let expected = 2 + count * MEMBER_LEN;
        if buf.len() < expected {
            return Err(UbError::Internal(format!(
                "MEMBER_SNAPSHOT truncated: need {expected}, got {}",
                buf.len()
            )));
        }
        let mut members = Vec::with_capacity(count);
        for i in 0..count {
            let start = 2 + i * MEMBER_LEN;
            members.push(MemberMsg::decode(&buf[start..start + MEMBER_LEN])?);
        }
        Ok(Self { members })
    }
}

// ---------------------------------------------------------------------------
// Unified CtrlMsg (header + parsed payload) — convenience for upper layers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtrlMsg {
    Hello(HelloMsg),
    HelloAck(HelloAckMsg),
    Heartbeat(HeartbeatMsg),
    HeartbeatAck(HeartbeatMsg),
    MemberUp(MemberMsg),
    MemberDown(MemberMsg),
    MemberSnapshot(MemberSnapshotMsg),
}

impl CtrlMsg {
    /// Encode into `(header_bytes, payload_bytes)`.  Caller sends them
    /// sequentially over the TCP Session (via length-prefix framing).
    pub fn encode(&self) -> ([u8; CTRL_HDR_LEN], Vec<u8>) {
        let (msg_type, payload) = match self {
            CtrlMsg::Hello(m)          => (MsgType::Hello,          m.encode().to_vec()),
            CtrlMsg::HelloAck(m)       => (MsgType::HelloAck,       m.encode().to_vec()),
            CtrlMsg::Heartbeat(m)      => (MsgType::Heartbeat,       m.encode().to_vec()),
            CtrlMsg::HeartbeatAck(m)   => (MsgType::HeartbeatAck,   m.encode().to_vec()),
            CtrlMsg::MemberUp(m)       => (MsgType::MemberUp,        m.encode().to_vec()),
            CtrlMsg::MemberDown(m)     => (MsgType::MemberDown,      m.encode().to_vec()),
            CtrlMsg::MemberSnapshot(m) => (MsgType::MemberSnapshot,  m.encode()),
        };
        let hdr = CtrlHeader::new(msg_type, payload.len() as u32).encode();
        (hdr, payload)
    }

    /// Decode from a raw frame (header + payload concatenated, as delivered
    /// by the TCP Session's length-prefix framing).
    pub fn decode(frame: &[u8]) -> Result<Self, UbError> {
        let hdr = CtrlHeader::decode(frame)?;
        let payload = &frame[CTRL_HDR_LEN..];
        let expected_payload = hdr.payload_len as usize;
        if payload.len() < expected_payload {
            return Err(UbError::Internal(format!(
                "frame payload truncated: need {expected_payload}, got {}",
                payload.len()
            )));
        }
        let p = &payload[..expected_payload];
        match hdr.msg_type {
            MsgType::Hello          => Ok(CtrlMsg::Hello(HelloMsg::decode(p)?)),
            MsgType::HelloAck       => Ok(CtrlMsg::HelloAck(HelloAckMsg::decode(p)?)),
            MsgType::Heartbeat      => Ok(CtrlMsg::Heartbeat(HeartbeatMsg::decode(p)?)),
            MsgType::HeartbeatAck   => Ok(CtrlMsg::HeartbeatAck(HeartbeatMsg::decode(p)?)),
            MsgType::MemberUp       => Ok(CtrlMsg::MemberUp(MemberMsg::decode(p)?)),
            MsgType::MemberDown     => Ok(CtrlMsg::MemberDown(MemberMsg::decode(p)?)),
            MsgType::MemberSnapshot => Ok(CtrlMsg::MemberSnapshot(MemberSnapshotMsg::decode(p)?)),
            MsgType::MrPublish | MsgType::MrRevoke => Err(UbError::Internal(
                "MR_PUBLISH / MR_REVOKE decoding not implemented until M2".into(),
            )),
        }
    }

    /// Convenience: encode to a single flat `Vec<u8>` (header ++ payload).
    /// Useful for tests and when the Session framing already handles length.
    pub fn encode_flat(&self) -> Vec<u8> {
        let (hdr, mut payload) = self.encode();
        let mut out = hdr.to_vec();
        out.append(&mut payload);
        out
    }
}

// ---------------------------------------------------------------------------
// Internal helper
// ---------------------------------------------------------------------------

fn check_len(buf: &[u8], expected: usize, name: &str) -> Result<(), UbError> {
    if buf.len() < expected {
        Err(UbError::Internal(format!(
            "{name} body too short: need {expected}, got {}",
            buf.len()
        )))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn roundtrip(msg: CtrlMsg) {
        let flat = msg.encode_flat();
        let decoded = CtrlMsg::decode(&flat).expect("decode failed");
        assert_eq!(msg, decoded);
    }

    // --- Header ---

    #[test]
    fn header_roundtrip() {
        let hdr = CtrlHeader::new(MsgType::Hello, 24);
        let enc = hdr.encode();
        let dec = CtrlHeader::decode(&enc).unwrap();
        assert_eq!(hdr, dec);
    }

    #[test]
    fn header_bad_magic() {
        let mut enc = CtrlHeader::new(MsgType::Hello, 24).encode();
        enc[0] = 0xFF; // corrupt magic
        assert!(CtrlHeader::decode(&enc).is_err());
    }

    #[test]
    fn header_bad_version() {
        let mut enc = CtrlHeader::new(MsgType::Hello, 24).encode();
        enc[4] = 99; // bad version
        assert!(CtrlHeader::decode(&enc).is_err());
    }

    #[test]
    fn header_too_short() {
        let enc = CtrlHeader::new(MsgType::Hello, 0).encode();
        assert!(CtrlHeader::decode(&enc[..8]).is_err());
    }

    // --- HELLO ---

    #[test]
    fn hello_roundtrip() {
        roundtrip(CtrlMsg::Hello(HelloMsg {
            pod_id:           1,
            node_id:          42,
            local_epoch:      0xDEAD_BEEF,
            ctrl_listen_port: 7900,
            data_port:        0,
            initial_credits:  0,
        }));
    }

    #[test]
    fn hello_reserved_bytes_are_zero() {
        let msg = HelloMsg {
            pod_id: 1, node_id: 0, local_epoch: 1, ctrl_listen_port: 7900,
            data_port: 0, initial_credits: 0,
        };
        let enc = msg.encode();
        assert_eq!(&enc[16..24], &[0u8; 8], "reserved bytes must be zero");
    }

    #[test]
    fn hello_truncated_body() {
        let msg = CtrlMsg::Hello(HelloMsg {
            pod_id: 1, node_id: 0, local_epoch: 1, ctrl_listen_port: 7900,
            data_port: 0, initial_credits: 0,
        });
        let mut flat = msg.encode_flat();
        flat.truncate(flat.len() - 4); // chop body
        assert!(CtrlMsg::decode(&flat).is_err());
    }

    // --- HELLO_ACK ---

    #[test]
    fn hello_ack_roundtrip() {
        roundtrip(CtrlMsg::HelloAck(HelloAckMsg {
            responder_node_id: 0,
            responder_pod_id:  1,
            responder_epoch:   0xCAFE_BABE,
            assigned_node_id:  42,
            hub_node_id:       0,
        }));
    }

    // --- HEARTBEAT / HEARTBEAT_ACK ---

    #[test]
    fn heartbeat_request_roundtrip() {
        roundtrip(CtrlMsg::Heartbeat(HeartbeatMsg::request(123_456_789)));
    }

    #[test]
    fn heartbeat_ack_roundtrip() {
        roundtrip(CtrlMsg::HeartbeatAck(HeartbeatMsg::ack(123_456_789, 999)));
    }

    #[test]
    fn heartbeat_echo_zero_in_request() {
        let enc = HeartbeatMsg::request(42).encode();
        assert_eq!(u64::from_be_bytes(enc[8..16].try_into().unwrap()), 0);
    }

    // --- MEMBER_UP / MEMBER_DOWN ---

    fn sample_member(state: NodeState) -> MemberMsg {
        MemberMsg {
            node_id:   7,
            state,
            epoch:     0x1234_5678,
            ctrl_ip:   Ipv4Addr::new(192, 168, 1, 7),
            ctrl_port: 7907,
            data_port: 0,
        }
    }

    #[test]
    fn member_up_roundtrip() {
        roundtrip(CtrlMsg::MemberUp(sample_member(NodeState::Active)));
    }

    #[test]
    fn member_down_roundtrip() {
        roundtrip(CtrlMsg::MemberDown(sample_member(NodeState::Down)));
    }

    #[test]
    fn member_ip_endianness() {
        let m = sample_member(NodeState::Active);
        let enc = m.encode();
        // octets at [8..12] should be 192.168.1.7
        assert_eq!(&enc[8..12], &[192, 168, 1, 7]);
    }

    #[test]
    fn member_invalid_state() {
        let mut enc = sample_member(NodeState::Active).encode();
        enc[2] = 99; // invalid state
        assert!(MemberMsg::decode(&enc).is_err());
    }

    // --- MEMBER_SNAPSHOT ---

    #[test]
    fn member_snapshot_empty() {
        roundtrip(CtrlMsg::MemberSnapshot(MemberSnapshotMsg { members: vec![] }));
    }

    #[test]
    fn member_snapshot_multiple() {
        roundtrip(CtrlMsg::MemberSnapshot(MemberSnapshotMsg {
            members: vec![
                sample_member(NodeState::Active),
                MemberMsg {
                    node_id:   8,
                    state:     NodeState::Active,
                    epoch:     1,
                    ctrl_ip:   Ipv4Addr::new(10, 0, 0, 8),
                    ctrl_port: 7908,
                    data_port: 0,
                },
            ],
        }));
    }

    #[test]
    fn member_snapshot_truncated() {
        let msg = CtrlMsg::MemberSnapshot(MemberSnapshotMsg {
            members: vec![sample_member(NodeState::Active)],
        });
        let mut flat = msg.encode_flat();
        flat.truncate(flat.len() - 5);
        assert!(CtrlMsg::decode(&flat).is_err());
    }

    // --- Unknown msg type ---

    #[test]
    fn unknown_msg_type() {
        let mut flat = CtrlMsg::Hello(HelloMsg {
            pod_id: 1, node_id: 0, local_epoch: 1, ctrl_listen_port: 7900,
            data_port: 0, initial_credits: 0,
        }).encode_flat();
        flat[5] = 0xFF; // overwrite msg type byte
        assert!(CtrlMsg::decode(&flat).is_err());
    }
}
