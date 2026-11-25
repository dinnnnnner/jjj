use super::can_clock::{CanClock, FrameTime};
use crate::bus::{AppEvent, DeviceEvent, EventBus, TelemetrySourceKind};
use crate::domain::{AlarmEvent, AlarmLevel};
use crate::ingress::serial::publish_status;
use crate::protocol::can_data::{
    SentCanDiagnostic, SentCanError, decode_axis_sample, decode_self_test_response,
    decode_sent_data, decode_sent_diagnostic, decode_sent_error,
};
use crate::signal::SentMovingAverage;
use crate::transport::can::{
    CanChannelConfig, CanFrame, CanTransport, CanTransportConfig, CanTransportError, CanTxFrame,
    HW_SUBTYPE_TC1012, HW_SUBTYPE_TC1016,
};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc::{self, error::TryRecvError};

struct CanTxQueue {
    command_channel: u8,
    sender: mpsc::Sender<CanTxFrame>,
}

static CAN_TX_SENDER: Mutex<Option<CanTxQueue>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanCommand {
    Start,
    Stop,
    SelfTest,
}

impl CanCommand {
    fn frame(self, channel: u8) -> CanTxFrame {
        match self {
            Self::Start => CanTxFrame::new(channel, 0x048, 5, [0xAA, 0x55, 0x06, 0x55, 0xAA]),
            Self::Stop => CanTxFrame::new(channel, 0x048, 5, [0xAA, 0x55, 0x07, 0x55, 0xAA]),
            Self::SelfTest => CanTxFrame::new(
                channel,
                0x123,
                8,
                [0xA5, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
            ),
        }
    }
}

pub fn enqueue_can_command(command: CanCommand) -> Result<(), String> {
    enqueue_frame(|channel| command.frame(channel))
}

pub fn enqueue_can_tx(frame: CanTxFrame) -> Result<(), String> {
    enqueue_frame(|_| frame)
}

fn enqueue_frame(build: impl FnOnce(u8) -> CanTxFrame) -> Result<(), String> {
    let guard = CAN_TX_SENDER
        .lock()
        .map_err(|_| "CAN TX queue lock poisoned".to_string())?;
    let Some(queue) = guard.as_ref() else {
        return Err("collector CAN channel not ready".to_string());
    };
    queue
        .sender
        .try_send(build(queue.command_channel))
        .map_err(|err| format!("collector CAN TX enqueue failed: {err}"))
}

fn set_can_tx_sender(queue: Option<CanTxQueue>) -> Result<(), String> {
    let mut guard = CAN_TX_SENDER
        .lock()
        .map_err(|_| "CAN TX queue lock poisoned".to_string())?;
    *guard = queue;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct SentFilterConfig {
    pub enabled: bool,
    pub window_size: usize,
}

#[derive(Clone, Debug)]
pub struct CanSignalWatchdogTarget {
    pub channel: u8,
    pub identifier: Option<u32>,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct CanSignalWatchdogConfig {
    pub enabled: bool,
    pub timeout: Duration,
    pub targets: Vec<CanSignalWatchdogTarget>,
}

impl Default for CanSignalWatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout: Duration::from_secs(2),
            targets: Vec::new(),
        }
    }
}

impl Default for SentFilterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            window_size: 10,
        }
    }
}

enum CanIngressEvent {
    Status(String),
    Log {
        device_id: String,
        level: &'static str,
        msg: String,
    },
    Telemetry {
        device_id: String,
        sensor_id: usize,
        value: f64,
        frame_count: u64,
        time: FrameTime,
        source_kind: TelemetrySourceKind,
    },
    AlarmRaised(AlarmEvent),
    AlarmCleared(AlarmEvent),
}

struct CanIngressCore {
    sent_filter_config: SentFilterConfig,
    channel_states: HashMap<u8, CanChannelRuntime>,
    signal_watchdogs: HashMap<SignalWatchdogKey, SignalWatchdogRuntime>,
    signal_timeout: Duration,
}

impl CanIngressCore {
    fn new(
        sent_filter_config: SentFilterConfig,
        watchdog_config: &CanSignalWatchdogConfig,
        channels: &[CanChannelConfig],
        started_at: Instant,
    ) -> Self {
        let targets = normalized_watchdog_targets(watchdog_config, channels);
        Self {
            sent_filter_config,
            channel_states: HashMap::new(),
            signal_watchdogs: targets
                .into_iter()
                .map(|target| {
                    (
                        SignalWatchdogKey {
                            channel: target.channel,
                            identifier: target.identifier,
                        },
                        SignalWatchdogRuntime {
                            label: target.label,
                            last_seen: started_at,
                            alarm_active: false,
                        },
                    )
                })
                .collect(),
            signal_timeout: watchdog_config.timeout.max(Duration::from_millis(1)),
        }
    }

    fn handle_frame(
        &mut self,
        config: &CanTransportConfig,
        frame: CanFrame,
    ) -> Vec<CanIngressEvent> {
        let device_id = can_device_id(config, frame.channel);
        let state = self
            .channel_states
            .entry(frame.channel)
            .or_insert_with(|| CanChannelRuntime {
                frame_count: 0,
                sent_filter: SentMovingAverage::new(self.sent_filter_config.window_size),
                sent_status_active: [false; 5],
                sent_diagnostic_codes: [None; 3],
                active_sent_errors: HashMap::new(),
                clock: CanClock::default(),
            });
        let time = state.clock.capture(frame.timestamp_us, frame.received_at);
        let now = time.captured_at;
        state.frame_count = state.frame_count.saturating_add(1);
        let frame_count = state.frame_count;
        let mut events = Vec::new();

        let is_tx = frame.is_tx();
        let identifier = frame.identifier;
        let data = frame.data_bytes();

        if let Some(diagnostic) = decode_sent_diagnostic(is_tx, identifier, data) {
            reconcile_sent_diagnostic_events(
                &device_id,
                identifier,
                diagnostic,
                &mut state.sent_diagnostic_codes,
                now,
                &mut events,
            );
        }

        if let Some((x_ok, y_ok, z_ok)) = decode_self_test_response(is_tx, identifier, data) {
            events.push(CanIngressEvent::Status(format!(
                "CAN 自检结果: X={} Y={} Z={}",
                if x_ok { "通过" } else { "失败" },
                if y_ok { "通过" } else { "失败" },
                if z_ok { "通过" } else { "失败" },
            )));
        }

        if let Some(error) = decode_sent_error(is_tx, identifier, data) {
            reconcile_sent_error_events(
                &device_id,
                error,
                &mut state.active_sent_errors,
                now,
                &mut events,
            );
        }

        // Status belongs to the decoded frame, never to a second payload scan.
        if let Some(decoded) = decode_sent_data(is_tx, identifier, data) {
            reconcile_sent_status_events(
                &device_id,
                &decoded.status,
                identifier,
                &mut state.sent_status_active,
                now,
                &mut events,
            );
            let values = decoded.values.into_iter().map(|(sensor_id, value)| {
                let value = if self.sent_filter_config.enabled {
                    state.sent_filter.apply_sample(sensor_id, value)
                } else {
                    value
                };
                (sensor_id, value)
            });
            push_can_sent_value_events(&mut events, &device_id, frame_count, time, values);
        }
        if !is_tx && let Some((sensor_id, value)) = decode_axis_sample(identifier, data) {
            events.push(CanIngressEvent::Telemetry {
                device_id: device_id.clone(),
                sensor_id,
                value,
                frame_count,
                time,
                source_kind: TelemetrySourceKind::CanAxis,
            });
        }
        if frame_count <= 5 || frame_count.is_multiple_of(100) {
            let msg = format!(
                "{} frame={} {}",
                device_id,
                frame_count,
                format_can_frame(&frame)
            );
            events.push(CanIngressEvent::Status(msg.clone()));
            events.push(CanIngressEvent::Log {
                device_id,
                level: "info",
                msg,
            });
        }

        events
    }

