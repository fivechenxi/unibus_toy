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
| `ub-fabric` crate | `Fabric` / `Listener` / `Session` trait + TCP 完整实现 + UDP 基本实现（桩 UDS） |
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
│   ├── ub-fabric/              # Fabric trait + TCP/UDP 实现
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

**`HELLO` 消息体（24 字节）**：

连接建立后**双方都发 HELLO**（不区分谁先拨号），确保两端都拿到对端的 epoch 和监听地址。

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | PodID |
| 2 | 2 | NodeID |
| 4 | 4 | LocalEpoch（`u32`，进程启动时随机生成） |
| 8 | 2 | CtrlListenPort（本端控制面监听端口，供对端或 hub 转发给第三方用于 dial） |
| 10 | 2 | DataPort（数据面监听端口，M2 用，M1 填 `0`） |
| 12 | 4 | InitialCredits（M2 用，M1 填 `0`） |
| 16 | 4 | Reserved |
| 20 | 4 | Reserved |

> M1 中对端 IP 由 TCP 连接 `peer_addr().ip()` 隐式获取，与 `CtrlListenPort` 组合得到完整控制面地址。M2 需在 HELLO 中额外携带数据面 IP（若与控制面 IP 不同）。

**`HELLO_ACK` 消息体（16 字节）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | ResponderNodeID |
| 2 | 2 | ResponderPodID |
| 4 | 4 | ResponderEpoch |
| 8 | 2 | AssignedNodeID（seed 模式下由 hub 分配；static 模式下等于 HELLO.NodeID，表示确认） |
| 10 | 2 | HubNodeID（告知对端 hub 是谁） |
| 12 | 4 | Reserved |

> 为什么 HELLO_ACK 要带 responder 身份：虽然双方都发了 HELLO，但 HELLO_ACK 是对收到 HELLO 的确认。在时序上，可能 A 的 HELLO 先到 B，B 回 HELLO_ACK + 自己的 HELLO；但 A 可能在收到 B 的 HELLO 之前就需要确认 B 的身份（例如 seed 模式下获取 AssignedNodeID 后才知道自己是谁）。冗余传 responder 信息确保无论收包顺序如何，都能完成握手。

**`HEARTBEAT` / `HEARTBEAT_ACK` 消息体（16 字节）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 8 | SenderTimestampNs（`u64`，`SystemTime::now()` 纳秒） |
| 8 | 8 | EchoTimestampNs（HEARTBEAT 填 `0`；HEARTBEAT_ACK 回显对端 SenderTimestampNs） |

**`MEMBER_UP` / `MEMBER_DOWN` 消息体（24 字节）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | NodeID |
| 2 | 1 | State（`0=DOWN, 1=ACTIVE`） |
| 3 | 1 | AddrFamily（`4`=IPv4, `6`=IPv6） |
| 4 | 4 | Epoch |
| 8 | 16 | CtrlAddr（IPv4 存前 4 字节后 12 字节填 0；IPv6 存满 16 字节） |

> Seed 模式下新节点收到 MEMBER_SNAPSHOT 后要 dial 其他成员，因此必须含完整地址。控制面 listen 端口编入 CtrlAddr 的方式：IPv4 前 4 字节 IP + 偏移 4 处的 2 字节端口（即 `SocketAddrV4` 的 6 字节）后补零；或统一用 16 字节 `SocketAddrV6` 编码。首版选前者（IPv4-only 足够 toy 级）。

**简化方案**（首版 IPv4-only，20 字节）：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | NodeID |
| 2 | 1 | State |
| 3 | 1 | Reserved |
| 4 | 4 | Epoch |
| 8 | 4 | CtrlIpv4（`u32` big-endian） |
| 12 | 2 | CtrlPort（`u16` big-endian） |
| 14 | 2 | DataPort（`u16`，M2 用，M1 填 `0`） |
| 16 | 4 | Reserved |

**`MEMBER_SNAPSHOT` 消息体（变长）**：

