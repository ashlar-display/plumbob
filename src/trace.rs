use display_types::cea861::hdmi_forum::HdmiForumFrl;
use hdmi_hal::ddc::DdcErrorKind;
use hdmi_hal::time::Timestamp;

use crate::training::{CancelPoint, FallbackReason, TrainingConfig};
use crate::types::{FfeLevels, LtpRequests, SourceTestConfig};

#[cfg(feature = "alloc")]
use alloc::vec::Vec;

/// The most events of the sink's lane requests (`LtpRequested`, `UndefinedLtpRequest`)
/// recorded in one LTS:3 or LTS:P pass. Each is recorded only when its value changes; those
/// past this number are counted in [`EventsLeftOut`](TrainingEventKind::EventsLeftOut).
pub const MAX_SINK_EVENTS_PER_PASS: usize = 16;

/// The most `SourceTestConfigRead` events recorded in one LTS:3 or LTS:P pass, as
/// [`MAX_SINK_EVENTS_PER_PASS`] but counted apart: a sink whose requests fill that limit
/// cannot push out the `FLT_no_timeout` change that decides how the attempt ends.
pub const MAX_SOURCE_TEST_EVENTS_PER_PASS: usize = 4;

/// The most events [`exit_to_tmds`](crate::lts::exit_to_tmds) records: its start, one for
/// each of LTS:L's five steps that fails, and its result.
pub const MAX_EXIT_EVENTS: usize = 1 + LTS_L_STEPS + 1;

const LTS_L_STEPS: usize = 5;

/// The most events one call to `train` records, for `rates` rates and `max_retrains`
/// retrains ([`TrainingConfig::max_retrains`](crate::TrainingConfig::max_retrains)), so a
/// caller without `alloc` can size a buffer that drops nothing. Saturates at
/// `usize::MAX`.
pub const fn max_events(rates: usize, max_retrains: u32) -> usize {
    let retrains = max_retrains as usize;
    // Every TxFFE raise (`FfeRaised`), and under `OnFfeChange::Restart` a
    // `RateConfigured` with it.
    let raises = 4 * FfeLevels::MAX.value() as usize;
    // Per rate: `RateConfigured`, `RateLowered` or `RatesExhausted`, and the raises.
    let per_rate = 2 + 2 * raises;
    // Per pass, the kinds a sink drives.
    let sink_driven = MAX_SINK_EVENTS_PER_PASS + MAX_SOURCE_TEST_EVENTS_PER_PASS;
    // Per LTS:3 pass: those, `EventsLeftOut`, and `TrainingPassed` or a timeout.
    let per_lts_3 = sink_driven + 2;
    // Per LTS:P pass: as LTS:3, and `FrlStartWithRetrain`.
    let per_lts_p = sink_driven + 3;
    // `Started`, LTS:2's source test read and `FLT_ready`, the step that failed, LTS:L's
    // failed steps and result, and `Ended`.
    let once = 1 + 2 + 1 + (LTS_L_STEPS + 1) + 1;
    once.saturating_add(rates.saturating_mul(per_rate))
        .saturating_add(rates.saturating_add(retrains).saturating_mul(per_lts_3))
        .saturating_add(retrains.saturating_add(1).saturating_mul(per_lts_p))
}

/// The rates of a call, as [`Started`](TrainingEventKind::Started) holds them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RateList {
    /// The first `len` are the rates; the rest are `NotSupported`.
    rates: [HdmiForumFrl; Self::CAPACITY],
    len: usize,
}

impl RateList {
    /// The most rates a list holds: every FRL rate the four-bit `FRL_Rate` field can
    /// name.
    pub const CAPACITY: usize = 15;

    /// Of a list the procedure accepted, which is strictly descending, so it fits.
    pub(crate) fn new(rates: &[HdmiForumFrl]) -> Self {
        let mut list = Self {
            rates: [HdmiForumFrl::NotSupported; Self::CAPACITY],
            len: 0,
        };
        for (slot, &rate) in list.rates.iter_mut().zip(rates) {
            *slot = rate;
            list.len += 1;
        }
        list
    }

