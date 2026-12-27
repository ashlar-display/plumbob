//! The link training state machine, independent of how its I/O is performed.
//!
//! [`run`] is the whole procedure — LTS:2 → LTS:3 → LTS:P, with LTS:4 and LTS:L — written
//! once as a function returning a future, over [`TrainingIo`]. It performs no I/O itself: every SCDC and PHY
//! operation goes through the `TrainingIo` it is given.
//!
//! [`FrlTrainer`](crate::FrlTrainer) drives it synchronously over an
//! [`ScdcClient`](crate::ScdcClient) and an `FrlPhy`, without an async runtime: its I/O
//! completes immediately, so `run` never waits. `plumbob-async` drives the same `run` over
//! async I/O. Most users want `FrlTrainer`; this module is for writing such a driver.

use core::time::Duration;

use display_types::cea861::hdmi_forum::HdmiForumFrl;
use hdmi_hal::ddc::DdcError;
use hdmi_hal::phy::{
    EqParams, FrlOutput, LaneEqParams, LanePatterns, LtpPattern, TxFfeLevel, TxFfeRestrictions,
};
use hdmi_hal::time::Timestamp;

use crate::trace::{
    ExitStatus, MAX_SINK_EVENTS_PER_PASS, MAX_SOURCE_TEST_EVENTS_PER_PASS, RateList, RefusalReason,
    TrainingEnd, TrainingEvent, TrainingEventKind, TrainingStep,
};
use crate::training::{
    CancelPoint, ExitError, FallbackReason, FrlStartWait, OnFfeChange, TmdsExit, TrainingConfig,
    TrainingError, TrainingOutcome,
};
use crate::types::{
    ClearableUpdateFlags, FfeLevels, FrlConfig, LtpReq, LtpRequests, SourceTestConfig, UpdateFlags,
};
use crate::warning::Trained;

/// The most reads in a row a limited wait makes without the clock advancing before it
/// gives up, so a stopped clock cannot hang training.
pub const MAX_READS_WITHOUT_PROGRESS: u32 = 1000;

/// The SCDC and PHY operations the link training state machine performs, with the clock and
/// delay its waits run on and the caller's cancel flag.
///
/// The SCDC methods correspond to [`ScdcClient`](crate::ScdcClient)'s, the PHY methods
/// to `FrlPhy`'s, and [`now`](Self::now) and [`delay`](Self::delay) to hdmi-hal's `Clock`
/// and `Delay`, and [`cancelled`](Self::cancelled) to its `Cancel`; see those traits for what each one does and what implementations must
/// guarantee.
// `async fn` in a public trait does not promise `Send` futures, as in `hdmi-hal-async`'s
// plain traits. `run`'s future is `Send` whenever the implementation's futures and errors
// are (tested in `training::tests`); code generic over the I/O gets `Send` futures from the
// leaf traits' `Send` twins (`SendFrlPhy`, plumbob-async's `SendScdcClient`), so this
// trait needs none.
#[allow(async_fn_in_trait)]
pub trait TrainingIo {
    /// Error type of the SCDC operations, classified by [`DdcError::kind`].
    type ScdcError: DdcError;
    /// Error type of the PHY operations.
    type PhyError;

    /// Read `FLT_ready`.
    async fn read_flt_ready(&mut self) -> Result<bool, Self::ScdcError>;
    /// Read the `Update_0` training flags.
    async fn read_update_flags(&mut self) -> Result<UpdateFlags, Self::ScdcError>;
    /// Clear the given `Update_0` flags.
    async fn clear_update_flags(
        &mut self,
        flags: ClearableUpdateFlags,
    ) -> Result<(), Self::ScdcError>;
    /// Read the per-lane link training requests.
    async fn read_ltp_requests(&mut self) -> Result<LtpRequests, Self::ScdcError>;
    /// Read `Source_Test_Configuration`.
    async fn read_source_test_config(&mut self) -> Result<SourceTestConfig, Self::ScdcError>;
    /// Write `Config_0` with read requests disabled and `FLT_no_retrain` clear.
    async fn write_config_0_defaults(&mut self) -> Result<(), Self::ScdcError>;
    /// Write `Config_1`.
    async fn write_frl_config(&mut self, config: FrlConfig) -> Result<(), Self::ScdcError>;
    /// Select the FRL rate (or TMDS) on the PHY.
    async fn set_frl_rate(&mut self, rate: HdmiForumFrl) -> Result<(), Self::PhyError>;
    /// Drive the given link training patterns, one per lane.
    async fn send_ltp(&mut self, patterns: LanePatterns) -> Result<(), Self::PhyError>;
    /// Select what the transmitter sends on the FRL lanes.
    async fn set_frl_output(&mut self, output: FrlOutput) -> Result<(), Self::PhyError>;
    /// Apply per-lane equalization (TxFFE levels).
    async fn adjust_equalization(&mut self, params: EqParams) -> Result<(), Self::PhyError>;
    /// The current time, from the platform's clock (`Clock::now`).
    fn now(&self) -> Timestamp;
    /// Waits at least `duration` (`Delay::delay`).
    async fn delay(&mut self, duration: Duration);
    /// Whether the caller has asked training to stop (`Cancel::is_cancelled`).
    fn cancelled(&self) -> bool;
}

/// Runs one training attempt over `rates`, in order, through `io`.
///
/// This is the procedure behind [`FrlTrainer::train`](crate::FrlTrainer::train): the same
/// outcomes, errors and events, with `record` called for each [`TrainingEvent`] as it
/// occurs, at most [`max_events`](crate::max_events) in all. A list the procedure cannot run returns an error without any I/O: an empty one
/// [`TrainingError::NoRates`], one with `NotSupported` or a rate not strictly lower than
/// the one before it [`TrainingError::InvalidRates`].
///
/// The outcome comes with the [`TrainingWarning`](crate::TrainingWarning)s the attempt
/// produced, built from the same events `record` receives.
///
/// A set cancel flag ends the attempt with [`TrainingOutcome::Cancelled`]: at entry with no
/// I/O, and otherwise before the next read of a wait or before the next rate is configured,
/// followed by LTS:L unless [`TrainingConfig::exit_to_tmds_on_cancel`] is off. A read
/// already made is acted on, so an attempt that has seen `FRL_start` succeeds.
///
/// A failure with the flag set, of an operation or of a fallback's LTS:L, is a cancel too
/// ([`CancelPoint::FailedOperation`]), and LTS:L follows the cancel settings.
///
/// On an SCDC or PHY error, `run` performs LTS:L before returning, unless
/// [`TrainingConfig::exit_to_tmds_on_error`] is off; the returned [`TrainingError`] says
/// whether FRL is off at both ends.
// A plain `fn` returning the machine's future, rather than an `async fn` awaiting it:
// one async layer fewer in the future the caller holds.
pub fn run<Io: TrainingIo, F: FnMut(TrainingEvent)>(
    io: &mut Io,
    rates: &[HdmiForumFrl],
    config: &TrainingConfig,
    record: &mut F,
) -> impl Future<Output = Result<Done<Io>, Error<Io>>> {
    Machine { io }.run(rates, config, record)
}

