# Architecture

## Role

`plumbob` implements the Fixed Rate Link (FRL) training state machine defined in the HDMI
2.1. It defines the interface its dependencies must satisfy rather than
depending on any specific SCDC implementation. It is meant to be replaceable in the same
way: the link orchestrator above it (not yet built) will define the interface it needs from
link training and implement it for plumbob, so that another trainer can take plumbob's
place.

Training establishes actual link capability, not just theoretical negotiation. A
`NegotiatedConfig` from concordance identifies what the hardware should support; link
training determines what it actually achieves. The caller supplies the rates to try, in
order; plumbob steps down through them when the sink asks for a lower rate. The caller is
responsible for deciding what to do with a `FallbackRequired` outcome — whether to retry
with other rates, fall back to TMDS, or surface the failure.

plumbob is usable as a standalone crate without the broader concordance/piaf stack. A
firmware image, an embedded hardware vendor's SDK, or a kernel driver can depend directly
on plumbob, supply their own `ScdcClient` and `FrlPhy` implementations, and call
`train` or `train_at_rate` without any negotiation layer above it. The concordance integration is one
deployment model, not a requirement.

---

## Scope

plumbob covers:

- the FRL link training state machine: LTS:2 → LTS:3 → LTS:P, with LTS:4 (lower rate)
  on the sink's request and LTS:L (exit to TMDS) on failure, as HDMI 2.1 defines them,
- `ScdcClient`: the typed SCDC interface trait, defined here and implemented by SCDC crates,
- `FrlTrainer<C, P, K, D, X>`: the central type, owning an `ScdcClient`, a PHY, a clock, a
  delay and a cancel flag,
- `lts`: the state machine as one I/O-free function returning a future (`lts::run`) over
  the `TrainingIo` trait, which `FrlTrainer` drives synchronously and `plumbob-async`
  asynchronously,
- `TrainingOutcome`: the result of a training attempt (`Success`, `FallbackRequired` with
  a `FallbackReason`, `NoTimeoutHold` under compliance test, or `Cancelled`),
- `TrainingConfig`: per-attempt configuration (maximum FFE level, time limits),
- `TrainingEvent`: what an attempt did, stamped, as it happens or as a trace,
- `TrainingError`: hard SCDC or PHY failures with what LTS:L did afterwards (`TmdsExit`),
  a fallback whose LTS:L failed (`ExitFailed`), or a rate list the procedure cannot run
  (`InvalidRates`, `NoRates`),
- owned protocol types: `LtpReq`, `LtpRequests`, `FfeLevels`, `FrlConfig`,
  `UpdateFlags`, `SourceTestConfig`,
- simulation support: the training procedure is fully exercisable without real hardware
  by using simulated implementations of `ScdcClient` and `FrlPhy`.

The following are out of scope:

- **Rate fallback policy** — the caller decides which rates to try and in what order (for
  example from concordance's ranking, keeping only rates the chosen mode still fits in).
  plumbob walks that list when the sink requests a lower rate, and does not maintain a
  rate table of its own. Timeouts end the attempt; they do not step down.
- **SCDC register decoding** — plumbob reads typed values from `ScdcClient` and does not
  decode raw register bytes or know SCDC register addresses.
- **PHY vendor sequences** — plumbob calls `FrlPhy` methods; the register sequences
  for lane reconfiguration are in platform PHY backends.
- **Time** — plumbob has no clock of its own. The caller supplies hdmi-hal's `Clock` and
  `Delay`, and plumbob runs the polling loops and their limits over them. `FrlTrainer`
  blocks until training ends; `plumbob-async` drives the same state machine on the
  caller's executor.
- **TMDS link setup** — plumbob handles FRL training only. Its part ends at LTS:L, which
  turns FRL off at both ends: the PHY through `set_frl_rate(NotSupported)`, which enters no
  other mode, and the sink through `Config_1` with FRL off, which returns it to TMDS.
  Entering TMDS at the source and setting up the TMDS link — the character rate, the clock
  ratio, scrambling — is the TMDS bring-up's (`spiritlevel`, over hdmi-hal's `TmdsPhy`),
  outside plumbob.
- **CED-driven equalization** — equalization during training follows the sink's FFE
  change requests (0xE). Using CED counters to tune equalization beyond that is not part
  of the training procedure and is left to the caller.

---

## Dependencies

```
display-types  ─┐
hdmi-hal       ─┴─►  plumbob  ◄─  culvert (implements ScdcClient, feature-gated)
                               ◄─  link orchestrator (planned: its own trait, implemented for plumbob)
```

- `hdmi-hal` — `FrlPhy`, `LanePatterns`, `LtpPattern`, `FrlOutput`, `EqParams`,
  `LaneEqParams`, `TxFfeLevel`; `Clock`, `Delay`, `Timestamp`, `Cancel`; `DdcError`
- `display-types` — `HdmiForumFrl`

plumbob does not depend on `culvert`. The relationship runs the other way: culvert
implements `plumbob::ScdcClient` for `Scdc<T>`, gated behind a `plumbob` cargo feature.
Any crate that implements `ScdcClient` can be used in place of culvert.

plumbob will not depend on the link orchestrator either. The orchestrator, which is not yet
built, will define the trait it drives link training through and implement it for plumbob
in its own crate, behind a feature, so that any crate implementing that trait can be used in
place of plumbob.

plumbob does not depend on `concordance` or `piaf`. It receives a target FRL rate from
the caller and trains at that rate.

---

## Training Procedure (HDMI 2.1 link training states)

The waits of LTS:2, LTS:3 and LTS:P work the same way: read at once; then, until the limit,
delay the shorter of `TrainingConfig::poll_interval` and the time left, and read again.
Whether the limit has passed is sampled before each read, so one read is always made at or
after it, however long the caller was preempted, and it is the last. A limited wait also
ends after `lts::MAX_READS_WITHOUT_PROGRESS` (1000) reads in a row over which the clock did
not advance, so a stopped clock cannot hang training; its timeout event says so
(`clock_stalled`). The `Clock` must therefore tick at least once in that many reads: a tick
shorter than 1000 times the poll interval plus one read, 2 s at the default interval. With
a zero interval and a fast SCDC client, a coarse clock ends a wait long before its limit;
that is a failure, never `FrlStartWait::Proceed`'s success. See also "Stopping early" below.