    /// The rates, in order.
    pub fn as_slice(&self) -> &[HdmiForumFrl] {
        &self.rates[..self.len]
    }
}

impl core::fmt::Debug for RateList {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.as_slice().fmt(f)
    }
}

/// One step or decision of a training attempt, stamped from the procedure's clock.
///
/// Events carry no error values, only their [`DdcErrorKind`] (SCDC) or the step that failed
/// (PHY): the values stay in the outcome and the error. So an event is `Copy` with no type
/// parameters. One call records at most [`max_events`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrainingEvent {
    /// When it happened.
    pub at: Timestamp,
    /// What happened.
    pub kind: TrainingEventKind,
}

impl TrainingEvent {
    /// An event of `kind` at `at`.
    #[must_use]
    pub const fn new(at: Timestamp, kind: TrainingEventKind) -> Self {
        Self { at, kind }
    }
}

/// What training did, decided or saw, in order from `Started` to `Ended`.
///
/// Poll counts are the reads made in the wait so far: including the one that saw the event
/// (`after_polls`), or all those made when its time ran out (`polls`). `clock_stalled` is
/// set when a wait ended because the clock stopped advancing
/// ([`MAX_READS_WITHOUT_PROGRESS`](crate::lts::MAX_READS_WITHOUT_PROGRESS)), not because
/// its time passed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingEventKind {
    /// An attempt started.
    #[non_exhaustive]
    Started {
        /// The configuration in force.
        config: TrainingConfig,
        /// The rates to try.
        rates: RateList,
    },
    /// The rate list cannot be trained over: nothing was done, and `Ended` follows with
    /// no `Started` before.
    #[non_exhaustive]
    Refused {
        /// What is wrong with the list.
        reason: RefusalReason,
    },
    /// The sink's `Source_Test_Configuration` was read and differs from the last value
    /// read, up to [`MAX_SOURCE_TEST_EVENTS_PER_PASS`] per pass.
    #[non_exhaustive]
    SourceTestConfigRead {
        /// The register as read: all six bits, including those plumbob does not act on.
        config: SourceTestConfig,
    },
    /// LTS:2: `FLT_ready` asserted.
    #[non_exhaustive]
    FltReady {
        /// Polls of `FLT_ready`, including the one that saw it.
        after_polls: u32,
    },
    /// LTS:2: `FLT_ready` did not assert.
    #[non_exhaustive]
    FltReadyTimeout {
        /// Polls made.
        polls: u32,
        /// Whether the clock stopped advancing.
        clock_stalled: bool,
    },
    /// `Config_1` written with this rate: in LTS:2, in LTS:4, and in LTS:3 on a TxFFE raise
    /// under [`OnFfeChange::Restart`](crate::OnFfeChange::Restart).
    #[non_exhaustive]
    RateConfigured {
        /// The FRL rate.
        rate: HdmiForumFrl,
        /// The FFE levels advertised, limited for the rate.
        ffe_levels: FfeLevels,
    },
    /// LTS:3: the sink posted requests that differ from those before them in this pass; an
    /// `FLT_update` that repeats them adds no event, and changes past
    /// [`MAX_SINK_EVENTS_PER_PASS`] are only counted. The requests that pass training are
    /// recorded as [`TrainingPassed`] instead.
    ///
    /// [`TrainingPassed`]: TrainingEventKind::TrainingPassed
    #[non_exhaustive]
    LtpRequested {
        /// The requests for all four lanes.
        requests: LtpRequests,
    },
    /// LTS:3: a lane's TxFFE level was raised in response to 0xE.
    #[non_exhaustive]
    FfeRaised {
        /// The lane (0–3).
        lane: u8,
        /// Its new TxFFE level.
        level: u8,
    },
    /// LTS:3: a lane requested a value HDMI 2.1 leaves undefined (0x9–0xD). A
    /// lane in use keeps its pattern and TxFFE level; lane 3 at a 3-lane rate is not in
    /// use, and its requests are not acted on whatever their value. Recorded when the
    /// lane's value changes, within the same limit as [`LtpRequested`].
    ///
    /// [`LtpRequested`]: TrainingEventKind::LtpRequested
    #[non_exhaustive]
    UndefinedLtpRequest {
        /// The lane (0–3).
        lane: u8,
        /// The value requested.
        value: u8,
        /// Whether the lane is in use at the current rate.
        in_use: bool,
    },
    /// LTS:3: all active lanes reported 0x0.
    #[non_exhaustive]
    TrainingPassed {
        /// Polls of `Update_0` in this pass through LTS:3, including the one that saw it.
        after_polls: u32,
    },
    /// LTS:4: the sink requested a lower rate; training continues at `to`.
    #[non_exhaustive]
    RateLowered {
        /// The rate the sink rejected.
        from: HdmiForumFrl,
        /// The next rate in the list.
        to: HdmiForumFrl,
    },
    /// LTS:4: the sink requested a lower rate than the last one in the list.
    RatesExhausted,
    /// LTS:3: training did not pass in time.
    #[non_exhaustive]
    TrainingTimeout {
        /// Polls made in this pass through LTS:3.
        polls: u32,
        /// Whether the clock stopped advancing.
        clock_stalled: bool,
    },
    /// LTS:P: the sink set `FRL_start` and `FLT_update` together. The retrain wins:
    /// `FRL_start` is cleared, and `RetrainRequested` (or `RetrainsExhausted`) follows.
    FrlStartWithRetrain,
    /// LTS:P: the sink requested retraining (`FLT_update`); training returns to LTS:3.
    RetrainRequested,
    /// LTS:P: the sink requested retraining once more after `max_retrains` retrains.
    #[non_exhaustive]
    RetrainsExhausted {
        /// Retrains made: `max_retrains`.
        retrains: u32,
    },
    /// LTS:P: `FRL_start` asserted. Training succeeded.
    #[non_exhaustive]
    FrlStart {
        /// Polls of `Update_0` in LTS:P, including the one that saw it.
        after_polls: u32,
    },
    /// LTS:P: `FRL_start` did not assert.
    #[non_exhaustive]
    FrlStartTimeout {
        /// Polls made.
        polls: u32,
        /// Whether the clock stopped advancing.
        clock_stalled: bool,
    },
    /// LTS:P: `FRL_start` did not assert and, under
    /// [`FrlStartWait::Proceed`](crate::FrlStartWait::Proceed), training succeeded without
    /// it.
    #[non_exhaustive]
    FrlStartNotSeen {
        /// Polls made.
        polls: u32,
    },
    /// LTS:2, LTS:3 or LTS:P: the sink sets `FLT_no_timeout` and the
    /// [`no_timeout_cap`](crate::TrainingConfig::no_timeout_cap) ran out. The
    /// attempt ends with `NoTimeoutHold`, leaving the link as it is. The state is the one
    /// the events before it lead into.
    #[non_exhaustive]
    NoTimeoutCapReached {
        /// Polls made in the state.
        polls: u32,
        /// Whether the clock stopped advancing.
        clock_stalled: bool,
    },
    /// Events of the kinds a sink drives were left out of the LTS:3 or LTS:P pass that
    /// just ended, past [`MAX_SINK_EVENTS_PER_PASS`] or
    /// [`MAX_SOURCE_TEST_EVENTS_PER_PASS`].
    #[non_exhaustive]
    EventsLeftOut {
        /// How many.
        count: u32,
    },
    /// An SCDC step failed.
    #[non_exhaustive]
    ScdcStepFailed {
        /// The step.
        step: TrainingStep,
        /// The error's kind; the error itself is in the outcome or the error.
        kind: DdcErrorKind,
        /// Whether it ends the attempt; `false` in LTS:L, which attempts every step.
        ends: bool,
    },
    /// A PHY step failed. The error is in the outcome or the error.
    #[non_exhaustive]
    PhyStepFailed {
        /// The step.
        step: TrainingStep,
        /// Whether it ends the attempt; `false` in LTS:L, which attempts every step.
        ends: bool,
    },
    /// LTS:L was asked for on its own, through `exit_to_tmds`.
    ExitStarted,
    /// LTS:L: FRL was turned off at both ends; the sink is back in TMDS.
    ExitedToTmds,
    /// LTS:L: a step failed. Every step was attempted; an end whose steps all succeeded
    /// has FRL off (the sink is then back in TMDS).
    #[non_exhaustive]
    ExitToTmdsFailed {
        /// An SCDC step (`Config_1`, `FLT_update`) failed.
        scdc: bool,
        /// A PHY step (patterns, rate) failed.
        phy: bool,
    },
    /// The attempt ended. The last event of every call to `train`.
    #[non_exhaustive]
    Ended {
        /// How it ended.
        end: TrainingEnd,
        /// What LTS:L did.
        exit: ExitStatus,
    },
}

