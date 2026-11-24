# demo2

面向上位机 V2 的 Rust MVP。项目把设备接入、协议解码、会话管理、事件分发、告警、持久化和 UI 展示拆成相对清晰的模块，当前推荐按“采集服务 + UI 客户端”两个进程运行。

## 当前能力

- TCP 设备接入：监听 `127.0.0.1:19010`，处理二进制帧、粘包拆包、CRC 校验和 ACK 回包。
- 串口接入：支持 legacy demo 帧，以及 `sent` / `sent1` / `sent2` / `sent3` 等 SENT 数据模式。
- CAN 接入：可通过 TSMaster / TC1016 相关配置启用，支持 SENT 数据滤波。
- UI 数据流：监听 `127.0.0.1:19011`，向 UI 客户端推送带版本头和长度前缀的 bincode 二进制帧。
- 健康检查：监听 `127.0.0.1:19012`，提供 `/health` 和 `/ready`。
- 控制接口：监听 `127.0.0.1:19013`，通过 TCP JSON 行命令更新 SENT 跳变阈值。
- 告警服务：按传感器阈值触发和恢复告警事件。
- PostgreSQL 持久化：写入遥测、告警和系统事件，遥测表按日期分区。
- UI 客户端：展示多传感器实时曲线、状态、告警记录和历史数据回放视图。

## 界面帧率（Windows）

UI 顶部同时显示 `UI FPS`（界面更新频率）和 `Displayed FPS`（Windows 显示事件统计）。
主 UI 默认关闭垂直同步，并在每帧请求立即重绘，不再主动等待 16ms。顶部“垂直同步”开关可立即启用/关闭同步，无需重启；当前开关支持 Windows WGL/Glow 后端，通过驱动交换间隔接口切换并读回确认。不支持时禁用开关，失败时显示原因；重启恢复默认关闭。
实际速率受渲染耗时、驱动和窗口系统影响，关闭同步后 CPU/GPU 占用可能增加。
`Displayed FPS` 仍受显示器及系统呈现方式约束，不一定与 `UI FPS` 一同升高。
首次运行 `powershell -File scripts/install_presentmon.ps1` 下载并校验官方 PresentMon 2.3.1 独立采集程序，不安装系统服务。
启动 UI 时自动在后台采集当前进程，无额外控制台窗口；退出 UI 时结束自己的采集会话。
ETW 采集要求管理员权限，或将账户加入 Windows `Performance Log Users` 用户组并重新登录。
权限不足、采集失败、无显示数据时显示 `--`，悬停查看原因，不回退成 UI FPS，也不把未知数据当成零帧。

默认寻找 UI 可执行文件旁的 `PresentMon-2.3.1-x64.exe`、其 `tools/presentmon` 子目录，以及开发目录的 `tools/presentmon`。
也可以通过 `DEMO2_PRESENTMON_PATH` 指定兼容的 2.3.1 可执行文件路径。分发时附带安装脚本下载的 `LICENSE.txt`。

统计使用 `CPUStartTime + DisplayLatency` 得到呈现时间，仅计入 `DisplayedTime > 0` 的帧，
按约 1 秒窗口的显示时间间隔计算，每 250ms 发布一次。ETW 事件本身有延迟；超过 3 秒没有有效事件时清除旧值。
同一进程出现多个呈现链时取最近最活跃的一条，不累加帧率；该项目目前只有一个原生主窗口。
这是系统追踪的呈现帧率，不是显示器物理发光测量，也不比较相邻帧的像素是否相同。
OpenGL 的事件可用性依赖驱动和窗口状态。

官方接口说明：https://github.com/GameTechDev/PresentMon/blob/v2.3.1/README-ConsoleApplication.md

## 项目结构

```text
src/
  app/        告警服务和业务编排
  bus/        EventBus、Store、应用事件
  db/         PostgreSQL schema
  domain/     领域类型
  ingress/    TCP、串口、CAN 接入
  protocol/   帧协议、SENT 编解码
  session/    设备会话状态机、ACK、pending 请求
  signal/     信号处理
  transport/  TCP、串口、CAN 传输抽象
  bin/        collector、UI、sender、DB 工具
```

更细的架构说明见 `docs/architecture.md`，接口协议见 `docs/api.md`。

本轮问题现象、修复措施和验证结果见 [采集项目问题修复与验证记录](docs/review-fixes-2026-10-28.md)。

