# Data Model

## Owned protocol types

These types form the vocabulary of `ScdcClient` and the training state machine. They are
defined in plumbob because the state machine reasons in terms of them. SCDC implementations
convert to them at the impl boundary; the state machine uses them directly.

### `LtpReq` and `LtpRequests`

The link training pattern the sink requests for one lane: a 4-bit field in
`Status_Flags_1` (lanes 0–1) or `Status_Flags_2` (lanes 2–3).

```rust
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
    FfeChange,      // 0xE
    RateChange,     // 0xF
    Reserved(u8),   // 0x9–0xD
}

pub struct LtpRequests { pub lane0: LtpReq, pub lane1: LtpReq, pub lane2: LtpReq, pub lane3: LtpReq }
```

Values 0x1–0x8 are patterns the PHY drives on that lane; 0x0, 0xE and 0xF are signals to
the state machine and never reach the PHY. 0x3 (Nyquist clock) is only driven when the
sink sets `FLT_no_timeout`; otherwise the lane keeps its previous pattern. plumbob tracks
every lane's pattern and always sends the PHY the full per-lane set. Lane 3 is ignored in
3-lane FRL. The values HDMI 2.1 leaves undefined (0x9–0xD) are
`LtpReq::Reserved(value)`: an `ScdcClient` implementation passes them on rather than
failing, and plumbob leaves the lane as it was, records `UndefinedLtpRequest` and
returns a `TrainingWarning` with the outcome.
`LtpReq::value()` returns a request's 4-bit value.

### `FfeLevels`

The highest TxFFE level index the source supports, written to `Config_1` bits 7:4: 0–3 for
rates up to 12 Gbps, 0–7 above. During LTS:3 each lane's current level starts at 0, rises
by one for each 0xE request and is held at this value once reached. `FfeLevels::default()`
is 0; `TrainingConfig`'s default advertises 3.

### `FrlConfig`

Written to `Config_1` in LTS:2, and again in LTS:4 for each lower rate: the FRL rate
(bits 3:0) and `FfeLevels` (bits 7:4).
`HdmiForumFrl::NotSupported` turns FRL off (LTS:L).

### `UpdateFlags`, `ClearableUpdateFlags` and `SourceTestConfig`

`UpdateFlags` is the whole `Update_0` register: seven flags in bit order, as in culvert.
The state machine acts on `source_test_update`, `frl_start` and `flt_update`, and clears
only those, one at a time, with a `ClearableUpdateFlags`: every flag but `RR_Test`, which
belongs to the sink's read-request test and is never cleared by the source. The other
flags (`status_update`, `ced_update`, `rsed_update`) are left set for whoever handles them.
Both types are `#[non_exhaustive]`; build them with `new` (flags in bit order) or from the
default by setting fields.

`SourceTestConfig` is the whole `Source_Test_Configuration` register: the six bits a
compliance tester sets for the source, in bit order, as in culvert. The trace records all
of them (`SourceTestConfigRead { config }`). The state machine acts on `flt_no_timeout`,
and passes the three TxFFE bits to the PHY as `TxFfeRestrictions` with every
`adjust_equalization`, re-sending them as soon as a read in LTS:3 or LTS:P sees a
`Source_Test_Update` that changes them (LTS:2's `FLT_ready` wait reads only
`Status_Flags_0`; a flag set then is handled on the first LTS:3 read). How the PHY combines them is its own (hdmi-hal documents why: the reference drivers
disagree).
`frl_max` and `dsc_frl_max` ask the source to train at its highest rate (with DSC, for the
latter); the rate list is the caller's, so the layer that builds it reads the register
before training and honours them there, as the AMD driver does during rate selection.

---

## Training configuration and outcome types

### `TrainingConfig`

Per-attempt configuration, constructed via `Default` and overridden as needed:

| Field | Default | Meaning |
|---|---|---|
| `ffe_levels` | `3` | Highest TxFFE level advertised in `Config_1` (limited per rate); 0 for a PHY without TxFFE |
| `flt_ready_timeout` | `Some(300 ms)` | LTS:2's wait for `FLT_ready`; `None` waits without limit |
| `ltp_timeout` | `200 ms` | LTS:3's time, from its entry |
| `frl_start` | `Fail(200 ms)` | LTS:P's wait for `FRL_start`: `Fail(limit)`, `Proceed(limit)` or `Unlimited` |
| `no_timeout_cap` | `1 s` | The limit of all three while the sink sets `FLT_no_timeout`; then `NoTimeoutHold` |
| `poll_interval` | `2 ms` | Between two reads of a wait; zero reads back to back |
| `on_ffe_change` | `Continue` | `Restart` rewrites `Config_1` and restarts LTS:3's time on a TxFFE raise |
| `max_retrains` | `3` | Returns from LTS:P to LTS:3 allowed per `train` call; applies under `FLT_no_timeout` too |
| `exit_to_tmds_on_error` | `true` | Whether an SCDC or PHY error is followed by LTS:L |
| `exit_to_tmds_on_cancel` | `true` | Whether a cancel is followed by LTS:L |

Each wait reads at once, then every `poll_interval` until its limit, with one last read at
or after it. Where the defaults come from is in `doc/architecture.md`.

`TrainingConfig` is `#[non_exhaustive]` and derives `Clone` and `Copy`.

### `Trained` and `TrainingWarning`

