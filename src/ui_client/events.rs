use crate::{
    CAN_REPLAY_MIN_SPAN_SEC, MAX_UI_MESSAGES_PER_UPDATE, SENSOR_COUNT, TestSignalView,
    UI_MESSAGE_TIME_BUDGET_MS, UiClientApp, UiMsg,
};
use demo2::bus::TelemetrySourceKind;
use demo2::signal::RawSample;
use std::time::{Duration, Instant};

use super::messages::TelemetryMsg;

impl UiClientApp {
    fn detect_view_for_sample(sample: &TelemetryMsg) -> Option<TestSignalView> {
        match sample.source_kind {
            TelemetrySourceKind::SerialDemo => Some(TestSignalView::Demo),
            TelemetrySourceKind::SerialSent1
            | TelemetrySourceKind::SerialSent2
            | TelemetrySourceKind::SerialSent3
            | TelemetrySourceKind::CanSent => Some(TestSignalView::Sent),
            TelemetrySourceKind::CanAxis => Some(TestSignalView::CanFrame),
            TelemetrySourceKind::TcpFrame => Some(TestSignalView::TcpFrame),
            TelemetrySourceKind::Unknown | TelemetrySourceKind::FrameStream => {
                if sample.device_id.starts_with("can://") {
                    return Some(TestSignalView::CanFrame);
                }
                if sample.device_id.starts_with("tcp://") {
                    return Some(TestSignalView::TcpFrame);
                }

                match sample.sensor_id {
                    0..=4 => Some(TestSignalView::Sent),
                    _ => None,
                }
            }
        }
    }

    fn switch_to_view(&mut self, view: TestSignalView) {
        self.selected_view = view;
        self.dynamic_windows.clear();
        self.add_dynamic_window();
        self.reset_layout();
    }

    /// Process a bounded slice of queued work so input and painting remain
    /// responsive even when the feed arrives in a large burst.
    ///
    /// Returns `true` when the per-update limit was reached and another repaint
    /// should be scheduled immediately.
    pub(crate) fn drain_messages(&mut self) -> bool {
        let started_at = Instant::now();
        let budget = Duration::from_millis(UI_MESSAGE_TIME_BUDGET_MS);
        let mut processed = 0;

        while processed < MAX_UI_MESSAGES_PER_UPDATE {
            let Ok(msg) = self.rx.try_recv() else {
                return false;
            };
            self.handle_ui_msg(msg);
            processed += 1;

            // Avoid a clock read for every signal while still enforcing a
            // tight enough budget for a smooth UI frame.
            if processed % 64 == 0 && started_at.elapsed() >= budget {
                return true;
            }
        }

        true
    }

