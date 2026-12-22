extern crate std;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::vec::Vec;

use super::sim::{Call, Log, PhyCall, PhyOp, SimClock, SimPhy, SimSink, SinkCall, SinkOp, all};
use super::*;
use crate::lts::{FLT_UPDATE, FRL_START, Lanes, SOURCE_TEST_UPDATE};
use crate::types::LtpReq;
use crate::types::SourceTestConfig;
use crate::warning::{Trained, TrainingWarning};
use crate::{
    DdcErrorKind, ExitStatus, MAX_EXIT_EVENTS, MAX_SINK_EVENTS_PER_PASS,
    MAX_SOURCE_TEST_EVENTS_PER_PASS, RefusalReason, TrainingEnd, TrainingEvent, TrainingEventKind,
    TrainingStep, max_events,
};
use hdmi_hal::phy::{LtpPattern, TxFfeRestrictions};
use hdmi_hal::time::Timestamp;

/// The limit under which a wait makes exactly `n` reads at the default 2 ms interval.
fn reads(n: u32) -> Duration {
    Duration::from_millis(2) * (n - 1)
}

type Outcome = TrainingOutcome<(), ()>;

/// What happened between `Started` and `Ended`.
fn steps(events: &[TrainingEvent]) -> Vec<TrainingEventKind> {
    events
        .iter()
        .map(|event| event.kind)
        .filter(|kind| {
            !matches!(
                kind,
                TrainingEventKind::Started { .. } | TrainingEventKind::Ended { .. }
            )
        })
        .collect()
}

const RATE: HdmiForumFrl = HdmiForumFrl::Rate6Gbps4Lanes;

/// The same pattern (or none) on every lane in use.
fn uniform(count: usize, pattern: Option<LtpPattern>) -> LanePatterns {
    let lane = |i| if i < count { pattern } else { None };
    LanePatterns {
        lane0: lane(0),
        lane1: lane(1),
        lane2: lane(2),
        lane3: lane(3),
    }
}

const NO_FLAGS: UpdateFlags = UpdateFlags::new(false, false, false, false, false, false, false);

/// `Update_0` as read with only `FLT_update` set.
const READ_FLT_UPDATE: UpdateFlags =
    UpdateFlags::new(false, false, false, false, false, true, false);

/// `Update_0` as read with only `FRL_start` set.
const READ_FRL_START: UpdateFlags =
    UpdateFlags::new(false, false, false, false, true, false, false);

const NO_TIMEOUT: SourceTestConfig = SourceTestConfig::new(false, false, false, true, false, false);

/// A trainer whose clock and delay share one simulated time.
fn trainer<C: ScdcClient, P: FrlPhy>(scdc: C, phy: P) -> FrlTrainer<C, P, SimClock, SimClock> {
    let clock = SimClock::new();
    FrlTrainer::new(scdc, phy, clock.clone(), clock)
}

fn run(
    sink: SimSink,
    rates: &[HdmiForumFrl],
    config: &TrainingConfig,
) -> (Outcome, SimSink, SimPhy) {
    let mut trainer = trainer(sink, SimPhy::new());
    let outcome = trainer.train(rates, config).unwrap().outcome;
    let (sink, phy, ..) = trainer.into_parts();
    (outcome, sink, phy)
}

fn fallback(reason: FallbackReason) -> Outcome {
    TrainingOutcome::FallbackRequired { reason }
}

fn requests(lane0: LtpReq, lane1: LtpReq, lane2: LtpReq, lane3: LtpReq) -> LtpRequests {
    LtpRequests {
        lane0,
        lane1,
        lane2,
        lane3,
    }
}

fn patterns(
    lane0: Option<LtpPattern>,
    lane1: Option<LtpPattern>,
    lane2: Option<LtpPattern>,
    lane3: Option<LtpPattern>,
) -> LanePatterns {
    LanePatterns {
        lane0,
        lane1,
        lane2,
        lane3,
    }
}

/// The patterns the PHY was sent after LTS:2's stop.
fn ltp_sent(phy: &SimPhy) -> Vec<LanePatterns> {
    phy.calls
        .iter()
        .filter_map(|call| match call {
            PhyCall::SendLtp(p) => Some(*p),
            _ => None,
        })
        .skip(1)
        .collect()
}

/// The TxFFE restrictions of each `adjust_equalization` call.
fn restrictions_sent(phy: &SimPhy) -> Vec<TxFfeRestrictions> {
    phy.calls
        .iter()
        .filter_map(|call| match call {
            PhyCall::AdjustEqualization(eq) => Some(eq.tx_ffe_restrictions),
            _ => None,
        })
        .collect()
}

/// The TxFFE levels of each `adjust_equalization` call after LTS:2's reset.
fn levels_sent(phy: &SimPhy) -> Vec<[u8; 4]> {
    phy.calls
        .iter()
        .filter_map(|call| match call {
            PhyCall::AdjustEqualization(eq) => Some([
                eq.lane0.tx_ffe_level.value(),
                eq.lane1.tx_ffe_level.value(),
                eq.lane2.tx_ffe_level.value(),
                eq.lane3.map_or(0, |l| l.tx_ffe_level.value()),
            ]),
            _ => None,
        })
        .skip(1)
        .collect()
}

fn count(sink: &SimSink, call: fn(&SinkCall) -> bool) -> usize {
    sink.calls.iter().filter(|c| call(c)).count()
}

// --- TrainingConfig

#[test]
fn training_config_defaults() {
    let config = TrainingConfig::default();
    assert_eq!(config.ffe_levels, FfeLevels::new(3).unwrap());
    let ms = Duration::from_millis;
    assert_eq!(config.flt_ready_timeout, Some(ms(300)));
    assert_eq!(config.ltp_timeout, ms(200));
    assert_eq!(config.frl_start, FrlStartWait::Fail(ms(200)));
    assert_eq!(config.no_timeout_cap, ms(1000));
    assert_eq!(config.poll_interval, ms(2));
    assert_eq!(config.on_ffe_change, OnFfeChange::Continue);
    assert_eq!(config.max_retrains, 3);
    assert!(config.exit_to_tmds_on_error);
}

// --- TrainingError

#[test]
fn training_error_variants_are_distinct() {
    let exit = TmdsExit::Exited;
    let s: TrainingError<u8, u8> = TrainingError::Scdc { error: 1, exit };
    let p: TrainingError<u8, u8> = TrainingError::Phy { error: 1, exit };
    let x: TrainingError<u8, u8> = TrainingError::ExitFailed {
        reason: FallbackReason::TrainingTimeout,
        error: ExitError {
            scdc: Some(1),
            phy: None,
        },
    };
    assert_ne!(s, p);
    assert_ne!(s, x);
    assert_ne!(p, x);
}

// --- The main path: LTS:2 → LTS:3 → LTS:P

#[test]
fn trains_through_lts_2_3_and_p() {
    let sink = SimSink::new()
        .flt_ready_after(1)
        .round(0, all(LtpReq::Lfsr0))
        .round(2, all(LtpReq::None))
        .frl_start_after(1);
    let (outcome, sink, phy) = run(sink, &[RATE], &TrainingConfig::default());

    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    let flt_update = FLT_UPDATE;
    let frl_start = FRL_START;
    let lfsr0 = Some(LtpPattern::Lfsr0);
    assert_eq!(
        sink.calls,
        [
            // LTS:2
            SinkCall::ReadUpdateFlags(NO_FLAGS),
            SinkCall::ReadSourceTestConfig(SourceTestConfig::default()),
            SinkCall::ReadFltReady(false),
            SinkCall::ReadFltReady(true),
            SinkCall::ClearUpdateFlags(flt_update),
            SinkCall::WriteConfig0Defaults,
            SinkCall::WriteFrlConfig(FrlConfig {
                frl_rate: RATE,
                ffe_levels: FfeLevels::new(3).unwrap(),
            }),
            // LTS:3
            SinkCall::ReadUpdateFlags(READ_FLT_UPDATE),
            SinkCall::ReadLtpRequests(all(LtpReq::Lfsr0)),
            SinkCall::ClearUpdateFlags(flt_update),
            SinkCall::ReadUpdateFlags(NO_FLAGS),
            SinkCall::ReadUpdateFlags(NO_FLAGS),
            SinkCall::ReadUpdateFlags(READ_FLT_UPDATE),
            SinkCall::ReadLtpRequests(all(LtpReq::None)),
            // LTS:P
            SinkCall::ClearUpdateFlags(flt_update),
            SinkCall::ReadUpdateFlags(NO_FLAGS),
            SinkCall::ReadUpdateFlags(READ_FRL_START),
            SinkCall::ClearUpdateFlags(frl_start),
        ]
    );
    assert_eq!(
        phy.calls,
        [
            // LTS:2
            PhyCall::SetFrlRate(RATE),
            PhyCall::AdjustEqualization(Lanes::new(RATE).eq_params()),
            PhyCall::SendLtp(LanePatterns::default()),
            PhyCall::SetFrlOutput(FrlOutput::GapOnly),
            // LTS:3
            PhyCall::SendLtp(patterns(lfsr0, lfsr0, lfsr0, lfsr0)),
            // LTS:P
            PhyCall::SendLtp(LanePatterns::default()),
            PhyCall::SetFrlOutput(FrlOutput::GapOnly),
        ]
    );
}

#[test]
fn train_at_rate_is_train_with_one_rate() {
    let sink = || {
        SimSink::new()
            .flt_ready_after(0)
            .round(0, all(LtpReq::None))
            .frl_start_after(0)
    };
    let mut trainer = trainer(sink(), SimPhy::new());
    let outcome = trainer
        .train_at_rate(RATE, &TrainingConfig::default())
        .unwrap()
        .outcome;
    let (at_rate, ..) = trainer.into_parts();
    let (expected, list, _) = run(sink(), &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, expected);
    assert_eq!(at_rate.calls, list.calls);
}

#[test]
fn a_rate_list_the_procedure_cannot_run_is_rejected_without_io() {
    use HdmiForumFrl::*;
    let cases: [(&[HdmiForumFrl], usize, HdmiForumFrl); 5] = [
        (&[NotSupported], 0, NotSupported),
        (&[Rate12Gbps4Lanes, NotSupported], 1, NotSupported),
        (&[Rate12Gbps4Lanes, Rate12Gbps4Lanes], 1, Rate12Gbps4Lanes),
        (&[Rate10Gbps4Lanes, Rate12Gbps4Lanes], 1, Rate12Gbps4Lanes),
        (
            &[Rate12Gbps4Lanes, Rate6Gbps3Lanes, Rate6Gbps4Lanes],
            2,
            Rate6Gbps4Lanes,
        ),
    ];
    for (rates, index, rate) in cases {
        let mut trainer = trainer(SimSink::new().flt_ready_after(0), SimPhy::new());
        let result = trainer.train(rates, &TrainingConfig::default());
        assert_eq!(
            result,
            Err(TrainingError::InvalidRates { index, rate }),
            "{rates:?}"
        );
        let (sink, phy, ..) = trainer.into_parts();
        assert!(sink.calls.is_empty(), "{rates:?}");
        assert!(phy.calls.is_empty(), "{rates:?}");
    }
}

#[test]
fn every_rate_in_descending_order_is_accepted() {
    use HdmiForumFrl::*;
    let rates = [
        Rate12Gbps4Lanes,
        Rate10Gbps4Lanes,
        Rate8Gbps4Lanes,
        Rate6Gbps4Lanes,
        Rate6Gbps3Lanes,
        Rate3Gbps3Lanes,
    ];
    // The sink asks for a lower rate at every step: training walks the whole list.
    let mut sink = SimSink::new().flt_ready_after(0);
    for _ in 0..rates.len() {
        sink = sink.round(0, all(LtpReq::RateChange));
    }
    let (outcome, sink, _) = run(sink, &rates, &TrainingConfig::default());
    assert_eq!(outcome, fallback(FallbackReason::RatesExhausted));
    let mut configured = rates.to_vec();
    configured.push(NotSupported);
    assert_eq!(frl_configs(&sink), configured);
}

#[test]
fn an_empty_rate_list_is_rejected_without_io() {
    let mut trainer = trainer(SimSink::new(), SimPhy::new());
    let result = trainer.train(&[], &TrainingConfig::default());
    assert_eq!(result, Err(TrainingError::NoRates));
    let (sink, phy, ..) = trainer.into_parts();
    assert!(sink.calls.is_empty());
    assert!(phy.calls.is_empty());
}

#[test]
fn only_the_flags_training_acts_on_are_cleared() {
    // `full_sink` sets `Source_Test_Update` too, so one attempt clears all three.
    let (result, sink, _) = run_with(full_sink(), SimPhy::new());
    assert!(result.is_ok());
    let clears: Vec<ClearableUpdateFlags> = sink
        .calls
        .iter()
        .filter_map(|call| match call {
            SinkCall::ClearUpdateFlags(flags) => Some(*flags),
            _ => None,
        })
        .collect();
    for flags in [SOURCE_TEST_UPDATE, FLT_UPDATE, FRL_START] {
        assert!(clears.contains(&flags), "{flags:?}");
    }
    assert!(
        clears
            .iter()
            .all(|c| [SOURCE_TEST_UPDATE, FLT_UPDATE, FRL_START].contains(c)),
        "{clears:?}"
    );
}

#[test]
fn the_trace_records_every_source_test_bit() {
    // TxFFE pre-shoot only (passed to the PHY), DSC_FRL_Max and FRL_Max (the caller's).
    let config = SourceTestConfig::new(true, false, false, false, true, true);
    let sink = full_sink().source_test(config);
    let mut trainer = trainer(sink, SimPhy::new());
    let mut events = Vec::new();
    let result = trainer.train_with_events(&[RATE], &TrainingConfig::default(), &mut |event| {
        events.push(event)
    });
    assert!(result.is_ok());
    assert_eq!(
        steps(&events).first(),
        Some(&TrainingEventKind::SourceTestConfigRead { config })
    );
}

// --- LTS:2

#[test]
fn flt_ready_timeout_after_exactly_the_poll_limit() {
    let config = TrainingConfig {
        flt_ready_timeout: Some(reads(5)),
        ..TrainingConfig::default()
    };
    let (outcome, sink, _) = run(SimSink::new(), &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::FltReadyTimeout));
    assert_eq!(count(&sink, |c| matches!(c, SinkCall::ReadFltReady(_))), 5);
}

#[test]
fn flt_ready_on_the_last_allowed_poll_continues() {
    let config = TrainingConfig {
        flt_ready_timeout: Some(reads(5)),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(4)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, _) = run(sink, &[RATE], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
}

#[test]
fn ffe_levels_written_are_limited_for_the_rate() {
    let config = TrainingConfig {
        ffe_levels: FfeLevels::MAX,
        ..TrainingConfig::default()
    };
    let rate = HdmiForumFrl::Rate12Gbps4Lanes;
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, sink, _) = run(sink, &[rate], &config);
    assert!(sink.calls.contains(&SinkCall::WriteFrlConfig(FrlConfig {
        frl_rate: rate,
        ffe_levels: FfeLevels::new(3).unwrap(),
    })));
}

// --- LTS:3

#[test]
fn each_lane_gets_its_own_pattern() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(
            0,
            requests(LtpReq::Lfsr0, LtpReq::Lfsr1, LtpReq::Lfsr2, LtpReq::Lfsr3),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    assert_eq!(
        ltp_sent(&phy)[0],
        patterns(
            Some(LtpPattern::Lfsr0),
            Some(LtpPattern::Lfsr1),
            Some(LtpPattern::Lfsr2),
            Some(LtpPattern::Lfsr3),
        )
    );
}

#[test]
fn a_lane_requesting_none_keeps_its_pattern() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(
            0,
            requests(LtpReq::None, LtpReq::AllOnes, LtpReq::None, LtpReq::None),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    let lfsr0 = Some(LtpPattern::Lfsr0);
    assert_eq!(
        ltp_sent(&phy)[1],
        patterns(lfsr0, Some(LtpPattern::AllOnes), lfsr0, lfsr0)
    );
}

#[test]
fn nyquist_clock_without_flt_no_timeout_keeps_the_previous_pattern() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr2))
        .round(0, all(LtpReq::NyquistClock))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    let sent = ltp_sent(&phy);
    assert_eq!(sent[1], sent[0]);
    assert_eq!(sent[1].lane0, Some(LtpPattern::Lfsr2));
}

#[test]
fn nyquist_clock_with_flt_no_timeout_is_driven() {
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::NyquistClock))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    assert_eq!(
        ltp_sent(&phy)[0],
        uniform(4, Some(LtpPattern::NyquistClock))
    );
}

#[test]
fn ffe_change_raises_the_lane_level_and_holds_it_at_the_maximum() {
    let config = TrainingConfig {
        ffe_levels: FfeLevels::new(2).unwrap(),
        ..TrainingConfig::default()
    };
    let raise_lane1 = requests(LtpReq::None, LtpReq::FfeChange, LtpReq::None, LtpReq::None);
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, raise_lane1)
        .round(0, raise_lane1)
        .round(0, raise_lane1)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, _, phy) = run(sink, &[RATE], &config);
    // The third request finds the lane at the maximum: no change, no PHY update.
    assert_eq!(levels_sent(&phy), [[0, 1, 0, 0], [0, 2, 0, 0]]);
    assert_eq!(ltp_sent(&phy).len(), 3 + 1);
}

#[test]
fn three_lane_rates_ignore_a_lane_3_ffe_change() {
    // A TxFFE request on lane 3 at a 3-lane rate changes no level: the lane is not in use.
    let rate = HdmiForumFrl::Rate6Gbps3Lanes;
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(
            0,
            requests(
                LtpReq::Lfsr1,
                LtpReq::Lfsr1,
                LtpReq::Lfsr1,
                LtpReq::FfeChange,
            ),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[rate], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: rate
        }
    );
    // No equalization after LTS:2's reset.
    assert_eq!(levels_sent(&phy), Vec::<[u8; 4]>::new());
}

#[test]
fn a_3_gbps_3_lane_rate_drives_three_lanes() {
    let rate = HdmiForumFrl::Rate3Gbps3Lanes;
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr2))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[rate], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: rate
        }
    );
    assert_eq!(ltp_sent(&phy)[0], uniform(3, Some(LtpPattern::Lfsr2)));
}

