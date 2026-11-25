# demo2 API 文档

本文档描述当前源码实际暴露的进程间接口、帧协议、消息格式和数据库表结构。默认地址来自 `CollectorConfig::default()` 和 `config.toml.example`。

## 1. 端口总览

| 接口 | 默认地址 | 协议 | 说明 |
| --- | --- | --- | --- |
| TCP ingress | `127.0.0.1:19010` | 自定义二进制帧/TCP | 设备或测试 sender 上传遥测帧。 |
| UI feed | `127.0.0.1:19011` | 长度前缀二进制帧/TCP | collector 向 UI 推送遥测、告警和状态消息。 |
| Health | `127.0.0.1:19012` | HTTP/1.1 | 健康检查和 ready 检查。 |
| Control | `127.0.0.1:19013` | JSON Lines/TCP | UI 或工具下发 collector 控制命令。 |

## 2. TCP Ingress 帧协议

帧结构：

```text
magic:      u16 = 0xAA55
body_len:   u16
request_id: u64
kind:       u8
payload:    [u8; N]
crc16:      u16
```

`body_len` 覆盖 `request_id + kind + payload`。CRC16 的计算范围也是 `request_id + kind + payload`。`SimpleFrameCodec` 会处理粘包、拆包、错位恢复、长度上限和 CRC 校验。

常用 `kind`：

| kind | 方向 | 说明 |
| --- | --- | --- |
| `0x34` | 设备 -> collector | 遥测上报。 |
| `0x90` | collector -> 设备 | ACK，payload 当前为 `demo2-ack`。 |
| `0xF0` | 任意 | 心跳请求。 |
| `0xF1` | 任意 | 心跳响应。 |

legacy 遥测 payload 是 UTF-8 文本：

```text
sid=<sensor_id>,value=<float>
```

示例：

```text
sid=3,value=47.381
```

collector 收到合法遥测后会发布 `TelemetrySample`，并回发 `kind = 0x90` 的 ACK。

## 3. UI Feed 二进制协议

UI feed 是 TCP 长连接，不是 HTTP 或 JSON Lines。客户端连接 `ui_feed_addr` 后，collector 连续发送长度前缀帧：

```text
wire_len:         u32，大端，表示后续 frame 的字节数
frame_magic:      [u8; 4] = "JJJF"
protocol_version: u16，大端，当前为 3
payload:          bincode(UiFeedMsg)，固定宽度整数编码
```

`wire_len` 自身不计入 frame 长度。`frame_magic + protocol_version + payload` 最大为 1 MiB（1,048,576 字节），因此 bincode payload 最大为 1,048,570 字节。collector 和 UI 客户端共用 `src/feed.rs` 中的 `MAX_FEED_FRAME_LEN`、`encode_feed_msg` 和 `decode_feed_msg`。

解码器会拒绝超过上限的帧、截断的协议头、错误魔数、未知版本、无效 payload 和尾随字节。协议没有保留旧 JSON Lines 的兼容路径；collector 与 UI 客户端应使用相同版本的共享类型。

payload 的逻辑消息类型为：

```rust
enum UiFeedMsg {
    Telemetry(TelemetryMsg),
    Alarm(AlarmUpdate),
    Status(String),
    AlarmSnapshot(AlarmSnapshot),
}
```

### 3.1 telemetry

v3 保留 v2 的 `captured_at_ms: i64`（采集端生成的 Unix 毫秒），写库及重试不重新生成时间；告警消息改为带版本的结构，collector 与 UI 必须同时升级。

`AlarmUpdate { epoch: Uuid, revision: u64, event: AlarmEvent }` 和 `AlarmSnapshot { epoch: Uuid, revision: u64, alarms: Vec<AlarmEvent> }` 使用同一告警状态版本。采集服务启动时生成 `epoch`，每次触发或恢复原子递增 `revision`。连接时及每秒请求快照。告警增量和快照在同一状态锁内进入各处理阶段共享的专用队列，由单一任务依次发送，避免快照越过待发送告警而造成历史漏计；普通事件转发跳过告警副本。UI 拒绝不晚于已接收快照或同一告警最新增量的旧事件，应用较旧快照时保留更晚的触发和恢复。新 `epoch` 的快照重置活动状态，旧 `epoch` 的增量被忽略。触发和恢复均进入历史，累计告警次数只统计新触发；快照不增加历史计数，也不补齐队列实际溢出或断连期间丢失的历史事件。

