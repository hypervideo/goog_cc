use crate::api::{
    transport::PacketResult,
    units::{DataRate, DataSize, TimeDelta},
};

/// Not in libwebrtc: tells a link that carries less than small streams can use
/// ([`StreamsConfig::app_limited_demand`](crate::transport::StreamsConfig::app_limited_demand)) from a delay spike.
///
/// Even small streams send some packets close together, such as a video frame and the audio behind it. When they wait
/// behind a queue, the gap between two arrivals is the time that the link needs for the second. A delay spike of a fast
/// link holds them up together, so they still arrive at many times the demand.
///
/// A slow link can go undetected, and the hold of the cuts then lasts its full time: a radio or a strong jitter can
/// bunch the packets up, and a sender can space them all too far apart to test the link.
pub struct SlowLinkDetector {
    previous: Option<PacketResult>,
    /// The shortest way to the receiver, which includes the difference between the two clocks.
    min_delay: TimeDelta,
    packets: usize,
    size: DataSize,
    time: TimeDelta,
}

impl Default for SlowLinkDetector {
    fn default() -> Self {
        Self {
            previous: None,
            min_delay: TimeDelta::plus_infinity(),
            packets: 0,
            size: DataSize::zero(),
            time: TimeDelta::zero(),
        }
    }
}

impl SlowLinkDetector {
    /// A packet tests the link when it leaves at this many times the demand or faster,
    const MIN_SEND_RATE_FACTOR: i64 = 4;
    /// and the packet before it waited this long, so that the link was busy.
    const MIN_WAIT: TimeDelta = TimeDelta::from_millis(10);
    /// How many of these packets give a rate.
    ///
    /// With 10 of them, or with twice the demand above, a jitter of 5 ms on a fast link could look like a slow link.
    const PACKETS: usize = 20;

    /// Takes the next packet in the order of arrival, and returns whether the last ones arrived at less than `demand`.
    pub fn on_packet(&mut self, packet: &PacketResult, demand: DataRate) -> bool {
        let Some(previous) = self.previous.replace(*packet) else {
            return false;
        };
        let send_gap = packet.sent_packet.send_time - previous.sent_packet.send_time;
        let arrival_gap = packet.receive_time - previous.receive_time;
        let previous_delay = previous.receive_time - previous.sent_packet.send_time;
        // The minimum rises by 1 ms per second, as the two clocks can drift apart.
        self.min_delay = previous_delay.min(self.min_delay + arrival_gap / 1_000);

        if demand.is_zero() || previous_delay - self.min_delay < Self::MIN_WAIT {
            // There is no demand to compare with, or the queue is gone. The next one starts a new count.
            self.clear();
            return false;
        }
        let size = packet.sent_packet.size;
        // Packets can arrive out of order, and so can their feedback.
        if send_gap < TimeDelta::zero()
            || arrival_gap < TimeDelta::zero()
            || size < demand * send_gap * Self::MIN_SEND_RATE_FACTOR
        {
            return false;
        }
        self.packets += 1;
        self.size += size;
        self.time += arrival_gap;
        if self.packets < Self::PACKETS {
            return false;
        }
        let is_slow = self.size < demand * self.time;
        self.clear();
        is_slow
    }

