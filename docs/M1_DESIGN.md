# M1 详细设计：控制面 + 拓扑发现 + 节点注册

| 项 | 值 |
|---|---|
| **对应里程碑** | M1（REQUIREMENTS.md §8） |
| **依赖** | M0（需求 + 设计 review 通过，即当前文档） |
| **文档状态** | Draft |
| **最后更新** | 2026-04-12 |

---

## 1. M1 范围与验收

### 1.1 交付物

| 交付物 | 说明 |
|---|---|
| `ub-fabric` crate | `Fabric` / `Listener` / `Session` trait + UDP / TCP / UDS 三种实现 |
| `ub-control` crate | 控制面 TCP 服务、HELLO 握手、心跳、节点状态机、MEMBER_UP/DOWN 广播 |
| `ub-wire` crate（骨架） | 通用帧头编解码；M1 仅需控制面消息，数据面扩展头 M2 补全 |
| `unibusd` binary | 读 YAML 配置、拉起 tokio runtime、组装 `ub-control` + `ub-fabric` |
| `unibusctl` binary（最小版） | `node list` / `node info <id>` 子命令，通过 HTTP admin 接口查询 |

### 1.2 验收标准（来自 REQUIREMENTS.md M1）

- [ ] 在同一台或多台机器上启动 N 个 `unibusd` 进程，它们自动组成 SuperPod
- [ ] `unibusctl node list` 能看到所有节点的 NodeID、地址、状态、在线时长
- [ ] `kill -9` 或 `Ctrl-C` 某节点，其余节点在 ≤5s 内感知并更新视图
- [ ] 节点重启（新 epoch）后，其余节点旧会话正确失效，重新 HELLO 握手

### 1.3 M1 明确不做

- 数据面 Frame（DATA / ACK / CREDIT）——留给 M2
- MR 注册与 MR_PUBLISH——留给 M2
- Jetty / WR / CQE——留给 M3
- 可观测 `/metrics` HTTP 端点——留给 M5（M1 只有结构化日志）

---

## 2. Workspace 结构

```
unibus_toy/
├── Cargo.toml                  # workspace root
├── crates/
│   ├── ub-wire/                # 帧编解码（M1 仅控制面消息）
│   ├── ub-fabric/              # Fabric trait + UDP/TCP/UDS 实现
│   ├── ub-control/             # 控制面逻辑（节点表、心跳、状态机）
│   └── ub-error/               # UbError 公共定义
├── bins/
│   ├── unibusd/                # 守护进程入口
│   └── unibusctl/              # CLI
└── docs/
    ├── DESIGN.md
    ├── REQUIREMENTS.md
    └── M1_DESIGN.md            # 本文档
```

**crate 依赖方向**（M1 范围内）：

```
unibusd / unibusctl
      │
      ▼
 ub-control  ──────►  ub-fabric
      │                    │
      └──────────►  ub-wire ◄──┘
                       │
                   ub-error
```

`ub-error` 不依赖任何内部 crate，避免循环。

---

## 3. ub-error：公共错误类型

### 3.1 定义

```rust
// crates/ub-error/src/lib.rs
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UbError {
    #[error("address invalid")]
    AddrInvalid,
    #[error("permission denied")]
    PermDenied,
    #[error("alignment error")]
    Alignment,
    #[error("link down")]
    LinkDown,
    #[error("no resources")]
    NoResources,
    #[error("operation timeout")]
    Timeout,
    #[error("payload too large")]
    PayloadTooLarge,
    #[error("flushed")]
    Flushed,
    #[error("internal error: {0}")]
    Internal(String),
    #[error("io error: {0}")]
    Io(String),  // String 而非 io::Error 以保持 Clone
}

impl From<std::io::Error> for UbError {
    fn from(e: std::io::Error) -> Self {
        UbError::Io(e.to_string())
    }
}
```

M1 只使用 `LinkDown` / `Io` / `Internal` / `Timeout`。

---

## 4. ub-wire：帧编解码（M1 子集）

