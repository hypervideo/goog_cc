/*
 *  Copyright (c) 2016 The WebRTC project authors. All Rights Reserved.
 *
 *  Use of this source code is governed by a BSD-style license
 *  that can be found in the LICENSE file in the root of the source
 *  tree. An additional intellectual property rights grant can be found
 *  in the file PATENTS.  All contributing project authors may
 *  be found in the AUTHORS file in the root of the source tree.
 */

use std::{collections::VecDeque, sync::Arc};

use crate::{
    api::{
        rtc_event_log::{
            RtcEvent, RtcEventBweUpdateDelayBased, RtcEventLog, RtcEventOveruseDrainCheck,
        },
        transport::{BandwidthUsage, NetworkStateEstimate, PacketResult, TransportPacketsFeedback},
        units::{DataRate, DataSize, TimeDelta, Timestamp},
    },
    experiments::FieldTrials,
    remote_bitrate_estimator::{AimdRateControl, RateControlInput},
    DelayIncreaseDetectorInterface, InterArrivalDelta, TrendlineEstimator,
    TrendlineEstimatorSettings,
};

// WebRTC-Bwe-SeparateAudioPackets
#[derive(Clone, Debug)]
pub struct BweSeparateAudioPacketsSettings {
    pub enabled: bool,
    pub packet_threshold: i64,
    pub time_threshold: TimeDelta,
}

impl Default for BweSeparateAudioPacketsSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            packet_threshold: 10,
            time_threshold: TimeDelta::from_seconds(1),
        }
    }
}

/// Not in libwebrtc: hyper.video's check that a delay rise is a queue that we built before the estimate drops.
///
/// A queue that our own sending built stays until we send less. A delay spike from the path, such as a radio or Wi-Fi
/// link that holds packets back for a moment, or another flow's burst, drains by itself. So when the delay detector
/// reports overuse, the estimate holds for up to `max_wait` to see whether the delay falls back to where it was
/// before the rise. It drops only if the delay does not fall back.
///
/// The wait starts once the delay is more than `tolerance` above where it was before the rise. Until then the estimate
/// holds too, since a rise within the tolerance counts as no queue. So after a slow rise, the cut can come later than
/// `max_wait` after the detector first reported overuse. While the estimate holds, it takes no probe result either.
///
/// lessismore: the check reads the delay of every packet alike, so it assumes that all packets wait in the same queues.
/// A packet that overtakes the queue, such as audio with a higher Wi-Fi priority than queued video, reads as a fallen
/// delay and can end a wait without a cut. Even one such packet can delay the cut by more than `max_wait`, the further
/// ahead it was sent, the more. Traffic that keeps overtaking can keep the estimate from dropping for as long as the
/// overload lasts. hyper.video sends audio and video in one flow without priority marks. Revisit when some of the
/// packets get a priority mark or a path of their own.
#[derive(Clone, Debug)]
pub struct OveruseDrainCheckSettings {
    /// How long an overuse may wait for the delay to fall back. `None` drops the estimate at once, as libwebrtc does.
    ///
    /// Use at least 200 ms. AIMD cuts at most once per round trip, capped at 200 ms, counted from its last change
    /// before the wait. lessismore: a shorter wait can end before AIMD allows the cut. If the detector has calmed down
    /// by then, the estimate stays, though the wait logs a cut. Revisit when a setting below 200 ms is needed.
    pub max_wait: Option<TimeDelta>,
    /// How close the one-way delay of the latest feedback must come to the delay before the rise to count as fallen
    /// back.
    pub tolerance: TimeDelta,
}

impl Default for OveruseDrainCheckSettings {
    fn default() -> Self {
        Self {
            max_wait: None,
            tolerance: TimeDelta::from_millis(10),
        }
    }
}

/// The one-way delays (receive time minus send time, clock offset included) of the packets in one feedback, or in
/// several when feedback without detector samples was merged into it.
#[derive(Clone, Copy)]
struct FeedbackDelays {
    newest_send_time: Timestamp,
    /// The delay of the newest packet, where the delay stands now.
    newest: TimeDelta,
    /// The smallest delay.
    min: TimeDelta,
    /// The samples that the feedback gave the delay detector.
    detector_samples: usize,
}

/// Where the drain check stands in the detector's current overuse.
#[derive(Clone, Copy)]
enum DrainCheckState {
    /// No overuse waits.
    Idle,
    /// An overuse waits for the delay to fall back, and the estimate holds.
    Waiting(PendingOveruse),
    /// The rest of this overuse acts as in libwebrtc, where AIMD paces the cuts: a wait ended with a cut, or the
    /// overuse started before the history reached back far enough to judge it.
    Cut,
}

/// An overuse that waits for the delay to fall back.
#[derive(Clone, Copy)]
struct PendingOveruse {
    since: Timestamp,
    /// The newest send time of the feedback that started the wait. Its earlier packets can be from before the rise, so
    /// only later feedback can show that the delay fell back.
    newest_send_time: Timestamp,
    /// The smallest one-way delay in the history before the overuse.
    delay_before: TimeDelta,
}

pub struct DelayBasedBweResult {
    pub updated: bool,
    pub probe: bool,
    pub target_bitrate: DataRate,
    pub recovered_from_overuse: bool,
    pub delay_detector_state: BandwidthUsage,
}

impl Default for DelayBasedBweResult {
    fn default() -> Self {
        Self {
            updated: false,
            probe: false,
            target_bitrate: DataRate::zero(),
            recovered_from_overuse: false,
            delay_detector_state: BandwidthUsage::Normal,
        }
    }
}

enum DelayDetector {
    Video,
    Audio,
}

pub struct DelayBasedBwe {
    event_log: Arc<dyn RtcEventLog>,

    // Alternatively, run two separate overuse detectors for audio and video,
    // and fall back to the audio one if we haven't seen a video packet in a
    // while.
    separate_audio: BweSeparateAudioPacketsSettings,
    audio_packets_since_last_video: i64,
    last_video_packet_recv_time: Timestamp,

    // Unused?
    //video_inter_arrival: InterArrival,
    video_inter_arrival_delta: InterArrivalDelta,
    video_delay_detector: TrendlineEstimator,
    // Unused?
    //audio_inter_arrival: InterArrival,
    audio_inter_arrival_delta: InterArrivalDelta,
    audio_delay_detector: TrendlineEstimator,
    active_delay_detector_type: DelayDetector,
    // The settings that the delay detectors are created with, including when
    // a stream times out.
    trendline_estimator_settings: TrendlineEstimatorSettings,

    last_seen_packet: Timestamp,
    uma_recorded: bool,
    rate_control: AimdRateControl,
    prev_bitrate: DataRate,
    prev_state: BandwidthUsage,

    overuse_drain_check: OveruseDrainCheckSettings,
    // The delays of each feedback, newest last, kept only with a `max_wait`. The history covers the packets sent in the
    // last `RECENT_DELAY_WINDOW`, and at least the delay detector's window. A merged entry can keep a delay from
    // somewhat further back.
    recent_delays: VecDeque<FeedbackDelays>,
    // The samples in the delay detector's window, one for each send time group. At low packet rates, the detector can
    // report a rise more than `RECENT_DELAY_WINDOW` after it began, and the history must still reach back before it.
    detector_window: usize,
    // Whether the history holds what it would if the check had run all along: every feedback since the delay detector
    // started, or as much as the pruning keeps. It is false from turning the check on while the detector runs until the
    // pruning first drops a feedback.
    history_complete: bool,
    drain_check_state: DrainCheckState,
}

impl DelayBasedBwe {
    const STREAM_TIME_OUT: TimeDelta = TimeDelta::from_seconds(2);
    const SEND_TIME_GROUP_LENGTH: TimeDelta = TimeDelta::from_millis(5);
    // Long enough to reach back before a delay rise that the detector needs a few hundred milliseconds to report.
    const RECENT_DELAY_WINDOW: TimeDelta = TimeDelta::from_seconds(2);

    // This ssrc is used to fulfill the current API but will be removed
    // after the API has been changed.
    #[cfg(test)]
    const FIXED_SSRC: u32 = 0;

    pub fn new(field_trials: &FieldTrials, event_log: Arc<dyn RtcEventLog>) -> Self {
        tracing::debug!(
            "Initialized DelayBasedBwe with separate audio overuse detection: {:?}",
            field_trials.separate_audio_packets
        );
        Self {
            event_log,
            separate_audio: field_trials.separate_audio_packets.clone(),
            audio_packets_since_last_video: 0,
            last_video_packet_recv_time: Timestamp::minus_infinity(),
            video_delay_detector: TrendlineEstimator::new(
                field_trials.trendline_estimator_settings.clone(),
            ),
            audio_delay_detector: TrendlineEstimator::new(
                field_trials.trendline_estimator_settings.clone(),
            ),
            active_delay_detector_type: DelayDetector::Video,
            trendline_estimator_settings: field_trials.trendline_estimator_settings.clone(),
            last_seen_packet: Timestamp::minus_infinity(),
            uma_recorded: false,
            rate_control: AimdRateControl::new(field_trials, true), // send_side
            prev_bitrate: DataRate::zero(),
            prev_state: BandwidthUsage::Normal,
            overuse_drain_check: field_trials.overuse_drain_check.clone(),
            recent_delays: VecDeque::new(),
            detector_window: {
                let mut settings = field_trials.trendline_estimator_settings.clone();
                settings.validate();
                settings.window_size
            },
            history_complete: true,
            drain_check_state: DrainCheckState::Idle,

            // Note: Not initialized in C++ but this avoids needing an Option
            audio_inter_arrival_delta: InterArrivalDelta::new(Self::SEND_TIME_GROUP_LENGTH),
            video_inter_arrival_delta: InterArrivalDelta::new(Self::SEND_TIME_GROUP_LENGTH),
        }
    }

    fn active_delay_detector_state(&self) -> BandwidthUsage {
        match self.active_delay_detector_type {
            DelayDetector::Audio => self.audio_delay_detector.state(),
            DelayDetector::Video => self.video_delay_detector.state(),
        }
    }

    pub fn incoming_packet_feedback_vector(
        &mut self,
        msg: &TransportPacketsFeedback,
        acked_bitrate: Option<DataRate>,
        probe_bitrate: Option<DataRate>,
        network_estimate: Option<NetworkStateEstimate>,
        in_alr: bool,
    ) -> DelayBasedBweResult {
        let packet_feedback_vector = msg.sorted_by_receive_time();
        // TODO(holmer): An empty feedback vector here likely means that
        // all acks were too late and that the send time history had
        // timed out. We should reduce the rate when this occurs.
        if packet_feedback_vector.is_empty() {
            tracing::warn!("Very late feedback received.");
            return DelayBasedBweResult::default();
        }

        if !self.uma_recorded {
            self.uma_recorded = true;
        }
        let mut delayed_feedback: bool = true;
        let mut recovered_from_overuse: bool = false;
        let mut prev_detector_state: BandwidthUsage = self.active_delay_detector_state();
        let mut detector_samples: usize = 0;
        for packet_feedback in &packet_feedback_vector {
            delayed_feedback = false;
            if self.incoming_packet_feedback(packet_feedback, msg.feedback_time) {
                detector_samples += 1;
            }
            if prev_detector_state == BandwidthUsage::Underusing
                && self.active_delay_detector_state() == BandwidthUsage::Normal
            {
                recovered_from_overuse = true;
            }
            prev_detector_state = self.active_delay_detector_state();
            // Not in libwebrtc: the overuse that the drain check cut ends here, also if another one starts later in
            // this feedback.
            if prev_detector_state != BandwidthUsage::Overusing {
                if let DrainCheckState::Cut = self.drain_check_state {
                    self.drain_check_state = DrainCheckState::Idle;
                }
            }
        }

        if delayed_feedback {
            // TODO(bugs.webrtc.org/10125): Design a better mechanism to safe-guard
            // against building very large network queues.
            return DelayBasedBweResult::default();
        }
        if self.overuse_drain_check.max_wait.is_some() {
            self.record_delay(&packet_feedback_vector, detector_samples);
        }
        self.rate_control.set_in_application_limited_region(in_alr);
        self.rate_control
            .set_network_state_estimate(network_estimate);
        self.maybe_update_estimate(
            acked_bitrate,
            probe_bitrate,
            //network_estimate,
            recovered_from_overuse,
            in_alr,
            msg.feedback_time,
        )
    }