`train` runs the source side of FRL link training over a caller-supplied list of rates, in
order, and returns when it reaches a terminal state; `train_at_rate` is the same with a
single rate. The list must be one the procedure can run: LTS:4 is a step down, so every
rate must be strictly lower than the one before it, and `NotSupported` is not an FRL
rate. Any other list is rejected with `TrainingError::InvalidRates { index, rate }`
before any SCDC or PHY operation — the standard decides this, not the caller, and
running a list LTS:4 cannot follow would invent behaviour. An empty list has nothing to
train at and is rejected the same way, as `TrainingError::NoRates`; a caller with no FRL
rate to try (a sink without FRL) does not train, and calls `exit_to_tmds` if an earlier
FRL link must come down. So every `FallbackRequired` follows training, and turns FRL off
at both ends. Which valid rates to try remains the caller's choice. The sequence follows the link training states (LTS) of the
HDMI 2.1 procedure as implemented by open-source HDMI 2.1 transmitters: the
AMD/Xilinx `v_hdmitx1` driver (`xv_hdmitx1_frl.c`) and the Intel `xe` FRL series
(`intel_hdmi_train_lanes`). LTS:1 (reading the sink's EDID and SCDC capability) is the
caller's job; training starts at LTS:2.

The number of active lanes follows from the rate: 3 for `Rate3Gbps3Lanes` and
`Rate6Gbps3Lanes`, 4 otherwise. In 3-lane mode lane 3 is ignored everywhere below.

### LTS:2 — Prepare

1. Read `SourceTestConfig`, and clear `UpdateFlags::source_test_update` if it is set.
   `flt_no_timeout` (compliance testing) replaces the time limits of LTS:2, LTS:3 and LTS:P
   with `TrainingConfig::no_timeout_cap` (see below). The TxFFE bits become the
   `TxFfeRestrictions` sent with every `adjust_equalization` of the attempt. The configuration is read on
   every attempt, not only when the update flag is set: a tester sets `FLT_no_timeout`
   and leaves it, while the flag is cleared by the first attempt that sees it. The Xilinx
   and AMD drivers read it unconditionally too. In LTS:3 it is re-read when the flag is
   raised. It is not re-read while step 2 polls `FLT_ready`, where the Xilinx driver
   re-reads it on every 5 ms tick: a tester who sets it during that wait is seen from the
   next attempt, or in LTS:3 if `FLT_ready` arrives in time.
2. Poll `FLT_ready` (`ScdcClient::read_flt_ready`) until the sink asserts it. If it
   does not within `TrainingConfig::flt_ready_timeout` (`None`: no limit), go to LTS:L and return
   `FallbackRequired { reason: FltReadyTimeout }` — or, under `FLT_no_timeout`, hold the
   link (see below).
3. Clear `FLT_update`.
4. Configure the PHY for the rate (`set_frl_rate`). Any bring-up the transmitter needs —
   the Xilinx transmitter, for example, holds a Nyquist clock pattern until its link is
   up — is the PHY's, inside `set_frl_rate`: only the PHY knows when its link is ready.
   The AMD and Intel drivers send no pattern here. Then reset every lane's TxFFE level to
   0 (`adjust_equalization`): after the rate change, so a PHY that resets its lanes when
   the rate changes still ends up with the levels plumbob's lane model holds.
5. Send no pattern on any lane and gap characters only (`set_frl_output(GapOnly)`). LTS:3
   starts from this state.
6. Write `Config_0` (no read requests, `FLT_no_retrain` clear) and `Config_1` (the first
   rate in the list, and the highest TxFFE level: `TrainingConfig::ffe_levels`, limited to
   the maximum for that rate).

### LTS:3 — Train

plumbob keeps the current pattern and TxFFE level of every lane, and that state is
always what the PHY was last told: LTS:2 leaves every lane with no pattern and TxFFE level
0, LTS:P stops the patterns (keeping the levels), and LTS:4 resets both. Repeat for at most
`TrainingConfig::ltp_timeout` from entering LTS:3:

1. Read `UpdateFlags`. If `source_test_update` is set, re-read `SourceTestConfig` and
   clear the flag, whether or not `flt_update` is set; if its TxFFE bits changed, call
   `adjust_equalization` at once with the levels the lanes have and the new restrictions.
   A change to `flt_no_timeout` takes effect on the wait's limit at once, over the same
   start time.
2. If `flt_update` is not set, poll again.
3. Read the per-lane requests (`LtpRequests`) and act on the active lanes:
   - **all 0x0** — training passed: go to LTS:P.
   - **all 0xF** — the sink requests a lower rate: go to LTS:4. Only 0xF on every active
     lane lowers the rate, as in the Xilinx driver and the Intel series; a 0xF on some
     lanes but not all keeps those lanes' state, like 0x0. The AMD driver lowers the rate
     on 0xF from any single lane.
   - otherwise, per lane, update the lane's state:
     - **0x1, 0x2, 0x4–0x8** — that lane's pattern becomes the requested one.
     - **0x3** (Nyquist clock) — becomes the lane's pattern only when `flt_no_timeout` is
       set. Otherwise the lane keeps its previous pattern and the other lanes are acted
       on, as the Xilinx driver does for LTP3. The AMD
       driver differs: a 0x3 on any lane makes it skip the whole request set and wait
       for the next `FLT_update`.
     - **0xE** — the lane's TxFFE level rises by one, up to the advertised maximum, and is
       held at the maximum if the sink keeps asking (the Intel series does this; the
       Xilinx driver wraps to 0 instead).
     - **0x0** — the lane keeps its pattern and level.
     - **0x9–0xD** (undefined, `LtpReq::Reserved`) — the lane keeps its pattern and
       level, and the trace records `UndefinedLtpRequest`; the result carries a
       `TrainingWarning`. The Xilinx driver ignores these values the same way; the Intel
       series rebuilds every lane's pattern on each request, so there a lane with an
       undefined value gets no pattern. An undefined value on one lane does not stop the
       others from training, and on lane 3 at a 3-lane rate it is not looked at, like any
       lane-3 request there.

     Then send the full per-lane pattern set to the PHY (`send_ltp`) and, if any TxFFE
     level changed, the per-lane levels (`adjust_equalization`). The PHY applies exactly
     what it is given; plumbob holds the state, and the state never differs from what the
     PHY was last told — so plumbob never sends a pattern no request and no state of its
     own accounts for.
   With `TrainingConfig::on_ffe_change` set to `OnFfeChange::Restart`, a round that raised
   a level writes `Config_1` again after the PHY has the levels, and LTS:3's time starts
   again. The HiSilicon SDK starts training again here, with a new wait; writing `Config_1`
   to do it is plumbob's choice, as what that SDK's training engine writes is not visible.
   By default the time runs on, as in the AMD, Intel,
   Xilinx and Amlogic drivers.
4. Clear `FLT_update` so the sink can post its next request.

If training has not passed within the time limit, go to LTS:L and return
`FallbackRequired { reason: TrainingTimeout }` — or, under `FLT_no_timeout`, hold the link
(see below). A timeout does not step down: only the sink's request does.

### LTS:P — Pass

1. Stop the training patterns (no pattern on any lane) and send gap characters only
   (`set_frl_output(GapOnly)`). Clear `FLT_update`.
2. Poll `UpdateFlags`, for at most the time `TrainingConfig::frl_start` gives:
   - **`source_test_update`** is handled as in LTS:3, before anything else, so `Success`
     is never returned with the PHY on restrictions the tester has replaced.
   - **`flt_update`** is checked next. If `frl_start` is set as well, the retrain wins,
     as in the Xilinx driver: `frl_start` is cleared (so it cannot end the next LTS:P
     early) and `FrlStartWithRetrain` is recorded; then the retrain below. Starting video
     on a link the sink has asked to retrain would only have to be undone. The AMD driver
     passes and retrains later; the Intel series clears both and passes, discarding the
     sink's request.
   - **`frl_start`** — clear it and return `Success`. The caller starts video
     (`set_frl_output(Active)`) on the PHY, through `FrlTrainer::phy_mut` or after
     `into_parts`.
   - **`flt_update`** — the sink requests retraining: go back to LTS:3, at most
     `TrainingConfig::max_retrains` times per `train` call. LTS:3 resumes from the state
     LTS:P left: no pattern on any lane, the TxFFE levels as they were, with its whole time
     again; levels are reset only in LTS:2 and LTS:4. The Xilinx driver does the same: it
     clears the patterns on entering LTS:P and again on the retrain, and keeps its TxFFE
     adjustments. The next request after that goes to LTS:L and returns
     `FallbackRequired { reason: RetrainsExhausted }`, so the LTS:P ↔ LTS:3 cycle always
     ends. The drivers differ on retraining: the Xilinx driver returns to LTS:3 without a
     limit (its state machine is timer-driven, not blocking); the AMD driver's LTS:P clears
     `FLT_update` and stops waiting, and a retrain request reaches it later through its
     link-status check, which reruns the whole procedure; the Intel series falls back to
     TMDS on the first request. `max_retrains: 0` gives the Intel series' fallback, except
     when `FRL_start` is set as well: Intel then clears both and passes, while plumbob
     clears `FRL_start` and falls back.
3. If neither arrives within the limit, what happens is `frl_start`'s:
   - **`Fail(limit)`** (the default, 200 ms) — go to LTS:L and return
     `FallbackRequired { reason: FrlStartTimeout }`, as the Intel series and the HiSilicon
     SDK fail.
   - **`Proceed(limit)`** — return `Success` with a `FrlStartNotSeen` warning, as the AMD
     driver goes on to send video. A wait ended by a clock that did not advance falls back
     instead.
   - **`Unlimited`** — never expires, as the Xilinx driver waits on.

   Under `FLT_no_timeout` the link is held instead (see below), with any of the three.

### `FLT_no_timeout` — holding the link

When the sink sets `FLT_no_timeout` it is under compliance test, and the test equipment
controls the link. The LTS:2, LTS:3 and LTS:P limits, unlimited ones included, are then
replaced by `TrainingConfig::no_timeout_cap`, and when that runs out plumbob does not fall back:
it records `NoTimeoutCapReached` and returns `TrainingOutcome::NoTimeoutHold { rate }`
with **no LTS:L**, leaving the link as it is (in LTS:3 or LTS:P the PHY and `Config_1`
stay at `rate`; in LTS:2 nothing has been configured yet). No surveyed driver leaves FRL on
its own timer under `FLT_no_timeout`: the Xilinx driver has no limit there, the Amlogic
driver none in LTS:3, and the AMD driver skips LTS:3 and the `FRL_start` wait. plumbob
keeps a cap so that `train` always returns, and reports the truth rather than success; the
caller decides whether to keep the link up for the test, train again, or call
`exit_to_tmds`.

One bound still falls back under `FLT_no_timeout`: a sink that keeps requesting
retraining past `max_retrains` ends the attempt with `RetrainsExhausted` and LTS:L, as
it does without the flag. This is deliberate. The cap is a source-side timer, which a
test must be able to suspend; the retrain bound is not a timer but the guarantee that the
LTS:P ↔ LTS:3 cycle ends. A sink that requests retraining without end is stuck, or its
`FLT_update` is never cleared — the failure that made the bound necessary — and holding
such a link would hide that. A test that needs more retrains raises `max_retrains`.

After `Success` the sink can still request retraining during active video by setting
`FLT_update`; plumbob does not watch for it. The caller polls `Update_0` (the Xilinx
driver checks every 250 ms) and calls `train` again when it is set.

### LTS:4 — Lower rate

1. Stop the training patterns.
2. Take the next rate from the list. If there is none, go to LTS:L and return
   `FallbackRequired { reason: RatesExhausted }`.
3. Finish as LTS:2 does (steps 3–6) at the new rate: clear `FLT_update`, configure the PHY
   for the rate, then reset every lane's TxFFE level to 0 and send the lane model's
   patterns (none) and gap characters only — after the rate change, which may have reset
   the lanes or left a bring-up pattern running — and write `Config_0` and `Config_1`
   with the new rate (and the FFE maximum for it). The Xilinx driver does the same: its
   LTS:4 goes on through the initialisation of its LTS:2 (patterns cleared, gap
   characters only, `Config_0` written). `FLT_update` is cleared before `Config_1` is
   written, so the clear cannot remove the sink's first request at the new rate.
4. Continue in LTS:3 at the new rate, with its whole time again. The sink stays in FRL
   throughout; `FLT_ready` is not awaited again.

### LTS:L — Exit to TMDS

Before returning `FallbackRequired`, plumbob leaves both ends in a defined state: it stops
the training patterns, turns the PHY's FRL off (`set_frl_rate(NotSupported)`, which enters
no other mode: entering TMDS is the TMDS bring-up's, through hdmi-hal's `TmdsPhy`), writes
`Config_1` with `HdmiForumFrl::NotSupported` (FRL off) and clears `FLT_update` if it is
set. A failed attempt never leaves the sink configured for an FRL rate the source is not
driving. Every step is attempted even if an earlier one fails, so a PHY error cannot keep
the sink in FRL, nor an SCDC error the PHY.