### 4.1 M1 只需要的帧结构

M1 控制面只传输以下消息，全部走独立的控制面 TCP 端口，**不复用**数据面格式。

**控制面消息头（16 字节固定）**：

| 偏移 | 长度 | 字段 | 说明 |
|---|---|---|---|
| 0 | 4 | Magic | `0x55425443`（"UBTC"，区别于数据面 "UBTY"） |
| 4 | 1 | Version | `1` |
| 5 | 1 | MsgType | 见下表 |
| 6 | 2 | Reserved | 填 `0` |
| 8 | 4 | PayloadLen | 控制面消息体字节数（不含此头） |
| 12 | 4 | Reserved | 填 `0` |

**控制面消息类型（`u8`）**：

| 值 | 名称 | 方向 | M1/后续 |
|---|---|---|---|
| 0x01 | `HELLO` | 双向 | M1 |
| 0x02 | `HELLO_ACK` | 双向 | M1 |
| 0x03 | `HEARTBEAT` | 双向 | M1 |
| 0x04 | `HEARTBEAT_ACK` | 双向 | M1 |
| 0x05 | `MEMBER_UP` | hub→all | M1 |
| 0x06 | `MEMBER_DOWN` | hub→all | M1 |
| 0x07 | `MEMBER_SNAPSHOT` | hub→new | M1（seed 模式） |
| 0x10 | `MR_PUBLISH` | any→hub→all | M2 |
| 0x11 | `MR_REVOKE` | any→hub→all | M2 |

### 4.2 各消息体格式

所有多字节整数大端序。

**`HELLO` 消息体（32 字节）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | PodID |
| 2 | 2 | NodeID |
| 4 | 4 | LocalEpoch（`u32`，进程启动时随机生成） |
| 8 | 4 | DataPort（数据面监听端口，M2 用，M1 填 `0`） |
| 12 | 4 | InitialCredits（M2 用，M1 填 `0`） |
| 16 | 16 | DataAddrStr（IPv4 `0.0.0.0` 或 IPv6 `::` 零填充的 16 字节定长；M1 暂不用，填 `0`） |

> 设计取舍：M1 为了简单，IP 地址由 TCP 连接对端 `peer_addr()` 隐式获取，不在 HELLO 里单独传（peer addr 就是对端数据面地址）。M2 启动数据面后，需显式在 HELLO 里通告数据面地址。

**`HELLO_ACK` 消息体（8 字节）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | AssignedNodeID（seed 模式下由 hub 分配；static 模式下等于 HELLO.NodeID，表示确认） |
| 2 | 2 | HubNodeID（告知对端 hub 是谁） |
| 4 | 4 | Reserved |

**`HEARTBEAT` / `HEARTBEAT_ACK` 消息体（16 字节）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 8 | SenderTimestampNs（`u64`，`SystemTime::now()` 纳秒） |
| 8 | 8 | EchoTimestampNs（HEARTBEAT 填 `0`；HEARTBEAT_ACK 回显对端 SenderTimestampNs） |

**`MEMBER_UP` / `MEMBER_DOWN` 消息体（16 字节）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | NodeID |
| 2 | 1 | State（`0=DOWN, 1=ACTIVE`） |
| 3 | 1 | Reserved |
| 4 | 4 | Epoch |
| 8 | 4 | CtrlPort |
| 12 | 4 | Reserved |

**`MEMBER_SNAPSHOT` 消息体（变长）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | Count |
| 2 | `Count * 16` | Count 个 MEMBER_UP 消息体（相同格式，无头）|

### 4.3 编解码实现