    /// Records the one-way delays of a feedback for the drain check.
    ///
    /// lessismore: it takes audio and video packets alike, also when `separate_audio` gives each its own detector.
    /// Revisit when the drain check runs together with `separate_audio`.
    fn record_delay(&mut self, packets: &[PacketResult], detector_samples: usize) {
        // Skip the packets sent before the newest one of earlier feedback, as the delay detectors do. A late feedback
        // with packets from before a delay rise would make the delay look as if it fell back.
        let newest_before = self
            .recent_delays
            .back()
            .map(|delays| delays.newest_send_time);
        let fresh = || {
            packets.iter().filter(move |packet| {
                newest_before.is_none_or(|time| packet.sent_packet.send_time > time)
            })
        };
        let delay = |packet: &PacketResult| packet.receive_time - packet.sent_packet.send_time;
        let Some(newest) = fresh().max_by_key(|packet| packet.sent_packet.send_time) else {
            return;
        };
        let newest_send_time = newest.sent_packet.send_time;
        // Merge an entry without detector samples into the one before it once it is no longer the newest. The check
        // reads only the smallest delay, the newest send time and the samples of older entries. So every entry between
        // the oldest and the newest holds a sample. As each entry also needs a send time newer than the one before, the
        // history holds at most our packets in the last `RECENT_DELAY_WINDOW`, the entries with the detector's window
        // plus two samples before that, and the newest, whatever receive times the feedback reports.
        if self.recent_delays.len() >= 2
            && self
                .recent_delays
                .back()
                .is_some_and(|last| last.detector_samples == 0)
        {
            let last = self
                .recent_delays
                .pop_back()
                .expect("the history holds two entries");
            let before = self
                .recent_delays
                .back_mut()
                .expect("the history holds an entry");
            before.newest_send_time = last.newest_send_time;
            before.newest = last.newest;
            before.min = before.min.min(last.min);
        }
        // The detector's oldest sample compares a group with the one before it, and the feedback that holds the first
        // packet of that earlier group gets the sample before it. So keep two samples more than the window, before this
        // feedback, as the detector can first report overuse at any of its packets.
        let mut samples: usize = self
            .recent_delays
            .iter()
            .map(|delays| delays.detector_samples)
            .sum();
        while let Some(oldest) = self.recent_delays.front() {
            if newest_send_time - oldest.newest_send_time <= Self::RECENT_DELAY_WINDOW
                || samples - oldest.detector_samples < self.detector_window + 2
            {
                break;
            }
            samples -= oldest.detector_samples;
            self.recent_delays.pop_front();
            self.history_complete = true;
        }
        self.recent_delays.push_back(FeedbackDelays {
            newest_send_time,
            newest: delay(newest),
            min: fresh().map(delay).min().expect("a packet is fresh"),
            detector_samples,
        });
    }

    pub fn on_rtt_update(&mut self, avg_rtt: TimeDelta) {
        self.rate_control.set_rtt(avg_rtt);
    }

    #[cfg(test)]
    pub fn latest_estimate(&self, ssrcs: &mut Vec<u32>, bitrate: &mut DataRate) -> bool {
        // Currently accessed from both the process thread (see
        // ModuleRtpRtcpImpl::Process()) and the configuration thread (see
        // Call::GetStats()). Should in the future only be accessed from a single
        // thread.
        if !self.rate_control.valid_estimate() {
            return false;
        }

        *ssrcs = vec![Self::FIXED_SSRC];
        *bitrate = self.rate_control.latest_estimate();
        true
    }

    /// Not in libwebrtc: sets [`OveruseDrainCheckSettings::max_wait`] on a running estimator. A running wait takes the
    /// new length. `None` ends a running wait without a cut or an event and drops the delay history, so the estimator
    /// acts as libwebrtc from then on. Turned on, the history starts with the next feedback. Until it reaches back as
    /// far as if the check had run all along, which takes at least 2s unless a stream timeout restarts it with the
    /// delay detector first, an overuse acts as libwebrtc until it ends.
    pub fn set_overuse_drain_check_max_wait(&mut self, max_wait: Option<TimeDelta>) {
        if self.overuse_drain_check.max_wait.is_none() && max_wait.is_some() {
            self.history_complete = false;
        }
        self.overuse_drain_check.max_wait = max_wait;
        if max_wait.is_none() {
            self.recent_delays.clear();
            self.drain_check_state = DrainCheckState::Idle;
        }
    }

    pub fn set_start_bitrate(&mut self, start_bitrate: DataRate) {
        tracing::debug!("BWE Setting start bitrate to: {:?}", start_bitrate);
        self.rate_control.set_start_bitrate(start_bitrate);
    }
    pub fn set_min_bitrate(&mut self, min_bitrate: DataRate) {
        // Called from both the configuration thread and the network thread. Shouldn't
        // be called from the network thread in the future.
        self.rate_control.set_min_bitrate(min_bitrate);
    }

    /* unused?
    pub fn trigger_overuse(
        &mut self,
        at_time: Timestamp,
        link_capacity: Option<DataRate>,
    ) -> DataRate {
        let input = RateControlInput::new(BandwidthUsage::Overusing, link_capacity);
        self.rate_control.update(input, at_time)
    }
    */

    pub fn last_estimate(&self) -> DataRate {
        self.prev_bitrate
    }

    pub fn last_state(&self) -> BandwidthUsage {
        self.prev_state
    }

    /// Returns whether the packet completed a send time group, which gives the delay detector a new sample.
    fn incoming_packet_feedback(
        &mut self,
        packet_feedback: &PacketResult,
        at_time: Timestamp,
    ) -> bool {
        // Reset if the stream has timed out.
        if self.last_seen_packet.is_infinite()
            || at_time - self.last_seen_packet > Self::STREAM_TIME_OUT
        {
            self.video_inter_arrival_delta = InterArrivalDelta::new(Self::SEND_TIME_GROUP_LENGTH);
            self.audio_inter_arrival_delta = InterArrivalDelta::new(Self::SEND_TIME_GROUP_LENGTH);

            self.video_delay_detector =
                TrendlineEstimator::new(self.trendline_estimator_settings.clone());
            self.audio_delay_detector =
                TrendlineEstimator::new(self.trendline_estimator_settings.clone());
            self.active_delay_detector_type = DelayDetector::Video;
            // Not in libwebrtc: a wait and delays from before the timeout have nothing to do with the delay after it,
            // and the history restarts with the detector.
            self.drain_check_state = DrainCheckState::Idle;
            self.recent_delays.clear();
            self.history_complete = true;
        }
        self.last_seen_packet = at_time;

        // As an alternative to ignoring small packets, we can separate audio and
        // video packets for overuse detection.
        let mut delay_detector_for_packet: DelayDetector = DelayDetector::Video;
        if self.separate_audio.enabled {
            if packet_feedback.sent_packet.audio {
                delay_detector_for_packet = DelayDetector::Audio;
                self.audio_packets_since_last_video += 1;
                if self.audio_packets_since_last_video > self.separate_audio.packet_threshold
                    && packet_feedback.receive_time - self.last_video_packet_recv_time
                        > self.separate_audio.time_threshold
                {
                    self.active_delay_detector_type = DelayDetector::Audio;
                }
            } else {
                self.audio_packets_since_last_video = 0;
                self.last_video_packet_recv_time = std::cmp::max(
                    self.last_video_packet_recv_time,
                    packet_feedback.receive_time,
                );
                self.active_delay_detector_type = DelayDetector::Video;
            }
        }
        let packet_size: DataSize = packet_feedback.sent_packet.size;

        let mut send_delta: TimeDelta = TimeDelta::zero();
        let mut recv_delta: TimeDelta = TimeDelta::zero();
        let mut size_delta: i64 = 0;

        let inter_arrival_for_packet: &mut InterArrivalDelta =
            if self.separate_audio.enabled && packet_feedback.sent_packet.audio {
                &mut self.audio_inter_arrival_delta
            } else {
                &mut self.video_inter_arrival_delta
            };
        let calculated_deltas: bool = inter_arrival_for_packet.compute_deltas(
            packet_feedback.sent_packet.send_time,
            packet_feedback.receive_time,
            at_time,
            packet_size.bytes() as usize,
            &mut send_delta,
            &mut recv_delta,
            &mut size_delta,
        );

        match delay_detector_for_packet {
            DelayDetector::Audio => self.audio_delay_detector.update(
                recv_delta.ms_float(),
                send_delta.ms_float(),
                packet_feedback.sent_packet.send_time.ms(),
                packet_feedback.receive_time.ms(),
                packet_size.bytes() as usize,
                calculated_deltas,
            ),
            DelayDetector::Video => self.video_delay_detector.update(
                recv_delta.ms_float(),
                send_delta.ms_float(),
                packet_feedback.sent_packet.send_time.ms(),
                packet_feedback.receive_time.ms(),
                packet_size.bytes() as usize,
                calculated_deltas,
            ),
        }
        calculated_deltas
    }

    fn maybe_update_estimate(
        &mut self,
        acked_bitrate: Option<DataRate>,
        probe_bitrate: Option<DataRate>,
        //_state_estimate: Option<NetworkStateEstimate>,
        recovered_from_overuse: bool,
        _in_alr: bool,
        at_time: Timestamp,
    ) -> DelayBasedBweResult {
        let mut result = DelayBasedBweResult::default();
        let usage = self.usage_after_drain_check(at_time);

        // Currently overusing the bandwidth.
        if usage == Some(BandwidthUsage::Overusing) {
            if let Some(acked_bitrate) = acked_bitrate {
                if self
                    .rate_control
                    .time_to_reduce_further(at_time, acked_bitrate)
                {
                    result.updated = self.update_estimate(
                        at_time,
                        BandwidthUsage::Overusing,
                        Some(acked_bitrate),
                        &mut result.target_bitrate,
                    );
                }
            } else if self.rate_control.valid_estimate()
                && self.rate_control.initial_time_to_reduce_further(at_time)
            {
                // Overusing before we have a measured acknowledged bitrate. Reduce send
                // rate by 50% every 200 ms.
                // TODO(tschumim): Improve this and/or the acknowledged bitrate estimator
                // so that we (almost) always have a bitrate estimate.
                self.rate_control
                    .set_estimate(self.rate_control.latest_estimate() / 2, at_time);
                result.updated = true;
                result.probe = false;
                result.target_bitrate = self.rate_control.latest_estimate();
            }
        } else if let Some(usage) = usage {
            if let Some(probe_bitrate) = probe_bitrate {
                result.probe = true;
                result.updated = true;
                self.rate_control.set_estimate(probe_bitrate, at_time);
                result.target_bitrate = self.rate_control.latest_estimate();
            } else {
                result.updated =
                    self.update_estimate(at_time, usage, acked_bitrate, &mut result.target_bitrate);
                result.recovered_from_overuse = recovered_from_overuse;
            }
        }
        // Otherwise, hold the estimate while an overuse waits for the delay to fall back.
        let detector_state: BandwidthUsage = self.active_delay_detector_state();
        if (result.updated && self.prev_bitrate != result.target_bitrate)
            || detector_state != self.prev_state
        {
            let bitrate: DataRate = if result.updated {
                result.target_bitrate
            } else if usage.is_none() && self.rate_control.valid_estimate() {
                // Not in libwebrtc: the drain check holds the estimate, which no event may have logged yet, as when
                // the first feedback already overuses.
                self.rate_control.latest_estimate()
            } else {
                self.prev_bitrate
            };

            self.event_log
                .log(RtcEvent::BweUpdateDelayBased(RtcEventBweUpdateDelayBased {
                    bitrate_bps: bitrate.bps() as i32,
                    detector_state,
                }));

            self.prev_bitrate = bitrate;
            self.prev_state = detector_state;
        }

        result.delay_detector_state = detector_state;
        result
    }