LTS:L also follows an SCDC or PHY error, wherever it happens: the standard's exit from a
failed attempt applies whatever made it fail. The error is returned as
`TrainingError::Scdc` or `TrainingError::Phy`, with `exit: TmdsExit` saying what LTS:L
did — `Exited`, or `Failed` with an `ExitError`: the first error of each end whose steps
failed (an end without one has FRL off). If LTS:L fails after a fallback, `train` returns
`TrainingError::ExitFailed` with the fallback reason and the `ExitError` instead of
`FallbackRequired`. The trace records each step that failed, then `ExitedToTmds` or
`ExitToTmdsFailed`.

`TrainingConfig::exit_to_tmds_on_error` (default `true`) turns the exit after an error
off, for callers that want the sink and PHY as the error left them — a validation tool
reading the sink's registers, for example. The error then reports `TmdsExit::Skipped`.

While the sink sets `FLT_no_timeout`, an error does not lead to LTS:L either: the test
equipment is in control, and the source does not leave FRL on its own, as when the
cap runs out (`NoTimeoutHold`, below). One NACK must not end a compliance run; the
Xilinx driver retries a failed read on its next tick and never leaves. The error reports
`TmdsExit::HeldUnderTest`, and the caller decides whether to call `exit_to_tmds`. The
flag is the one last read, as for the time limits: an error after the tester cleared it
exits as usual.

LTS:L is also available on its own, as `FrlTrainer::exit_to_tmds` (and
`lts::exit_to_tmds` for other drivers): a link that trained has to come down again when
the display is disabled or unplugged, or before a mode change, and a caller that turned
`exit_to_tmds_on_error` off, or whose link was held under test, decides when to leave FRL. It can be called in any state and
returns `Result<(), ExitError>`; `exit_to_tmds_with_events` also reports its steps.

### Stopping early

The trainer takes a cancel flag, hdmi-hal's `Cancel` (`FrlTrainer::with_cancel`; `NoCancel`
unless given). It is read at entry, before each read of a wait and before each rate is
configured, never inside LTS:L, and plumbob never clears it. A read already made is acted
on, so an attempt that has seen `FRL_start` succeeds. `train` then returns
`Ok` with `TrainingOutcome::Cancelled { at, exit }`: `at` says where the flag was seen, and
`exit` what LTS:L did. A cancel is never a `TrainingError`; on an unplugged sink LTS:L's
writes fail and `exit` is `TmdsExit::Failed`.

