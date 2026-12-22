//! FRL link training state machine for HDMI 2.1.
//!
//! `plumbob` implements the Fixed Rate Link (FRL) training procedure defined in the
//! HDMI 2.1. It defines the [`ScdcClient`] interface its dependencies
//! must satisfy and exposes [`FrlTrainer`] as the central entry point.
//!
//! The state machine itself is [`lts::run`], a function returning a future that performs
//! no I/O of its own. [`FrlTrainer`] drives it synchronously, without an async runtime; `plumbob-async`
//! drives the same function asynchronously.
//!
//! # Features
//!
//! - **`alloc`** — enables `TrainingTrace`, `FrlTrainer::train_traced` and
//!   `FrlTrainer::train_at_rate_traced`.
//! - **`std`** — implies `alloc`; no additional API surface.

#![no_std]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod lts;
mod scdc;
mod trace;
mod training;
mod types;
mod warning;

pub use scdc::ScdcClient;
pub use training::{
    CancelPoint, ExitError, FallbackReason, FrlStartWait, FrlTrainer, OnFfeChange, TmdsExit,
    TrainingConfig, TrainingError, TrainingOutcome,
};
pub use types::{
    ClearableUpdateFlags, FfeLevels, FrlConfig, LtpReq, LtpRequests, SourceTestConfig, UpdateFlags,
};

/// The SCDC error classification the events carry, re-exported from `hdmi-hal`.
pub use hdmi_hal::ddc::{DdcError, DdcErrorKind};
pub use trace::{
    ExitStatus, MAX_EXIT_EVENTS, MAX_SINK_EVENTS_PER_PASS, MAX_SOURCE_TEST_EVENTS_PER_PASS,
    RateList, RefusalReason, TrainingEnd, TrainingEvent, TrainingEventKind, TrainingStep,
    max_events,
};

/// The FRL rate and the PHY interface `FrlTrainer` drives, re-exported from `display-types`
/// and `hdmi-hal` so that callers and PHY implementations use the same versions plumbob
/// does without depending on those crates themselves.
pub use display_types::cea861::hdmi_forum::HdmiForumFrl;
/// The cancel flag `FrlTrainer` reads, re-exported from `hdmi-hal`.
pub use hdmi_hal::cancel::{Cancel, NoCancel};
pub use hdmi_hal::phy::{
    EqParams, FrlOutput, FrlPhy, LaneEqParams, LanePatterns, LtpPattern, TxFfeLevel,
    TxFfeRestrictions,
};
/// The clock and delay `FrlTrainer` waits on, re-exported from `hdmi-hal`.
pub use hdmi_hal::time::{Clock, Delay, Timestamp};
#[cfg(feature = "alloc")]
pub use trace::TrainingTrace;
pub use warning::{MAX_WARNINGS, Trained, TrainingWarning};

// Compiles and runs the README's examples as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