    fn observe_signal_frame(
        &mut self,
        device_id: &str,
        channel: u8,
        identifier: u32,
        is_tx: bool,
        decoded_signal: bool,
        observed_at: Instant,
        now: SystemTime,
    ) -> Vec<CanIngressEvent> {
        let mut events = Vec::new();
        if is_tx {
            return events;
        }
        for (key, watchdog) in &mut self.signal_watchdogs {
            if key.channel != channel {
                continue;
            }
            match key.identifier {
                Some(expected) if expected != identifier => continue,
                None if !decoded_signal => continue,
                _ => {}
            }

            watchdog.last_seen = observed_at;
            if watchdog.alarm_active {
                watchdog.alarm_active = false;
                events.push(CanIngressEvent::AlarmCleared(signal_timeout_alarm_event(
                    device_id,
                    key,
                    watchdog,
                    self.signal_timeout,
                    now,
                    true,
                )));
            }
        }
        events
    }

    fn poll_signal_timeouts(
        &mut self,
        config: &CanTransportConfig,
        now: Instant,
        wall_time: SystemTime,
    ) -> Vec<CanIngressEvent> {
        let mut events = Vec::new();
        for (key, watchdog) in &mut self.signal_watchdogs {
            if !watchdog.alarm_active
                && now.saturating_duration_since(watchdog.last_seen) >= self.signal_timeout
            {
                watchdog.alarm_active = true;
                events.push(CanIngressEvent::AlarmRaised(signal_timeout_alarm_event(
                    &can_device_id(config, key.channel),
                    key,
                    watchdog,
                    self.signal_timeout,
                    wall_time,
                    false,
                )));
            }
        }
        events
    }
}

pub async fn run_can_ingress(
    config: CanTransportConfig,
    sent_filter_config: SentFilterConfig,
    watchdog_config: CanSignalWatchdogConfig,
    bus: EventBus,
) {
    let Some((mut transport, active_config)) = connect_can_transport(config, &bus).await else {
        return;
    };
    let (sender, mut tx_receiver) = mpsc::channel(64);
    let _ = set_can_tx_sender(Some(CanTxQueue {
        command_channel: active_config.channels[0].index,
        sender,
    }));

    publish_status(
        &bus,
        format!(
            "collector can listening: hw={} channels={}",
            active_config.hardware_name,
            format_can_channels(&active_config.channels)
        ),
    );

    let start = Instant::now();
    let mut core = CanIngressCore::new(
        sent_filter_config,
        &watchdog_config,
        &active_config.channels,
        start,
    );
    loop {
        drain_tx_queue(&mut transport, &bus, &active_config, &mut tx_receiver).await;
        match transport.recv().await {
            Ok(Some(frame)) => {
                let observed_at = Instant::now();
                let wall_time = SystemTime::now();
                let channel = frame.channel;
                let identifier = frame.identifier;
                let is_tx = frame.is_tx();
                let events = core.handle_frame(&active_config, frame);
                let decoded_signal = events
                    .iter()
                    .any(|event| matches!(event, CanIngressEvent::Telemetry { .. }));
                for event in events {
                    publish_can_ingress_event(&bus, event);
                }
                let device_id = can_device_id(&active_config, channel);
                for event in core.observe_signal_frame(
                    &device_id,
                    channel,
                    identifier,
                    is_tx,
                    decoded_signal,
                    observed_at,
                    wall_time,
                ) {
                    publish_can_ingress_event(&bus, event);
                }
            }
            Ok(None) => {}
            Err(CanTransportError::CallbackDisconnected) => {
                publish_status(
                    &bus,
                    format!(
                        "collector can callback disconnected {}",
                        format_can_target(&active_config)
                    ),
                );
                break;
            }
            Err(err) => {
                publish_status(
                    &bus,
                    format!(
                        "collector can read error {}: {err}",
                        format_can_target(&active_config)
                    ),
                );
                break;
            }
        }
        for event in core.poll_signal_timeouts(&active_config, Instant::now(), SystemTime::now()) {
            publish_can_ingress_event(&bus, event);
        }
    }

    let _ = set_can_tx_sender(None);
    let _ = transport.close().await;
}

async fn connect_can_transport(
    config: CanTransportConfig,
    bus: &EventBus,
) -> Option<(CanTransport, CanTransportConfig)> {
    let candidates = candidate_can_configs(&config);
    let scanning = candidates.len() > 1;
    let mut failures = Vec::new();

    if scanning {
        publish_status(
            bus,
            format!(
                "collector can auto-detect enabled, probing {} candidate(s)",
                candidates.len()
            ),
        );
    }

    for candidate in candidates {
        let candidate_desc = format_can_target(&candidate);
        let mut transport = CanTransport::new(candidate.clone());
        match transport.connect().await {
            Ok(()) => {
                if candidate.hardware_name != config.hardware_name
                    || candidate.hardware_subtype != config.hardware_subtype
                    || candidate.channels != config.channels
                {
                    publish_status(bus, format!("collector can auto-detected {candidate_desc}"));
                }
                return Some((transport, candidate));
            }
            Err(err) => {
                if scanning {
                    publish_status(
                        bus,
                        format!("collector can probe failed {candidate_desc}: {err}"),
                    );
                }
                failures.push(format!("{candidate_desc}: {err}"));
            }
        }
    }

    let requested = format_can_target(&config);
    let detail = failures.join(" | ");
    publish_status(
        bus,
        format!("collector can open failed {requested}; tried: {detail}"),
    );
    None
}

fn candidate_can_configs(config: &CanTransportConfig) -> Vec<CanTransportConfig> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();

    let requested_name = config.hardware_name.trim();
    let is_auto_name = requested_name.is_empty() || requested_name.eq_ignore_ascii_case("auto");

    let hardware_candidates = if is_auto_name {
        vec![
            ("TC1016".to_string(), HW_SUBTYPE_TC1016),
            ("TC1012".to_string(), HW_SUBTYPE_TC1012),
        ]
    } else {
        vec![(requested_name.to_string(), config.hardware_subtype)]
    };

    let configured_channels = normalized_can_channels(config);
    let channel_candidates = if configured_channels.len() == 1 {
        let first = configured_channels[0].clone();
        let mut channels = Vec::new();
        channels.push(vec![first.clone()]);
        for channel in 0..4 {
            let channel = channel as u8;
            if channel != first.index {
                let mut candidate_channel = first.clone();
                candidate_channel.index = channel;
                channels.push(vec![candidate_channel]);
            }
        }
        channels
    } else {
        vec![configured_channels]
    };

    for (hardware_name, hardware_subtype) in hardware_candidates {
        let mut hardware_channel_candidates = channel_candidates.clone();
        if hardware_subtype == HW_SUBTYPE_TC1012 {
            let configured = &channel_candidates[0];
            for count in (1..configured.len()).rev() {
                hardware_channel_candidates.push(configured[..count].to_vec());
            }
        }
        for channels in &hardware_channel_candidates {
            let mut candidate = config.clone();
            candidate.hardware_name = hardware_name.clone();
            candidate.hardware_subtype = hardware_subtype;
            candidate.channels = channels.clone();
            let key = (
                candidate.hardware_name.clone(),
                candidate.hardware_subtype,
                format_can_channels(&candidate.channels),
            );
            if seen.insert(key) {
                result.push(candidate);
            }
        }
    }

    result
}