An operation that fails as the flag is set, such as a read cut off by the unplug the flag
reports, is part of the stop: the outcome is `Cancelled` at
`CancelPoint::FailedOperation`, and the failed step is in the events. LTS:L then follows
the cancel settings below, not `exit_to_tmds_on_error` or the `FLT_no_timeout` hold. So
does a fallback whose LTS:L fails with the flag set; LTS:L has run, and is not repeated.

- At entry nothing is done, LTS:L included (`TmdsExit::Skipped`).
- Elsewhere LTS:L follows, under `FLT_no_timeout` too: the stop is the caller's own, and
  the surveyed drivers that write anything at teardown (AMD, Intel, Xilinx, Amlogic) write
  `Config_1` with FRL off with or without the flag.
  `TrainingConfig::exit_to_tmds_on_cancel: false` leaves both ends as they are.

A wall-clock deadline is a `Cancel` implementation over a clock.

---

## Key Types

### Owned protocol types

These types are defined in plumbob because they are the vocabulary of the `ScdcClient`
interface and the training state machine. SCDC implementations convert to them; the
training state machine uses them directly.

```rust
/// Link training pattern requested by the sink for one lane (4-bit field).
#[non_exhaustive]
pub enum LtpReq {
    None,           // 0x0: lane trained
    AllOnes,        // 0x1
    AllZeros,       // 0x2
    NyquistClock,   // 0x3
    DdeCompliance,  // 0x4
    Lfsr0,          // 0x5
    Lfsr1,          // 0x6
    Lfsr2,          // 0x7
    Lfsr3,          // 0x8
    FfeChange,      // 0xE: raise this lane's TxFFE level
    RateChange,     // 0xF: drop the FRL rate
    Reserved(u8),   // 0x9–0xD: undefined by HDMI 2.1
}
// `LtpReq::value()` returns the 4-bit value.

/// Requests for all four lanes (`new`); lane 3 is ignored in 3-lane FRL.
pub struct LtpRequests { pub lane0: LtpReq, pub lane1: LtpReq, pub lane2: LtpReq, pub lane3: LtpReq }

/// Highest TxFFE level index the source supports (0–7; at most 3 up to 12 Gbps).
pub struct FfeLevels(u8);

/// Written to Config_1 (`new`).
pub struct FrlConfig { pub frl_rate: HdmiForumFrl, pub ffe_levels: FfeLevels }

/// Update_0, all seven flags in bit order (`new`); `clearable()` drops RR_Test.
pub struct UpdateFlags {
    pub status_update: bool, pub ced_update: bool, pub rr_test: bool,
    pub source_test_update: bool, pub frl_start: bool, pub flt_update: bool,
    pub rsed_update: bool,
}

/// The Update_0 flags a source may clear: every flag but RR_Test.
pub struct ClearableUpdateFlags { /* the six flags above other than rr_test */ }

/// Source_Test_Configuration, all six bits in bit order (`new`).
pub struct SourceTestConfig {
    pub txffe_pre_shoot_only: bool, pub txffe_de_emphasis_only: bool, pub txffe_no_ffe: bool,
    pub flt_no_timeout: bool, pub dsc_frl_max: bool, pub frl_max: bool,
}
```

### `ScdcClient`

The typed SCDC interface required by the training state machine, one method per register
operation it performs. Defined here so the state machine has no dependency on any specific
SCDC implementation.

```rust
pub trait ScdcClient {
    type Error: DdcError;

    /// Status_Flags_0 bit 6.
    fn read_flt_ready(&mut self) -> Result<bool, Self::Error>;
    /// Update_0, all seven flags.
    fn read_update_flags(&mut self) -> Result<UpdateFlags, Self::Error>;
    /// Write-1-to-clear the given Update_0 flags; plumbob passes only those it acts on.
    fn clear_update_flags(&mut self, flags: ClearableUpdateFlags) -> Result<(), Self::Error>;
    /// Status_Flags_1/2: the per-lane requests.
    fn read_ltp_requests(&mut self) -> Result<LtpRequests, Self::Error>;
    /// Source_Test_Configuration (0x35).
    fn read_source_test_config(&mut self) -> Result<SourceTestConfig, Self::Error>;
    /// Config_0: read requests disabled, FLT_no_retrain clear.
    fn write_config_0_defaults(&mut self) -> Result<(), Self::Error>;
    /// Config_1: FRL rate and FFE levels.
    fn write_frl_config(&mut self, config: FrlConfig) -> Result<(), Self::Error>;
}
```

culvert implements this for `Scdc<T>` behind its `plumbob` feature; each method maps to
one culvert method. A simulated implementation for testing needs only a register array.

### Training types

```rust
/// The outcome of an attempt with the warnings it produced.
#[non_exhaustive]
pub struct Trained<ScdcErr, PhyErr> {
    pub outcome: TrainingOutcome<ScdcErr, PhyErr>,
    // private: a `Vec` with alloc, `MAX_WARNINGS` inline slots without
}

impl<ScdcErr, PhyErr> Trained<ScdcErr, PhyErr> {
    pub fn warnings(&self) -> &[TrainingWarning];
    pub fn iter_warnings(&self) -> impl Iterator<Item = &TrainingWarning>;
}

/// A non-fatal anomaly; repeats are merged.
#[non_exhaustive]
pub enum TrainingWarning {
    /// A lane requested an undefined value (0x9–0xD): `count` times, the last `value`.
    UndefinedLtpRequest { lane: u8, value: u8, count: u32, in_use: bool },
    /// The sink never set FRL_start; `FrlStartWait::Proceed` succeeded without it.
    FrlStartNotSeen,
}

#[non_exhaustive]
pub enum TrainingOutcome<ScdcErr, PhyErr> {
    /// Training passed and the sink set FRL_start. The link is ready at this rate.
    Success { achieved_rate: HdmiForumFrl },
    /// Training did not succeed at any of the rates; the sink is back in TMDS.
    FallbackRequired { reason: FallbackReason },
    /// FLT_no_timeout: the cap ran out; the link is left as it is, at `rate`.
    NoTimeoutHold { rate: HdmiForumFrl },
    /// The cancel flag stopped the attempt.
    Cancelled { at: CancelPoint, exit: TmdsExit<ScdcErr, PhyErr> },
}

#[non_exhaustive]
pub enum FallbackReason {
    /// LTS:2: FLT_ready did not assert in time.
    FltReadyTimeout,
    /// LTS:3: the lanes did not pass in time.
    TrainingTimeout,
    /// LTS:P: FRL_start did not assert in time.
    FrlStartTimeout,
    /// LTS:4: the sink requested a lower rate than the last one in the list.
    RatesExhausted,
    /// LTS:P: the sink requested retraining after max_retrains retrains.
    RetrainsExhausted,
}

#[non_exhaustive]
#[derive(Clone, Copy)]
pub struct TrainingConfig {
    /// Highest TxFFE level the source supports, written to Config_1. Default 3.
    pub ffe_levels: FfeLevels,
    /// LTS:2's wait for FLT_ready; `None` waits without limit. Default 300 ms.
    pub flt_ready_timeout: Option<Duration>,
    /// LTS:3's time, from its entry. Default 200 ms.
    pub ltp_timeout: Duration,
    /// LTS:P's wait for FRL_start. Default `Fail(200 ms)`.
    pub frl_start: FrlStartWait,   // Fail(Duration) | Proceed(Duration) | Unlimited
    /// The limit of all three while the sink sets FLT_no_timeout. Default 1 s.
    pub no_timeout_cap: Duration,
    /// Between two reads of a wait; zero reads back to back. Default 2 ms.
    pub poll_interval: Duration,
    /// Whether a TxFFE raise restarts LTS:3's time. Default `Continue`.
    pub on_ffe_change: OnFfeChange,   // Continue | Restart
    /// Returns from LTS:P to LTS:3 allowed per train call. Default 3.
    pub max_retrains: u32,
    /// Whether an SCDC or PHY error is followed by LTS:L. Default true.
    pub exit_to_tmds_on_error: bool,
    /// Whether a cancel is followed by LTS:L. Default true.
    pub exit_to_tmds_on_cancel: bool,
}
```

