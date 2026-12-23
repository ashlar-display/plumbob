use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use display_types::cea861::hdmi_forum::HdmiForumFrl;
use hdmi_hal::cancel::{Cancel, NoCancel};
use hdmi_hal::phy::{EqParams, FrlOutput, FrlPhy, LanePatterns};
use hdmi_hal::time::{Clock, Delay, Timestamp};

use crate::lts::{self, TrainingIo};
use crate::scdc::ScdcClient;
use crate::trace::TrainingEvent;
use crate::types::{
    ClearableUpdateFlags, FfeLevels, FrlConfig, LtpRequests, SourceTestConfig, UpdateFlags,
};
use crate::warning::Trained;

#[cfg(feature = "alloc")]
use crate::trace::TrainingTrace;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;

/// Why a training attempt ended without a link.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    /// LTS:2: `FLT_ready` did not assert in time.
    FltReadyTimeout,
    /// LTS:3: the lanes did not pass in time.
    TrainingTimeout,
    /// LTS:P: `FRL_start` did not assert in time, under [`FrlStartWait::Fail`].
    FrlStartTimeout,
    /// LTS:4: the sink requested a lower rate than the last one in the list.
    RatesExhausted,
    /// LTS:P: the sink requested retraining (`FLT_update`) after
    /// [`TrainingConfig::max_retrains`] retrains had been used. Also under
    /// `FLT_no_timeout`, where the time limits would hold the link instead.
    RetrainsExhausted,
}

/// Where an attempt saw the caller's cancel flag.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelPoint {
    /// At entry, before any I/O.
    Entry,
    /// LTS:2, before a read of `FLT_ready`.
    FltReady,
    /// The end of LTS:2 or LTS:4, before this rate was configured.
    BeforeRate(HdmiForumFrl),
    /// LTS:3 at this rate, before a read.
    Training(HdmiForumFrl),
    /// LTS:P at this rate, before a read.
    FrlStart(HdmiForumFrl),
    /// An SCDC or PHY operation failed and the flag was set by then: the failure is taken
    /// as part of the stop (an unplugged sink), not reported as a [`TrainingError`]. The
    /// failed step is in the events.
    FailedOperation,
}

/// The result of a training attempt.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingOutcome<ScdcErr, PhyErr> {
    /// Training passed and the sink set `FRL_start`. The link is ready at this rate.
    #[non_exhaustive]
    Success {
        /// The FRL rate at which training succeeded.
        achieved_rate: HdmiForumFrl,
    },
    /// Training did not succeed at any of the rates.
    #[non_exhaustive]
    FallbackRequired {
        /// Why the attempt ended.
        reason: FallbackReason,
    },
    /// The sink set `FLT_no_timeout` — it is under compliance test — and plumbob's
    /// [`no_timeout_cap`](TrainingConfig::no_timeout_cap) ran out. The test
    /// equipment is in control of the link, so plumbob leaves it as it is, with no LTS:L:
    /// in LTS:3 or LTS:P the PHY and `Config_1` stay at `rate`; in LTS:2 nothing has been
    /// configured yet. The caller decides what comes next — keep the link up for the test,
    /// train again, or [`exit_to_tmds`](FrlTrainer::exit_to_tmds).
    #[non_exhaustive]
    NoTimeoutHold {
        /// The rate being trained when the cap ran out.
        rate: HdmiForumFrl,
    },
    /// The caller's cancel flag stopped the attempt. Never a failure, so never a
    /// [`TrainingError`], even when an operation failed as the flag was set
    /// ([`CancelPoint::FailedOperation`]): an unplugged sink cannot take LTS:L's writes,
    /// and `exit` then says so.
    #[non_exhaustive]
    Cancelled {
        /// Where the flag was seen.
        at: CancelPoint,
        /// The LTS:L that followed, under `FLT_no_timeout` too. [`TmdsExit::Skipped`] for
        /// a flag seen at entry, before any I/O, and with
        /// [`TrainingConfig::exit_to_tmds_on_cancel`] off.
        exit: TmdsExit<ScdcErr, PhyErr>,
    },
}