#[test]
fn three_lane_rates_ignore_lane_3() {
    let rate = HdmiForumFrl::Rate6Gbps3Lanes;
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr1))
        .round(
            0,
            requests(LtpReq::FfeChange, LtpReq::None, LtpReq::None, LtpReq::Lfsr3),
        )
        .round(
            0,
            requests(LtpReq::None, LtpReq::None, LtpReq::None, LtpReq::Lfsr3),
        )
        .frl_start_after(0);
    let config = TrainingConfig {
        ffe_levels: FfeLevels::new(3).unwrap(),
        ..TrainingConfig::default()
    };
    let (outcome, _, phy) = run(sink, &[rate], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: rate
        }
    );
    let lfsr1 = Some(LtpPattern::Lfsr1);
    assert_eq!(ltp_sent(&phy)[0], patterns(lfsr1, lfsr1, lfsr1, None));
    let eq = phy.calls.iter().rev().find_map(|call| match call {
        PhyCall::AdjustEqualization(eq) => Some(*eq),
        _ => None,
    });
    assert_eq!(eq.map(|eq| eq.lane3), Some(None));
}

#[test]
fn a_reserved_request_keeps_the_lanes_state() {
    let config = TrainingConfig {
        ffe_levels: FfeLevels::new(3).unwrap(),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::FfeChange))
        .round(
            0,
            requests(
                LtpReq::Reserved(0x9),
                LtpReq::AllOnes,
                LtpReq::Reserved(0xD),
                LtpReq::None,
            ),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    let lfsr0 = Some(LtpPattern::Lfsr0);
    assert_eq!(
        ltp_sent(&phy)[2],
        patterns(lfsr0, Some(LtpPattern::AllOnes), lfsr0, lfsr0)
    );
    // The reserved values changed no level: the one raise stands.
    assert_eq!(levels_sent(&phy), [[1, 1, 1, 1]]);
}

#[test]
fn a_reserved_request_is_neither_a_pass_nor_a_rate_change() {
    let config = TrainingConfig {
        ltp_timeout: reads(3),
        ..TrainingConfig::default()
    };
    for other in [LtpReq::None, LtpReq::RateChange] {
        let sink = SimSink::new()
            .flt_ready_after(0)
            .round(0, requests(other, other, other, LtpReq::Reserved(0xA)));
        let (outcome, _, _) = run(sink, &[RATE, HdmiForumFrl::Rate3Gbps3Lanes], &config);
        assert_eq!(
            outcome,
            fallback(FallbackReason::TrainingTimeout),
            "{other:?}"
        );
    }
}

#[test]
fn three_lane_rates_ignore_a_reserved_lane_3() {
    let rate = HdmiForumFrl::Rate6Gbps3Lanes;
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(
            0,
            requests(
                LtpReq::None,
                LtpReq::None,
                LtpReq::None,
                LtpReq::Reserved(0x9),
            ),
        )
        .frl_start_after(0);
    let (outcome, _, _) = run(sink, &[rate], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: rate
        }
    );
}

#[test]
fn undefined_requests_are_returned_as_warnings() {
    let rate = HdmiForumFrl::Rate6Gbps3Lanes;
    let lane1 = requests(
        LtpReq::Lfsr0,
        LtpReq::Reserved(0x9),
        LtpReq::Lfsr0,
        LtpReq::None,
    );
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, lane1)
        .round(
            0,
            requests(
                LtpReq::Lfsr0,
                LtpReq::Reserved(0xB),
                LtpReq::Lfsr0,
                LtpReq::Reserved(0xD),
            ),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let trained = trainer(sink, SimPhy::new())
        .train(&[rate], &TrainingConfig::default())
        .unwrap();
    assert_eq!(
        trained.outcome,
        TrainingOutcome::Success {
            achieved_rate: rate
        }
    );
    let warnings = [
        TrainingWarning::UndefinedLtpRequest {
            lane: 1,
            value: 0xB,
            count: 2,
            in_use: true,
        },
        TrainingWarning::UndefinedLtpRequest {
            lane: 3,
            value: 0xD,
            count: 1,
            in_use: false,
        },
    ];
    assert!(trained.iter_warnings().eq(warnings.iter()));
}

#[test]
fn an_undefined_value_on_the_passing_round_is_reported() {
    // The round that passes the three lanes in use still has lane 3's value looked at.
    let rate = HdmiForumFrl::Rate6Gbps3Lanes;
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(
            0,
            requests(
                LtpReq::None,
                LtpReq::None,
                LtpReq::None,
                LtpReq::Reserved(0xD),
            ),
        )
        .frl_start_after(0);
    let trained = trainer(sink, SimPhy::new())
        .train(&[rate], &TrainingConfig::default())
        .unwrap();
    let warning = TrainingWarning::UndefinedLtpRequest {
        lane: 3,
        value: 0xD,
        count: 1,
        in_use: false,
    };
    assert!(trained.iter_warnings().eq([warning].iter()));
}

#[test]
fn a_fallback_carries_its_warnings() {
    let config = TrainingConfig {
        ltp_timeout: reads(2),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Reserved(0xA)));
    let trained = trainer(sink, SimPhy::new())
        .train(&[RATE], &config)
        .unwrap();
    assert_eq!(trained.outcome, fallback(FallbackReason::TrainingTimeout));
    assert_eq!(trained.iter_warnings().count(), 4);
}

#[test]
fn a_clean_attempt_has_no_warnings() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let trained = trainer(sink, SimPhy::new())
        .train(&[RATE], &TrainingConfig::default())
        .unwrap();
    assert_eq!(trained.iter_warnings().count(), 0);
}

#[test]
fn a_rate_change_on_some_lanes_keeps_their_state() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(
            0,
            requests(
                LtpReq::RateChange,
                LtpReq::Lfsr1,
                LtpReq::None,
                LtpReq::None,
            ),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    let lfsr0 = Some(LtpPattern::Lfsr0);
    assert_eq!(
        ltp_sent(&phy)[1],
        patterns(lfsr0, Some(LtpPattern::Lfsr1), lfsr0, lfsr0)
    );
}

#[test]
fn training_timeout_after_exactly_the_poll_limit() {
    let config = TrainingConfig {
        ltp_timeout: reads(7),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new().flt_ready_after(0);
    let (outcome, sink, _) = run(sink, &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::TrainingTimeout));
    // One read in LTS:2, exactly the limit in LTS:3, then LTS:L's read.
    assert_eq!(
        count(&sink, |c| matches!(c, SinkCall::ReadUpdateFlags(_))),
        1 + 7 + 1
    );
}

#[test]
fn polls_that_see_an_update_count_towards_the_limit() {
    let config = TrainingConfig {
        ltp_timeout: reads(3),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::Lfsr1))
        .round(0, all(LtpReq::Lfsr2))
        .round(0, all(LtpReq::None));
    let (outcome, _, _) = run(sink, &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::TrainingTimeout));
}

#[test]
fn all_rate_change_on_the_last_rate_exhausts_the_list() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::RateChange));
    let (outcome, _, _) = run(sink, &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, fallback(FallbackReason::RatesExhausted));
}

// --- LTS:4

const R12: HdmiForumFrl = HdmiForumFrl::Rate12Gbps4Lanes;
const R10: HdmiForumFrl = HdmiForumFrl::Rate10Gbps4Lanes;

fn frl_configs(sink: &SimSink) -> Vec<HdmiForumFrl> {
    sink.calls
        .iter()
        .filter_map(|call| match call {
            SinkCall::WriteFrlConfig(config) => Some(config.frl_rate),
            _ => None,
        })
        .collect()
}

fn phy_rates(phy: &SimPhy) -> Vec<HdmiForumFrl> {
    phy.calls
        .iter()
        .filter_map(|call| match call {
            PhyCall::SetFrlRate(rate) => Some(*rate),
            _ => None,
        })
        .collect()
}

#[test]
fn a_rate_change_steps_down_to_the_next_rate() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::RateChange))
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, sink, phy) = run(sink, &[R12, R10], &TrainingConfig::default());
    assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R10 });
    assert_eq!(frl_configs(&sink), [R12, R10]);
    assert_eq!(phy_rates(&phy), [R12, R10]);
    // FLT_ready is awaited only in LTS:2.
    assert_eq!(count(&sink, |c| matches!(c, SinkCall::ReadFltReady(_))), 1);
}

#[test]
fn a_rate_change_resets_the_lanes() {
    let config = TrainingConfig {
        ffe_levels: FfeLevels::new(3).unwrap(),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::FfeChange))
        .round(0, all(LtpReq::RateChange))
        .round(
            0,
            requests(LtpReq::Lfsr1, LtpReq::None, LtpReq::None, LtpReq::None),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, _, phy) = run(sink, &[R12, R10], &config);
    // Raised to 1 at 12 Gbps, then reset to 0 for 10 Gbps.
    assert_eq!(levels_sent(&phy), [[1, 1, 1, 1], [0, 0, 0, 0]]);
    let sent = ltp_sent(&phy);
    // LTS:4 stops the patterns and restores them (none) after the rate change; at the new
    // rate only lane 0 has one.
    assert_eq!(sent[2], LanePatterns::default());
    assert_eq!(sent[3], LanePatterns::default());
    assert_eq!(sent[4], patterns(Some(LtpPattern::Lfsr1), None, None, None));
}

#[test]
fn a_rate_change_can_move_to_three_lanes() {
    let rate = HdmiForumFrl::Rate6Gbps3Lanes;
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::RateChange))
        .round(0, all(LtpReq::Lfsr2))
        .round(
            0,
            requests(LtpReq::None, LtpReq::None, LtpReq::None, LtpReq::Lfsr3),
        )
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE, rate], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: rate
        }
    );
    let lfsr2 = Some(LtpPattern::Lfsr2);
    // After LTS:2's: [0] LTS:4 stops the patterns, [1] restores them at the new rate.
    assert_eq!(ltp_sent(&phy)[2], patterns(lfsr2, lfsr2, lfsr2, None));
}

#[test]
fn each_rate_gets_a_fresh_poll_limit() {
    let config = TrainingConfig {
        ltp_timeout: reads(3),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(2, all(LtpReq::RateChange))
        .round(2, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, _) = run(sink, &[R12, R10], &config);
    assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R10 });
}

#[test]
fn rate_changes_past_the_end_of_the_list_exhaust_it() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::RateChange))
        .round(0, all(LtpReq::RateChange));
    let (outcome, sink, phy) = run(sink, &[R12, R10], &TrainingConfig::default());
    assert_eq!(outcome, fallback(FallbackReason::RatesExhausted));
    assert_eq!(frl_configs(&sink), [R12, R10, HdmiForumFrl::NotSupported]);
    assert_eq!(phy_rates(&phy), [R12, R10, HdmiForumFrl::NotSupported]);
}

// --- LTS:L

#[test]
fn a_fallback_returns_both_ends_to_tmds() {
    let (outcome, sink, phy) = run(SimSink::new(), &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, fallback(FallbackReason::FltReadyTimeout));
    assert_eq!(
        phy.calls,
        [
            PhyCall::SendLtp(LanePatterns::default()),
            PhyCall::SetFrlRate(HdmiForumFrl::NotSupported),
        ]
    );
    assert_eq!(
        sink.calls[sink.calls.len() - 2..],
        [
            SinkCall::WriteFrlConfig(FrlConfig {
                frl_rate: HdmiForumFrl::NotSupported,
                ffe_levels: FfeLevels::default(),
            }),
            // FLT_update is not set, so it is not cleared.
            SinkCall::ReadUpdateFlags(NO_FLAGS),
        ]
    );
}

#[test]
fn a_fallback_clears_a_pending_flt_update() {
    // The final RateChange is not serviced in LTS:3, so FLT_update is still set.
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::RateChange));
    let (outcome, sink, _) = run(sink, &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, fallback(FallbackReason::RatesExhausted));
    assert_eq!(
        sink.calls.last(),
        Some(&SinkCall::ClearUpdateFlags(FLT_UPDATE))
    );
}

#[test]
fn every_timeout_ends_in_tmds() {
    let config = TrainingConfig {
        ltp_timeout: reads(2),
        frl_start: FrlStartWait::Fail(reads(2)),
        ..TrainingConfig::default()
    };
    let flt_ready = SimSink::new();
    let training = SimSink::new().flt_ready_after(0);
    let frl_start = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    for sink in [flt_ready, training, frl_start] {
        let (_, sink, phy) = run(sink, &[RATE], &config);
        assert_eq!(frl_configs(&sink).last(), Some(&HdmiForumFrl::NotSupported));
        assert_eq!(phy_rates(&phy).last(), Some(&HdmiForumFrl::NotSupported));
    }
}

/// Runs `sink` and `phy` over [`RATE`] with the default config.
fn run_with(sink: SimSink, phy: SimPhy) -> (Result<Outcome, Error>, SimSink, SimPhy) {
    let mut trainer = trainer(sink, phy);
    let result = trainer
        .train(&[RATE], &TrainingConfig::default())
        .map(|trained| trained.outcome);
    let (sink, phy, ..) = trainer.into_parts();
    (result, sink, phy)
}

type Error = TrainingError<(), ()>;

/// LTS:L's error when the given ends failed.
fn exit_error(scdc: bool, phy: bool) -> ExitError<(), ()> {
    ExitError {
        scdc: scdc.then_some(()),
        phy: phy.then_some(()),
    }
}

/// The error for a fallback whose LTS:L failed on the given ends.
fn exit_failed(reason: FallbackReason, scdc: bool, phy: bool) -> Result<Outcome, Error> {
    Err(TrainingError::ExitFailed {
        reason,
        error: exit_error(scdc, phy),
    })
}

#[test]
fn every_lts_l_step_is_attempted_when_one_fails() {
    // `FLT_ready` never asserts, so LTS:L is the only place the PHY is called and
    // `Config_1` is written; its `Update_0` read is the second one.
    let timeout = FallbackReason::FltReadyTimeout;
    let cases = [
        (
            SimSink::new(),
            SimPhy::new().fail(PhyOp::SendLtp),
            exit_failed(timeout, false, true),
        ),
        (
            SimSink::new(),
            SimPhy::new().fail(PhyOp::SetFrlRate),
            exit_failed(timeout, false, true),
        ),
        (
            SimSink::new().fail(SinkOp::WriteFrlConfig),
            SimPhy::new(),
            exit_failed(timeout, true, false),
        ),
        (
            SimSink::new().fail_call(SinkOp::ReadUpdateFlags, 2),
            SimPhy::new(),
            exit_failed(timeout, true, false),
        ),
    ];
    for (sink, phy, expected) in cases {
        let (result, sink, phy) = run_with(sink, phy);
        assert_eq!(result, expected);
        let stopped = phy
            .calls
            .contains(&PhyCall::SendLtp(LanePatterns::default()));
        let phy_in_tmds = phy_rates(&phy) == [HdmiForumFrl::NotSupported];
        let sink_in_tmds = frl_configs(&sink) == [HdmiForumFrl::NotSupported];
        let flags_read = count(&sink, |call| matches!(call, SinkCall::ReadUpdateFlags(_))) == 2;
        // Exactly one step failed; the other three ran.
        let ran = [stopped, phy_in_tmds, sink_in_tmds, flags_read];
        assert_eq!(ran.iter().filter(|ran| !**ran).count(), 1, "{ran:?}");
    }
}

#[test]
fn a_failed_flt_update_clear_in_lts_l_is_returned() {
    // The final RateChange is left pending, so LTS:L clears it: the last clear.
    let sink = || {
        SimSink::new()
            .flt_ready_after(0)
            .round(0, all(LtpReq::RateChange))
    };
    let (_, reference, _) = run_with(sink(), SimPhy::new());
    let clears = count(&reference, |call| {
        matches!(call, SinkCall::ClearUpdateFlags(_))
    });
    let (result, sink, phy) = run_with(
        sink().fail_call(SinkOp::ClearUpdateFlags, clears as u32),
        SimPhy::new(),
    );
    assert_eq!(
        result,
        exit_failed(FallbackReason::RatesExhausted, true, false)
    );
    assert_eq!(frl_configs(&sink).last(), Some(&HdmiForumFrl::NotSupported));
    assert_eq!(phy_rates(&phy).last(), Some(&HdmiForumFrl::NotSupported));
}

#[test]
fn lts_l_reports_each_ends_error() {
    let (result, sink, _) = run_with(
        SimSink::new().fail(SinkOp::WriteFrlConfig),
        SimPhy::new().fail(PhyOp::SendLtp),
    );
    assert_eq!(
        result,
        exit_failed(FallbackReason::FltReadyTimeout, true, true)
    );
    // The PHY failing first did not stop the sink's `Update_0` read.
    assert_eq!(
        count(&sink, |call| matches!(call, SinkCall::ReadUpdateFlags(_))),
        2
    );
}

// --- FLT_no_timeout

