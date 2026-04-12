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
| `ub-fabric` crate | `Fabric` / `Listener` / `Session` trait + **TCP / UDP / UDS** 实现；**可选** `rdma` feature 走 **libibverbs（RoCE 数据面）**；`FabricSelector` 负责 **类型选择与 fallback** |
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
│   ├── ub-fabric/              # Fabric + TCP/UDP/UDS；可选 rdma；selector / fallback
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
    /// "tcp" | "udp" | "uds" | "rdma"（RoCE 数据路径，见 §5.6）
    fn kind(&self) -> &'static str;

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
│   ├── lib.rs          # Fabric / Listener / Session trait 导出 + FabricKind
│   ├── tcp.rs          # TcpFabric / TcpListener / TcpSession
│   ├── udp.rs          # UdpFabric / UdpListener / UdpSession（见 §5.5）
│   ├── uds.rs          # UdsFabric（Unix Domain Socket，测试方便）
│   ├── selector.rs     # FabricSelector / FallbackFabric（见 §5.7）
│   └── rdma.rs         # 仅 `feature = "rdma"`：libibverbs 封装（见 §5.6）
├── build.rs            # 可选：rdma feature 时 probe libibverbs
└── Cargo.toml          # optional rdma-sys / 链接 libibverbs + librdmacm
```

**M1 控制面**仍推荐 **TCP**（§9）。**UDP fabric** 在 M1 要求 **实现完整**（便于单测 fabric trait、与 M2 数据面衔接）；**RoCE/libibverbs** 在 M1 作为 **可选编译目标 + 设计落地**，默认 feature 关闭，避免无 RDMA 网卡环境无法 `cargo build`。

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

### 5.5 UDP 实现细节（M1 必交付实现，非桩）

UDP 无连接、无可靠字节流，本设计在 **fabric 层** 仍提供与 TCP 相同的 **`Session::send/recv` 消息边界**，便于 `ub-control` / 未来 `ub-transport` 共享同一抽象。

#### 5.5.1 报文格式（单 datagram = 一条消息）

与 TCP 相同：**一条逻辑消息** = 一个 UDP 载荷，结构为：

```text
[ 4 B u32_le payload_len ][ payload_len 字节 ]
```

约束：

- `4 + payload_len <= data.mtu`（默认 **1400**，与 REQUIREMENTS / 总设计一致），否则 `send` 返回 `UbError::PayloadTooLarge`，由上层（M2 传输层）分片，**fabric 不负责跨 UDP 分片**。
- 控制面若未来走 UDP（不推荐），单条消息也应满足上述上限。

#### 5.5.2 `UdpFabric` / `UdpListener` / `UdpSession`

- **`UdpFabric::listen(local)`**  
  - `tokio::net::UdpSocket::bind(local)`，得到 `Arc<UdpSocket>`。  
  - `UdpListener` 内持有该 `Arc`，`accept()` **循环** `recv_from`：每收到一个合法 `[len][payload]` 且 `len` 与 UDP 载荷长度一致，为 **对端 `SocketAddr`** 交付一条逻辑上的 **`UdpSession`**（实现可选用 `mpsc` 把 datagram 投递到该 peer 专属任务，使 `Session::recv` 仅从队列取，从而 **同一 peer 多条并发入站** 仍保持消息边界）。

- **`UdpFabric::dial(peer)`**  
  - 绑定 `0.0.0.0:0`（或配置 `data.bind`），`Arc<UdpSocket>`。  
  - `UdpSession { socket, peer }`：`send` 使用 `send_to(peer, ...)`；`recv` 使用 `recv_from`，**仅接受 `from == peer` 的 datagram**，其余丢弃并计数 `udp_stray_datagrams`（可观测）。

- **可选优化**：Linux 上对 `UdpSocket` 调用 `connect(peer)`，之后用 `send`/`recv`，由内核丢弃非对端包，减少用户态过滤。

#### 5.5.3 与 TCP 的差异（实现注意）

| 项 | TCP Session | UDP Session |
|---|---|---|
| 连接语义 | 已建立双向流 | 逻辑对由 `(local_bind, remote)` 约定 |
| 半包 | 不存在（length-prefix 一次读满） | 不存在（一 datagram 一消息） |
| 丢包/乱序 | 由 TCP 解决 | **M1 fabric 不解决**；M2 `ub-transport` 用序号+ACK |
| `Listener::accept` | 真三次握手 | **首包即会话**：首个合法 datagram 的来源 addr 作为 peer |

#### 5.5.4 测试要求（M1）

- `ub-fabric/tests/udp_roundtrip.rs`：本机 `127.0.0.1`，一端 `listen` 一端 `dial`，互发多条消息，边界 `mtu-4`。  
- 与 **§10.1** 的 length-prefix 测试并列，保证 UDP 与 TCP 行为一致（仅传输语义不同）。

### 5.6 RoCE 数据路径（可选）：libibverbs / rdma_cm

本节描述 **数据面** 可选实现（**M2 及以后** 由 `ub-transport` 真正接入）；M1 在文档与代码结构中 **预留 feature 与类型**，便于有 Mellanox / RoCE 环境时联调。

#### 5.6.1 依赖与编译模型

- **系统库**：`libibverbs`、**`librdmacm`**（建议用 CM 建链，避免手写 RoCE v2 GID 解析的易错路径）。  
- **Rust 侧**：优先使用已有 FFI（如 `rdma-sys` / `ibverbs-sys` 等维护中 crate），或 `bindgen` 生成 `infiniband/verbs.h`、`rdma/rdma_cma.h` 的最小绑定；**链接参数** `-libverbs -lrdmacm -lpthread`（具体以平台为准）。  
- **Cargo**：`ub-fabric` 增加 **optional feature** `rdma`；**默认关闭**，CI 无网卡仍可全绿。

#### 5.6.2 架构取舍：verbs 与 `Session` trait 的映射

RC QP 提供 **可靠有序** 的 SEND/RECV **消息边界**（每 post 一条 RECV/SEND 对应一次完成）。推荐实现策略：

1. **建链**：`rdma_create_id` → `rdma_resolve_addr` / `rdma_resolve_route`（配置提供对端 IP + rdma_cm 端口）→ `rdma_connect` / `rdma_accept`。  
2. **资源**：`pd`、`cq`（可每设备共享）、`qp`（**RC**）、注册 **pre-posted recv** 环形缓冲（深度可配置）。  
3. **消息封装**：与 TCP/UDP 相同，在 SEND 缓冲区放 `[u32_le len][payload]`；接收侧每完成一次 RECV 交付一条 `BytesMut` 给上层。  
4. **异步**：`ibv_poll_cq` 放在 **专用 blocking 线程**（或 `tokio::task::spawn_blocking` 轮询），通过 `tokio::sync::mpsc` 与 async 边界交互，避免在 async 任务里 busy-poll。

**不在 M1 承诺**：大规模 QP、动态 MR 与 M2 MR 目录打通、多 GID 路径热切换（可作后续增强）。

#### 5.6.3 与控制面的关系

- **控制面**仍走 **§5.3 TCP**（或小规模实验可走 UDP fabric，但不推荐）。  
- RoCE 仅作为 **`data.fabric`** 的一种实现，参与 **§5.7** 的选型与 fallback。

### 5.7 Fabric 类型选择与 Fallback

#### 5.7.1 配置（扩展 `data` 段，与 §7.1 对齐）

```yaml
data:
  listen: "0.0.0.0:8900"
  mtu: 1400

  # 向后兼容：等价于 preferred: [udp]
  # fabric: udp

  fabric:
    strategy: fallback          # single | fallback（M2+ 可加 parallel_probe）
    preferred: [ rdma, tcp, udp ]   # 按顺序尝试；未启用 rdma feature 或无设备则跳过 rdma
    dial_timeout_ms: 500        # 单次 dial / rdma_cm 建链超时
    fallback: true              # false 时仅用 preferred 中第一个成功的类型，后续不再尝试

  # 仅当启用 `ub-fabric` 的 `rdma` feature 且 preferred 含 rdma
  rdma:
    device: "mlx5_0"            # 或 auto：首个 ACTIVE 端口
    gid_index: 3                # 与 `ibv_devinfo -v` 一致
    port: 4791                  # rdma_cm 监听端口示例（与 data.listen 可分离）