type Error<Io> = TrainingError<<Io as TrainingIo>::ScdcError, <Io as TrainingIo>::PhyError>;
type Done<Io> = Trained<<Io as TrainingIo>::ScdcError, <Io as TrainingIo>::PhyError>;

/// An SCDC or PHY error and the step that made it, before LTS:L has run.
enum Fault<ScdcErr, PhyErr> {
    Scdc(TrainingStep, ScdcErr),
    Phy(TrainingStep, PhyErr),
}

type Failure<Io> = Fault<<Io as TrainingIo>::ScdcError, <Io as TrainingIo>::PhyError>;

/// Performs LTS:L through `io`: stops the training patterns, turns the PHY's FRL off
/// (entering no other mode), turns FRL off in `Config_1`, which returns the sink to TMDS,
/// and clears `FLT_update` if it is set.
///
/// This is [`FrlTrainer::exit_to_tmds`](crate::FrlTrainer::exit_to_tmds), with `record`
/// called with `ExitStarted`, each failed step, and `ExitedToTmds` or `ExitToTmdsFailed`:
/// at most [`MAX_EXIT_EVENTS`](crate::MAX_EXIT_EVENTS). Every step is attempted even when
/// one fails; on failure, the error has each end's first error.
pub async fn exit_to_tmds<Io: TrainingIo, F: FnMut(TrainingEvent)>(
    io: &mut Io,
    record: &mut F,
) -> Result<(), ExitError<Io::ScdcError, Io::PhyError>> {
    let mut machine = Machine { io };
    machine.emit(record, TrainingEventKind::ExitStarted);
    machine.exit_to_tmds(record).await
}

// The flags plumbob clears, one at a time: those it acts on, and no others.
pub(crate) const FLT_UPDATE: ClearableUpdateFlags =
    ClearableUpdateFlags::new(false, false, false, false, true, false);

pub(crate) const FRL_START: ClearableUpdateFlags =
    ClearableUpdateFlags::new(false, false, false, true, false, false);

pub(crate) const SOURCE_TEST_UPDATE: ClearableUpdateFlags =
    ClearableUpdateFlags::new(false, false, true, false, false, false);

/// The first rate in `rates` the procedure cannot train at: `NotSupported` (not an FRL
/// rate), or one that is not strictly lower than the rate before it (LTS:4 steps down).
/// The discriminants of `HdmiForumFrl` are in bandwidth order.
fn invalid_rate(rates: &[HdmiForumFrl]) -> Option<(usize, &HdmiForumFrl)> {
    rates.iter().enumerate().find(|&(index, &rate)| {
        rate == HdmiForumFrl::NotSupported
            || index
                .checked_sub(1)
                .is_some_and(|previous| rate as u8 >= rates[previous] as u8)
    })
}

/// The equalization settings for one lane at the given TxFFE level.
fn lane_eq(level: u8) -> LaneEqParams {
    let mut params = LaneEqParams::default();
    // Levels are kept at or below `FfeLevels::MAX` (7), so the fallback is never used.
    params.tx_ffe_level = TxFfeLevel::new(level).unwrap_or(TxFfeLevel::MAX);
    params
}

/// Each lane's current pattern and TxFFE level, held by plumbob. The PHY applies exactly
/// what it is given, and the lanes always hold what it was last told: LTS:P's stop clears
/// the patterns, LTS:4 resets everything.
#[derive(Debug)]
pub(crate) struct Lanes {
    count: usize,
    patterns: [Option<LtpPattern>; 4],
    levels: [u8; 4],
}

impl Lanes {
    /// Every lane with no pattern and TxFFE level 0.
    pub(crate) fn new(rate: HdmiForumFrl) -> Self {
        Self {
            // display-types answers for every rate, so there is no fallback to get wrong.
            count: rate.lanes().count(),
            patterns: [None; 4],
            levels: [0; 4],
        }
    }

    /// Stops every lane's pattern, keeping its TxFFE level: what LTS:P tells the PHY.
    fn stop_patterns(&mut self) {
        self.patterns = [None; 4];
    }

    /// Updates each lane from the sink's request for it, recording each TxFFE raise.
    /// Returns whether any TxFFE level changed.
    fn apply<F: FnMut(TrainingEventKind)>(
        &mut self,
        requests: LtpRequests,
        no_timeout: bool,
        max_level: u8,
        record: &mut F,
    ) -> bool {
        let requests = [
            requests.lane0,
            requests.lane1,
            requests.lane2,
            requests.lane3,
        ];
        let mut ffe_changed = false;
        for (lane, request) in requests.into_iter().enumerate() {
            let in_use = lane < self.count;
            match request {
                // An undefined value is ignored, as the Xilinx driver does: a lane in use
                // keeps its pattern and level (see `record_undefined`). The Intel series
                // rebuilds the patterns on each request, leaving such a lane without one.
                // Lane 3 at a 3-lane rate is not in use.
                LtpReq::Reserved(_) => {}
                _ if !in_use => {}
                // Without FLT_no_timeout the lane keeps its previous pattern, as the
                // Xilinx driver does for LTP3.
                LtpReq::NyquistClock if !no_timeout => {}
                LtpReq::FfeChange => {
                    // Held at the maximum once reached.
                    if self.levels[lane] < max_level {
                        self.levels[lane] += 1;
                        ffe_changed = true;
                        record(TrainingEventKind::FfeRaised {
                            // At most 4 lanes and level 7: both fit in a u8.
                            lane: lane as u8,
                            level: self.levels[lane],
                        });
                    }
                }
                // 0x0 (and a 0xF on only some lanes) keeps the lane's pattern and level.
                // Listed, not a catch-all: without its arm above, `Reserved` must not land
                // here unnoticed.
                request @ (LtpReq::None
                | LtpReq::AllOnes
                | LtpReq::AllZeros
                | LtpReq::NyquistClock
                | LtpReq::DdeCompliance
                | LtpReq::Lfsr0
                | LtpReq::Lfsr1
                | LtpReq::Lfsr2
                | LtpReq::Lfsr3
                | LtpReq::RateChange) => {
                    if let Some(pattern) = request.pattern() {
                        self.patterns[lane] = Some(pattern);
                    }
                }
            }
        }
        ffe_changed
    }