#[test]
fn flt_no_timeout_suspends_the_flt_ready_limit() {
    let config = TrainingConfig {
        flt_ready_timeout: Some(reads(2)),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(10)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, sink, _) = run(sink, &[RATE], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    assert!(
        sink.calls
            .contains(&SinkCall::ClearUpdateFlags(SOURCE_TEST_UPDATE))
    );
}

#[test]
fn flt_no_timeout_holds_for_every_attempt_while_it_is_set() {
    // A tester sets FLT_no_timeout once and leaves it: Source_Test_Update is cleared by
    // the first attempt, but the second must still see the setting.
    let config = TrainingConfig {
        flt_ready_timeout: Some(reads(2)),
        no_timeout_cap: reads(5),
        ..TrainingConfig::default()
    };
    let mut trainer = trainer(SimSink::new().source_test(NO_TIMEOUT), SimPhy::new());
    for _ in 0..2 {
        let trained = trainer.train(&[RATE], &config).unwrap();
        assert_eq!(
            trained.outcome,
            TrainingOutcome::NoTimeoutHold { rate: RATE }
        );
    }
    let (sink, ..) = trainer.into_parts();
    let polls = count(&sink, |c| matches!(c, SinkCall::ReadFltReady(_)));
    assert_eq!(
        polls,
        2 * 5,
        "both attempts poll up to the cap, not the normal limit"
    );
    let clears = count(&sink, |c| {
        *c == SinkCall::ClearUpdateFlags(SOURCE_TEST_UPDATE)
    });
    assert_eq!(clears, 1, "the flag is cleared only while it is set");
}

#[test]
fn the_no_timeout_cap_holds_the_link_in_every_state() {
    let config = TrainingConfig {
        no_timeout_cap: reads(3),
        ..TrainingConfig::default()
    };
    let lts_2 = SimSink::new().source_test(NO_TIMEOUT);
    let lts_3 = SimSink::new().source_test(NO_TIMEOUT).flt_ready_after(0);
    let lts_p = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    for (state, sink, configured) in [
        ("LTS:2", lts_2, false),
        ("LTS:3", lts_3, true),
        ("LTS:P", lts_p, true),
    ] {
        let (outcome, sink, phy) = run(sink, &[RATE], &config);
        assert_eq!(
            outcome,
            TrainingOutcome::NoTimeoutHold { rate: RATE },
            "{state}"
        );
        // No LTS:L: nothing is taken down. Past LTS:2, both ends stay at the rate.
        let expected: &[HdmiForumFrl] = if configured { &[RATE] } else { &[] };
        assert_eq!(phy_rates(&phy), expected, "{state}");
        assert_eq!(frl_configs(&sink), expected, "{state}");
    }
}

#[test]
fn the_no_timeout_cap_is_the_limit_in_lts_p() {
    let config = TrainingConfig {
        frl_start: FrlStartWait::Fail(reads(2)),
        no_timeout_cap: reads(7),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .frl_start_after(5);
    let (outcome, _, _) = run(sink, &[RATE], &config);
    // FRL_start after 5 polls: past frl_start_polls, within the cap.
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
}

#[test]
fn without_flt_no_timeout_lts_p_still_falls_back() {
    let config = TrainingConfig {
        frl_start: FrlStartWait::Fail(reads(2)),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .frl_start_after(5);
    let (outcome, _, _) = run(sink, &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::FrlStartTimeout));
}

#[test]
fn flt_no_timeout_set_during_lts_3_suspends_its_limit() {
    let config = TrainingConfig {
        ltp_timeout: reads(2),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round_with_source_test(0, all(LtpReq::Lfsr0), NO_TIMEOUT)
        .round(5, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, sink, _) = run(sink, &[RATE], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    // Once at the start of LTS:2, once when the flag is raised in LTS:3.
    assert_eq!(
        count(&sink, |c| matches!(c, SinkCall::ReadSourceTestConfig(_))),
        2
    );
}

// --- TxFFE restrictions

const DE_EMPHASIS_ONLY: SourceTestConfig =
    SourceTestConfig::new(false, true, false, false, false, false);
const PRE_SHOOT_ONLY: SourceTestConfig =
    SourceTestConfig::new(true, false, false, false, false, false);

#[test]
fn restrictions_read_in_lts_2_go_with_every_equalization() {
    let sink = SimSink::new()
        .source_test(DE_EMPHASIS_ONLY)
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::FfeChange))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    assert!(matches!(outcome, TrainingOutcome::Success { .. }));
    let de_emphasis_only = TxFfeRestrictions::new(false, true, false);
    // The first equalization after the rate is configured, and the TxFFE raise.
    assert_eq!(
        restrictions_sent(&phy),
        [de_emphasis_only, de_emphasis_only]
    );
}

#[test]
fn a_restriction_changed_in_lts_3_is_sent_at_once_with_the_levels_held() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::FfeChange))
        .round_with_source_test(0, all(LtpReq::Lfsr1), PRE_SHOOT_ONLY)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    assert!(matches!(outcome, TrainingOutcome::Success { .. }));
    let none = TxFfeRestrictions::default();
    let pre_shoot_only = TxFfeRestrictions::new(true, false, false);
    assert_eq!(restrictions_sent(&phy), [none, none, pre_shoot_only]);
    // The raise to level 1, then the same levels again with the new restriction.
    assert_eq!(levels_sent(&phy), [[1; 4], [1; 4]]);
}

#[test]
fn a_changed_restriction_is_sent_before_the_rounds_requests_are_acted_on() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round_with_source_test(0, all(LtpReq::Lfsr1), PRE_SHOOT_ONLY)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, log) = logged(sink, &[R12]);
    let next = calls_after(
        &log,
        Call::Sink(SinkCall::ReadSourceTestConfig(PRE_SHOOT_ONLY)),
        5,
    );
    assert!(
        matches!(
            next,
            [
                Call::Sink(SinkCall::ClearUpdateFlags(SOURCE_TEST_UPDATE)),
                Call::Phy(PhyCall::AdjustEqualization(eq)),
                Call::Sink(SinkCall::ReadLtpRequests(_)),
                Call::Phy(PhyCall::SendLtp(_)),
                Call::Sink(SinkCall::ClearUpdateFlags(FLT_UPDATE)),
            ] if eq.tx_ffe_restrictions == TxFfeRestrictions::new(true, false, false)
        ),
        "{next:?}"
    );
}

#[test]
fn restrictions_are_kept_across_a_rate_drop() {
    let sink = SimSink::new()
        .source_test(DE_EMPHASIS_ONLY)
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::RateChange))
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::FfeChange))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[R12, R10], &TrainingConfig::default());
    assert!(matches!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: R10,
            ..
        }
    ));
    // Configured at 12 Gbps, at 10 Gbps after LTS:4, and the raise there.
    let de_emphasis_only = TxFfeRestrictions::new(false, true, false);
    assert_eq!(restrictions_sent(&phy), [de_emphasis_only; 3]);
}

#[test]
fn restrictions_are_kept_across_a_retrain() {
    let sink = SimSink::new()
        .source_test(DE_EMPHASIS_ONLY)
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        // Posted in LTS:P: the retrain, then a raise in the second LTS:3.
        .round(0, all(LtpReq::Lfsr1))
        .round(0, all(LtpReq::FfeChange))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, events, _, phy) = train_events(sink);
    assert!(matches!(outcome, TrainingOutcome::Success { .. }));
    assert!(events.contains(&TrainingEventKind::RetrainRequested));
    // Configured, and the raise after the retrain.
    let de_emphasis_only = TxFfeRestrictions::new(false, true, false);
    assert_eq!(restrictions_sent(&phy), [de_emphasis_only; 2]);
}

#[test]
fn flags_training_does_not_act_on_stay_set() {
    // Status_Update, CED_Update, RR_Test and RSED_Update, set throughout.
    let others = UpdateFlags::new(true, true, true, false, false, false, true);
    let (result, sink, _) = run_with(full_sink().other_flags(others), SimPhy::new());
    assert!(matches!(result, Ok(TrainingOutcome::Success { .. })));
    for call in &sink.calls {
        if let SinkCall::ClearUpdateFlags(flags) = call {
            assert!(
                !flags.status_update && !flags.ced_update && !flags.rsed_update,
                "{flags:?}"
            );
        }
    }
    let last_read = sink.calls.iter().rev().find_map(|call| match call {
        SinkCall::ReadUpdateFlags(flags) => Some(*flags),
        _ => None,
    });
    let last_read = last_read.unwrap();
    assert!(last_read.status_update && last_read.ced_update);
    assert!(last_read.rr_test && last_read.rsed_update);
}

#[test]
fn an_unchanged_restriction_is_not_sent_again() {
    let sink = SimSink::new()
        .source_test(PRE_SHOOT_ONLY)
        .flt_ready_after(0)
        .round_with_source_test(0, all(LtpReq::Lfsr0), PRE_SHOOT_ONLY)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, sink, phy) = run(sink, &[RATE], &TrainingConfig::default());
    assert!(matches!(outcome, TrainingOutcome::Success { .. }));
    assert_eq!(
        count(&sink, |c| matches!(c, SinkCall::ReadSourceTestConfig(_))),
        2
    );
    // Only the equalization after the rate is configured.
    assert_eq!(
        restrictions_sent(&phy),
        [TxFfeRestrictions::new(true, false, false)]
    );
}

/// The events of one attempt, with the PHY's calls.
fn train_events(sink: SimSink) -> (Outcome, Vec<TrainingEventKind>, SimSink, SimPhy) {
    let mut trainer = trainer(sink, SimPhy::new());
    let mut events = Vec::new();
    let outcome = trainer
        .train_with_events(&[RATE], &TrainingConfig::default(), &mut |e| events.push(e))
        .unwrap()
        .outcome;
    let (sink, phy, ..) = trainer.into_parts();
    (outcome, steps(&events), sink, phy)
}

#[test]
fn a_source_test_update_without_flt_update_is_handled_in_lts_3() {
    // The sink takes 5 polls to post its first requests; the tester changes the
    // configuration on the third read, without FLT_update.
    let sink = SimSink::new()
        .flt_ready_after(0)
        .source_test_after(2, PRE_SHOOT_ONLY)
        .round(5, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, sink, phy) = train_events(sink);
    assert!(matches!(outcome, TrainingOutcome::Success { .. }));
    // Re-read on the poll that saw the flag, which had no FLT_update.
    let reread = sink
        .calls
        .iter()
        .position(|c| *c == SinkCall::ReadSourceTestConfig(PRE_SHOOT_ONLY))
        .unwrap();
    assert!(
        matches!(
            sink.calls[reread - 1],
            SinkCall::ReadUpdateFlags(flags) if flags.source_test_update && !flags.flt_update
        ),
        "{:?}",
        sink.calls
    );
    let none = TxFfeRestrictions::default();
    let pre_shoot_only = TxFfeRestrictions::new(true, false, false);
    assert_eq!(restrictions_sent(&phy), [none, pre_shoot_only]);
    assert!(
        sink.calls
            .contains(&SinkCall::ClearUpdateFlags(SOURCE_TEST_UPDATE))
    );
}

#[test]
fn a_source_test_update_in_lts_p_is_handled_before_frl_start() {
    // Two LTS:3 reads post the two rounds; the change arrives on the first LTS:P read,
    // and FRL_start on a later one.
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .source_test_after(2, PRE_SHOOT_ONLY)
        .frl_start_after(2);
    let (outcome, events, _, phy) = train_events(sink);
    assert!(matches!(outcome, TrainingOutcome::Success { .. }));
    let passed = events
        .iter()
        .position(|e| matches!(e, TrainingEventKind::TrainingPassed { .. }));
    let read = events.iter().position(|e| {
        *e == TrainingEventKind::SourceTestConfigRead {
            config: PRE_SHOOT_ONLY,
        }
    });
    let start = events
        .iter()
        .position(|e| matches!(e, TrainingEventKind::FrlStart { .. }));
    assert!(passed < read && read < start, "{events:?}");
    assert_eq!(
        restrictions_sent(&phy).last(),
        Some(&TxFfeRestrictions::new(true, false, false))
    );
}

// --- LTS:P

#[test]
fn frl_start_timeout_after_exactly_the_poll_limit() {
    let config = TrainingConfig {
        frl_start: FrlStartWait::Fail(reads(4)),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    let (outcome, sink, _) = run(sink, &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::FrlStartTimeout));
    // One read in LTS:2, one in LTS:3, exactly the limit in LTS:P, then LTS:L's read.
    assert_eq!(
        count(&sink, |c| matches!(c, SinkCall::ReadUpdateFlags(_))),
        1 + 1 + 4 + 1
    );
}

#[test]
fn flt_update_in_lts_p_returns_to_lts_3() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .round(1, all(LtpReq::Lfsr3))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    let lfsr3 = Some(LtpPattern::Lfsr3);
    assert_eq!(
        ltp_sent(&phy),
        [
            uniform(4, Some(LtpPattern::Lfsr0)),
            LanePatterns::default(),
            patterns(lfsr3, lfsr3, lfsr3, lfsr3),
            LanePatterns::default(),
        ]
    );
}

/// A sink that passes training and then asks to retrain `retrains` times.
#[test]
fn a_retrain_starts_lts_3_from_no_pattern_and_keeps_the_levels() {
    let config = TrainingConfig {
        ffe_levels: FfeLevels::new(3).unwrap(),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(
            0,
            requests(LtpReq::None, LtpReq::FfeChange, LtpReq::None, LtpReq::None),
        )
        .round(0, all(LtpReq::None))
        // The retrain: only lane 1 asks for a pattern.
        .round(
            1,
            requests(LtpReq::None, LtpReq::Lfsr1, LtpReq::None, LtpReq::None),
        )
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    let lfsr0 = Some(LtpPattern::Lfsr0);
    assert_eq!(
        ltp_sent(&phy),
        [
            uniform(4, lfsr0),
            uniform(4, lfsr0),
            // LTS:P stops every pattern...
            LanePatterns::default(),
            // ...so after the retrain, lanes asking for 0x0 stay without one.
            patterns(None, Some(LtpPattern::Lfsr1), None, None),
            LanePatterns::default(),
        ]
    );
    // Lane 1's raised level carries over the retrain: no reset is sent.
    assert_eq!(levels_sent(&phy), [[0, 1, 0, 0]]);
}

#[test]
fn a_retrain_keeps_the_levels_in_the_lane_model() {
    // Not only is no reset sent: plumbob's own model keeps the level, so a further raise
    // after the retrain takes lane 1 from 1 to 2, as the PHY holds it.
    let config = TrainingConfig {
        ffe_levels: FfeLevels::new(3).unwrap(),
        ..TrainingConfig::default()
    };
    let raise_lane_1 = requests(LtpReq::None, LtpReq::FfeChange, LtpReq::None, LtpReq::None);
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, raise_lane_1)
        .round(0, all(LtpReq::None))
        // The retrain asks lane 1 for a further raise.
        .round(1, raise_lane_1)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[RATE], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    assert_eq!(levels_sent(&phy), [[0, 1, 0, 0], [0, 2, 0, 0]]);
}

/// A sink that passes LTS:3, then sets FRL_start and FLT_update together in LTS:P (with
/// a request for `Lfsr1`), then passes again and starts.
fn both_flags_sink() -> SimSink {
    SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .round(0, all(LtpReq::Lfsr1))
        .frl_start_with_round(2)
        .round(0, all(LtpReq::None))
        .frl_start_after(0)
}

#[test]
fn frl_start_with_a_retrain_request_retrains() {
    let (outcome, sink, phy) = run(both_flags_sink(), &[RATE], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    assert_eq!(retrain_count(&phy), 1);
    // FRL_start was cleared before retraining, so it could not end the next LTS:P.
    let clears: Vec<_> = sink
        .calls
        .iter()
        .filter(|c| **c == SinkCall::ClearUpdateFlags(FRL_START))
        .collect();
    assert_eq!(clears.len(), 2);
    assert!(ltp_sent(&phy).contains(&uniform(4, Some(LtpPattern::Lfsr1))));
}

#[test]
fn frl_start_with_a_retrain_request_past_max_retrains_falls_back() {
    let config = TrainingConfig {
        max_retrains: 0,
        ..TrainingConfig::default()
    };
    let (outcome, _, _) = run(both_flags_sink(), &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::RetrainsExhausted));
}

fn retraining_sink(retrains: usize) -> SimSink {
    let mut sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    for _ in 0..retrains {
        sink = sink.round(0, all(LtpReq::None));
    }
    sink.frl_start_after(0)
}

fn retrain_count(phy: &SimPhy) -> usize {
    // Each pass through LTS:P sets gap-only output once.
    phy.calls
        .iter()
        .filter(|c| **c == PhyCall::SetFrlOutput(FrlOutput::GapOnly))
        .count()
        - 2
}

#[test]
fn retrains_up_to_max_retrains_then_falls_back() {
    let config = TrainingConfig {
        max_retrains: 3,
        ..TrainingConfig::default()
    };
    // Three retrains are allowed; the fourth request ends the attempt.
    let (outcome, sink, phy) = run(retraining_sink(4), &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::RetrainsExhausted));
    assert_eq!(retrain_count(&phy), 3);
    assert_eq!(phy_rates(&phy).last(), Some(&HdmiForumFrl::NotSupported));
    assert_eq!(frl_configs(&sink).last(), Some(&HdmiForumFrl::NotSupported));
}

#[test]
fn exhausted_retrains_fall_back_under_flt_no_timeout_too() {
    // The retrain bound is not a timer: FLT_no_timeout does not turn it into a hold.
    let config = TrainingConfig {
        max_retrains: 1,
        ..TrainingConfig::default()
    };
    let sink = retraining_sink(2).source_test(NO_TIMEOUT);
    let (outcome, sink, phy) = run(sink, &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::RetrainsExhausted));
    assert_eq!(phy_rates(&phy).last(), Some(&HdmiForumFrl::NotSupported));
    assert_eq!(frl_configs(&sink).last(), Some(&HdmiForumFrl::NotSupported));
}

#[test]
fn retrains_within_max_retrains_succeed() {
    let config = TrainingConfig {
        max_retrains: 3,
        ..TrainingConfig::default()
    };
    let (outcome, _, phy) = run(retraining_sink(3), &[RATE], &config);
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    assert_eq!(retrain_count(&phy), 3);
}

#[test]
fn max_retrains_0_falls_back_on_the_first_request() {
    let config = TrainingConfig {
        max_retrains: 0,
        ..TrainingConfig::default()
    };
    let (outcome, _, phy) = run(retraining_sink(1), &[RATE], &config);
    assert_eq!(outcome, fallback(FallbackReason::RetrainsExhausted));
    assert_eq!(retrain_count(&phy), 0);
}

#[test]
fn the_retrain_budget_covers_the_whole_call() {
    // One retrain at 12 Gbps uses the budget; after stepping down to 10 Gbps, the next
    // request exhausts it.
    let config = TrainingConfig {
        max_retrains: 1,
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .round(0, all(LtpReq::RateChange))
        .round(0, all(LtpReq::None))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, sink, _) = run(sink, &[R12, R10], &config);
    assert_eq!(outcome, fallback(FallbackReason::RetrainsExhausted));
    assert_eq!(frl_configs(&sink), [R12, R10, HdmiForumFrl::NotSupported]);
}

// --- Errors

/// A sink that exercises every SCDC operation the state machine uses.
fn full_sink() -> SimSink {
    SimSink::new()
        .source_test(SourceTestConfig::default())
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0)
}

/// Asserts that the last `Config_1` written and the last PHY rate are TMDS.
fn assert_in_tmds(sink: &SimSink, phy: &SimPhy) {
    assert_eq!(frl_configs(sink).last(), Some(&HdmiForumFrl::NotSupported));
    assert_eq!(phy_rates(phy).last(), Some(&HdmiForumFrl::NotSupported));
}

#[test]
fn scdc_errors_are_returned_after_lts_l() {
    for op in [
        SinkOp::ReadFltReady,
        SinkOp::ReadUpdateFlags,
        SinkOp::ClearUpdateFlags,
        SinkOp::ReadLtpRequests,
        SinkOp::ReadSourceTestConfig,
        SinkOp::WriteConfig0Defaults,
        SinkOp::WriteFrlConfig,
    ] {
        let (result, sink, phy) = run_with(full_sink().fail_call(op, 1), SimPhy::new());
        let exit = TmdsExit::Exited;
        assert_eq!(
            result,
            Err(TrainingError::Scdc { error: (), exit }),
            "{op:?}"
        );
        assert_in_tmds(&sink, &phy);
    }
}

