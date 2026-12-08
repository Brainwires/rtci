//! libwebrtc's `modules/congestion_controller/goog_cc/loss_based_bwe_v2_test.cc` (a222406d),
//! replayed: the same configurations, the same feedback, the outcomes that file asserts. Each
//! test names the libwebrtc test it replays. Rates are compared to within one bit per second,
//! for libwebrtc's integer `DataRate` against this estimator's `f64`.

use super::*;
use rtcp::transport_feedbacks::cc_feedback_report::Ecn;

/// `kObservationDurationLowerBound`.
const OBSERVATION: Duration = Duration::from_millis(250);
/// `kDelayedIncreaseWindow`.
const DELAYED_INCREASE_WINDOW: Duration = Duration::from_millis(300);
/// `kPacketSize`.
const PACKET_SIZE: usize = 15_000;
/// libwebrtc's tests loop "until the state changes"; a replay that never gets there fails
/// instead of hanging.
const MAX_FEEDBACK: usize = 1_000;

fn kbps(rate: f64) -> f64 {
    rate * 1000.0
}

#[track_caller]
fn assert_rate(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() <= 1.0,
        "{actual} bit/s, expected {expected}"
    );
}

/// `Config(enabled=true, valid=true)` of the libwebrtc test fixture.
fn config() -> LossBasedBweV2Config {
    LossBasedBweV2Config {
        bandwidth_rampup_upper_bound_factor: 1.2,
        candidate_factors: vec![1.1, 1.0, 0.95],
        higher_bandwidth_bias_factor: 0.01,
        inherent_loss_lower_bound: 0.001,
        inherent_loss_upper_bound_bandwidth_balance: kbps(14.0),
        inherent_loss_upper_bound_offset: 0.9,
        initial_inherent_loss_estimate: 0.01,
        newton_iterations: 2,
        newton_step_size: 0.4,
        observation_window_size: 15,
        sending_rate_smoothing_factor: 0.01,
        instant_upper_bound_temporal_weight_factor: 0.97,
        instant_upper_bound_bandwidth_balance: kbps(90.0),
        instant_upper_bound_loss_offset: 0.1,
        temporal_weight_factor: 0.98,
        min_num_observations: 1,
        observation_duration_lower_bound: OBSERVATION,
        max_increase_factor: 1.5,
        delayed_increase_window: DELAYED_INCREASE_WINDOW,
        ..LossBasedBweV2Config::default()
    }
}

/// `ShortObservationConfig("")`: the defaults with one observation enough and a window of two.
fn short_observation() -> LossBasedBweV2Config {
    LossBasedBweV2Config {
        min_num_observations: 1,
        observation_window_size: 2,
        ..LossBasedBweV2Config::default()
    }
}

fn estimator(config: LossBasedBweV2Config) -> LossBasedBweV2 {
    LossBasedBweV2::new(config).expect("a valid configuration")
}

/// The fixture's packet results, numbered as one transport-wide sequence.
struct Feedback {
    epoch: Instant,
    next: u64,
}

impl Feedback {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            next: 0,
        }
    }

    fn at(&self, offset: Duration) -> Instant {
        self.epoch + offset
    }

    fn packet(&mut self, sent: Duration, size: usize, arrived: bool) -> PacketReport {
        let id = self.next;
        self.next += 1;
        PacketReport {
            ssrc: 1,
            id,
            rtp_sequence_number: id as u16,
            is_twcc: true,
            twcc_sequence_number: id as u16,
            size,
            arrived,
            departure: self.at(sent),
            arrival: arrived.then_some(sent + OBSERVATION),
            ecn: Ecn::default(),
        }
    }

    /// `CreatePacketResultsWithReceivedPackets`: two packets `OBSERVATION` apart, both received.
    fn received(&mut self, first: Duration) -> Vec<PacketReport> {
        vec![
            self.packet(first, PACKET_SIZE, true),
            self.packet(first + OBSERVATION, PACKET_SIZE, true),
        ]
    }

    /// `CreatePacketResultsWith10pPacketLossRate`: ten packets, the last lost (of
    /// `lost_size` bytes).
    fn loss_10(&mut self, first: Duration, lost_size: usize) -> Vec<PacketReport> {
        (0..10u32)
            .map(|i| {
                let lost = i == 9;
                self.packet(
                    first + OBSERVATION * i,
                    if lost { lost_size } else { PACKET_SIZE },
                    !lost,
                )
            })
            .collect()
    }

    /// `CreatePacketResultsWith50pPacketLossRate`: two packets, the second lost.
    fn loss_50(&mut self, first: Duration) -> Vec<PacketReport> {
        vec![
            self.packet(first, PACKET_SIZE, true),
            self.packet(first + OBSERVATION, PACKET_SIZE, false),
        ]
    }

    /// `CreatePacketResultsWith100pLossRate`: `count` packets, all lost.
    fn loss_100(&mut self, first: Duration, count: u32) -> Vec<PacketReport> {
        let mut packets: Vec<PacketReport> = (0..count - 1)
            .map(|i| self.packet(first + Duration::from_millis(10) * i, PACKET_SIZE, false))
            .collect();
        packets.push(self.packet(first + OBSERVATION, PACKET_SIZE, false));
        packets
    }
}

