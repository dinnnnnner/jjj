#[derive(Clone, Copy, Debug)]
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

/// Decode values and fault status together, selecting exactly one format by CAN ID.
/// IDs 0x001/0x002 carry raw SENT values and MCU-evaluated faults in byte 13.
pub fn decode_sent_data(is_tx: bool, identifier: u32, data: &[u8]) -> Option<SentCanData> {
    if is_tx {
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
    if identifier == 1 {
        return decode_sent_1(data);
    }
    if identifier == 2 {
        return decode_sent_2(data);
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

fn decode_sent_1(data: &[u8]) -> Option<SentCanData> {
    // Require the complete 16-byte realtime layout, including reserved bytes.
    if data.len() < 16 {
        return None;
    }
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

fn decode_sent_2(data: &[u8]) -> Option<SentCanData> {
    if data.len() < 16 || data[0] != 1 || data[2] & 0x01 == 0 {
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