/// Hard error that terminated a training attempt.
///
/// Distinct from [`TrainingOutcome::FallbackRequired`]: this means something failed —
/// an SCDC or PHY operation, or a rate list the procedure cannot run
/// ([`InvalidRates`](Self::InvalidRates), [`NoRates`](Self::NoRates)) — not that the link
/// simply did not train.
///
/// After an SCDC or PHY error, plumbob performs LTS:L, turning FRL off at both ends as
/// after a fallback, unless [`TrainingConfig::exit_to_tmds_on_error`] is off or the sink
/// had set `FLT_no_timeout` (the link is then held for the test equipment, as with
/// [`TrainingOutcome::NoTimeoutHold`]). `exit` says what happened. When LTS:L itself fails after a fallback, the error is
/// [`ExitFailed`](Self::ExitFailed).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingError<ScdcErr, PhyErr> {
    /// The `ScdcClient` returned an error.
    #[non_exhaustive]
    Scdc {
        /// The error.
        error: ScdcErr,
        /// LTS:L after the error.
        exit: TmdsExit<ScdcErr, PhyErr>,
    },
    /// The PHY returned an error.
    #[non_exhaustive]
    Phy {
        /// The error.
        error: PhyErr,
        /// LTS:L after the error.
        exit: TmdsExit<ScdcErr, PhyErr>,
    },
    /// The attempt fell back for `reason`, and LTS:L then failed.
    #[non_exhaustive]
    ExitFailed {
        /// Why the attempt fell back.
        reason: FallbackReason,
        /// LTS:L's errors.
        error: ExitError<ScdcErr, PhyErr>,
    },
    /// The rate list cannot be trained over, so nothing was done: no SCDC or PHY
    /// operation was performed. Every rate must be an FRL rate (not `NotSupported`), and
    /// each must be strictly lower than the one before it, because LTS:4 steps down.
    #[non_exhaustive]
    InvalidRates {
        /// The position of the first offending rate in the list.
        index: usize,
        /// That rate.
        rate: HdmiForumFrl,
    },
    /// The rate list is empty, so there is nothing to train at and nothing was done: no
    /// SCDC or PHY operation was performed, and the link is as it was. A caller with no
    /// FRL rate to try (a sink without FRL, for example) does not train; to take down an
    /// earlier FRL link it calls [`FrlTrainer::exit_to_tmds`].
    NoRates,
}

/// What LTS:L did after an SCDC or PHY error, or after a cancel.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmdsExit<ScdcErr, PhyErr> {
    /// LTS:L ran and every step succeeded: FRL is off at both ends, and the sink is back
    /// in TMDS.
    Exited,
    /// LTS:L was not run: after an error, [`TrainingConfig::exit_to_tmds_on_error`] is
    /// off; after a cancel, the flag was seen at entry or
    /// [`TrainingConfig::exit_to_tmds_on_cancel`] is off. Both ends are as they were left.
    Skipped,
    /// LTS:L was not run after an error, because the sink had set `FLT_no_timeout`: under
    /// compliance test the test equipment is in control, and the source does not leave FRL
    /// on its own (as with [`TrainingOutcome::NoTimeoutHold`]). Both ends are as the error
    /// left them; the caller decides whether to call `exit_to_tmds`. A cancel is the
    /// caller's own request, so it is never held.
    HeldUnderTest,
    /// LTS:L ran and at least one step failed.
    Failed(ExitError<ScdcErr, PhyErr>),
}

/// LTS:L failed: the first error of each end whose steps failed.
///
/// LTS:L attempts every step even when one fails, so an end with `None` completed its
/// steps and has FRL off (the sink is then back in TMDS). At least one end has an error.
/// Returned by [`FrlTrainer::exit_to_tmds`] and [`lts::exit_to_tmds`], and carried by
/// [`TmdsExit::Failed`] and [`TrainingError::ExitFailed`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitError<ScdcErr, PhyErr> {
    /// The first error of LTS:L's SCDC steps (`Config_1`, `FLT_update`), if any.
    pub scdc: Option<ScdcErr>,
    /// The first error of LTS:L's PHY steps (patterns, rate), if any.
    pub phy: Option<PhyErr>,
}