`train` returns `Trained`: the `TrainingOutcome` and the `TrainingWarning`s the attempt
produced. A warning is a non-fatal anomaly that did not change the outcome:

| Warning | Meaning |
|---|---|
| `UndefinedLtpRequest { lane, value, count, in_use }` | The lane requested an undefined value (0x9–0xD) `count` times, the last being `value`; plumbob left the lane as it was. `in_use` is false for lane 3 at a 3-lane rate. |
| `FrlStartNotSeen` | The sink never set `FRL_start`; `FrlStartWait::Proceed` succeeded without it. |

Repeats are merged per kind and lane (and `in_use`), so an attempt has at most six
warnings. `warnings()` returns them as a slice and `iter_warnings()` iterates them, in
every build: the storage is private (a `Vec` with `alloc`, `MAX_WARNINGS` inline slots
without), so enabling `alloc` anywhere in a dependency graph changes no API, and
`Trained` has the same traits either way (`Clone`, not `Copy`). `TrainingWarning` and
`Trained` are `#[non_exhaustive]`. An attempt that ends in a `TrainingError` has no
`Trained`: its trace records what happened.

### `TrainingOutcome` vs. `TrainingError`

These are distinct result types representing different failure modes:

- **`TrainingOutcome::FallbackRequired { reason }`** — training did not succeed at any of
  the rates passed in. `reason` says why: `FltReadyTimeout`, `TrainingTimeout` or
  `FrlStartTimeout` (a time limit expired in LTS:2, LTS:3 or LTS:P), `RatesExhausted`
  (the sink kept requesting a lower rate past the end of the list), or `RetrainsExhausted`
  (the sink kept requesting retraining past `max_retrains`). `FallbackReason` is
  `#[non_exhaustive]`. A sink's request for a lower rate within the list is not an
  outcome: `train` steps down (LTS:4) and continues.
- **`TrainingOutcome::NoTimeoutHold { rate }`** — the sink set `FLT_no_timeout` (it is
  under compliance test) and `no_timeout_cap` ran out in LTS:2, LTS:3 or LTS:P.
  plumbob leaves the link as it is, with no LTS:L, because the test equipment controls
  it; the caller keeps it up, trains again, or calls `exit_to_tmds`.
- **`TrainingOutcome::Cancelled { at, exit }`** — the caller's cancel flag stopped the
  attempt, at `at` (a `CancelPoint`); `exit` is what LTS:L did. Never a `TrainingError`.
- **`TrainingError::Scdc { error, exit }` / `TrainingError::Phy { error, exit }`** — a
  hard I/O failure from the SCDC client or PHY. Something failed at the transport level,
  unrelated to whether the link could have trained at this rate. `exit` is a `TmdsExit`:
  LTS:L ran afterwards and FRL is off at both ends (`Exited`); it ran and a step failed
  (`Failed(ExitError)`); it was turned off with `exit_to_tmds_on_error` (`Skipped`); or
  the sink had set `FLT_no_timeout`, so the link is held for the test equipment
  (`HeldUnderTest`).
  An `ExitError` has each end's first LTS:L error, `scdc` and `phy`, with `None` for an
  end that completed its steps and has FRL off.
- **`TrainingError::ExitFailed { reason, error }`** — the attempt fell back for `reason`,
  and LTS:L then failed with the `ExitError` `error`.
- **`TrainingError::InvalidRates { index, rate }`** — the rate list cannot be trained over:
  `rate`, at `index`, is `NotSupported` or not strictly lower than the rate before it
  (LTS:4 steps down). Nothing was done; no SCDC or PHY operation was performed.
- **`TrainingError::NoRates`** — the rate list is empty: nothing to train at, and nothing
  was done. With every list either rejected or trained, a `FallbackRequired` always
  follows training and always turns FRL off at both ends.

`TrainingOutcome` and `Trained` carry the SCDC and PHY error types, for `Cancelled`'s
`exit`. `FrlTrainer::exit_to_tmds` runs LTS:L on its own and returns `Result<(), ExitError>`.

`FallbackRequired` always leaves the sink in TMDS (LTS:L). This distinction matters for
diagnostics: an outcome chain ending in TMDS is expected on marginal hardware; a
`TrainingError` means the bus or PHY needs attention. `TrainingError`, `TmdsExit` and
`ExitError` are `#[non_exhaustive]`.

---

## Type ownership and the culvert boundary

plumbob owns the types that form the vocabulary of `ScdcClient`. `culvert` independently
defines its own register-layer types (`culvert::LtpReq`, `culvert::FfeLevels`, etc.) as
the output of SCDC register decoding. The two sets mirror each other field for field:
the same names, every field of each register, the same constructors and attributes; each
crate adds methods of its own (plumbob `LtpReq::pattern`, `FfeLevels::limited_to`).
`doc/architecture.md` ("Type ownership and the culvert boundary") has the details.

When `culvert` implements `plumbob::ScdcClient` (via its `plumbob` cargo feature), each
trait method calls one culvert method and converts culvert's type to plumbob's at the impl
boundary (`culvert::LtpRequests` → `plumbob::LtpRequests`, `culvert::UpdateFlags` →
`plumbob::UpdateFlags`, and so on).

The `From` impls between corresponding types live in a feature-gated module in `culvert`.
`culvert`'s own types are unchanged; the conversion is confined to the impl. This keeps
both crates independently usable without forcing plumbob into every culvert user's
dependency graph.