## 环境要求

- Rust stable，项目使用 edition 2024。
- Windows PowerShell，串口 / UI / 一键启动脚本主要按 Windows 环境编写。
- Docker Desktop，可选，用于启动本地 PostgreSQL。
- PostgreSQL 16，可选；不可用时采集服务继续运行，后台写入器保留当前批次并退避重连。显式禁用持久化请设置 `DEMO2_DISABLE_DB=1`。

## 快速开始

1. 启动 PostgreSQL：

```powershell
docker compose up -d postgres
```

如果使用 Windows 本机安装的 PostgreSQL 18，而不是 Docker，请在管理员 PowerShell 中启动服务，并设置为开机自动启动：

```powershell
Start-Service -Name "postgresql-x64-18"
Set-Service -Name "postgresql-x64-18" -StartupType Automatic
Get-Service -Name "postgresql-x64-18"
```

不同 PostgreSQL 版本的服务名可能不同，可先运行 `Get-Service *postgres*` 查询实际名称。

`docker-compose.yml` 默认创建：

- 数据库：`demo2`
- 用户：`postgres`
- 密码：`123456`
- 端口：`5432`

2. 创建本地配置：

```powershell
Copy-Item config.toml.example config.toml
```

3. 初始化数据库和分区 schema：

```powershell
cargo run --bin init_db
```

4. 启动采集服务：

```powershell
cargo run --bin collector_service
```

5. 启动 UI 客户端：

```powershell
cargo run --bin ui_client
```

6. 发送测试 TCP 数据：

```powershell
cargo run --bin sender_stress_report
```

不带参数默认测试 4 路信号、目标 3500 tick/s（每路 3500 条/秒，合计 14000 条/秒），连续运行 60 秒。
参数可以覆盖默认值，例如改为每路 3000 条/秒并运行 30 秒：

```powershell
cargo run --release --bin sender_stress_report -- --channels 4 --tick-hz 3000 --seconds 30
```

一个 tick 发送每路各一个样本。只运行一个连续阶段，没有扫频或阶段间停顿。
发送器采用截止时间计时，高频测试会短暂忙等以避免普通休眠的计时粒度影响，并保留逐条 ACK，
实际达到的速率以 `actual` 为准。ACK 成功仅代表采集端确认，不代表 UI 无丢弃。
每次连接会打印 `UI device: tcp://...`，在 UI 的 TCP 视图中选择本次连接的设备；再次运行时端口可能变化。

采集服务的 UI 转发连接启用 TCP_NODELAY，并将长度前缀和正文合并成一次写入，减少小包等待造成的批量到达。
可用以下手动诊断检查接收间隔和采集至探针延迟（运行中的采集服务默认位于 19011；支持 `DEMO2_UI_FEED_ADDR` 和 `DEMO2_PROBE_SECONDS`）：

```powershell
cargo test --bin ui_client live_feed_timing_probe -- --ignored --nocapture
```

探针不测量 UI 内部队列或显示帧率；其平均接收速率包含发送前后的观察空档，不能直接作为发送器实际速率。

也可以使用 `sender_1min` 回放导出的 CAN 数据文件：

```powershell
$env:DEMO2_EXPORT_PATH = "D:\path\to\export.txt"
cargo run --bin sender_1min
```

## 一键启动

项目提供 Windows 启动脚本：

```powershell
.\scripts\run_demo2.ps1
```

常用参数：

```powershell
.\scripts\run_demo2.ps1 -WithDocker
.\scripts\run_demo2.ps1 -WithDocker -WithSender
```

- `-WithDocker`：先执行 `docker compose up -d postgres`。
- `-WithSender`：尝试启动相邻目录 `tcp_frame_sender` 中的 sender，默认 bin 为 `sender_1min`。
- `-SenderBin <name>`：指定外部 sender bin。

## 配置说明

`collector_service` 会读取项目根目录的 `config.toml`。未找到或解析失败时使用内置默认值。

常用配置：