```rust
// crates/ub-wire/src/ctrl.rs

pub const CTRL_MAGIC: u32 = 0x55425443;
pub const CTRL_HDR_LEN: usize = 16;

#[repr(u8)]
pub enum CtrlMsgType {
    Hello         = 0x01,
    HelloAck      = 0x02,
    Heartbeat     = 0x03,
    HeartbeatAck  = 0x04,
    MemberUp      = 0x05,
    MemberDown    = 0x06,
    MemberSnapshot = 0x07,
    // M2+
    MrPublish     = 0x10,
    MrRevoke      = 0x11,
}

pub struct CtrlHeader {
    pub msg_type: CtrlMsgType,
    pub payload_len: u32,
}

impl CtrlHeader {
    /// 序列化到 16 字节 buf
    pub fn encode(&self, buf: &mut [u8; CTRL_HDR_LEN]) { ... }
    /// 从流中解析；返回 `Err` 表示 magic/version 不匹配
    pub fn decode(buf: &[u8; CTRL_HDR_LEN]) -> Result<Self, UbError> { ... }
}

pub struct HelloMsg {
    pub pod_id:          u16,
    pub node_id:         u16,
    pub local_epoch:     u32,
    // M2 占位，M1 填 0
    pub data_port:       u32,
    pub initial_credits: u32,
}
impl HelloMsg {
    pub fn encode(&self) -> [u8; 32] { ... }
    pub fn decode(buf: &[u8; 32]) -> Result<Self, UbError> { ... }
}

pub struct HeartbeatMsg {
    pub sender_ts_ns: u64,
    pub echo_ts_ns:   u64,   // 0 for request, mirrored for ack
}

pub struct MemberMsg {
    pub node_id:  u16,
    pub state:    u8,     // 0=DOWN, 1=ACTIVE
    pub epoch:    u32,
    pub ctrl_port: u32,
}
```

---

## 5. ub-fabric：传输底座

### 5.1 对上层的接口（trait 定义）

控制面（`ub-control`）和未来数据面（`ub-transport`，M2）通过相同的 trait 使用 fabric，做到底层可插拔。

```rust
// crates/ub-fabric/src/lib.rs
use async_trait::async_trait;
use bytes::BytesMut;
use ub_error::UbError;

pub type PeerAddr = std::net::SocketAddr;

#[async_trait]
pub trait Fabric: Send + Sync {
    fn kind(&self) -> &'static str;   // "udp" | "tcp" | "uds"

    /// 绑定本地地址开始监听
    async fn listen(&self, local: PeerAddr) -> Result<Box<dyn Listener>, UbError>;

    /// 主动连接到远端
    async fn dial(&self, peer: PeerAddr) -> Result<Box<dyn Session>, UbError>;
}

#[async_trait]
pub trait Listener: Send {
    /// 等待新入站连接/会话
    async fn accept(&mut self) -> Result<Box<dyn Session>, UbError>;
}

#[async_trait]
pub trait Session: Send {
    fn peer(&self) -> PeerAddr;

    /// 发送一条完整消息（对上层透明地处理 length-prefix）
    async fn send(&mut self, data: &[u8]) -> Result<(), UbError>;

    /// 接收一条完整消息
    async fn recv(&mut self) -> Result<BytesMut, UbError>;
}
```

> **注意**：`Session::send/recv` 是**消息语义**（不是字节流）。TCP 实现在内部做 4 字节 length-prefix 封装，上层无感知。

### 5.2 内部架构

```
ub-fabric/
├── src/
│   ├── lib.rs          # Fabric / Listener / Session trait 导出
│   ├── tcp.rs          # TcpFabric / TcpListener / TcpSession
│   ├── udp.rs          # UdpFabric（M1 控制面不用，M2 数据面用）
│   └── uds.rs          # UdsFabric（Unix Domain Socket，测试方便）
```

M1 控制面推荐 TCP；UDP 和 UDS 骨架在 M1 写好 trait，但实现可以桩（`unimplemented!()`），M2 数据面时补全。

### 5.3 TCP 实现细节

#### `TcpFabric`