const INFINITE: f64 = f64::INFINITY;

/// `DisabledWhenGivenNonValidConfigurationValues`, `DisabledWhenGivenNonPositiveCandidateFactor`,
/// `DisabledWhenGivenConfigurationThatDoesNotAllowGeneratingCandidates`.
#[test]
fn an_invalid_configuration_is_refused() {
    assert!(LossBasedBweV2::new(config()).is_some());
    assert!(LossBasedBweV2::new(LossBasedBweV2Config::default()).is_some());
    let invalid = LossBasedBweV2Config {
        bandwidth_rampup_upper_bound_factor: 0.0,
        ..config()
    };
    assert!(LossBasedBweV2::new(invalid).is_none());
    let negative = LossBasedBweV2Config {
        candidate_factors: vec![-1.3, 1.1],
        ..LossBasedBweV2Config::default()
    };
    assert!(LossBasedBweV2::new(negative).is_none());
    let no_candidates = LossBasedBweV2Config {
        candidate_factors: vec![1.0],
        append_acknowledged_rate_candidate: false,
        append_delay_based_estimate_candidate: false,
        ..LossBasedBweV2Config::default()
    };
    assert!(LossBasedBweV2::new(no_candidates).is_none());
}

/// `NoBandwidthEstimateGivenNoInitialization`, `NoBandwidthEstimateGivenNotEnoughFeedback`:
/// until it is ready the estimate is the delay-based one.
#[test]
fn it_is_the_delay_based_estimate_until_ready() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        min_num_observations: 3,
        ..config()
    });
    assert!(!bwe.is_ready());
    assert_eq!(INFINITE, bwe.bandwidth_estimate());
    bwe.update(&feedback.received(Duration::ZERO), kbps(600.0), false);
    assert!(!bwe.is_ready());
    assert_eq!(kbps(600.0), bwe.bandwidth_estimate());
    assert_eq!(LossBasedState::DelayBasedEstimate, bwe.state());
}

/// `SetValueIsTheEstimateUntilAdditionalFeedbackHasBeenReceived`.
#[test]
fn a_set_value_is_the_estimate_until_more_feedback() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let second = feedback.received(2 * OBSERVATION);
    let mut bwe = estimator(config());
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(&first, INFINITE, false);
    assert_ne!(kbps(600.0), bwe.bandwidth_estimate());
    bwe.set_bandwidth_estimate(kbps(600.0));
    assert_eq!(kbps(600.0), bwe.bandwidth_estimate());
    bwe.update(&second, INFINITE, false);
    assert_ne!(kbps(600.0), bwe.bandwidth_estimate());
}

/// `SetAcknowledgedBitrateOnlyAffectsTheBweWhenAdditionalFeedbackIsGiven`: 600 kbit/s grows by
/// the highest candidate factor, 1.1, to 660 on a clean observation.
#[test]
fn the_acknowledged_rate_counts_from_the_next_feedback() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let second = feedback.received(2 * OBSERVATION);
    let mut one = estimator(config());
    let mut two = estimator(config());
    one.set_bandwidth_estimate(kbps(600.0));
    two.set_bandwidth_estimate(kbps(600.0));
    one.update(&first, INFINITE, false);
    two.update(&first, INFINITE, false);
    assert_rate(one.bandwidth_estimate(), kbps(660.0));
    one.set_acknowledged_bitrate(kbps(900.0));
    assert_rate(one.bandwidth_estimate(), kbps(660.0));
    one.update(&second, INFINITE, false);
    two.update(&second, INFINITE, false);
    assert_ne!(one.bandwidth_estimate(), two.bandwidth_estimate());
}

/// `BandwidthEstimateIsCappedToBeTcpFairGivenTooHighLossRate`: all lost, the instant upper bound
/// is 90 kbit/s / (1.0 - 0.1) = 100 kbit/s.
#[test]
fn too_high_a_loss_caps_the_estimate_tcp_fair() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(config());
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(&feedback.loss_100(Duration::ZERO, 2), INFINITE, false);
    assert_rate(bwe.bandwidth_estimate(), kbps(100.0));
}

/// `BandwidthEstimateCappedByDelayBasedEstimateWhenNetworkNormal`.
#[test]
fn a_normal_network_is_capped_by_the_delay_based_estimate() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let second = feedback.received(2 * OBSERVATION);
    let mut bwe = estimator(config());
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(&first, INFINITE, false);
    assert!(bwe.bandwidth_estimate() > kbps(600.0));
    bwe.update(&second, kbps(500.0), false);
    assert_rate(bwe.bandwidth_estimate(), kbps(500.0));
}

