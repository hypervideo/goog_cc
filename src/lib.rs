//! # Google Congestion Control
//!
//! This crate is a Rust port of the [Google Congestion Control](https://webrtc.googlesource.com/src/+/refs/heads/main/modules/congestion_controller/goog_cc/) (GCC) implementation from the WebRTC project.
//! No more painful linking against libwebrtc.
//!
//! Google Congestion Control is the congestion control algorithm used in WebRTC.
//! It is a hybrid algorithm that combines the strengths of delay-based and loss-based congestion control.
//! The end goal is minimum latency and to avoid buffer-bloat as much as possible.
//!
//! All licensing from the original source code is preserved under a BSD-style license.
//! Thanks to the WebRTC project authors for their hard work on this implementation.
//! All I did was port it to Rust.
//!
//! ## Notable Changes
//! **NetworkStateEstimator and NetworkStatePredictor have been removed.**
//! They are not implemented in the WebRTC source code and are flagged with a "subject to change" comment.
//! I think this is a back-door for Google to tweak the congestion control algorithm?
//!
//! **FieldTrials is a type-safe struct instead of a string.**
//! The original implementation uses a string to represent field trials.
//! This was quite error-prone as many trials do not match the cooresponding field name.
//! I decided to create a [FieldTrials](experiments::FieldTrials) struct to represent field trials in a type-safe way.
//!
//! **RTC_LOG has been replaced with [tracing].**
//! Use [tracing_subscriber](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/index.html) to enable and configure the logger.
//!
//! **`StreamsConfig::app_limited_demand` is not in libwebrtc.**
//! A sender that has little to send, such as a relay whose receiver shows small video tiles, sets it to that rate.
//! Delay-based cuts then stop at 85% of it for three seconds after the last cut from an estimate that covered it, and the sender pads nothing meanwhile.
//! The three seconds end early when packets that left close together show that the link is slower than that rate.
//! It is off by default.

mod api;
mod logging;

/// [FieldTrials](experiments::FieldTrials) and dynamic configuration.
pub mod experiments;

// We inline goog_cc modules to avoid goog_cc::goog_cc logging prefix.
mod acknowledged_bitrate_estimator;
mod acknowledged_bitrate_estimator_interface;
mod alr_detector;
mod bitrate_estimator;
mod congestion_window_pushback_controller;
mod delay_based_bwe;
mod delay_increase_detector_interface;
mod goog_cc_network_control;
mod inter_arrival_delta;
mod link_capacity_estimator;
mod loss_based_bwe_v2;
mod pacing;
mod probe_bitrate_estimator;
mod probe_controller;
mod remote_bitrate_estimator;
mod robust_throughput_estimator;
mod send_side_bandwidth_estimation;
mod slow_link_detector;
mod trendline_estimator;

use acknowledged_bitrate_estimator::*;
use acknowledged_bitrate_estimator_interface::*;
use alr_detector::*;
use bitrate_estimator::*;
use congestion_window_pushback_controller::*;
use delay_based_bwe::*;
use delay_increase_detector_interface::*;
use inter_arrival_delta::*;
use link_capacity_estimator::*;
use loss_based_bwe_v2::*;
use probe_controller::*;
use robust_throughput_estimator::*;
use send_side_bandwidth_estimation::*;
use trendline_estimator::*;

// Selectively export the public API.
pub use api::{network_control, rtc_event_log, transport, units};
pub use goog_cc_network_control::{GoogCcConfig, GoogCcNetworkController};
pub use probe_bitrate_estimator::{
    ProbeBitrateEstimator, ProbeClusterObservation, ProbeClusterStatus,
};
pub use remote_bitrate_estimator::{
    AIMD_DECREASE_OFFSET, AIMD_DEFAULT_BACKOFF_FACTOR, AIMD_INCREASE_LIMIT_FACTOR,
    AIMD_INCREASE_LIMIT_OFFSET, APP_LIMITED_CUT_HOLD,
};
pub use {
    alr_detector::AlrDetectorConfig, bitrate_estimator::BitrateEstimatorConfig,
    delay_based_bwe::BweSeparateAudioPacketsSettings,
    goog_cc_network_control::SafeResetOnRouteChange, loss_based_bwe_v2::LossBasedBweV2Config,
    probe_controller::ProbeControllerConfig,
    robust_throughput_estimator::RobustThroughputEstimatorSettings,
    send_side_bandwidth_estimation::BweLossExperiment,
    send_side_bandwidth_estimation::RttBasedBackoffConfig,
    trendline_estimator::TrendlineEstimatorSettings,
};