```rust
pub struct TcpFabric;

#[async_trait]
impl Fabric for TcpFabric {
    fn kind(&self) -> &'static str { "tcp" }

    async fn listen(&self, local: PeerAddr) -> Result<Box<dyn Listener>, UbError> {
        let listener = tokio::net::TcpListener::bind(local).await?;
        Ok(Box::new(TcpAcceptor { inner: listener }))
    }

    async fn dial(&self, peer: PeerAddr) -> Result<Box<dyn Session>, UbError> {
        let stream = tokio::net::TcpStream::connect(peer).await?;
        stream.set_nodelay(true)?;    // 控制面消息小，禁止 Nagle
        Ok(Box::new(TcpSession::new(stream)))
    }
}
```

#### `TcpSession` —— length-prefix 封装

```rust
pub struct TcpSession {
    reader: tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::io::BufWriter<tokio::net::tcp::OwnedWriteHalf>,
    peer:   PeerAddr,
}

// send: [4B little-endian length][payload]
// recv: 读 4B length → 读 length 字节 payload → 返回 BytesMut
```

实现逻辑：
- `send`：`writer.write_u32_le(data.len()).await?` → `writer.write_all(data).await?` → `writer.flush().await?`
- `recv`：`reader.read_u32_le().await?` 得到 `len` → `BytesMut::zeroed(len)` → `reader.read_exact(&mut buf).await?` → 返回

**为什么用 `u32_le` 而非大端**：控制面消息体内部已统一大端，但 length-prefix 是 fabric 层内部约定，两端都是自己的代码，用 little-endian 减少字节序转换（`byteorder` 有 native-endian，直接 `u32::to_le_bytes`）。若统一大端更简洁也可以，关键是两端一致。

#### `TcpAcceptor`

```rust
pub struct TcpAcceptor { inner: tokio::net::TcpListener }

#[async_trait]
impl Listener for TcpAcceptor {
    async fn accept(&mut self) -> Result<Box<dyn Session>, UbError> {
        let (stream, peer) = self.inner.accept().await?;
        stream.set_nodelay(true)?;
        Ok(Box::new(TcpSession::new_with_peer(stream, peer)))
    }
}
```

### 5.4 UDS 实现（同结构，测试用）

`UnixFabric` / `UnixAcceptor` / `UnixSession` 实现与 TCP 相同，只是底层换成 `tokio::net::UnixListener` / `tokio::net::UnixStream`，peer addr 用路径字符串 hash 成 `SocketAddr` 做标识（或直接改 trait 的 PeerAddr 为 enum，M1 取舍：暂时用 `127.0.0.1:0` 占位，日志打路径字符串即可）。

---

## 6. ub-control：控制面

### 6.1 对上层的接口

`ub-control` 对外（`unibusd`、未来 `ub-core`）暴露：

```rust
// crates/ub-control/src/lib.rs

/// 节点在 SuperPod 中的视图
#[derive(Clone, Debug)]
pub struct NodeInfo {
    pub node_id:    u16,
    pub pod_id:     u16,
    pub epoch:      u32,
    pub state:      NodeState,
    pub ctrl_addr:  SocketAddr,
    pub data_addr:  Option<SocketAddr>,  // M2 填充
    pub uptime_secs: u64,               // 从 HELLO 时间推算
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeState {
    Active,
    Down,
    Unknown,
}

/// 控制面主句柄，由 unibusd 持有
pub struct ControlPlane { /* 内部字段不导出 */ }

impl ControlPlane {
    /// 从配置构建并启动（绑定监听、发起连接、开启心跳）
    pub async fn start(cfg: ControlConfig) -> Result<Self, UbError>;

    /// 查询当前 SuperPod 视图，返回所有已知节点的快照
    pub fn node_list(&self) -> Vec<NodeInfo>;

    /// 查询单节点
    pub fn node_info(&self, node_id: u16) -> Option<NodeInfo>;

    /// 订阅节点状态变更事件（M2 的 MR 注册需要监听节点上线以重发 MR_PUBLISH）
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<ControlEvent>;

    /// 优雅关闭
    pub async fn shutdown(&self);
}

#[derive(Clone, Debug)]
pub enum ControlEvent {
    NodeUp(NodeInfo),
    NodeDown { node_id: u16 },
    // M2+
    MrPublished { owner: u16, mr_handle: u32, ... },
}
```