Where the defaults come from:

The timing defaults come from a survey of the AMD, Intel, Xilinx, Amlogic and HiSilicon
sources (`reviews/frl-timing-refsurvey-2026-12` in the `stack` repository). Where they
differ, the value is a choice.

- **`flt_ready_timeout`, 300 ms**, chosen to cover every surveyed limit: the Xilinx driver
  waits 100 ms, the AMD driver 220 ms, the Intel series 250 ms, the HiSilicon SDK about
  300 ms. The Amlogic driver has no limit (`None`).
- **`ltp_timeout`, 200 ms**, is the Xilinx, Intel, Amlogic and HiSilicon limit; the AMD
  driver allows 220 ms, and 320 ms at 16 Gbps and above.
- **`frl_start`, fail after 200 ms**: the AMD and Intel drivers wait 200 ms, the HiSilicon
  SDK about 300 ms, the Amlogic driver 333 ms and then goes on waiting, and the Xilinx
  driver has no limit.
- **`poll_interval`, 2 ms**: the AMD, Xilinx and Intel drivers read LTS:3 and LTS:P every
  2 ms or less. For LTS:2 the sources range from 1 to 40 ms.
- **`no_timeout_cap`, 1 s**, is plumbob's own choice: no surveyed driver has a cap.
- **`ffe_levels`, 3**, is the number the AMD and Intel drivers advertise, limited to the
  rate's maximum (3 up to 12 Gbps). With 0 the sink could request no TxFFE raises, and
  every 0xE would be ignored; a PHY that cannot apply TxFFE sets it to 0 explicitly.
- **`max_retrains`, 3**, is the number of retries the AMD driver allows a failed
  procedure (up to four runs), applied here to retrains.

```rust
impl<C: ScdcClient, P: FrlPhy, K: Clock, D: Delay, X: Cancel> FrlTrainer<C, P, K, D, X> {
    /// Train over `rates` in order, stepping down when the sink requests it.
    pub fn train(&mut self, rates: &[HdmiForumFrl], config: &TrainingConfig)
        -> Result<Trained<..>, TrainingError<..>>;
    /// `train(&[rate], config)`.
    pub fn train_at_rate(&mut self, rate: HdmiForumFrl, config: &TrainingConfig)
        -> Result<Trained<..>, TrainingError<..>>;
    /// `train` and `train_at_rate`, also returning a `TrainingTrace` (alloc), whatever
    /// the result.
    pub fn train_traced(&mut self, rates: &[HdmiForumFrl], config: &TrainingConfig)
        -> (Result<Trained<..>, TrainingError<..>>, TrainingTrace);
    pub fn train_at_rate_traced(&mut self, rate: HdmiForumFrl, config: &TrainingConfig)
        -> (Result<Trained<..>, TrainingError<..>>, TrainingTrace);
    /// `train`, calling `record` with each event as it occurs; no allocator needed.
    pub fn train_with_events<F: FnMut(TrainingEvent)>(&mut self, rates: &[HdmiForumFrl],
        config: &TrainingConfig, record: &mut F)
        -> Result<Trained<..>, TrainingError<..>>;
    /// LTS:L on demand: turn FRL off at both ends; the sink is back in TMDS.
    pub fn exit_to_tmds(&mut self) -> Result<(), ExitError<C::Error, P::Error>>;
    pub fn exit_to_tmds_with_events<F: FnMut(TrainingEvent)>(&mut self, record: &mut F)
        -> Result<(), ExitError<C::Error, P::Error>>;
    // `new(scdc, phy, clock, delay)`, `with_cancel` and `into_parts` construct the trainer
    // and recover its five parts; `clock`,
    // `scdc`, `scdc_mut`, `phy` and `phy_mut` reach the others in between (for example to start
    // video with `phy_mut().set_frl_output(FrlOutput::Active)` after `Success`).
}

/// A hard I/O failure, kept separate from the protocol outcome.
#[non_exhaustive]
pub enum TrainingError<ScdcErr, PhyErr> {
    Scdc { error: ScdcErr, exit: TmdsExit<ScdcErr, PhyErr> },
    Phy { error: PhyErr, exit: TmdsExit<ScdcErr, PhyErr> },
    /// The attempt fell back, and LTS:L then failed.
    ExitFailed { reason: FallbackReason, error: ExitError<ScdcErr, PhyErr> },
    /// The rate list cannot be trained over; nothing was done.
    InvalidRates { index: usize, rate: HdmiForumFrl },
    /// The rate list is empty; nothing was done.
    NoRates,
}

/// What LTS:L did after an SCDC or PHY error.
#[non_exhaustive]
pub enum TmdsExit<ScdcErr, PhyErr> {
    Exited,
    /// `TrainingConfig::exit_to_tmds_on_error` is off.
    Skipped,
    /// The sink had set `FLT_no_timeout`: the link is held for the test equipment.
    HeldUnderTest,
    Failed(ExitError<ScdcErr, PhyErr>),
}

/// LTS:L failed: each end's first error; an end with `None` has FRL off.
#[non_exhaustive]
pub struct ExitError<ScdcErr, PhyErr> { pub scdc: Option<ScdcErr>, pub phy: Option<PhyErr> }
```

`Trained` follows the stack's convention for non-fatal findings (piaf's `ParsedEdid`,
cartouche's `Decoded`, concordance's `NegotiatedConfig`): the accepted result carries
typed warnings next to the value, read through `iter_warnings`; failures carry errors,
not warnings. Unlike piaf and cartouche today, the storage is private, a `Vec` with
`alloc` and a fixed array without, so every build has the same API: features are
additive, and code written against a bare `no_std` build must keep compiling when another
crate enables `alloc` (the stack's design principles now ask this of every crate; the
others follow at their next breaking release). Another difference fits a
procedure that polls: a sink may repeat an anomaly on every round, so repeats are merged
into one warning per kind and lane, with a count. An attempt then produces at most six
warnings — lanes 0–2, lane 3 in and out of use, and `FrlStartNotSeen` — so the
`MAX_WARNINGS` (6) slots without `alloc` never drop one.

