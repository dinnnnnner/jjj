#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SentCanError {
    pub error_type: u8,
    pub t1_error: bool,
    pub t2_error: bool,
    pub s_error: bool,
}

#[derive(Debug, PartialEq)]
pub struct SentCanData {
    pub values: Vec<(usize, f64)>,
    /// (part_id, status): 0 = T1, 1 = T2, 2 = S. Only parts present in this
    /// frame are included. The byte is the sender's evaluated fault bitmask.
    pub status: Vec<(usize, u8)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SentDiagnosticSource {
    T1,
    T2,
    S,
}

impl SentDiagnosticSource {
    pub const ALL: [Self; 3] = [Self::T1, Self::T2, Self::S];

    pub fn index(self) -> usize {
        match self {
            Self::T1 => 0,
            Self::T2 => 1,
            Self::S => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::T1 => "T1",
            Self::T2 => "T2",
            Self::S => "S",
        }
    }

    pub fn alarm_id(self) -> &'static str {
        match self {
            Self::T1 => "sent_diag_t1",
            Self::T2 => "sent_diag_t2",
            Self::S => "sent_diag_s",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SentCanDiagnostic {
    pub source: SentDiagnosticSource,
    pub code: u8,
}

impl SentCanDiagnostic {
    pub fn has_fault(self) -> bool {
        // Bit 7 selects the channel; it is not itself a fault flag.
        self.code & 0x7F != 0
    }

    pub fn channel(self) -> &'static str {
        if self.code & 0x80 == 0 { "A" } else { "B" }
    }

    pub fn common_code(self) -> u8 {
        (self.code >> 4) & 0x07
    }

    pub fn channel_code(self) -> u8 {
        self.code & 0x0F
    }

    pub fn common_error(self) -> &'static str {
        match self.common_code() {
            0 => "无共同错误",
            1 => "激励振幅过低 (ERR_LC_AMPL)",
            2 => "激励振荡频率超范围 (ERR_LC_FREQ)",
            3 => "感应信号短路 (ERR_IN_FAIL)",
            _ => "保留/未知共同错误",
        }
    }

    pub fn channel_error(self) -> &'static str {
        match self.channel_code() {
            0 => "无通道错误",
            1 => "AGC 增益过大 (ERR_GAIN_OVF)",
            2 => "转子（感应信号）幅值过低 (ERR_AROT_TOO_LOW)",
            3 => "残余偏移过高 (ERR_OFS_TOO_HIGH)",
            4 => "AGC 偏移补偿码超范围 (ERR_AGC_OFS_OOR)",
            5 => "系统误差过大 (ERR_SYS_ERR)",
            6 => "ADC 溢出 (ERR_ADC_CLP)",
            7 => "Range 超范围 (ERR_RNG_OOR)",
            _ => "保留/未知通道错误",
        }
    }
}

/// Byte 0 selects the source; byte 1 is the latest ID=0 short-serial data.
/// Require two bytes so 0x102 axis frames (four or more bytes) stay unambiguous.
pub fn decode_sent_diagnostic(
    is_tx: bool,
    identifier: u32,
    data: &[u8],
) -> Option<SentCanDiagnostic> {
    if is_tx || data.len() != 2 {
        return None;
    }
    let source = match (identifier, data[0]) {
        (0x102, 1) => SentDiagnosticSource::T1,
        (0x101, 2) => SentDiagnosticSource::T2,
        (0x101, 3) => SentDiagnosticSource::S,
        _ => return None,
    };
    Some(SentCanDiagnostic {
        source,
        code: data[1],
    })
}

/// Decode values and fault status together, selecting exactly one format by CAN ID.
/// IDs 0x001/0x002 carry raw SENT values and MCU-evaluated faults in byte 13.
pub fn decode_sent_data(is_tx: bool, identifier: u32, data: &[u8]) -> Option<SentCanData> {
    if is_tx || matches!(identifier, 0x101 | 0x102) {
        return None;
    }
    if identifier == 0x003 {
        if data.len() != 64 {
            return None;
        }
        return Some(SentCanData {
            values: read_sent_values(data)?.to_vec(),
            status: vec![(0, data[33]), (1, data[9]), (2, data[53])],
        });
    }
    if matches!(identifier, 1 | 2) {
        let payload = data.first_chunk::<16>()?;
        return match identifier {
            1 => decode_sent_1(payload),
            _ => decode_sent_2(payload),
        };
    }
    Some(SentCanData {
        values: read_sent_values(data)?.to_vec(),
        status: Vec::new(),
    })
}