/// How long LTS:P waits for `FRL_start`, and what happens when it does not come.
///
/// Existing sources disagree: some fail the attempt, some keep waiting, one sends video
/// all the same.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrlStartWait {
    /// Wait this long, then fall back with [`FallbackReason::FrlStartTimeout`].
    Fail(Duration),
    /// Wait this long, then end in [`TrainingOutcome::Success`] without `FRL_start`, with a
    /// [`TrainingWarning::FrlStartNotSeen`](crate::TrainingWarning::FrlStartNotSeen). A wait
    /// ended by a clock that did not advance has not lasted this long, and falls back as
    /// under [`Fail`](Self::Fail).
    Proceed(Duration),
    /// Wait until the sink sets `FRL_start` or asks to retrain. A sink that does neither
    /// keeps the call from returning.
    Unlimited,
}

impl FrlStartWait {
    pub(crate) fn limit(self) -> Option<Duration> {
        match self {
            Self::Fail(limit) | Self::Proceed(limit) => Some(limit),
            Self::Unlimited => None,
        }
    }
}

/// What a TxFFE raise does to LTS:3's time.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnFfeChange {
    /// LTS:3 goes on; its time still runs from its entry.
    Continue,
    /// Write `Config_1` again and start LTS:3's time again. The HiSilicon SDK starts
    /// training again here; writing `Config_1` to do it is plumbob's choice, as what that
    /// SDK's training engine writes is not visible. There are at most as many restarts as
    /// the levels can be raised.
    Restart,
}

/// Per-attempt training configuration.
///
/// Construct via [`TrainingConfig::default`] and override fields as needed.
///
/// # Waits
///
/// LTS:2, LTS:3 and LTS:P each read the sink at once, then every
/// [`poll_interval`](Self::poll_interval) until their limit. The read made at or after the
/// limit is the last. Times are measured on the [`Clock`] the trainer was given.
///
/// A limited wait also ends after
/// [`MAX_READS_WITHOUT_PROGRESS`](crate::lts::MAX_READS_WITHOUT_PROGRESS) reads in a row
/// over which the clock did not advance, so a stopped clock cannot hang training; the
/// timeout event then has `clock_stalled` set. The clock must therefore tick at least once
/// in that many reads: its tick has to be shorter than 1000 times the poll interval plus
/// one read (2 s at the default interval). With a zero interval and a fast SCDC client, a
/// coarse clock ends the wait long before its limit.
///
/// # Worst case
///
/// With the defaults, one `train` call takes at most 1.9 s for one rate and 2.9 s for six,
/// plus the time the bus operations take; 9 s and 14 s while the sink sets
/// `FLT_no_timeout`. [`OnFfeChange::Restart`] adds up to 2.4 s and 13.2 s, and 12 s and
/// 66 s while the sink sets `FLT_no_timeout`, where each restart gets the whole
/// [`no_timeout_cap`](Self::no_timeout_cap). An unlimited wait has no worst case.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrainingConfig {
    /// Highest TxFFE level the source supports, written to `Config_1` (limited per rate).
    /// Default 3, as the AMD and Intel drivers advertise: the sink can then request up to
    /// three TxFFE raises per lane. Set it to 0 for a PHY that cannot apply TxFFE, so the
    /// source does not advertise levels it cannot deliver; requests to raise a level are
    /// then not acted on.
    pub ffe_levels: FfeLevels,
    /// How long LTS:2 waits for `FLT_ready`; `None` waits without limit, as the Amlogic
    /// driver does. Default 300 ms.
    pub flt_ready_timeout: Option<Duration>,
    /// How long LTS:3 has to pass, from its entry; a lower rate or a retrain starts it
    /// again. Default 200 ms.
    pub ltp_timeout: Duration,
    /// How long LTS:P waits for `FRL_start`. Default `Fail` after 200 ms.
    pub frl_start: FrlStartWait,
    /// The limit of the LTS:2, LTS:3 and LTS:P waits while the sink sets `FLT_no_timeout`,
    /// over the same start, unlimited waits included. When it runs out the attempt ends
    /// with [`TrainingOutcome::NoTimeoutHold`], leaving the link as it is. Default 1 s,
    /// plumbob's own choice.
    pub no_timeout_cap: Duration,
    /// The time between two reads of a wait. Zero reads back to back. Default 2 ms.
    pub poll_interval: Duration,
    /// What a TxFFE raise does to LTS:3's time. Default [`OnFfeChange::Continue`].
    pub on_ffe_change: OnFfeChange,
    /// How many times one `train` call returns from LTS:P to LTS:3 when the sink requests
    /// retraining (`FLT_update`). The next request after that ends the attempt with
    /// [`FallbackReason::RetrainsExhausted`]; 0 falls back on the first one. Default 3,
    /// the number of retries the AMD driver allows a failed procedure (it reruns the whole
    /// procedure rather than LTS:3).
    ///
    /// Unlike the time limits, this bound holds under `FLT_no_timeout` as well: it is what
    /// guarantees that the LTS:P ↔ LTS:3 cycle ends, so exhausting it falls back rather
    /// than ending in [`TrainingOutcome::NoTimeoutHold`]. A compliance test that needs
    /// more retrains raises it.
    pub max_retrains: u32,
    /// Whether an SCDC or PHY error is followed by LTS:L, turning FRL off at both ends as a
    /// fallback does. Default `true`. Turn it off to leave the sink and PHY as the error
    /// left them, for example to inspect the sink's registers; [`TrainingError`] then
    /// reports [`TmdsExit::Skipped`]. While the sink sets `FLT_no_timeout` an error never
    /// leads to LTS:L ([`TmdsExit::HeldUnderTest`]).
    pub exit_to_tmds_on_error: bool,
    /// Whether a cancel is followed by LTS:L, under `FLT_no_timeout` too. Default `true`,
    /// as most existing drivers turn FRL off at the sink when they take a link down. Turn
    /// it off to leave the sink and PHY as they are.
    pub exit_to_tmds_on_cancel: bool,
}