    fn handle_ui_msg(&mut self, msg: UiMsg) {
        match msg {
            UiMsg::Status(status) => self.handle_status(status),
            UiMsg::Alarm(alarm) => self.apply_alarm(alarm),
            UiMsg::AlarmSnapshot(alarms) => self.apply_alarm_snapshot(alarms),
            UiMsg::CanReplayProgress(mode, current, total) => {
                if self.can_replay.loading && mode == self.can_replay.mode {
                    self.can_replay.load_progress_current = current.min(total);
                    self.can_replay.load_progress_total = Some(total);
                }
            }
            UiMsg::CanReplayLoaded(mode, result) => {
                if mode != self.can_replay.mode {
                    return;
                }
                self.can_replay.loading = false;
                match *result {
                    Ok(data) => {
                        self.can_replay.device_input = data.device_id.clone();
                        self.can_replay.available_devices = data.available_devices.clone();
                        let span_sec = data.total_span_sec();
                        self.can_replay.view_start_sec = 0.0;
                        self.can_replay.view_span_sec =
                            span_sec.clamp(CAN_REPLAY_MIN_SPAN_SEC, 120.0);
                        self.can_replay.status = if data.is_empty() {
                            self.can_replay.mode.empty_status().to_string()
                        } else {
                            let displayed = data.displayed_point_count();
                            if displayed < data.raw_point_count {
                                format!(
                                    "已加载 {} 个回放点，图表降采样显示 {} 个点",
                                    data.raw_point_count, displayed
                                )
                            } else {
                                format!("已加载 {} 个回放点", data.raw_point_count)
                            }
                        };
                        self.can_replay.data = Some(data);
                    }
                    Err(err) => {
                        self.can_replay.status = format!("load failed: {err}");
                        self.can_replay.data = None;
                    }
                }
            }
            UiMsg::CanReplayExported(result) => {
                self.can_replay.exporting = false;
                self.can_replay.status = match result {
                    Ok(path) => format!("exported: {path}"),
                    Err(err) => format!("export failed: {err}"),
                };
            }
            UiMsg::AlarmRecordsLoaded(result) => {
                self.alarm_records.loading = false;
                match result {
                    Ok(data) => {
                        let count = data.records.len();
                        self.alarm_records.page_index = data.page_index;
                        self.alarm_records.has_next = data.has_next;
                        self.alarm_records.status = if data.is_empty() {
                            format!(
                                "page {} has no alarm records, total {}",
                                data.page_index + 1,
                                data.total_count
                            )
                        } else {
                            format!(
                                "page {}, {} alarm records, total {}",
                                data.page_index + 1,
                                count,
                                data.total_count
                            )
                        };
                        self.alarm_records.data = Some(data);
                    }
                    Err(err) => {
                        self.alarm_records.status = format!("load failed: {err}");
                        self.alarm_records.data = None;
                    }
                }
            }
            UiMsg::Sample(sample) => self.handle_sample(sample),
        }
    }

    fn handle_status(&mut self, status: String) {
        if status.contains("CAN self-test") || status.contains("CAN 自检") {
            self.last_can_self_test_result = status.clone();
        }
        self.status = status;
    }

    fn handle_sample(&mut self, sample: TelemetryMsg) {
        if sample.sensor_id >= SENSOR_COUNT
            || !sample.t_sec.is_finite()
            || !sample.value.is_finite()
        {
            return;
        }
        if let Some(channel) = Self::can_channel_from_device_id(&sample.device_id) {
            self.dismissed_can_channels.remove(&channel);
            self.can_channel_last_seen.insert(channel, Instant::now());
        }
        if sample.source_kind == TelemetrySourceKind::SerialDemo {
            self.demo_alarm_bit_state = Some(sample.alarm_bit);
        }

        if let Some(view) = Self::detect_view_for_sample(&sample) {
            if !self.view_initialized {
                if sample.source_kind == TelemetrySourceKind::CanSent {
                    self.selected_view = view;
                    self.dynamic_windows.clear();
                } else {
                    self.switch_to_view(view);
                }
                self.view_initialized = true;
            }
            self.selected_devices
                .entry(view)
                .or_insert_with(|| sample.device_id.clone());
            if sample.source_kind == TelemetrySourceKind::CanSent
                && self.selected_view == TestSignalView::Sent
                && !self.source_series.contains_key(&(
                    sample.device_id.clone(),
                    view,
                    sample.sensor_id,
                ))
            {
                self.ensure_can_sent_window(&sample.device_id, sample.sensor_id);
            }
            self.source_series
                .entry((sample.device_id.clone(), view, sample.sensor_id))
                .or_insert_with(super::series::SensorSeries::new)
                .push(&sample);
        }

        if sample.sensor_id >= SENSOR_COUNT {
            return;
        }

        let processed = self.signal_processor.ingest_raw(RawSample {
            device_id: sample.device_id.clone(),
            sensor_id: sample.sensor_id,
            t_sec: sample.t_sec,
            value: sample.value,
            req_id: sample.request_id,
        });
        for signal in processed {
            self.apply_signal_sample(signal);
        }

        self.total_samples = self.total_samples.saturating_add(1);
        self.last_req = sample.request_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use demo2::domain::{AlarmEvent, AlarmLevel};
    fn app() -> UiClientApp {
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        UiClientApp::new(
            rx,
            tx,
            std::sync::Arc::default(),
            String::new(),
            String::new(),
            String::new(),
            None,
        )
    }

    #[test]
    fn sent_status_lamps_follow_snapshots_and_clear_independently() {
        let mut app = app();
        let event = |part: &str, channel: u8, cleared| AlarmEvent {
            device_id: format!("can://TC1016:ch{channel}"),
            alarm_id: format!("sent_status_{part}"),
            level: AlarmLevel::Critical,
            message: "status=0x01".to_string(),
            raised_at: std::time::SystemTime::UNIX_EPOCH,
            cleared,
        };
        app.apply_alarm_snapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 5,
            alarms: vec![
                event("angle_t1", 0, false),
                event("torque_t1", 0, false),
                event("s", 1, false),
            ],
        });
        assert!(app.sent_status_alarm("sent_status_angle_t1").is_some());
        assert!(app.sent_status_alarm("sent_status_torque_t1").is_some());
        assert!(app.sent_status_alarm("sent_status_angle_t2").is_none());
        assert!(app.sent_status_alarm("sent_status_torque_t2").is_none());
        assert!(app.sent_status_alarm("sent_status_s").is_some());