/// `UseAckedBitrateForEmegencyBackOff`.
#[test]
fn persistent_loss_backs_off_to_the_acknowledged_rate() {
    let mut feedback = Feedback::new();
    let first = feedback.loss_50(Duration::ZERO);
    let second = feedback.loss_100(2 * OBSERVATION, 2);
    let mut bwe = estimator(config());
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(300.0));
    bwe.update(&first, INFINITE, false);
    bwe.update(&second, INFINITE, false);
    assert!(bwe.bandwidth_estimate() <= kbps(300.0));
}

/// `NoBweChangeIfObservationDurationUnchanged`.
#[test]
fn the_same_feedback_twice_changes_nothing() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let mut bwe = estimator(config());
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(300.0));
    bwe.update(&first, INFINITE, false);
    let estimate = bwe.bandwidth_estimate();
    bwe.update(&first, INFINITE, false);
    assert_eq!(estimate, bwe.bandwidth_estimate());
}

/// `NoBweChangeIfObservationDurationIsSmallAndNetworkNormal`,
/// `NoBweIncreaseIfObservationDurationIsSmallAndNetworkUnderusing`.
#[test]
fn feedback_shorter_than_an_observation_changes_nothing() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let second = feedback.received(OBSERVATION - Duration::from_millis(1));
    let mut bwe = estimator(config());
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(&first, INFINITE, false);
    let estimate = bwe.bandwidth_estimate();
    bwe.update(&second, INFINITE, false);
    assert_eq!(estimate, bwe.bandwidth_estimate());
}

/// `IncreaseToDelayBasedEstimateIfNoLossOrDelayIncrease`.
#[test]
fn without_loss_it_rises_to_the_delay_based_estimate() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let second = feedback.received(2 * OBSERVATION);
    let mut bwe = estimator(config());
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(&first, kbps(5000.0), false);
    assert_rate(bwe.bandwidth_estimate(), kbps(5000.0));
    bwe.update(&second, kbps(5000.0), false);
    assert_rate(bwe.bandwidth_estimate(), kbps(5000.0));
}

/// `IncreaseByHoldFactorAfterLossBasedBweBacksOff`: the first increase after a back-off is
/// `BwRampupUpperBoundInHoldFactor` (1.2) times where it backed off to.
#[test]
fn the_first_increase_after_a_back_off_is_the_hold_factor() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(short_observation());
    let delay_based = kbps(5000.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(100.0));
    bwe.update(&feedback.loss_100(Duration::ZERO, 2), delay_based, false);
    let at_loss = bwe.bandwidth_estimate();
    let mut count = 2u32;
    while bwe.state() != LossBasedState::IncreaseUsingPadding {
        assert!((count as usize) < MAX_FEEDBACK, "never increased");
        bwe.update(&feedback.received(OBSERVATION * count), delay_based, false);
        count += 1;
    }
    assert_rate(bwe.bandwidth_estimate(), at_loss * 1.2);
}

/// `LossBasedStateIsDelayBasedEstimateAfterNetworkRecovering`.
#[test]
fn a_recovered_network_is_delay_based_again() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        candidate_factors: vec![100.0, 1.0, 0.5],
        instant_upper_bound_bandwidth_balance: kbps(10_000.0),
        max_increase_factor: 100.0,
        not_increase_if_inherent_loss_less_than_average_loss: false,
        ..short_observation()
    });
    let delay_based = kbps(600.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(300.0));
    bwe.update(&feedback.loss_100(Duration::ZERO, 2), delay_based, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    bwe.set_acknowledged_bitrate(kbps(600.0));
    bwe.update(&feedback.received(OBSERVATION), delay_based, false);
    assert_eq!(LossBasedState::DelayBasedEstimate, bwe.state());
    bwe.set_acknowledged_bitrate(kbps(600.0));
    bwe.update(&feedback.received(OBSERVATION * 2), delay_based, false);
    assert_eq!(LossBasedState::DelayBasedEstimate, bwe.state());
}

/// `LossBasedStateIsNotDelayBasedEstimateIfDelayBasedEstimateInfinite`.
#[test]
fn without_a_delay_based_estimate_it_stays_loss_limited() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        candidate_factors: vec![100.0, 1.0, 0.5],
        instant_upper_bound_bandwidth_balance: kbps(10_000.0),
        max_increase_factor: 100.0,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(&feedback.loss_100(Duration::ZERO, 2), INFINITE, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    bwe.set_acknowledged_bitrate(kbps(600.0));
    bwe.update(&feedback.received(OBSERVATION), INFINITE, false);
    assert_ne!(LossBasedState::DelayBasedEstimate, bwe.state());
}