    // Updates the current remote rate estimate and returns true if a valid
    // estimate exists.
    fn update_estimate(
        &mut self,
        at_time: Timestamp,
        usage: BandwidthUsage,
        acked_bitrate: Option<DataRate>,
        target_rate: &mut DataRate,
    ) -> bool {
        let input = RateControlInput::new(usage, acked_bitrate);
        *target_rate = self.rate_control.update(input, at_time);
        self.rate_control.valid_estimate()
    }

    /// Returns the detector state that the estimate acts on, or `None` to hold the estimate while an overuse waits
    /// for the delay to fall back (see [`OveruseDrainCheckSettings`]).
    fn usage_after_drain_check(&mut self, at_time: Timestamp) -> Option<BandwidthUsage> {
        let usage = self.active_delay_detector_state();
        let Some(max_wait) = self.overuse_drain_check.max_wait else {
            return Some(usage);
        };
        // `record_delay` ran on this feedback, so the history is not empty.
        let Some(&latest) = self.recent_delays.back() else {
            return Some(usage);
        };
        let tolerance = self.overuse_drain_check.tolerance;
        match self.drain_check_state {
            DrainCheckState::Idle => {}
            DrainCheckState::Cut => return Some(usage),
            DrainCheckState::Waiting(pending) => {
                // Only feedback after the one that started the wait can show that the delay fell back.
                if latest.newest_send_time <= pending.newest_send_time
                    || latest.min > pending.delay_before + tolerance
                {
                    if at_time - pending.since < max_wait {
                        return None;
                    }
                    // The queue is still there. Drop the estimate, even if the detector has calmed down meanwhile.
                    self.drain_check_state = if usage == BandwidthUsage::Overusing {
                        DrainCheckState::Cut
                    } else {
                        DrainCheckState::Idle
                    };
                    self.event_log
                        .log(RtcEvent::OveruseDrainCheck(RtcEventOveruseDrainCheck {
                            cut: true,
                        }));
                    return Some(BandwidthUsage::Overusing);
                }
                // The delay fell back by itself: the path delivered all that we sent, so the rise was a spike and not
                // a queue of ours. The same feedback can hold the start of a new rise, so go on as without a wait.
                self.drain_check_state = DrainCheckState::Idle;
                self.event_log
                    .log(RtcEvent::OveruseDrainCheck(RtcEventOveruseDrainCheck {
                        cut: false,
                    }));
            }
        }
        if usage != BandwidthUsage::Overusing {
            return Some(usage);
        }
        if !self.history_complete {
            // The check was turned on while the detector ran, and the history may hold no delay from before the rise,
            // also for an overuse that the detector reports only later. Let this overuse act as libwebrtc until it
            // ends, as the history will not see its rise later either.
            self.drain_check_state = DrainCheckState::Cut;
            return Some(usage);
        }
        let delay_before = self
            .recent_delays
            .iter()
            .map(|delays| delays.min)
            .min()
            .expect("the history holds the latest delay");
        if latest.newest <= delay_before + tolerance {
            // The delay has fallen back, though the detector can report overuse for a while longer, from the delays
            // before the fall. Hold the estimate, but start no wait, so that each wait logs one event.
            return None;
        }
        self.drain_check_state = DrainCheckState::Waiting(PendingOveruse {
            since: at_time,
            newest_send_time: latest.newest_send_time,
            delay_before,
        });
        None
    }
}

#[cfg(test)]
mod test {
    use crate::api::{
        rtc_event_log::{test::RecordingRtcEventLog, RtcEventLogNull, RtcEventOveruseDrainCheck},
        transport::{PacedPacketInfo, SentPacket},
    };
    use crate::{
        AcknowledgedBitrateEstimator, AcknowledgedBitrateEstimatorInterface, ProbeBitrateEstimator,
        RobustThroughputEstimatorSettings,
    };
    use approx::assert_relative_eq;

    use test_trace::test;

    pub use super::*;

    const DEFAULT_SSRC: u32 = 0;
    const MTU: usize = 1200;
    const ACCEPTED_BITRATE_ERROR_BPS: u32 = 50000;

    // Number of packets needed before we have a valid estimate.
    const NUM_INITIAL_PACKETS: i64 = 2;

    const INITIAL_PROBING_PACKETS: i64 = 5;

    pub struct TestBitrateObserver {
        updated: bool,
        latest_bitrate: u32,
    }

    impl TestBitrateObserver {
        pub fn new() -> Self {
            Self {
                updated: false,
                latest_bitrate: 0,
            }
        }

        pub fn on_receive_bitrate_changed(&mut self, bitrate: u32) {
            self.latest_bitrate = bitrate;
            self.updated = true;
        }

        pub fn reset(&mut self) {
            self.updated = false;
        }

        pub fn updated(&self) -> bool {
            self.updated
        }

        pub fn latest_bitrate(&self) -> u32 {
            self.latest_bitrate
        }
    }

    pub struct RtpStream {
        fps: i64,
        bitrate_bps: i64,
        next_rtp_time: i64,
    }

    impl RtpStream {
        const SEND_SIDE_OFFSET_US: i64 = 1000000;

        pub fn new(fps: i64, bitrate_bps: i64) -> Self {
            assert!(fps > 0);
            Self {
                fps,
                bitrate_bps,
                next_rtp_time: 0,
            }
        }

        // Generates a new frame for this stream. If called too soon after the
        // previous frame, no frame will be generated. The frame is split into
        // packets.
        pub fn generate_frame(
            &mut self,
            time_now_us: i64,
            next_sequence_number: &mut i64,
            packets: &mut Vec<PacketResult>,
        ) -> i64 {
            if time_now_us < self.next_rtp_time {
                return self.next_rtp_time;
            }
            let bits_per_frame: usize = ((self.bitrate_bps + self.fps / 2) / self.fps) as usize;
            let n_packets: usize = std::cmp::max((bits_per_frame + 4 * MTU) / (8 * MTU), 1);
            let payload_size: usize = (bits_per_frame + 4 * n_packets) / (8 * n_packets);
            for _ in 0..n_packets {
                let mut packet = PacketResult::default();
                packet.sent_packet.send_time =
                    Timestamp::from_micros(time_now_us + Self::SEND_SIDE_OFFSET_US);
                packet.sent_packet.size = DataSize::from_bytes(payload_size as _);
                packet.sent_packet.sequence_number = *next_sequence_number;
                *next_sequence_number += 1;
                packets.push(packet);
            }
            self.next_rtp_time = time_now_us + (1000000 + self.fps / 2) / self.fps;
            self.next_rtp_time
        }

        // The send-side time when the next frame can be generated.
        pub fn next_rtp_time(&self) -> i64 {
            self.next_rtp_time
        }

        pub fn set_bitrate_bps(&mut self, bitrate_bps: i64) {
            assert!(bitrate_bps >= 0);
            self.bitrate_bps = bitrate_bps;
        }

        pub fn bitrate_bps(&self) -> i64 {
            self.bitrate_bps
        }
    }

    pub struct StreamGenerator {
        // Capacity of the simulated channel in bits per second.
        capacity: i64,
        // The time when the last packet arrived.
        prev_arrival_time_us: i64,
        // All streams being transmitted on this simulated channel.
        streams: Vec<RtpStream>,
    }

    impl StreamGenerator {
        pub fn new(capacity: i64, time_now: i64) -> Self {
            Self {
                capacity,
                prev_arrival_time_us: time_now,
                streams: Vec::new(),
            }
        }

        // Add a new stream.
        pub fn add_stream(&mut self, stream: RtpStream) {
            self.streams.push(stream);
        }

        // Set the link capacity.
        pub fn set_capacity_bps(&mut self, capacity_bps: i64) {
            assert!(capacity_bps > 0);
            self.capacity = capacity_bps;
        }

        // Divides `bitrate_bps` among all streams. The allocated bitrate per stream
        // is decided by the initial allocation ratios.
        pub fn set_bitrate_bps(&mut self, bitrate_bps: i64) {
            let mut total_bitrate_before: i64 = 0;
            for stream in &self.streams {
                total_bitrate_before += stream.bitrate_bps();
            }
            let mut bitrate_before: i64 = 0;
            let mut total_bitrate_after: i64 = 0;
            for stream in &mut self.streams {
                bitrate_before += stream.bitrate_bps();
                let bitrate_after: i64 = (bitrate_before * bitrate_bps + total_bitrate_before / 2)
                    / total_bitrate_before;
                stream.set_bitrate_bps(bitrate_after - total_bitrate_after);
                total_bitrate_after += stream.bitrate_bps();
            }
            assert_eq!(bitrate_before, total_bitrate_before);
            assert_eq!(total_bitrate_after, bitrate_bps);
        }

        // TODO(holmer): Break out the channel simulation part from this class to make
        // it possible to simulate different types of channels.
        pub fn generate_frame(
            &mut self,
            time_now_us: i64,
            next_sequence_number: &mut i64,
            packets: &mut Vec<PacketResult>,
        ) -> i64 {
            assert!(packets.is_empty());
            assert!(self.capacity > 0);
            let it = self
                .streams
                .iter_mut()
                .min_by_key(|x| x.next_rtp_time())
                .unwrap();
            it.generate_frame(time_now_us, next_sequence_number, packets);
            for packet in packets {
                let capacity_bpus: i64 = self.capacity / 1000;
                let required_network_time_us: i64 = (8 * 1000 * packet.sent_packet.size.bytes()
                    + capacity_bpus / 2)
                    / capacity_bpus;
                self.prev_arrival_time_us = std::cmp::max(
                    time_now_us + required_network_time_us,
                    self.prev_arrival_time_us + required_network_time_us,
                );
                packet.receive_time = Timestamp::from_micros(self.prev_arrival_time_us);
            }
            let it = self
                .streams
                .iter()
                .min_by_key(|x| x.next_rtp_time())
                .unwrap();
            it.next_rtp_time().max(time_now_us)
        }
    }

    pub struct DelayBasedBweTest {
        clock: Timestamp, // Time at the receiver.
        bitrate_observer: TestBitrateObserver,
        acknowledged_bitrate_estimator: Box<dyn AcknowledgedBitrateEstimatorInterface>,
        probe_bitrate_estimator: ProbeBitrateEstimator,
        bitrate_estimator: DelayBasedBwe,
        stream_generator: StreamGenerator,
        arrival_time_offset_ms: i64,
        next_sequence_number: i64,
        first_update: bool,
    }