```toml
[collector]
ingress_addr = "127.0.0.1:19010"
ui_feed_addr = "127.0.0.1:19011"
control_addr = "127.0.0.1:19013"
health_addr = "127.0.0.1:19012"

pg_dsn = "host=127.0.0.1 port=5432 user=postgres password=123456 dbname=demo2"
pg_connect_max_retries = 20
pg_connect_retry_ms = 1000

serial_port = "COM3"
serial_auto_detect = false
serial_baud = 2000000
serial_mode = "sent"

can_enabled = false
can_hardware_name = "TC1016"
can_hardware_subtype = 11
can_channel = 0
can_baud_kbps = 500
can_data_baud_kbps = 2000
can_channels = [0, 1, 2, 3]
can_signal_watchdog_enabled = true
can_signal_timeout_ms = 2000
can_signal_watchdogs = [
  { channel = 0, can_id = 1, label = "SENT T2/S" },
  { channel = 1, can_id = 2, label = "SENT T1" },
]

db_filter_enabled = false
db_filter_order = 10
db_filter_sample_rate_hz = 48000.0
db_filter_cutoff_hz = 4000.0

sent_filter_enabled = true
sent_filter_window = 10
max_payload = 4096
bus_capacity = 10000
ui_feed_capacity = 10000
```

### T1 / T2 / S 数据处理

CAN SENT 解码器位于 `src/protocol/can_data.rs`。ID 1 根据首字节标志选择小端 `i16` 数据：标志 1 解出 T2 angle、T2 torque，标志 2 解出 S angle；ID 2 解出 T1 angle、T1 torque。即使填充到 64 字节，这两种格式也只解码一次。其他非 TX 且非 ID 1/2/3 的足长帧通过 `decode_sent_data` 解析为 `f32`：

- T1 angle：offset 25
- T1 torque：offset 29
- T2 angle：offset 1
- T2 torque：offset 5
- S angle：offset 49

解析后有两层可选处理：

- `sent_filter_enabled`：CAN SENT 入口处的移动平均滤波。`SentMovingAverage` 在 `src/signal/mod.rs`，对整数和浮点三种格式都生效；按设备、通道和信号维护窗口，只更新当前帧包含的信号。角度信号使用圆周平均，扭矩信号使用算术平均。
- `db_filter_enabled`：raw event bus 到 processed event bus 转发阶段的 Butterworth 低通滤波。启用后，UI feed、告警和数据库写入看到的都是处理后的值。

因此如果需要完整保留原始上传值，应同时关闭 `sent_filter_enabled` 和 `db_filter_enabled`。

常用环境变量覆盖：

- `DEMO2_DISABLE_DB=1`：禁用 PostgreSQL 持久化。
- `DEMO2_COLLECTOR_SERIAL_PORT` / `DEMO2_COLLECTOR_SERIAL_BAUD` / `DEMO2_COLLECTOR_SERIAL_MODE`：覆盖串口接入。
- `DEMO2_COLLECTOR_SERIAL_AUTO_DETECT=1`：未指定 `serial_port` 时持续扫描串口；只有收到当前 `serial_mode` 的有效帧才会选中端口，断开后自动恢复扫描。手动端口优先。
- `DEMO2_COLLECTOR_CAN_ENABLED` / `DEMO2_COLLECTOR_CAN_CHANNEL` / `DEMO2_COLLECTOR_CAN_CHANNELS` / `DEMO2_COLLECTOR_CAN_HW_NAME` / `DEMO2_COLLECTOR_CAN_HW_SUBTYPE`：覆盖 CAN 接入。TC1016 的 subtype 为 `11`。
- `DEMO2_COLLECTOR_CAN_TSMASTER_BIN` / `DEMO2_COLLECTOR_CAN_AUTOSTART_TSMASTER`：配置 TSMaster 启动。
- `DEMO2_COLLECTOR_CAN_BAUD_KBPS` / `DEMO2_COLLECTOR_CAN_DATA_BAUD_KBPS`：覆盖 CAN 仲裁/数据波特率。
- `DEMO2_CAN_SIGNAL_WATCHDOG_ENABLED` / `DEMO2_CAN_SIGNAL_TIMEOUT_MS`：启用 CAN 信号中断看门狗并覆盖超时时间。`can_signal_watchdogs` 留空时按每个启用 Channel 监控任意成功解析的信号帧；配置目标后按 `Channel + CAN ID` 独立监控。
- `DEMO2_SENT_FILTER_ENABLED` / `DEMO2_SENT_FILTER_WINDOW`：覆盖 SENT 滤波配置。
- `DEMO2_UI_FEED_ADDR`：覆盖 UI 客户端连接的 feed 地址。
- `DEMO2_UI_EMBED_COLLECTOR=1`：让 `ui_client` 启动内嵌 collector；优先级高于 `config.toml` 中的 `[ui].embed_collector`。
- `DEMO2_COLLECTOR_CONTROL_ADDR`：覆盖 UI 客户端连接的控制接口地址。
- `DEMO2_PG_DSN`：覆盖 UI 查询历史数据使用的数据库连接串。