### 6.2 内部架构

```
ub-control/
├── src/
│   ├── lib.rs          # ControlPlane 公共接口
│   ├── config.rs       # ControlConfig，从 YAML 反序列化
│   ├── peer.rs         # PeerConn：单条控制 TCP 连接的读/写 task
│   ├── node_table.rs   # NodeTable：SuperPod 成员视图（Arc<RwLock<...>>）
│   ├── hub.rs          # HubLogic：星形拓扑时 hub 节点的额外逻辑（广播转发）
│   ├── heartbeat.rs    # HeartbeatTask：心跳发送与超时检测
│   └── bootstrap.rs    # Static / Seed 两种启动流程
```

**并发模型**：

```
ControlPlane::start()
  │
  ├── tokio::spawn(AcceptLoop)    ← 监听入站控制 TCP 连接
  │     └── 每新连接 spawn PeerConn
  │
  ├── tokio::spawn(DialLoop)      ← 主动连接配置中的 peers（static 模式）
  │     └── 连接成功后 spawn PeerConn
  │
  └── tokio::spawn(HeartbeatTask) ← 周期发心跳，检测超时

PeerConn（每个 peer 一对 task）：
  ├── recv_task: 循环 session.recv() → dispatch_message()
  └── send_task: 从 mpsc::Receiver 取消息 → session.send()
```

共享状态：`Arc<NodeTable>`，读多写少，用 `parking_lot::RwLock`。

### 6.3 节点状态机

```
           ┌──────────────┐
  启动 ──►│  CONNECTING   │
           └──────┬───────┘
                  │ TCP 连接建立 + HELLO_ACK 收到
                  ▼
           ┌──────────────┐   心跳超时 / TCP 断连
           │    ACTIVE    │ ──────────────────────► DOWN
           └──────────────┘                          │
                  ▲                                   │ 节点重连 + 新 epoch HELLO
                  └───────────────────────────────────┘
```

- **CONNECTING**：TCP 连接已建立，但尚未完成 HELLO 握手。
- **ACTIVE**：握手完成，`last_seen` 更新中。
- **DOWN**：`fail_after` 次心跳未收到响应（或 TCP 断连）。DOWN 后触发：
  1. 从 NodeTable 标记 state=Down
  2. 广播 `MEMBER_DOWN`（hub 节点负责，非 hub 收到后更新本地表）
  3. 发送 `ControlEvent::NodeDown` 到订阅者

### 6.4 Bootstrap 流程

#### Static 模式

```
unibusd (Node A) 启动
  │
  ├── 绑定 control listen TCP
  ├── 读取 peers 列表
  └── for each peer_addr in peers（除自己）:
        dial(peer_addr) → HELLO → 等待 HELLO_ACK
        成功 → NodeTable.insert(ACTIVE)
        失败 → 重试（指数退避，最多 max_connect_retries 次）

同时监听入站连接：
  accept() → 收到 HELLO → 发 HELLO_ACK → NodeTable.insert(ACTIVE)
```

重复连接（A→B 同时 B→A）的去重：
- 以**较小 NodeID 方为主动发起方**；如果两端都发起，其中一端收到入站 HELLO 后发现已有该 peer 的出站连接，则关闭入站连接，保留出站（或反之，规则对称即可）。
- 实现：`NodeTable` 在插入时检查 `node_id` 是否已有 ACTIVE 连接；若有，新连接发 HELLO_ACK 后立即 close。

#### Seed 模式

```
新节点 (Node X)：
  └── dial(seed_addr) → HELLO → 等待 HELLO_ACK + MEMBER_SNAPSHOT
        MEMBER_SNAPSHOT 中包含当前所有 ACTIVE 节点
        → for each member: dial(member.ctrl_addr) → HELLO

Hub (Seed)：
  ├── 收到 HELLO → 发 HELLO_ACK（含 AssignedNodeID）
  ├── 发 MEMBER_SNAPSHOT（当前所有成员）
  └── 广播 MEMBER_UP(NodeX) 给所有其他 ACTIVE 成员
```