    impl DelayBasedBweTest {
        pub fn new() -> Self {
            let field_trials = FieldTrials {
                robust_throughput_estimator_settings: RobustThroughputEstimatorSettings {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let clock = Timestamp::from_micros(100000000);

            Self {
                acknowledged_bitrate_estimator: AcknowledgedBitrateEstimator::create(&field_trials),
                probe_bitrate_estimator: ProbeBitrateEstimator::default(),
                bitrate_estimator: DelayBasedBwe::new(&field_trials, Arc::new(RtcEventLogNull)),
                stream_generator: StreamGenerator::new(
                    1000000, // Capacity.
                    clock.us(),
                ),
                arrival_time_offset_ms: 0,
                next_sequence_number: 0,
                first_update: true,
                clock,
                bitrate_observer: TestBitrateObserver::new(),
            }
        }

        pub fn add_default_stream(&mut self) {
            self.stream_generator.add_stream(RtpStream::new(30, 300000));
        }

        // Helpers to insert a single packet into the delay-based BWE.
        fn incoming_feedback(
            &mut self,
            arrival_time: Timestamp,
            send_time: Timestamp,
            payload_size: usize,
            pacing_info: PacedPacketInfo,
        ) {
            let receive_time = arrival_time + TimeDelta::from_millis(self.arrival_time_offset_ms);

            let packet = PacketResult {
                receive_time,
                sent_packet: SentPacket {
                    send_time,
                    size: DataSize::from_bytes(payload_size as _),
                    pacing_info,
                    sequence_number: self.next_sequence_number,
                    ..Default::default()
                },
                ..Default::default()
            };

            self.next_sequence_number += 1;
            if packet.sent_packet.pacing_info.probe_cluster_id != PacedPacketInfo::NOT_APROBE {
                self.probe_bitrate_estimator
                    .handle_probe_and_estimate_bitrate(&packet);
            }

            let msg = TransportPacketsFeedback {
                feedback_time: Timestamp::from_millis(self.clock.ms()),
                packet_feedbacks: vec![packet],
                ..Default::default()
            };
            self.acknowledged_bitrate_estimator
                .incoming_packet_feedback(&msg.sorted_by_receive_time());
            let result = self.bitrate_estimator.incoming_packet_feedback_vector(
                &msg,
                self.acknowledged_bitrate_estimator.bitrate(),
                self.probe_bitrate_estimator
                    .fetch_and_reset_last_estimated_bitrate(),
                None,
                /*in_alr*/ false,
            );
            if result.updated {
                self.bitrate_observer
                    .on_receive_bitrate_changed(result.target_bitrate.bps() as _);
            }
        }

        // Generates a frame of packets belonging to a stream at a given bitrate and
        // with a given ssrc. The stream is pushed through a very simple simulated
        // network, and is then given to the receive-side bandwidth estimator.
        // Returns true if an over-use was seen, false otherwise.
        // The StreamGenerator::updated() should be used to check for any changes in
        // target bitrate after the call to this function.
        fn generate_and_process_frame(&mut self, _ssrc: u32, bitrate_bps: u32) -> bool {
            self.stream_generator.set_bitrate_bps(bitrate_bps as _);
            let mut packets: Vec<PacketResult> = Vec::new();

            let next_time_us: i64 = self.stream_generator.generate_frame(
                self.clock.us(),
                &mut self.next_sequence_number,
                &mut packets,
            );
            if packets.is_empty() {
                return false;
            }

            let mut overuse: bool = false;
            self.bitrate_observer.reset();
            self.clock = packets.last().unwrap().receive_time;
            for packet in &mut packets {
                assert!(packet.receive_time.ms() + self.arrival_time_offset_ms >= 0);
                packet.receive_time += TimeDelta::from_millis(self.arrival_time_offset_ms);

                if packet.sent_packet.pacing_info.probe_cluster_id != PacedPacketInfo::NOT_APROBE {
                    self.probe_bitrate_estimator
                        .handle_probe_and_estimate_bitrate(packet);
                }
            }

            self.acknowledged_bitrate_estimator
                .incoming_packet_feedback(&packets);
            let msg = TransportPacketsFeedback {
                packet_feedbacks: packets,
                feedback_time: self.clock,
                ..Default::default()
            };

            let result: DelayBasedBweResult =
                self.bitrate_estimator.incoming_packet_feedback_vector(
                    &msg,
                    self.acknowledged_bitrate_estimator.bitrate(),
                    self.probe_bitrate_estimator
                        .fetch_and_reset_last_estimated_bitrate(),
                    None,
                    /*in_alr*/ false,
                );
            if result.updated {
                self.bitrate_observer
                    .on_receive_bitrate_changed(result.target_bitrate.bps() as _);
                if !self.first_update && result.target_bitrate.bps() < bitrate_bps as _ {
                    overuse = true;
                }
                self.first_update = false;
            }

            self.clock = Timestamp::from_micros(next_time_us);
            overuse
        }

        // Run the bandwidth estimator with a stream of `number_of_frames` frames, or
        // until it reaches `target_bitrate`.
        // Can for instance be used to run the estimator for some time to get it
        // into a steady state.
        fn steady_state_run(
            &mut self,
            ssrc: u32,
            number_of_frames: i64,
            start_bitrate: u32,
            min_bitrate: u32,
            max_bitrate: u32,
            target_bitrate: u32,
        ) -> u32 {
            let mut bitrate_bps: u32 = start_bitrate;
            let mut bitrate_update_seen: bool = false;
            // Produce `number_of_frames` frames and give them to the estimator.
            for _ in 0..number_of_frames {
                let overuse: bool = self.generate_and_process_frame(ssrc, bitrate_bps);
                if overuse {
                    assert!(self.bitrate_observer.latest_bitrate() < max_bitrate);
                    assert!(self.bitrate_observer.latest_bitrate() > min_bitrate);
                    bitrate_bps = self.bitrate_observer.latest_bitrate();
                    bitrate_update_seen = true;
                } else if self.bitrate_observer.updated() {
                    bitrate_bps = self.bitrate_observer.latest_bitrate();
                    self.bitrate_observer.reset();
                }
                if bitrate_update_seen && bitrate_bps > target_bitrate {
                    break;
                }
            }
            assert!(bitrate_update_seen);
            bitrate_bps
        }

        fn test_timestamp_grouping_test_helper(&mut self) {
            const FRAMERATE: i64 = 50; // 50 fps to avoid rounding errors.
            const FRAME_INTERVAL_MS: i64 = 1000 / FRAMERATE;
            let mut send_time_ms: i64 = 0;
            // Initial set of frames to increase the bitrate. 6 seconds to have enough
            // time for the first estimate to be generated and for Process() to be called.
            for _ in 0..=(6 * FRAMERATE) {
                self.incoming_feedback(
                    self.clock,
                    Timestamp::from_millis(send_time_ms),
                    1000,
                    Default::default(),
                );

                self.clock += TimeDelta::from_millis(FRAME_INTERVAL_MS as _);
                send_time_ms += FRAME_INTERVAL_MS;
            }
            assert!(self.bitrate_observer.updated());
            assert!(self.bitrate_observer.latest_bitrate() >= 400000);

            // Insert batches of frames which were sent very close in time. Also simulate
            // capacity over-use to see that we back off correctly.
            const TIMESTAMP_GROUP_LENGTH: i64 = 15;
            for _ in 0..100 {
                for _ in 0..TIMESTAMP_GROUP_LENGTH {
                    // Insert `kTimestampGroupLength` frames with just 1 timestamp ticks in
                    // between. Should be treated as part of the same group by the estimator.
                    self.incoming_feedback(
                        self.clock,
                        Timestamp::from_millis(send_time_ms),
                        100,
                        Default::default(),
                    );
                    self.clock +=
                        TimeDelta::from_millis(FRAME_INTERVAL_MS / TIMESTAMP_GROUP_LENGTH);
                    send_time_ms += 1;
                }
                // Increase time until next batch to simulate over-use.
                self.clock += TimeDelta::from_millis(10);
                send_time_ms += FRAME_INTERVAL_MS - TIMESTAMP_GROUP_LENGTH;
            }
            assert!(self.bitrate_observer.updated());
            // Should have reduced the estimate.
            assert!(self.bitrate_observer.latest_bitrate() < 400000);
        }

        fn test_wrapping_helper(&mut self, silence_time_s: i64) {
            const FRAMERATE: i64 = 100;
            const FRAME_INTERVAL_MS: i64 = 1000 / FRAMERATE;
            let mut send_time_ms: i64 = 0;

            for _ in 0..3000 {
                self.incoming_feedback(
                    self.clock,
                    Timestamp::from_millis(send_time_ms),
                    1000,
                    Default::default(),
                );
                self.clock += TimeDelta::from_millis(FRAME_INTERVAL_MS);
                send_time_ms += FRAME_INTERVAL_MS;
            }
            let mut bitrate_before: DataRate = DataRate::zero();
            let mut ssrcs = Vec::new();
            self.bitrate_estimator
                .latest_estimate(&mut ssrcs, &mut bitrate_before);

            self.clock += TimeDelta::from_millis(silence_time_s * 1000);
            send_time_ms += silence_time_s * 1000;

            for _ in 0..24 {
                self.incoming_feedback(
                    self.clock,
                    Timestamp::from_millis(send_time_ms),
                    1000,
                    Default::default(),
                );
                self.clock += TimeDelta::from_millis(2 * FRAME_INTERVAL_MS);
                send_time_ms += FRAME_INTERVAL_MS;
            }
            let mut bitrate_after: DataRate = DataRate::zero();
            self.bitrate_estimator
                .latest_estimate(&mut ssrcs, &mut bitrate_after);
            assert!(bitrate_after < bitrate_before);
        }

        fn initial_behavior_test_helper(&mut self, expected_converge_bitrate: u32) {
            const FRAMERATE: i64 = 50; // 50 fps to avoid rounding errors.
            const FRAME_INTERVAL_MS: i64 = 1000 / FRAMERATE;
            const PACING_INFO: PacedPacketInfo = PacedPacketInfo::new(0, 5, 5000);
            let mut bitrate: DataRate = DataRate::zero();
            let mut send_time_ms: i64 = 0;
            let mut ssrcs: Vec<u32> = Vec::new();
            assert!(!self
                .bitrate_estimator
                .latest_estimate(&mut ssrcs, &mut bitrate));
            assert_eq!(0, ssrcs.len());
            self.clock += TimeDelta::from_millis(1000);
            assert!(!self
                .bitrate_estimator
                .latest_estimate(&mut ssrcs, &mut bitrate));
            assert!(!self.bitrate_observer.updated());
            self.bitrate_observer.reset();
            self.clock += TimeDelta::from_millis(1000);
            // Inserting packets for 5 seconds to get a valid estimate.
            for i in 0..(5 * FRAMERATE + 1 + NUM_INITIAL_PACKETS) {
                // NOTE!!! If the following line is moved under the if case then this test
                //         wont work on windows realease bots.
                let pacing_info: PacedPacketInfo = if i < INITIAL_PROBING_PACKETS {
                    PACING_INFO
                } else {
                    PacedPacketInfo::default()
                };

                if i == NUM_INITIAL_PACKETS {
                    assert!(!self
                        .bitrate_estimator
                        .latest_estimate(&mut ssrcs, &mut bitrate));
                    assert_eq!(0, ssrcs.len());
                    assert!(!self.bitrate_observer.updated());
                    self.bitrate_observer.reset();
                }
                self.incoming_feedback(
                    self.clock,
                    Timestamp::from_millis(send_time_ms),
                    MTU,
                    pacing_info,
                );
                self.clock += TimeDelta::from_millis(1000 / FRAMERATE);
                send_time_ms += FRAME_INTERVAL_MS;
            }
            assert!(self
                .bitrate_estimator
                .latest_estimate(&mut ssrcs, &mut bitrate));
            assert_eq!(1, ssrcs.len());
            assert_eq!(&DEFAULT_SSRC, ssrcs.first().unwrap());
            assert_relative_eq!(
                expected_converge_bitrate as f64,
                bitrate.bps_float(),
                epsilon = ACCEPTED_BITRATE_ERROR_BPS as f64
            );
            assert!(self.bitrate_observer.updated());
            self.bitrate_observer.reset();
            assert_eq!(self.bitrate_observer.latest_bitrate() as i64, bitrate.bps());
        }

        fn rate_increase_reordering_test_helper(&mut self, expected_bitrate_bps: u32) {
            const FRAMERATE: i64 = 50; // 50 fps to avoid rounding errors.
            const FRAME_INTERVAL_MS: i64 = 1000 / FRAMERATE;
            const PACING_INFO: PacedPacketInfo = PacedPacketInfo::new(0, 5, 5000);
            let mut send_time_ms: i64 = 0;
            // Inserting packets for five seconds to get a valid estimate.
            for i in 0..(5 * FRAMERATE + 1 + NUM_INITIAL_PACKETS) {
                // NOTE!!! If the following line is moved under the if case then this test
                //         wont work on windows realease bots.
                let pacing_info: PacedPacketInfo = if i < INITIAL_PROBING_PACKETS {
                    PACING_INFO
                } else {
                    PacedPacketInfo::default()
                };

                // TODO(sprang): Remove this hack once the single stream estimator is gone,
                // as it doesn't do anything in Process().
                if i == NUM_INITIAL_PACKETS {
                    // Process after we have enough frames to get a valid input rate estimate.

                    assert!(!self.bitrate_observer.updated()); // No valid estimate.
                }
                self.incoming_feedback(
                    self.clock,
                    Timestamp::from_millis(send_time_ms),
                    MTU,
                    pacing_info,
                );
                self.clock += TimeDelta::from_millis(FRAME_INTERVAL_MS);
                send_time_ms += FRAME_INTERVAL_MS;
            }
            assert!(self.bitrate_observer.updated());
            assert_relative_eq!(
                expected_bitrate_bps as f64,
                self.bitrate_observer.latest_bitrate() as f64,
                epsilon = ACCEPTED_BITRATE_ERROR_BPS as f64
            );
            for _ in 0..10 {
                self.clock += TimeDelta::from_millis(2 * FRAME_INTERVAL_MS);
                send_time_ms += 2 * FRAME_INTERVAL_MS;
                self.incoming_feedback(
                    self.clock,
                    Timestamp::from_millis(send_time_ms),
                    1000,
                    Default::default(),
                );
                self.incoming_feedback(
                    self.clock,
                    Timestamp::from_millis(send_time_ms - FRAME_INTERVAL_MS),
                    1000,
                    Default::default(),
                );
            }
            assert!(self.bitrate_observer.updated());
            assert_relative_eq!(
                expected_bitrate_bps as f64,
                self.bitrate_observer.latest_bitrate() as f64,
                epsilon = ACCEPTED_BITRATE_ERROR_BPS as f64
            );
        }
        fn rate_increase_rtp_timestamps_test_helper(&mut self, expected_iterations: i64) {
            // This threshold corresponds approximately to increasing linearly with
            // bitrate(i) = 1.04 * bitrate(i-1) + 1000
            // until bitrate(i) > 500000, with bitrate(1) ~= 30000.
            let mut bitrate_bps: u32 = 30000;
            let mut iterations: i64 = 0;
            self.add_default_stream();
            // Feed the estimator with a stream of packets and verify that it reaches
            // 500 kbps at the expected time.
            while bitrate_bps < 500000 {
                let overuse: bool = self.generate_and_process_frame(DEFAULT_SSRC, bitrate_bps);
                if overuse {
                    assert!(self.bitrate_observer.latest_bitrate() > bitrate_bps);
                    bitrate_bps = self.bitrate_observer.latest_bitrate();
                    self.bitrate_observer.reset();
                } else if self.bitrate_observer.updated() {
                    bitrate_bps = self.bitrate_observer.latest_bitrate();
                    self.bitrate_observer.reset();
                }
                iterations += 1;
            }
            assert_eq!(expected_iterations, iterations);
        }
        fn capacity_drop_test_helper(
            &mut self,
            number_of_streams: i64,
            _wrap_time_stamp: bool,
            expected_bitrate_drop_delta: u32,
            receiver_clock_offset_change_ms: i64,
        ) {
            const FRAMERATE: i64 = 30;
            const START_BITRATE: i64 = 900000;
            const MIN_EXPECTED_BITRATE: i64 = 800000;
            const MAX_EXPECTED_BITRATE: i64 = 1100000;
            const INITIAL_CAPACITY_BPS: u32 = 1000000;
            const REDUCED_CAPACITY_BPS: u32 = 500000;

            let steady_state_time;
            if number_of_streams <= 1 {
                steady_state_time = 10;
                self.add_default_stream();
            } else {
                steady_state_time = 10 * number_of_streams;
                let mut bitrate_sum: i64 = 0;
                let bitrate_denom: i64 = number_of_streams * (number_of_streams - 1);
                for i in 0..number_of_streams {
                    // First stream gets half available bitrate, while the rest share the
                    // remaining half i.e.: 1/2 = Sum[n/(N*(N-1))] for n=1..N-1 (rounded up)
                    let mut bitrate: i64 = START_BITRATE / 2;
                    if i > 0 {
                        bitrate = (START_BITRATE * i + bitrate_denom / 2) / bitrate_denom;
                    }
                    self.stream_generator
                        .add_stream(RtpStream::new(FRAMERATE, bitrate));
                    bitrate_sum += bitrate;
                }
                assert_eq!(bitrate_sum, START_BITRATE);
            }

            // Run in steady state to make the estimator converge.
            self.stream_generator
                .set_capacity_bps(INITIAL_CAPACITY_BPS as _);
            let mut bitrate_bps: u32 = self.steady_state_run(
                DEFAULT_SSRC,
                steady_state_time * FRAMERATE,
                START_BITRATE as _,
                MIN_EXPECTED_BITRATE as _,
                MAX_EXPECTED_BITRATE as _,
                INITIAL_CAPACITY_BPS,
            );
            assert_relative_eq!(
                INITIAL_CAPACITY_BPS as f64,
                bitrate_bps as f64,
                epsilon = 180000.0
            );
            self.bitrate_observer.reset();

            // Add an offset to make sure the BWE can handle it.
            self.arrival_time_offset_ms += receiver_clock_offset_change_ms;

            // Reduce the capacity and verify the decrease time.
            self.stream_generator
                .set_capacity_bps(REDUCED_CAPACITY_BPS as _);
            let overuse_start_time: i64 = self.clock.ms();
            let mut bitrate_drop_time: i64 = -1;
            for _ in 0..(100 * number_of_streams) {
                self.generate_and_process_frame(DEFAULT_SSRC, bitrate_bps);
                if bitrate_drop_time == -1
                    && self.bitrate_observer.latest_bitrate() <= REDUCED_CAPACITY_BPS
                {
                    bitrate_drop_time = self.clock.ms();
                }
                if self.bitrate_observer.updated() {
                    bitrate_bps = self.bitrate_observer.latest_bitrate();
                }
            }

            assert_relative_eq!(
                expected_bitrate_drop_delta as f64,
                (bitrate_drop_time - overuse_start_time) as f64,
                epsilon = 33.0
            );
        }
    }

    const NUM_PROBES_CLUSTER0: i64 = 5;
    const NUM_PROBES_CLUSTER1: i64 = 8;
    const PACING_INFO0: PacedPacketInfo = PacedPacketInfo::new(0, NUM_PROBES_CLUSTER0, 2000);
    const PACING_INFO1: PacedPacketInfo = PacedPacketInfo::new(1, NUM_PROBES_CLUSTER1, 4000);
    const TARGET_UTILIZATION_FRACTION: f64 = 0.95;

    #[test]
    fn probe_detection() {
        let mut bwe = DelayBasedBweTest::new();

        // First burst sent at 8 * 1000 / 10 = 800 kbps.
        for _ in 0..NUM_PROBES_CLUSTER0 {
            bwe.clock += TimeDelta::from_millis(10);
            bwe.incoming_feedback(bwe.clock, bwe.clock, 1000, PACING_INFO0);
        }
        assert!(bwe.bitrate_observer.updated());

        // Second burst sent at 8 * 1000 / 5 = 1600 kbps.
        for _ in 0..NUM_PROBES_CLUSTER1 {
            bwe.clock += TimeDelta::from_millis(5);
            bwe.incoming_feedback(bwe.clock, bwe.clock, 1000, PACING_INFO1);
        }

        assert!(bwe.bitrate_observer.updated());
        assert!(bwe.bitrate_observer.latest_bitrate() > 1500000);
    }

    #[test]
    fn probe_detection_non_paced_packets() {
        let mut bwe = DelayBasedBweTest::new();

        // First burst sent at 8 * 1000 / 10 = 800 kbps, but with every other packet
        // not being paced which could mess things up.
        for _ in 0..NUM_PROBES_CLUSTER0 {
            bwe.clock += TimeDelta::from_millis(5);

            bwe.incoming_feedback(bwe.clock, bwe.clock, 1000, PACING_INFO0);
            // Non-paced packet, arriving 5 ms after.
            bwe.clock += TimeDelta::from_millis(5);
            bwe.incoming_feedback(bwe.clock, bwe.clock, 100, PacedPacketInfo::default());
        }

        assert!(bwe.bitrate_observer.updated());
        assert!(bwe.bitrate_observer.latest_bitrate() > 800000);
    }

    #[test]
    fn probe_detection_faster_arrival() {
        let mut bwe = DelayBasedBweTest::new();

        // First burst sent at 8 * 1000 / 10 = 800 kbps.
        // Arriving at 8 * 1000 / 5 = 1600 kbps.
        let mut send_time_ms: Timestamp = Timestamp::zero();
        for _ in 0..NUM_PROBES_CLUSTER0 {
            bwe.clock += TimeDelta::from_millis(1);
            send_time_ms += TimeDelta::from_millis(10);

            bwe.incoming_feedback(bwe.clock, send_time_ms, 1000, PACING_INFO0);
        }

        assert!(!bwe.bitrate_observer.updated());
    }

    #[test]
    fn probe_detection_slower_arrival() {
        let mut bwe = DelayBasedBweTest::new();

        // First burst sent at 8 * 1000 / 5 = 1600 kbps.
        // Arriving at 8 * 1000 / 7 = 1142 kbps.
        // Since the receive rate is significantly below the send rate, we expect to
        // use 95% of the estimated capacity.
        let mut send_time_ms: Timestamp = Timestamp::zero();
        for _ in 0..NUM_PROBES_CLUSTER1 {
            bwe.clock += TimeDelta::from_millis(7);
            send_time_ms += TimeDelta::from_millis(5);

            bwe.incoming_feedback(bwe.clock, send_time_ms, 1000, PACING_INFO1);
        }

        assert!(bwe.bitrate_observer.updated());
        assert_relative_eq!(
            bwe.bitrate_observer.latest_bitrate() as f64,
            { TARGET_UTILIZATION_FRACTION * 1140000.0 },
            epsilon = 10000.0
        );
    }

    #[test]
    fn probe_detection_slower_arrival_high_bitrate() {
        let mut bwe = DelayBasedBweTest::new();

        // Burst sent at 8 * 1000 / 1 = 8000 kbps.
        // Arriving at 8 * 1000 / 2 = 4000 kbps.
        // Since the receive rate is significantly below the send rate, we expect to
        // use 95% of the estimated capacity.
        let mut send_time_ms: Timestamp = Timestamp::zero();
        for _ in 0..NUM_PROBES_CLUSTER1 {
            bwe.clock += TimeDelta::from_millis(2);
            send_time_ms += TimeDelta::from_millis(1);

            bwe.incoming_feedback(bwe.clock, send_time_ms, 1000, PACING_INFO1);
        }

        assert!(bwe.bitrate_observer.updated());
        assert_relative_eq!(
            bwe.bitrate_observer.latest_bitrate() as f64,
            TARGET_UTILIZATION_FRACTION * 4000000.0,
            epsilon = 10000.0
        );
    }

    #[test]
    fn initial_behavior() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.initial_behavior_test_helper(730000);
    }