## CAN FD SENT 实时帧与状态

ID `0x002`（core1）与 `0x001`（core2）使用 16 字节实时布局，多字节数值均为小端 SENT 原始值，接收端沿用现有公式换算为角度和扭矩：

| 字节 | `0x002`：T1 | `0x001`：S / T2 |
| --- | --- | --- |
| 0 | `1`：T1 触发 | `1`：S 触发；`2`：T2 触发 |
| 1 | 本 core 实时帧循环序号，0–255 | S 与 T2 共用同一序号 |
| 2 | bit 0：已收到有效 T1 数据 | bit 0：有效 S 数据；bit 1：有效 T2 数据 |
| 3 | bit 0：实时发送队列曾溢出 | 同左 |
| 4–5 | 保留 | 最近的 S 角度原始值 |
| 6–7 | 最近的 P1 角度原始值 | 最近的 P2 角度原始值 |
| 8–9 | 最近的 T1 扭矩原始值 | 最近的 T2 扭矩原始值 |
| 10–11 | 触发通道的 SENT 接收计数，低 16 位 | 同左 |
| 12 | 触发帧的原始 SENT 状态半字节 | 同左 |
| 13 | bit 0：P1 故障；bit 1：T1 扭矩故障 | S 触发时 bit 0：S 故障；T2 触发时 bit 0：P2 故障、bit 1：T2 扭矩故障 |
| 14–15 | 保留 | 保留 |

每帧只发布触发通道的数值及状态，且要求 Byte 2 中对应的有效位为 1。即使同帧缓存了另一通道数值，也不重复发布。帧至少需要 16 字节，允许尾部填充；TX 回显、未知触发来源及有效位未设置的帧忽略。Byte 1、3、10–12 和保留字段不作为遥测样本或故障位解析。

Byte 13 已是 MCU 的故障判定结果，接收端仅按故障位报警，不再将测量值与异常数值基准比较。Byte 12 的原始 SENT 状态半字节不参与报警。

| 告警 | 状态掩码 |
| --- | --- |
| `sent_status_angle_t1` | `0x01` |
| `sent_status_torque_t1` | `0x02` |
| `sent_status_angle_t2` | `0x01` |
| `sent_status_torque_t2` | `0x02` |
| `sent_status_s` | `0x01` |

按 CAN 通道维护五项独立状态：对应故障位为 1 时触发 Critical 告警，为 0 时恢复，持续异常去重；本帧未携带的状态保持原样。告警及恢复沿用现有 UI、快照和报警记录链路。SENT 状态窗口显示五个独立指示灯；回放将告警标注到对应曲线，历史 `sent_status_t1`、`sent_status_t2` 仍关联各自的两条曲线。

64 字节 ID `0x003` 继续兼容以下小端 `f32` 布局，Byte 0 是循环计数：

| 字节 | 内容 |
| --- | --- |
| 1–4 / 5–8 / 9 | T2 角度 / 扭矩 / 状态 |
| 25–28 / 29–32 / 33 | T1 角度 / 扭矩 / 状态 |
| 49–52 / 53 | S 角度 / 状态 |

`decode_sent_data` 统一返回 `SentCanData { values, status }`。`status` 为 `(part_id, fault_mask)` 列表，`part_id` 为 `0=T1`、`1=T2`、`2=S`；实时帧只返回对应一项，完整 `0x003` 帧返回三项，其他 ID 的兼容数值帧返回空列表。`0x003` 的 4–8 字节旧错误帧仍兼容，其他不完整长度忽略；64 字节帧不会触发旧 `sent_error_*` 告警。

## SENT 短串行诊断帧（0x101 / 0x102）

诊断帧有效载荷为 2 字节：Byte 0 为来源，Byte 1 为该信号最近解析出的 4 位 ID=0 短串行消息的 8 位数据。