        // Draw the five lamps: three faults must paint three red and two green.
        let ctx = eframe::egui::Context::default();
        let mut input = eframe::egui::RawInput {
            time: Some(0.0),
            screen_rect: Some(eframe::egui::Rect::from_min_size(
                eframe::egui::Pos2::ZERO,
                eframe::egui::vec2(1400.0, 900.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| app.draw_sent_status_indicators(ctx));
        input.time = Some(1.0); // Let the window's appearance animation finish.
        let output = ctx.run(input, |ctx| app.draw_sent_status_indicators(ctx));
        let lamps: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                eframe::egui::epaint::Shape::Circle(circle) if circle.radius == 6.0 => {
                    Some(circle.fill)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            lamps
                .iter()
                .filter(|&&color| color == eframe::egui::Color32::from_rgb(220, 64, 52))
                .count(),
            3
        );
        assert_eq!(
            lamps
                .iter()
                .filter(|&&color| color == eframe::egui::Color32::from_rgb(64, 170, 92))
                .count(),
            2
        );

        app.apply_alarm(crate::AlarmUpdate {
            epoch: uuid::Uuid::nil(),
            revision: 6,
            event: event("angle_t1", 0, true),
        });
        assert!(app.sent_status_alarm("sent_status_angle_t1").is_none());
        assert!(app.sent_status_alarm("sent_status_torque_t1").is_some());
        assert!(app.sent_status_alarm("sent_status_s").is_some());
        app.apply_alarm_snapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 7,
            alarms: vec![],
        });
        assert!(app.sent_status_alarm("sent_status_s").is_none());

        // Recovered alarms remain discoverable in the existing SENT record group.
        let record = crate::AlarmRecordRow {
            ts_ms: 0,
            device_id: "can://TC1016:ch0".into(),
            alarm_id: "sent_status_angle_t1".into(),
            level: "critical".into(),
            message: "status=0x00".into(),
            cleared: true,
        };
        assert_eq!(UiClientApp::alarm_record_groups(&record), "SENT T1");
        for (alarm_id, group) in [
            ("sent_status_torque_t1", "SENT T1"),
            ("sent_status_angle_t2", "SENT T2"),
            ("sent_status_torque_t2", "SENT T2"),
            ("sent_status_t1", "SENT T1"),
        ] {
            let record = crate::AlarmRecordRow {
                alarm_id: alarm_id.into(),
                ..record.clone()
            };
            assert_eq!(UiClientApp::alarm_record_groups(&record), group);
        }
    }