fn format_can_target(config: &CanTransportConfig) -> String {
    format!(
        "hw={} subtype={} channels={}",
        config.hardware_name,
        config.hardware_subtype,
        format_can_channels(&config.channels)
    )
}

fn format_can_channels(channels: &[CanChannelConfig]) -> String {
    channels
        .iter()
        .map(|ch| {
            format!(
                "ch{}:{}kbps/{}kbps",
                ch.index, ch.arbitration_baud_kbps, ch.data_baud_kbps
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn normalized_can_channels(config: &CanTransportConfig) -> Vec<CanChannelConfig> {
    if config.channels.is_empty() {
        CanTransportConfig::default().channels
    } else {
        config.channels.clone()
    }
}

fn can_device_id(config: &CanTransportConfig, channel: u8) -> String {
    format!("can://{}:ch{}", config.hardware_name, channel)
}

async fn drain_tx_queue(
    transport: &mut CanTransport,
    bus: &EventBus,
    config: &CanTransportConfig,
    rx: &mut mpsc::Receiver<CanTxFrame>,
) {
    loop {
        let frame = match rx.try_recv() {
            Ok(frame) => frame,
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        };
        let device_id = can_device_id(config, frame.channel);
        if let Err(err) = transport.transmit(frame).await {
            publish_status(bus, format!("collector can tx failed {device_id}: {err}"));
        }
    }
}

fn publish_can_ingress_event(bus: &EventBus, event: CanIngressEvent) {
    match event {
        CanIngressEvent::Status(msg) => publish_status(bus, msg),
        CanIngressEvent::Log {
            device_id,
            level,
            msg,
        } => {
            bus.publish(AppEvent::Device(DeviceEvent::Log {
                device_id,
                level,
                msg,
            }));
        }
        CanIngressEvent::Telemetry {
            device_id,
            sensor_id,
            value,
            frame_count,
            time,
            source_kind,
        } => {
            bus.publish(AppEvent::Device(DeviceEvent::TelemetrySample {
                captured_at_ms: time
                    .captured_at
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as i64)
                    .unwrap_or(0),
                device_id,
                sensor_id,
                t_sec: time.t_sec,
                value,
                req_id: frame_count,
                alarm_bit: false,
                source_kind,
            }));
        }
        CanIngressEvent::AlarmRaised(alarm) => {
            bus.publish(AppEvent::Device(DeviceEvent::AlarmRaised(alarm)));
        }
        CanIngressEvent::AlarmCleared(alarm) => {
            bus.publish(AppEvent::Device(DeviceEvent::AlarmCleared(alarm)));
        }
    }
}

fn push_can_sent_value_events(
    events: &mut Vec<CanIngressEvent>,
    device_id: &str,
    frame_count: u64,
    time: FrameTime,
    values: impl IntoIterator<Item = (usize, f64)>,
) {
    for (sensor_id, value) in values {
        events.push(CanIngressEvent::Telemetry {
            device_id: device_id.to_string(),
            sensor_id,
            value,
            frame_count,
            time,
            source_kind: TelemetrySourceKind::CanSent,
        });
    }
}

struct CanChannelRuntime {
    frame_count: u64,
    sent_filter: SentMovingAverage,
    sent_status_active: [bool; 5],
    sent_diagnostic_codes: [Option<u8>; 3],
    active_sent_errors: HashMap<u8, SentCanError>,
    clock: CanClock,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct SignalWatchdogKey {
    channel: u8,
    identifier: Option<u32>,
}

struct SignalWatchdogRuntime {
    label: String,
    last_seen: Instant,
    alarm_active: bool,
}

fn normalized_watchdog_targets(
    config: &CanSignalWatchdogConfig,
    channels: &[CanChannelConfig],
) -> Vec<CanSignalWatchdogTarget> {
    if !config.enabled {
        return Vec::new();
    }
    let active_channels = channels
        .iter()
        .map(|channel| channel.index)
        .collect::<HashSet<_>>();
    if config.targets.is_empty() {
        return channels
            .iter()
            .map(|channel| CanSignalWatchdogTarget {
                channel: channel.index,
                identifier: None,
                label: format!("Channel {} signal", channel.index),
            })
            .collect();
    }

    config
        .targets
        .iter()
        .filter(|target| active_channels.contains(&target.channel))
        .cloned()
        .collect()
}

fn signal_timeout_alarm_event(
    device_id: &str,
    key: &SignalWatchdogKey,
    watchdog: &SignalWatchdogRuntime,
    timeout: Duration,
    now: SystemTime,
    cleared: bool,
) -> AlarmEvent {
    let id_suffix = key
        .identifier
        .map(|identifier| format!("id{identifier:03X}"))
        .unwrap_or_else(|| "any".to_string());
    let target = key
        .identifier
        .map(|identifier| format!("CAN ID 0x{identifier:X}"))
        .unwrap_or_else(|| "any decoded signal frame".to_string());
    let state = if cleared { "restored" } else { "interrupted" };
    AlarmEvent {
        device_id: device_id.to_string(),
        alarm_id: format!("can_signal_timeout_ch{}_{id_suffix}", key.channel),
        level: AlarmLevel::Critical,
        message: format!(
            "channel={}, signal={}, target={}, timeout_ms={}, state={state}",
            key.channel,
            watchdog.label,
            target,
            timeout.as_millis()
        ),
        raised_at: now,
        cleared,
    }
}

fn reconcile_sent_diagnostic_events(
    device_id: &str,
    identifier: u32,
    diagnostic: SentCanDiagnostic,
    previous: &mut [Option<u8>; 3],
    now: SystemTime,
    events: &mut Vec<CanIngressEvent>,
) {
    let slot = &mut previous[diagnostic.source.index()];
    if *slot == Some(diagnostic.code) {
        return;
    }
    let was_active = slot.is_some_and(|code| code & 0x7F != 0);
    *slot = Some(diagnostic.code);
    let active = diagnostic.has_fault();
    if !active && !was_active {
        return;
    }
    let cleared = !active;
    let alarm = AlarmEvent {
        device_id: device_id.to_string(),
        alarm_id: diagnostic.source.alarm_id().to_string(),
        level: AlarmLevel::Critical,
        message: format!(
            "CAN 0x{identifier:03X} SENT {} 诊断{}: raw=0x{:02X}, channel={}, common=0x{:X} {}, channel_error=0x{:X} {}",
            diagnostic.source.label(),
            if cleared { "恢复正常" } else { "异常" },
            diagnostic.code,
            diagnostic.channel(),
            diagnostic.common_code(),
            diagnostic.common_error(),
            diagnostic.channel_code(),
            diagnostic.channel_error(),
        ),
        raised_at: now,
        cleared,
    };
    if cleared {
        events.push(CanIngressEvent::AlarmCleared(alarm));
    } else {
        events.push(CanIngressEvent::AlarmRaised(alarm));
    }
}

fn reconcile_sent_status_events(
    device_id: &str,
    status: &[(usize, u8)],
    identifier: u32,
    previous: &mut [bool; 5],
    now: SystemTime,
    events: &mut Vec<CanIngressEvent>,
) {
    for (index, (alarm_id, label, status_index, offset, mask)) in [
        ("sent_status_angle_t1", "T1 角度", 0, 33, 0x01),
        ("sent_status_torque_t1", "T1 扭矩", 0, 33, 0x02),
        ("sent_status_angle_t2", "T2 角度", 1, 9, 0x01),
        ("sent_status_torque_t2", "T2 扭矩", 1, 9, 0x02),
        ("sent_status_s", "S 角度", 2, 53, 0x01),
    ]
    .into_iter()
    .enumerate()
    {
        // An omitted part has no update; it must not clear another frame's alarm.
        let Some(&(_, value)) = status.iter().find(|&&(part_id, _)| part_id == status_index) else {
            continue;
        };
        // The sender has already evaluated the fault condition.
        // Raise or clear alarms based only on status bits.
        let active = value & mask != 0;
        if previous[index] == active {
            continue;
        }
        previous[index] = active;
        let cleared = !active;
        let offset = if matches!(identifier, 1 | 2) {
            13
        } else {
            offset
        };
        let alarm = AlarmEvent {
            device_id: device_id.to_string(),
            alarm_id: alarm_id.to_string(),
            level: AlarmLevel::Critical,
            message: format!(
                "CAN 0x{identifier:03X} {label} 状态{}: byte={offset}, status=0x{value:02X}, mask=0x{mask:02X}",
                if cleared { "恢复正常" } else { "异常" },
            ),
            raised_at: now,
            cleared,
        };
        if cleared {
            events.push(CanIngressEvent::AlarmCleared(alarm));
        } else {
            events.push(CanIngressEvent::AlarmRaised(alarm));
        }
    }
}

fn reconcile_sent_error_events(
    device_id: &str,
    error: SentCanError,
    active_errors: &mut HashMap<u8, SentCanError>,
    now: SystemTime,
    events: &mut Vec<CanIngressEvent>,
) {
    if error.error_type == 0 {
        for (_, previous) in active_errors.drain() {
            push_sent_error_events(device_id, previous, true, now, events);
        }
        return;
    }

    if active_errors.insert(error.error_type, error) != Some(error) {
        push_sent_error_events(device_id, error, false, now, events);
    }
}

fn push_sent_error_events(
    device_id: &str,
    error: SentCanError,
    cleared: bool,
    now: SystemTime,
    events: &mut Vec<CanIngressEvent>,
) {
    let error_type = error.error_type;
    let detail = format!(
        "SENT error type={} t1={} t2={} s={} {}",
        error_type,
        error.t1_error as u8,
        error.t2_error as u8,
        error.s_error as u8,
        if cleared { "cleared" } else { "active" }
    );
    let alarm = AlarmEvent {
        device_id: device_id.to_string(),
        alarm_id: format!("sent_error_{error_type}"),
        level: AlarmLevel::Warning,
        message: detail.clone(),
        raised_at: now,
        cleared,
    };
    if cleared {
        events.push(CanIngressEvent::AlarmCleared(alarm));
    } else {
        events.push(CanIngressEvent::AlarmRaised(alarm));
    }
    events.push(CanIngressEvent::Status(detail));
}

fn format_can_frame(frame: &CanFrame) -> String {
    let direction = if frame.is_tx() { "TX" } else { "RX" };
    let payload = frame
        .data_bytes()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{direction} ch={} id=0x{:03X} dlc={} ts={}us data={payload}",
        frame.channel, frame.identifier, frame.dlc, frame.timestamp_us
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collector_commands_queue_the_expected_frames_on_the_active_channel() {
        let (sender, mut rx) = mpsc::channel(3);
        set_can_tx_sender(Some(CanTxQueue {
            command_channel: 2,
            sender,
        }))
        .unwrap();
        for (command, id, payload) in [
            (
                CanCommand::Start,
                0x048,
                &[0xAA, 0x55, 0x06, 0x55, 0xAA][..],
            ),
            (CanCommand::Stop, 0x048, &[0xAA, 0x55, 0x07, 0x55, 0xAA]),
            (
                CanCommand::SelfTest,
                0x123,
                &[0xA5, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
            ),
        ] {
            enqueue_can_command(command).unwrap();
            let frame = rx.try_recv().unwrap();
            assert_eq!((frame.channel, frame.identifier), (2, id));
            assert_eq!(&frame.data[..usize::from(frame.dlc)], payload);
        }
        set_can_tx_sender(None).unwrap();
        assert!(enqueue_can_command(CanCommand::SelfTest).is_err());
    }

    #[test]
    fn legacy_error_updates_and_clears_keep_the_last_flags_per_type() {
        let mut active = HashMap::new();
        let mut receive = |data: [u8; 4]| {
            let mut events = Vec::new();
            let error = decode_sent_error(false, 3, &data).unwrap();
            reconcile_sent_error_events(
                "can://test:ch1",
                error,
                &mut active,
                SystemTime::UNIX_EPOCH,
                &mut events,
            );
            events
                .into_iter()
                .filter_map(|event| match event {
                    CanIngressEvent::AlarmRaised(alarm) | CanIngressEvent::AlarmCleared(alarm) => {
                        Some(alarm)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(receive([1, 1, 0, 0]).len(), 1);
        assert!(receive([1, 1, 0, 0]).is_empty());
        assert!(receive([1, 0, 1, 0])[0].message.contains("t1=0 t2=1 s=0"));
        assert_eq!(receive([2, 0, 0, 1]).len(), 1);
        let clears = receive([0, 0, 0, 0]);
        assert_eq!(clears.len(), 2);
        assert!(clears.iter().all(|alarm| alarm.cleared));
        for (id, flags) in [
            ("sent_error_1", "t1=0 t2=1 s=0"),
            ("sent_error_2", "t1=0 t2=0 s=1"),
        ] {
            assert!(
                clears
                    .iter()
                    .any(|alarm| alarm.alarm_id == id && alarm.message.contains(flags))
            );
        }
        assert!(receive([0, 0, 0, 0]).is_empty());
    }

    #[test]
    fn transmitted_axis_echo_does_not_produce_measurements() {
        let config = CanTransportConfig::default();
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            Instant::now(),
        );
        let mut frame = axis_frame(0, 123);
        frame.properties = 1;
        assert!(
            core.handle_frame(&config, frame)
                .iter()
                .all(|event| !matches!(event, CanIngressEvent::Telemetry { .. }))
        );
    }

    fn axis_frame(channel: u8, value: i32) -> CanFrame {
        let mut data = [0u8; 64];
        data[..4].copy_from_slice(&value.to_be_bytes());
        CanFrame {
            channel,
            properties: 0,
            dlc: 4,
            identifier: 0x100,
            timestamp_us: 0,
            received_at: SystemTime::UNIX_EPOCH,
            data,
        }
    }

    fn two_channel_config() -> CanTransportConfig {
        CanTransportConfig {
            channels: vec![
                CanChannelConfig {
                    index: 0,
                    arbitration_baud_kbps: 500,
                    data_baud_kbps: 2_000,
                },
                CanChannelConfig {
                    index: 1,
                    arbitration_baud_kbps: 500,
                    data_baud_kbps: 2_000,
                },
            ],
            ..CanTransportConfig::default()
        }
    }

    fn sent_t1_frame(channel: u8) -> CanFrame {
        let mut data = [0u8; 64];
        data[0] = 1;
        data[2] = 1;
        data[6..8].copy_from_slice(&2100_i16.to_le_bytes());
        data[8..10].copy_from_slice(&2200_i16.to_le_bytes());
        CanFrame {
            channel,
            properties: 0,
            dlc: 10,
            identifier: 2,
            timestamp_us: 0,
            received_at: SystemTime::UNIX_EPOCH,
            data,
        }
    }

    fn alarm_ids(events: &[CanIngressEvent]) -> HashSet<String> {
        events
            .iter()
            .filter_map(|event| match event {
                CanIngressEvent::AlarmRaised(alarm) | CanIngressEvent::AlarmCleared(alarm) => {
                    Some(alarm.alarm_id.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn diagnostic_frame(channel: u8, identifier: u32, source: u8, code: u8) -> CanFrame {
        let mut frame = axis_frame(channel, 0);
        frame.identifier = identifier;
        frame.dlc = 2;
        frame.data = [0; 64];
        frame.data[..2].copy_from_slice(&[source, code]);
        frame
    }

    #[test]
    fn diagnostics_raise_update_clear_and_preserve_other_sources_and_can_channels() {
        let config = two_channel_config();
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            Instant::now(),
        );
        let bus = EventBus::new(64);
        for (channel, identifier, source, alarm_id) in [
            (0, 0x102, 1, "sent_diag_t1"),
            (0, 0x101, 2, "sent_diag_t2"),
            (0, 0x101, 3, "sent_diag_s"),
            (1, 0x102, 1, "sent_diag_t1"),
        ] {
            let mut frame = diagnostic_frame(channel, identifier, source, 0);
            let normal = core.handle_frame(&config, frame);
            assert!(alarm_ids(&normal).is_empty());
            assert!(
                !normal
                    .iter()
                    .any(|event| matches!(event, CanIngressEvent::Telemetry { .. }))
            );
            frame.data[1] = 0x91;
            let raised = core.handle_frame(&config, frame);
            assert_eq!(alarm_ids(&raised), HashSet::from([alarm_id.to_owned()]));
            let alarm = raised
                .iter()
                .find_map(|event| match event {
                    CanIngressEvent::AlarmRaised(alarm) => Some(alarm),
                    _ => None,
                })
                .unwrap();
            assert!(matches!(alarm.level, AlarmLevel::Critical));
            assert!(alarm.message.contains("raw=0x91, channel=B"));
            assert!(alarm.message.contains("ERR_LC_AMPL"));
            assert!(alarm.message.contains("ERR_GAIN_OVF"));
            for event in raised {
                publish_can_ingress_event(&bus, event);
            }
            assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
        }
        assert_eq!(bus.alarm_snapshot().alarms.len(), 4);
        let mut t1 = diagnostic_frame(0, 0x102, 1, 0x26);
        let changed = core.handle_frame(&config, t1);
        assert_eq!(
            alarm_ids(&changed),
            HashSet::from(["sent_diag_t1".to_owned()])
        );
        for event in changed {
            publish_can_ingress_event(&bus, event);
        }
        let snapshot = bus.alarm_snapshot();
        assert_eq!(snapshot.alarms.len(), 4);
        assert!(
            snapshot
                .alarms
                .iter()
                .any(|alarm| alarm.device_id.ends_with(":ch0")
                    && alarm.alarm_id == "sent_diag_t1"
                    && alarm.message.contains("ERR_ADC_CLP")
                    && alarm.message.contains("channel=A"))
        );
        // Realtime status is independent of short-serial diagnostics.
        assert!(alarm_ids(&core.handle_frame(&config, sent_frame(2, 10, 2047))).is_empty());
        t1.data[1] = 0x80; // Channel B marker alone is not a fault.
        let cleared = core.handle_frame(&config, t1);
        assert!(
            cleared
                .iter()
                .any(|event| matches!(event, CanIngressEvent::AlarmCleared(_)))
        );
        for event in cleared {
            publish_can_ingress_event(&bus, event);
        }
        let snapshot = bus.alarm_snapshot();
        assert_eq!(snapshot.alarms.len(), 3);
        assert!(
            snapshot
                .alarms
                .iter()
                .any(|alarm| alarm.device_id.ends_with(":ch1") && alarm.alarm_id == "sent_diag_t1")
        );
        assert!(alarm_ids(&core.handle_frame(&config, t1)).is_empty());
    }

    #[test]
    fn diagnostic_frames_ignore_tx_invalid_sources_and_keep_axis_0x102_compatible() {
        let config = CanTransportConfig::default();
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            Instant::now(),
        );
        let mut frame = diagnostic_frame(0, 0x102, 1, 0xFF);
        frame.properties = 1;
        assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
        frame.properties = 0;
        frame.dlc = 1;
        assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
        frame.dlc = 2;
        frame.data[0] = 2;
        assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
        frame = axis_frame(0, 123);
        frame.identifier = 0x102;
        let events = core.handle_frame(&config, frame);
        assert!(alarm_ids(&events).is_empty());
        assert!(events.iter().any(|event| matches!(event,
            CanIngressEvent::Telemetry { sensor_id: 1, value, source_kind: TelemetrySourceKind::CanAxis, .. }
                if *value == 123.0
        )));
    }

    fn axis_frame_count(events: &[CanIngressEvent]) -> Option<u64> {
        events.iter().find_map(|event| match event {
            CanIngressEvent::Telemetry {
                source_kind: TelemetrySourceKind::CanAxis,
                frame_count,
                ..
            } => Some(*frame_count),
            _ => None,
        })
    }

    fn sent_frame(identifier: u32, dlc: u8, raw: i16) -> CanFrame {
        let mut frame = axis_frame(0, 0);
        frame.identifier = identifier;
        frame.dlc = dlc;
        frame.data[0] = if identifier == 1 { 2 } else { 1 };
        frame.data[2] = if identifier == 1 { 2 } else { 1 };
        for offset in [4, 6, 8] {
            frame.data[offset..offset + 2].copy_from_slice(&raw.to_le_bytes());
        }
        frame
    }

    fn sent_samples(events: &[CanIngressEvent]) -> Vec<(usize, f64)> {
        events
            .iter()
            .filter_map(|event| match event {
                CanIngressEvent::Telemetry {
                    sensor_id,
                    value,
                    source_kind: TelemetrySourceKind::CanSent,
                    ..
                } => Some((*sensor_id, *value)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn realtime_padded_sent_frames_are_exclusive_and_constant_input_never_raises_jump_alarms() {
        let config = CanTransportConfig::default();
        let mut core = CanIngressCore::new(
            SentFilterConfig {
                enabled: false,
                window_size: 10,
            },
            &CanSignalWatchdogConfig::default(),
            &CanTransportConfig::default().channels,
            Instant::now(),
        );
        let bus = EventBus::new(256);
        let mut rx = bus.subscribe();
        let alarms = crate::app::AlarmService::new(bus);
        for _ in 0..20 {
            for (identifier, expected) in [(1, vec![2, 3]), (2, vec![0, 1])] {
                let samples =
                    sent_samples(&core.handle_frame(&config, sent_frame(identifier, 15, 3000)));
                assert_eq!(samples.iter().map(|s| s.0).collect::<Vec<_>>(), expected);
                for (sensor_id, value) in samples {
                    alarms.evaluate_sample(
                        "can://test:ch0",
                        sensor_id,
                        0.0,
                        value,
                        TelemetrySourceKind::CanSent,
                    );
                }
            }
        }
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn full_sent_status_alarms_are_independent_deduplicated_and_snapshot_safe() {
        let config = two_channel_config();
        let mut core = CanIngressCore::new(
            SentFilterConfig {
                enabled: true,
                window_size: 10,
            },
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            Instant::now(),
        );
        let mut frame = axis_frame(0, 0);
        frame.identifier = 0x003;
        frame.dlc = 15;
        frame.data = [0; 64];
        frame.data[25..29].copy_from_slice(&1.25_f32.to_le_bytes());
        frame.data[0] = 2; // Counter must not become legacy sent_error_2.
        let normal = core.handle_frame(&config, frame);
        assert_eq!(
            sent_samples(&normal),
            vec![(0, 1.25), (1, 0.0), (2, 0.0), (3, 0.0), (4, 0.0)]
        );
        assert!(alarm_ids(&normal).is_empty());

        for (offset, value) in [25, 29, 1, 5, 49]
            .into_iter()
            .zip([10.0_f32, 20.0, 30.0, 40.0, 50.0])
        {
            frame.data[offset..offset + 4].copy_from_slice(&(value as f32).to_le_bytes());
        }
        frame.data[9] = 3;
        frame.data[33] = 3;
        frame.data[53] = 1;
        let raised = core.handle_frame(&config, frame);
        assert_eq!(
            alarm_ids(&raised),
            HashSet::from([
                "sent_status_angle_t1".to_string(),
                "sent_status_torque_t1".to_string(),
                "sent_status_angle_t2".to_string(),
                "sent_status_torque_t2".to_string(),
                "sent_status_s".to_string(),
            ])
        );
        let bus = EventBus::new(64);
        for event in raised {
            publish_can_ingress_event(&bus, event);
        }
        assert_eq!(bus.alarm_snapshot().alarms.len(), 5);
        assert!(
            bus.alarm_snapshot()
                .alarms
                .iter()
                .all(|event| matches!(event.level, AlarmLevel::Critical))
        );
        assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());

        // Unrelated status bits cannot keep either T1 alarm active.
        frame.data[33] = 4;
        for event in core.handle_frame(&config, frame) {
            publish_can_ingress_event(&bus, event);
        }
        let snapshot = bus.alarm_snapshot();
        assert_eq!(snapshot.alarms.len(), 3);
        assert!(
            !snapshot
                .alarms
                .iter()
                .any(|alarm| alarm.alarm_id.ends_with("_t1"))
        );
        frame.data[33] = 3;
        for event in core.handle_frame(&config, frame) {
            publish_can_ingress_event(&bus, event);
        }
        assert_eq!(bus.alarm_snapshot().alarms.len(), 5);

        // Other layouts must not interpret the 0x003 status offsets as faults.
        for identifier in [1, 2, 0x200] {
            let mut legacy = frame;
            legacy.identifier = identifier;
            legacy.data[2] = 0; // No valid triggering realtime channel.
            legacy.data[9] = 0xFF;
            legacy.data[33] = 0xFF;
            legacy.data[53] = 0xFF;
            assert!(alarm_ids(&core.handle_frame(&config, legacy)).is_empty());
            legacy.data = [0; 64];
            assert!(alarm_ids(&core.handle_frame(&config, legacy)).is_empty());
        }

        // TX echoes, incomplete frames and another channel cannot clear these alarms.
        let mut ignored = frame;
        ignored.data = [0; 64];
        ignored.properties = 1;
        assert!(alarm_ids(&core.handle_frame(&config, ignored)).is_empty());
        ignored.properties = 0;
        ignored.dlc = 14;
        assert!(alarm_ids(&core.handle_frame(&config, ignored)).is_empty());
        ignored.dlc = 15;
        ignored.channel = 1;
        assert!(alarm_ids(&core.handle_frame(&config, ignored)).is_empty());
        ignored.channel = 0;
        ignored.identifier = 0x003;
        ignored.dlc = 4;
        assert!(alarm_ids(&core.handle_frame(&config, ignored)).is_empty());

        // Measurements cannot clear MCU-evaluated faults; only status bits can.
        frame.data[25..29].copy_from_slice(&0.0_f32.to_le_bytes());
        assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
        frame.data[33] = 2; // Clear T1 angle, retaining T1 torque.
        let cleared = core.handle_frame(&config, frame);
        assert_eq!(
            alarm_ids(&cleared),
            HashSet::from(["sent_status_angle_t1".to_string()])
        );
        assert!(
            cleared
                .iter()
                .any(|event| matches!(event, CanIngressEvent::AlarmCleared(_)))
        );
        for event in cleared {
            publish_can_ingress_event(&bus, event);
        }
        assert_eq!(bus.alarm_snapshot().alarms.len(), 4);
        assert!(
            bus.alarm_snapshot()
                .alarms
                .iter()
                .any(|alarm| alarm.alarm_id == "sent_status_torque_t1")
        );

        frame.data[33] = 0;
        frame.data[9] = 0;
        frame.data[53] = 0;
        for event in core.handle_frame(&config, frame) {
            publish_can_ingress_event(&bus, event);
        }
        assert!(bus.alarm_snapshot().alarms.is_empty());
        assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
    }

    #[test]
    fn realtime_faults_use_byte_13_and_preserve_other_sources_and_channels() {
        let config = two_channel_config();
        let mut core = CanIngressCore::new(
            SentFilterConfig {
                enabled: false,
                window_size: 10,
            },
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            Instant::now(),
        );
        let bus = EventBus::new(64);
        for (identifier, source, expected_ids) in [
            (1, 1, vec!["sent_status_s"]),
            (2, 1, vec!["sent_status_angle_t1", "sent_status_torque_t1"]),
            (1, 2, vec!["sent_status_angle_t2", "sent_status_torque_t2"]),
        ] {
            let mut frame = sent_frame(identifier, 10, 2047);
            frame.data[0] = source;
            frame.data[2] = 3;
            frame.data[12] = 0; // MCU faults apply even with a zero raw SENT status.
            frame.data[13] = 3;
            let raised = core.handle_frame(&config, frame);
            assert_eq!(
                alarm_ids(&raised),
                expected_ids.into_iter().map(str::to_owned).collect()
            );
            for event in raised {
                if let CanIngressEvent::AlarmRaised(ref alarm) = event {
                    assert!(alarm.message.contains(&format!("CAN 0x{identifier:03X}")));
                    assert!(alarm.message.contains("byte=13"));
                }
                publish_can_ingress_event(&bus, event);
            }
            assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
            frame.data[13] = 0;
            frame.data[2] = 0; // Invalid data must not clear an active fault.
            assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
            frame.data[2] = 3;
            frame.channel = 1;
            assert!(alarm_ids(&core.handle_frame(&config, frame)).is_empty());
        }
        assert_eq!(bus.alarm_snapshot().alarms.len(), 5);
        let mut s_frame = sent_frame(1, 10, 2047);
        s_frame.data[0] = 1;
        s_frame.data[2] = 3;
        s_frame.data[12] = 0x0F; // Raw SENT status cannot keep the S fault active.
        let cleared = core.handle_frame(&config, s_frame);
        assert_eq!(
            alarm_ids(&cleared),
            HashSet::from(["sent_status_s".to_owned()])
        );
        assert!(
            cleared
                .iter()
                .any(|event| matches!(event, CanIngressEvent::AlarmCleared(_)))
        );
        for event in cleared {
            publish_can_ingress_event(&bus, event);
        }
        assert_eq!(bus.alarm_snapshot().alarms.len(), 4);
    }

    #[test]
    fn sent_status_masks_raise_and_clear_only_the_corresponding_signals() {
        let now = SystemTime::now();
        let alarm_names = [
            "sent_status_angle_t1",
            "sent_status_torque_t1",
            "sent_status_angle_t2",
            "sent_status_torque_t2",
            "sent_status_s",
        ];
        let mut previous = [false; 5];
        for (status, expected) in [
            ([0, 0, 0], [false, false, false, false, false]),
            ([1, 2, 1], [true, false, false, true, true]),
            ([3, 3, 3], [true, true, true, true, true]),
            ([0x83, 0xFF, 0x81], [true, true, true, true, true]),
            ([2, 1, 2], [false, true, true, false, false]),
            ([4, 0x80, 4], [false, false, false, false, false]),
        ] {
            let before = previous;
            let mut events = Vec::new();
            let status: Vec<_> = status.into_iter().enumerate().collect();
            reconcile_sent_status_events(
                "can://test:ch0",
                &status,
                0x003,
                &mut previous,
                now,
                &mut events,
            );
            assert_eq!(previous, expected, "status {status:?}");
            let changed: HashSet<_> = (0..5)
                .filter(|&i| before[i] != expected[i])
                .map(|i| alarm_names[i].to_string())
                .collect();
            assert_eq!(alarm_ids(&events), changed);
            for event in events {
                let (alarm, cleared) = match event {
                    CanIngressEvent::AlarmRaised(alarm) => (alarm, false),
                    CanIngressEvent::AlarmCleared(alarm) => (alarm, true),
                    _ => panic!("unexpected status event"),
                };
                let index = alarm_names
                    .iter()
                    .position(|id| *id == alarm.alarm_id)
                    .unwrap();
                assert_eq!(cleared, !expected[index]);
            }
        }
    }

    #[test]
    fn sent_status_partial_frames_preserve_other_parts_alarms() {
        let now = SystemTime::now();
        let mut previous = [false; 5];
        let mut expected = [false; 5];
        // Receive S before T1/T2: identity comes from the part ID, not list position.
        for code in [3, 0] {
            for (part, sensor_ids) in [(2, vec![4]), (0, vec![0, 1]), (1, vec![2, 3])] {
                let mut events = Vec::new();
                reconcile_sent_status_events(
                    "can://test:ch0",
                    &[(part, code)],
                    0x003,
                    &mut previous,
                    now,
                    &mut events,
                );
                for &id in &sensor_ids {
                    expected[id] = code != 0;
                }
                assert_eq!(previous, expected);
                assert_eq!(events.len(), sensor_ids.len());
                for event in events {
                    match event {
                        CanIngressEvent::AlarmRaised(_) => assert_ne!(code, 0),
                        CanIngressEvent::AlarmCleared(_) => assert_eq!(code, 0),
                        _ => panic!("unexpected status event"),
                    }
                }
            }
            let mut events = Vec::new();
            reconcile_sent_status_events(
                "can://test:ch0",
                &[],
                0x003,
                &mut previous,
                now,
                &mut events,
            );
            assert!(events.is_empty());
            assert_eq!(previous, expected);
        }
    }

    #[test]
    fn sent_short_frames_and_tx_echoes_are_ignored() {
        let config = CanTransportConfig::default();
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &CanSignalWatchdogConfig::default(),
            &CanTransportConfig::default().channels,
            Instant::now(),
        );
        for identifier in [1, 2] {
            assert!(
                sent_samples(&core.handle_frame(&config, sent_frame(identifier, 8, 2047)))
                    .is_empty()
            );
            let mut tx = sent_frame(identifier, 15, 2047);
            tx.properties = 1;
            assert!(sent_samples(&core.handle_frame(&config, tx)).is_empty());
            assert_eq!(
                sent_samples(&core.handle_frame(&config, sent_frame(identifier, 10, 2047))).len(),
                2
            );
        }
    }

    #[test]
    fn interleaved_sent_formats_filter_only_their_own_signals_and_channels() {
        let config = CanTransportConfig::default();
        let mut filtered = CanIngressCore::new(
            SentFilterConfig {
                enabled: true,
                window_size: 10,
            },
            &CanSignalWatchdogConfig::default(),
            &CanTransportConfig::default().channels,
            Instant::now(),
        );
        let mut raw = CanIngressCore::new(
            SentFilterConfig {
                enabled: false,
                window_size: 10,
            },
            &CanSignalWatchdogConfig::default(),
            &CanTransportConfig::default().channels,
            Instant::now(),
        );
        // Seed both formats, then alternate partial updates without filling missing signals.
        let mut baseline = std::collections::HashMap::new();
        for id in [1, 2] {
            let frame = sent_frame(id, 10, 2047);
            baseline.extend(sent_samples(&filtered.handle_frame(&config, frame)));
        }
        for id in [1, 2] {
            let frame = sent_frame(id, 10, 3000);
            let unfiltered = sent_samples(&raw.handle_frame(&config, frame));
            let smoothed = sent_samples(&filtered.handle_frame(&config, frame));
            for ((sid, actual), (_, next)) in smoothed.iter().zip(&unfiltered) {
                // For these two angles the circular mean equals the arithmetic midpoint.
                let expected = (baseline[sid] + next) / 2.0;
                assert!(
                    (actual - expected).abs() < 1e-9,
                    "sensor {sid}: {actual} != {expected}"
                );
                assert!((actual - next).abs() > 0.1);
            }
            let mut other_channel = frame;
            other_channel.channel = 1;
            let isolated = sent_samples(&filtered.handle_frame(&config, other_channel));
            for ((_, actual), (_, expected)) in isolated.iter().zip(&unfiltered) {
                assert!((actual - expected).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn all_values_in_a_frame_keep_hardware_spacing_through_event_publication() {
        use std::time::Duration;
        let mut core = CanIngressCore::new(
            SentFilterConfig {
                enabled: false,
                window_size: 10,
            },
            &CanSignalWatchdogConfig::default(),
            &CanTransportConfig::default().channels,
            Instant::now(),
        );
        let config = CanTransportConfig::default();
        let mut first = sent_frame(1, 10, 2047);
        first.received_at = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        first.timestamp_us = 1_000_000;
        core.handle_frame(&config, first);
        let mut second = first;
        second.timestamp_us += 2_000;
        second.received_at += Duration::from_secs(5);
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        for event in core.handle_frame(&config, second) {
            publish_can_ingress_event(&bus, event);
        }
        let mut samples = 0;
        while let Ok(event) = rx.try_recv() {
            if let AppEvent::Device(DeviceEvent::TelemetrySample {
                captured_at_ms,
                t_sec,
                ..
            }) = event
            {
                assert_eq!(captured_at_ms, 100_002);
                assert_eq!(t_sec, 0.002);
                samples += 1;
            }
        }
        assert_eq!(samples, 2);
    }

    #[test]
    fn can_core_keeps_frame_count_order_per_channel() {
        let config = CanTransportConfig::default();
        let observed_at = Instant::now();
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            observed_at,
        );

        let first_ch0 = core.handle_frame(&config, axis_frame(0, 10));
        let first_ch1 = core.handle_frame(&config, axis_frame(1, 20));
        let second_ch0 = core.handle_frame(&config, axis_frame(0, 30));

        assert_eq!(axis_frame_count(&first_ch0), Some(1));
        assert_eq!(axis_frame_count(&first_ch1), Some(1));
        assert_eq!(axis_frame_count(&second_ch0), Some(2));
    }

    #[test]
    fn can_telemetry_uses_elapsed_hardware_time() {
        let config = CanTransportConfig::default();
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            Instant::now(),
        );
        let mut frame = sent_t1_frame(0);
        frame.timestamp_us = 12_000_000;
        core.handle_frame(&config, frame);
        frame.timestamp_us = 12_345_678;

        let events = core.handle_frame(&config, frame);
        let telemetry_times = events.iter().filter_map(|event| match event {
            CanIngressEvent::Telemetry { time, .. } => Some(time.t_sec),
            _ => None,
        });

        assert!(
            telemetry_times
                .into_iter()
                .all(|t_sec| (t_sec - 0.345_678).abs() < f64::EPSILON)
        );
    }

    #[test]
    fn watchdogs_raise_and_clear_independently_per_channel() {
        let config = two_channel_config();
        let started_at = Instant::now();
        let watchdog_config = CanSignalWatchdogConfig {
            enabled: true,
            timeout: Duration::from_secs(2),
            targets: vec![
                CanSignalWatchdogTarget {
                    channel: 0,
                    identifier: Some(0x100),
                    label: "channel zero axis".to_string(),
                },
                CanSignalWatchdogTarget {
                    channel: 1,
                    identifier: Some(0x100),
                    label: "channel one axis".to_string(),
                },
            ],
        };
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &watchdog_config,
            &config.channels,
            started_at,
        );

        let raised = core.poll_signal_timeouts(
            &config,
            started_at + Duration::from_secs(2),
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(
            alarm_ids(&raised),
            HashSet::from([
                "can_signal_timeout_ch0_id100".to_string(),
                "can_signal_timeout_ch1_id100".to_string(),
            ])
        );

        let decoded = core.handle_frame(&config, axis_frame(0, 10));
        let restored = core.observe_signal_frame(
            "can://TC1016:ch0",
            0,
            0x100,
            false,
            decoded
                .iter()
                .any(|event| matches!(event, CanIngressEvent::Telemetry { .. })),
            started_at + Duration::from_secs(3),
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(
            alarm_ids(&restored),
            HashSet::from(["can_signal_timeout_ch0_id100".to_string()])
        );
        assert!(restored.iter().any(|event| matches!(
            event,
            CanIngressEvent::AlarmCleared(alarm) if alarm.device_id == "can://TC1016:ch0"
        )));

        let no_duplicate = core.poll_signal_timeouts(
            &config,
            started_at + Duration::from_secs(3),
            SystemTime::UNIX_EPOCH,
        );
        assert!(no_duplicate.is_empty());
    }

    #[test]
    fn empty_watchdog_targets_monitor_every_configured_channel() {
        let config = two_channel_config();
        let core = CanIngressCore::new(
            SentFilterConfig::default(),
            &CanSignalWatchdogConfig::default(),
            &config.channels,
            Instant::now(),
        );

        assert_eq!(core.signal_watchdogs.len(), 2);
        assert!(
            core.signal_watchdogs
                .keys()
                .all(|key| key.identifier.is_none())
        );
    }

    #[test]
    fn timed_out_channel_does_not_block_other_channel_sent_telemetry() {
        let config = two_channel_config();
        let started_at = Instant::now();
        let watchdog_config = CanSignalWatchdogConfig {
            enabled: true,
            timeout: Duration::from_secs(2),
            targets: vec![CanSignalWatchdogTarget {
                channel: 0,
                identifier: Some(1),
                label: "T2/S".to_string(),
            }],
        };
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &watchdog_config,
            &config.channels,
            started_at,
        );
        let alarms = core.poll_signal_timeouts(
            &config,
            started_at + Duration::from_secs(2),
            SystemTime::UNIX_EPOCH,
        );
        assert!(alarms.iter().any(|event| matches!(
            event,
            CanIngressEvent::AlarmRaised(alarm)
                if alarm.alarm_id == "can_signal_timeout_ch0_id001"
        )));

        let events = core.handle_frame(&config, sent_t1_frame(1));
        let telemetry = events
            .iter()
            .filter_map(|event| match event {
                CanIngressEvent::Telemetry {
                    device_id,
                    sensor_id,
                    source_kind,
                    ..
                } => Some((device_id.as_str(), *sensor_id, *source_kind)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(telemetry.iter().any(|(device_id, sensor_id, source_kind)| {
            *device_id == "can://TC1016:ch1"
                && *sensor_id == 0
                && *source_kind == TelemetrySourceKind::CanSent
        }));
        assert!(telemetry.iter().any(|(device_id, sensor_id, source_kind)| {
            *device_id == "can://TC1016:ch1"
                && *sensor_id == 1
                && *source_kind == TelemetrySourceKind::CanSent
        }));
    }

    #[test]
    fn exact_can_id_watchdog_accepts_an_rx_frame_without_a_business_decoder() {
        let config = CanTransportConfig::default();
        let started_at = Instant::now();
        let watchdog_config = CanSignalWatchdogConfig {
            enabled: true,
            timeout: Duration::from_secs(2),
            targets: vec![CanSignalWatchdogTarget {
                channel: 0,
                identifier: Some(0x555),
                label: "custom signal".to_string(),
            }],
        };
        let mut core = CanIngressCore::new(
            SentFilterConfig::default(),
            &watchdog_config,
            &config.channels,
            started_at,
        );
        core.poll_signal_timeouts(
            &config,
            started_at + Duration::from_secs(2),
            SystemTime::UNIX_EPOCH,
        );
        let frame = CanFrame {
            channel: 0,
            properties: 0,
            dlc: 1,
            identifier: 0x555,
            timestamp_us: 0,
            received_at: SystemTime::UNIX_EPOCH,
            data: [0; 64],
        };

        let decoded = core.handle_frame(&config, frame);
        let restored = core.observe_signal_frame(
            "can://TC1016:ch0",
            0,
            0x555,
            false,
            decoded
                .iter()
                .any(|event| matches!(event, CanIngressEvent::Telemetry { .. })),
            started_at + Duration::from_secs(3),
            SystemTime::UNIX_EPOCH,
        );

        assert!(restored.iter().any(|event| matches!(
            event,
            CanIngressEvent::AlarmCleared(alarm)
                if alarm.alarm_id == "can_signal_timeout_ch0_id555"
        )));
    }

    #[test]
    fn two_tc1012_adapters_are_preferred_with_a_single_adapter_fallback() {
        let mut config = two_channel_config();
        config.hardware_name = "TC1012".to_string();
        config.hardware_subtype = HW_SUBTYPE_TC1012;
        let candidates = candidate_can_configs(&config);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].channels, config.channels);
        assert_eq!(candidates[1].channels, config.channels[..1]);
    }

    #[test]
    fn explicit_tc1016_probes_its_four_physical_channels() {
        assert_eq!(HW_SUBTYPE_TC1016, 11);

        let config = CanTransportConfig::default();
        let candidates = candidate_can_configs(&config);

        assert_eq!(candidates.len(), 4);
        assert!(candidates.iter().all(|candidate| {
            candidate.hardware_name == "TC1016" && candidate.hardware_subtype == HW_SUBTYPE_TC1016
        }));
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.channels[0].index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
    }

    #[test]
    fn auto_hardware_name_pairs_models_with_their_subtypes() {
        let mut config = CanTransportConfig::default();
        config.hardware_name = "auto".to_string();
        let candidates = candidate_can_configs(&config);

        assert!(candidates.iter().any(|candidate| {
            candidate.hardware_name == "TC1016" && candidate.hardware_subtype == HW_SUBTYPE_TC1016
        }));
        assert!(candidates.iter().any(|candidate| {
            candidate.hardware_name == "TC1012" && candidate.hardware_subtype == HW_SUBTYPE_TC1012
        }));
    }
}