| CAN ID | Byte 0 | 信号 | 告警 ID |
| --- | --- | --- | --- |
| `0x102` | `1` | T1 | `sent_diag_t1` |
| `0x101` | `2` | T2 | `sent_diag_t2` |
| `0x101` | `3` | S | `sent_diag_s` |

Byte 1 的 bit 7 选择故障通道（0=A，1=B，A 的报告优先级更高），bits 6–4 为共同错误，bits 3–0 为通道错误。bit 7 本身不是故障位，`0x00` 和仅设置通道标志的 `0x80` 都没有错误字段。

| 字段 | 代码 | 含义 |
| --- | --- | --- |
| 共同错误 | `0` | 无共同错误 |
| 共同错误 | `1` | 激励振幅过低，`ERR_LC_AMPL` |
| 共同错误 | `2` | 激励振荡频率超范围，`ERR_LC_FREQ` |
| 共同错误 | `3` | 感应信号短路，`ERR_IN_FAIL` |
| 通道错误 | `0` | 无通道错误 |
| 通道错误 | `1` | AGC 增益过大，`ERR_GAIN_OVF` |
| 通道错误 | `2` | 转子（感应信号）幅值过低，`ERR_AROT_TOO_LOW` |
| 通道错误 | `3` | 残余偏移过高，`ERR_OFS_TOO_HIGH` |
| 通道错误 | `4` | AGC 偏移补偿码超范围，`ERR_AGC_OFS_OOR` |
| 通道错误 | `5` | 系统误差过大，`ERR_SYS_ERR` |
| 通道错误 | `6` | ADC 溢出，`ERR_ADC_CLP` |
| 通道错误 | `7` | Range 超范围，`ERR_RNG_OOR` |

任一错误字段非零时触发 Critical 告警，保留/未知代码也报警并显示原始码。同一 CAN 通道、同一来源的相同代码去重；代码变化更新同一告警及历史；错误字段清零时恢复。本来源的诊断不会清除其他来源或其他 CAN 通道的告警，实时帧 Byte 13 的故障状态也与诊断分别维护。TX、错误来源和非 2 字节载荷不作为诊断解析。`0x102` 的至少 4 字节载荷继续按普通 CAN Y 轴样本解析，两类帧不重复发布遥测。

SENT 视图新增“SENT 诊断”窗口，按 T1、T2、S 展示所有 CAN 通道的活动诊断、A/B 故障通道、原始码和两类错误详情，支持告警快照恢复。没有活动告警时显示“无活动诊断告警”，不据此声称已经收到正常诊断帧。诊断接入现有告警总线、UI feed、PostgreSQL `alarm_events`、SENT T1/T2/S 报警记录分组及回放。T1/T2 诊断标记对应的角度和扭矩两条曲线，S 诊断标记 S 曲线。

诊断表示最近一次 ID=0 短串行消息提供的错误信息，不作为实时测量样本，也不替代数值帧的信号中断监控；没有新诊断时保留告警，直到后续诊断明确恢复。

## 二进制入口

- `collector_service`：核心采集服务，负责 TCP / 串口 / CAN 接入、事件转发、告警、持久化和健康检查。
- `ui_client`：egui UI 客户端，连接采集服务的版本化二进制 feed；如需单进程运行，可在 `config.toml` 的 `[ui]` 段设置 `embed_collector = true`，或设置 `DEMO2_UI_EMBED_COLLECTOR=1`。
- `serial_frame_sender`：串口测试发送端，支持 legacy 与 SENT 格式。
- `serial_sender_ui`：串口发送 UI。
- `sender_stress_report`：内置 TCP 压测发送端，逐档提升发送频率并输出 ACK / 丢包统计。
- `sender_1min`：从导出文件回放前 30 秒 y 轴数据到 TCP ingress。
- `init_db`：创建数据库并初始化 schema。
- `check_db_status`：打印表、分区和最近遥测记录。
- `check_db_partition`：打印遥测分区状态。

## UI 客户端代码结构

`ui_client` 的二进制入口仍在 `src/bin/ui_client.rs`，当前入口只负责调用运行器；运行器会启动 UI feed 线程和 egui UI，并在 `DEMO2_UI_EMBED_COLLECTOR=1` 时额外启动内嵌 collector：