### 6.5 `PeerConn` 实现逻辑

`PeerConn` 管理一条控制 TCP 连接上的收发。内部维护两个 tokio task：

**recv_task**：
```
loop {
    let buf = session.recv().await?;       // length-prefix 读
    let hdr = CtrlHeader::decode(&buf)?;
    match hdr.msg_type {
        HELLO         => handle_hello(...)
        HELLO_ACK     => handle_hello_ack(...)
        HEARTBEAT     => send_heartbeat_ack(...)
        HEARTBEAT_ACK => update_last_seen(...)
        MEMBER_UP     => node_table.upsert(...)
        MEMBER_DOWN   => node_table.mark_down(...)
        MEMBER_SNAPSHOT => batch_upsert(...)
        _             => warn!("unknown ctrl msg type")
    }
}
// 退出 → 通知 HeartbeatTask 清理该 peer
```

**send_task**：
```
loop {
    let msg = send_rx.recv().await;        // mpsc channel
    session.send(&msg).await?;
}
```

写操作统一通过 `mpsc::Sender<Bytes>` 投递到 send_task，避免多个 caller 竞争 `session.send()`。

### 6.6 `HeartbeatTask` 实现逻辑

```rust
// 伪代码
loop {
    tokio::time::sleep(Duration::from_millis(cfg.interval_ms)).await;

    let now = NodeTable.read().all_active_peers();
    for peer in now {
        peer.send_tx.send(encode_heartbeat(now_ns())).ok();
    }

    // 超时检测（上一轮）
    let threshold = Instant::now() - Duration::from_millis(
        cfg.interval_ms * cfg.fail_after as u64
    );
    let dead = NodeTable.write().drain_dead(threshold);
    for node_id in dead {
        // 标记 DOWN、广播 MEMBER_DOWN（仅 hub）、通知订阅者
        mark_node_down(node_id);
    }
}
```

`last_seen` 更新：每收到 `HEARTBEAT_ACK` 时 `node_table.write().update_last_seen(node_id, Instant::now())`。

### 6.7 Hub 广播逻辑

星形拓扑下（`hub_node_id != 0`）：
- **非 hub 节点**只与 hub 保持控制面 TCP 连接。
- **Hub 节点**与所有节点保持连接，负责将 `MEMBER_UP/DOWN` 广播给所有其他 ACTIVE 节点。
- Hub 收到一个节点的 `HELLO` 后：向该节点发 `HELLO_ACK + MEMBER_SNAPSHOT`，再向所有其他节点广播 `MEMBER_UP`。

非 hub 节点不做广播；收到 `MEMBER_DOWN` 后直接更新本地 NodeTable。

全连接模式（`hub_node_id == 0`）：每个节点自己维护所有连接；收到某节点 HELLO 就自己发 `MEMBER_UP`（可能产生重复，接收端做幂等处理：同一 (NodeID, epoch) 的 UP 忽略后续重复）。

### 6.8 NodeTable 数据结构

```rust
// node_table.rs
use std::collections::HashMap;
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::Instant;

pub struct NodeEntry {
    pub info:      NodeInfo,
    pub last_seen: Instant,
    pub send_tx:   tokio::sync::mpsc::Sender<bytes::Bytes>,  // 向该 peer 发消息
}

pub struct NodeTable {
    inner: RwLock<HashMap<u16 /* NodeID */, NodeEntry>>,
    local_node_id: u16,
    event_tx: tokio::sync::broadcast::Sender<ControlEvent>,
}

impl NodeTable {
    pub fn upsert(&self, info: NodeInfo, send_tx: ...) { ... }
    pub fn mark_down(&self, node_id: u16) { ... }
    pub fn all_active(&self) -> Vec<NodeInfo> { ... }
    pub fn drain_dead(&self, threshold: Instant) -> Vec<u16> { ... }
    pub fn update_last_seen(&self, node_id: u16, t: Instant) { ... }
}
```