| 偏移 | 长度 | 字段 |
|---|---|---|
| 0 | 2 | Count |
| 2 | `Count * 20` | Count 个 MEMBER_UP 消息体（上述简化方案格式）|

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
    pub ctrl_listen_port: u16,  // 本端控制面监听端口
    pub data_port:       u16,   // M2 用，M1 填 0
    pub initial_credits: u32,   // M2 用，M1 填 0
}
impl HelloMsg {
    pub fn encode(&self) -> [u8; 24] { ... }
    pub fn decode(buf: &[u8; 24]) -> Result<Self, UbError> { ... }
}

pub struct HelloAckMsg {
    pub responder_node_id: u16,
    pub responder_pod_id:  u16,
    pub responder_epoch:   u32,
    pub assigned_node_id:  u16,  // seed 模式分配；static 模式确认
    pub hub_node_id:       u16,
}
impl HelloAckMsg {
    pub fn encode(&self) -> [u8; 16] { ... }
    pub fn decode(buf: &[u8; 16]) -> Result<Self, UbError> { ... }
}

pub struct HeartbeatMsg {
    pub sender_ts_ns: u64,
    pub echo_ts_ns:   u64,   // 0 for request, mirrored for ack
}

pub struct MemberMsg {
    pub node_id:   u16,
    pub state:     u8,          // 0=DOWN, 1=ACTIVE
    pub epoch:     u32,
    pub ctrl_ipv4: std::net::Ipv4Addr,
    pub ctrl_port: u16,
    pub data_port: u16,         // M2 用，M1 填 0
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
    fn kind(&self) -> &'static str;   // "tcp" | "udp" | "uds"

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
│   └── udp.rs          # UdpFabric / UdpListener / UdpSession
```

M1 控制面使用 TCP；UDP 实现基本的 Fabric trait 以便单测和 M2 数据面衔接。RDMA / fabric fallback 等高级特性留到 M4+ 按需引入。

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

// send: [4B big-endian length][payload]
// recv: 读 4B length → 读 length 字节 payload → 返回 BytesMut
```

实现逻辑：
- `send`：`writer.write_all(&(data.len() as u32).to_be_bytes()).await?` → `writer.write_all(data).await?` → `writer.flush().await?`
- `recv`：读 4 字节 → `u32::from_be_bytes` 得到 `len` → `BytesMut::zeroed(len)` → `reader.read_exact(&mut buf).await?` → 返回

**统一大端**：wire 协议全线大端，length-prefix 也用大端，避免混淆。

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

### 5.4 UDP 实现

UDP 在 fabric 层仍提供与 TCP 相同的 `Session::send/recv` 消息边界，便于 M2 数据面直接使用。

**报文格式**：一个 UDP datagram = 一条完整消息（无需 length-prefix，datagram 自带边界）。`send` 时 payload 直接作为 UDP 载荷；`recv` 时整个 datagram 即一条消息。约束：`payload.len() <= mtu`（默认 1400），超限返回 `UbError::PayloadTooLarge`。

**`UdpFabric::listen(local)`**：
- `tokio::net::UdpSocket::bind(local)` → `Arc<UdpSocket>`
- `UdpListener` 持有该 Arc，`accept()` 循环 `recv_from`：首次见到某 `peer_addr` 时创建 `UdpSession`，通过 `DashMap<SocketAddr, mpsc::Sender>` 做 per-peer demux

**`UdpFabric::dial(peer)`**：
- 绑定 `0.0.0.0:0`，`connect(peer)` 后用 `send/recv`（内核过滤非对端包）
- 返回 `UdpSession { socket, peer }`

**与 TCP 的主要差异**：

| 项 | TCP | UDP |
|---|---|---|
| 丢包/乱序 | TCP 解决 | Fabric 不解决，M2 ub-transport 处理 |
| accept | 真三次握手 | 首包即会话 |
| 消息边界 | length-prefix 封装 | datagram 天然边界 |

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
        dial(peer_addr)
        ──── TCP 连接建立后，双方都发 HELLO ────
        A → HELLO(A.node_id, A.epoch, A.ctrl_listen_port, ...)
        B → HELLO(B.node_id, B.epoch, B.ctrl_listen_port, ...)
        B → HELLO_ACK(B 的身份, assigned=A.node_id, hub=...)
        A → HELLO_ACK(A 的身份, assigned=B.node_id, hub=...)
        ──── 双方 NodeTable.insert(ACTIVE) ────
        失败 → 重试（指数退避，最多 max_connect_retries 次）

同时监听入站连接：
  accept() → 同上双向 HELLO 交换
```

> 为什么双向：A 拨号 B，如果 B 不发 HELLO，A 就不知道 B 的 epoch。当 B 重启后 A 无法检测 epoch 变化，违反"旧会话正确失效"的验收标准。

重复连接（A→B 同时 B→A）的去重：
- 以**较小 NodeID 方保留出站连接**：两端都收到入站 HELLO 时，NodeID 较大的一方关闭自己的出站连接，保留入站连接。
- 实现：`NodeTable` 在 upsert 时检查 `node_id` 是否已有 ACTIVE 连接；若有且 epoch 相同，新连接完成 HELLO_ACK 后立即 close。

#### Seed 模式

```
新节点 (Node X，不知道自己 NodeID 或知道配置分配的 NodeID)：
  └── dial(seed_addr)
        X → HELLO(node_id=0xFFFF 表示请求分配, epoch, ctrl_listen_port)
        Hub → HELLO(hub 身份)
        Hub → HELLO_ACK(assigned_node_id=42, hub_node_id=0)
        X → HELLO_ACK(...)
        Hub → MEMBER_SNAPSHOT（当前所有 ACTIVE 节点，含完整 ctrl_addr）
        → for each member: dial(member.ctrl_addr) → 双向 HELLO

Hub (Seed)：
  ├── 收到 HELLO → 分配 NodeID（若请求方 node_id == 0xFFFF）
  ├── 双向 HELLO + HELLO_ACK
  ├── 发 MEMBER_SNAPSHOT（当前所有成员，含 IP + Port）
  └── 广播 MEMBER_UP(NodeX, ctrl_addr) 给所有其他 ACTIVE 成员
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
  listen: "0.0.0.0:8900"    # M1 预留，不启动数据面
  fabric: udp                # udp | tcp | uds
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

#[derive(serde::Deserialize)]
pub struct DataConfig {
    pub listen: String,
    #[serde(default = "default_fabric")]
    pub fabric: String,            // "udp" | "tcp" | "uds"
    #[serde(default = "default_mtu")]
    pub mtu: u32,
}

fn default_fabric() -> String { "udp".to_string() }
fn default_mtu() -> u32 { 1400 }
```

M1 仅解析 `DataConfig`，不启动数据面。M2 启动时根据 `fabric` 字符串构造对应的 `Box<dyn Fabric>`。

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
| HELLO 交换方向 | 双向（两端都发 HELLO + HELLO_ACK） | 单向无法让拨号方获取被动方 epoch，导致重启检测失效 |
| 重复连接去重 | 小 NodeID 方保留出站连接 | 简单对称规则，无需额外协调 |
| MemberMsg 地址格式 | IPv4-only（`u32` IP + `u16` port） | Toy 级不需要 IPv6；后续可扩展 |
| Admin HTTP vs Unix socket | HTTP | unibusctl 可以跨机器用，调试方便 |
| TCP length-prefix 端序 | 大端 | 与 wire 协议全线大端一致 |

---

## 10. 测试计划

### 10.1 单元测试

| 测试 | 位置 | 内容 |
|---|---|---|
| 控制帧编解码 | `ub-wire/tests/` | HELLO / HEARTBEAT / MEMBER_UP 往返序列化 |
| NodeTable CRUD | `ub-control/tests/` | upsert / mark_down / drain_dead 幂等性 |
| 状态机转换 | `ub-control/tests/` | CONNECTING→ACTIVE→DOWN→ACTIVE（重连） |
| Length-prefix（TCP） | `ub-fabric/tests/` | 多条消息连续 send/recv，边界对齐正确 |
| UDP 往返 / MTU | `ub-fabric/tests/udp_roundtrip.rs` | 本机 loopback 互发；含 mtu 上限消息 |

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

---

## 12. 实现步骤拆解

共 8 步。每步交付可编译 + 对应单测通过；步骤之间有明确依赖关系。

### Step 1：Workspace 骨架 + ub-error

**交付**：Cargo workspace 能 `cargo build`，所有 crate 为空壳。

**具体内容**：
- 创建 `Cargo.toml`（workspace members）
- 创建 `crates/ub-error/` — `UbError` enum（§3 完整定义）
- 创建 `crates/ub-wire/`、`crates/ub-fabric/`、`crates/ub-control/` — 仅 `lib.rs` 导出空模块
- 创建 `bins/unibusd/`、`bins/unibusctl/` — 仅 `fn main() {}`
- `.gitignore` 包含 `/target`

**验收**：`cargo build --workspace` + `cargo test --workspace` 零错误。

**预估代码量**：~100 行（大部分是 Cargo.toml）

### Step 2：ub-wire 控制面编解码

**交付**：控制面所有消息的 encode/decode 函数 + 单测。

**具体内容**：
- `crates/ub-wire/src/ctrl.rs` — `CtrlHeader`、`HelloMsg`、`HelloAckMsg`、`HeartbeatMsg`、`MemberMsg` 的编解码（§4 全部格式）
- `crates/ub-wire/src/lib.rs` — 公共导出
- `crates/ub-wire/tests/ctrl_roundtrip.rs` — 每种消息往返序列化断言

**验收**：`cargo test -p ub-wire` 通过；覆盖所有消息类型的正常 + magic 错误 + version 错误路径。

**预估代码量**：~400 行

### Step 3：ub-fabric TCP 实现

**交付**：`Fabric` / `Listener` / `Session` trait + `TcpFabric` 完整实现。

**具体内容**：
- `crates/ub-fabric/src/lib.rs` — trait 定义（§5.1）
- `crates/ub-fabric/src/tcp.rs` — `TcpFabric` / `TcpAcceptor` / `TcpSession`（§5.3，含大端 length-prefix）
- `crates/ub-fabric/tests/tcp_roundtrip.rs` — 本机 loopback，一端 listen+accept，一端 dial，互发多条消息

**验收**：`cargo test -p ub-fabric` 通过；测试覆盖：空消息、1 字节消息、接近 64KB 的大消息、连续 100 条消息。

**预估代码量**：~300 行

### Step 4：ub-fabric UDP 实现

**交付**：`UdpFabric` 基本实现 + 单测。

**依赖**：Step 3（trait 定义）

**具体内容**：
- `crates/ub-fabric/src/udp.rs` — `UdpFabric` / `UdpListener` / `UdpSession`（§5.4）
- `crates/ub-fabric/tests/udp_roundtrip.rs` — 同 TCP 测试矩阵

**验收**：`cargo test -p ub-fabric` 全部通过（TCP + UDP）。

**预估代码量**：~250 行

### Step 5：ub-control 核心（NodeTable + PeerConn + HELLO 握手）

**交付**：两个节点能通过 TCP 完成双向 HELLO 握手，NodeTable 中互相可见。

**依赖**：Step 2 + Step 3

**具体内容**：
- `crates/ub-control/src/config.rs` — `ControlConfig` 结构体
- `crates/ub-control/src/node_table.rs` — `NodeTable`（§6.8）
- `crates/ub-control/src/peer.rs` — `PeerConn`（§6.5）：recv_task / send_task，HELLO/HELLO_ACK 处理，epoch 校验
- `crates/ub-control/src/lib.rs` — `ControlPlane::start()`：绑定监听 + 拨号建连 + spawn PeerConn
- `crates/ub-control/tests/two_node_hello.rs` — 集成测试：启动两个 ControlPlane 实例，验证双方 `node_list()` 互见

**验收**：`cargo test -p ub-control` 通过；日志显示完整的 HELLO → HELLO_ACK → ACTIVE 转换。

**预估代码量**：~600 行

### Step 6：ub-control 心跳 + 故障检测 + 状态机

**交付**：节点 kill 后 ≤5s 内被其他节点标记为 DOWN。

**依赖**：Step 5

**具体内容**：
- `crates/ub-control/src/heartbeat.rs` — `HeartbeatTask`（§6.6）：周期发心跳、检测超时、调用 `node_table.mark_down()`
- 扩展 `PeerConn` recv_task：处理 `HEARTBEAT` → 回 `HEARTBEAT_ACK`；处理 `HEARTBEAT_ACK` → 更新 `last_seen`
- 扩展 `ControlPlane`：`subscribe_events()` → `broadcast::Receiver<ControlEvent>`
- 处理 TCP 断连：recv task 退出 → 触发 mark_down
- `crates/ub-control/tests/node_failure.rs` — 启动 3 个 ControlPlane，关闭 1 个，验证另外 2 个在 5s 内收到 `NodeDown` 事件

**验收**：故障检测测试通过；重复运行 10 次无 flake。

**预估代码量**：~400 行

### Step 7：ub-control Hub 广播 + Seed Bootstrap + 重连

**交付**：星形拓扑 + seed 模式完整可用。

**依赖**：Step 6

**具体内容**：
- `crates/ub-control/src/hub.rs` — Hub 逻辑（§6.7）：转发 MEMBER_UP/DOWN、发送 MEMBER_SNAPSHOT
- `crates/ub-control/src/bootstrap.rs` — static / seed 两种模式的启动流程（§6.4）；重复连接去重
- 节点重启（新 epoch）→ 旧会话失效 → 重新握手
- `crates/ub-control/tests/seed_bootstrap.rs` — 先启动 hub，再逐个启动 2 个 seed 节点，验证全员互见
- `crates/ub-control/tests/node_rejoin.rs` — 关闭一个节点并重启，验证 epoch 变化后重新握手成功

**验收**：seed 测试 + 重连测试通过。

**预估代码量**：~500 行

### Step 8：unibusd + unibusctl + e2e

**交付**：M1 完整可用二进制 + 端到端测试。

**依赖**：Step 7

**具体内容**：
- `bins/unibusd/src/main.rs` — CLI 参数解析（`--config`）、YAML 配置加载、tracing 初始化、启动 ControlPlane、启动 Admin HTTP server、信号处理（§7.2）
- `bins/unibusd/src/admin.rs` — axum HTTP server：`GET /admin/node/list` + `GET /admin/node/:id`（§7.3）
- `bins/unibusctl/src/main.rs` — `node list` / `node info` 子命令（§8）
- 示例配置文件：`tests/node0.yaml` / `tests/node1.yaml` / `tests/node2.yaml`
- `tests/m1_e2e.sh` — 端到端脚本（§10.2）

**验收**：M1 全部验收标准（§1.2）通过。

**预估代码量**：~500 行

### 步骤依赖图

```
Step 1  ──►  Step 2  ──►  Step 5  ──►  Step 6  ──►  Step 7  ──►  Step 8
                │                                                    ▲
                └──►  Step 3  ──►  Step 4                            │
                      (Step 3 也被 Step 5 依赖)  ────────────────────┘
```

**并行机会**：Step 2（wire）和 Step 3+4（fabric）可并行开发。

### 总预估

| 度量 | 值 |
|---|---|
| 总代码量 | ~3000 行 Rust + ~100 行 YAML/shell |
| 步骤数 | 8 |
| 关键路径 | Step 1 → 2 → 5 → 6 → 7 → 8（6 步串行） |