/// `IncreaseByFactorOfAckedBitrateAfterLossBasedBweBacksOff`.
#[test]
fn after_a_back_off_an_increase_is_bounded_by_the_acknowledged_rate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        loss_threshold_of_high_bandwidth_preference: 0.99,
        bandwidth_rampup_upper_bound_factor: 1.2,
        instant_upper_bound_bandwidth_balance: kbps(10_000.0),
        ..short_observation()
    });
    let delay_based = kbps(5000.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(300.0));
    bwe.update(&feedback.loss_100(Duration::ZERO, 2), delay_based, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    let estimate_1 = bwe.bandwidth_estimate();
    assert!(estimate_1 < kbps(600.0));
    bwe.set_acknowledged_bitrate(estimate_1 * 0.9);
    let mut count = 1u32;
    while bwe.state() != LossBasedState::IncreaseUsingPadding {
        assert!((count as usize) < MAX_FEEDBACK, "never increased");
        bwe.update(&feedback.received(OBSERVATION * count), delay_based, false);
        count += 1;
    }
    // Capped by the acknowledged rate times BwRampupUpperBoundFactor.
    let increased = bwe.bandwidth_estimate();
    assert_rate(increased, estimate_1 * 0.9 * 1.2);
    // A lower acknowledged rate without loss does not lower the estimate.
    bwe.set_acknowledged_bitrate(estimate_1 * 0.9);
    bwe.update(&feedback.received(OBSERVATION * count), delay_based, false);
    assert_eq!(increased, bwe.bandwidth_estimate());
}

/// `EnsureIncreaseEvenIfAckedBitrateBound`: one bit per second more, so the state turns.
#[test]
fn the_state_turns_to_increasing_even_when_bounded_by_the_acknowledged_rate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        loss_threshold_of_high_bandwidth_preference: 0.99,
        bandwidth_rampup_upper_bound_factor: 1.2,
        instant_upper_bound_bandwidth_balance: kbps(10_000.0),
        ..short_observation()
    });
    let delay_based = kbps(5000.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(300.0));
    bwe.update(&feedback.loss_100(Duration::ZERO, 2), delay_based, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    let estimate_1 = bwe.bandwidth_estimate();
    assert!(estimate_1 < kbps(600.0));
    bwe.set_acknowledged_bitrate(estimate_1 / 2.0);
    let mut count = 1u32;
    while bwe.state() != LossBasedState::IncreaseUsingPadding {
        assert!((count as usize) < MAX_FEEDBACK, "never increased");
        bwe.update(&feedback.received(OBSERVATION * count), delay_based, false);
        count += 1;
    }
    assert_rate(bwe.bandwidth_estimate(), estimate_1 + 1.0);
}

/// `EstimateBitrateIsBoundedDuringDelayedWindowAfterLossBasedBweBacksOff`.
#[test]
fn the_estimate_is_bounded_in_the_delayed_increase_window() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let second = feedback.loss_50(DELAYED_INCREASE_WINDOW - Duration::from_millis(2));
    let third = feedback.received(DELAYED_INCREASE_WINDOW - Duration::from_millis(1));
    let mut bwe = estimator(config());
    let delay_based = kbps(5000.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(300.0));
    bwe.update(&first, delay_based, false);
    bwe.set_acknowledged_bitrate(kbps(5000.0));
    bwe.update(&second, delay_based, false);
    let estimate_2 = bwe.bandwidth_estimate();
    bwe.update(&third, delay_based, false);
    assert_eq!(estimate_2, bwe.bandwidth_estimate());
}

/// `KeepIncreasingEstimateAfterDelayedIncreaseWindow`.
#[test]
fn the_estimate_increases_after_the_delayed_increase_window() {
    let mut feedback = Feedback::new();
    let first = feedback.received(Duration::ZERO);
    let second = feedback.received(DELAYED_INCREASE_WINDOW - Duration::from_millis(1));
    let third = feedback.received(DELAYED_INCREASE_WINDOW + Duration::from_millis(1));
    let mut bwe = estimator(config());
    let delay_based = kbps(5000.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.set_acknowledged_bitrate(kbps(300.0));
    bwe.update(&first, delay_based, false);
    bwe.set_acknowledged_bitrate(kbps(5000.0));
    bwe.update(&second, delay_based, false);
    let estimate_2 = bwe.bandwidth_estimate();
    bwe.update(&third, delay_based, false);
    assert!(bwe.bandwidth_estimate() >= estimate_2);
}

/// `NotIncreaseIfInherentLossLessThanAverageLoss`.
#[test]
fn no_increase_while_the_average_loss_is_above_the_inherent_loss() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        candidate_factors: vec![1.2],
        not_increase_if_inherent_loss_less_than_average_loss: true,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(
        &feedback.loss_10(Duration::ZERO, PACKET_SIZE),
        INFINITE,
        false,
    );
    bwe.update(&feedback.loss_10(OBSERVATION, PACKET_SIZE), INFINITE, false);
    assert_rate(bwe.bandwidth_estimate(), kbps(600.0));
}