#[test]
fn phy_errors_are_returned_after_lts_l() {
    for op in [
        PhyOp::SetFrlRate,
        PhyOp::SendLtp,
        PhyOp::SetFrlOutput,
        PhyOp::AdjustEqualization,
    ] {
        let (result, sink, phy) = run_with(full_sink(), SimPhy::new().fail_call(op, 1));
        let exit = TmdsExit::Exited;
        assert_eq!(
            result,
            Err(TrainingError::Phy { error: (), exit }),
            "{op:?}"
        );
        assert_in_tmds(&sink, &phy);
    }
}

/// The deadline pattern in architecture.md: an `ScdcClient` stops training by failing one
/// polled read once its deadline has passed, and then lets every call through, so LTS:L,
/// whose `read_update_flags` is not a poll, still turns FRL off at both ends.
#[test]
fn a_one_shot_error_in_a_polled_read_stops_training_and_exits_to_tmds() {
    // LTS:3 polls `Update_0` 50 times before the sink posts requests; the 20th
    // `read_update_flags` call is one of those polls.
    let sink = SimSink::new()
        .source_test(SourceTestConfig::default())
        .flt_ready_after(0)
        .round(50, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0)
        .fail_call(SinkOp::ReadUpdateFlags, 20);
    let (result, sink, phy) = run_with(sink, SimPhy::new());
    let exit = TmdsExit::Exited;
    assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
    // The trip came while polling in LTS:3: the rate had been configured.
    assert_eq!(frl_configs(&sink), [RATE, HdmiForumFrl::NotSupported]);
    assert_in_tmds(&sink, &phy);
    // LTS:L's own read, after the failed one, went through.
    assert!(matches!(
        sink.calls.last(),
        Some(SinkCall::ReadUpdateFlags(_))
    ));
}

#[test]
fn a_failed_lts_l_after_an_error_reports_each_end() {
    // Every `Config_1` write fails, so LTS:L's does too.
    let (result, _, phy) = run_with(full_sink().fail(SinkOp::WriteFrlConfig), SimPhy::new());
    let exit = TmdsExit::Failed(exit_error(true, false));
    assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
    assert_eq!(phy_rates(&phy).last(), Some(&HdmiForumFrl::NotSupported));

    // Every PHY rate change fails, so LTS:L's does too.
    let (result, sink, _) = run_with(full_sink(), SimPhy::new().fail(PhyOp::SetFrlRate));
    let exit = TmdsExit::Failed(exit_error(false, true));
    assert_eq!(result, Err(TrainingError::Phy { error: (), exit }));
    assert_eq!(frl_configs(&sink).last(), Some(&HdmiForumFrl::NotSupported));
}

#[test]
fn exit_to_tmds_on_error_off_leaves_both_ends_as_they_were() {
    let config = TrainingConfig {
        exit_to_tmds_on_error: false,
        ..TrainingConfig::default()
    };
    let mut trainer = trainer(
        full_sink().fail_call(SinkOp::ReadLtpRequests, 1),
        SimPhy::new(),
    );
    let result = trainer.train(&[RATE], &config);
    let exit = TmdsExit::Skipped;
    assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
    let (sink, phy, ..) = trainer.into_parts();
    assert_eq!(frl_configs(&sink), [RATE]);
    assert_eq!(phy_rates(&phy), [RATE]);
}

#[test]
fn an_error_under_flt_no_timeout_holds_the_link() {
    // The test equipment is in control: one NACK in LTS:3 must not end the test by
    // taking the link out of FRL.
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0)
        .fail_call(SinkOp::ReadLtpRequests, 1);
    let mut trainer = trainer(sink, SimPhy::new());
    let result = trainer.train(&[RATE], &TrainingConfig::default());
    let exit = TmdsExit::HeldUnderTest;
    assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
    let (sink, phy, ..) = trainer.into_parts();
    // No LTS:L: the rate stays configured on both ends.
    assert_eq!(frl_configs(&sink), [RATE]);
    assert_eq!(phy_rates(&phy), [RATE]);
}

#[test]
fn opting_out_of_lts_l_reports_skipped_under_flt_no_timeout_too() {
    let config = TrainingConfig {
        exit_to_tmds_on_error: false,
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .fail_call(SinkOp::ReadLtpRequests, 1);
    let mut trainer = trainer(sink, SimPhy::new());
    let result = trainer.train(&[RATE], &config);
    let exit = TmdsExit::Skipped;
    assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
}

#[test]
fn an_error_after_flt_no_timeout_clears_exits_to_tmds() {
    // The flag follows the last read: set at the start, cleared in LTS:3, then an error.
    let config = TrainingConfig {
        ltp_timeout: reads(5),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round_with_source_test(0, all(LtpReq::Lfsr0), SourceTestConfig::default())
        .round(0, all(LtpReq::None))
        .frl_start_after(0)
        .fail_call(SinkOp::ReadLtpRequests, 2);
    let mut trainer = trainer(sink, SimPhy::new());
    let result = trainer.train(&[RATE], &config);
    let exit = TmdsExit::Exited;
    assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
    let (sink, phy, ..) = trainer.into_parts();
    assert_in_tmds(&sink, &phy);
}

// --- Accessors

#[test]
fn the_trainer_gives_access_to_its_client_and_phy() {
    let mut trainer = trainer(SimSink::new(), SimPhy::new());
    // Starting video after training goes through the PHY the trainer holds.
    trainer.phy_mut().set_frl_output(FrlOutput::Active).unwrap();
    trainer.scdc_mut().read_flt_ready().unwrap();
    assert_eq!(
        trainer.phy().calls,
        [PhyCall::SetFrlOutput(FrlOutput::Active)]
    );
    assert_eq!(trainer.scdc().calls, [SinkCall::ReadFltReady(false)]);
}

// --- exit_to_tmds on demand

#[test]
fn exit_to_tmds_performs_lts_l() {
    let mut trainer = trainer(SimSink::new(), SimPhy::new());
    assert_eq!(trainer.exit_to_tmds(), Ok(()));
    let (sink, phy, ..) = trainer.into_parts();
    assert_eq!(
        phy.calls,
        [
            PhyCall::SendLtp(LanePatterns::default()),
            PhyCall::SetFrlRate(HdmiForumFrl::NotSupported),
        ]
    );
    assert_eq!(
        sink.calls,
        [
            SinkCall::WriteFrlConfig(FrlConfig {
                frl_rate: HdmiForumFrl::NotSupported,
                ffe_levels: FfeLevels::default(),
            }),
            SinkCall::ReadUpdateFlags(NO_FLAGS),
        ]
    );
}

#[test]
fn exit_to_tmds_takes_down_a_link_left_by_an_error() {
    let config = TrainingConfig {
        exit_to_tmds_on_error: false,
        ..TrainingConfig::default()
    };
    let mut trainer = trainer(
        full_sink().fail_call(SinkOp::ReadLtpRequests, 1),
        SimPhy::new(),
    );
    assert!(trainer.train(&[RATE], &config).is_err());
    assert_eq!(trainer.exit_to_tmds(), Ok(()));
    let (sink, phy, ..) = trainer.into_parts();
    assert_in_tmds(&sink, &phy);
}

#[test]
fn exit_to_tmds_reports_each_ends_error() {
    let mut trainer = trainer(
        SimSink::new().fail(SinkOp::ReadUpdateFlags),
        SimPhy::new().fail(PhyOp::SendLtp),
    );
    assert_eq!(trainer.exit_to_tmds(), Err(exit_error(true, true)));
    // The failed steps did not stop the others.
    let (sink, phy, ..) = trainer.into_parts();
    assert_in_tmds(&sink, &phy);
}

#[test]
fn lts_exit_to_tmds_records_its_event() {
    let (mut scdc, mut phy) = (SimSink::new(), SimPhy::new().fail(PhyOp::SetFrlRate));
    let clock = SimClock::new();
    let mut delay = clock.clone();
    let mut io = SyncIo {
        scdc: &mut scdc,
        phy: &mut phy,
        clock: &clock,
        delay: &mut delay,
        cancel: &NoCancel,
    };
    let mut events = Vec::new();
    let result = block_on(crate::lts::exit_to_tmds(&mut io, &mut |event| {
        events.push(event)
    }));
    assert_eq!(result, Err(exit_error(false, true)));
    assert_eq!(
        steps(&events),
        [
            TrainingEventKind::ExitStarted,
            TrainingEventKind::PhyStepFailed {
                step: TrainingStep::SetFrlRate,
                ends: false
            },
            TrainingEventKind::ExitToTmdsFailed {
                scdc: false,
                phy: true
            }
        ]
    );
}

#[test]
fn train_with_events_reports_each_event_as_it_occurs() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let mut events = Vec::new();
    let trained = trainer(sink, SimPhy::new())
        .train_with_events(&[RATE], &TrainingConfig::default(), &mut |event| {
            events.push(event)
        })
        .unwrap();
    assert_eq!(
        trained.outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    let events = steps(&events);
    assert_eq!(
        events[..2],
        [
            TrainingEventKind::SourceTestConfigRead {
                config: SourceTestConfig::default(),
            },
            TrainingEventKind::FltReady { after_polls: 1 },
        ]
    );
    assert!(matches!(
        events.last(),
        Some(TrainingEventKind::FrlStart { .. })
    ));
}

#[test]
fn lts_l_after_an_error_is_recorded() {
    let events = |sink: SimSink, phy: SimPhy| {
        let mut events = Vec::new();
        let mut trainer = trainer(sink, phy);
        let _ = trainer.train_with_events(&[RATE], &TrainingConfig::default(), &mut |event| {
            events.push(event)
        });
        steps(&events).last().copied()
    };
    assert_eq!(
        events(
            full_sink().fail_call(SinkOp::ReadLtpRequests, 1),
            SimPhy::new()
        ),
        Some(TrainingEventKind::ExitedToTmds)
    );
    assert_eq!(
        events(full_sink(), SimPhy::new().fail(PhyOp::SendLtp)),
        Some(TrainingEventKind::ExitToTmdsFailed {
            scdc: false,
            phy: true
        })
    );
    assert_eq!(
        events(full_sink().fail(SinkOp::WriteFrlConfig), SimPhy::new()),
        Some(TrainingEventKind::ExitToTmdsFailed {
            scdc: true,
            phy: false
        })
    );
}

// --- Step order and persistence across states

/// Runs `sink` with a log of the sink's and the PHY's calls in the order they happened.
fn logged(sink: SimSink, rates: &[HdmiForumFrl]) -> (Outcome, Vec<Call>) {
    let log = Log::default();
    let mut trainer = trainer(sink.log_to(&log), SimPhy::new().log_to(&log));
    let outcome = trainer
        .train(rates, &TrainingConfig::default())
        .unwrap()
        .outcome;
    let calls = log.borrow().clone();
    (outcome, calls)
}

/// The `n` calls after the first one equal to `after`.
fn calls_after(log: &[Call], after: Call, n: usize) -> &[Call] {
    let at = log
        .iter()
        .position(|call| *call == after)
        .expect("call not made");
    &log[at + 1..at + 1 + n]
}

fn config_1(rate: HdmiForumFrl) -> Call {
    Call::Sink(SinkCall::WriteFrlConfig(FrlConfig {
        frl_rate: rate,
        ffe_levels: FfeLevels::new(3).unwrap(),
    }))
}

#[test]
fn lts_2_sets_the_rate_then_resets_the_levels() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, log) = logged(sink, &[R12]);
    assert_eq!(
        calls_after(&log, Call::Sink(SinkCall::ReadFltReady(true)), 7),
        [
            Call::Sink(SinkCall::ClearUpdateFlags(FLT_UPDATE)),
            Call::Phy(PhyCall::SetFrlRate(R12)),
            // After the rate change, so a PHY that resets its lanes keeps plumbob's levels.
            Call::Phy(PhyCall::AdjustEqualization(Lanes::new(R12).eq_params())),
            Call::Phy(PhyCall::SendLtp(LanePatterns::default())),
            Call::Phy(PhyCall::SetFrlOutput(FrlOutput::GapOnly)),
            Call::Sink(SinkCall::WriteConfig0Defaults),
            config_1(R12),
        ]
    );
}

#[test]
fn lts_p_stops_the_patterns_before_clearing_flt_update() {
    // The sink must not post a retrain request while it still sees LTS:3's patterns.
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, log) = logged(sink, &[R12]);
    assert_eq!(
        calls_after(
            &log,
            Call::Sink(SinkCall::ReadLtpRequests(all(LtpReq::None))),
            3
        ),
        [
            Call::Phy(PhyCall::SendLtp(LanePatterns::default())),
            Call::Phy(PhyCall::SetFrlOutput(FrlOutput::GapOnly)),
            Call::Sink(SinkCall::ClearUpdateFlags(FLT_UPDATE)),
        ]
    );
}

#[test]
fn lts_3_drives_the_request_before_clearing_flt_update() {
    let raise_lane_1 = requests(LtpReq::None, LtpReq::FfeChange, LtpReq::None, LtpReq::None);
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::Lfsr0))
        .round(0, raise_lane_1)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (_, log) = logged(sink, &[R12]);
    let lfsr0 = Call::Phy(PhyCall::SendLtp(uniform(4, Some(LtpPattern::Lfsr0))));
    let clear = Call::Sink(SinkCall::ClearUpdateFlags(FLT_UPDATE));
    // The sink must never evaluate a stale pattern or level: the PHY gets them first.
    assert_eq!(
        calls_after(
            &log,
            Call::Sink(SinkCall::ReadLtpRequests(all(LtpReq::Lfsr0))),
            2
        ),
        [lfsr0, clear]
    );
    let after_raise = calls_after(&log, Call::Sink(SinkCall::ReadLtpRequests(raise_lane_1)), 3);
    assert_eq!(after_raise[0], lfsr0);
    assert!(matches!(
        after_raise[1],
        Call::Phy(PhyCall::AdjustEqualization(eq)) if eq.lane1.tx_ffe_level.value() == 1
    ));
    assert_eq!(after_raise[2], clear);
}

#[test]
fn lts_4_stops_the_patterns_then_configures_the_next_rate_as_lts_2_does() {
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::RateChange))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, log) = logged(sink, &[R12, R10]);
    assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R10 });
    assert_eq!(
        calls_after(
            &log,
            Call::Sink(SinkCall::ReadLtpRequests(all(LtpReq::RateChange))),
            8
        ),
        [
            Call::Phy(PhyCall::SendLtp(LanePatterns::default())),
            // From here as at the end of LTS:2: the lanes are restored after the rate
            // change, which may have reset them or left a bring-up pattern running.
            Call::Sink(SinkCall::ClearUpdateFlags(FLT_UPDATE)),
            Call::Phy(PhyCall::SetFrlRate(R10)),
            Call::Phy(PhyCall::AdjustEqualization(Lanes::new(R10).eq_params())),
            Call::Phy(PhyCall::SendLtp(LanePatterns::default())),
            Call::Phy(PhyCall::SetFrlOutput(FrlOutput::GapOnly)),
            Call::Sink(SinkCall::WriteConfig0Defaults),
            config_1(R10),
        ]
    );
}

#[test]
fn flt_no_timeout_holds_across_a_rate_drop() {
    let config = TrainingConfig {
        ltp_timeout: reads(2),
        ..TrainingConfig::default()
    };
    // The round at the lower rate comes after 5 polls: past ltp_polls, within the cap.
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::RateChange))
        .round(5, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, _) = run(sink, &[R12, R10], &config);
    assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R10 });
}

#[test]
fn flt_no_timeout_holds_across_a_retrain() {
    let config = TrainingConfig {
        ltp_timeout: reads(2),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .round(0, all(LtpReq::Lfsr0)) // the retrain request
        .round(5, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[R12], &config);
    assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R12 });
    assert_eq!(retrain_count(&phy), 1);
}

#[test]
fn a_txffe_raise_is_followed_under_flt_no_timeout() {
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::FfeChange))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, _, phy) = run(sink, &[R12], &TrainingConfig::default());
    assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R12 });
    assert_eq!(levels_sent(&phy), [[1, 1, 1, 1]]);
}

// --- Errors at every call site

fn sink_op(call: &SinkCall) -> SinkOp {
    match call {
        SinkCall::ReadFltReady(_) => SinkOp::ReadFltReady,
        SinkCall::ReadUpdateFlags(_) => SinkOp::ReadUpdateFlags,
        SinkCall::ClearUpdateFlags(_) => SinkOp::ClearUpdateFlags,
        SinkCall::ReadLtpRequests(_) => SinkOp::ReadLtpRequests,
        SinkCall::ReadSourceTestConfig(_) => SinkOp::ReadSourceTestConfig,
        SinkCall::WriteConfig0Defaults => SinkOp::WriteConfig0Defaults,
        SinkCall::WriteFrlConfig(_) => SinkOp::WriteFrlConfig,
    }
}

fn phy_op(call: &PhyCall) -> PhyOp {
    match call {
        PhyCall::SetFrlRate(_) => PhyOp::SetFrlRate,
        PhyCall::SendLtp(_) => PhyOp::SendLtp,
        PhyCall::SetFrlOutput(_) => PhyOp::SetFrlOutput,
        PhyCall::AdjustEqualization(_) => PhyOp::AdjustEqualization,
    }
}

/// Whether `result` reports a failed SCDC (`scdc`) or PHY operation: as the error itself
/// (followed by a successful LTS:L), or as LTS:L's own error after a fallback.
fn reports(result: &Result<Outcome, Error>, scdc: bool) -> bool {
    match result {
        Err(TrainingError::Scdc { exit, .. }) => scdc && *exit == TmdsExit::Exited,
        Err(TrainingError::Phy { exit, .. }) => !scdc && *exit == TmdsExit::Exited,
        Err(TrainingError::ExitFailed { error, .. }) => {
            if scdc {
                error.scdc.is_some()
            } else {
                error.phy.is_some()
            }
        }
        _ => false,
    }
}