    fn clear(&mut self) {
        self.packets = 0;
        self.size = DataSize::zero();
        self.time = TimeDelta::zero();
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::api::{transport::SentPacket, units::Timestamp};

    const DEMAND: DataRate = DataRate::from_kilobits_per_sec(200);

    fn packet(sent_ms: i64, received_ms: i64) -> PacketResult {
        PacketResult {
            sent_packet: SentPacket {
                send_time: Timestamp::from_millis(sent_ms),
                size: DataSize::from_bytes(500),
                ..Default::default()
            },
            receive_time: Timestamp::from_millis(received_ms),
            ..Default::default()
        }
    }

    /// Whether a call finds a slow link that sends 160 kbit/s and could use 200 kbit/s: 150 bytes of speech every 20 ms,
    /// and 500 bytes of video every 40 ms, 1 ms behind speech. The link has a rate for what is sent at a time in ms, and
    /// it holds that up by `delay` ms.
    fn finds_slow_link(
        link: impl Fn(f64) -> DataRate,
        delay: impl Fn(f64) -> f64,
        seconds: i64,
    ) -> bool {
        let mut detector = SlowLinkDetector::default();
        let mut link_free = Timestamp::zero();
        let mut arrived = Timestamp::zero();
        let packets =
            (0..seconds * 25).flat_map(|i| [(40 * i, 150), (40 * i + 1, 500), (40 * i + 20, 150)]);
        packets.fold(false, |found, (sent_ms, bytes)| {
            let send_time = Timestamp::from_millis(sent_ms);
            let size = DataSize::from_bytes(bytes);
            link_free = link_free.max(send_time) + size / link(sent_ms as f64);
            let delay = TimeDelta::from_micros((delay(sent_ms as f64) * 1_000.0) as i64);
            arrived = arrived.max(link_free + delay);
            let packet = PacketResult {
                sent_packet: SentPacket {
                    send_time,
                    size,
                    ..Default::default()
                },
                receive_time: arrived,
                ..Default::default()
            };
            detector.on_packet(&packet, DEMAND) || found
        })
    }

    #[test]
    fn finds_a_slow_link_and_no_delay_spike() {
        let fast = |_| DataRate::from_kilobits_per_sec(50_000);
        // The delay rises by 400 ms in each second.
        let spikes = |ms: f64| 0.4 * (ms % 1_000.0);
        assert!(!finds_slow_link(fast, spikes, 10));

        // The link stops for 300 ms, often between a speech packet and the video behind it, and the receiver's clock
        // runs 100 ppm too fast.
        let freezes = |ms: f64| {
            let ms_in_cycle = ms % 400.0;
            let frozen = ms_in_cycle > 0.5 && ms_in_cycle < 300.5;
            f64::from(frozen) * (300.5 - ms_in_cycle) + ms * 1e-4
        };
        assert!(!finds_slow_link(fast, freezes, 300));

        // The spikes before do not hide that the link then gets slow.
        let gets_slow =
            |ms| DataRate::from_kilobits_per_sec(if ms < 10_000.0 { 50_000 } else { 120 });
        let spikes_before = |ms| if ms < 10_000.0 { spikes(ms) } else { 0.0 };
        assert!(finds_slow_link(gets_slow, spikes_before, 13));
    }

    #[test]
    fn takes_packets_and_feedback_out_of_order() {
        let mut detector = SlowLinkDetector::default();
        detector.on_packet(&packet(0, 0), DEMAND);
        detector.on_packet(&packet(100, 150), DEMAND);
        // This one left before the one that arrived before it.
        assert!(!detector.on_packet(&packet(50, 200), DEMAND));
        // Feedback in the reverse order takes the arrival times back.
        for received_ms in (150..200).rev() {
            assert!(!detector.on_packet(&packet(100, received_ms), DEMAND));
        }
    }

    #[test]
    fn each_queue_has_its_own_count() {
        let mut detector = SlowLinkDetector::default();
        detector.on_packet(&packet(0, 0), DEMAND);
        // The link is slow for fewer packets than a rate needs,
        for ms in (50..800).step_by(50) {
            assert!(!detector.on_packet(&packet(ms, ms + 50), DEMAND));
            assert!(!detector.on_packet(&packet(ms, ms + 90), DEMAND));
        }
        // the queue goes,
        assert!(!detector.on_packet(&packet(900, 900), DEMAND));
        assert!(!detector.on_packet(&packet(950, 950), DEMAND));
        // and a delay spike of a fast link follows.
        for ms in (1_000..1_300).step_by(50) {
            assert!(!detector.on_packet(&packet(ms, ms + 50), DEMAND));
            assert!(!detector.on_packet(&packet(ms, ms + 50), DEMAND));
        }
    }

    #[test]
    fn counts_nothing_without_a_demand() {
        let mut detector = SlowLinkDetector::default();
        detector.on_packet(&packet(0, 0), DataRate::zero());
        // In a delay spike of a fast link, the packets are as far apart as the streams send them.
        for ms in (50..=1_000).step_by(50) {
            assert!(!detector.on_packet(&packet(ms, ms + 100), DataRate::zero()));
        }
        // The demand comes during the spike.
        assert!(!detector.on_packet(&packet(1_050, 1_150), DEMAND));
        assert!(!detector.on_packet(&packet(1_050, 1_150), DEMAND));
    }

    #[test]
    fn one_freeze_within_a_queue_is_no_slow_link() {
        // Two packets leave together every 50 ms and wait. The gap between their arrivals is given for each pair.
        let finds_slow_link = |gap_ms: fn(i64) -> i64| {
            let mut detector = SlowLinkDetector::default();
            detector.on_packet(&packet(0, 0), DEMAND);
            (1..=20).fold(false, |found, i| {
                let ms = 50 * i;
                detector.on_packet(&packet(ms, ms + 50), DEMAND);
                detector.on_packet(&packet(ms, ms + 50 + gap_ms(i)), DEMAND) || found
            })
        };
        // 20 packets take 400 ms at the demand.
        assert!(!finds_slow_link(|i| if i == 10 { 300 } else { 0 }));
        assert!(finds_slow_link(|_| 30));
    }
}