/// `SelectHighBandwidthCandidateIfLossRateIsLessThanThreshold`.
#[test]
fn loss_under_the_preference_threshold_prefers_the_higher_candidate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        loss_threshold_of_high_bandwidth_preference: 0.20,
        not_increase_if_inherent_loss_less_than_average_loss: false,
        ..short_observation()
    });
    let delay_based = kbps(5000.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(
        &feedback.loss_10(Duration::ZERO, PACKET_SIZE),
        delay_based,
        false,
    );
    bwe.update(
        &feedback.loss_10(OBSERVATION, PACKET_SIZE),
        delay_based,
        false,
    );
    assert!(bwe.bandwidth_estimate() > kbps(600.0));
}

/// `SelectLowBandwidthCandidateIfLossRateIsIsHigherThanThreshold`.
#[test]
fn loss_over_the_preference_threshold_prefers_the_lower_candidate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        loss_threshold_of_high_bandwidth_preference: 0.05,
        ..short_observation()
    });
    let delay_based = kbps(5000.0);
    bwe.set_bandwidth_estimate(kbps(600.0));
    bwe.update(
        &feedback.loss_10(Duration::ZERO, PACKET_SIZE),
        delay_based,
        false,
    );
    bwe.update(
        &feedback.loss_10(OBSERVATION, PACKET_SIZE),
        delay_based,
        false,
    );
    assert!(bwe.bandwidth_estimate() < kbps(600.0));
}

/// `EstimateIsNotHigherThanMaxBitrate`.
#[test]
fn the_estimate_is_not_above_the_maximum() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(config());
    bwe.set_min_max_bitrate(kbps(10.0), kbps(1000.0));
    bwe.set_bandwidth_estimate(kbps(1000.0));
    bwe.update(&feedback.received(Duration::ZERO), INFINITE, false);
    assert!(bwe.bandwidth_estimate() <= kbps(1000.0));
}

/// `NotBackOffToAckedRateInAlr` and `BackOffToAckedRateIfNotInAlr`.
#[test]
fn an_application_limited_sender_is_not_backed_off_to_its_acknowledged_rate() {
    let run = |in_alr: bool| {
        let mut feedback = Feedback::new();
        let mut bwe = estimator(LossBasedBweV2Config {
            instant_upper_bound_bandwidth_balance: kbps(100.0),
            ..short_observation()
        });
        bwe.set_min_max_bitrate(kbps(10.0), kbps(1_000_000.0));
        bwe.set_bandwidth_estimate(kbps(600.0));
        bwe.set_acknowledged_bitrate(kbps(100.0));
        bwe.update(&feedback.loss_100(Duration::ZERO, 2), kbps(5000.0), in_alr);
        bwe.bandwidth_estimate()
    };
    let in_alr = run(true);
    assert!(in_alr > kbps(100.0) && in_alr < kbps(600.0), "{in_alr}");
    assert_rate(run(false), kbps(100.0));
}

/// `NotReadyToUseInStartPhase`, `ReadyToUseInStartPhase`.
#[test]
fn it_is_ready_for_the_start_phase_after_its_first_observation() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(short_observation());
    assert!(!bwe.ready_to_use_in_start_phase());
    bwe.update(&feedback.received(Duration::ZERO), kbps(600.0), false);
    assert!(bwe.ready_to_use_in_start_phase());
}

/// `BoundEstimateByAckedRate`, `NotBoundEstimateByAckedRate`.
#[test]
fn the_acknowledged_rate_is_the_lower_bound() {
    let run = |factor: f64| {
        let mut feedback = Feedback::new();
        let mut bwe = estimator(LossBasedBweV2Config {
            lower_bound_by_acked_rate_factor: factor,
            ..short_observation()
        });
        bwe.set_min_max_bitrate(kbps(10.0), kbps(1_000_000.0));
        bwe.set_bandwidth_estimate(kbps(600.0));
        bwe.set_acknowledged_bitrate(kbps(500.0));
        bwe.update(&feedback.loss_100(Duration::ZERO, 2), INFINITE, false);
        bwe.bandwidth_estimate()
    };
    assert_rate(run(1.0), kbps(500.0));
    assert!(run(0.0) < kbps(500.0));
}