/// How an attempt ended, without the error values.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingEnd {
    /// The link is ready at this rate.
    Success(HdmiForumFrl),
    /// No rate trained.
    Fallback(FallbackReason),
    /// Held under `FLT_no_timeout` at this rate.
    NoTimeoutHold(HdmiForumFrl),
    /// The cancel flag stopped it.
    Cancelled(CancelPoint),
    /// An SCDC step failed; `ScdcStepFailed` says which.
    ScdcError,
    /// A PHY step failed; `PhyStepFailed` says which.
    PhyError,
    /// The rate list was refused.
    Refused,
}

/// What LTS:L did at the end of an attempt, without the error values.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    /// The end does not call for it: success, a hold, or a refused list.
    NotRun,
    /// Turned off by the configuration, or a flag seen at entry.
    Skipped,
    /// Not run after an error, because the sink had set `FLT_no_timeout`.
    HeldUnderTest,
    /// Every step succeeded.
    Exited,
    /// A step failed.
    #[non_exhaustive]
    Failed {
        /// An SCDC step failed.
        scdc: bool,
        /// A PHY step failed.
        phy: bool,
    },
}

/// Why a rate list was refused.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    /// The list is empty.
    NoRates,
    /// The rate at `index` is `NotSupported` or not lower than the one before it.
    #[non_exhaustive]
    InvalidRates {
        /// Its position.
        index: usize,
        /// The rate.
        rate: HdmiForumFrl,
    },
}