- `alarm.rs`：处理告警状态、CAN 阈值告警、SENT 跳变告警和样本落入曲线缓存。
- `config.rs`：读取 UI feed 地址和 PostgreSQL DSN。
- `events.rs`：处理 UI 队列消息、实时样本、状态更新、CAN 回放结果和报警记录查询结果。
- `feed.rs`：维护 TCP feed 连接、重连、长度前缀读取、版本化二进制帧解码、队列投递和 feed 统计。
- `fonts.rs`：配置 egui 中文字体。
- `messages.rs`：重新导出 collector 与 UI 共用的 `TelemetryMsg` / `UiFeedMsg`。
- `models.rs`：定义 UI 视图、告警、CAN 回放和报警记录相关状态结构。
- `records.rs`：查询和绘制报警记录窗口。
- `replay.rs`：加载、绘制和导出 CAN/SENT 历史回放数据。
- `runtime.rs`：组织“先启动 collector，再启动 UI”的入口流程。
- `series.rs`：维护每路传感器的滑窗曲线数据。
- `settings.rs`：集中 UI 客户端常量。
- `state.rs`：承载 `UiClientApp` 的主 UI 状态，`UiClientApp` 自身保留通道、feed 统计、连接地址和本地 DB writer 等外壳资源。
- `time.rs`：时间输入解析和显示/导出文件名格式化。
- `view.rs`：绘制顶部栏、告警面板、阈值面板、动态图表窗口和主 egui update。

## 串口联调

1. 在 `config.toml` 中配置采集端串口：

```toml
[collector]
serial_port = "COM3"
serial_auto_detect = false
serial_baud = 2000000
serial_mode = "sent"
```

也可以不设置 `serial_port`，改为自动识别：

```toml
[collector]
serial_auto_detect = true
serial_baud = 2000000
serial_mode = "sent"
```

自动识别会持续枚举系统串口，并逐个试读有效协议帧；SENT 模式下会继续根据 `pause` 字段区分 SENT1、SENT2 和 SENT3。

2. 启动采集服务和 UI：

```powershell
cargo run --bin collector_service
cargo run --bin ui_client
```

3. 启动串口发送端：

```powershell
cargo run --bin serial_frame_sender -- --port COM4 --baud 2000000 --format sent1
```

可选参数：

```text
--format legacy | sent1 | sent2 | sent3
--sensors <n>
--interval-ms <n>
--duration-secs <n>
```

## 健康检查与数据库检查

```powershell
Invoke-RestMethod http://127.0.0.1:19012/health
Invoke-RestMethod http://127.0.0.1:19012/ready
cargo run --bin check_db_status
cargo run --bin check_db_partition
```

`/health` 返回采集、UI、样本数、丢弃计数、数据库写入失败和最近数据库错误等状态；`/ready` 在 ingress 与 UI feed 均就绪时返回 200。

## 协议概要

完整接口说明见 `docs/api.md`。以下是 TCP legacy 上传协议概要。

TCP legacy 帧格式：

```text
magic:      u16 = 0xAA55
body_len:   u16
request_id: u64
kind:       u8
payload:    [u8; N]
crc16:      u16
```

常用 `kind`：

- `0x34`：遥测上报。
- `0x90`：ACK。
- `0xF0`：心跳请求。
- `0xF1`：心跳响应。

legacy 遥测 payload 示例：

```text
sid=3,value=47.381
```

## 常见问题

- `os error 10061`：目标端口没有服务在监听。先确认 `collector_service` 已启动，sender 连接 `19010`，UI 连接 `19011`。
- UI 无数据：检查 `/health` 的 `samples_rx` 是否增长，再检查 sender 是否成功连接并收到 ACK。
- 数据库无数据：先运行 `Get-Service *postgres*` 确认 Windows PostgreSQL 服务处于 `Running`；PostgreSQL 18 可在管理员 PowerShell 中运行 `Start-Service -Name "postgresql-x64-18"`，并用 `Set-Service -Name "postgresql-x64-18" -StartupType Automatic` 设置自动启动。然后确认 `pg_dsn` 密码为 `123456`；如不需要持久化，可设置 `DEMO2_DISABLE_DB=1`。
- `config.toml` 不生效：确认文件位于项目根目录，并且 `[collector]` 表名正确。

## 测试

修复后的采集端与 UI 使用 feed 协议 v3，必须一起更新和重启。实时曲线按设备、数据来源和传感器隔离，设备下拉框控制对应视图使用的设备。自动视图识别仅执行一次，后续样本不会重置用户窗口。CAN 回放和导出每次查询一个设备，留空时选择该时段第一个设备，可从已发现设备列表切换。