```

#### 5.7.2 `FabricSelector` / `FallbackFabric`（`selector.rs`）

1. **解析配置**：构造有序 `candidates`（`TcpFabric` / `UdpFabric` / 可选 `RdmacmFabric`）。无 IB 设备或 feature 未开时 **不加入** `RdmacmFabric`，并打 `WARN`。  
2. **`FallbackFabric::dial(peer)`**：对 `preferred` 顺序依次 `dial(peer)`，单次超时 `dial_timeout_ms`；**首个成功**的 `Session` 作为 active，记录 `active_kind`（日志；M5 可暴露为 metric）。**全部失败** → `UbError::LinkDown` 或聚合 `UbError::Internal`。  
3. **`FallbackFabric::listen(local)`**：  
   - **M1 约定**：`listen` 使用 **`preferred` 中第一个「支持 listen 且已启用」的类型** 绑定 `data.listen`（通常 **TCP** 或 **UDP**；**RDMA CM** 使用独立 `rdma.port` 建 `rdma_bind_addr`，不与 UDP 端口复用同一 socket）。  
   - **不对称说明**：`dial` 可 fallback 到 UDP，而 `listen` 只绑一种端口——对端必须配置为能连上该 listen 类型；多栈同时 accept 留 M2（多端口表）。

4. **运行中故障与重连**：连接断开后由 **`ub-transport`（M2）** 触发重新 `dial`；可调用 `dial_with_hint(Option<last_ok_kind>)` **优先重试上次成功类型**，减少每次全链扫描。

#### 5.7.3 与 FR / 总设计的一致性

- **默认 UDP** 的部署：`preferred: [udp]` 或 `fabric: udp`。  
- **RoCE 不豁免应用层 FR-REL**：若业务仍要求「至多一次 + 去重与序号」，即使底层 RC 可靠，也应在 **transport** 层保留与总设计一致的序号空间（除非单独评审决议「RC 路径简化」并改需求）。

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
  listen: "0.0.0.0:8900"    # M1 预留，不启动数据面业务；fabric 仍可实现并单测
  mtu: 1400
  # 简单模式（与旧 YAML 兼容）
  # fabric: udp
  fabric:
    strategy: fallback
    preferred: [ tcp, udp ]   # M1 无 RDMA 环境：tcp 优先便于本机调试；生产数据面可改为 [rdma, tcp, udp]
    dial_timeout_ms: 500
    fallback: true
  # rdma: { device: "mlx5_0", gid_index: 3, port: 4791 }   # 启用 ub-fabric/rdma feature 时取消注释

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
    #[serde(default = "default_mtu")]
    pub mtu: u32,
    /// 兼容旧配置 `fabric: udp` 与新配置 `fabric: { strategy: ... }`
    pub fabric: DataFabricUnion,
    pub rdma: Option<RdmaConfig>,
}

fn default_mtu() -> u32 { 1400 }

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum DataFabricUnion {
    Short(String),                 // "udp" / "tcp" / "rdma"
    Detailed(DataFabricSelector),
}

#[derive(serde::Deserialize)]
pub struct DataFabricSelector {
    pub strategy: FabricStrategy,
    pub preferred: Vec<String>,   // "rdma" | "tcp" | "udp"
    pub dial_timeout_ms: u64,
    #[serde(default = "default_fallback_enabled")]
    pub fallback: bool,
}

fn default_fallback_enabled() -> bool { true }

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FabricStrategy { Single, Fallback }

#[derive(serde::Deserialize)]
pub struct RdmaConfig {
    pub device: String,
    pub gid_index: u8,
    pub port: u16,
}
```