    #[test]
    fn initialize_result() {
        let result = DelayBasedBweResult::default();
        assert_eq!(result.delay_detector_state, BandwidthUsage::Normal);
    }

    #[test]
    fn rate_increase_reordering() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.rate_increase_reordering_test_helper(730000);
    }
    #[test]
    fn rate_increase_rtp_timestamps() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.rate_increase_rtp_timestamps_test_helper(617);
    }

    #[test]
    fn capacity_drop_one_stream() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.capacity_drop_test_helper(1, false, 500, 0);
    }

    #[test]
    fn capacity_drop_pos_offset_change() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.capacity_drop_test_helper(1, false, 867, 30000);
    }

    #[test]
    fn capacity_drop_neg_offset_change() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.capacity_drop_test_helper(1, false, 933, -30000);
    }

    #[test]
    fn capacity_drop_one_stream_wrap() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.capacity_drop_test_helper(1, true, 533, 0);
    }

    #[test]
    fn test_timestamp_grouping() {
        let mut bwe = DelayBasedBweTest::new();
        bwe.test_timestamp_grouping_test_helper();
    }

    #[test]
    fn test_short_timeout_and_wrap() {
        let mut bwe = DelayBasedBweTest::new();
        // Simulate a client leaving and rejoining the call after 35 seconds. This
        // will make abs send time wrap, so if streams aren't timed out properly
        // the next 30 seconds of packets will be out of order.
        bwe.test_wrapping_helper(35);
    }

    #[test]
    fn test_long_timeout_and_wrap() {
        let mut bwe = DelayBasedBweTest::new();
        // Simulate a client leaving and rejoining the call after some multiple of
        // 64 seconds later. This will cause a zero difference in abs send times due
        // to the wrap, but a big difference in arrival time, if streams aren't
        // properly timed out.
        bwe.test_wrapping_helper(10 * 64);
    }

    #[test]
    fn test_initial_overuse() {
        let mut bwe = DelayBasedBweTest::new();
        const START_BITRATE: DataRate = DataRate::from_kilobits_per_sec(300);
        const INITIAL_CAPACITY: DataRate = DataRate::from_kilobits_per_sec(200);
        const DUMMY_SSRC: u32 = 0;
        // High FPS to ensure that we send a lot of packets in a short time.
        const FPS: i64 = 90;

        bwe.stream_generator
            .add_stream(RtpStream::new(FPS, START_BITRATE.bps()));
        bwe.stream_generator
            .set_capacity_bps(INITIAL_CAPACITY.bps());

        // Needed to initialize the AimdRateControl.
        bwe.bitrate_estimator.set_start_bitrate(START_BITRATE);

        // Produce 40 frames (in 1/3 second) and give them to the estimator.
        let mut bitrate_bps: i64 = START_BITRATE.bps();
        let mut seen_overuse: bool = false;
        for _ in 0..40 {
            let overuse: bool = bwe.generate_and_process_frame(DUMMY_SSRC, bitrate_bps as _);
            if overuse {
                assert!(bwe.bitrate_observer.updated());
                assert!(bwe.bitrate_observer.latest_bitrate() as i64 <= INITIAL_CAPACITY.bps());
                assert!(
                    bwe.bitrate_observer.latest_bitrate() as f64
                        > 0.8 * INITIAL_CAPACITY.bps_float()
                );
                //bitrate_bps = bwe.bitrate_observer.latest_bitrate() as _;
                seen_overuse = true;
                break;
            } else if bwe.bitrate_observer.updated() {
                bitrate_bps = bwe.bitrate_observer.latest_bitrate() as _;
                bwe.bitrate_observer.reset();
            }
        }
        assert!(seen_overuse);
        assert!(bwe.bitrate_observer.latest_bitrate() as i64 <= INITIAL_CAPACITY.bps());
        assert!(bwe.bitrate_observer.latest_bitrate() as f64 > 0.8 * INITIAL_CAPACITY.bps_float());
    }

    #[test]
    fn test_timestamp_precision_handling() {
        let mut bwe = DelayBasedBweTest::new();
        // This test does some basic checks to make sure that timestamps with higher
        // than millisecond precision are handled properly and do not cause any
        // problems in the estimator. Specifically, previously reported in
        // webrtc:14023 and described in more details there, the rounding to the
        // nearest milliseconds caused discrepancy in the accumulated delay. This lead
        // to false-positive overuse detection.
        // Technical details of the test:
        // Send times(ms): 0.000,  9.725, 20.000, 29.725, 40.000, 49.725, ...
        // Recv times(ms): 0.500, 10.000, 20.500, 30.000, 40.500, 50.000, ...
        // Send deltas(ms):   9.750,  10.250,  9.750, 10.250,  9.750, ...
        // Recv deltas(ms):   9.500,  10.500,  9.500, 10.500,  9.500, ...
        // There is no delay building up between the send times and the receive times,
        // therefore this case should never lead to an overuse detection. However, if
        // the time deltas were accidentally rounded to the nearest milliseconds, then
        // all the send deltas would be equal to 10ms while some recv deltas would
        // round up to 11ms which would lead in a false illusion of delay build up.
        let mut last_bitrate: u32 = bwe.bitrate_observer.latest_bitrate();
        for _ in 0..1000 {
            bwe.clock += TimeDelta::from_micros(500);
            bwe.incoming_feedback(
                bwe.clock,
                bwe.clock - TimeDelta::from_micros(500),
                1000,
                PacedPacketInfo::default(),
            );
            bwe.clock += TimeDelta::from_micros(9500);
            bwe.incoming_feedback(
                bwe.clock,
                bwe.clock - TimeDelta::from_micros(250),
                1000,
                PacedPacketInfo::default(),
            );
            bwe.clock += TimeDelta::from_micros(10000);

            // The bitrate should never decrease in this test.
            assert!(last_bitrate <= bwe.bitrate_observer.latest_bitrate());
            last_bitrate = bwe.bitrate_observer.latest_bitrate();
        }
    }

    /// The feedback of packet `i`, of packets sent 10ms apart whose delay grows
    /// by 2ms each.
    fn growing_delay_feedback(i: i64) -> TransportPacketsFeedback {
        let start = Timestamp::from_seconds(100);
        let send_time = start + TimeDelta::from_millis(10 * i);
        let receive_time = send_time + TimeDelta::from_millis(2 * i);
        TransportPacketsFeedback {
            feedback_time: receive_time,
            packet_feedbacks: vec![PacketResult {
                sent_packet: SentPacket {
                    send_time,
                    size: DataSize::from_bytes(MTU as _),
                    sequence_number: i,
                    ..Default::default()
                },
                receive_time,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Feeds 60 packets of [`growing_delay_feedback`], one per feedback.
    /// Returns whether the delay detector reported overuse.
    fn detects_overuse_on_growing_delay(
        trendline_estimator_settings: TrendlineEstimatorSettings,
    ) -> bool {
        let mut bwe = DelayBasedBwe::new(
            &FieldTrials {
                trendline_estimator_settings,
                ..Default::default()
            },
            Arc::new(RtcEventLogNull),
        );
        (0..60).any(|i| {
            bwe.incoming_packet_feedback_vector(&growing_delay_feedback(i), None, None, None, false)
                .delay_detector_state
                == BandwidthUsage::Overusing
        })
    }

    /// Feeds `packets` of [`growing_delay_feedback`], one per feedback, with
    /// `acked_bitrate` and `probe_bitrate`. Returns the events that each packet
    /// logged, by its index.
    fn delay_based_events(
        packets: std::ops::Range<i64>,
        acked_bitrate: Option<DataRate>,
        probe_bitrate: Option<DataRate>,
    ) -> Vec<(i64, RtcEvent)> {
        let event_log = Arc::new(RecordingRtcEventLog::default());
        let mut bwe = DelayBasedBwe::new(&FieldTrials::default(), event_log.clone());
        packets
            .flat_map(|i| {
                bwe.incoming_packet_feedback_vector(
                    &growing_delay_feedback(i),
                    acked_bitrate,
                    probe_bitrate,
                    None,
                    false,
                );
                event_log.take().into_iter().map(move |event| (i, event))
            })
            .collect()
    }

    fn delay_based(bitrate_bps: i32, detector_state: BandwidthUsage) -> RtcEvent {
        RtcEvent::BweUpdateDelayBased(RtcEventBweUpdateDelayBased {
            bitrate_bps,
            detector_state,
        })
    }

    /// A feedback logs the delay-based estimate when it changes the estimate,
    /// the detector state, or both, as libwebrtc's `MaybeUpdateEstimate` does
    /// ([`delay_based_bwe.cc#249`](https://webrtc.googlesource.com/src/+/3075edeba1/modules/congestion_controller/goog_cc/delay_based_bwe.cc#249)).
    ///
    /// The growing delay of [`growing_delay_feedback`] makes the detector overuse
    /// at packet 22. Without an acknowledged rate, AIMD has no estimate, so only
    /// the state changes, with the bitrate of 0 that the estimate starts at.
    /// With an acknowledged rate of 300kbps, the overuse also cuts the estimate
    /// to 250kbps. A probe result of 500kbps on the first two packets, before
    /// any delay builds up, changes only the estimate, and only once.
    #[test]
    fn logs_delay_based_update_on_estimate_or_state_change() {
        assert_eq!(
            delay_based_events(0..60, None, None),
            [(22, delay_based(0, BandwidthUsage::Overusing))]
        );
        assert_eq!(
            delay_based_events(0..60, Some(DataRate::from_kilobits_per_sec(300)), None),
            [(22, delay_based(250_000, BandwidthUsage::Overusing))]
        );
        assert_eq!(
            delay_based_events(0..2, None, Some(DataRate::from_kilobits_per_sec(500))),
            [(0, delay_based(500_000, BandwidthUsage::Normal))]
        );
    }

    /// [`drain_check_run_spaced`] with packets sent 10ms apart.
    fn drain_check_run(
        max_wait: Option<TimeDelta>,
        delay_ms: impl Fn(i64) -> i64,
        feedbacks: impl IntoIterator<Item = Vec<i64>>,
    ) -> (Vec<i64>, Vec<(i64, RtcEventOveruseDrainCheck)>) {
        drain_check_run_spaced(
            TimeDelta::from_millis(10),
            |_| max_wait,
            delay_ms,
            feedbacks,
        )
    }

    /// Feeds packets sent `spacing` apart, whose delays come from `delay_ms`,
    /// in the feedbacks of `feedbacks`, with a start bitrate of 330kbps, a round
    /// trip of 50ms, an acknowledged rate that falls from 300kbps by 1kbps per
    /// feedback, so that each cut lowers the estimate, and the drain check's
    /// `max_wait`, which the estimator gets before each feedback, by the index
    /// of the feedback's last packet. A feedback that comes late keeps the time
    /// of the feedback before it. Returns the feedbacks that lowered the estimate, and the
    /// drain check events, each by the index of the feedback's last packet.
    fn drain_check_run_spaced(
        spacing: TimeDelta,
        max_wait: impl Fn(i64) -> Option<TimeDelta>,
        delay_ms: impl Fn(i64) -> i64,
        feedbacks: impl IntoIterator<Item = Vec<i64>>,
    ) -> (Vec<i64>, Vec<(i64, RtcEventOveruseDrainCheck)>) {
        let event_log = Arc::new(RecordingRtcEventLog::default());
        let mut bwe = DelayBasedBwe::new(&FieldTrials::default(), event_log.clone());
        let mut estimate = DataRate::from_kilobits_per_sec(330);
        bwe.set_start_bitrate(estimate);
        bwe.on_rtt_update(TimeDelta::from_millis(50));
        let mut cuts = Vec::new();
        let mut drain_checks = Vec::new();
        let mut feedback_time = Timestamp::from_seconds(100);
        for (n, packets) in feedbacks.into_iter().enumerate() {
            let last = *packets.last().expect("a feedback holds a packet");
            bwe.set_overuse_drain_check_max_wait(max_wait(last));
            let packet_feedbacks = packets
                .into_iter()
                .map(|i| {
                    let send_time = Timestamp::from_seconds(100) + spacing * i;
                    let receive_time = send_time + TimeDelta::from_millis(delay_ms(i));
                    feedback_time = feedback_time.max(receive_time);
                    PacketResult {
                        sent_packet: SentPacket {
                            send_time,
                            size: DataSize::from_bytes(MTU as _),
                            sequence_number: i,
                            ..Default::default()
                        },
                        receive_time,
                        ..Default::default()
                    }
                })
                .collect();
            let feedback = TransportPacketsFeedback {
                feedback_time,
                packet_feedbacks,
                ..Default::default()
            };
            let acked = Some(DataRate::from_kilobits_per_sec(300 - n as i64));
            let result = bwe.incoming_packet_feedback_vector(&feedback, acked, None, None, false);
            if result.updated {
                if result.target_bitrate < estimate {
                    cuts.push(last);
                }
                estimate = result.target_bitrate;
            }
            for event in event_log.take() {
                if let RtcEvent::OveruseDrainCheck(drain_check) = event {
                    drain_checks.push((last, drain_check));
                }
            }
        }
        (cuts, drain_checks)
    }

    /// One feedback for each of `packets`, in their order.
    fn one_each(packets: impl IntoIterator<Item = i64>) -> impl Iterator<Item = Vec<i64>> {
        packets.into_iter().map(|i| vec![i])
    }

    /// One feedback for every 16 of `packets`, in their order.
    fn sixteen_each(packets: std::ops::Range<i64>) -> Vec<Vec<i64>> {
        packets
            .collect::<Vec<_>>()
            .chunks(16)
            .map(<[i64]>::to_vec)
            .collect()
    }

    /// With the drain check, an overuse waits for the delay to fall back.
    ///
    /// The estimate climbs from 330kbps until a rise of 2ms per packet makes
    /// the detector report overuse at packet 22. libwebrtc cuts at packet 26,
    /// a round trip after AIMD's last increase, and again while the overuse
    /// lasts. With a wait of 300ms, a rise that drains from packet 30 on gets
    /// no cut. The wait logs that it ended without a cut when the delay falls
    /// back at packet 39, once, though the detector reports overuse a few
    /// packets longer.
    ///
    /// A rise that goes on cuts at packet 47, the first feedback 300ms after
    /// packet 22's. The rest of the overuse starts no new wait: AIMD cuts again
    /// each round trip, as in libwebrtc, also when the queue drains from
    /// packet 50 on. A queue that stops growing at packet 22 cuts at packet 52,
    /// 300ms later at its slower feedback pace, though the detector calmed
    /// down at packet 40. Each logs one wait that ended with a cut.
    #[test]
    fn overuse_drain_check_cuts_only_a_delay_that_stays() {
        let spike = |i: i64| {
            if i <= 30 {
                2 * i
            } else {
                (60 - 6 * (i - 30)).max(0)
            }
        };
        let growing = |i: i64| 2 * i;
        let standing = |i: i64| (2 * i).min(44);
        let drained_after_cut = |i: i64| {
            if i <= 50 {
                2 * i
            } else {
                (100 - 5 * (i - 50)).max(0)
            }
        };
        let wait = Some(TimeDelta::from_millis(300));
        let ended = |cut| RtcEventOveruseDrainCheck { cut };
        assert_eq!(
            drain_check_run(None, spike, one_each(0..100)),
            (vec![26, 31, 42], vec![])
        );
        assert_eq!(
            drain_check_run(wait, spike, one_each(0..100)),
            (vec![], vec![(39, ended(false))])
        );
        assert_eq!(
            drain_check_run(wait, growing, one_each(0..100)),
            ((47..100).step_by(5).collect(), vec![(47, ended(true))])
        );
        assert_eq!(
            drain_check_run(wait, drained_after_cut, one_each(0..100)),
            (vec![47, 53, 63], vec![(47, ended(true))])
        );
        assert_eq!(
            drain_check_run(wait, standing, one_each(0..100)),
            (vec![52], vec![(52, ended(true))])
        );
    }

    /// An overuse that starts after the one that the drain check cut waits
    /// again, also when both meet in one feedback. A growing delay cuts at
    /// packet 47 and stays at 94ms from packet 48 on, until the detector calms
    /// down at packet 62. In the same feedback, packets 63 to 72 rise by 20ms
    /// each, and the new overuse waits until packet 82.
    #[test]
    fn overuse_drain_check_waits_for_an_overuse_that_starts_within_a_feedback() {
        let delay_ms = |i: i64| match i {
            ..=47 => 2 * i,
            48..=62 => 94,
            _ => 94 + 20 * (i - 62),
        };
        let feedbacks = one_each(0..62)
            .chain([(62..73).collect()])
            .chain(one_each(73..100));
        let wait = Some(TimeDelta::from_millis(300));
        let ended = |cut| RtcEventOveruseDrainCheck { cut };
        assert_eq!(
            drain_check_run(wait, delay_ms, feedbacks),
            (
                [47, 52, 57]
                    .into_iter()
                    .chain((82..100).step_by(2))
                    .collect(),
                vec![(47, ended(true)), (82, ended(true))]
            )
        );
    }

    /// A queue that starts within a feedback waits, though that feedback also
    /// holds packets from before the rise. Feedback comes every 16 packets, and
    /// the delay steps from 0 to a standing 20ms at packet 20. libwebrtc cuts
    /// at the feedback of packets 16 to 31, where the detector reports
    /// overuse. The drain check waits from there and cuts at packet 63, though
    /// the detector calmed down meanwhile.
    #[test]
    fn overuse_drain_check_waits_for_a_rise_within_a_feedback() {
        let delay_ms = |i: i64| if i < 20 { 0 } else { 20 };
        let wait = Some(TimeDelta::from_millis(300));
        assert_eq!(
            drain_check_run(None, delay_ms, sixteen_each(0..100)),
            (vec![31], vec![])
        );
        assert_eq!(
            drain_check_run(wait, delay_ms, sixteen_each(0..100)),
            (
                vec![63],
                vec![(63, RtcEventOveruseDrainCheck { cut: true })]
            )
        );
    }

    /// A feedback that ends a wait without a cut can also start the next wait.
    /// Feedback comes every 16 packets. The delay steps from 0 to 20ms at
    /// packet 20, which waits from the feedback of packet 31 on. It falls back
    /// by packet 37 and rises to a standing 40ms from packet 39 on, in the same
    /// feedback of packets 32 to 47, where libwebrtc cuts for the second time.
    /// That feedback ends the first wait without a cut and starts the second,
    /// which cuts at packet 79.
    #[test]
    fn overuse_drain_check_waits_again_in_the_feedback_that_ends_a_wait() {
        let delay_ms = |i: i64| match i {
            ..=19 => 0,
            20..=33 => 20,
            34..=38 => (20 - 5 * (i - 33)).max(0),
            _ => 40,
        };
        let wait = Some(TimeDelta::from_millis(300));
        let ended = |cut| RtcEventOveruseDrainCheck { cut };
        assert_eq!(
            drain_check_run(None, delay_ms, sixteen_each(0..100)),
            (vec![31, 47], vec![])
        );
        assert_eq!(
            drain_check_run(wait, delay_ms, sixteen_each(0..100)),
            (vec![79], vec![(47, ended(false)), (79, ended(true))])
        );
    }

    /// At low packet rates, the history reaches back before the rise, though
    /// the detector reports it more than 2s later. Packets go out every 200ms,
    /// and the delay steps from 0 to a standing 500ms at the 11th packet.
    /// libwebrtc cuts from the 23rd packet on, where the detector reports
    /// overuse. The drain check waits from there and cuts at the 25th, after
    /// which AIMD cuts each round trip. The same holds when two packets, 1ms
    /// apart, go out every 200ms: the detector counts each pair as one sample.
    #[test]
    fn overuse_drain_check_reaches_back_before_a_slow_rise() {
        let wait = Some(TimeDelta::from_millis(300));
        let ended = |cut| RtcEventOveruseDrainCheck { cut };
        let delay_ms = |i: i64| if i < 200 { 0 } else { 500 };
        let singles = || one_each((0..100).map(|k| 20 * k));
        assert_eq!(
            drain_check_run(None, delay_ms, singles()),
            ((440..600).step_by(20).collect(), vec![])
        );
        assert_eq!(
            drain_check_run(wait, delay_ms, singles()),
            ((480..600).step_by(20).collect(), vec![(480, ended(true))])
        );
        let ms = TimeDelta::from_millis(1);
        let delay_ms = |i: i64| if i < 2000 { 0 } else { 500 };
        let pairs = || (0..100).map(|k| vec![200 * k, 200 * k + 1]);
        assert_eq!(
            drain_check_run_spaced(ms, |_| None, delay_ms, pairs()),
            ((4401..6000).step_by(200).collect(), vec![])
        );
        assert_eq!(
            drain_check_run_spaced(ms, |_| wait, delay_ms, pairs()),
            (
                (4801..6000).step_by(200).collect(),
                vec![(4801, ended(true))]
            )
        );
    }

    /// While the drain check holds, the delay-based update logs the held
    /// estimate, also when the first feedback already overuses and no event
    /// has logged the estimate before. One feedback holds 30 packets of
    /// [`growing_delay_feedback`], whose delay makes the detector overuse from
    /// packet 22 on. libwebrtc cuts the start bitrate of 330kbps to 250kbps.
    /// With a wait, the estimate stays at 330kbps. Without a start bitrate,
    /// AIMD has no estimate yet, so the held update logs 0, as libwebrtc does
    /// before its first estimate.
    #[test]
    fn overuse_drain_check_logs_the_held_estimate() {
        let delay_based_events = |start_bitrate: Option<i64>, max_wait| {
            let event_log = Arc::new(RecordingRtcEventLog::default());
            let mut bwe = DelayBasedBwe::new(
                &FieldTrials {
                    overuse_drain_check: OveruseDrainCheckSettings {
                        max_wait,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                event_log.clone(),
            );
            if let Some(start_bitrate) = start_bitrate {
                bwe.set_start_bitrate(DataRate::from_kilobits_per_sec(start_bitrate));
            }
            let packet_feedbacks: Vec<_> = (0..30)
                .flat_map(|i| growing_delay_feedback(i).packet_feedbacks)
                .collect();
            let feedback = TransportPacketsFeedback {
                feedback_time: packet_feedbacks.last().unwrap().receive_time,
                packet_feedbacks,
                ..Default::default()
            };
            let acked = Some(DataRate::from_kilobits_per_sec(300));
            bwe.incoming_packet_feedback_vector(&feedback, acked, None, None, false);
            event_log.take()
        };
        let wait = Some(TimeDelta::from_millis(300));
        assert_eq!(
            delay_based_events(Some(330), None),
            [delay_based(250_000, BandwidthUsage::Overusing)]
        );
        assert_eq!(
            delay_based_events(Some(330), wait),
            [delay_based(330_000, BandwidthUsage::Overusing)]
        );
        assert_eq!(
            delay_based_events(None, wait),
            [delay_based(0, BandwidthUsage::Overusing)]
        );
    }

    /// The wait can change while the estimator runs. A spike rises from packet
    /// 250 on and falls back after packet 280, and libwebrtc cuts from packet
    /// 261 on. Turned on at packet 20, more than 2s before, the wait lets it
    /// drain without a cut. Turned on at packet 200, or at 255 during the rise,
    /// the history may not reach back before the rise yet, so the whole
    /// overuse acts as in libwebrtc. A growing delay waits from packet 22 on
    /// and cuts at packet 47 with a wait of 300ms. Turned off at packet 31,
    /// the wait ends without an event, and AIMD cuts from packet 31 on each
    /// round trip, as in libwebrtc. Turned on at packet 10 and followed by a
    /// pause of 2.8s, the stream timeout restarts the history with the
    /// detector, so a growing delay after the pause waits and cuts at packet
    /// 347, as when the check runs from the start.
    /// Changed at packet 30, the running wait takes the new length: 200ms cut
    /// at packet 39, and 600ms at packet 72.
    #[test]
    fn overuse_drain_check_changes_while_running() {
        let late_spike = |i: i64| match i {
            ..=249 => 0,
            250..=280 => 2 * (i - 250),
            _ => (60 - 6 * (i - 280)).max(0),
        };
        let ten_ms = TimeDelta::from_millis(10);
        let wait = Some(TimeDelta::from_millis(300));
        let libwebrtc_cuts = vec![261, 266, 271, 276, 281];
        assert_eq!(
            drain_check_run(None, late_spike, one_each(0..300)),
            (libwebrtc_cuts.clone(), vec![])
        );
        let on_at = |at: i64| move |i: i64| if i < at { None } else { wait };
        assert_eq!(
            drain_check_run_spaced(ten_ms, on_at(20), late_spike, one_each(0..300)),
            (
                vec![],
                vec![(289, RtcEventOveruseDrainCheck { cut: false })]
            )
        );
        for at in [200, 255] {
            assert_eq!(
                drain_check_run_spaced(ten_ms, on_at(at), late_spike, one_each(0..300)),
                (libwebrtc_cuts.clone(), vec![])
            );
        }
        let growing = |i: i64| 2 * i;
        let off_at_31 = |i: i64| if i < 31 { wait } else { None };
        assert_eq!(
            drain_check_run_spaced(ten_ms, off_at_31, growing, one_each(0..100)),
            ((31..100).step_by(5).collect(), vec![])
        );
        let paused = one_each((0..20).chain(300..400));
        let growing_after_pause = |i: i64| if i < 300 { 0 } else { 2 * (i - 300) };
        assert_eq!(
            drain_check_run_spaced(ten_ms, on_at(10), growing_after_pause, paused),
            (
                (347..400).step_by(5).collect(),
                vec![(347, RtcEventOveruseDrainCheck { cut: true })]
            )
        );
        for (changed_ms, first_cut) in [(200, 39), (600, 72)] {
            let changed_at_30 = |i: i64| {
                Some(TimeDelta::from_millis(if i < 30 {
                    300
                } else {
                    changed_ms
                }))
            };
            assert_eq!(
                drain_check_run_spaced(ten_ms, changed_at_30, growing, one_each(0..100)),
                (
                    (first_cut..100).step_by(5).collect(),
                    vec![(first_cut, RtcEventOveruseDrainCheck { cut: true })]
                )
            );
        }
    }

    /// A late feedback with a packet sent before the delay rose does not end a
    /// wait. When packet 5, with a delay of 10ms, comes after packet 30, the
    /// growing delay of 2ms per packet still cuts first at packet 48. If its
    /// low delay counted, packet 5 would end the wait without a cut, and the
    /// first cut would come only at packet 56.
    #[test]
    fn overuse_drain_check_skips_late_packets() {
        let late = (0..5).chain(6..31).chain([5]).chain(31..100);
        let wait = Some(TimeDelta::from_millis(300));
        assert_eq!(
            drain_check_run(wait, |i| 2 * i, one_each(late)),
            (
                (48..100).step_by(5).collect(),
                vec![(48, RtcEventOveruseDrainCheck { cut: true })]
            )
        );
    }

    /// The history keeps the delay from before a rise up to the packet where
    /// the detector first reports it, also when the rest of that feedback
    /// adds samples. With a detector window of 40 samples, one packet every
    /// 50ms and three to a feedback, the delay steps from 0 to a standing
    /// 1,500ms at packet 3. The detector first reports overuse at packet 42,
    /// in the feedback of packets 42 to 44, and libwebrtc cuts there. The
    /// drain check waits from there and cuts 300ms later, in the feedback of
    /// packets 48 to 50. Cuts and events go by a feedback's last packet.
    #[test]
    fn overuse_drain_check_keeps_the_delay_before_a_rise_through_the_feedback() {
        let cuts_and_drain_checks = |max_wait| {
            let event_log = Arc::new(RecordingRtcEventLog::default());
            let field_trials = FieldTrials {
                trendline_estimator_settings: TrendlineEstimatorSettings {
                    window_size: 40,
                    ..Default::default()
                },
                overuse_drain_check: OveruseDrainCheckSettings {
                    max_wait,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bwe = DelayBasedBwe::new(&field_trials, event_log.clone());
            bwe.set_start_bitrate(DataRate::from_kilobits_per_sec(330));
            bwe.on_rtt_update(TimeDelta::from_millis(50));
            let mut estimate = DataRate::from_kilobits_per_sec(330);
            let (mut cuts, mut drain_checks) = (Vec::new(), Vec::new());
            for first in (0..90).step_by(3) {
                let packet_feedbacks: Vec<_> = (first..first + 3)
                    .map(|i| {
                        let send_time =
                            Timestamp::from_seconds(100) + TimeDelta::from_millis(50 * i);
                        let delay = TimeDelta::from_millis(if i < 3 { 0 } else { 1500 });
                        PacketResult {
                            sent_packet: SentPacket {
                                send_time,
                                size: DataSize::from_bytes(1200),
                                sequence_number: i,
                                ..Default::default()
                            },
                            receive_time: send_time + delay,
                            ..Default::default()
                        }
                    })
                    .collect();
                let feedback = TransportPacketsFeedback {
                    feedback_time: packet_feedbacks.last().unwrap().receive_time,
                    packet_feedbacks,
                    ..Default::default()
                };
                let acked = Some(DataRate::from_kilobits_per_sec(96));
                let result =
                    bwe.incoming_packet_feedback_vector(&feedback, acked, None, None, false);
                if result.updated && result.target_bitrate < estimate {
                    cuts.push(first + 2);
                }
                if result.updated {
                    estimate = result.target_bitrate;
                }
                for event in event_log.take() {
                    if let RtcEvent::OveruseDrainCheck(drain_check) = event {
                        drain_checks.push((first + 2, drain_check));
                    }
                }
            }
            (cuts, drain_checks)
        };
        assert_eq!(cuts_and_drain_checks(None), (vec![44], vec![]));
        assert_eq!(
            cuts_and_drain_checks(Some(TimeDelta::from_millis(300))),
            (
                vec![50],
                vec![(50, RtcEventOveruseDrainCheck { cut: true })]
            )
        );
    }

    /// The history stays bounded whatever receive times the feedback reports,
    /// as when a receiver controls them. Packets go out every 10ms, one per
    /// feedback, for 100s. With one receive time for all of them, the detector
    /// gets no sample. With a receive time that moves on by 1s every 100
    /// packets, it gets one sample a second, so the detector's window of 20
    /// samples spans 20s. The history then holds one entry and the newest, or
    /// the 22 entries with the samples that it needs and the newest.
    #[test]
    fn overuse_drain_check_history_stays_bounded() {
        let longest_history = |receive_ms: fn(i64) -> i64| {
            let mut bwe = DelayBasedBwe::new(
                &FieldTrials::default(),
                Arc::new(RecordingRtcEventLog::default()),
            );
            bwe.set_overuse_drain_check_max_wait(Some(TimeDelta::from_millis(300)));
            let start = Timestamp::from_seconds(100);
            let mut longest = 0;
            for i in 0..10_000 {
                let receive_time = start + TimeDelta::from_millis(receive_ms(i));
                let feedback = TransportPacketsFeedback {
                    feedback_time: receive_time,
                    packet_feedbacks: vec![PacketResult {
                        sent_packet: SentPacket {
                            send_time: start + TimeDelta::from_millis(10 * i),
                            size: DataSize::from_bytes(MTU as _),
                            sequence_number: i,
                            ..Default::default()
                        },
                        receive_time,
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                bwe.incoming_packet_feedback_vector(&feedback, None, None, None, false);
                longest = longest.max(bwe.recent_delays.len());
            }
            longest
        };
        assert_eq!(longest_history(|_| 0), 2);
        assert_eq!(longest_history(|i| 1000 * (i / 100)), 23);
    }

    /// A stream timeout ends a wait without an event, as it resets the delay
    /// detectors. A growing delay that waits from packet 22 on, then a pause of
    /// 2.7s and a delay of 15ms, cuts nothing.
    #[test]
    fn overuse_drain_check_ends_on_stream_timeout() {
        let paused = (0..31).chain(300..320);
        let wait = Some(TimeDelta::from_millis(300));
        let delay_ms = |i: i64| if i <= 30 { 2 * i } else { 15 };
        assert_eq!(
            drain_check_run(wait, delay_ms, one_each(paused)),
            (vec![], vec![])
        );
    }

    /// At startup, the history reaches back before a rise that comes soon.
    /// Packets go out every 100ms, three to a feedback, and the delay steps
    /// from 0 to a standing 800ms at the 4th packet. libwebrtc cuts from the
    /// 24th packet on. The drain check waits from there and cuts at the 27th.
    #[test]
    fn overuse_drain_check_keeps_the_delay_before_an_early_rise() {
        let wait = Some(TimeDelta::from_millis(300));
        let delay_ms = |i: i64| if i < 30 { 0 } else { 800 };
        let feedbacks = || (0..60).map(|k| vec![30 * k, 30 * k + 10, 30 * k + 20]);
        assert_eq!(
            drain_check_run(None, delay_ms, feedbacks()),
            (vec![230, 260, 290], vec![])
        );
        assert_eq!(
            drain_check_run(wait, delay_ms, feedbacks()),
            (
                vec![260, 290],
                vec![(260, RtcEventOveruseDrainCheck { cut: true })]
            )
        );
    }

    /// A stream timeout drops the delay history. Each packet comes 3s after
    /// the one before, so it times the stream out and adds no detector sample.
    /// Without the reset, the history would keep every packet.
    #[test]
    fn overuse_drain_check_drops_the_history_on_stream_timeout() {
        let mut bwe = DelayBasedBwe::new(
            &FieldTrials::default(),
            Arc::new(RecordingRtcEventLog::default()),
        );
        bwe.set_overuse_drain_check_max_wait(Some(TimeDelta::from_millis(300)));
        for k in 0..50 {
            let feedback = growing_delay_feedback(300 * k);
            bwe.incoming_packet_feedback_vector(&feedback, None, None, None, false);
            assert_eq!(bwe.recent_delays.len(), 1);
        }
    }

    /// The delay detectors keep the configured trendline settings when the
    /// first feedback resets them.
    ///
    /// A trendline estimator fits a trend only once its window is full. With
    /// the default window of 20 packets, the growing delay shows as overuse
    /// within 60 packets, and with a window of 100 packets it does not.
    #[test]
    fn delay_detectors_keep_trendline_settings_on_reset() {
        assert!(detects_overuse_on_growing_delay(
            TrendlineEstimatorSettings::default()
        ));
        assert!(!detects_overuse_on_growing_delay(
            TrendlineEstimatorSettings {
                window_size: 100,
                ..Default::default()
            }
        ));
    }
} // namespace webrtc