---

## Diagnostics

Training reports what it did as events, in order, from `Started` to `Ended`, so a driver or
diagnostic tool can reconstruct the attempt without reading internal state.

### `TrainingEvent`

```rust
#[non_exhaustive]
pub struct TrainingEvent { pub at: Timestamp, pub kind: TrainingEventKind }

#[non_exhaustive]
pub enum TrainingEventKind {
    // The call
    Started { config: TrainingConfig, rates: RateList },
    Refused { reason: RefusalReason },   // a list that cannot be trained; no `Started`
    Ended { end: TrainingEnd, exit: ExitStatus },   // the last event of every call
    // LTS:2 and LTS:4
    SourceTestConfigRead { config: SourceTestConfig },  // all six bits (LTS:2, LTS:3, LTS:P)
    FltReady { after_polls: u32 },
    FltReadyTimeout { polls: u32, clock_stalled: bool },
    RateConfigured { rate: HdmiForumFrl, ffe_levels: FfeLevels },
    RateLowered { from: HdmiForumFrl, to: HdmiForumFrl },
    RatesExhausted,
    // LTS:3
    LtpRequested { requests: LtpRequests },
    FfeRaised { lane: u8, level: u8 },
    UndefinedLtpRequest { lane: u8, value: u8, in_use: bool },
    TrainingPassed { after_polls: u32 },
    TrainingTimeout { polls: u32, clock_stalled: bool },
    // LTS:P
    FrlStartWithRetrain,
    RetrainRequested,
    RetrainsExhausted { retrains: u32 },
    FrlStart { after_polls: u32 },
    FrlStartTimeout { polls: u32, clock_stalled: bool },
    FrlStartNotSeen { polls: u32 },
    // Any wait
    NoTimeoutCapReached { polls: u32, clock_stalled: bool },
    EventsLeftOut { count: u32 },
    // Failures and LTS:L
    ScdcStepFailed { step: TrainingStep, kind: DdcErrorKind, ends: bool },
    PhyStepFailed { step: TrainingStep, ends: bool },
    ExitStarted,   // only from `exit_to_tmds_with_events`
    ExitedToTmds,
    ExitToTmdsFailed { scdc: bool, phy: bool },
}
```

`Ended` says how the call ended (`TrainingEnd`: success, fallback with its reason,
no-timeout hold, cancelled, SCDC error, PHY error or refused) and what LTS:L did
(`ExitStatus`: not run, skipped, held under test, exited or failed). Events carry no error
values, only an SCDC error's `DdcErrorKind` and the step that failed, so an event is `Copy`
with no type parameters; the values are in the outcome or the `TrainingError`.

**Bound.** `max_events(rates, max_retrains)` is the most events one call records, so a
caller without `alloc` can size a buffer that drops nothing. To keep it finite, the three
kinds a sink drives (`SourceTestConfigRead`, `LtpRequested`, `UndefinedLtpRequest`) are
recorded only when their value changes, and in one LTS:3 or LTS:P pass at most
`MAX_SINK_EVENTS_PER_PASS` (16) of the two request kinds and
`MAX_SOURCE_TEST_EVENTS_PER_PASS` (4) of `SourceTestConfigRead`, counted apart so that a
sink's requests cannot push out the `FLT_no_timeout` change that decides how the attempt
ends; `EventsLeftOut` then says how many more there were. Warnings are
counted before this, and `FfeRaised` is bounded by the levels. An event is 128 bytes on a
64-bit host, mostly `Started`'s configuration, and the bound with the default retrains is
249 for one rate and 649 for six; a caller without the memory keeps what it needs in the
callback.

### `TrainingTrace`

The rates passed in, the `TrainingConfig` in force, and the `events`. It requires the
`alloc` feature.

### Interpreting the trace

The kinds of two successful attempts, without their stamps, `Started` and `Ended`:

```
SourceTestConfigRead { config: SourceTestConfig { txffe_pre_shoot_only: false, txffe_de_emphasis_only: false, txffe_no_ffe: false, flt_no_timeout: false, dsc_frl_max: false, frl_max: false } }
FltReady { after_polls: 3 }
RateConfigured { rate: Rate12Gbps4Lanes, ffe_levels: FfeLevels(3) }
LtpRequested { requests: LtpRequests { lane0: Lfsr0, lane1: Lfsr1, lane2: Lfsr2, lane3: Lfsr3 } }
LtpRequested { requests: LtpRequests { lane0: None, lane1: FfeChange, lane2: None, lane3: None } }
FfeRaised { lane: 1, level: 1 }
TrainingPassed { after_polls: 41 }
FrlStart { after_polls: 6 }
```

A sink that asks for a lower rate, trained over `[Rate12Gbps4Lanes, Rate10Gbps4Lanes]`:

```
SourceTestConfigRead { config: SourceTestConfig { txffe_pre_shoot_only: false, txffe_de_emphasis_only: false, txffe_no_ffe: false, flt_no_timeout: false, dsc_frl_max: false, frl_max: false } }
FltReady { after_polls: 2 }
RateConfigured { rate: Rate12Gbps4Lanes, ffe_levels: FfeLevels(3) }
LtpRequested { requests: LtpRequests { lane0: RateChange, lane1: RateChange, lane2: RateChange, lane3: RateChange } }
RateLowered { from: Rate12Gbps4Lanes, to: Rate10Gbps4Lanes }
RateConfigured { rate: Rate10Gbps4Lanes, ffe_levels: FfeLevels(3) }
LtpRequested { requests: LtpRequests { lane0: Lfsr0, lane1: Lfsr0, lane2: Lfsr0, lane3: Lfsr0 } }
TrainingPassed { after_polls: 12 }
FrlStart { after_polls: 4 }
```

A timeout in LTS:2 means the sink did not prepare at this rate; one in LTS:3 means lanes
did not converge (signal integrity or equalization); one in LTS:P means training passed but
the sink never released the link. `RateLowered` means the sink itself judged a rate
unattainable, and `RatesExhausted` that it judged every listed rate unattainable. A
`FallbackRequired` trace ends with `ExitedToTmds` and `Ended`.

---

## Interface Boundaries

plumbob sits between two interfaces, and defines one of them.

### Below: `ScdcClient` (defined here, implemented by SCDC crates)

**The SCDC implementation's responsibility:** typed register access. Write `Config_0` and
`Config_1`, read and clear the `Update_0` flags, read `FLT_ready`, the per-lane requests and
`Source_Test_Configuration`. It does not know what to do with those values; it only knows
how to read and write them.

**plumbob's responsibility toward the SCDC layer:** sequence the calls through LTS:2,
LTS:3 and LTS:P, clear the flags it has serviced, and return the sink to TMDS when an
attempt fails. That sequencing, the time limits and the outcome live here. Its methods do
not have to wait: plumbob delays between reads itself, and a method that does wait only
stretches the interval. Its error type implements hdmi-hal's `DdcError`, so an event can say
what kind of failure it saw.

The rule: if it touches state across multiple register accesses, timeout logic, or the
decision of what to do with a register value, it belongs in plumbob. If it reads or writes
registers and returns typed results, it belongs in the SCDC implementation.