/// Fails each call of each operation the scenario makes, one at a time, and checks that
/// every failure is reported: none is swallowed at any call site the scenario reaches. A
/// site no scenario reaches is not checked, so each branch with I/O of its own needs a
/// scenario that takes it; the three below together reach every one.
fn every_call_site_reports_its_error(sink: fn() -> SimSink, rates: &[HdmiForumFrl]) {
    let (_, reference, phy) = run_with_rates(sink(), SimPhy::new(), rates);
    let mut sites = 0;
    for (index, call) in reference.calls.iter().enumerate() {
        let op = sink_op(call);
        let nth = reference.calls[..=index]
            .iter()
            .filter(|c| sink_op(c) == op)
            .count() as u32;
        let (result, _, _) = run_with_rates(sink().fail_call(op, nth), SimPhy::new(), rates);
        assert!(reports(&result, true), "{op:?} call {nth}: {result:?}");
        sites += 1;
    }
    for (index, call) in phy.calls.iter().enumerate() {
        let op = phy_op(call);
        let nth = phy.calls[..=index]
            .iter()
            .filter(|c| phy_op(c) == op)
            .count() as u32;
        let (result, _, _) = run_with_rates(sink(), SimPhy::new().fail_call(op, nth), rates);
        assert!(reports(&result, false), "{op:?} call {nth}: {result:?}");
        sites += 1;
    }
    assert!(
        sites >= 20,
        "the scenario should reach many call sites, reached {sites}"
    );
}

fn run_with_rates(
    sink: SimSink,
    phy: SimPhy,
    rates: &[HdmiForumFrl],
) -> (Result<Outcome, Error>, SimSink, SimPhy) {
    let mut trainer = trainer(sink, phy);
    let result = trainer
        .train(rates, &TrainingConfig::default())
        .map(|trained| trained.outcome);
    let (sink, phy, ..) = trainer.into_parts();
    (result, sink, phy)
}

#[test]
fn errors_are_reported_at_every_call_site_of_a_success() {
    // Source test configuration, a TxFFE raise, a rate drop and a retrain.
    fn sink() -> SimSink {
        SimSink::new()
            .source_test(SourceTestConfig::default())
            .flt_ready_after(1)
            .round(0, all(LtpReq::Lfsr0))
            .round(0, all(LtpReq::FfeChange))
            .round(0, all(LtpReq::RateChange))
            .round(1, all(LtpReq::Lfsr1))
            .round(0, all(LtpReq::None))
            .round(0, all(LtpReq::None))
            .frl_start_after(1)
    }
    every_call_site_reports_its_error(sink, &[R12, R10]);
}

#[test]
fn errors_are_reported_at_every_call_site_of_a_fallback() {
    // Rates exhausted with FLT_update pending: LTS:L clears it.
    fn sink() -> SimSink {
        SimSink::new()
            .flt_ready_after(0)
            .round(0, all(LtpReq::Lfsr0))
            .round(0, all(LtpReq::RateChange))
    }
    every_call_site_reports_its_error(sink, &[R12]);
}

#[test]
fn errors_are_reported_at_every_call_site_of_a_source_test_update_and_both_flags() {
    // A `Source_Test_Update` in LTS:3 that changes the TxFFE restrictions (re-read,
    // cleared, equalization re-sent), then, on LTS:P's first poll, another change together
    // with `FRL_start` and `FLT_update` (re-read and re-sent in LTS:P; `FRL_start` cleared
    // before the retrain).
    fn sink() -> SimSink {
        SimSink::new()
            .source_test(SourceTestConfig::default())
            .flt_ready_after(0)
            .round_with_source_test(0, all(LtpReq::Lfsr0), PRE_SHOOT_ONLY)
            .round(0, all(LtpReq::None))
            .source_test_after(2, DE_EMPHASIS_ONLY)
            .round(0, all(LtpReq::Lfsr1))
            .frl_start_with_round(2)
            .round(0, all(LtpReq::None))
            .frl_start_after(0)
    }
    every_call_site_reports_its_error(sink, &[RATE]);
}

// --- Traces

#[cfg(feature = "alloc")]
mod traced {
    use super::*;
    use crate::trace::TrainingTrace;

    /// A trace with its steps as [`steps`] gives them.
    struct Steps {
        rates: Vec<HdmiForumFrl>,
        config: TrainingConfig,
        events: Vec<TrainingEventKind>,
    }

    fn trace(sink: SimSink, rates: &[HdmiForumFrl], config: &TrainingConfig) -> (Outcome, Steps) {
        let (result, trace) = trainer(sink, SimPhy::new()).train_traced(rates, config);
        let trace = Steps {
            events: steps(&trace.events),
            rates: trace.rates,
            config: trace.config,
        };
        (result.unwrap().outcome, trace)
    }

    /// The first example trace in the architecture doc.
    #[test]
    fn documented_trace_of_a_successful_attempt() {
        let sink = SimSink::new()
            .flt_ready_after(2)
            .round(
                0,
                requests(LtpReq::Lfsr0, LtpReq::Lfsr1, LtpReq::Lfsr2, LtpReq::Lfsr3),
            )
            .round(
                0,
                requests(LtpReq::None, LtpReq::FfeChange, LtpReq::None, LtpReq::None),
            )
            .round(38, all(LtpReq::None))
            .frl_start_after(5);
        let (outcome, trace) = trace(sink, &[R12], &TrainingConfig::default());
        assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R12 });
        assert_eq!(
            trace.events,
            [
                TrainingEventKind::SourceTestConfigRead {
                    config: SourceTestConfig::default(),
                },
                TrainingEventKind::FltReady { after_polls: 3 },
                TrainingEventKind::RateConfigured {
                    rate: R12,
                    ffe_levels: FfeLevels::new(3).unwrap(),
                },
                TrainingEventKind::LtpRequested {
                    requests: requests(LtpReq::Lfsr0, LtpReq::Lfsr1, LtpReq::Lfsr2, LtpReq::Lfsr3),
                },
                TrainingEventKind::LtpRequested {
                    requests: requests(LtpReq::None, LtpReq::FfeChange, LtpReq::None, LtpReq::None),
                },
                TrainingEventKind::FfeRaised { lane: 1, level: 1 },
                TrainingEventKind::TrainingPassed { after_polls: 41 },
                TrainingEventKind::FrlStart { after_polls: 6 },
            ]
        );
    }

    /// The second example trace in the architecture doc: the sink asks for a lower rate.
    #[test]
    fn documented_trace_of_a_rate_drop() {
        let sink = SimSink::new()
            .flt_ready_after(1)
            .round(0, all(LtpReq::RateChange))
            .round(5, all(LtpReq::Lfsr0))
            .round(5, all(LtpReq::None))
            .frl_start_after(3);
        let (outcome, trace) = trace(sink, &[R12, R10], &TrainingConfig::default());
        assert_eq!(outcome, TrainingOutcome::Success { achieved_rate: R10 });
        let three = FfeLevels::new(3).unwrap();
        assert_eq!(
            trace.events,
            [
                TrainingEventKind::SourceTestConfigRead {
                    config: SourceTestConfig::default(),
                },
                TrainingEventKind::FltReady { after_polls: 2 },
                TrainingEventKind::RateConfigured {
                    rate: R12,
                    ffe_levels: three,
                },
                TrainingEventKind::LtpRequested {
                    requests: all(LtpReq::RateChange),
                },
                TrainingEventKind::RateLowered { from: R12, to: R10 },
                TrainingEventKind::RateConfigured {
                    rate: R10,
                    ffe_levels: three,
                },
                TrainingEventKind::LtpRequested {
                    requests: all(LtpReq::Lfsr0),
                },
                TrainingEventKind::TrainingPassed { after_polls: 12 },
                TrainingEventKind::FrlStart { after_polls: 4 },
            ]
        );
    }

    #[test]
    fn a_timeout_after_flt_no_timeout_clears_records_the_polls_made() {
        // The flag holds LTS:3 past its normal limit of 2 reads; when the tester clears it
        // at the seventh, that limit has long passed, so one more read ends the state.
        let config = TrainingConfig {
            ltp_timeout: reads(2),
            ..TrainingConfig::default()
        };
        let sink = SimSink::new()
            .source_test(NO_TIMEOUT)
            .flt_ready_after(0)
            .round_with_source_test(6, all(LtpReq::Lfsr0), SourceTestConfig::default());
        let (outcome, trace) = trace(sink, &[RATE], &config);
        assert_eq!(
            outcome,
            TrainingOutcome::FallbackRequired {
                reason: FallbackReason::TrainingTimeout
            }
        );
        assert!(trace.events.contains(&TrainingEventKind::TrainingTimeout {
            polls: 8,
            clock_stalled: false
        }));
    }

    #[test]
    fn timeouts_record_the_limit_and_end_in_tmds() {
        let config = TrainingConfig {
            flt_ready_timeout: Some(reads(4)),
            ltp_timeout: reads(5),
            frl_start: FrlStartWait::Fail(reads(6)),
            ..TrainingConfig::default()
        };
        let cases = [
            (
                SimSink::new(),
                TrainingEventKind::FltReadyTimeout {
                    polls: 4,
                    clock_stalled: false,
                },
            ),
            (
                SimSink::new().flt_ready_after(0),
                TrainingEventKind::TrainingTimeout {
                    polls: 5,
                    clock_stalled: false,
                },
            ),
            (
                SimSink::new()
                    .flt_ready_after(0)
                    .round(0, all(LtpReq::None)),
                TrainingEventKind::FrlStartTimeout {
                    polls: 6,
                    clock_stalled: false,
                },
            ),
        ];
        for (sink, timeout) in cases {
            let (_, trace) = trace(sink, &[RATE], &config);
            assert_eq!(
                trace.events[trace.events.len() - 2..],
                [timeout, TrainingEventKind::ExitedToTmds]
            );
        }
    }

    #[test]
    fn exhausted_rates_end_in_tmds() {
        let sink = SimSink::new()
            .flt_ready_after(0)
            .round(0, all(LtpReq::RateChange));
        let (_, trace) = trace(sink, &[RATE], &TrainingConfig::default());
        assert_eq!(
            trace.events[trace.events.len() - 3..],
            [
                TrainingEventKind::LtpRequested {
                    requests: all(LtpReq::RateChange),
                },
                TrainingEventKind::RatesExhausted,
                TrainingEventKind::ExitedToTmds,
            ]
        );
    }

    #[test]
    fn exhausted_retrains_end_in_tmds() {
        let config = TrainingConfig {
            max_retrains: 1,
            ..TrainingConfig::default()
        };
        let (_, trace) = trace(retraining_sink(2), &[RATE], &config);
        let tail: Vec<_> = trace
            .events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    TrainingEventKind::RetrainRequested
                        | TrainingEventKind::RetrainsExhausted { .. }
                        | TrainingEventKind::ExitedToTmds
                )
            })
            .collect();
        assert_eq!(
            tail,
            [
                &TrainingEventKind::RetrainRequested,
                &TrainingEventKind::RetrainsExhausted { retrains: 1 },
                &TrainingEventKind::ExitedToTmds,
            ]
        );
    }

    #[test]
    fn source_test_reads_and_retrains_are_recorded() {
        let sink = SimSink::new()
            .source_test(SourceTestConfig::default())
            .flt_ready_after(0)
            .round(0, all(LtpReq::None))
            .round_with_source_test(0, all(LtpReq::Lfsr0), NO_TIMEOUT)
            .round(0, all(LtpReq::None))
            .frl_start_after(0);
        let (_, trace) = trace(sink, &[RATE], &TrainingConfig::default());
        let notable: Vec<_> = trace
            .events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    TrainingEventKind::SourceTestConfigRead { .. }
                        | TrainingEventKind::RetrainRequested
                )
            })
            .collect();
        // The retrain round carries the source-test change: LTS:P reads it before it
        // acts on the retrain request, and LTS:3 does not read it again.
        assert_eq!(
            notable,
            [
                &TrainingEventKind::SourceTestConfigRead {
                    config: SourceTestConfig::default(),
                },
                &TrainingEventKind::SourceTestConfigRead { config: NO_TIMEOUT },
                &TrainingEventKind::RetrainRequested,
            ]
        );
    }

    #[test]
    fn a_held_ffe_level_is_not_recorded_as_raised() {
        let config = TrainingConfig {
            ffe_levels: FfeLevels::new(1).unwrap(),
            ..TrainingConfig::default()
        };
        let sink = SimSink::new()
            .flt_ready_after(0)
            .round(0, all(LtpReq::FfeChange))
            .round(0, all(LtpReq::FfeChange))
            .round(0, all(LtpReq::None))
            .frl_start_after(0);
        let (_, trace) = trace(sink, &[RATE], &config);
        let raised = trace
            .events
            .iter()
            .filter(|e| matches!(e, TrainingEventKind::FfeRaised { .. }))
            .count();
        assert_eq!(raised, 4);
    }

    #[test]
    fn reserved_requests_are_recorded_on_every_lane() {
        let rate = HdmiForumFrl::Rate6Gbps3Lanes;
        let sink = SimSink::new()
            .flt_ready_after(0)
            .round(
                0,
                requests(
                    LtpReq::Lfsr0,
                    LtpReq::Reserved(0xC),
                    LtpReq::Lfsr0,
                    LtpReq::Reserved(0x9),
                ),
            )
            .round(0, all(LtpReq::None))
            .frl_start_after(0);
        let (_, trace) = trace(sink, &[rate], &TrainingConfig::default());
        let undefined: Vec<_> = trace
            .events
            .iter()
            .filter(|e| matches!(e, TrainingEventKind::UndefinedLtpRequest { .. }))
            .collect();
        // Lane 3 is not in use at a 3-lane rate, and is recorded as such.
        assert_eq!(
            undefined,
            [
                &TrainingEventKind::UndefinedLtpRequest {
                    lane: 1,
                    value: 0xC,
                    in_use: true
                },
                &TrainingEventKind::UndefinedLtpRequest {
                    lane: 3,
                    value: 0x9,
                    in_use: false
                },
            ]
        );
    }

    #[test]
    fn the_no_timeout_cap_is_recorded_instead_of_a_timeout() {
        let config = TrainingConfig {
            no_timeout_cap: reads(3),
            ..TrainingConfig::default()
        };
        let sink = SimSink::new()
            .source_test(NO_TIMEOUT)
            .flt_ready_after(0)
            .round(0, all(LtpReq::None));
        let (outcome, trace) = trace(sink, &[RATE], &config);
        assert_eq!(outcome, TrainingOutcome::NoTimeoutHold { rate: RATE });
        assert_eq!(
            trace.events.last(),
            Some(&TrainingEventKind::NoTimeoutCapReached {
                polls: 3,
                clock_stalled: false
            })
        );
        assert!(!trace.events.contains(&TrainingEventKind::ExitedToTmds));
    }

    #[test]
    fn frl_start_with_a_retrain_is_recorded() {
        let (_, trace) = trace(both_flags_sink(), &[RATE], &TrainingConfig::default());
        let at = trace
            .events
            .iter()
            .position(|e| *e == TrainingEventKind::FrlStartWithRetrain)
            .expect("recorded");
        assert_eq!(trace.events[at + 1], TrainingEventKind::RetrainRequested);
    }

    #[test]
    fn the_trace_carries_the_rates_and_config() {
        let config = TrainingConfig::default();
        let (_, trace) = trace(SimSink::new(), &[R12, R10], &config);
        assert_eq!(trace.rates, [R12, R10]);
        assert_eq!(trace.config, config);
    }

    #[test]
    fn train_with_events_delivers_the_traced_events() {
        let sink = || {
            SimSink::new()
                .source_test(SourceTestConfig::default())
                .flt_ready_after(2)
                .round(0, all(LtpReq::Lfsr1))
                .round(0, all(LtpReq::RateChange))
                .round(0, all(LtpReq::None))
                .frl_start_after(1)
        };
        let rates = [RATE, HdmiForumFrl::Rate3Gbps3Lanes];
        let config = TrainingConfig::default();
        let (_, trace) = trace(sink(), &rates, &config);
        let mut events = Vec::new();
        let _ = trainer(sink(), SimPhy::new())
            .train_with_events(&rates, &config, &mut |event| events.push(event));
        assert_eq!(steps(&events), trace.events);
    }

    #[test]
    fn traced_and_untraced_outcomes_match() {
        let sink = || {
            SimSink::new()
                .flt_ready_after(0)
                .round(0, all(LtpReq::Lfsr1))
                .round(0, all(LtpReq::None))
                .frl_start_after(0)
        };
        let mut trainer = trainer(sink(), SimPhy::new());
        let (outcome, trace) = trainer.train_at_rate_traced(RATE, &TrainingConfig::default());
        let (untraced, _, _) = run(sink(), &[RATE], &TrainingConfig::default());
        assert_eq!(outcome.map(|trained| trained.outcome), Ok(untraced));
        assert_eq!(trace.rates, [RATE]);
    }

    #[test]
    fn an_empty_rate_list_traces_only_the_refusal() {
        let (result, trace) =
            trainer(SimSink::new(), SimPhy::new()).train_traced(&[], &TrainingConfig::default());
        assert_eq!(result, Err(TrainingError::NoRates));
        assert_eq!(
            kinds(&trace.events),
            [
                TrainingEventKind::Refused {
                    reason: RefusalReason::NoRates
                },
                ended(TrainingEnd::Refused, ExitStatus::NotRun)
            ]
        );
        assert!(trace.rates.is_empty());
    }

    #[test]
    fn traced_errors_are_returned_with_the_trace() {
        let mut trainer = trainer(SimSink::new().fail(SinkOp::ReadUpdateFlags), SimPhy::new());
        let (result, trace) = trainer.train_traced(&[RATE], &TrainingConfig::default());
        let exit = TmdsExit::Failed(exit_error(true, false));
        assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
        assert_eq!(trace.rates, [RATE]);
        let failed = |ends| TrainingEventKind::ScdcStepFailed {
            step: TrainingStep::ReadUpdateFlags,
            kind: DdcErrorKind::Other,
            ends,
        };
        assert_eq!(
            steps(&trace.events),
            [
                failed(true),
                failed(false),
                TrainingEventKind::ExitToTmdsFailed {
                    scdc: true,
                    phy: false
                }
            ]
        );
    }

    #[test]
    fn an_error_trace_records_the_attempt_up_to_the_error() {
        let sink = SimSink::new()
            .flt_ready_after(2)
            .fail_call(SinkOp::ReadLtpRequests, 1)
            .round(0, all(LtpReq::Lfsr0));
        let (result, trace) =
            trainer(sink, SimPhy::new()).train_traced(&[RATE], &TrainingConfig::default());
        let exit = TmdsExit::Exited;
        assert_eq!(result, Err(TrainingError::Scdc { error: (), exit }));
        assert_eq!(
            steps(&trace.events),
            [
                TrainingEventKind::SourceTestConfigRead {
                    config: SourceTestConfig::default(),
                },
                TrainingEventKind::FltReady { after_polls: 3 },
                TrainingEventKind::RateConfigured {
                    rate: RATE,
                    ffe_levels: FfeLevels::new(3).unwrap()
                },
                TrainingEventKind::ScdcStepFailed {
                    step: TrainingStep::ReadLtpRequests,
                    kind: DdcErrorKind::Other,
                    ends: true
                },
                TrainingEventKind::ExitedToTmds,
            ]
        );
    }

    #[test]
    fn training_trace_new_sets_fields() {
        let events = Vec::from([TrainingEvent::new(
            Timestamp::default(),
            TrainingEventKind::ExitedToTmds,
        )]);
        let trace =
            TrainingTrace::new(Vec::from([RATE]), TrainingConfig::default(), events.clone());
        assert_eq!(trace.rates, [RATE]);
        assert_eq!(trace.config, TrainingConfig::default());
        assert_eq!(trace.events, events);
    }
}