---

## 7. unibusd：进程入口

### 7.1 配置结构（YAML）

```yaml
# node0.yaml 示例
pod_id: 1
node_id: 0           # 本节点 ID

control:
  listen: "0.0.0.0:7900"
  bootstrap: static  # static | seed
  peers:             # static 模式：其他节点的控制面地址
    - "127.0.0.1:7901"
    - "127.0.0.1:7902"
  hub_node_id: 0     # 0 = 全连接; 非 0 = 星形，指定 hub 的 NodeID
  max_connect_retries: 5

data:
  listen: "0.0.0.0:8900"    # M1 预留，不启动
  fabric: udp
  mtu: 1400

heartbeat:
  interval_ms: 1000
  fail_after: 3

admin:
  listen: "127.0.0.1:9100"  # unibusctl HTTP 端点
```

对应 Rust 结构体（`serde::Deserialize`）：

```rust
#[derive(serde::Deserialize)]
pub struct Config {
    pub pod_id:  u16,
    pub node_id: u16,
    pub control: ControlConfig,
    pub data:    DataConfig,
    pub heartbeat: HeartbeatConfig,
    pub admin:   AdminConfig,
}

#[derive(serde::Deserialize)]
pub struct ControlConfig {
    pub listen:  String,
    pub bootstrap: BootstrapMode,
    pub peers:   Vec<String>,         // static 模式
    pub seed_addrs: Option<Vec<String>>, // seed 模式
    pub hub_node_id: u16,
    pub max_connect_retries: u32,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootstrapMode { Static, Seed }
```

### 7.2 启动顺序

```rust
// bins/unibusd/src/main.rs
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 1. 解析 CLI 参数（--config 路径）
    let cfg_path = parse_args();

    // 2. 读取 YAML 配置
    let cfg: Config = serde_yaml::from_str(&std::fs::read_to_string(cfg_path)?)?;

    // 3. 初始化 tracing
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    tracing::info!(node_id = cfg.node_id, "unibusd starting");

    // 4. 启动控制面
    let ctrl = ControlPlane::start(cfg.control.into()).await?;

    // 5. 启动 admin HTTP server（供 unibusctl 查询）
    let admin = AdminServer::start(cfg.admin.listen.parse()?, ctrl.clone()).await?;

    // 6. 等待 SIGTERM / SIGINT
    tokio::signal::ctrl_c().await?;
    tracing::info!("shutting down");

    ctrl.shutdown().await;
    admin.shutdown().await;
    Ok(())
}
```

> M1 不启动数据面（`data` 配置段暂时只解析不用）。

### 7.3 Admin HTTP Server

`AdminServer` 用 `axum` 起一个单线程 HTTP server，绑定 `admin.listen`（默认 `127.0.0.1:9100`）：

| 路由 | 方法 | 说明 |
|---|---|---|
| `/admin/node/list` | GET | 返回所有节点 JSON |
| `/admin/node/:id` | GET | 返回单节点 JSON |
| `/metrics` | GET | M5 实现，M1 返回 `501 Not Implemented` 占位 |

响应格式（JSON）：

```json
[
  {
    "node_id": 0,
    "pod_id": 1,
    "state": "Active",
    "ctrl_addr": "127.0.0.1:7900",
    "epoch": 3817263,
    "uptime_secs": 47
  }
]
```

---

## 8. unibusctl：CLI

### 8.1 命令结构

```
unibusctl [--admin <addr>] <subcommand>

Options:
  --admin <addr>    Admin 地址，默认 127.0.0.1:9100

Subcommands（M1）:
  node list                    列出 SuperPod 所有节点
  node info <node_id>          查看单节点详情
```

### 8.2 `node list` 输出示例