    /// Records each undefined request (0x9–0xD), on every lane, in use or not, whatever
    /// the round leads to.
    fn record_undefined<F: FnMut(TrainingEventKind)>(&self, requests: LtpRequests, record: &mut F) {
        let requests = [
            requests.lane0,
            requests.lane1,
            requests.lane2,
            requests.lane3,
        ];
        for (lane, request) in requests.into_iter().enumerate() {
            if let LtpReq::Reserved(value) = request {
                record(TrainingEventKind::UndefinedLtpRequest {
                    // At most 4 lanes: fits in a u8.
                    lane: lane as u8,
                    value,
                    in_use: lane < self.count,
                });
            }
        }
    }

    /// Whether every lane in use made the given request.
    fn all(&self, requests: LtpRequests, request: LtpReq) -> bool {
        [
            requests.lane0,
            requests.lane1,
            requests.lane2,
            requests.lane3,
        ][..self.count]
            .iter()
            .all(|r| *r == request)
    }

    fn patterns(&self) -> LanePatterns {
        let lane = |i: usize| {
            if i < self.count {
                self.patterns[i]
            } else {
                None
            }
        };
        LanePatterns {
            lane0: lane(0),
            lane1: lane(1),
            lane2: lane(2),
            lane3: lane(3),
        }
    }

    pub(crate) fn eq_params(&self) -> EqParams {
        let mut params = EqParams::new();
        params.lane0 = lane_eq(self.levels[0]);
        params.lane1 = lane_eq(self.levels[1]);
        params.lane2 = lane_eq(self.levels[2]);
        params.lane3 = (self.count == 4).then(|| lane_eq(self.levels[3]));
        params
    }
}

/// The link training states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// LTS:2.
    Prepare,
    /// The end of LTS:2, and of LTS:4 at the next rate: configure the rate.
    ConfigureRate,
    /// LTS:3.
    Train,
    /// LTS:P.
    Pass,
    /// LTS:4.
    LowerRate,
    /// Training passed and the sink set `FRL_start`.
    Success,
    /// The attempt ends without a link.
    Fallback(FallbackReason),
    /// The `FLT_no_timeout` cap ran out: the link is left as it is.
    Hold,
    /// The caller's cancel flag was seen.
    Cancelled(CancelPoint),
}

/// How the states end, before LTS:L.
enum End {
    Success(HdmiForumFrl),
    Fallback(FallbackReason),
    Hold(HdmiForumFrl),
    Cancelled(CancelPoint),
}

/// The state of one call to `train`.
#[derive(Debug)]
struct Attempt {
    rate: HdmiForumFrl,
    lanes: Lanes,
    /// The sink's `FLT_no_timeout`, as last read.
    no_timeout: bool,
    /// The TxFFE restrictions in `Source_Test_Configuration`, as last read. Sent to the PHY
    /// with every equalization.
    restrictions: TxFfeRestrictions,
    /// Returns from LTS:P to LTS:3 so far.
    retrains: u32,
}

impl Attempt {
    /// The equalization for the PHY: each lane's TxFFE level, within the restrictions.
    fn eq_params(&self) -> EqParams {
        let mut params = self.lanes.eq_params();
        params.tx_ffe_restrictions = self.restrictions;
        params
    }

    /// The time limit of an LTS:2, LTS:3 or LTS:P wait: `normal` (`None`: unlimited), or
    /// the cap while the sink sets `FLT_no_timeout`.
    fn limit(&self, config: &TrainingConfig, normal: Option<Duration>) -> Option<Duration> {
        if self.no_timeout {
            Some(config.no_timeout_cap)
        } else {
            normal
        }
    }

    /// A state's time ran out after `polls` reads. Normally the attempt falls back for
    /// `reason`, recording `timeout`. Under `FLT_no_timeout` the cap ran out instead: the
    /// test equipment is in control, so the attempt holds the link as it is rather than
    /// leaving FRL on its own timer, as the Xilinx and AMD drivers do.
    fn timed_out<F: FnMut(TrainingEventKind)>(
        &self,
        polls: u32,
        clock_stalled: bool,
        timeout: TrainingEventKind,
        reason: FallbackReason,
        record: &mut F,
    ) -> State {
        if self.no_timeout {
            record(TrainingEventKind::NoTimeoutCapReached {
                polls,
                clock_stalled,
            });
            State::Hold
        } else {
            record(timeout);
            State::Fallback(reason)
        }
    }
}

/// One wait of LTS:2, LTS:3 or LTS:P.
struct Wait {
    start: Timestamp,
    /// The latest time seen, and the reads in a row that have not seen a later one.
    latest: Timestamp,
    stalled_reads: u32,
}

/// What a [`Wait`] says about the read about to be made.
#[derive(Clone, Copy)]
struct Sample {
    /// No read follows this one, unless the limit grows.
    last: bool,
    /// It is the last because the clock stood still, not because the limit passed.
    clock_stalled: bool,
}

impl Wait {
    fn new(now: Timestamp) -> Self {
        Self {
            start: now,
            latest: now,
            stalled_reads: 0,
        }
    }

    /// Called before each read. Sampling the time here, not after the read, means one read
    /// is always made at or after the limit, however long the caller was preempted.
    fn sample(&mut self, now: Timestamp, limit: Option<Duration>) -> Sample {
        if now > self.latest {
            self.latest = now;
            self.stalled_reads = 0;
        } else {
            self.stalled_reads = self.stalled_reads.saturating_add(1);
        }
        let expired = limit.is_some_and(|limit| now.saturating_duration_since(self.start) >= limit);
        let clock_stalled =
            !expired && limit.is_some() && self.stalled_reads >= MAX_READS_WITHOUT_PROGRESS;
        Sample {
            last: expired || clock_stalled,
            clock_stalled,
        }
    }

