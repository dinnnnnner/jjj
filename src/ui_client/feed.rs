use super::messages::FeedMsg;
use crate::UiMsg;
use demo2::feed::{MAX_FEED_FRAME_LEN, decode_feed_msg};
use std::io::{self, BufReader, Read};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

#[derive(Default)]
pub struct FeedStats {
    pub dropped_messages: AtomicU64,
    pub decode_errors: AtomicU64,
}

fn send_feed_msg(tx: &SyncSender<UiMsg>, stats: &FeedStats, msg: FeedMsg) -> bool {
    let ui_msg = match msg {
        FeedMsg::Telemetry(msg) => UiMsg::Sample(msg),
        FeedMsg::Alarm(alarm) => UiMsg::Alarm(alarm),
        FeedMsg::Status(status) => UiMsg::Status(status),
        FeedMsg::AlarmSnapshot(alarms) => UiMsg::AlarmSnapshot(alarms),
    };
    try_send_ui_msg(tx, stats, ui_msg)
}

fn try_send_ui_msg(tx: &SyncSender<UiMsg>, stats: &FeedStats, msg: UiMsg) -> bool {
    // Keep the bounded queue, but never discard authoritative alarm state.
    if matches!(msg, UiMsg::AlarmSnapshot(_)) {
        return tx.send(msg).is_ok();
    }
    match tx.try_send(msg) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            stats.dropped_messages.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(TrySendError::Disconnected(_)) => false,
    }
}

fn read_feed_frame(reader: &mut BufReader<TcpStream>) -> io::Result<Vec<u8>> {
    let mut len_buf = [0_u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FEED_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "feed frame too large",
        ));
    }

    let mut frame = vec![0_u8; len];
    reader.read_exact(&mut frame)?;
    Ok(frame)
}

fn decode_and_send_frame(frame: &[u8], tx: &SyncSender<UiMsg>, stats: &FeedStats) -> bool {
    match decode_feed_msg(frame) {
        Ok(msg) => send_feed_msg(tx, stats, msg),
        Err(_) => {
            stats.decode_errors.fetch_add(1, Ordering::Relaxed);
            try_send_ui_msg(tx, stats, UiMsg::Status("feed decode error".to_string()))
        }
    }
}

pub fn resilient_feed_thread(feed_addr: String, tx: SyncSender<UiMsg>, stats: Arc<FeedStats>) {
    loop {
        let stream = match TcpStream::connect(&feed_addr) {
            Ok(s) => s,
            Err(err) => {
                if !try_send_ui_msg(
                    &tx,
                    &stats,
                    UiMsg::Status(format!("waiting for collector: {err}")),
                ) {
                    return;
                }
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };

        if !try_send_ui_msg(
            &tx,
            &stats,
            UiMsg::Status(format!("connected to collector feed: {feed_addr}")),
        ) {
            return;
        }
        let mut reader = BufReader::new(stream);

        loop {
            let frame = match read_feed_frame(&mut reader) {
                Ok(frame) => frame,
                Err(_) => {
                    if !try_send_ui_msg(
                        &tx,
                        &stats,
                        UiMsg::Status("collector feed disconnected, reconnecting".to_string()),
                    ) {
                        return;
                    }
                    break;
                }
            };

            if !decode_and_send_frame(&frame, &tx, &stats) {
                return;
            }
        }

        thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "observes the running collector feed; set DEMO2_PROBE_SECONDS if needed"]
    fn live_feed_timing_probe() {
        use std::collections::HashMap;
        use std::time::{Instant, SystemTime, UNIX_EPOCH};
        let address =
            std::env::var("DEMO2_UI_FEED_ADDR").unwrap_or_else(|_| "127.0.0.1:19011".into());
        let seconds = std::env::var("DEMO2_PROBE_SECONDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(15);
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let started = Instant::now();
        let mut streams: HashMap<(String, usize), (u64, Instant, Vec<f64>, Vec<f64>)> =
            HashMap::new();
        while started.elapsed() < Duration::from_secs(seconds) {
            // A timeout may occur partway through a frame, so stop rather than
            // attempting to resume at a guessed frame boundary.
            let Ok(frame) = read_feed_frame(&mut reader) else {
                break;
            };
            if let Ok(FeedMsg::Telemetry(sample)) = decode_feed_msg(&frame) {
                let now = Instant::now();
                let age = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64
                    - sample.captured_at_ms;
                let entry = streams
                    .entry((sample.device_id, sample.sensor_id))
                    .or_insert_with(|| (0, now, Vec::new(), Vec::new()));
                if entry.0 > 0 {
                    entry
                        .2
                        .push(now.duration_since(entry.1).as_secs_f64() * 1000.0);
                }
                entry.0 += 1;
                entry.1 = now;
                entry.3.push(age.max(0) as f64);
            }
        }
        let elapsed = started.elapsed().as_secs_f64();
        let mut streams = streams.into_iter().collect::<Vec<_>>();
        streams.sort_by(|a, b| a.0.cmp(&b.0));
        for ((device, channel), (count, _, mut gaps, mut ages)) in streams {
            gaps.sort_by(f64::total_cmp);
            ages.sort_by(f64::total_cmp);
            let percentile = |items: &[f64], percent: usize| {
                items
                    .get((items.len().saturating_sub(1) * percent) / 100)
                    .copied()
                    .unwrap_or(0.0)
            };
            eprintln!(
                "{device} sid={channel}: count={count}, rate={:.1}/s, receive_gap_p95={:.3}ms max={:.3}ms, capture_to_probe_p95={:.1}ms max={:.1}ms",
                count as f64 / elapsed,
                percentile(&gaps, 95),
                percentile(&gaps, 100),
                percentile(&ages, 95),
                percentile(&ages, 100)
            );
        }
        eprintln!(
            "probe duration={elapsed:.3}s (includes time before/after the sender; not UI queue latency)"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "requires Windows socket I/O unsupported by Miri")]
    fn disconnected_ui_stops_collector_retry_loop() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        drop(rx);
        let (finished, done) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            resilient_feed_thread("127.0.0.1:0".into(), tx, Arc::default());
            let _ = finished.send(());
        });
        done.recv_timeout(Duration::from_secs(5))
            .expect("feed thread kept reconnecting after UI closed");
        worker.join().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "requires Windows socket I/O unsupported by Miri")]
    fn disconnected_ui_closes_a_new_feed_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        drop(rx);
        let worker = thread::spawn(move || resilient_feed_thread(address, tx, Arc::default()));
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert_eq!(
            peer.read(&mut [0; 1]).expect("feed socket was not closed"),
            0
        );
        worker.join().unwrap();
    }
    #[test]
    fn full_queue_drops_telemetry_but_delivers_alarm_snapshot() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let stats = FeedStats::default();
        tx.send(UiMsg::Status("occupied".into())).unwrap();
        assert!(try_send_ui_msg(
            &tx,
            &stats,
            UiMsg::Status("droppable".into())
        ));
        assert_eq!(stats.dropped_messages.load(Ordering::Relaxed), 1);
        let producer = thread::spawn(move || {
            try_send_ui_msg(
                &tx,
                &stats,
                UiMsg::AlarmSnapshot(crate::AlarmSnapshot {
                    epoch: uuid::Uuid::nil(),
                    revision: 1,
                    alarms: vec![],
                }),
            )
        });
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            UiMsg::Status(_)
        ));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            UiMsg::AlarmSnapshot(_)
        ));
        assert!(producer.join().unwrap());
    }
}