impl Default for TrainingConfig {
    fn default() -> Self {
        Self {
            ffe_levels: FfeLevels::new(3).expect("3 is a valid FFE level"),
            flt_ready_timeout: Some(Duration::from_millis(300)),
            ltp_timeout: Duration::from_millis(200),
            frl_start: FrlStartWait::Fail(Duration::from_millis(200)),
            no_timeout_cap: Duration::from_secs(1),
            poll_interval: Duration::from_millis(2),
            on_ffe_change: OnFfeChange::Continue,
            max_retrains: 3,
            exit_to_tmds_on_error: true,
            exit_to_tmds_on_cancel: true,
        }
    }
}

type Error<C, P> = TrainingError<<C as ScdcClient>::Error, <P as FrlPhy>::Error>;
type Done<C, P> = Trained<<C as ScdcClient>::Error, <P as FrlPhy>::Error>;
#[cfg(feature = "alloc")]
type Traced<C, P> = (Result<Done<C, P>, Error<C, P>>, TrainingTrace);

/// The central training type. Owns an `ScdcClient`, an `FrlPhy`, the [`Clock`] and
/// [`Delay`] its waits run on, and a cancel flag ([`NoCancel`] unless
/// [`with_cancel`](Self::with_cancel) gives one).
///
/// Reusable across training attempts; use [`into_parts`](Self::into_parts) to recover
/// the parts when training is finished.
pub struct FrlTrainer<C, P, K, D, X = NoCancel> {
    scdc: C,
    phy: P,
    clock: K,
    delay: D,
    cancel: X,
}

impl<C: ScdcClient, P: FrlPhy, K: Clock, D: Delay> FrlTrainer<C, P, K, D, NoCancel> {
    /// Constructs a new `FrlTrainer` owning the given parts, never cancelled.
    pub fn new(scdc: C, phy: P, clock: K, delay: D) -> Self {
        Self {
            scdc,
            phy,
            clock,
            delay,
            cancel: NoCancel,
        }
    }
}

impl<C: ScdcClient, P: FrlPhy, K: Clock, D: Delay, X: Cancel> FrlTrainer<C, P, K, D, X> {
    /// The same trainer with `cancel` as its cancel flag.
    ///
    /// Training reads it at entry, before each read of a wait and before each rate is
    /// configured, never inside LTS:L, and never clears it: reset it before the next
    /// attempt. A wall-clock deadline is a `Cancel` over a clock.
    pub fn with_cancel<X2: Cancel>(self, cancel: X2) -> FrlTrainer<C, P, K, D, X2> {
        FrlTrainer {
            scdc: self.scdc,
            phy: self.phy,
            clock: self.clock,
            delay: self.delay,
            cancel,
        }
    }