    /// The delay before the next read: the interval, or the time left if that is shorter.
    fn pause(&self, now: Timestamp, limit: Option<Duration>, interval: Duration) -> Duration {
        match limit {
            Some(limit) => {
                interval.min(limit.saturating_sub(now.saturating_duration_since(self.start)))
            }
            None => interval,
        }
    }
}

/// What one attempt's events pass through on their way to the caller's `record`: the
/// warnings and `FLT_no_timeout` are taken from every one, then the kinds a sink drives are
/// thinned, so their number is bounded.
///
/// A plain struct read between the attempt's steps, not state shared with a long-lived
/// closure: a `Cell` shared that way would make the attempt's future not `Send`, so it
/// could not run on a multi-threaded executor.
struct Observer<'a, F, ScdcErr, PhyErr> {
    /// Collects the warnings while the attempt runs; the outcome is set at the end.
    trained: Trained<ScdcErr, PhyErr>,
    /// The sink's `FLT_no_timeout` as last read, as the states hold it: an error under
    /// test does not take the link out of FRL.
    under_test: bool,
    /// The values last recorded, so only changes are.
    source_test: Option<SourceTestConfig>,
    requests: Option<LtpRequests>,
    undefined: [Option<u8>; 4],
    /// The lane request and source test events recorded, and the sink-driven events left
    /// out, in this LTS:3 or LTS:P pass.
    recorded: u8,
    source_tests: u8,
    left_out: u32,
    record: &'a mut F,
}

/// Whether another event fits under `limit`, counting it in `recorded` or `left_out`.
fn admit(recorded: &mut u8, limit: usize, left_out: &mut u32) -> bool {
    if usize::from(*recorded) < limit {
        *recorded += 1;
        true
    } else {
        *left_out = left_out.saturating_add(1);
        false
    }
}

impl<F: FnMut(TrainingEvent), ScdcErr, PhyErr> Observer<'_, F, ScdcErr, PhyErr> {
    fn observe(&mut self, event: TrainingEvent) {
        self.trained.observe(&event.kind);
        match event.kind {
            TrainingEventKind::SourceTestConfigRead { config } => {
                self.under_test = config.flt_no_timeout;
                if self.source_test.replace(config) == Some(config)
                    || !admit(
                        &mut self.source_tests,
                        MAX_SOURCE_TEST_EVENTS_PER_PASS,
                        &mut self.left_out,
                    )
                {
                    return;
                }
            }
            TrainingEventKind::LtpRequested { requests } => {
                if self.requests.replace(requests) == Some(requests) || !self.admit_request() {
                    return;
                }
            }
            TrainingEventKind::UndefinedLtpRequest { lane, value, .. } => {
                let last = self.undefined.get_mut(usize::from(lane));
                if last.and_then(|last| last.replace(value)) == Some(value) || !self.admit_request()
                {
                    return;
                }
            }
            // Each of these ends a pass.
            TrainingEventKind::TrainingPassed { .. }
            | TrainingEventKind::TrainingTimeout { .. }
            | TrainingEventKind::RateLowered { .. }
            | TrainingEventKind::RatesExhausted
            | TrainingEventKind::RetrainRequested
            | TrainingEventKind::RetrainsExhausted { .. }
            | TrainingEventKind::FrlStart { .. }
            | TrainingEventKind::FrlStartTimeout { .. }
            | TrainingEventKind::FrlStartNotSeen { .. }
            | TrainingEventKind::NoTimeoutCapReached { .. } => self.end_pass(event.at),
            _ => {}
        }
        (self.record)(event);
    }

    /// [`admit`] for a lane request event.
    fn admit_request(&mut self) -> bool {
        admit(
            &mut self.recorded,
            MAX_SINK_EVENTS_PER_PASS,
            &mut self.left_out,
        )
    }

    /// Says how many events the pass left out, and starts the next one's count.
    fn end_pass(&mut self, at: Timestamp) {
        if self.left_out > 0 {
            let count = self.left_out;
            (self.record)(TrainingEvent::new(
                at,
                TrainingEventKind::EventsLeftOut { count },
            ));
        }
        self.left_out = 0;
        self.recorded = 0;
        self.source_tests = 0;
        self.requests = None;
        self.undefined = [None; 4];
    }
}

/// What LTS:L did, as `Ended` says it.
fn exit_status<ScdcErr, PhyErr>(exit: &TmdsExit<ScdcErr, PhyErr>) -> ExitStatus {
    match exit {
        TmdsExit::Exited => ExitStatus::Exited,
        TmdsExit::Skipped => ExitStatus::Skipped,
        TmdsExit::HeldUnderTest => ExitStatus::HeldUnderTest,
        TmdsExit::Failed(error) => exit_failed(error),
    }
}

fn exit_failed<ScdcErr, PhyErr>(error: &ExitError<ScdcErr, PhyErr>) -> ExitStatus {
    ExitStatus::Failed {
        scdc: error.scdc.is_some(),
        phy: error.phy.is_some(),
    }
}

/// The event naming the step `fault` came from, and how an attempt it ends is recorded.
fn step_failed<S: DdcError, P>(fault: &Fault<S, P>) -> (TrainingEventKind, TrainingEnd) {
    match fault {
        Fault::Scdc(step, error) => (
            TrainingEventKind::ScdcStepFailed {
                step: *step,
                kind: error.kind(),
                ends: true,
            },
            TrainingEnd::ScdcError,
        ),
        Fault::Phy(step, _) => (
            TrainingEventKind::PhyStepFailed {
                step: *step,
                ends: true,
            },
            TrainingEnd::PhyError,
        ),
    }
}

/// The state machine, borrowing the I/O for one attempt.
struct Machine<'a, Io> {
    io: &'a mut Io,
}