// --- The sync driver

/// The size of the training future over the sync driver's I/O, which the sync driver
/// keeps on the caller's stack. A budget, not a target: raise it deliberately when a
/// change needs more, and record why.
#[test]
fn the_training_future_stays_within_its_size_budget() {
    // Without `alloc`, `Trained` carries its warnings inline (`MAX_WARNINGS` slots).
    // Raised by 8 for the `FLT_no_timeout` tracking that holds the link after an error
    // under test, and by 16 for the tester's TxFFE restrictions (held for the attempt and
    // re-sent to the PHY when a `Source_Test_Update` changes them in LTS:3), and by 24 for
    // handling `Source_Test_Update` in LTS:P as well (and in LTS:3 without `FLT_update`),
    // and by 16 (`alloc`) or 24 for the timed wait each state holds across its reads,
    // and by 40 for what bounds the events: the values last recorded and the counts.
    #[cfg(feature = "alloc")]
    const BUDGET: usize = 488;
    #[cfg(not(feature = "alloc"))]
    const BUDGET: usize = 520;
    let (mut scdc, mut phy) = (SimSink::new(), SimPhy::new());
    let clock = SimClock::new();
    let mut delay = clock.clone();
    let mut io = SyncIo {
        scdc: &mut scdc,
        phy: &mut phy,
        clock: &clock,
        delay: &mut delay,
        cancel: &NoCancel,
    };
    let config = TrainingConfig::default();
    let mut record = |_| {};
    let future = crate::lts::run(&mut io, &[RATE], &config, &mut record);
    let size = core::mem::size_of_val(&future);
    std::println!("training future: {size} bytes");
    assert!(size <= BUDGET, "{size} bytes, budget {BUDGET}");
}

/// A future that is `Pending` once before completing, as I/O that waits would be.
struct WaitOnce(bool);

impl Future for WaitOnce {
    type Output = ();