/// An I/O step of training, as an event names it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingStep {
    /// Reading `FLT_ready`.
    ReadFltReady,
    /// Reading `Update_0`.
    ReadUpdateFlags,
    /// Clearing `Update_0` flags.
    ClearUpdateFlags,
    /// Reading the per-lane requests.
    ReadLtpRequests,
    /// Reading `Source_Test_Configuration`.
    ReadSourceTestConfig,
    /// Writing `Config_0`.
    WriteConfig0,
    /// Writing `Config_1`.
    WriteFrlConfig,
    /// Selecting the PHY's FRL rate.
    SetFrlRate,
    /// Driving training patterns.
    SendLtp,
    /// Selecting what the lanes send.
    SetFrlOutput,
    /// Applying TxFFE levels.
    AdjustEqualization,
}

/// The full record of a training attempt: the rates passed in, the configuration in
/// force (the time limits the events are read against) and the ordered events.
///
/// Requires the `alloc` feature.
#[cfg(feature = "alloc")]
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainingTrace {
    /// The rates passed in, in order.
    pub rates: Vec<HdmiForumFrl>,
    /// The configuration in force during the attempt.
    pub config: TrainingConfig,
    /// The events, in order from LTS:2 to the terminal state.
    pub events: Vec<TrainingEvent>,
}

#[cfg(feature = "alloc")]
impl TrainingTrace {
    /// Constructs a `TrainingTrace` from its parts.
    ///
    /// This constructor exists so that companion crates (such as `plumbob-async`) can
    /// produce a `TrainingTrace` despite the struct being `#[non_exhaustive]`.
    pub fn new(
        rates: Vec<HdmiForumFrl>,
        config: TrainingConfig,
        events: Vec<TrainingEvent>,
    ) -> Self {
        Self {
            rates,
            config,
            events,
        }
    }
}