fn read_sent_values(data: &[u8]) -> Option<[(usize, f64); 5]> {
    Some([
        (0, read_f32_le(data, 25)? as f64), // T1 angle
        (1, read_f32_le(data, 29)? as f64), // T1 torque
        (2, read_f32_le(data, 1)? as f64),  // T2 angle
        (3, read_f32_le(data, 5)? as f64),  // T2 torque
        (4, read_f32_le(data, 49)? as f64), // S angle
    ])
}

fn decode_sent_1(data: &[u8; 16]) -> Option<SentCanData> {
    match data[0] {
        2 if data[2] & 0x02 != 0 => {
            let t2_angle = read_u16_le(data, 6)?;
            let t2_torque = read_u16_le(data, 8)?;

            let angle = (2047.0 - t2_angle as f64) * 10.0 / 1023.0;
            let torque = (4095.0 / 2.0 - t2_torque as f64) * 12.0 / 4079.0;

            Some(SentCanData {
                values: vec![(2, angle), (3, torque)],
                status: vec![(1, data[13])],
            })
        }
        1 if data[2] & 0x01 != 0 => {
            let s = read_u16_le(data, 4)?;
            let value = (s as f64 - 4089.0 / 2.0) * 296.0 / 4087.0;

            Some(SentCanData {
                values: vec![(4, value)],
                status: vec![(2, data[13])],
            })
        }
        _ => None,
    }
}

fn decode_sent_2(data: &[u8; 16]) -> Option<SentCanData> {
    if data[0] != 1 || data[2] & 0x01 == 0 {
        return None;
    }
    let t1_angle = read_u16_le(data, 6)?;
    let t1_torque = read_u16_le(data, 8)?;

    let t1_angle_f64 = (-2047.0 + t1_angle as f64) * 10.0 / 1023.0;
    let t1_torque_f64 = (-4095.0 / 2.0 + t1_torque as f64) * 12.0 / 4079.0;

    Some(SentCanData {
        values: vec![(0, t1_angle_f64), (1, t1_torque_f64)],
        status: vec![(0, data[13])],
    })
}

pub fn decode_sent_error(is_tx: bool, identifier: u32, data: &[u8]) -> Option<SentCanError> {
    if is_tx || identifier != 3 {
        return None;
    }
    // The full 0x003 layout is handled by decode_sent_data, not this legacy decoder.
    if !(4..=8).contains(&data.len()) {
        return None;
    }
    Some(SentCanError {
        error_type: data[0],
        t1_error: data[1] != 0,
        t2_error: data[2] != 0,
        s_error: data[3] != 0,
    })
}

pub fn decode_axis_sample(identifier: u32, data: &[u8]) -> Option<(usize, f64)> {
    let sensor_id = match identifier {
        0x100 => 0,
        0x102 => 1,
        0x104 => 2,
        _ => return None,
    };
    if data.len() < 4 {
        return None;
    }

    let raw = i32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    Some((sensor_id, raw as f64))
}

pub fn decode_self_test_response(
    is_tx: bool,
    identifier: u32,
    data: &[u8],
) -> Option<(bool, bool, bool)> {
    if is_tx || identifier != 0x123 {
        return None;
    }
    if data.len() < 3 {
        return None;
    }
    Some((data[0] == 1, data[1] == 1, data[2] == 1))
}