/// `HasDecreaseStateBecauseOfUpperBound`: 10 % loss, 10 kbit/s / (0.10 - 0.05) = 200 kbit/s.
#[test]
fn the_instant_upper_bound_decreases_the_estimate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        candidate_factors: vec![1.0],
        instant_upper_bound_bandwidth_balance: kbps(10.0),
        ..short_observation()
    });
    bwe.set_min_max_bitrate(kbps(10.0), kbps(1_000_000.0));
    bwe.set_bandwidth_estimate(kbps(500.0));
    bwe.set_acknowledged_bitrate(kbps(100.0));
    bwe.update(
        &feedback.loss_10(Duration::ZERO, PACKET_SIZE),
        INFINITE,
        false,
    );
    assert_rate(bwe.bandwidth_estimate(), kbps(200.0));
    assert_eq!(LossBasedState::Decreasing, bwe.state());
}

/// `HasIncreaseStateBecauseOfLowerBound`.
#[test]
fn the_instant_lower_bound_increases_the_estimate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        candidate_factors: vec![1.0],
        lower_bound_by_acked_rate_factor: 10.0,
        ..short_observation()
    });
    bwe.set_min_max_bitrate(kbps(10.0), kbps(1_000_000.0));
    bwe.set_bandwidth_estimate(kbps(500.0));
    bwe.set_acknowledged_bitrate(kbps(1.0));
    bwe.update(&feedback.loss_50(Duration::ZERO), INFINITE, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    bwe.set_acknowledged_bitrate(kbps(200.0));
    bwe.update(&feedback.loss_50(OBSERVATION * 2), INFINITE, false);
    assert_rate(bwe.bandwidth_estimate(), kbps(200.0) * 10.0);
    assert_eq!(LossBasedState::IncreaseUsingPadding, bwe.state());
}

/// `EstimateIncreaseSlowlyFromInstantUpperBoundInAlrIfFieldTrial`.
#[test]
fn in_alr_the_estimate_climbs_slowly_from_the_upper_bound() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        append_upper_bound_candidate_in_alr: true,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(1000.0));
    bwe.set_acknowledged_bitrate(kbps(150.0));
    bwe.update(&feedback.loss_50(Duration::ZERO), INFINITE, true);
    let after_loss = bwe.bandwidth_estimate();
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    for count in 1..=3u32 {
        bwe.update(&feedback.received(OBSERVATION * count), INFINITE, true);
    }
    assert!(bwe.bandwidth_estimate() < 2.0 * after_loss);
}

/// `HasDelayBasedStateIfLossBasedBweIsMax`.
#[test]
fn at_the_maximum_it_is_delay_based() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(short_observation());
    bwe.set_min_max_bitrate(kbps(10.0), kbps(1000.0));
    bwe.update(&feedback.received(Duration::ZERO), kbps(2000.0), false);
    assert_eq!(LossBasedState::DelayBasedEstimate, bwe.state());
    assert_rate(bwe.bandwidth_estimate(), kbps(1000.0));
    bwe.update(&feedback.loss_50(OBSERVATION), kbps(2000.0), false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    assert!(bwe.bandwidth_estimate() < kbps(1000.0));
    let mut count = 2u32;
    while bwe.state() != LossBasedState::DelayBasedEstimate {
        assert!((count as usize) < MAX_FEEDBACK, "never recovered");
        bwe.update(&feedback.received(OBSERVATION * count), kbps(2000.0), false);
        count += 1;
    }
    assert_rate(bwe.bandwidth_estimate(), kbps(1000.0));
}

/// `IncreaseUsingPaddingStateIfFieldTrial`.
#[test]
fn it_increases_using_padding_after_a_decrease() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        padding_duration: Duration::from_millis(1000),
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(2500.0));
    bwe.update(&feedback.loss_50(Duration::ZERO), INFINITE, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    let mut count = 1u32;
    while bwe.state() != LossBasedState::IncreaseUsingPadding {
        assert!((count as usize) < MAX_FEEDBACK, "never increased");
        bwe.update(&feedback.received(OBSERVATION * count), INFINITE, false);
        count += 1;
    }
}

/// `BestCandidateResetsToUpperBoundInFieldTrial`: after a large loss the estimate climbs slowly,
/// within 100 kbit/s of where it fell to.
#[test]
fn after_a_large_loss_the_estimate_climbs_slowly() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        padding_duration: Duration::from_millis(1000),
        bound_best_candidate: true,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(2500.0));
    bwe.update(&feedback.loss_50(Duration::ZERO), INFINITE, true);
    let after_loss = bwe.bandwidth_estimate();
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    bwe.update(&feedback.received(OBSERVATION), INFINITE, true);
    bwe.update(&feedback.received(2 * OBSERVATION), INFINITE, true);
    assert_eq!(LossBasedState::IncreaseUsingPadding, bwe.state());
    assert!(
        (bwe.bandwidth_estimate() - after_loss).abs() <= kbps(100.0),
        "{} after {after_loss}",
        bwe.bandwidth_estimate()
    );
}

