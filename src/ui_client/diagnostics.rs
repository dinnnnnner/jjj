use crate::*;
use demo2::protocol::can_data::{SentCanDiagnostic, SentDiagnosticSource};

impl UiClientApp {
    pub(crate) fn sent_diagnostic_alarms(
        &self,
        source: SentDiagnosticSource,
    ) -> Vec<&AlarmViewItem> {
        let mut alarms: Vec<_> = self
            .active_alarms
            .values()
            .filter(|item| item.event.alarm_id == source.alarm_id())
            .collect();
        alarms.sort_by(|a, b| a.event.device_id.cmp(&b.event.device_id));
        alarms
    }

    pub(crate) fn sent_diagnostic_details(event: &AlarmEvent) -> Option<SentCanDiagnostic> {
        let source = SentDiagnosticSource::ALL
            .into_iter()
            .find(|source| event.alarm_id == source.alarm_id())?;
        let code = event
            .message
            .split(|c: char| c.is_whitespace() || c == ',')
            .find_map(|token| token.strip_prefix("raw=0x"))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())?;
        Some(SentCanDiagnostic { source, code })
    }

    pub(crate) fn draw_sent_diagnostics(&self, ctx: &egui::Context) {
        if self.selected_view != TestSignalView::Sent {
            return;
        }
        egui::Window::new("SENT 诊断")
            .order(egui::Order::Foreground)
            .default_pos(egui::pos2(940.0, 220.0))
            .default_width(540.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.label("短串行诊断 · 消息 ID 0");
                ui.small("显示最近诊断的活动告警；无活动告警不代表已收到诊断帧。");
                egui::ScrollArea::vertical()
                    .max_height(420.0)
                    .show(ui, |ui| {
                        for source in SentDiagnosticSource::ALL {
                            let alarms = self.sent_diagnostic_alarms(source);
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.strong(source.label());
                                if alarms.is_empty() {
                                    ui.weak("无活动诊断告警");
                                } else {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(220, 64, 52),
                                        format!("故障 · {} 个 CAN 通道", alarms.len()),
                                    );
                                }
                            });
                            for item in alarms {
                                egui::Frame::group(ui.style()).show(ui, |ui| {
                                    ui.label(&item.event.device_id);
                                    if let Some(diagnostic) =
                                        Self::sent_diagnostic_details(&item.event)
                                    {
                                        ui.horizontal(|ui| {
                                            ui.monospace(format!("0x{:02X}", diagnostic.code));
                                            ui.label(format!(
                                                "故障通道 {}（bit 7）",
                                                diagnostic.channel()
                                            ));
                                        });
                                        ui.label(format!(
                                            "共同错误 [6:4] = 0x{:X}：{}",
                                            diagnostic.common_code(),
                                            diagnostic.common_error()
                                        ));
                                        ui.label(format!(
                                            "通道错误 [3:0] = 0x{:X}：{}",
                                            diagnostic.channel_code(),
                                            diagnostic.channel_error()
                                        ));
                                    } else {
                                        // Keep snapshot/history alarms visible if their message
                                        // came from a different collector message format.
                                        ui.label(&item.event.message);
                                    }
                                });
                            }
                        }
                    });
                ui.separator();
                
            });
    }
}