    fn poll(mut self: core::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

#[test]
#[should_panic(expected = "plumbob's sync training waited on I/O")]
fn the_sync_driver_rejects_a_future_that_waits() {
    // `block_on` over a future that waits, with the trainer's output type: the guard
    // that turns a plumbob bug into a panic rather than a dropped attempt.
    let waits = async {
        WaitOnce(false).await;
        Err::<Trained<(), ()>, TrainingError<(), ()>>(TrainingError::NoRates)
    };
    let _ = block_on(waits);
}

/// A `Send` I/O whose sink is ready at once: `FLT_ready`, every lane passing and
/// `FRL_start` on the first poll, so an attempt succeeds and calls every operation.
struct ReadyIo {
    frl_started: bool,
}

impl TrainingIo for ReadyIo {
    type ScdcError = ();
    type PhyError = ();

    async fn read_flt_ready(&mut self) -> Result<bool, ()> {
        Ok(true)
    }

    async fn read_update_flags(&mut self) -> Result<UpdateFlags, ()> {
        Ok(UpdateFlags {
            flt_update: !self.frl_started,
            frl_start: self.frl_started,
            ..UpdateFlags::default()
        })
    }

    async fn clear_update_flags(&mut self, _flags: ClearableUpdateFlags) -> Result<(), ()> {
        Ok(())
    }

    async fn read_ltp_requests(&mut self) -> Result<LtpRequests, ()> {
        // The lanes pass; LTS:P sees `FRL_start` next.
        self.frl_started = true;
        Ok(all(LtpReq::None))
    }

    async fn read_source_test_config(&mut self) -> Result<SourceTestConfig, ()> {
        Ok(SourceTestConfig::default())
    }

    async fn write_config_0_defaults(&mut self) -> Result<(), ()> {
        Ok(())
    }

    async fn write_frl_config(&mut self, _config: FrlConfig) -> Result<(), ()> {
        Ok(())
    }

    async fn set_frl_rate(&mut self, _rate: HdmiForumFrl) -> Result<(), ()> {
        Ok(())
    }

    async fn send_ltp(&mut self, _patterns: LanePatterns) -> Result<(), ()> {
        Ok(())
    }

    async fn set_frl_output(&mut self, _output: FrlOutput) -> Result<(), ()> {
        Ok(())
    }

    async fn adjust_equalization(&mut self, _params: EqParams) -> Result<(), ()> {
        Ok(())
    }

    // Nothing here waits long enough for a limit to matter.
    fn now(&self) -> Timestamp {
        Timestamp::default()
    }

    async fn delay(&mut self, _duration: Duration) {}

    fn cancelled(&self) -> bool {
        false
    }
}

/// Passes `future` through, requiring it to be `Send`: a future that compiles here can be
/// spawned on a multi-threaded executor.
fn spawnable<T: Send>(future: T) -> T {
    future
}

#[test]
fn the_training_futures_are_send_over_send_io() {
    // Compile-time first: neither future may hold anything that is not `Send` across an
    // `.await`. Then run them, so the check is of futures that work.
    let mut io = ReadyIo { frl_started: false };
    let mut record = |_| {};
    let config = TrainingConfig::default();
    let trained = block_on(spawnable(crate::lts::run(
        &mut io,
        &[RATE],
        &config,
        &mut record,
    )));
    assert!(matches!(
        trained.map(|trained| trained.outcome),
        Ok(TrainingOutcome::Success {
            achieved_rate: RATE,
            ..
        })
    ));
    let exit = block_on(spawnable(crate::lts::exit_to_tmds(&mut io, &mut record)));
    assert_eq!(exit, Ok(()));
}

// --- Timed waits

/// Trains over `sink` on `clock`, keeping the events.
fn train_on(
    sink: SimSink,
    clock: SimClock,
    config: &TrainingConfig,
) -> (Trained<(), ()>, Vec<TrainingEventKind>, SimSink, SimPhy) {
    let mut trainer = FrlTrainer::new(sink, SimPhy::new(), clock.clone(), clock);
    let mut events = Vec::new();
    let trained = trainer
        .train_with_events(&[RATE], config, &mut |event| events.push(event))
        .unwrap();
    let (sink, phy, ..) = trainer.into_parts();
    (trained, steps(&events), sink, phy)
}

fn flt_ready_polls(events: &[TrainingEventKind]) -> Option<(u32, bool)> {
    events.iter().find_map(|event| match *event {
        TrainingEventKind::FltReadyTimeout {
            polls,
            clock_stalled,
        } => Some((polls, clock_stalled)),
        _ => None,
    })
}

#[test]
fn a_wait_reads_at_once_then_every_interval_and_last_at_its_limit() {
    let clock = SimClock::new();
    let config = TrainingConfig {
        flt_ready_timeout: Some(Duration::from_millis(5)),
        ..TrainingConfig::default()
    };
    let (_, events, ..) = train_on(SimSink::new(), clock.clone(), &config);
    // Reads at 0, 2, 4 and 5 ms: the last delay is only the time left.
    let ms = Duration::from_millis;
    assert_eq!(clock.delays(), [ms(2), ms(2), ms(1)]);
    assert_eq!(flt_ready_polls(&events), Some((4, false)));
}

#[test]
fn a_zero_limit_reads_once() {
    let clock = SimClock::new();
    let config = TrainingConfig {
        flt_ready_timeout: Some(Duration::ZERO),
        ..TrainingConfig::default()
    };
    let (_, events, ..) = train_on(SimSink::new(), clock.clone(), &config);
    assert_eq!(clock.delays(), []);
    assert_eq!(flt_ready_polls(&events), Some((1, false)));
}

#[test]
fn a_clock_that_stands_still_ends_a_limited_wait() {
    let max = crate::lts::MAX_READS_WITHOUT_PROGRESS;
    for poll_interval in [Duration::from_millis(2), Duration::ZERO] {
        let config = TrainingConfig {
            flt_ready_timeout: Some(Duration::MAX),
            poll_interval,
            ..TrainingConfig::default()
        };
        let (trained, events, ..) = train_on(SimSink::new(), SimClock::frozen(), &config);
        assert_eq!(trained.outcome, fallback(FallbackReason::FltReadyTimeout));
        assert_eq!(flt_ready_polls(&events), Some((max, true)));
    }
}

#[test]
fn an_unlimited_wait_outlasts_the_stuck_clock_guard() {
    let polls = crate::lts::MAX_READS_WITHOUT_PROGRESS + 10;
    let config = TrainingConfig {
        flt_ready_timeout: None,
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(polls)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (trained, ..) = train_on(sink, SimClock::frozen(), &config);
    assert_eq!(
        trained.outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
}

#[test]
fn flt_no_timeout_caps_an_unlimited_wait() {
    let config = TrainingConfig {
        flt_ready_timeout: None,
        no_timeout_cap: reads(5),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new().source_test(NO_TIMEOUT);
    let (trained, ..) = train_on(sink, SimClock::new(), &config);
    assert_eq!(
        trained.outcome,
        TrainingOutcome::NoTimeoutHold { rate: RATE }
    );
}

#[test]
fn proceed_needs_its_limit_to_pass_not_a_stuck_clock() {
    let config = TrainingConfig {
        frl_start: FrlStartWait::Proceed(reads(3)),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    let (trained, events, ..) = train_on(sink, SimClock::frozen(), &config);
    assert_eq!(trained.outcome, fallback(FallbackReason::FrlStartTimeout));
    assert_eq!(trained.warnings(), []);
    assert!(events.contains(&TrainingEventKind::FrlStartTimeout {
        polls: crate::lts::MAX_READS_WITHOUT_PROGRESS,
        clock_stalled: true
    }));
}

#[test]
fn proceed_succeeds_without_frl_start_and_warns() {
    let config = TrainingConfig {
        frl_start: FrlStartWait::Proceed(reads(3)),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    let (trained, events, sink, phy) = train_on(sink, SimClock::new(), &config);
    assert_eq!(
        trained.outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    assert_eq!(trained.warnings(), [TrainingWarning::FrlStartNotSeen]);
    assert_eq!(
        events.last(),
        Some(&TrainingEventKind::FrlStartNotSeen { polls: 3 })
    );
    // No LTS:L: the link stays in FRL.
    assert_eq!(frl_configs(&sink), [RATE]);
    assert_eq!(phy_rates(&phy), [RATE]);
}

#[test]
fn proceed_still_holds_under_flt_no_timeout() {
    let config = TrainingConfig {
        frl_start: FrlStartWait::Proceed(reads(3)),
        no_timeout_cap: reads(5),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    let (trained, ..) = train_on(sink, SimClock::new(), &config);
    assert_eq!(
        trained.outcome,
        TrainingOutcome::NoTimeoutHold { rate: RATE }
    );
    assert_eq!(trained.warnings(), []);
}

#[test]
fn an_unlimited_frl_start_wait_waits_past_the_default() {
    let config = TrainingConfig {
        frl_start: FrlStartWait::Unlimited,
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .frl_start_after(500);
    let clock = SimClock::new();
    let (trained, ..) = train_on(sink, clock.clone(), &config);
    assert_eq!(
        trained.outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    assert!(clock.elapsed() >= Duration::from_secs(1));
}

/// A sink that asks for a TxFFE raise after 4 reads of `Update_0`, then passes after 4
/// more, under a limit of 6 reads: it passes only if the raise restarts the time.
fn late_ffe_sink() -> SimSink {
    SimSink::new()
        .flt_ready_after(0)
        .round(4, all(LtpReq::FfeChange))
        .round(4, all(LtpReq::None))
        .frl_start_after(0)
}

#[test]
fn a_txffe_raise_does_not_restart_lts_3_by_default() {
    let config = TrainingConfig {
        ltp_timeout: reads(6),
        ..TrainingConfig::default()
    };
    let (trained, _, sink, _) = train_on(late_ffe_sink(), SimClock::new(), &config);
    assert_eq!(trained.outcome, fallback(FallbackReason::TrainingTimeout));
    assert_eq!(frl_configs(&sink), [RATE, HdmiForumFrl::NotSupported]);
}

#[test]
fn a_txffe_raise_restarts_lts_3_and_rewrites_config_1_when_set() {
    let config = TrainingConfig {
        ltp_timeout: reads(6),
        on_ffe_change: OnFfeChange::Restart,
        ..TrainingConfig::default()
    };
    let (trained, _, sink, _) = train_on(late_ffe_sink(), SimClock::new(), &config);
    assert_eq!(
        trained.outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
    assert_eq!(frl_configs(&sink), [RATE, RATE]);
}

// --- Cancel

/// A flag that sets itself at the given read of a sink's polled registers, the read
/// still being made.
struct CancelAt<'a> {
    sink: SimSink,
    flag: &'a AtomicBool,
    read: u32,
    reads: u32,
}

impl CancelAt<'_> {
    fn count(&mut self) {
        self.reads += 1;
        if self.reads == self.read {
            self.flag.store(true, Ordering::Relaxed);
        }
    }
}

impl ScdcClient for CancelAt<'_> {
    type Error = ();

    fn read_flt_ready(&mut self) -> Result<bool, ()> {
        self.count();
        self.sink.read_flt_ready()
    }

    fn read_update_flags(&mut self) -> Result<UpdateFlags, ()> {
        self.count();
        self.sink.read_update_flags()
    }

    fn clear_update_flags(&mut self, flags: ClearableUpdateFlags) -> Result<(), ()> {
        self.sink.clear_update_flags(flags)
    }

    fn read_ltp_requests(&mut self) -> Result<LtpRequests, ()> {
        self.sink.read_ltp_requests()
    }

    fn read_source_test_config(&mut self) -> Result<SourceTestConfig, ()> {
        self.sink.read_source_test_config()
    }

    fn write_config_0_defaults(&mut self) -> Result<(), ()> {
        self.sink.write_config_0_defaults()
    }

    fn write_frl_config(&mut self, config: FrlConfig) -> Result<(), ()> {
        self.sink.write_frl_config(config)
    }
}

/// Trains over `sink`, setting the flag during its `read`th polled read (0: before the
/// call). The first polled read is LTS:2's `Update_0`, the second `FLT_ready`.
fn cancel_at(
    sink: SimSink,
    read: u32,
    rates: &[HdmiForumFrl],
    config: &TrainingConfig,
) -> (Outcome, SimSink, SimPhy) {
    cancel_with(sink, SimPhy::new(), read, rates, config)
}

fn cancel_with(
    sink: SimSink,
    phy: SimPhy,
    read: u32,
    rates: &[HdmiForumFrl],
    config: &TrainingConfig,
) -> (Outcome, SimSink, SimPhy) {
    let flag = AtomicBool::new(read == 0);
    let client = CancelAt {
        sink,
        flag: &flag,
        read,
        reads: 0,
    };
    let mut trainer = trainer(client, phy).with_cancel(&flag);
    let outcome = trainer.train(rates, config).unwrap().outcome;
    let (client, phy, ..) = trainer.into_parts();
    (outcome, client.sink, phy)
}

fn cancelled(at: CancelPoint, exit: TmdsExit<(), ()>) -> Outcome {
    TrainingOutcome::Cancelled { at, exit }
}

#[test]
fn a_flag_set_at_entry_does_no_io() {
    let (outcome, sink, phy) = cancel_at(full_sink(), 0, &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, cancelled(CancelPoint::Entry, TmdsExit::Skipped));
    assert_eq!(sink.calls, []);
    assert_eq!(phy.calls, []);
}

#[test]
fn a_cancel_is_seen_before_the_next_read_and_runs_lts_l() {
    // The flag is set during the first read of FLT_ready, which is false.
    let sink = SimSink::new();
    let (outcome, sink, phy) = cancel_at(sink, 2, &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, cancelled(CancelPoint::FltReady, TmdsExit::Exited));
    assert_eq!(count(&sink, |c| matches!(c, SinkCall::ReadFltReady(_))), 1);
    assert_in_tmds(&sink, &phy);
}

#[test]
fn a_cancel_before_a_rate_leaves_it_unconfigured() {
    // FLT_ready asserts on the read during which the flag is set.
    let sink = SimSink::new().flt_ready_after(0);
    let (outcome, sink, phy) = cancel_at(sink, 2, &[RATE], &TrainingConfig::default());
    assert_eq!(
        outcome,
        cancelled(CancelPoint::BeforeRate(RATE), TmdsExit::Exited)
    );
    // Only LTS:L's writes.
    assert_eq!(frl_configs(&sink), [HdmiForumFrl::NotSupported]);
    assert_eq!(phy_rates(&phy), [HdmiForumFrl::NotSupported]);
}

#[test]
fn a_cancel_is_seen_in_lts_3() {
    let sink = SimSink::new().flt_ready_after(0);
    let (outcome, sink, phy) = cancel_at(sink, 4, &[RATE], &TrainingConfig::default());
    assert_eq!(
        outcome,
        cancelled(CancelPoint::Training(RATE), TmdsExit::Exited)
    );
    assert_in_tmds(&sink, &phy);
}

#[test]
fn a_cancel_is_seen_in_lts_p() {
    // LTS:3 passes on its first read, the third polled one.
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None));
    let (outcome, sink, phy) = cancel_at(sink, 3, &[RATE], &TrainingConfig::default());
    assert_eq!(
        outcome,
        cancelled(CancelPoint::FrlStart(RATE), TmdsExit::Exited)
    );
    assert_in_tmds(&sink, &phy);
}

#[test]
fn frl_start_already_read_is_success() {
    // The flag is set during the read that sees FRL_start, the fourth polled one.
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, ..) = cancel_at(sink, 4, &[RATE], &TrainingConfig::default());
    assert_eq!(
        outcome,
        TrainingOutcome::Success {
            achieved_rate: RATE
        }
    );
}

#[test]
fn a_cancel_under_flt_no_timeout_still_runs_lts_l() {
    let sink = SimSink::new().source_test(NO_TIMEOUT);
    let (outcome, sink, phy) = cancel_at(sink, 3, &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, cancelled(CancelPoint::FltReady, TmdsExit::Exited));
    assert_in_tmds(&sink, &phy);
}

#[test]
fn exit_to_tmds_on_cancel_off_leaves_both_ends_as_they_were() {
    let config = TrainingConfig {
        exit_to_tmds_on_cancel: false,
        ..TrainingConfig::default()
    };
    let sink = SimSink::new().flt_ready_after(0);
    let (outcome, sink, phy) = cancel_at(sink, 4, &[RATE], &config);
    assert_eq!(
        outcome,
        cancelled(CancelPoint::Training(RATE), TmdsExit::Skipped)
    );
    assert_eq!(frl_configs(&sink), [RATE]);
    assert_eq!(phy_rates(&phy), [RATE]);
}

#[test]
fn a_failed_lts_l_after_a_cancel_is_an_outcome_not_an_error() {
    // An unplugged sink: LTS:L's `Config_1` write fails.
    let sink = SimSink::new().fail(SinkOp::WriteFrlConfig);
    let (outcome, _, phy) = cancel_at(sink, 2, &[RATE], &TrainingConfig::default());
    let exit = TmdsExit::Failed(exit_error(true, false));
    assert_eq!(outcome, cancelled(CancelPoint::FltReady, exit));
    assert_eq!(phy_rates(&phy), [HdmiForumFrl::NotSupported]);
}

#[test]
fn a_read_that_fails_with_the_flag_set_is_a_cancel() {
    // An unplug: the flag is set during the read of FLT_ready, which fails.
    let sink = SimSink::new().fail_call(SinkOp::ReadFltReady, 1);
    let (outcome, sink, phy) = cancel_at(sink, 2, &[RATE], &TrainingConfig::default());
    let at = CancelPoint::FailedOperation;
    assert_eq!(outcome, cancelled(at, TmdsExit::Exited));
    assert_in_tmds(&sink, &phy);
}

#[test]
fn a_failure_with_the_flag_set_follows_the_cancel_settings() {
    let at = CancelPoint::FailedOperation;
    // The caller asked for the stop, so FLT_no_timeout does not hold the link.
    let sink = SimSink::new()
        .source_test(NO_TIMEOUT)
        .fail_call(SinkOp::ReadFltReady, 1);
    let (outcome, ..) = cancel_at(sink, 2, &[RATE], &TrainingConfig::default());
    assert_eq!(outcome, cancelled(at, TmdsExit::Exited));
    // `exit_to_tmds_on_cancel` decides, not `exit_to_tmds_on_error`.
    let config = TrainingConfig {
        exit_to_tmds_on_cancel: false,
        ..TrainingConfig::default()
    };
    let sink = SimSink::new().fail_call(SinkOp::ReadFltReady, 1);
    let (outcome, sink, _) = cancel_at(sink, 2, &[RATE], &config);
    assert_eq!(outcome, cancelled(at, TmdsExit::Skipped));
    assert_eq!(frl_configs(&sink), []);
}

#[test]
fn a_fallback_whose_lts_l_fails_with_the_flag_set_is_a_cancel() {
    // FLT_ready's only read sets the flag and ends the wait; then LTS:L cannot write.
    let config = TrainingConfig {
        flt_ready_timeout: Some(Duration::ZERO),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new().fail(SinkOp::WriteFrlConfig);
    let (outcome, ..) = cancel_at(sink, 2, &[RATE], &config);
    let exit = TmdsExit::Failed(exit_error(true, false));
    assert_eq!(outcome, cancelled(CancelPoint::FailedOperation, exit));
}

// --- Events

/// Every event of one call, and the clock it ran on.
fn events_of(
    sink: SimSink,
    phy: SimPhy,
    rates: &[HdmiForumFrl],
    config: &TrainingConfig,
) -> Vec<TrainingEvent> {
    let mut events = Vec::new();
    let _ = trainer(sink, phy).train_with_events(rates, config, &mut |event| events.push(event));
    events
}

fn kinds(events: &[TrainingEvent]) -> Vec<TrainingEventKind> {
    events.iter().map(|event| event.kind).collect()
}

fn ended(end: TrainingEnd, exit: ExitStatus) -> TrainingEventKind {
    TrainingEventKind::Ended { end, exit }
}

#[test]
fn an_attempt_starts_and_ends_and_is_stamped() {
    let config = TrainingConfig::default();
    let sink = SimSink::new()
        .flt_ready_after(2)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let events = events_of(sink, SimPhy::new(), &[RATE], &config);
    let TrainingEventKind::Started {
        config: started,
        rates,
    } = events[0].kind
    else {
        panic!("{events:?}");
    };
    assert_eq!((started, rates.as_slice()), (config, &[RATE][..]));
    assert_eq!(
        events.last().map(|event| event.kind),
        Some(ended(TrainingEnd::Success(RATE), ExitStatus::NotRun))
    );
    // FLT_ready asserts on the third read, two intervals in.
    let ready = events
        .iter()
        .find(|event| matches!(event.kind, TrainingEventKind::FltReady { .. }))
        .unwrap();
    assert_eq!(ready.at, Timestamp::from_micros(4_000));
    assert!(events.is_sorted_by_key(|event| event.at));
}

#[test]
fn a_refused_list_records_the_refusal_and_the_end() {
    let config = TrainingConfig::default();
    let rates = [RATE, RATE];
    for (rates, reason) in [
        (&[][..], RefusalReason::NoRates),
        (
            &rates[..],
            RefusalReason::InvalidRates {
                index: 1,
                rate: RATE,
            },
        ),
    ] {
        let events = events_of(SimSink::new(), SimPhy::new(), rates, &config);
        assert_eq!(
            kinds(&events),
            [
                TrainingEventKind::Refused { reason },
                ended(TrainingEnd::Refused, ExitStatus::NotRun)
            ]
        );
    }
}

#[test]
fn a_fallback_and_a_cancel_say_what_lts_l_did() {
    let config = TrainingConfig::default();
    let events = events_of(SimSink::new(), SimPhy::new(), &[RATE], &config);
    assert_eq!(
        events.last().map(|event| event.kind),
        Some(ended(
            TrainingEnd::Fallback(FallbackReason::FltReadyTimeout),
            ExitStatus::Exited
        ))
    );

    let flag = AtomicBool::new(true);
    let mut events = Vec::new();
    trainer(SimSink::new(), SimPhy::new())
        .with_cancel(&flag)
        .train_with_events(&[RATE], &config, &mut |event| events.push(event))
        .unwrap();
    assert_eq!(
        kinds(&events)[1..],
        [ended(
            TrainingEnd::Cancelled(CancelPoint::Entry),
            ExitStatus::Skipped
        )]
    );
}

#[test]
fn a_failed_step_is_named_with_its_kind() {
    let config = TrainingConfig::default();
    let sink = full_sink().fail_call(SinkOp::ReadLtpRequests, 1);
    let events = kinds(&events_of(sink, SimPhy::new(), &[RATE], &config));
    assert!(events.contains(&TrainingEventKind::ScdcStepFailed {
        step: TrainingStep::ReadLtpRequests,
        kind: DdcErrorKind::Other,
        ends: true
    }));
    assert_eq!(
        events.last(),
        Some(&ended(TrainingEnd::ScdcError, ExitStatus::Exited))
    );

    let phy = SimPhy::new().fail(PhyOp::SendLtp);
    let events = kinds(&events_of(full_sink(), phy, &[RATE], &config));
    // The attempt's step, then LTS:L's, which goes on.
    for ends in [true, false] {
        assert!(events.contains(&TrainingEventKind::PhyStepFailed {
            step: TrainingStep::SendLtp,
            ends
        }));
    }
    assert_eq!(
        events.last(),
        Some(&ended(
            TrainingEnd::PhyError,
            ExitStatus::Failed {
                scdc: false,
                phy: true
            }
        ))
    );
}

fn requested(events: &[TrainingEvent]) -> usize {
    kinds(events)
        .iter()
        .filter(|kind| matches!(kind, TrainingEventKind::LtpRequested { .. }))
        .count()
}

#[test]
fn a_repeated_request_is_recorded_once_and_every_time_in_the_warnings() {
    let value = LtpReq::Reserved(0x9);
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(value))
        .round(0, all(value))
        .round(0, all(value))
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let mut events = Vec::new();
    let trained = trainer(sink, SimPhy::new())
        .train_with_events(&[RATE], &TrainingConfig::default(), &mut |event| {
            events.push(event)
        })
        .unwrap();
    assert_eq!(requested(&events), 1);
    let undefined = kinds(&events)
        .iter()
        .filter(|kind| matches!(kind, TrainingEventKind::UndefinedLtpRequest { .. }))
        .count();
    assert_eq!(undefined, 4);
    assert!(matches!(
        trained.warnings()[0],
        TrainingWarning::UndefinedLtpRequest { count: 3, .. }
    ));
}

#[test]
fn a_sink_that_keeps_changing_its_requests_is_counted_past_the_limit() {
    let extra = 5;
    let mut sink = SimSink::new().flt_ready_after(0);
    for i in 0..MAX_SINK_EVENTS_PER_PASS + extra {
        let req = if i % 2 == 0 {
            LtpReq::Lfsr0
        } else {
            LtpReq::Lfsr1
        };
        sink = sink.round(0, all(req));
    }
    let config = TrainingConfig::default();
    let events = events_of(
        sink.round(0, all(LtpReq::None)).frl_start_after(0),
        SimPhy::new(),
        &[RATE],
        &config,
    );
    assert_eq!(requested(&events), MAX_SINK_EVENTS_PER_PASS);
    let kinds = kinds(&events);
    let left_out = kinds
        .iter()
        .position(|kind| {
            *kind
                == TrainingEventKind::EventsLeftOut {
                    count: extra as u32,
                }
        })
        .unwrap();
    assert!(matches!(
        kinds[left_out + 1],
        TrainingEventKind::TrainingPassed { .. }
    ));
}

/// The `FLT_no_timeout` of each `SourceTestConfigRead` recorded.
fn no_timeout_reads(events: &[TrainingEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            TrainingEventKind::SourceTestConfigRead { config } => Some(config.flt_no_timeout),
            _ => None,
        })
        .collect()
}

#[test]
fn lane_requests_past_their_limit_leave_source_test_changes_recorded() {
    // The requests use up their places, then the tester sets FLT_no_timeout.
    let mut sink = SimSink::new().flt_ready_after(0);
    for i in 0..MAX_SINK_EVENTS_PER_PASS + 1 {
        let req = if i % 2 == 0 {
            LtpReq::Lfsr0
        } else {
            LtpReq::Lfsr1
        };
        sink = sink.round(0, all(req));
    }
    let sink = sink.round_with_source_test(0, all(LtpReq::Lfsr2), NO_TIMEOUT);
    let events = events_of(sink, SimPhy::new(), &[RATE], &TrainingConfig::default());
    assert_eq!(no_timeout_reads(&events), [false, true]);
}

#[test]
fn source_test_changes_have_a_limit_of_their_own() {
    let changes = MAX_SOURCE_TEST_EVENTS_PER_PASS + 2;
    let mut sink = SimSink::new().flt_ready_after(0);
    for i in 0..changes {
        let config = if i % 2 == 0 {
            PRE_SHOOT_ONLY
        } else {
            DE_EMPHASIS_ONLY
        };
        sink = sink.round_with_source_test(0, all(LtpReq::Lfsr0), config);
    }
    let sink = sink.round(0, all(LtpReq::None)).frl_start_after(0);
    let events = events_of(sink, SimPhy::new(), &[RATE], &TrainingConfig::default());
    assert_eq!(
        no_timeout_reads(&events).len(),
        MAX_SOURCE_TEST_EVENTS_PER_PASS
    );
    // LTS:2's read takes one of the first pass's places.
    let count = (changes + 1 - MAX_SOURCE_TEST_EVENTS_PER_PASS) as u32;
    assert!(kinds(&events).contains(&TrainingEventKind::EventsLeftOut { count }));
}

#[test]
fn no_attempt_passes_the_published_bounds() {
    // A sink that asks for every raise, alternates, and retrains; then a PHY whose LTS:L
    // steps fail.
    let config = TrainingConfig {
        on_ffe_change: OnFfeChange::Restart,
        ..TrainingConfig::default()
    };
    let mut sink = SimSink::new().flt_ready_after(0);
    for i in 0..40 {
        let req = if i % 2 == 0 {
            LtpReq::FfeChange
        } else {
            LtpReq::Reserved(0x9)
        };
        sink = sink.round(0, all(req));
    }
    let sink = sink.round(0, all(LtpReq::None)).frl_start_after(0);
    let events = events_of(sink, SimPhy::new(), &[RATE], &config);
    assert!(events.len() <= max_events(1, config.max_retrains));
    let events = events_of(
        both_flags_sink(),
        SimPhy::new().fail(PhyOp::SendLtp),
        &[RATE],
        &config,
    );
    assert!(events.len() <= max_events(1, config.max_retrains));

    let mut exit = Vec::new();
    let sink = SimSink::new().fail(SinkOp::WriteFrlConfig);
    let phy = SimPhy::new().fail(PhyOp::SetFrlRate);
    let _ = trainer(sink, phy).exit_to_tmds_with_events(&mut |event| exit.push(event));
    assert!(exit.len() <= MAX_EXIT_EVENTS);
    assert_eq!(exit[0].kind, TrainingEventKind::ExitStarted);
    assert_eq!(max_events(usize::MAX, u32::MAX), usize::MAX);
}

// --- Worst case

/// The simulated time of the longest attempt over `rates`: a sink that answers on the last
/// read of every wait, raises one lane at a time where each raise restarts LTS:3's time,
/// asks for every rate step and every retrain, and never sets `FRL_start`.
fn worst_case(rates: &[HdmiForumFrl], no_timeout: bool, on_ffe_change: OnFfeChange) -> Duration {
    let config = TrainingConfig {
        on_ffe_change,
        ..TrainingConfig::default()
    };
    let interval = config.poll_interval.as_millis();
    let cap = config.no_timeout_cap;
    // The empty reads before the one made at `limit`.
    let last = |limit: Duration| {
        let limit = if no_timeout { cap } else { limit };
        (limit.as_millis() / interval) as u32
    };
    let ltp = last(config.ltp_timeout);
    let frl_start = last(config.frl_start.limit().unwrap());

    let mut sink = SimSink::new().flt_ready_after(last(config.flt_ready_timeout.unwrap()));
    if no_timeout {
        sink = sink.source_test(NO_TIMEOUT);
    }
    for (i, rate) in rates.iter().enumerate() {
        if on_ffe_change == OnFfeChange::Restart {
            for lane in 0..rate.lanes().count() {
                let mut raise = all(LtpReq::Lfsr0);
                *[
                    &mut raise.lane0,
                    &mut raise.lane1,
                    &mut raise.lane2,
                    &mut raise.lane3,
                ][lane] = LtpReq::FfeChange;
                for _ in 0..config.ffe_levels.value() {
                    sink = sink.round(ltp, raise);
                }
            }
        }
        if i + 1 < rates.len() {
            sink = sink.round(ltp, all(LtpReq::RateChange));
        }
    }
    sink = sink.round(ltp, all(LtpReq::None));
    for _ in 0..config.max_retrains {
        // LTS:P sees the request to retrain; LTS:3 takes it with its first read, which
        // leaves one read fewer before the limit, then passes.
        sink = sink
            .round(frl_start, all(LtpReq::Lfsr0))
            .round(ltp - 1, all(LtpReq::None));
    }

    let clock = SimClock::new();
    let mut trainer = FrlTrainer::new(sink, SimPhy::new(), clock.clone(), clock.clone());
    let trained = trainer.train(rates, &config).unwrap();
    let rate = *rates.last().unwrap();
    assert_eq!(
        trained.outcome,
        if no_timeout {
            TrainingOutcome::NoTimeoutHold { rate }
        } else {
            fallback(FallbackReason::FrlStartTimeout)
        }
    );
    clock.elapsed()
}

#[test]
fn the_documented_worst_cases_are_what_the_longest_attempts_take() {
    let six = [
        HdmiForumFrl::Rate12Gbps4Lanes,
        HdmiForumFrl::Rate10Gbps4Lanes,
        HdmiForumFrl::Rate8Gbps4Lanes,
        HdmiForumFrl::Rate6Gbps4Lanes,
        HdmiForumFrl::Rate6Gbps3Lanes,
        HdmiForumFrl::Rate3Gbps3Lanes,
    ];
    // `TrainingConfig`'s "Worst case" and the table in doc/architecture.md, in
    // milliseconds: one rate, six rates.
    for (no_timeout, on_ffe_change, one_rate, six_rates) in [
        (false, OnFfeChange::Continue, 1_900, 2_900),
        (true, OnFfeChange::Continue, 9_000, 14_000),
        (false, OnFfeChange::Restart, 4_300, 16_100),
        (true, OnFfeChange::Restart, 21_000, 80_000),
    ] {
        let ms = Duration::from_millis;
        let case = (no_timeout, on_ffe_change);
        assert_eq!(
            worst_case(&six[..1], no_timeout, on_ffe_change),
            ms(one_rate),
            "{case:?}"
        );
        assert_eq!(
            worst_case(&six, no_timeout, on_ffe_change),
            ms(six_rates),
            "{case:?}"
        );
    }
}

// --- The bounds, and the edges of a wait and of a pass

#[test]
fn the_bounds_are_the_sum_of_what_each_part_of_an_attempt_records() {
    // LTS:L's start, five steps and result.
    assert_eq!(MAX_EXIT_EVENTS, 7);
    // 11 for the attempt, 58 a rate, 22 an LTS:3 pass (one for each rate and retrain), 23
    // an LTS:P pass (the first and each retrain).
    assert_eq!(max_events(0, 0), 11 + 23);
    assert_eq!(max_events(1, 0), 11 + 58 + 22 + 23);
    assert_eq!(max_events(2, 0), 11 + 2 * 58 + 2 * 22 + 23);
    assert_eq!(max_events(0, 2), 11 + 2 * 22 + 3 * 23);
    // The figures in doc/architecture.md.
    let retrains = TrainingConfig::default().max_retrains;
    assert_eq!(max_events(1, retrains), 249);
    assert_eq!(max_events(6, retrains), 649);
}

#[test]
fn a_rate_list_prints_as_its_rates() {
    let rates = [HdmiForumFrl::Rate12Gbps4Lanes, RATE];
    assert_eq!(
        std::format!("{:?}", crate::RateList::new(&rates)),
        std::format!("{rates:?}")
    );
}

#[test]
fn a_wait_longer_than_the_stuck_clock_guard_ends_at_its_limit() {
    let polls = crate::lts::MAX_READS_WITHOUT_PROGRESS + 10;
    let config = TrainingConfig {
        flt_ready_timeout: Some(reads(polls)),
        ..TrainingConfig::default()
    };
    let (_, events, ..) = train_on(SimSink::new(), SimClock::new(), &config);
    assert_eq!(flt_ready_polls(&events), Some((polls, false)));
}

#[test]
fn a_cap_that_comes_into_force_on_the_last_read_gets_another() {
    // LTS:3: its only read finds FLT_no_timeout set.
    let config = TrainingConfig {
        ltp_timeout: Duration::ZERO,
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .source_test_after(0, NO_TIMEOUT)
        .round(1, all(LtpReq::None))
        .frl_start_after(0);
    let (outcome, ..) = run(sink, &[RATE], &config);
    let success = TrainingOutcome::Success {
        achieved_rate: RATE,
    };
    assert_eq!(outcome, success);
    // LTS:P: the same, after LTS:3 passed on the first read.
    let config = TrainingConfig {
        frl_start: FrlStartWait::Fail(Duration::ZERO),
        ..TrainingConfig::default()
    };
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, all(LtpReq::None))
        .source_test_after(1, NO_TIMEOUT)
        .frl_start_after(1);
    let (outcome, ..) = run(sink, &[RATE], &config);
    assert_eq!(outcome, success);
}

#[test]
fn a_pass_ended_by_an_error_still_says_what_it_left_out() {
    let mut sink = SimSink::new().flt_ready_after(0);
    for i in 0..MAX_SINK_EVENTS_PER_PASS + 3 {
        let req = if i % 2 == 0 {
            LtpReq::Lfsr0
        } else {
            LtpReq::Lfsr1
        };
        sink = sink.round(0, all(req));
    }
    // The read after the last of those.
    let failing = MAX_SINK_EVENTS_PER_PASS as u32 + 4;
    let sink = sink
        .round(0, all(LtpReq::Lfsr2))
        .fail_call(SinkOp::ReadLtpRequests, failing);
    let events = events_of(sink, SimPhy::new(), &[RATE], &TrainingConfig::default());
    assert!(kinds(&events).contains(&TrainingEventKind::EventsLeftOut { count: 3 }));
}

#[test]
fn each_pass_records_its_first_requests_again() {
    let mut requests = all(LtpReq::Lfsr0);
    requests.lane1 = LtpReq::Reserved(0x9);
    // Passes, then a retrain that asks for the same, and changes the test configuration.
    let sink = SimSink::new()
        .flt_ready_after(0)
        .round(0, requests)
        .round(0, all(LtpReq::None))
        .round(0, requests)
        .round(0, all(LtpReq::None))
        .frl_start_after(0);
    let events = events_of(sink, SimPhy::new(), &[RATE], &TrainingConfig::default());
    assert_eq!(requested(&events), 2);
    let undefined = kinds(&events)
        .iter()
        .filter(|kind| matches!(kind, TrainingEventKind::UndefinedLtpRequest { .. }))
        .count();
    assert_eq!(undefined, 2);
}

#[test]
fn a_failed_lts_l_step_is_named() {
    let mut events = Vec::new();
    let sink = SimSink::new().fail(SinkOp::WriteFrlConfig);
    let _ = trainer(sink, SimPhy::new()).exit_to_tmds_with_events(&mut |event| events.push(event));
    assert!(kinds(&events).contains(&TrainingEventKind::ScdcStepFailed {
        step: TrainingStep::WriteFrlConfig,
        kind: DdcErrorKind::Other,
        ends: false
    }));
}

#[test]
fn each_pass_counts_its_limits_from_zero() {
    // Two LTS:3 passes, a retrain between them, each with one request event and one source
    // test change past the limits.
    let mut sink = SimSink::new().flt_ready_after(0);
    let mut configs = [PRE_SHOOT_ONLY, DE_EMPHASIS_ONLY].into_iter().cycle();
    for _ in 0..2 {
        for i in 0..MAX_SINK_EVENTS_PER_PASS + 1 {
            let requests = all(if i % 2 == 0 {
                LtpReq::Lfsr0
            } else {
                LtpReq::Lfsr1
            });
            // Not with the round that asks for the retrain, which LTS:P reads.
            sink = match configs.next() {
                Some(config) if i > 0 && i <= MAX_SOURCE_TEST_EVENTS_PER_PASS + 1 => {
                    sink.round_with_source_test(0, requests, config)
                }
                _ => sink.round(0, requests),
            };
        }
        sink = sink.round(0, all(LtpReq::None));
    }
    let sink = sink.frl_start_after(0);
    let events = events_of(sink, SimPhy::new(), &[RATE], &TrainingConfig::default());

    assert_eq!(requested(&events), 2 * MAX_SINK_EVENTS_PER_PASS);
    assert_eq!(
        no_timeout_reads(&events).len(),
        2 * MAX_SOURCE_TEST_EVENTS_PER_PASS
    );
    let left_out: Vec<u32> = kinds(&events)
        .iter()
        .filter_map(|kind| match *kind {
            TrainingEventKind::EventsLeftOut { count } => Some(count),
            _ => None,
        })
        .collect();
    // The first pass also has LTS:2's source test read.
    assert_eq!(left_out, [3, 2]);
}

// --- Every path, through one instantiation

/// One call with one set of types, whatever the path: the flag is set during the
/// `cancel_at`th polled read (0: before the call).
///
/// Coverage of generic code counts a function's best single instantiation, so the paths are
/// also taken together through this one.
fn one_call(
    sink: SimSink,
    phy: SimPhy,
    cancel_at: u32,
    rates: &[HdmiForumFrl],
    config: &TrainingConfig,
) -> (
    Result<Outcome, TrainingError<(), ()>>,
    Vec<TrainingEventKind>,
) {
    let flag = AtomicBool::new(cancel_at == 0);
    let client = CancelAt {
        sink,
        flag: &flag,
        read: cancel_at,
        reads: 0,
    };
    let mut trainer = trainer(client, phy).with_cancel(&flag);
    let mut events = Vec::new();
    let result = trainer
        .train_with_events(rates, config, &mut |event| events.push(event.kind))
        .map(|trained| trained.outcome);
    (result, events)
}

#[test]
fn every_path_ends_as_it_should() {
    const NEVER: u32 = u32::MAX;
    let default = TrainingConfig::default();
    let restart = TrainingConfig {
        on_ffe_change: OnFfeChange::Restart,
        ..default
    };
    let proceed = TrainingConfig {
        frl_start: FrlStartWait::Proceed(reads(3)),
        ..default
    };
    let no_retrains = TrainingConfig {
        max_retrains: 0,
        ..default
    };
    let ready = || SimSink::new().flt_ready_after(0);
    let passing = || ready().round(0, all(LtpReq::None));
    let success = |rate| {
        Ok(TrainingOutcome::Success {
            achieved_rate: rate,
        })
    };
    let stopped = |at| Ok(cancelled(at, TmdsExit::Exited));
    let lower = HdmiForumFrl::Rate3Gbps3Lanes;

    let cases: Vec<(&str, SimSink, u32, &TrainingConfig, _)> = std::vec![
        (
            "success",
            passing().frl_start_after(0),
            NEVER,
            &default,
            success(RATE),
        ),
        (
            "a raise, a retrain and new restrictions",
            ready()
                .round(0, all(LtpReq::FfeChange))
                .round_with_source_test(0, all(LtpReq::Lfsr0), PRE_SHOOT_ONLY)
                .round(0, all(LtpReq::None))
                .round(0, all(LtpReq::Reserved(0x9)))
                .round(0, all(LtpReq::None))
                .frl_start_after(0),
            NEVER,
            &restart,
            success(RATE),
        ),
        (
            "a lower rate",
            ready()
                .round(0, all(LtpReq::RateChange))
                .round(0, all(LtpReq::None))
                .frl_start_after(0),
            NEVER,
            &default,
            success(lower),
        ),
        (
            "rates exhausted",
            ready()
                .round(0, all(LtpReq::RateChange))
                .round(0, all(LtpReq::RateChange)),
            NEVER,
            &default,
            Ok(fallback(FallbackReason::RatesExhausted)),
        ),
        (
            "no FLT_ready",
            SimSink::new(),
            NEVER,
            &default,
            Ok(fallback(FallbackReason::FltReadyTimeout)),
        ),
        (
            "no pass",
            ready(),
            NEVER,
            &default,
            Ok(fallback(FallbackReason::TrainingTimeout)),
        ),
        (
            "no FRL_start",
            passing(),
            NEVER,
            &default,
            Ok(fallback(FallbackReason::FrlStartTimeout)),
        ),
        (
            "proceeding without it",
            passing(),
            NEVER,
            &proceed,
            success(RATE),
        ),
        (
            "no retrain left",
            passing().round(0, all(LtpReq::None)),
            NEVER,
            &no_retrains,
            Ok(fallback(FallbackReason::RetrainsExhausted)),
        ),
        (
            "FRL_start with a retrain",
            passing()
                .round(0, all(LtpReq::None))
                .frl_start_with_round(1),
            NEVER,
            &no_retrains,
            Ok(fallback(FallbackReason::RetrainsExhausted)),
        ),
        (
            "held under test",
            ready().source_test(NO_TIMEOUT),
            NEVER,
            &default,
            Ok(TrainingOutcome::NoTimeoutHold { rate: RATE }),
        ),
        ("cancelled at entry", SimSink::new(), 0, &default, {
            Ok(cancelled(CancelPoint::Entry, TmdsExit::Skipped))
        }),
        (
            "cancelled in LTS:2",
            SimSink::new(),
            2,
            &default,
            stopped(CancelPoint::FltReady),
        ),
        (
            "cancelled before the rate",
            ready(),
            2,
            &default,
            stopped(CancelPoint::BeforeRate(RATE)),
        ),
        (
            "cancelled in LTS:3",
            ready(),
            4,
            &default,
            stopped(CancelPoint::Training(RATE)),
        ),
        (
            "cancelled in LTS:P",
            passing(),
            3,
            &default,
            stopped(CancelPoint::FrlStart(RATE)),
        ),
        (
            "a failure with the flag set",
            SimSink::new().fail_call(SinkOp::ReadFltReady, 1),
            2,
            &default,
            stopped(CancelPoint::FailedOperation),
        ),
        (
            "a failed read",
            ready().fail_call(SinkOp::ReadUpdateFlags, 2),
            NEVER,
            &default,
            Err(TrainingError::Scdc {
                error: (),
                exit: TmdsExit::Exited,
            }),
        ),
        (
            "a failed read under test",
            ready()
                .source_test(NO_TIMEOUT)
                .fail_call(SinkOp::ReadUpdateFlags, 2),
            NEVER,
            &default,
            Err(TrainingError::Scdc {
                error: (),
                exit: TmdsExit::HeldUnderTest,
            }),
        ),
        (
            "a failed rewrite of Config_1",
            ready()
                .round(0, all(LtpReq::FfeChange))
                .fail_call(SinkOp::WriteFrlConfig, 2),
            NEVER,
            &restart,
            Err(TrainingError::Scdc {
                error: (),
                exit: TmdsExit::Exited,
            }),
        ),
    ];
    for (name, sink, cancel_at, config, expected) in cases {
        let (result, events) = one_call(sink, SimPhy::new(), cancel_at, &[RATE, lower], config);
        assert_eq!(result, expected, "{name}: {events:?}");
    }

    // LTS:L fails after a fallback, and after a cancel.
    let exit = || exit_error(true, false);
    let no_config = || SimSink::new().fail(SinkOp::WriteFrlConfig);
    let once = TrainingConfig {
        flt_ready_timeout: Some(Duration::ZERO),
        ..default
    };
    let (result, _) = one_call(no_config(), SimPhy::new(), NEVER, &[RATE], &once);
    assert_eq!(
        result,
        Err(TrainingError::ExitFailed {
            reason: FallbackReason::FltReadyTimeout,
            error: exit(),
        })
    );
    let (result, _) = one_call(no_config(), SimPhy::new(), 2, &[RATE], &once);
    let at = CancelPoint::FailedOperation;
    assert_eq!(result, Ok(cancelled(at, TmdsExit::Failed(exit()))));

    // A PHY failure, left as it is; and lists the procedure cannot run.
    let stay = TrainingConfig {
        exit_to_tmds_on_error: false,
        ..default
    };
    let phy = SimPhy::new().fail(PhyOp::SendLtp);
    let (result, _) = one_call(ready(), phy, NEVER, &[RATE], &stay);
    assert_eq!(
        result,
        Err(TrainingError::Phy {
            error: (),
            exit: TmdsExit::Skipped,
        })
    );
    let (result, _) = one_call(ready(), SimPhy::new(), NEVER, &[], &default);
    assert_eq!(result, Err(TrainingError::NoRates));
    let (result, _) = one_call(ready(), SimPhy::new(), NEVER, &[lower, RATE], &default);
    assert!(matches!(result, Err(TrainingError::InvalidRates { .. })));

    // A cancel that leaves the link, and one whose LTS:L fails.
    let leave = TrainingConfig {
        exit_to_tmds_on_cancel: false,
        ..default
    };
    let at = CancelPoint::FltReady;
    let (result, _) = one_call(ready(), SimPhy::new(), 2, &[RATE], &default);
    assert!(result.is_ok());
    let (result, _) = one_call(SimSink::new(), SimPhy::new(), 2, &[RATE], &leave);
    assert_eq!(result, Ok(cancelled(at, TmdsExit::Skipped)));
    let (result, _) = one_call(no_config(), SimPhy::new(), 2, &[RATE], &default);
    assert_eq!(result, Ok(cancelled(at, TmdsExit::Failed(exit()))));

    // Errors in LTS:P and in the rate step, and one whose LTS:L fails too.
    let scdc = |exit| Err(TrainingError::Scdc { error: (), exit });
    for op in [SinkOp::ReadUpdateFlags, SinkOp::ReadSourceTestConfig] {
        let sink = ready().fail_call(op, 1);
        let (result, _) = one_call(sink, SimPhy::new(), NEVER, &[RATE], &default);
        assert_eq!(result, scdc(TmdsExit::Exited), "{op:?}");
    }

    // LTS:P's clear of `FLT_update`: the second, after LTS:2's of `Source_Test_Update`.
    let sink = passing().fail_call(SinkOp::ClearUpdateFlags, 2);
    let (result, events) = one_call(sink, SimPhy::new(), NEVER, &[RATE], &default);
    assert_eq!(result, scdc(TmdsExit::Exited));
    assert!(
        events
            .iter()
            .any(|kind| matches!(kind, TrainingEventKind::TrainingPassed { .. })),
        "{events:?}"
    );
    let sink = ready().round(0, all(LtpReq::RateChange));
    let phy = SimPhy::new().fail_call(PhyOp::SendLtp, 2);
    let (result, _) = one_call(sink, phy, NEVER, &[RATE, lower], &default);
    assert_eq!(
        result,
        Err(TrainingError::Phy {
            error: (),
            exit: TmdsExit::Exited,
        })
    );
    let sink = ready().fail_call(SinkOp::ReadUpdateFlags, 2);
    let phy = SimPhy::new().fail_call(PhyOp::SetFrlRate, 2);
    let (result, _) = one_call(sink, phy, NEVER, &[RATE], &default);
    assert_eq!(result, scdc(TmdsExit::Failed(exit_error(false, true))));
}

#[test]
fn the_trainer_lends_its_clock() {
    let clock = SimClock::new();
    clock.advance(Duration::from_millis(3));
    let trainer = FrlTrainer::new(SimSink::new(), SimPhy::new(), clock.clone(), clock);
    assert_eq!(trainer.clock().now(), Timestamp::from_micros(3_000));
}

#[test]
fn a_failure_of_any_call_ends_in_lts_l() {
    let config = TrainingConfig {
        on_ffe_change: OnFfeChange::Restart,
        ..TrainingConfig::default()
    };
    let ready = || SimSink::new().flt_ready_after(0);
    // A raise, new restrictions and a retrain that comes with FRL_start.
    let retraining = || {
        ready()
            .round(0, all(LtpReq::FfeChange))
            .round_with_source_test(0, all(LtpReq::Lfsr0), PRE_SHOOT_ONLY)
            .round(0, all(LtpReq::None))
            .round(0, all(LtpReq::Lfsr0))
            .round(0, all(LtpReq::None))
            .frl_start_with_round(3)
            .frl_start_after(0)
    };
    // New restrictions while LTS:P waits.
    let restricted = || {
        ready()
            .round(0, all(LtpReq::None))
            .source_test_after(1, PRE_SHOOT_ONLY)
            .frl_start_after(2)
    };
    let sink_ops = [
        SinkOp::ReadFltReady,
        SinkOp::ReadUpdateFlags,
        SinkOp::ClearUpdateFlags,
        SinkOp::ReadLtpRequests,
        SinkOp::ReadSourceTestConfig,
        SinkOp::WriteConfig0Defaults,
        SinkOp::WriteFrlConfig,
    ];
    let phy_ops = [
        PhyOp::SetFrlRate,
        PhyOp::SendLtp,
        PhyOp::SetFrlOutput,
        PhyOp::AdjustEqualization,
    ];
    let sinks: [&dyn Fn() -> SimSink; 2] = [&retraining, &restricted];
    for sink in sinks {
        let mut cases = Vec::new();
        for nth in 1..=12 {
            cases.extend(sink_ops.map(|op| (sink().fail_call(op, nth), SimPhy::new())));
            cases.extend(phy_ops.map(|op| (sink(), SimPhy::new().fail_call(op, nth))));
        }
        for (sink, phy) in cases {
            let (result, events) = one_call(sink, phy, u32::MAX, &[RATE], &config);
            // Success: the attempt made fewer such calls.
            assert!(
                matches!(
                    result,
                    Ok(TrainingOutcome::Success { .. })
                        | Err(TrainingError::Scdc {
                            exit: TmdsExit::Exited,
                            ..
                        })
                        | Err(TrainingError::Phy {
                            exit: TmdsExit::Exited,
                            ..
                        })
                ),
                "{result:?}: {events:?}"
            );
        }
    }
}