```
NodeID  State   CtrlAddr           Epoch       Uptime
0       Active  127.0.0.1:7900     0x3a1f2e8   47s
1       Active  127.0.0.1:7901     0x7c3d912   44s
2       Down    127.0.0.1:7902     0x1b4a031   -
```

### 8.3 实现逻辑

```rust
// bins/unibusctl/src/main.rs
// 极简：用 reqwest 发 HTTP GET，打印 JSON → 表格

async fn cmd_node_list(admin: &str) -> anyhow::Result<()> {
    let url = format!("http://{}/admin/node/list", admin);
    let resp: Vec<NodeInfoJson> = reqwest::get(&url).await?.json().await?;
    print_table(resp);
    Ok(())
}
```

---

## 9. 关键设计取舍说明

| 问题 | 决策 | 理由 |
|---|---|---|
| 控制面 TCP vs UDP | TCP | 消息小（<100B），可靠性要求高，自建 ACK 无必要 |
| Hub 星形 vs 全连接 | 两者都支持，默认全连接 | N 较小时全连接调试方便；N>10 时开 hub 减少连接数 |
| 重复连接去重 | 小 NodeID 的一方保留 | 简单对称规则，无需额外协调 |
| HELLO 中不携带数据面地址 | M1 不需要数据面，留 M2 补 | 避免 M1 引入未用字段 |
| Admin HTTP vs Unix socket | HTTP | unibusctl 可以跨机器用，调试方便 |
| length-prefix 端序 | little-endian | fabric 内部约定，两端都是 Rust，不影响跨语言 |

---

## 10. 测试计划

### 10.1 单元测试

| 测试 | 位置 | 内容 |
|---|---|---|
| 控制帧编解码 | `ub-wire/tests/` | HELLO / HEARTBEAT / MEMBER_UP 往返序列化 |
| NodeTable CRUD | `ub-control/tests/` | upsert / mark_down / drain_dead 幂等性 |
| 状态机转换 | `ub-control/tests/` | CONNECTING→ACTIVE→DOWN→ACTIVE（重连） |
| Length-prefix | `ub-fabric/tests/` | 多条消息连续 send/recv，边界对齐正确 |

### 10.2 集成测试（脚本）

```bash
# tests/m1_e2e.sh

# 启动 3 个节点
unibusd --config tests/node0.yaml &
unibusd --config tests/node1.yaml &
unibusd --config tests/node2.yaml &
sleep 2

# 验证所有节点可见
COUNT=$(unibusctl node list | grep -c Active)
[ "$COUNT" -eq 3 ] || { echo "FAIL: expected 3 active nodes"; exit 1; }

# Kill node2，5s 内感知
kill %3
sleep 6
STATE=$(unibusctl node info 2 | grep state | awk '{print $2}')
[ "$STATE" = "Down" ] || { echo "FAIL: node2 should be Down"; exit 1; }

echo "M1 e2e PASS"
```

### 10.3 验收 checklist

- [ ] `cargo test --workspace` 全部通过
- [ ] `tests/m1_e2e.sh` 通过
- [ ] `valgrind` / ASAN 下无内存错误（或 Rust MIRI 部分覆盖）
- [ ] 日志清晰：节点上线/下线/心跳超时均有 INFO 级别结构化日志

---

## 11. M2 预留接口

以下接口在 M1 中定义签名但不实现，供 M2 开发时直接填充：

| 接口 | 位置 | M2 功能 |
|---|---|---|
| `ControlPlane::publish_mr(...)` | `ub-control/src/lib.rs` | 广播 MR_PUBLISH |
| `ControlPlane::revoke_mr(...)` | `ub-control/src/lib.rs` | 广播 MR_REVOKE |
| `ControlEvent::MrPublished` | `ub-control/src/lib.rs` | 通知 MR 目录更新 |
| `NodeInfo::data_addr` 填充 | `ub-control/src/peer.rs` | HELLO 中带数据面地址 |
| `UdpFabric` 完整实现 | `ub-fabric/src/udp.rs` | 数据面 UDP 会话 |