CAN 在 DLL 回调入口记录主机时间，以每通道首个有效硬件微秒时间戳建立映射，后续样本保留硬件时间差；时间戳为零时使用回调时间，倒退时视为时钟重置并重新校准。同帧所有信号共用时间。绝对时间仍包含首次回调的延迟，不保证跨设备时钟同步；每通道回调需要按时间顺序到达。

持久化使用采集时刻 `captured_at_ms` 写入 `ts_ms`/`created_at`，同毫秒记录以 `id` 稳定排序。旧记录的写库时间无法自动还原成采集时间。数据库连接或写入失败会重试同一批次，初始间隔由 `pg_connect_retry_ms` 设置，指数退避上限 30 秒；`pg_connect_max_retries` 保留用于旧配置兼容，不再终止后台恢复。`/health` 的 `db_connected` 表示最近一次写入尝试成功，失败后置为 false，恢复成功会清除 `last_db_error`。

当前恢复机制使用有界内存缓存（写入队列 50,000 条及当前批次），不是磁盘日志。长时间中断超过缓存容量会产生已计数的总线丢弃，进程退出也会失去未写入数据。重试为至少一次语义：提交成功但响应丢失时可能出现重复记录。UI 每秒接收活动告警快照以校正漏掉的触发/恢复。告警增量和快照在同一状态锁内进入共享专用队列，由单一任务依次转发；连接时请求的快照也遵循此顺序，避免快照抢先造成历史漏计。快照和增量携带采集进程标识 `epoch` 与递增序号 `revision`，旧增量不会覆盖新快照，较旧快照会保留之后的增量。触发和恢复均进入历史，累计告警次数只统计新触发。快照校正当前状态，不补齐队列实际溢出或断连期间丢失的历史事件。

数据库故障回归测试可显式运行；测试创建并删除自己的临时数据库，需要实例上的建库权限。覆盖跨午夜分区、并发初始化和批量写入，以及真实采集进程在数据库连接被中止后的恢复；进程级测试关闭 CAN 和串口接入，不访问硬件。断言失败或超时时也会清理测试进程和临时库：

```powershell
$env:DEMO2_TEST_PG_DSN = "host=127.0.0.1 port=25439 user=postgres dbname=postgres"
cargo test --test postgres_recovery -- --ignored
```

```powershell
cargo test --all-targets --no-fail-fast
cargo check
```

Windows 下可直接运行 Miri 检查内存安全：

```powershell
cargo +nightly miri test
```

项目的 `.cargo/config.toml` 默认设置 `MIRIFLAGS=-Zmiri-disable-isolation`，允许 Miri 读取测试使用的 Windows 系统时间。新终端无需手动设置环境变量；若终端已经设置了 `MIRIFLAGS`，Cargo 会保留该值，此时应在自定义标志中包含 `-Zmiri-disable-isolation`。PowerShell 中可用 `Remove-Item Env:MIRIFLAGS -ErrorAction SilentlyContinue` 恢复使用项目默认值。

不访问操作系统 I/O 的异步单元测试只启用 Tokio 计时器，避免初始化 Miri 尚不支持的 Windows IOCP（`CreateIoCompletionPort`）。真实 TCP 测试在 Miri 下标记为忽略，仍由普通 `cargo test` 执行；数据库、硬件和延迟探测测试继续按各自要求显式运行。`-Zmiri-disable-isolation` 允许访问宿主环境，但不会补齐 Miri 尚未支持的 Windows API。

并发告警测试在 Miri 下保留 4 个线程，每线程运行 32 个样本；普通测试仍为每线程 2,000 个样本，避免解释执行完整压力规模导致验证耗时过长。

滤波状态测试从已初始化的滤波器复制系数及状态作为参照，避免独立计算三角函数系数时的浮点舍入差异干扰精确比较，同时保留对非法输入污染和跨设备状态混用的检查。

串口自动识别成功后复用探测连接，并保留首帧及后续半帧。控制接口要求请求以换行结束且不超过 8 KiB，采集端读取请求最多等待 5 秒；UI 控制请求总超时为 2 秒，失败时保留此前已应用的阈值。回放加载或导出过程中，从报警记录打开时间分布需等待当前操作结束。