CAN 以每通道首个有效硬件微秒时间戳和回调入口主机时间建立映射，后续采样沿用硬件时间差，同帧信号共用时间。零时间戳回退到回调时间，倒退按时钟重置重新校准。这依赖每通道回调有序；绝对时间包含初次回调延迟，不保证跨设备时钟同步。

```text
TelemetryMsg {
  captured_at_ms: 1700000000123,
  device_id: "tcp://127.0.0.1:54321",
  sensor_id: 0,
  axis: "",
  alarm_bit: false,
  t_sec: 1.23,
  value: 47.381,
  request_id: 100,
  source_kind: TcpFrame,
}
```

字段说明：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `device_id` | string | 设备标识，例如 `tcp://...`、`serial://COM3` 或 CAN 设备 ID。 |
| `sensor_id` | integer | 传感器编号。 |
| `axis` | string | collector 根据 `source_kind` 和 `sensor_id` 推导出的轴名。 |
| `alarm_bit` | boolean | 上游协议携带的告警位。 |
| `t_sec` | number | 样本相对时间，单位秒。 |
| `value` | number | 样本值。 |
| `request_id` | integer | 原始请求 ID 或入口生成的序号。 |
| `source_kind` | string | 遥测来源。 |

`source_kind` 当前包括：

```text
Unknown
SerialDemo
SerialSent1
SerialSent2
SerialSent3
CanAxis
CanSent
TcpFrame
FrameStream
```

`axis` 推导规则：

| 来源 | sensor_id | axis |
| --- | --- | --- |
| `SerialDemo` | `0/1/2` | `x/y/z` |
| `CanAxis` | `0/1/2` | `x/y/z` |
| `CanSent` | `0/1/2/3/4` | `t1_angle/t1_torque/t2_angle/t2_torque/s_angle` |
| 其他 | 任意 | 空字符串 |

### 3.2 alarm

```text
AlarmEvent {
  device_id: "can://TC1016",
  alarm_id: "sent_torque_jump_t1",
  level: Critical,
  message: "T1 torque jump=0.350, warn=0.200, red=0.300, purple=0.400",
  raised_at: ...,
  cleared: false,
}
```

`level` 来自 `AlarmLevel`，当前代码使用 `Info`、`Warning`、`Critical`、`Purple`。`raised_at` 是 Rust `SystemTime` 通过 bincode 编码的时间字段；`cleared = true` 表示告警恢复事件。

### 3.3 status

```text
Status("collector serial legacy session started")
```

`status` 用于运行状态提示和系统事件转发。

## 4. Control JSON Lines

control 接口是 TCP JSON 行协议。客户端连接 `control_addr`，发送一行 JSON 命令后读取一行 JSON 响应，连接可关闭。

### 4.1 设置 SENT 跳变阈值

请求：

```json
{
  "type": "set_sent_jump_thresholds",
  "torque_warn": 0.2,
  "torque_red": 0.3,
  "torque_purple": 0.4,
  "angle_t1_red": 0.2,
  "angle_t2_red": 0.2,
  "angle_s_red": 1.0
}
```

成功响应：

```json
{"ok":true}
```

失败响应：

```json
{"ok":false,"error":"SENT jump thresholds must be finite numbers"}
```

阈值会被规范化：扭矩阈值取绝对值并保证 `warn <= red <= purple`，T1、T2 和 S 的角度阈值分别取绝对值。旧客户端仍可发送 `angle_t_red`，collector 会将它同时用于 T1 和 T2。更新成功后 collector 会发布一条 `status` 消息到 UI feed。

### 4.2 设置 CAN 三轴阈值

```json
{"type":"set_can_alarm_thresholds","high":[100,200,null],"low":[-100,-200,null]}
```

