[![crates.io](https://img.shields.io/crates/v/goog_cc)](https://crates.io/crates/goog_cc)
[![docs.rs](https://img.shields.io/docsrs/goog_cc)](https://docs.rs/goog_cc)

# Google Congestion Control

This crate is a Rust port of the [Google Congestion Control](https://webrtc.googlesource.com/src/+/refs/heads/main/modules/congestion_controller/goog_cc/) (GCC) implementation from the WebRTC project.
No more painful linking against libwebrtc.

Google Congestion Control is the congestion control algorithm used in WebRTC.
It is a hybrid algorithm that combines the strengths of delay-based and loss-based congestion control.
The end goal is minimum latency and to avoid buffer-bloat as much as possible.

All licensing from the original source code is preserved under a BSD-style license.
Thanks to the WebRTC project authors for their hard work on this implementation.
All I did was port it to Rust.

## Updates
I will periodically update this crate with the latest changes from the WebRTC project.

The current version: [3075edeba1](https://webrtc.googlesource.com/src/+/3075edeba1) (2026-11-04)

## Notable Changes
**NetworkStateEstimator and NetworkStatePredictor have been removed.**
They are not implemented in the WebRTC source code and are flagged with a "subject to change" comment.
I think this is a back-door for Google to tweak the congestion control algorithm?

**FieldTrials is a type-safe struct instead of a string.**
The original implementation uses a string to represent field trials.
This was quite error-prone as many trials do not match the cooresponding field name.
I decided to create a [FieldTrials](experiments::FieldTrials) struct to represent field trials in a type-safe way.

**RTC_LOG has been replaced with [tracing].**
Use [tracing_subscriber](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/index.html) to enable and configure the logger.

**`StreamsConfig::app_limited_demand` is not in libwebrtc.**
A sender that has little to send, such as a relay whose receiver shows small video tiles, sets it to that rate.
Delay-based cuts then stop at 85% of it for three seconds after the last cut from an estimate that covered it, and the sender pads nothing meanwhile.
The three seconds end early when packets that left close together show that the link is slower than that rate.
It is off by default.