`ScdcClient` has no method for the CED counters: they are diagnostics, which training
never reads, and a method there would make every implementation carry one. A link health
monitor reads them from the SCDC implementation (culvert's `read_ced`).

#### Type ownership and the culvert boundary

plumbob owns the types that form the vocabulary of `ScdcClient`: `LtpReq`, `LtpRequests`,
`FfeLevels`, `FrlConfig`, `UpdateFlags`, `ClearableUpdateFlags`, `SourceTestConfig`.
These are the types the state machine reasons about.

culvert independently defines its own register-layer types (`culvert::LtpReq`,
`culvert::FfeLevels`, etc.) for its own purposes — they are the output of SCDC register
decoding, not the input to a training state machine.

The two sets mirror each other: the same names (`DdeCompliance` for the 0x4 request,
`frl_rate` for `Config_1`'s rate) and every field of the registers, in bit order, with the
same constructors (`new`, fields in bit or lane order) and `#[non_exhaustive]` on every
struct. Each crate adds what its own work needs: plumbob `LtpReq::pattern` and
`FfeLevels::MAX`, `limited_to` and ordering; culvert `FfeLevels::max_for` and the
register encoding. `UpdateFlags` has
all 7 `Update_0` flags and clears take a `ClearableUpdateFlags` (every flag but
`RR_Test`); `SourceTestConfig` has all 6 `Source_Test_Configuration` bits. The state
machine still acts only on the fields it uses, but nothing is hidden from it: leaving
fields out would save an `ScdcClient` nothing, since it reads the whole register anyway,
and would keep the compliance tester's other settings out of the trace. The types stay
separate, so neither crate depends on the other, and culvert's conversions are
field-for-field copies, tested bit by bit.

When culvert implements `ScdcClient` (via its `plumbob` cargo feature), each trait method
calls one culvert method and converts culvert's type to plumbob's (`culvert::LtpRequests` →
`plumbob::LtpRequests`, and so on). `From` impls live in the same feature-gated module;
culvert's own types are unchanged.

What plumbob does with `Source_Test_Configuration`: it acts on `FLT_no_timeout`, and
passes the three TxFFE bits to the PHY as hdmi-hal's `TxFfeRestrictions`. `FRL_Max` and
`DSC_FRL_Max` select the rate, which the caller does before training, through culvert's
`SourceTestConfig`: the reference drivers read them during rate selection (AMD, Amlogic,
NVIDIA). With both set, Amlogic (citing the standard) and NVIDIA act on neither,
while AMD trains at the maximum rate. NVIDIA also turns DSC off under `FRL_Max` and on
under `DSC_FRL_Max`.

This approach is intentional. The alternative — making culvert's types re-exports of
plumbob's when the feature is active — would make `culvert::LtpReq` mean different things
depending on the feature set, breaking crates that use culvert without plumbob. Making the
dependency unconditional would force plumbob into every culvert user's dependency graph.
The boundary conversion is small, explicit, and keeps both crates independently usable.

### Above: the link orchestrator (planned)

The link orchestrator will define the interface it needs from link training, and implement
it for plumbob in its own crate, behind a feature, translating plumbob's types into its
own. Any crate that implements that interface will be substitutable for plumbob. The
implementation lives above rather than in plumbob because a new crate's traits change often
at first, and each change would otherwise force a plumbob release; it also keeps plumbob's
dependencies pointing down the stack. (culvert implementing plumbob's `ScdcClient` is the
older arrangement, and stays.)

A Linux DRM driver, whose DRM core already sequences the link, can call `FrlTrainer`
directly without the orchestrator. Until the orchestrator exists, all callers use
`FrlTrainer` directly.

---

## `no_std`, `alloc`, and `async`

plumbob declares `#![no_std]` and `#![forbid(unsafe_code)]`. Three capability tiers are
available depending on the target environment:

**`no_std` (no allocator)**

The full training state machine is available. `FrlTrainer` is stack-allocated;
`TrainingConfig`, `TrainingOutcome`, `TrainingError`, and all owned protocol types
(`LtpReq`, `LtpRequests`, `FfeLevels`, `UpdateFlags`, …) are stack-allocated. No heap
use anywhere in the training loop. This tier covers bare-metal and firmware targets.

The training future is 520 bytes in this tier, and 488 with `alloc` (where `Trained`
holds its warnings in a `Vec` rather than inline), measured over the sync driver's I/O
with zero-sized error types and clock, and Rust 1.94 (larger error types add their size); an `async` I/O implementation adds the size of its own futures. Where it
lives depends on the driver: `FrlTrainer` (sync) keeps it on the caller's stack for the
duration of `train`, while under an async executor such as Embassy it is part of the
task's future and so lives wherever the task is stored, typically in static memory. A
test keeps the size within a budget, so growth is a deliberate decision.
`train_with_events` delivers every `TrainingEvent` to a callback as it occurs, so the
full reasoning is available without an allocator; `train` returns the warnings. CI builds this tier and the `alloc` tier for `thumbv7em-none-eabi`, a target without
`std`.

**`no_std` + `alloc` feature**

Adds `TrainingTrace`, `train_traced` and `train_at_rate_traced`. The trace requires `Vec` to accumulate
events; everything else is unchanged. Enable with:

```sh
cargo add plumbob --features alloc
```

**`std` feature**

Implies `alloc`. No additional API surface beyond what `alloc` provides; `std` exists as
a convenience for targets where it is available and for host-side tooling.

**Async**

The state machine is one function returning a future, `lts::run` (see below), so async
link training needs no second implementation. `plumbob-async` defines an async
`ScdcClient` and an async `FrlTrainer` that drives `lts::run` over async I/O, and depends
on `plumbob` for the state machine and all shared types; `culvert-async` implements its
`ScdcClient`.

### `plumbob::lts`

```rust
pub trait TrainingIo {
    type ScdcError: DdcError;
    type PhyError;
    // The SCDC operations of `ScdcClient` and the four `FrlPhy` operations, as
    // `async fn`s; `now`, `async fn delay` and `cancelled`.
    async fn read_flt_ready(&mut self) -> Result<bool, Self::ScdcError>;
    async fn send_ltp(&mut self, patterns: LanePatterns) -> Result<(), Self::PhyError>;
    // …
}

// A plain `fn` returning a future, used exactly like an `async fn`; it saves an async
// layer in the future the caller holds (see "`no_std`, `alloc`, and `async`").
pub fn run<Io: TrainingIo, F: FnMut(TrainingEvent)>(
    io: &mut Io,
    rates: &[HdmiForumFrl],
    config: &TrainingConfig,
    record: &mut F,
) -> impl Future<Output = Result<Trained<..>, TrainingError<..>>>;

pub async fn exit_to_tmds<Io: TrainingIo, F: FnMut(TrainingEvent)>(
    io: &mut Io,
    record: &mut F,
) -> Result<(), ExitError<Io::ScdcError, Io::PhyError>>;
```

`run` is the procedure described above, and `exit_to_tmds` its LTS:L on its own: the same outcomes, errors and `TrainingEvent`s,
with no I/O of its own. Drivers supply the I/O:

- **`FrlTrainer` (sync).** An adapter implements `TrainingIo` over the trainer's
  `ScdcClient`, `FrlPhy`, `Clock` and `Delay`; each method is the sync call itself, so its
  future is ready when first polled. The trainer polls `run` once with `core::task::Waker::noop()` (stable
  since Rust 1.85, plumbob's MSRV) and it completes: no executor, no runtime, `no_std`.
  A `Pending` there would be a plumbob bug and panics.
- **`plumbob-async`.** An adapter over async `ScdcClient` and `FrlPhy` implementations,
  `.await`ing `run`.

`TrainingIo`'s futures are not required to be `Send`, as in `hdmi-hal-async`'s plain
traits: the sync driver and single-threaded executors need no more. `run` itself holds
nothing that is not `Send` across an `.await` (the `Observer` that collects the warnings
is a plain struct, read between the attempt's steps), so over a concrete I/O whose futures
and error types are `Send`, the `run` future is `Send` too; a test checks this at compile
time. Up to 0.3.0 a `Cell` shared with the recording closure made it not `Send` over any
I/O; 0.3.1 fixed that.

Code generic over the I/O traits cannot spawn `run` on a multi-threaded executor through
`TrainingIo`: an `async fn` in a trait promises nothing about its future. The `Send` twins
of the leaf traits do it instead — hdmi-hal-async's `SendFrlPhy` and plumbob-async's
`SendScdcClient`, each a `Send` variant of the plain trait with a blanket implementation
of it. Over them plumbob-async's adapter, and so the `run` future, is `Send` in generic
code; `TrainingIo` itself needs no twin.

---

## Design Principles

- **Interfaces owned by consumers.** plumbob defines the interface its dependencies
  must satisfy (`ScdcClient`) rather than depending on a concrete implementation.
  The link orchestrator above will define the interface it drives training through and
  implement it for plumbob (planned).
  Each layer is substitutable independently.
- **Deterministic and testable.** The training procedure runs identically against a
  simulated `ScdcClient` and real hardware. Implement `ScdcClient` with a register
  array, pre-load it with the values a sink would produce at each phase, run the state
  machine, assert on the outcome. No hardware required for any test.
- **One implementation, sync and async.** The state machine is written once, as an
  I/O-free function returning a future; the sync and async trainers only supply the I/O. A fix to the
  procedure reaches both.
- **State machine, not scattered logic.** The link training states are an explicit
  sequence. State transitions are clear, terminal states are explicit, and every exit
  point produces a typed result and leaves the sink in a defined state: TMDS after a
  fallback or an error, or, when LTS:L itself fails, an error saying which end did not
  get there. No implicit control flow, no silent completion.
- **Policy at the right layer.** plumbob implements the standard's procedure, not strategy. Which rates to
  try and in what order, retries beyond one call, and the decision of whether to surface
  a `FallbackRequired` to the user are the caller's concerns. Stepping down on the sink's
  request is the standard's LTS:4, so it happens inside `train`.
- **Transport and PHY errors are distinct.** A caller diagnosing a training failure
  needs to know whether it came from the I²C bus, the PHY, or the protocol. `TrainingError`
  keeps them separate.
- **No unsafe code.** `#![forbid(unsafe_code)]`.
- **Stable consumer types.** `TrainingOutcome`, `TrainingConfig`, and `TrainingTrace` are
  `#[non_exhaustive]` where appropriate. Callers are insulated from internal expansions.
- **Attested releases.** Every release is published through a GitHub Actions workflow
  that signs the `.crate` package with [SLSA Build Level 2](https://slsa.dev) provenance.
  Verify with `gh attestation verify <file> --repo ashlar-display/plumbob` (releases from
  before the move to the `ashlar-display` organization: see "Verifying releases" in the
  README).

---

## What plumbob uses from hdmi-hal

The procedure above relies on these parts of `hdmi-hal` (mirrored in `hdmi-hal-async`,
and recorded by `hdmi-hal-i2c-dev`'s `StubPhy`):

- **`LtpPattern` with the standard's values**: 1 = all ones, 2 = all zeros, 3 = Nyquist clock,
  4 = DDE compliance and 5–8 = LFSR 0–3. `LtpReq::pattern` maps a request to the pattern
  of the same value.
- **Per-lane patterns.** `FrlPhy::send_ltp` takes the full per-lane set
  (`LanePatterns`, an `Option<LtpPattern>` per lane, `None` meaning no pattern on that
  lane). The PHY applies the set as given; plumbob tracks which pattern each lane carries.
- **Per-lane TxFFE levels.** `LaneEqParams::tx_ffe_level` (a `TxFfeLevel`, 0–7), applied
  through `FrlPhy::adjust_equalization`.
- **FRL output mode on `FrlPhy`.** `set_frl_output(FrlOutput)`: plumbob sets `GapOnly`
  during training and LTS:P, and the caller sets `Active` (video, data islands and
  control) after `Success`. It sits on `FrlPhy` because both plumbob and the integration
  layer drive it, and because `FrlPhy` already carries link-level operations
  (`send_ltp`).
- **`set_frl_rate` includes bring-up.** It returns once the PHY transmits at the rate,
  after whatever its hardware needs to get there, such as a clock pattern held until its
  PLL locks. plumbob sends no pattern during LTS:2 itself: it cannot observe when a
  transmitter's link is up, and a zero-length pattern would do nothing.
- **Block reads on `ScdcTransport`.** `read_block` lets an SCDC implementation read
  `Status_Flags_1/2` (and the CED block) in one transaction when its transport can.

## How long one `train` call can take

Every wait is limited (unless the configuration says otherwise), so `train` returns. The
bound, in time, is:

```text
flt_ready_timeout                              LTS:2, once per call
+ (n_rates + max_retrains) × ltp_timeout       LTS:3: the first rate, each step down
                                               (at most n_rates − 1), each retrain
+ (max_retrains + 1) × frl_start's limit       LTS:P: the first pass and each retrain
```

While the sink sets `FLT_no_timeout`, each of the three limits is `no_timeout_cap` instead.
`n_rates` is at most six (a valid list is strictly descending FRL rates). With the defaults:

| | 1 rate | 6 rates |
|---|---|---|
| Normal limits | 1.9 s | 2.9 s |
| `FLT_no_timeout` throughout | 9 s | 14 s |
| `on_ffe_change: Restart`, added | up to 2.4 s | up to 13.2 s |
| `Restart` under `FLT_no_timeout`, added | up to 12 s | up to 66 s |

The SCDC and PHY operations add their own time, and each wait makes its last read at or
after its limit. `Restart`'s figures are one more LTS:3 limit, 200 ms or `no_timeout_cap`,
for each of the three raises on each lane at each rate. `flt_ready_timeout: None` and `FrlStartWait::Unlimited` have no worst case: the
wait ends on the sink or the cancel flag.

How a caller keeps a call shorter:

- **Lower the limits.** `max_retrains: 0` alone removes the retrain terms; a lower
  `no_timeout_cap` ends a compliance test sooner, in `NoTimeoutHold`.
- **Pass fewer rates.** Each rate after the first can add an LTS:3 pass.
- **Cancel** ("Stopping early" above), for a deadline or any other reason.

In async code the wait between reads is the `Delay`'s, so a delay that yields lets other
tasks run. A `poll_interval` of zero, or a `Delay` that blocks, keeps the executor for the
whole wait.
