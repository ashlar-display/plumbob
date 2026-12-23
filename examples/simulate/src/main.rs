//! Simulated FRL training example for `plumbob`.
//!
//! Demonstrates the full `FrlTrainer` usage pattern against in-memory
//! implementations of `ScdcClient` and `FrlPhy`. No hardware required.
//!
//! Run with `cargo run` from this directory.

use core::convert::Infallible;
use core::time::Duration;
use display_types::cea861::hdmi_forum::HdmiForumFrl;
use hdmi_hal::phy::{EqParams, FrlOutput, FrlPhy, LaneEqParams, LanePatterns};
use plumbob::{
    ClearableUpdateFlags, Clock, Delay, FrlConfig, FrlTrainer, LtpReq, LtpRequests, ScdcClient,
    SourceTestConfig, Timestamp, TrainingConfig, UpdateFlags,
};
use std::time::Instant;

// --- SimSink ---------------------------------------------------------------------
//
// A sink that asks for a lower rate and then trains at it:
//
//   LTS:2  — FLT_ready asserts on the third poll.
//   LTS:3  — at the first rate the sink requests a lower rate (0xF on every lane);
//            at the next rate it requests one LFSR pattern per lane, then a TxFFE
//            raise on lane 1, then passes every lane.
//   LTS:P  — FRL_start asserts on the third poll.
//
// Each set of requests is posted with FLT_update as soon as the previous one is
// cleared, once Config_1 holds an FRL rate.

const REQUESTS: [LtpRequests; 4] = [
    LtpRequests::new(
        LtpReq::RateChange,
        LtpReq::RateChange,
        LtpReq::RateChange,
        LtpReq::RateChange,
    ),
    LtpRequests::new(LtpReq::Lfsr0, LtpReq::Lfsr1, LtpReq::Lfsr2, LtpReq::Lfsr3),
    LtpRequests::new(LtpReq::None, LtpReq::FfeChange, LtpReq::None, LtpReq::None),
    LtpRequests::new(LtpReq::None, LtpReq::None, LtpReq::None, LtpReq::None),
];

#[derive(Default)]
struct SimSink {
    flt_ready_polls: u32,
    configured: bool,
    next_request: usize,
    flt_update: bool,
    frl_start_polls: u32,
    frl_start: bool,
}

impl ScdcClient for SimSink {
    type Error = Infallible;

    fn read_flt_ready(&mut self) -> Result<bool, Infallible> {
        self.flt_ready_polls += 1;
        Ok(self.flt_ready_polls >= 3)
    }

    fn read_update_flags(&mut self) -> Result<UpdateFlags, Infallible> {
        if self.configured && !self.flt_update {
            if self.next_request < REQUESTS.len() {
                self.flt_update = true;
            } else if !self.frl_start {
                self.frl_start_polls += 1;
                self.frl_start = self.frl_start_polls >= 3;
            }
        }
        let mut flags = UpdateFlags::default();
        flags.frl_start = self.frl_start;
        flags.flt_update = self.flt_update;
        Ok(flags)
    }

    fn clear_update_flags(&mut self, flags: ClearableUpdateFlags) -> Result<(), Infallible> {
        if flags.flt_update && self.flt_update {
            self.flt_update = false;
            self.next_request += 1;
        }
        if flags.frl_start {
            println!("SCDC: clear FRL_start");
            self.frl_start = false;
        }
        Ok(())
    }

    fn read_ltp_requests(&mut self) -> Result<LtpRequests, Infallible> {
        let requests = REQUESTS[self.next_request];
        println!("SCDC: requests {requests:?}");
        Ok(requests)
    }

    fn read_source_test_config(&mut self) -> Result<SourceTestConfig, Infallible> {
        Ok(SourceTestConfig::default())
    }

    fn write_config_0_defaults(&mut self) -> Result<(), Infallible> {
        println!("SCDC: write Config_0 defaults");
        Ok(())
    }

    fn write_frl_config(&mut self, config: FrlConfig) -> Result<(), Infallible> {
        println!(
            "SCDC: write Config_1 (rate={:?}, ffe_levels={})",
            config.frl_rate,
            config.ffe_levels.value()
        );
        self.configured = config.frl_rate != HdmiForumFrl::NotSupported;
        Ok(())
    }
}

// --- SimPhy ----------------------------------------------------------------------

struct SimPhy;

impl FrlPhy for SimPhy {
    type Error = Infallible;

    fn set_frl_rate(&mut self, rate: HdmiForumFrl) -> Result<(), Infallible> {
        println!("PHY:  set_frl_rate({rate:?})");
        Ok(())
    }

    fn send_ltp(&mut self, patterns: LanePatterns) -> Result<(), Infallible> {
        println!("PHY:  send_ltp({patterns:?})");
        Ok(())
    }

    fn set_frl_output(&mut self, output: FrlOutput) -> Result<(), Infallible> {
        println!("PHY:  set_frl_output({output:?})");
        Ok(())
    }

    fn adjust_equalization(&mut self, params: EqParams) -> Result<(), Infallible> {
        let level = |lane: LaneEqParams| lane.tx_ffe_level.value();
        println!(
            "PHY:  adjust_equalization(TxFFE {} {} {} {:?})",
            level(params.lane0),
            level(params.lane1),
            level(params.lane2),
            params.lane3.map(level)
        );
        Ok(())
    }
}

// --- Time ------------------------------------------------------------------------

/// The host's monotonic clock, counted from the program's start.
struct StdClock(Instant);

impl Clock for StdClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_micros(self.0.elapsed().as_micros() as u64)
    }
}

/// A delay that sleeps the thread.
struct Sleep;

impl Delay for Sleep {
    fn delay(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

// --- main ------------------------------------------------------------------------

fn main() {
    let rates = [
        HdmiForumFrl::Rate12Gbps4Lanes,
        HdmiForumFrl::Rate10Gbps4Lanes,
    ];
    let config = TrainingConfig::default();

    println!("FRL training simulation — rates {rates:?}");
    println!();

    let clock = StdClock(Instant::now());
    let mut trainer = FrlTrainer::new(SimSink::default(), SimPhy, clock, Sleep);
    let (result, trace) = trainer.train_traced(&rates, &config);
    let trained = result.expect("SimSink and SimPhy are infallible");

    println!();
    println!("Outcome: {:?}", trained.outcome);
    for warning in trained.iter_warnings() {
        println!("Warning: {warning:?}");
    }
    println!();
    println!("Trace ({} events):", trace.events.len());
    for event in &trace.events {
        println!("  {event:?}");
    }
}
