// ub-control: control plane — node discovery, heartbeat, membership.
//
// Step 5: NodeTable + PeerConn + HELLO handshake.
// Step 6: Heartbeat + failure detection.
// Step 7: Hub broadcast + seed bootstrap + reconnect.

pub mod config;
pub mod node_table;
pub mod peer;
pub mod heartbeat;
pub mod hub;
pub mod bootstrap;