`unibusd` 在 M2 启动数据面时调用 `FabricSelector::from_data_config(&cfg.data)?` 构造 `Arc<dyn Fabric>`（或 `FallbackFabric` 包装），M1 仅解析校验配置字段。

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
| 控制面 TCP vs UDP | **控制面固定 TCP** | 消息小、要可靠；不采用 UDP 控制面 |
| 数据面 UDP fabric | M1 **完整实现** | 与 TCP 同消息边界，为 M2 默认 UDP 数据面打底；丢包由 transport 解决 |
| 数据面 RoCE / libibverbs | **可选 feature `rdma`** | 有网卡时降低 CPU、延迟；默认关闭保证无硬件可编译 |
| Fabric fallback | `preferred` 链 + 超时 | 先 rdma 再 tcp 再 udp 等；listen 与 dial 策略见 §5.7 |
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
| Length-prefix（TCP） | `ub-fabric/tests/` | 多条消息连续 send/recv，边界对齐正确 |
| UDP 往返 / MTU | `ub-fabric/tests/udp_roundtrip.rs` | 见 §5.5.4；含 `mtu-4` 最大消息 |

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
| `ub-transport` 接入 `FabricSelector` | `ub-transport` | M2 数据面 dial 走 preferred + fallback |
| `RdmacmFabric`（`feature = "rdma"`） | `ub-fabric/src/rdma.rs` | RoCE RC QP + 与 TCP 相同 length-prefix 消息封装 |