impl<Io: TrainingIo> Machine<'_, Io> {
    /// One attempt: the states, then LTS:L on a fallback or an error. `record` is called
    /// with each [`TrainingEvent`] as it occurs; the warnings are collected from the same
    /// events.
    async fn run<F: FnMut(TrainingEvent)>(
        mut self,
        rates: &[HdmiForumFrl],
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<Done<Io>, Error<Io>> {
        if let Some((index, &rate)) = invalid_rate(rates) {
            self.refuse(RefusalReason::InvalidRates { index, rate }, record);
            return Err(TrainingError::InvalidRates { index, rate });
        }
        let Some((&rate, lower)) = rates.split_first() else {
            self.refuse(RefusalReason::NoRates, record);
            return Err(TrainingError::NoRates);
        };
        self.emit(
            record,
            TrainingEventKind::Started {
                config: *config,
                rates: RateList::new(rates),
            },
        );
        // A flag already set means nothing is touched, LTS:L included.
        if self.io.cancelled() {
            let at = CancelPoint::Entry;
            let end = TrainingEnd::Cancelled(at);
            self.end(end, ExitStatus::Skipped, record);
            return Ok(Trained::new(TrainingOutcome::Cancelled {
                at,
                exit: TmdsExit::Skipped,
            }));
        }
        let mut observer = Observer {
            trained: Trained::new(TrainingOutcome::FallbackRequired {
                reason: FallbackReason::RatesExhausted,
            }),
            under_test: false,
            source_test: None,
            requests: None,
            undefined: [None; 4],
            recorded: 0,
            source_tests: 0,
            left_out: 0,
            record,
        };
        // Each call gets a closure of its own, so `observer` can be read between them.
        let states = self
            .states(rate, lower, config, &mut |event| observer.observe(event))
            .await;
        // An error or a cancel can end a pass with no event of its own.
        observer.end_pass(self.io.now());
        // A failure with the flag set is part of the stop, not an error of its own.
        let states = match states {
            Err(fault) if self.io.cancelled() => {
                let (failed, _) = step_failed(&fault);
                self.emit(&mut |event| observer.observe(event), failed);
                Ok(End::Cancelled(CancelPoint::FailedOperation))
            }
            states => states,
        };
        let (result, end, exit) = match states {
            Ok(End::Success(achieved_rate)) => (
                Ok(TrainingOutcome::Success { achieved_rate }),
                TrainingEnd::Success(achieved_rate),
                ExitStatus::NotRun,
            ),
            // Under FLT_no_timeout the test equipment is in control: no LTS:L.
            Ok(End::Hold(rate)) => (
                Ok(TrainingOutcome::NoTimeoutHold { rate }),
                TrainingEnd::NoTimeoutHold(rate),
                ExitStatus::NotRun,
            ),
            // The caller's own request: LTS:L under FLT_no_timeout too, and a failure of
            // it (an unplugged sink) is part of the outcome, not an error.
            Ok(End::Cancelled(at)) => {
                let exit = if !config.exit_to_tmds_on_cancel {
                    TmdsExit::Skipped
                } else {
                    match self
                        .exit_to_tmds(&mut |event| observer.observe(event))
                        .await
                    {
                        Ok(()) => TmdsExit::Exited,
                        Err(error) => TmdsExit::Failed(error),
                    }
                };
                let status = exit_status(&exit);
                (
                    Ok(TrainingOutcome::Cancelled { at, exit }),
                    TrainingEnd::Cancelled(at),
                    status,
                )
            }
            Ok(End::Fallback(reason)) => {
                let mut end = TrainingEnd::Fallback(reason);
                let (result, status) = match self
                    .exit_to_tmds(&mut |event| observer.observe(event))
                    .await
                {
                    Ok(()) => (
                        Ok(TrainingOutcome::FallbackRequired { reason }),
                        ExitStatus::Exited,
                    ),
                    Err(error) => {
                        let status = exit_failed(&error);
                        let result = if self.io.cancelled() {
                            // As above: LTS:L has run, and failed, during a stop.
                            end = TrainingEnd::Cancelled(CancelPoint::FailedOperation);
                            Ok(TrainingOutcome::Cancelled {
                                at: CancelPoint::FailedOperation,
                                exit: TmdsExit::Failed(error),
                            })
                        } else {
                            Err(TrainingError::ExitFailed { reason, error })
                        };
                        (result, status)
                    }
                };
                (result, end, status)
            }
            Err(fault) => {
                let (failed, end) = step_failed(&fault);
                self.emit(&mut |event| observer.observe(event), failed);
                let exit = if !config.exit_to_tmds_on_error {
                    TmdsExit::Skipped
                } else if observer.under_test {
                    // Under FLT_no_timeout the test equipment is in control, as with a hold.
                    TmdsExit::HeldUnderTest
                } else {
                    match self
                        .exit_to_tmds(&mut |event| observer.observe(event))
                        .await
                    {
                        Ok(()) => TmdsExit::Exited,
                        Err(error) => TmdsExit::Failed(error),
                    }
                };
                let status = exit_status(&exit);
                let error = match fault {
                    Fault::Scdc(_, error) => TrainingError::Scdc { error, exit },
                    Fault::Phy(_, error) => TrainingError::Phy { error, exit },
                };
                (Err(error), end, status)
            }
        };
        self.end(end, exit, &mut |event| observer.observe(event));
        let mut trained = observer.trained;
        result.map(|outcome| {
            trained.outcome = outcome;
            trained
        })
    }

    /// Records `kind`, stamped with the time now.
    fn emit<F: FnMut(TrainingEvent)>(&self, record: &mut F, kind: TrainingEventKind) {
        record(TrainingEvent::new(self.io.now(), kind));
    }

    fn end<F: FnMut(TrainingEvent)>(&self, end: TrainingEnd, exit: ExitStatus, record: &mut F) {
        self.emit(record, TrainingEventKind::Ended { end, exit });
    }

    fn refuse<F: FnMut(TrainingEvent)>(&self, reason: RefusalReason, record: &mut F) {
        self.emit(record, TrainingEventKind::Refused { reason });
        self.end(TrainingEnd::Refused, ExitStatus::NotRun, record);
    }

    /// LTS:2 → LTS:3 → LTS:P, with LTS:4, from `rate` down through `lower`. Returns the
    /// rate trained at, or why the attempt falls back.
    async fn states<F: FnMut(TrainingEvent)>(
        &mut self,
        rate: HdmiForumFrl,
        lower: &[HdmiForumFrl],
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<End, Failure<Io>> {
        let mut rates = lower.iter().copied();
        let mut attempt = Attempt {
            rate,
            lanes: Lanes::new(rate),
            no_timeout: false,
            restrictions: TxFfeRestrictions::default(),
            retrains: 0,
        };
        let mut state = State::Prepare;
        loop {
            state = match state {
                State::Prepare => self.prepare(&mut attempt, config, record).await?,
                State::ConfigureRate if self.io.cancelled() => {
                    State::Cancelled(CancelPoint::BeforeRate(attempt.rate))
                }
                State::ConfigureRate => {
                    self.configure_rate(&attempt, config, record).await?;
                    State::Train
                }
                State::Train => self.train_lanes(&mut attempt, config, record).await?,
                State::Pass => self.pass(&mut attempt, config, record).await?,
                State::LowerRate => match rates.next() {
                    Some(next) => self.lower_rate(&mut attempt, next, record).await?,
                    None => {
                        self.emit(record, TrainingEventKind::RatesExhausted);
                        State::Fallback(FallbackReason::RatesExhausted)
                    }
                },
                State::Success => return Ok(End::Success(attempt.rate)),
                State::Fallback(reason) => return Ok(End::Fallback(reason)),
                State::Hold => return Ok(End::Hold(attempt.rate)),
                State::Cancelled(at) => return Ok(End::Cancelled(at)),
            };
        }
    }

    /// LTS:2: wait for the sink, configure the PHY and write `Config_0` and `Config_1`.
    async fn prepare<F: FnMut(TrainingEvent)>(
        &mut self,
        attempt: &mut Attempt,
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<State, Failure<Io>> {
        // Read on every attempt, not only when `Source_Test_Update` says it changed: a
        // tester sets `FLT_no_timeout` and leaves it set, and the flag was cleared by an
        // earlier attempt. The Xilinx and AMD drivers read it unconditionally too (Xilinx
        // also re-reads it while waiting for FLT_ready; plumbob does not).
        let update = self.read_update_flags().await?.source_test_update;
        // The PHY gets the restrictions with its first equalization, in `configure_rate`.
        self.read_source_test(attempt, update, record).await?;

        let limit = attempt.limit(config, config.flt_ready_timeout);
        let mut wait = Wait::new(self.io.now());
        let mut polls: u32 = 0;
        loop {
            if self.io.cancelled() {
                return Ok(State::Cancelled(CancelPoint::FltReady));
            }
            let sample = wait.sample(self.io.now(), limit);
            let ready = self
                .io
                .read_flt_ready()
                .await
                .map_err(|e| Fault::Scdc(TrainingStep::ReadFltReady, e))?;
            polls = polls.saturating_add(1);
            if ready {
                self.emit(record, TrainingEventKind::FltReady { after_polls: polls });
                return Ok(State::ConfigureRate);
            }
            if sample.last {
                let clock_stalled = sample.clock_stalled;
                return Ok(attempt.timed_out(
                    polls,
                    clock_stalled,
                    TrainingEventKind::FltReadyTimeout {
                        polls,
                        clock_stalled,
                    },
                    FallbackReason::FltReadyTimeout,
                    &mut |kind| self.emit(record, kind),
                ));
            }
            self.pause(&wait, limit, config).await;
        }
    }

    /// The end of LTS:2, and of LTS:4 at the next rate: clear `FLT_update`, bring the PHY
    /// to `attempt.rate` with the lanes in the state the lane model holds, and write
    /// `Config_0` and `Config_1`. LTS:3 starts from here.
    async fn configure_rate<F: FnMut(TrainingEvent)>(
        &mut self,
        attempt: &Attempt,
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<(), Failure<Io>> {
        self.clear(FLT_UPDATE).await?;

        // Any transmitter bring-up (such as holding a clock pattern until the PLL locks)
        // is the PHY's, inside `set_frl_rate`: only the PHY knows when its link is up.
        self.io
            .set_frl_rate(attempt.rate)
            .await
            .map_err(|e| Fault::Phy(TrainingStep::SetFrlRate, e))?;
        // After the rate change, so a PHY that resets its lanes or leaves a bring-up
        // pattern running still ends up with what the lane model holds.
        self.adjust_equalization(attempt.eq_params()).await?;
        self.send_ltp(attempt.lanes.patterns()).await?;
        self.set_frl_output(FrlOutput::GapOnly).await?;

        self.io
            .write_config_0_defaults()
            .await
            .map_err(|e| Fault::Scdc(TrainingStep::WriteConfig0, e))?;
        self.write_rate(attempt.rate, config, record).await
    }

    /// LTS:3: follow the sink's per-lane requests until it passes the lanes, asks for a
    /// lower rate, or its time runs out.
    async fn train_lanes<F: FnMut(TrainingEvent)>(
        &mut self,
        attempt: &mut Attempt,
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<State, Failure<Io>> {
        let max_level = config.ffe_levels.limited_to(attempt.rate).value();
        let mut wait = Wait::new(self.io.now());
        let mut polls: u32 = 0;
        loop {
            if self.io.cancelled() {
                return Ok(State::Cancelled(CancelPoint::Training(attempt.rate)));
            }
            // Recomputed on every read: a tester can set or clear FLT_no_timeout here.
            let limit = attempt.limit(config, Some(config.ltp_timeout));
            let sample = wait.sample(self.io.now(), limit);
            let was_no_timeout = attempt.no_timeout;
            let flags = self.read_update_flags().await?;
            polls = polls.saturating_add(1);
            // A tester can change the TxFFE restrictions (or FLT_no_timeout) at any point:
            // re-read on every Source_Test_Update, whether or not the sink also posted
            // requests, and re-send the equalization at once if the restrictions changed,
            // with the levels the lanes have.
            if flags.source_test_update && self.read_source_test(attempt, true, record).await? {
                self.adjust_equalization(attempt.eq_params()).await?;
            }
            if flags.flt_update {
                let requests = self
                    .io
                    .read_ltp_requests()
                    .await
                    .map_err(|e| Fault::Scdc(TrainingStep::ReadLtpRequests, e))?;
                let at = self.io.now();
                let passed = attempt.lanes.all(requests, LtpReq::None);
                if !passed {
                    self.emit(record, TrainingEventKind::LtpRequested { requests });
                }
                attempt.lanes.record_undefined(requests, &mut |kind| {
                    record(TrainingEvent::new(at, kind));
                });
                if passed {
                    self.emit(
                        record,
                        TrainingEventKind::TrainingPassed { after_polls: polls },
                    );
                    return Ok(State::Pass);
                }
                if attempt.lanes.all(requests, LtpReq::RateChange) {
                    return Ok(State::LowerRate);
                }

                let ffe_changed =
                    attempt
                        .lanes
                        .apply(requests, attempt.no_timeout, max_level, &mut |kind| {
                            record(TrainingEvent::new(at, kind))
                        });
                self.send_ltp(attempt.lanes.patterns()).await?;
                if ffe_changed {
                    self.adjust_equalization(attempt.eq_params()).await?;
                }
                let restart = ffe_changed && config.on_ffe_change == OnFfeChange::Restart;
                if restart {
                    // After the PHY has the new levels: the HiSilicon SDK sets them before it
                    // starts training again.
                    self.write_rate(attempt.rate, config, record).await?;
                }
                self.clear(FLT_UPDATE).await?;
                if restart {
                    wait = Wait::new(self.io.now());
                    continue;
                }
            }
            // A cap that has just come into force gets another read.
            let extended = attempt.no_timeout && !was_no_timeout;
            if sample.last && !extended {
                let clock_stalled = sample.clock_stalled;
                return Ok(attempt.timed_out(
                    polls,
                    clock_stalled,
                    TrainingEventKind::TrainingTimeout {
                        polls,
                        clock_stalled,
                    },
                    FallbackReason::TrainingTimeout,
                    &mut |kind| self.emit(record, kind),
                ));
            }
            let limit = attempt.limit(config, Some(config.ltp_timeout));
            self.pause(&wait, limit, config).await;
        }
    }

    /// LTS:P: send gap characters until the sink sets `FRL_start`, or asks to retrain.
    /// A retrain returns to LTS:3 while `max_retrains` allows; the next one falls back.
    async fn pass<F: FnMut(TrainingEvent)>(
        &mut self,
        attempt: &mut Attempt,
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<State, Failure<Io>> {
        // The lanes always hold what the PHY was last told: stopping the patterns here
        // means a retrain starts LTS:3 from no pattern, as the PHY does. The TxFFE
        // levels are not touched, so they carry over.
        attempt.lanes.stop_patterns();
        self.send_ltp(attempt.lanes.patterns()).await?;
        self.set_frl_output(FrlOutput::GapOnly).await?;
        self.clear(FLT_UPDATE).await?;

        let mut wait = Wait::new(self.io.now());
        let mut polls: u32 = 0;
        loop {
            if self.io.cancelled() {
                return Ok(State::Cancelled(CancelPoint::FrlStart(attempt.rate)));
            }
            let limit = attempt.limit(config, config.frl_start.limit());
            let sample = wait.sample(self.io.now(), limit);
            let was_no_timeout = attempt.no_timeout;
            let flags = self.read_update_flags().await?;
            polls = polls.saturating_add(1);
            // As in LTS:3, and before FRL_start can end training: the PHY must not start
            // video on restrictions the tester has replaced.
            if flags.source_test_update && self.read_source_test(attempt, true, record).await? {
                self.adjust_equalization(attempt.eq_params()).await?;
            }
            if flags.flt_update {
                // The sink asks to retrain. If it set FRL_start as well, the retrain wins,
                // as in the Xilinx driver: starting video on a link the sink wants
                // retrained would only have to be undone. FRL_start is cleared so it
                // cannot end the next LTS:P early.
                if flags.frl_start {
                    self.clear(FRL_START).await?;
                    self.emit(record, TrainingEventKind::FrlStartWithRetrain);
                }
                if attempt.retrains >= config.max_retrains {
                    self.emit(
                        record,
                        TrainingEventKind::RetrainsExhausted {
                            retrains: attempt.retrains,
                        },
                    );
                    return Ok(State::Fallback(FallbackReason::RetrainsExhausted));
                }
                attempt.retrains += 1;
                self.emit(record, TrainingEventKind::RetrainRequested);
                return Ok(State::Train);
            }
            if flags.frl_start {
                self.clear(FRL_START).await?;
                self.emit(record, TrainingEventKind::FrlStart { after_polls: polls });
                return Ok(State::Success);
            }
            let extended = attempt.no_timeout && !was_no_timeout;
            if sample.last && !extended {
                let clock_stalled = sample.clock_stalled;
                // `Proceed` is for a limit that has passed, not for a clock that stood still.
                if !attempt.no_timeout
                    && !clock_stalled
                    && matches!(config.frl_start, FrlStartWait::Proceed(_))
                {
                    self.emit(record, TrainingEventKind::FrlStartNotSeen { polls });
                    return Ok(State::Success);
                }
                return Ok(attempt.timed_out(
                    polls,
                    clock_stalled,
                    TrainingEventKind::FrlStartTimeout {
                        polls,
                        clock_stalled,
                    },
                    FallbackReason::FrlStartTimeout,
                    &mut |kind| self.emit(record, kind),
                ));
            }
            let limit = attempt.limit(config, config.frl_start.limit());
            self.pause(&wait, limit, config).await;
        }
    }

    /// LTS:4: continue training at `rate`, the next one in the list. The sink stays in
    /// FRL; `FLT_ready` is not awaited again.
    async fn lower_rate<F: FnMut(TrainingEvent)>(
        &mut self,
        attempt: &mut Attempt,
        rate: HdmiForumFrl,
        record: &mut F,
    ) -> Result<State, Failure<Io>> {
        self.send_ltp(LanePatterns::default()).await?;
        self.emit(
            record,
            TrainingEventKind::RateLowered {
                from: attempt.rate,
                to: rate,
            },
        );

        attempt.rate = rate;
        attempt.lanes = Lanes::new(rate);
        // The rest is LTS:2's, as in the Xilinx driver, whose LTS:4 goes on through the
        // same initialisation as its LTS:2 (patterns cleared, gap only, `Config_0`).
        Ok(State::ConfigureRate)
    }

    /// LTS:L: turn FRL off at both ends. Stops the training patterns, turns the PHY's FRL
    /// off, turns FRL off in `Config_1` (the sink is then back in TMDS) and clears
    /// `FLT_update` if it is set, so a failed attempt never leaves the sink configured for
    /// a rate the source is not driving.
    ///
    /// Every step is attempted even when an earlier one fails, so a PHY error cannot keep
    /// the sink in FRL, nor an SCDC error the PHY. On failure, returns each end's first
    /// error.
    async fn exit_to_tmds<F: FnMut(TrainingEvent)>(
        &mut self,
        record: &mut F,
    ) -> Result<(), ExitError<Io::ScdcError, Io::PhyError>> {
        let patterns = self.io.send_ltp(LanePatterns::default()).await;
        self.phy_exit_step(TrainingStep::SendLtp, &patterns, record);
        let phy_rate = self.io.set_frl_rate(HdmiForumFrl::NotSupported).await;
        self.phy_exit_step(TrainingStep::SetFrlRate, &phy_rate, record);
        let config = self
            .io
            .write_frl_config(FrlConfig {
                frl_rate: HdmiForumFrl::NotSupported,
                ffe_levels: FfeLevels::default(),
            })
            .await;
        self.scdc_exit_step(TrainingStep::WriteFrlConfig, &config, record);
        let flt_update = match self.io.read_update_flags().await {
            Ok(flags) if flags.flt_update => {
                let cleared = self.io.clear_update_flags(FLT_UPDATE).await;
                self.scdc_exit_step(TrainingStep::ClearUpdateFlags, &cleared, record);
                cleared
            }
            Ok(_) => Ok(()),
            Err(e) => {
                let read = Err(e);
                self.scdc_exit_step(TrainingStep::ReadUpdateFlags, &read, record);
                read
            }
        };
        let phy = patterns.and(phy_rate).err();
        let scdc = config.and(flt_update).err();
        if phy.is_none() && scdc.is_none() {
            self.emit(record, TrainingEventKind::ExitedToTmds);
            return Ok(());
        }
        self.emit(
            record,
            TrainingEventKind::ExitToTmdsFailed {
                scdc: scdc.is_some(),
                phy: phy.is_some(),
            },
        );
        Err(ExitError { scdc, phy })
    }

    fn scdc_exit_step<F: FnMut(TrainingEvent)>(
        &self,
        step: TrainingStep,
        result: &Result<(), Io::ScdcError>,
        record: &mut F,
    ) {
        if let Err(error) = result {
            let kind = error.kind();
            self.emit(
                record,
                TrainingEventKind::ScdcStepFailed {
                    step,
                    kind,
                    ends: false,
                },
            );
        }
    }

    fn phy_exit_step<F: FnMut(TrainingEvent)>(
        &self,
        step: TrainingStep,
        result: &Result<(), Io::PhyError>,
        record: &mut F,
    ) {
        if result.is_err() {
            self.emit(
                record,
                TrainingEventKind::PhyStepFailed { step, ends: false },
            );
        }
    }

    /// Writes `Config_1` with `rate` and the FFE levels limited for it.
    async fn write_rate<F: FnMut(TrainingEvent)>(
        &mut self,
        rate: HdmiForumFrl,
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<(), Failure<Io>> {
        let ffe_levels = config.ffe_levels.limited_to(rate);
        self.io
            .write_frl_config(FrlConfig {
                frl_rate: rate,
                ffe_levels,
            })
            .await
            .map_err(|e| Fault::Scdc(TrainingStep::WriteFrlConfig, e))?;
        self.emit(
            record,
            TrainingEventKind::RateConfigured { rate, ffe_levels },
        );
        Ok(())
    }

    /// Waits out the time between two reads of `wait`.
    async fn pause(&mut self, wait: &Wait, limit: Option<Duration>, config: &TrainingConfig) {
        let pause = wait.pause(self.io.now(), limit, config.poll_interval);
        if !pause.is_zero() {
            self.io.delay(pause).await;
        }
    }

    /// Reads `Source_Test_Configuration` into the attempt, and clears `Source_Test_Update`
    /// if `update` says it is set. Returns whether the TxFFE restrictions changed.
    async fn read_source_test<F: FnMut(TrainingEvent)>(
        &mut self,
        attempt: &mut Attempt,
        update: bool,
        record: &mut F,
    ) -> Result<bool, Failure<Io>> {
        let source_test = self
            .io
            .read_source_test_config()
            .await
            .map_err(|e| Fault::Scdc(TrainingStep::ReadSourceTestConfig, e))?;
        attempt.no_timeout = source_test.flt_no_timeout;
        let restrictions = TxFfeRestrictions::new(
            source_test.txffe_pre_shoot_only,
            source_test.txffe_de_emphasis_only,
            source_test.txffe_no_ffe,
        );
        let changed = restrictions != attempt.restrictions;
        attempt.restrictions = restrictions;
        self.emit(
            record,
            TrainingEventKind::SourceTestConfigRead {
                config: source_test,
            },
        );
        if update {
            self.clear(SOURCE_TEST_UPDATE).await?;
        }
        Ok(changed)
    }

    async fn read_update_flags(&mut self) -> Result<UpdateFlags, Failure<Io>> {
        self.io
            .read_update_flags()
            .await
            .map_err(|e| Fault::Scdc(TrainingStep::ReadUpdateFlags, e))
    }

    async fn clear(&mut self, flags: ClearableUpdateFlags) -> Result<(), Failure<Io>> {
        self.io
            .clear_update_flags(flags)
            .await
            .map_err(|e| Fault::Scdc(TrainingStep::ClearUpdateFlags, e))
    }

    async fn send_ltp(&mut self, patterns: LanePatterns) -> Result<(), Failure<Io>> {
        self.io
            .send_ltp(patterns)
            .await
            .map_err(|e| Fault::Phy(TrainingStep::SendLtp, e))
    }

    async fn set_frl_output(&mut self, output: FrlOutput) -> Result<(), Failure<Io>> {
        self.io
            .set_frl_output(output)
            .await
            .map_err(|e| Fault::Phy(TrainingStep::SetFrlOutput, e))
    }

    async fn adjust_equalization(&mut self, params: EqParams) -> Result<(), Failure<Io>> {
        self.io
            .adjust_equalization(params)
            .await
            .map_err(|e| Fault::Phy(TrainingStep::AdjustEqualization, e))
    }
}