数组按 X、Y、Z 排列，`null` 禁用对应边界。阈值必须有限，且同一轴的下限必须小于上限。采集服务仅对 `CanAxis` 数据评估阈值，并按设备和轴分别产生 `can_x_h`、`can_x_l` 等告警与恢复事件；事件进入 UI feed 和数据库。UI 收到成功响应后才更新已应用阈值。

### 4.3 设置 SENT 帧间隔阈值

```json
{"type":"set_sent_frame_gap_thresholds","t1_us":1500,"t2_us":3000,"s_us":1500}
```

三个阈值均为正整数，单位微秒。对应告警 ID 为 `sent_frame_gap_t1`、`sent_frame_gap_t2` 和 `sent_frame_gap_s`，可通过报警记录分组查询并显示在 SENT 回放中。

控制接口的阈值保存在采集服务内存中，重启服务后需要重新应用。各命令统一返回 `{"ok":true}` 或带 `error` 字段的失败响应。

### 4.4 发送 CAN 控制命令

```json
{"type":"can_command","command":"self_test"}
```

`command` 支持 `self_test`、`start` 和 `stop`。独立 UI 和内嵌模式均通过此接口请求采集器发送。采集器使用实际连接的通道，多通道配置按列表顺序选用第一个。`{"ok":true}` 表示命令已入队，硬件发送失败会通过 UI feed 报告。CAN 尚未连接或队列已满时，接口返回失败响应。

## 5. Health HTTP API

### 5.1 `GET /health`

返回 HTTP 200 和 collector 运行状态：

```json
{
  "ingress_ready": true,
  "ui_ready": true,
  "ingress_connections": 1,
  "ui_clients": 1,
  "samples_rx": 12345,
  "ui_drop": 0,
  "db_drop": 0,
  "db_write_fail": 0,
  "last_db_error": null
}
```

### 5.2 `GET /ready`

当 TCP ingress 和 UI feed 都已就绪时返回：

```json
{"ready":true}
```

否则返回 HTTP 503：

```json
{"ready":false}
```

## 6. 串口协议

collector 的 `serial_mode` 支持：

```text
legacy
demo
sent
sent1
sent2
sent3
```

`sent1`、`sent2`、`sent3` 在 collector 配置解析时按 SENT 模式处理，具体语义由 SENT 帧 `pause` 字段区分。

SENT 帧固定 10 字节：

```text
sync marker: 0xF0
status:      4-bit
channel_1:   12-bit
channel_2:   12-bit
crc:         4-bit
pause:       4-bit
```

`pause` 映射：

| pause | 来源 | 发布 sensor |
| --- | --- | --- |
| `0x1` | SENT1 | `0/1` |
| `0x6` | SENT2 | `2/3` |
| `0xB` | SENT3 | `4` |

## 7. CAN 数据映射

普通 CAN 三轴样本：

| CAN ID | sensor_id | axis |
| --- | --- | --- |
| `0x100` | `0` | `x` |
| `0x102` | `1` | `y` |
| `0x104` | `2` | `z` |

SENT over CAN 按 ID 互斥选择格式。实时 ID `0x002`（core1）与 `0x001`（core2）至少需要 16 字节，允许尾部填充。多字节数值均为小端 SENT 原始值，接收端沿用现有公式换算为角度和扭矩。

| 字节 | `0x002` | `0x001` |
| --- | --- | --- |
| 0 | `1`：T1 触发 | `1`：S 触发；`2`：T2 触发 |
| 1 | 本 core 的循环序号，0–255 | S / T2 共用循环序号 |
| 2 | bit 0：有效 T1 数据 | bit 0：有效 S 数据；bit 1：有效 T2 数据 |
| 3 | bit 0：实时发送队列曾溢出 | 同左 |
| 4–5 | 保留 | S 角度原始值 |
| 6–7 | P1 角度原始值 | P2 角度原始值 |
| 8–9 | T1 扭矩原始值 | T2 扭矩原始值 |
| 10–11 | 触发通道的 SENT 接收计数，低 16 位 | 同左 |
| 12 | 触发帧的原始 SENT 状态半字节 | 同左 |
| 13 | bit 0：P1 故障；bit 1：T1 扭矩故障 | S 触发时 bit 0：S 故障；T2 触发时 bit 0：P2 故障、bit 1：T2 扭矩故障 |
| 14–15 | 保留 | 保留 |