fn read_f32_le(data: &[u8], offset: usize) -> Option<f32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(f32::from_le_bytes(bytes))
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_frames_map_sources_and_validate_the_two_byte_layout() {
        for (identifier, source, expected) in [
            (0x102, 1, SentDiagnosticSource::T1),
            (0x101, 2, SentDiagnosticSource::T2),
            (0x101, 3, SentDiagnosticSource::S),
        ] {
            let data = [source, 0xA6];
            let decoded = decode_sent_diagnostic(false, identifier, &data).unwrap();
            assert_eq!(decoded.source, expected);
            assert_eq!(decoded.code, 0xA6);
            assert!(decode_sent_diagnostic(true, identifier, &data).is_none());
            assert!(decode_sent_data(false, identifier, &data).is_none());
            assert!(decode_axis_sample(identifier, &data).is_none());
            for len in [0, 1, 3, 4, 8, 64] {
                let mut padded = [0; 64];
                padded[..2].copy_from_slice(&data);
                assert!(decode_sent_diagnostic(false, identifier, &padded[..len]).is_none());
                assert!(decode_sent_data(false, identifier, &padded[..len]).is_none());
            }
        }
        for (identifier, source) in [
            (0x102, 0),
            (0x102, 2),
            (0x102, 3),
            (0x101, 0),
            (0x101, 1),
            (0x101, 4),
            (0x100, 1),
            (0x003, 1),
        ] {
            assert!(decode_sent_diagnostic(false, identifier, &[source, 1]).is_none());
        }
    }

    #[test]
    fn diagnostic_codes_decode_channel_common_and_channel_errors() {
        let diagnostic = |code| SentCanDiagnostic {
            source: SentDiagnosticSource::T1,
            code,
        };
        for code in [0x00, 0x80] {
            assert!(!diagnostic(code).has_fault());
            assert_eq!(diagnostic(code).common_error(), "无共同错误");
            assert_eq!(diagnostic(code).channel_error(), "无通道错误");
        }
        for (code, symbol) in [
            (0x10, "ERR_LC_AMPL"),
            (0x20, "ERR_LC_FREQ"),
            (0x30, "ERR_IN_FAIL"),
        ] {
            let a = diagnostic(code);
            let b = diagnostic(code | 0x80);
            assert!(a.has_fault());
            assert_eq!(a.channel(), "A");
            assert_eq!(b.channel(), "B");
            assert!(a.common_error().contains(symbol));
            assert_eq!(a.common_error(), b.common_error());
            assert_eq!(a.channel_code(), 0);
        }
        for (code, symbol) in [
            (1, "ERR_GAIN_OVF"),
            (2, "ERR_AROT_TOO_LOW"),
            (3, "ERR_OFS_TOO_HIGH"),
            (4, "ERR_AGC_OFS_OOR"),
            (5, "ERR_SYS_ERR"),
            (6, "ERR_ADC_CLP"),
            (7, "ERR_RNG_OOR"),
        ] {
            let decoded = diagnostic(code | 0xA0);
            assert_eq!(decoded.channel(), "B");
            assert_eq!(decoded.common_code(), 2);
            assert!(decoded.channel_error().contains(symbol));
        }
        let unknown = diagnostic(0xFF);
        assert!(unknown.has_fault());
        assert_eq!(unknown.common_code(), 7);
        assert_eq!(unknown.channel_code(), 15);
        assert!(unknown.common_error().contains("未知"));
        assert!(unknown.channel_error().contains("未知"));
    }

    #[test]
    fn full_sent_frame_uses_float_layout_and_independent_status_bytes() {
        let mut data = [0u8; 64];
        for (offset, value) in [(25, 1.25_f32), (29, -2.5), (1, 3.75), (5, -4.5), (49, 5.5)] {
            data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        data[9] = 2;
        data[33] = 128;
        data[53] = 255;
        // Reserved fields and the preserved tail must not become samples.
        data[10..25].fill(0xFF);
        data[34..49].fill(0xFF);
        data[54..64].fill(0xFF);
        for counter in [0, 1, 2, 255] {
            data[0] = counter;
            let decoded = decode_sent_data(false, 0x003, &data).unwrap();
            assert_eq!(
                decoded.values,
                vec![(0, 1.25), (1, -2.5), (2, 3.75), (3, -4.5), (4, 5.5)],
            );
            assert_eq!(decoded.status, vec![(0, 128), (1, 2), (2, 255)]);
        }
        assert!(decode_sent_data(true, 0x003, &data).is_none());
        for id in [0, 0x100] {
            assert!(
                decode_sent_data(false, id, &data).is_none_or(|decoded| decoded.status.is_empty())
            );
        }
        for len in 0..64 {
            assert!(decode_sent_data(false, 0x003, &data[..len]).is_none());
        }
    }

    #[test]
    fn realtime_frames_select_the_triggering_channel_and_mcu_fault_byte() {
        let mut data = [0u8; 64];
        data[2] = 3; // All cached channels are valid, but only the trigger is published.
        data[4..6].copy_from_slice(&0x1234_u16.to_le_bytes());
        data[6..8].copy_from_slice(&3070_u16.to_le_bytes());
        data[12] = 0x0F; // Raw SENT status must not be used as the fault mask.
        data[33] = 0xFF;
        data[53] = 0xFF;
        for len in [16, 64] {
            for (id, source, values, part) in [
                (2, 1, vec![(0, 10.0), (1, -6.023535180191224)], 0),
                (1, 1, vec![(4, 189.42696354294102)], 2),
                (1, 2, vec![(2, -10.0), (3, 6.023535180191224)], 1),
            ] {
                data[0] = source;
                for code in [0, 1, 2, 3, 0x80, 0xFF] {
                    data[13] = code;
                    let decoded = decode_sent_data(false, id, &data[..len]).unwrap();
                    assert_eq!(decoded.values, values);
                    assert_eq!(decoded.status, vec![(part, code)]);
                }
            }
        }
        let decoded = decode_sent_data(false, 0x200, &data).unwrap();
        assert_eq!(decoded.values, read_sent_values(&data).unwrap());
        assert!(decoded.status.is_empty());
    }

    #[test]
    fn realtime_frames_reject_short_tx_unknown_sources_and_invalid_trigger_data() {
        let mut data = [0u8; 16];
        for (id, source, valid_bit) in [(2, 1, 1), (1, 1, 1), (1, 2, 2)] {
            data[0] = source;
            data[2] = valid_bit;
            for len in 0..16 {
                assert!(decode_sent_data(false, id, &data[..len]).is_none());
            }
            assert!(decode_sent_data(true, id, &data).is_none());
            // A valid cached sibling cannot validate the triggering channel.
            for flags in [0, valid_bit ^ 3, 0xFC] {
                data[2] = flags;
                assert!(decode_sent_data(false, id, &data).is_none());
            }
            data[2] = 3;
            for unknown in [0, 3, 255] {
                data[0] = unknown;
                assert!(decode_sent_data(false, id, &data).is_none());
            }
        }
        data[0] = 2;
        assert!(decode_sent_data(false, 2, &data).is_none());
    }

    #[test]
    fn realtime_metadata_and_raw_status_do_not_change_values_or_faults() {
        let mut data = [0u8; 16];
        for (id, source) in [(2, 1), (1, 1), (1, 2)] {
            data[0] = source;
            data[2] = 3;
            data[13] = 1;
            let expected = decode_sent_data(false, id, &data).unwrap();
            for byte in [1, 3, 10, 11, 12, 14, 15] {
                data[byte] = 0xFF;
                assert_eq!(decode_sent_data(false, id, &data).unwrap(), expected);
            }
        }
    }

    #[test]
    fn axis_sample_reads_big_endian_i32() {
        let data = 123_i32.to_be_bytes();
        assert_eq!(decode_axis_sample(0x102, &data), Some((1, 123.0)));
    }

    #[test]
    fn sent_error_ignores_tx_frames() {
        assert!(decode_sent_error(true, 3, &[1, 1, 0, 0]).is_none());
        let error = decode_sent_error(false, 3, &[2, 1, 0, 1]).unwrap();
        assert_eq!(error.error_type, 2);
        assert!(error.t1_error);
        assert!(!error.t2_error);
        assert!(error.s_error);
        let mut data = [0u8; 64];
        data[..4].copy_from_slice(&[2, 1, 0, 1]);
        assert!(decode_sent_error(false, 3, &data).is_none());
        assert!(decode_sent_error(false, 3, &data[..48]).is_none());
        assert!(decode_sent_error(false, 3, &data[..8]).is_some());
    }
}