/// `DecreaseToAckedCandidateIfPaddingInAlr`.
#[test]
fn padding_lost_in_alr_decreases_to_the_acknowledged_rate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        padding_duration: Duration::from_millis(1000),
        instant_upper_bound_bandwidth_balance: kbps(10_000.0),
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(1000.0));
    let mut id = 0u32;
    while bwe.state() != LossBasedState::Decreasing {
        assert!((id as usize) < MAX_FEEDBACK, "never decreased");
        bwe.update(&feedback.loss_100(OBSERVATION * id, 2), INFINITE, true);
        id += 1;
    }
    while bwe.state() != LossBasedState::IncreaseUsingPadding {
        assert!((id as usize) < MAX_FEEDBACK, "never increased");
        bwe.update(&feedback.received(OBSERVATION * id), INFINITE, true);
        id += 1;
    }
    assert!(bwe.bandwidth_estimate() > kbps(900.0));
    bwe.set_acknowledged_bitrate(kbps(100.0));
    bwe.update(&feedback.loss_100(OBSERVATION * id, 2), INFINITE, true);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    assert_rate(bwe.bandwidth_estimate(), kbps(100.0));
}

/// `DecreaseAfterPadding`: padding that brings nothing ends after the padding duration, 1 s.
#[test]
fn padding_that_finds_nothing_ends_after_the_padding_duration() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        padding_duration: Duration::from_millis(1000),
        bandwidth_rampup_upper_bound_factor: 2.0,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(2500.0));
    bwe.set_acknowledged_bitrate(kbps(51.0));
    bwe.update(&feedback.loss_50(Duration::ZERO), INFINITE, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    assert_rate(bwe.bandwidth_estimate(), kbps(51.0));
    bwe.set_acknowledged_bitrate(kbps(26.0));
    let mut id = 1u32;
    while bwe.state() != LossBasedState::IncreaseUsingPadding {
        assert!((id as usize) < MAX_FEEDBACK, "never increased");
        bwe.update(&feedback.received(OBSERVATION * id), INFINITE, false);
        id += 1;
    }
    let increased = OBSERVATION * id;
    while bwe.state() == LossBasedState::IncreaseUsingPadding {
        assert!((id as usize) < MAX_FEEDBACK, "never stopped padding");
        bwe.update(&feedback.received(OBSERVATION * id), INFINITE, false);
        id += 1;
    }
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    let decreasing = OBSERVATION * (id - 1);
    assert_eq!(Duration::from_secs(1), decreasing - increased);
}

/// `HoldRateNotLowerThanAckedRate`.
#[test]
fn the_hold_rate_is_not_below_the_acknowledged_rate() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        hold_duration_factor: 10.0,
        lower_bound_by_acked_rate_factor: 1.0,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(2500.0));
    bwe.update(&feedback.loss_50(Duration::ZERO), INFINITE, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    bwe.set_acknowledged_bitrate(kbps(1000.0));
    bwe.update(&feedback.loss_50(OBSERVATION), INFINITE, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    assert_rate(bwe.bandwidth_estimate(), kbps(1000.0));
}

/// `EstimateNotLowerThanAckedRate`.
#[test]
fn the_estimate_is_not_below_the_acknowledged_rate_and_recovers_from_it() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        lower_bound_by_acked_rate_factor: 1.0,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(2500.0));
    bwe.update(&feedback.loss_100(Duration::ZERO, 2), INFINITE, false);
    assert!(bwe.bandwidth_estimate() < kbps(1000.0));
    bwe.set_acknowledged_bitrate(kbps(1000.0));
    bwe.update(&feedback.loss_100(OBSERVATION, 2), INFINITE, false);
    assert_rate(bwe.bandwidth_estimate(), kbps(1000.0));
    bwe.update(&feedback.received(OBSERVATION * 2), INFINITE, false);
    bwe.update(&feedback.received(OBSERVATION * 3), INFINITE, false);
    assert!(bwe.bandwidth_estimate() > kbps(1000.0));
}

/// `EndHoldDurationIfDelayBasedEstimateWorks`.
#[test]
fn the_hold_ends_when_the_delay_based_estimate_works() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(short_observation());
    bwe.set_bandwidth_estimate(kbps(2500.0));
    bwe.update(&feedback.loss_50(Duration::ZERO), INFINITE, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    let estimate = bwe.bandwidth_estimate();
    let delay_based = estimate + kbps(10.0);
    bwe.update(&feedback.received(OBSERVATION), delay_based, false);
    bwe.update(&feedback.received(OBSERVATION * 2), delay_based, false);
    assert_eq!(LossBasedState::DelayBasedEstimate, bwe.state());
    assert_rate(bwe.bandwidth_estimate(), delay_based);
}

/// `UseByteLossRate`: 10 % of the packets but over half the bytes lost.
#[test]
fn loss_is_counted_in_bytes() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        use_byte_loss_rate: true,
        ..short_observation()
    });
    bwe.set_bandwidth_estimate(kbps(500.0));
    bwe.update(
        &feedback.loss_10(Duration::ZERO, PACKET_SIZE * 20),
        INFINITE,
        false,
    );
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    assert!(bwe.bandwidth_estimate() < kbps(160.0));
}