只解析 Byte 0 指定的触发通道，且要求 Byte 2 对应有效位为 1；否则忽略整帧。T1 发布 sensor_id `0/1`，T2 发布 `2/3`，S 发布 `4`。其他缓存通道不重复发布。Byte 1、3、10–12 和保留字段不作为遥测样本或故障位解析。TX 回显、未知触发来源及短于 16 字节的实时帧忽略。

Byte 13 是 MCU 拆分计算的故障位结果，Byte 12 是原始 SENT 状态半字节，两者不可混用。接收端仅看故障位，不再匹配异常数值基准：角度及 S 使用 `status & 0x01 != 0`，扭矩使用 `status & 0x02 != 0`。五项独立触发 Critical 告警，ID 分别为 `sent_status_angle_t1`、`sent_status_torque_t1`、`sent_status_angle_t2`、`sent_status_torque_t2`、`sent_status_s`。对应位清零则恢复，持续异常去重；未出现在本帧中的通道状态保持原样，各 CAN 通道独立维护。

兼容 ID `0x003` 的 64 字节小端 `f32` 布局：Byte 0 是循环计数，不作为触发来源。

| sensor_id | 信号 | 数值 offset | 状态 offset |
| --- | --- | --- | --- |
| `0` | T1 angle | `25` | `33` |
| `1` | T1 torque | `29` | `33` |
| `2` | T2 angle | `1` | `9` |
| `3` | T2 torque | `5` | `9` |
| `4` | S angle | `49` | `53` |

`0x003` 状态沿用上述位掩码及独立报警规则，其他保留字节不参与解析。非 TX、非 ID 1/2/3 且至少 53 字节的兼容帧沿用该数值布局，但不返回状态。ID `0x003` 且长度为 4–8 字节时仍兼容旧 SENT error 帧；64 字节帧只进入数据/状态解析，其他长度忽略。

数值和状态统一由 `decode_sent_data` 返回 `SentCanData { values, status }`；`status: Vec<(usize, u8)>` 的元素为 `(part_id, fault_mask)`，`part_id` 为 `0=T1`、`1=T2`、`2=S`。实时帧只返回触发来源的一项，完整 `0x003` 帧返回三项，其他兼容数值帧返回空列表。采集端仅评估本帧返回的状态项，不额外扫描状态偏移。

`sent_filter_enabled` 只对数值生效，按设备、通道、信号维护独立窗口；故障位不滤波。状态告警沿用现有增量、快照和持久化协议，SENT UI 的五个指示灯显示对应故障，报警记录和回放定位到对应信号。历史 `sent_status_t1`、`sent_status_t2` 仍兼容。

### SENT 短串行诊断帧（0x101 / 0x102）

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

## 8. 数据库表

collector 使用 PostgreSQL，schema 定义在 `src/db/mod.rs`。

### 8.1 telemetry_samples

```text
id BIGINT GENERATED ALWAYS AS IDENTITY
ts_ms BIGINT NOT NULL
created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
device_id TEXT NOT NULL
sensor_id INTEGER NOT NULL
axis TEXT NOT NULL DEFAULT ''
alarm_bit BOOLEAN NOT NULL DEFAULT FALSE
t_sec DOUBLE PRECISION NOT NULL
value DOUBLE PRECISION NOT NULL
request_id BIGINT NOT NULL
PRIMARY KEY (created_at, id)
```

该表按 `created_at` 日期范围分区。写入前会调用 `ensure_telemetry_partition_for_day(target_day DATE)` 确保当天分区存在。

### 8.2 alarm_events

```text
id BIGSERIAL PRIMARY KEY
ts_ms BIGINT NOT NULL
created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
device_id TEXT NOT NULL
alarm_id TEXT NOT NULL
level TEXT NOT NULL
message TEXT NOT NULL
cleared BOOLEAN NOT NULL
```

### 8.3 system_events

```text
id BIGSERIAL PRIMARY KEY
ts_ms BIGINT NOT NULL
created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
level TEXT NOT NULL
message TEXT NOT NULL
```