    /// Consumes the trainer and returns the SCDC client, PHY, clock, delay and cancel flag.
    pub fn into_parts(self) -> (C, P, K, D, X) {
        (self.scdc, self.phy, self.clock, self.delay, self.cancel)
    }

    /// The clock the waits are measured on.
    pub fn clock(&self) -> &K {
        &self.clock
    }

    /// The SCDC client.
    pub fn scdc(&self) -> &C {
        &self.scdc
    }

    /// The SCDC client, mutably.
    pub fn scdc_mut(&mut self) -> &mut C {
        &mut self.scdc
    }

    /// The PHY.
    pub fn phy(&self) -> &P {
        &self.phy
    }

    /// The PHY, mutably: after `Success`, for example, to start video with
    /// `set_frl_output(FrlOutput::Active)`.
    pub fn phy_mut(&mut self) -> &mut P {
        &mut self.phy
    }

    /// LTS:L on demand: stops the training patterns, turns the PHY's FRL off (entering no
    /// other mode; entering TMDS is the TMDS bring-up's, through hdmi-hal's `TmdsPhy`),
    /// turns FRL off in `Config_1`, which returns the sink to TMDS, and clears `FLT_update`
    /// if it is set.
    ///
    /// For taking an FRL link down outside [`train`](Self::train) — when the display is
    /// disabled or unplugged, or before a mode change — and after an error that did not
    /// lead to LTS:L ([`TmdsExit::Skipped`], [`TmdsExit::HeldUnderTest`]). Safe to call in any state, and
    /// again. Every step is attempted even when one fails.
    pub fn exit_to_tmds(&mut self) -> Result<(), ExitError<C::Error, P::Error>> {
        let mut io = SyncIo {
            scdc: &mut self.scdc,
            phy: &mut self.phy,
            clock: &self.clock,
            delay: &mut self.delay,
            cancel: &self.cancel,
        };
        block_on(lts::exit_to_tmds(&mut io, &mut |_| {}))
    }

    /// Like [`exit_to_tmds`](Self::exit_to_tmds), calling `record` with each event: at most
    /// [`MAX_EXIT_EVENTS`](crate::MAX_EXIT_EVENTS).
    pub fn exit_to_tmds_with_events<F: FnMut(TrainingEvent)>(
        &mut self,
        record: &mut F,
    ) -> Result<(), ExitError<C::Error, P::Error>> {
        let mut io = SyncIo {
            scdc: &mut self.scdc,
            phy: &mut self.phy,
            clock: &self.clock,
            delay: &mut self.delay,
            cancel: &self.cancel,
        };
        block_on(lts::exit_to_tmds(&mut io, record))
    }

    /// Trains at a single rate: `train(&[rate], config)`.
    pub fn train_at_rate(
        &mut self,
        rate: HdmiForumFrl,
        config: &TrainingConfig,
    ) -> Result<Done<C, P>, Error<C, P>> {
        self.train(&[rate], config)
    }

    /// Trains over `rates` in order, stepping down when the sink requests it.
    ///
    /// Returns [`TrainingOutcome::Success`] once the sink sets `FRL_start`, or
    /// [`TrainingOutcome::FallbackRequired`] with the reason the attempt ended. A
    /// [`TrainingError`] is returned on SCDC or PHY failures, and, before anything is done,
    /// for an empty list ([`TrainingError::NoRates`]) or one with `NotSupported` or a rate
    /// not strictly lower than the one before it ([`TrainingError::InvalidRates`]).
    pub fn train(
        &mut self,
        rates: &[HdmiForumFrl],
        config: &TrainingConfig,
    ) -> Result<Done<C, P>, Error<C, P>> {
        self.train_with_events(rates, config, &mut |_| {})
    }

    /// Like [`train_at_rate`](Self::train_at_rate), and also returns a [`TrainingTrace`]
    /// of the attempt, whatever its result.
    #[cfg(feature = "alloc")]
    pub fn train_at_rate_traced(
        &mut self,
        rate: HdmiForumFrl,
        config: &TrainingConfig,
    ) -> Traced<C, P> {
        self.train_traced(&[rate], config)
    }