/// `UseByteLossRateIgnoreLossSpike`.
#[test]
fn a_loss_spike_is_left_out() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        use_byte_loss_rate: true,
        observation_window_size: 5,
        ..LossBasedBweV2Config::default()
    });
    let delay_based = kbps(500.0);
    bwe.set_bandwidth_estimate(delay_based);
    for i in 0..5u32 {
        bwe.update(&feedback.received(OBSERVATION * i), delay_based, false);
    }
    bwe.update(&feedback.loss_100(OBSERVATION * 5, 2), delay_based, false);
    bwe.update(&feedback.received(OBSERVATION * 6), delay_based, false);
    assert_eq!(LossBasedState::DelayBasedEstimate, bwe.state());
    assert_rate(bwe.bandwidth_estimate(), delay_based);
    // More loss in a new observation is not a spike.
    bwe.update(&feedback.loss_100(OBSERVATION * 7, 2), delay_based, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    assert!(bwe.bandwidth_estimate() < delay_based);
}

/// `UseByteLossRateDoesNotIgnoreLossSpikeOnSendBurst`.
#[test]
fn a_loss_spike_on_a_send_burst_counts() {
    let mut feedback = Feedback::new();
    let mut bwe = estimator(LossBasedBweV2Config {
        use_byte_loss_rate: true,
        observation_window_size: 5,
        ..LossBasedBweV2Config::default()
    });
    let delay_based = kbps(500.0);
    bwe.set_bandwidth_estimate(delay_based);
    for i in 0..5u32 {
        bwe.update(&feedback.received(OBSERVATION * i), delay_based, false);
    }
    bwe.update(&feedback.loss_100(OBSERVATION * 5, 5), delay_based, false);
    assert_eq!(LossBasedState::Decreasing, bwe.state());
    assert!(bwe.bandwidth_estimate() <= delay_based);
}

/// `EstimateDoesNotBackOffDueToPacketReorderingBetweenFeedback`: a packet reported lost and then
/// received is not lost.
#[test]
fn reordering_between_feedback_is_not_loss() {
    let epoch = Instant::now();
    let packet = |id: u64, sent: Duration, arrived: bool| PacketReport {
        ssrc: 1,
        id,
        rtp_sequence_number: id as u16,
        is_twcc: true,
        twcc_sequence_number: id as u16,
        size: PACKET_SIZE,
        arrived,
        departure: epoch + sent,
        arrival: arrived.then_some(sent + Duration::from_millis(10)),
        ecn: Ecn::default(),
    };
    let start = kbps(2500.0);
    let mut bwe = estimator(short_observation());
    bwe.set_bandwidth_estimate(start);
    let first = [
        packet(1, Duration::ZERO, true),
        packet(2, Duration::ZERO, false),
        packet(3, Duration::ZERO, true),
    ];
    let second = [
        packet(2, Duration::ZERO, true),
        packet(4, OBSERVATION, true),
        packet(5, Duration::ZERO, true),
    ];
    bwe.update(&first, start, false);
    bwe.update(&second, start, false);
    assert_rate(bwe.bandwidth_estimate(), start);
}

/// `SelectHigherCandidateIfHavingSameObjective`.
#[test]
fn of_two_candidates_alike_the_higher_wins() {
    let mut feedback = Feedback::new();
    let start = kbps(1000.0);
    let mut bwe = estimator(short_observation());
    bwe.set_bandwidth_estimate(start);
    bwe.update(&feedback.received(Duration::ZERO), start, false);
    // `DataRate::BytesPerSec(kStartBitrate.bytes_per_sec() * 1.02 + 1)`.
    let delay_based = (start / 8.0 * 1.02 + 1.0) * 8.0;
    bwe.update(&feedback.received(OBSERVATION), delay_based, false);
    assert_rate(bwe.bandwidth_estimate(), delay_based);
}

/// The same feedback gives the same estimates: no clock, no randomness.
#[test]
fn the_estimator_is_deterministic() {
    let run = || {
        let mut feedback = Feedback::new();
        let mut bwe = estimator(LossBasedBweV2Config::default());
        let mut trace = Vec::new();
        for i in 0..40u32 {
            let reports = if i % 7 == 3 {
                feedback.loss_10(OBSERVATION * i, PACKET_SIZE)
            } else {
                feedback.received(OBSERVATION * i)
            };
            bwe.set_acknowledged_bitrate(kbps(800.0));
            bwe.update(&reports, kbps(1500.0), false);
            trace.push((bwe.bandwidth_estimate(), bwe.state()));
        }
        trace
    };
    assert_eq!(run(), run());
}