    #[test]
    fn diagnostic_ui_follows_snapshots_updates_and_independent_clears() {
        use demo2::protocol::can_data::SentDiagnosticSource;
        let mut app = app();
        app.selected_view = crate::TestSignalView::Sent;
        let event = |part: &str, channel: u8, raw: &str| AlarmEvent {
            device_id: format!("can://TC1016:ch{channel}"),
            alarm_id: format!("sent_diag_{part}"),
            level: AlarmLevel::Critical,
            message: format!("CAN SENT diagnostic raw={raw}, short serial"),
            raised_at: std::time::SystemTime::UNIX_EPOCH,
            cleared: false,
        };
        app.apply_alarm_snapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 1,
            alarms: vec![
                event("t1", 1, "0x26"),
                event("t1", 0, "0x91"),
                event("s", 0, "0xFF"),
            ],
        });
        let t1 = app.sent_diagnostic_alarms(SentDiagnosticSource::T1);
        assert_eq!(t1.len(), 2);
        assert!(t1[0].event.device_id.ends_with(":ch0"));
        let details = UiClientApp::sent_diagnostic_details(&t1[0].event).unwrap();
        assert_eq!(details.code, 0x91);
        assert_eq!(details.channel(), "B");
        assert!(details.common_error().contains("ERR_LC_AMPL"));
        assert!(
            app.sent_diagnostic_alarms(SentDiagnosticSource::T2)
                .is_empty()
        );
        assert!(app.sent_alarm_indicator().is_some());

        // Render actual egui widgets and verify the decoded fault details are visible.
        let ctx = eframe::egui::Context::default();
        let mut input = eframe::egui::RawInput {
            time: Some(0.0),
            screen_rect: Some(eframe::egui::Rect::from_min_size(
                eframe::egui::Pos2::ZERO,
                eframe::egui::vec2(1700.0, 1100.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| app.draw_sent_diagnostics(ctx));
        input.time = Some(1.0);
        let output = ctx.run(input, |ctx| app.draw_sent_diagnostics(ctx));
        fn collect_text(shape: &eframe::egui::epaint::Shape, text: &mut String) {
            match shape {
                eframe::egui::epaint::Shape::Text(shape) => {
                    text.push_str(&shape.galley.job.text);
                    text.push('\n');
                }
                eframe::egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, text);
                    }
                }
                _ => {}
            }
        }
        let mut text = String::new();
        for shape in &output.shapes {
            collect_text(&shape.shape, &mut text);
        }
        for expected in [
            "T1",
            "T2",
            "S",
            "0x91",
            "ERR_LC_AMPL",
            "ERR_GAIN_OVF",
            "ERR_ADC_CLP",
            "0xFF",
            "未知",
        ] {
            assert!(
                text.contains(expected),
                "missing diagnostic UI text: {expected}"
            );
        }
        app.apply_alarm(crate::AlarmUpdate {
            epoch: uuid::Uuid::nil(),
            revision: 2,
            event: AlarmEvent {
                cleared: true,
                ..event("t1", 0, "0x00")
            },
        });
        assert_eq!(
            app.sent_diagnostic_alarms(SentDiagnosticSource::T1).len(),
            1
        );
        assert_eq!(app.sent_diagnostic_alarms(SentDiagnosticSource::S).len(), 1);
        let count = app.total_alarm_count;
        app.apply_alarm(crate::AlarmUpdate {
            epoch: uuid::Uuid::nil(),
            revision: 3,
            event: event("t1", 1, "0xA7"),
        });
        assert_eq!(app.total_alarm_count, count); // Updating a code is not a new active alarm.
        assert_eq!(
            UiClientApp::sent_diagnostic_details(
                &app.sent_diagnostic_alarms(SentDiagnosticSource::T1)[0].event
            )
            .unwrap()
            .code,
            0xA7
        );
        app.apply_alarm_snapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 4,
            alarms: vec![],
        });
        assert!(
            app.sent_diagnostic_alarms(SentDiagnosticSource::T1)
                .is_empty()
        );
        assert!(
            app.sent_diagnostic_alarms(SentDiagnosticSource::S)
                .is_empty()
        );
        assert!(app.sent_alarm_indicator().is_none());
        assert!(UiClientApp::sent_diagnostic_details(&event("t2", 0, "invalid")).is_none());
        for (part, group) in [("t1", "SENT T1"), ("t2", "SENT T2"), ("s", "SENT S")] {
            let record = crate::AlarmRecordRow {
                ts_ms: 0,
                device_id: "can://TC1016:ch0".into(),
                alarm_id: format!("sent_diag_{part}"),
                level: "Critical".into(),
                message: "raw=0x00".into(),
                cleared: true,
            };
            assert_eq!(UiClientApp::alarm_record_groups(&record), group);
        }
    }

    #[test]
    fn chinese_can_self_test_status_updates_the_result() {
        let mut app = app();
        let status = "CAN 自检结果: X=1 Y=2 Z=3";
        app.handle_status(status.to_string());
        assert_eq!(app.last_can_self_test_result, status);
        assert_eq!(app.status, status);
    }

    #[test]
    fn unrelated_replay_result_does_not_finish_current_load() {
        let mut app = app();
        app.can_replay.mode = crate::ReplayMode::Sent;
        app.can_replay.loading = true;
        app.handle_ui_msg(UiMsg::CanReplayLoaded(
            crate::ReplayMode::Can3Axis,
            Box::new(Err("old result".into())),
        ));
        assert!(app.can_replay.loading);
    }

    #[test]
    fn alarm_records_cannot_replace_a_replay_while_it_is_loading() {
        let mut app = app();
        app.can_replay.mode = crate::ReplayMode::Sent;
        app.can_replay.loading = true;
        app.can_replay.start_ts_input = "100".into();
        app.alarm_records.show_can_x = true;
        app.alarm_records.data = Some(crate::AlarmRecordData {
            records: vec![crate::AlarmRecordRow {
                ts_ms: 1000,
                device_id: "can://test".into(),
                alarm_id: "can_x_h".into(),
                level: "Warning".into(),
                message: String::new(),
                cleared: false,
            }],
            ..Default::default()
        });
        app.open_can_replay_from_alarm_records();
        assert_eq!(app.can_replay.mode, crate::ReplayMode::Sent);
        assert_eq!(app.can_replay.start_ts_input, "100");
        assert!(app.can_replay.loading);
    }
    fn sample(device: &str, kind: TelemetrySourceKind, value: f64) -> TelemetryMsg {
        TelemetryMsg {
            captured_at_ms: 1234,
            device_id: device.into(),
            sensor_id: 0,
            axis: String::new(),
            alarm_bit: false,
            t_sec: 1.0,
            value,
            request_id: 1,
            source_kind: kind,
        }
    }
    #[test]
    fn devices_and_source_kinds_do_not_share_curves() {
        let mut app = app();
        app.handle_sample(sample("can://a:ch0", TelemetrySourceKind::CanAxis, 10.0));
        app.handle_sample(sample("can://a:ch1", TelemetrySourceKind::CanAxis, 20.0));
        app.handle_sample(sample("can://a:ch0", TelemetrySourceKind::CanSent, 30.0));
        assert_eq!(app.source_series.len(), 3);
        for (device, view, expected) in [
            ("can://a:ch0", TestSignalView::CanFrame, 10.0),
            ("can://a:ch1", TestSignalView::CanFrame, 20.0),
            ("can://a:ch0", TestSignalView::Sent, 30.0),
        ] {
            let series = &app.source_series[&(device.into(), view, 0)];
            assert_eq!(series.points.len(), 1);
            assert_eq!(series.latest, Some(expected));
        }
    }
    #[test]
    fn mixed_sources_preserve_view_and_user_windows() {
        let mut app = app();
        app.handle_sample(sample("can://a", TelemetrySourceKind::CanAxis, 10.0));
        app.dynamic_windows[0].title = "user window".into();
        app.handle_sample(sample("tcp://b", TelemetrySourceKind::TcpFrame, 20.0));
        assert_eq!(app.selected_view, TestSignalView::CanFrame);
        assert_eq!(app.dynamic_windows[0].title, "user window");
        app.dynamic_windows.clear();
        app.handle_sample(sample("tcp://b", TelemetrySourceKind::TcpFrame, 30.0));
        assert!(app.dynamic_windows.is_empty());
    }
    #[test]
    fn manual_view_before_first_sample_is_respected() {
        let mut app = app();
        app.selected_view = TestSignalView::Demo;
        app.view_initialized = true;
        app.handle_sample(sample("tcp://b", TelemetrySourceKind::TcpFrame, 20.0));
        assert_eq!(app.selected_view, TestSignalView::Demo);
    }
    #[test]
    fn ordered_alarm_feed_preserves_raise_and_clear_history() {
        use demo2::bus::{AlarmFeedEvent, AppEvent, DeviceEvent, EventBus};
        let mut app = app();
        let raw = EventBus::new(8);
        let processed = raw.processing_stage(8);
        let mut feed = processed.subscribe_alarm_feed();
        let alarm = AlarmEvent {
            device_id: "can://test:ch0".into(),
            alarm_id: "jump".into(),
            level: AlarmLevel::Critical,
            message: "jump".into(),
            raised_at: std::time::SystemTime::UNIX_EPOCH,
            cleared: false,
        };
        raw.publish(AppEvent::Device(DeviceEvent::AlarmRaised(alarm.clone())));
        processed.publish(AppEvent::Device(DeviceEvent::AlarmCleared(alarm)));
        // Request repair before the UI has consumed either transition.
        processed.publish_alarm_snapshot();
        while let Ok(event) = feed.try_recv() {
            match event {
                AlarmFeedEvent::Update(update) => app.handle_ui_msg(UiMsg::Alarm(update)),
                AlarmFeedEvent::Snapshot(snapshot) => {
                    app.handle_ui_msg(UiMsg::AlarmSnapshot(snapshot))
                }
            }
        }
        assert!(app.active_alarms.is_empty());
        // The counter counts raises; history retains both raises and clears.
        assert_eq!(app.total_alarm_count, 1);
        assert_eq!(app.alarm_history.len(), 2);
        assert!(app.alarm_history[0].event.cleared);
        assert!(!app.alarm_history[1].event.cleared);
    }

    #[test]
    fn delayed_alarm_cannot_override_snapshot_or_increment_history() {
        let mut app = app();
        let epoch = uuid::Uuid::new_v4();
        let alarm = AlarmEvent {
            device_id: "can://test:ch0".into(),
            alarm_id: "sent_angle_jump_t1".into(),
            level: AlarmLevel::Critical,
            message: "jump".into(),
            raised_at: std::time::SystemTime::UNIX_EPOCH,
            cleared: false,
        };
        app.handle_ui_msg(UiMsg::AlarmSnapshot(crate::AlarmSnapshot {
            epoch,
            revision: 2,
            alarms: vec![],
        }));
        app.handle_ui_msg(UiMsg::Alarm(crate::AlarmUpdate {
            epoch,
            revision: 1,
            event: alarm.clone(),
        }));
        assert!(app.active_alarms.is_empty());
        assert_eq!(app.total_alarm_count, 0);
        assert!(app.alarm_history.is_empty());
        app.handle_ui_msg(UiMsg::Alarm(crate::AlarmUpdate {
            epoch,
            revision: 3,
            event: alarm,
        }));
        assert_eq!(app.active_alarms.len(), 1);
        assert_eq!(app.total_alarm_count, 1);
        app.handle_ui_msg(UiMsg::AlarmSnapshot(crate::AlarmSnapshot {
            epoch,
            revision: 2,
            alarms: vec![],
        }));
        assert_eq!(app.active_alarms.len(), 1);
    }

    #[test]
    fn snapshot_repairs_missing_raise_and_clear_without_counting_duplicates() {
        let mut app = app();
        let alarm = AlarmEvent {
            device_id: "a".into(),
            alarm_id: "high".into(),
            level: AlarmLevel::Critical,
            message: "high".into(),
            raised_at: std::time::SystemTime::now(),
            cleared: false,
        };
        app.handle_ui_msg(UiMsg::AlarmSnapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 1,
            alarms: vec![alarm.clone()],
        }));
        assert_eq!(app.active_alarms.len(), 1);
        let first_received_at = app.active_alarms.values().next().unwrap().received_at;
        app.handle_ui_msg(UiMsg::AlarmSnapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 1,
            alarms: vec![alarm],
        }));
        assert_eq!(
            app.active_alarms.values().next().unwrap().received_at,
            first_received_at
        );
        assert_eq!(app.total_alarm_count, 0);
        app.handle_ui_msg(UiMsg::AlarmSnapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 2,
            alarms: vec![],
        }));
        assert!(app.active_alarms.is_empty());
    }
    fn can_sent_sample(device: &str, sensor_id: usize, value: f64) -> TelemetryMsg {
        TelemetryMsg {
            sensor_id,
            ..sample(device, TelemetrySourceKind::CanSent, value)
        }
    }
    #[test]
    fn confirming_channel_alarm_hides_card_until_new_data_arrives() {
        let mut app = app();
        let alarm = AlarmEvent {
            device_id: "can://TC1016:ch1".to_string(),
            alarm_id: "can_signal_timeout_ch1_id002".to_string(),
            level: AlarmLevel::Critical,
            message: "timeout".to_string(),
            raised_at: std::time::SystemTime::now(),
            cleared: false,
        };
        let key = UiClientApp::alarm_key(&alarm);

        app.apply_alarm(crate::AlarmUpdate {
            epoch: uuid::Uuid::nil(),
            revision: 1,
            event: alarm.clone(),
        });
        app.dismiss_channel_alarms(1);

        assert!(!app.active_alarms.contains_key(&key));
        assert!(!app.acknowledged_alarms.contains(&key));
        assert!(app.dismissed_can_channels.contains(&1));
        assert_eq!(app.alarm_history.len(), 1);

        app.apply_alarm_snapshot(crate::AlarmSnapshot {
            epoch: uuid::Uuid::nil(),
            revision: 1,
            alarms: vec![alarm],
        });
        assert!(!app.active_alarms.contains_key(&key));
        assert!(app.dismissed_can_channels.contains(&1));

        app.handle_sample(can_sent_sample("can://TC1016:ch1", 0, 1.0));

        assert!(!app.dismissed_can_channels.contains(&1));
        assert!(app.can_channel_last_seen.contains_key(&1));
    }

    #[test]
    fn can_sent_channels_only_get_windows_for_their_own_signals() {
        let mut app = app();

        app.handle_sample(can_sent_sample("can://TC1016:ch0", 2, 20.0));
        app.handle_sample(can_sent_sample("can://TC1016:ch0", 3, 30.0));
        app.handle_sample(can_sent_sample("can://TC1016:ch0", 4, 40.0));
        app.handle_sample(can_sent_sample("can://TC1016:ch1", 0, 10.0));
        app.handle_sample(can_sent_sample("can://TC1016:ch1", 1, 11.0));
        app.handle_sample(can_sent_sample("can://TC1016:ch1", 1, 12.0));

        assert_eq!(app.dynamic_windows.len(), 5);
        assert_eq!(
            app.source_series
                .get(&("can://TC1016:ch0".to_string(), TestSignalView::Sent, 2))
                .and_then(|series| series.latest),
            Some(20.0)
        );
        assert_eq!(
            app.source_series
                .get(&("can://TC1016:ch1".to_string(), TestSignalView::Sent, 1))
                .and_then(|series| series.latest),
            Some(12.0)
        );
        assert_eq!(
            app.dynamic_windows
                .iter()
                .filter(|window| window.device_id.as_deref() == Some("can://TC1016:ch0"))
                .count(),
            3
        );
        assert_eq!(
            app.dynamic_windows
                .iter()
                .filter(|window| window.device_id.as_deref() == Some("can://TC1016:ch1"))
                .count(),
            2
        );
    }
}
