use display_types::cea861::hdmi_forum::HdmiForumFrl;

use crate::types::{FfeLevels, LtpRequests, SourceTestConfig};

#[cfg(feature = "alloc")]
use crate::training::TrainingConfig;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;

/// A single event in a training attempt, in order from LTS:2 to the terminal state.
///
/// Poll counts are the reads made in the wait so far: including the one that saw the event
/// (`after_polls`), or all those made when its time ran out (`polls`). `clock_stalled` is
/// set when a wait ended because the clock stopped advancing
/// ([`MAX_READS_WITHOUT_PROGRESS`](crate::lts::MAX_READS_WITHOUT_PROGRESS)), not because
/// its time passed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingEvent {
    /// The sink's `Source_Test_Configuration` was read (LTS:2 or LTS:3).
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
    /// LTS:3: the sink posted new requests (one event per `FLT_update`, not per poll).
    /// The requests that pass training are recorded as [`TrainingPassed`] instead.
    ///
    /// [`TrainingPassed`]: TrainingEvent::TrainingPassed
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
    /// use, and its requests are not acted on whatever their value.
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
        /// Whether the clock stopped advancing.
        clock_stalled: bool,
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
}

/// The full record of a training attempt: the rates passed in, the configuration in
/// force (so poll counts can be read against their limits) and the ordered events.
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