    /// Like [`train`](Self::train), and also returns a [`TrainingTrace`] of the attempt.
    ///
    /// The trace is returned whatever the result, so an attempt that ended in a
    /// [`TrainingError`] can be explained as well: its events up to the error, then LTS:L's
    /// `ExitedToTmds` or `ExitToTmdsFailed`.
    #[cfg(feature = "alloc")]
    pub fn train_traced(
        &mut self,
        rates: &[HdmiForumFrl],
        config: &TrainingConfig,
    ) -> Traced<C, P> {
        let mut events = Vec::new();
        let result = self.train_with_events(rates, config, &mut |event| events.push(event));
        (result, TrainingTrace::new(rates.to_vec(), *config, events))
    }

    /// Like [`train`](Self::train), calling `record` with each [`TrainingEvent`] as it
    /// occurs: the events `train_traced` (with `alloc`) collects, without an
    /// allocator. The caller decides what to keep — log each event, count them, or store
    /// the last few.
    pub fn train_with_events<F: FnMut(TrainingEvent)>(
        &mut self,
        rates: &[HdmiForumFrl],
        config: &TrainingConfig,
        record: &mut F,
    ) -> Result<Done<C, P>, Error<C, P>> {
        let mut io = SyncIo {
            scdc: &mut self.scdc,
            phy: &mut self.phy,
            clock: &self.clock,
            delay: &mut self.delay,
            cancel: &self.cancel,
        };
        block_on(lts::run(&mut io, rates, config, record))
    }
}

/// [`TrainingIo`] over a sync `ScdcClient`, `FrlPhy`, `Clock` and `Delay`. Each operation
/// is the sync call itself, so its future is ready the first time it is polled.
struct SyncIo<'a, C, P, K, D, X> {
    scdc: &'a mut C,
    phy: &'a mut P,
    clock: &'a K,
    delay: &'a mut D,
    cancel: &'a X,
}

impl<C: ScdcClient, P: FrlPhy, K: Clock, D: Delay, X: Cancel> TrainingIo
    for SyncIo<'_, C, P, K, D, X>
{
    type ScdcError = C::Error;
    type PhyError = P::Error;

    async fn read_flt_ready(&mut self) -> Result<bool, C::Error> {
        self.scdc.read_flt_ready()
    }

    async fn read_update_flags(&mut self) -> Result<UpdateFlags, C::Error> {
        self.scdc.read_update_flags()
    }

    async fn clear_update_flags(&mut self, flags: ClearableUpdateFlags) -> Result<(), C::Error> {
        self.scdc.clear_update_flags(flags)
    }

    async fn read_ltp_requests(&mut self) -> Result<LtpRequests, C::Error> {
        self.scdc.read_ltp_requests()
    }

    async fn read_source_test_config(&mut self) -> Result<SourceTestConfig, C::Error> {
        self.scdc.read_source_test_config()
    }

    async fn write_config_0_defaults(&mut self) -> Result<(), C::Error> {
        self.scdc.write_config_0_defaults()
    }

    async fn write_frl_config(&mut self, config: FrlConfig) -> Result<(), C::Error> {
        self.scdc.write_frl_config(config)
    }

    async fn set_frl_rate(&mut self, rate: HdmiForumFrl) -> Result<(), P::Error> {
        self.phy.set_frl_rate(rate)
    }

    async fn send_ltp(&mut self, patterns: LanePatterns) -> Result<(), P::Error> {
        self.phy.send_ltp(patterns)
    }

    async fn set_frl_output(&mut self, output: FrlOutput) -> Result<(), P::Error> {
        self.phy.set_frl_output(output)
    }

    async fn adjust_equalization(&mut self, params: EqParams) -> Result<(), P::Error> {
        self.phy.adjust_equalization(params)
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    async fn delay(&mut self, duration: Duration) {
        self.delay.delay(duration);
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// Runs a future that never waits to completion, without an executor.
///
/// Over [`SyncIo`] every operation completes when first polled, so [`lts::run`] is ready
/// after one poll.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    ready(
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
    )
}

/// The output of a future polled once; a `Pending` here would be a bug in plumbob.
fn ready<T>(poll: Poll<T>) -> T {
    match poll {
        Poll::Ready(output) => output,
        Poll::Pending => unreachable!("plumbob's sync training waited on I/O"),
    }
}

#[cfg(test)]
mod sim;

#[cfg(test)]
mod tests;
