# X4 light sleep trial (OD-124)

Build an app-only image from this directory with
`./build-sleep-diagnostics.sh /tmp/x4-trial.bin --features sleep-trial`.
The script patches disposable copies of esp-hal 1.3.0, esp-rtos 0.5.0 and
esp-radio 1.0.0-rc.0. Ordinary builds use the upstream crates.

Run on battery. Keep the display idle and record the OpenDisplay manufacturer
data without connecting. The first seven one-minute intervals after each boot
are an experiment. Minute 3 deliberately reduces ladder responsiveness.
The power button GPIO edge listener stays armed.

| Minute | Quiet monitor | BLE drift allowance |
| --- | --- | --- |
| 1 | Startup | Stock |
| 2 | 250 ms | Stock |
| 3 | 5 s, same cadence as battery sampling | Stock |
| 4 | Advance eligible polls to 3 ms inside the BLE guard | Stock |
| 5 and 6 | 250 ms | 1% after RTC refresh, otherwise stock |
| 7 onward | 250 ms | Stock |

The C3 controller uses the main crystal. The RTC wake timer uses RC slow.
The stock controller subtracts 7% if either is RC, with a minimum of
1,800 us. A controller deadline can therefore appear as a Timer wake.
The short guard applies to controller sleeps of at least one second only.
USB, fast polling and link activity disable the experiment. When a refresh is due, the quiet 80 MHz task starts a 16-cycle TIMG0
measurement against XTAL before the two ADC ladders, provided the BLE
guard is more than 5 ms away. It checks once after both conversions.
On failure it retries after 2 s. Only period installation and alarm rescaling
run in the next idle hook. The board waits for success
before enabling the override and renews it every 30 seconds. A failed
measurement keeps the existing calibration and stock allowance.

## Reading the reports

The existing X frame carries cumulative elapsed, sleep and connection time.
Other trial frames use bytes 1..10 of the 14-byte manufacturer payload.
Read an ASCII tag, the completed minute and four little-endian u16 values.
The frame changes every ten seconds on existing monitor wakes. Changes to
the advertised data can restart advertising and perturb timing.

| Tag | Four fields in order |
| --- | --- |
| D | Awake ms, first deadline veto to controller exit ms, completed veto intervals, connected ms |
| W | Timer, BT, GPIO, other or combined wake counts |
| B | PHY active, HCI only, deadline vetoes, hardware rejections |
| H | Awake intervals under 5 ms, 5 to under 20 ms, 20 to under 100 ms, at least 100 ms |
| R | WakeLock skips, scheduler deadline under 1 ms, polls shifted, returns at or past predicted controller time |
| J | Awake ms for minutes 2 through 5 |
| K | Awake ms for minutes 6 and 7, successful refreshes, short guard selections |

From minute 5 through minute 7 the schedule is X/J/W/K/J/K. A high bit
on a J or K awake value flags link activity. Future minutes read zero.
Normal X/P/E/M diagnostics then resume. A veto is an idle attempt.
The CPU may already have waited for an interrupt before that attempt.
The predicted controller time uses the restored system clock, so R is
not an independent measure of radio packet loss or crystal drift.

## Longer idle experiment

Use `./build-sleep-diagnostics.sh /tmp/x4-guard.bin --features calibrated-guard`
to enable the fixed 1% calibration and guard control alongside dynamic CPU speed
and normal diagnostics. Use `--features fast-guard` for the experimental adaptive
0.5% floor (mutually exclusive with `sleep-trial` and leakage arms). Ordinary
builds (`default = []`) exclude all sleep diagnostics and trace storage. This
skips the polling trials and does not revert
after two minutes. The policy is experimental. Compare at different battery
voltages and temperatures and monitor actual BLE discovery and connections
before enabling it by default.

## Wake inventory

The X4 delegates automatic sleep to esp-rtos. Its idle hook checks wake
locks and the next scheduler alarm (1 ms minimum by default), then calls
the HAL. The radio entry hook may shorten the alarm or refuse sleep. The
idle hook waits for an interrupt after return, even on a refusal. No app
loop manually enters light sleep.

- The monitor races the power button GPIO edge against a 250 ms idle or
  25 ms active timer. Battery readings every 5 s and temperature roughly
  once per minute run in that task. ADC completion interrupts happen while
  the conversion wake lock is held. The USB lock follows GPIO20.
- The watchdog feeds every 30 s. The radio advertises every 2 s at idle
  and 160 ms during the 10 s fast window. A changed advertisement can
  restart the advertiser. Retry delays of 100 or 250 ms apply on errors.
- Connection events, parameter updates (150 ms initial delay, 600 ms
  timeout, 10 s relaxation), the 30 s idle timeout, 75 ms pipe ACK and
  150 ms reboot flush are conditional on link or transfer activity.
- Panel power settling, display busy waits, DMA completion, shutdown
  button release and deep sleep are activity-specific. The deep sleep
  timer and power button are separate from idle light sleep accounting.

## OD-139 timing snapshot v1

Enable with the diagnostic build script and run the host collector with
`--trace`. This experimental Rodie read uses command 0x00A4 on the encrypted
OpenDisplay characteristic, separate from OTA 0x00A0–0x00A3. Reads during
uploads are rejected. No firmware writes, extra connection attempts or
per-event advertisements are required. Use tools/x4-sleep/trace.sql from the
capture directory. This feature is excluded from standard firmware.

The request is 00 A4 01 then boot ID and cursor as little-endian u32.
Send zeros on first read. A changed boot ID starts at the oldest available
sequence. Success is 00 A4 01, then five little-endian u32 fields (boot ID,
oldest available sequence, returned sequence, exclusive snapshot end,
device milliseconds) then as many complete 68-byte rows as fit. The client
advances by row count. Minimum ATT MTU is 94. An encrypted rejected request returns
FF A4, and FE A4 requests encryption. Both append the notification
limit, busy flag and bonded flag as bytes. The host retries after the
peripheral requests security on an existing bond. Boot ID is a per-boot random correlation label, not a credential.

The 256-row RAM ring (~17 KB in `.bss`, ~107–128 minutes at 30 s calibration
cadence) closes a window on calibration and link changes.
Connection freezes the exclusive end before the query. If the oldest
sequence exceeds the requested cursor, the difference is missing rows.
Timestamps are device-relative u32 milliseconds. Each row in wire order:

- Five u32: start and end ms, previous and measured RTC period in Q19
  microseconds, elapsed time from calibration launch to post-ADC check in us.
  A zero measurement on a refresh means failure. The inferred 16-cycle
  duration excludes setup. Elapsed overlap is not incremental CPU cost.
- Two i32: minimum and maximum predicted controller wake minus the time
  after phase 3 PHY acquisition and clock synchronization, in us.
- Five u32: minimum time from the latest MAC restore to phase 3 entry,
  maximum phase 3 runtime, programmed sleep and guard at minimum lead
  (all us), and calibration age there in ms (all ones if unknown).
- Six u16: boundary (1 connect, 2 disconnect, 3 refresh), sample count,
  short guard count, negative lead count, missing restores, HCI interruptions.
  Ignore extrema when sample count is zero.
- Four u16: voltage sample count, minimum, maximum and last mV before
  truncation to the 10 mV advertising field. Ignore voltages if count is zero.

Only controller sleeps scheduled for at least one second are summarized.
A known HCI wake or no observed restore is counted separately. A predicted
wake is earlier than the intended RF event. The controller schedules its own
wake and phase 3 takes time, so negative values alone do not imply missed
packets. MAC-to-phase-3 gaps are measured after the final sleep, while the
CPU clock is running. The prediction spans RTC-corrected system time.
Neither is an independent on-air timestamp. Residual ppm compares each new
period against the prior one, positive for a slower oscillator.

## OD-139 option B

The diagnostic patch provides `set_rc_margin(Some((ppm, expires)))` and
`set_rc_margin(None)`. The deadline is an absolute HAL Instant. Rodie
publishes 10,000 ppm with the remaining lifetime of the last successful
30-second calibration. Phase 1 snapshots both fields together under a
short mutex. Updating the setting leaves already armed deadlines alone.
The driver accepts 1 through 70,000 ppm and rounds up to a microsecond.
It keeps the original 1,800 µs minimum. Invalid settings clear the override.
Only RTC RC slow with BLE XTAL and sleeps of at least a second ending
strictly before expiry qualify. An interval crossing expiry uses stock.
The board clears on link changes and busy polls. Modem sleep configuration
also clears the setting. The driver cannot infer link state from duration.
Policy A can supply the same setting after independent validation.

## Shadow drift policy

Build with `devices/xteink-x4/build-sleep-diagnostics.sh /tmp/x4shadow.bin --features margin-shadow`.
The reporter feeds the shared od-device estimator once per completed
measurement. The driver still receives the calibrated fixed setting. On
USB insertion the reporter prints one summary over serial and resets
the estimator. No per-wake output or additional measurement timer.
This serial line may precede host enumeration. For offline analysis,
use the normal v1 snapshots and run from the repo root:

```sh
uv run tools/x4-sleep/replay.py "$run_directory" --coverage 99.9 --confidence 95
```

CSV prior_ppm is the previous recommendation. next_ppm includes this
measurement. 70000 means leave the original driver calculation in place.
Even a valid recommendation would still need the link, age and clock
checks in B. Replaying resets learning on a new boot or missing rows.
Both paths reset for invalid periods, an unexpected previous period,
overflow above 60,000 ppm, or a calibration gap above 32 s. A link that
does not interrupt cadence can preserve the history. USB changes are
not explicitly recorded in v1. Use battery-only data for comparisons.

The estimator uses absolute period changes rounded up in ppm to catch
instability in either direction. It keeps signed sum and sum of squares
for bias and dispersion analysis. Two epochs of 8,192 measurements
each have 32 u16 bins (zero, 30 upper edges 2,000 ppm apart, overflow).
Use the largest observation until there is support for the second largest.
For rank k from the top starting with zero, the minimum n satisfies
P(Binomial(n, 1 − coverage) ≤ k) ≤ 1 − confidence.

| Coverage | Confidence | Maximum | Second largest |
|---|---|---|---|
| 99% | 95% | 299 | 473 |
| 99% | 99% | 459 | 662 |
| 99.9% | 95% | 2995 | 4742 |
| 99.9% | 99% | 4603 | 6636 |

Take the larger of the current bin and selected rank, then add one
bin of experimental headroom. Widen immediately. Shrink at most 2,000
ppm per 32 consecutive lower targets, down to 10,000 ppm. These knobs
are exploratory. Default 99.9% / 95% needs 3,026 continuous observations
before a first reduction, about 25.2 h at 30 s each. This exceeds the
current run. A far shorter run can still expose invalid inputs or gaps.

The ranks assume independent samples at one fixed decision time.
Serial correlation, repeated decisions, censoring and temperature shifts
can violate these assumptions. A period change cannot certify RF readiness.
Do not enable automatic narrowing on the strength of this replay.

### Fast experimental fallback

The replay also prints fast_prior_ppm and fast_next_ppm. The optional
`fast-guard` build uses this recommendation through B, retaining the
longer estimator for comparison. It has not been deployed. Four valid
calibrations unlock the fast path. Take the largest absolute period change
in the last eight samples, double it and add 2,000 ppm, clamped from
10,000 ppm to stock. A spike widens immediately for future sleeps.
After the spike leaves the window the guard can shrink by at most
5,000 ppm per sample. All existing expiry, invalidation and link rules
apply. The multiplier and headroom are provisional. Abrupt changes
between samples remain undetectable until the next refresh. This is
an empirical protection over the 1% experiment, without a confidence claim.

## OD-139 leakage experiment

Keep the current card-out discharge as the baseline. Do not change the
pulls during the card comparison. The report of removal was at 18:09:34
CST on Dec 19, 2026, during run 20261219T235132Z. Its marker records
report time. Preserve the surrounding HA history even after the BLE
collector ends. Only the existing 5-minute HA statistics cover a long
enough time before this marker. The first successful BLE download covered
less than ten minutes preceding removal.

### Card comparison

Compare several hours of HA battery-voltage means in the same voltage
band across separate card-in and card-out discharges. Repeat with the
same card reinserted after power-off. Record card model, cold boot vs
removal while running, panel activity, temperature, USB, button activity,
link time, firmware and sleep residency. Discard charging, OTA, resets,
post-charge recovery and windows crossing a change. Compare mV/hour
and time through the band. Do not count voltage-derived percent as an
independent current measurement or subtract the presumed board floor
twice. A repeatable reversal exceeding the spread between identical
controls warrants a card-specific note in X4 device guidance. If it
persists, compare another card and a separate build that initializes
the card into SPI mode before display traffic. Keep GPIO12 high when
unselected. Never issue SD writes for this test.

### Input bias comparison

Build each arm with the same checkout using
`./build-sleep-diagnostics.sh /tmp/x4-ARM.bin --features FEATURE`.
These are diagnostic images. Leave the card out and use the default
EP426 active-high BUSY panel. Verify both the boot image and a normal
refresh, including BUSY assertion and release, before accepting each run.
Stop if refresh fails or the configured BUSY polarity differs. Neither
input may be driven as an output.

| FEATURE | GPIO7 MISO | GPIO6 BUSY |
|---|---|---|
| calibrated-guard | No pull | No pull |
| leak-miso | Pull up | No pull |
| leak-busy | No pull | Pull down |
| leak-miso,leak-busy | Pull up | Pull down |

The SPI HAL applies its default input configuration when attaching MISO.
The test passes a frozen GPIO input so that the pull-up survives attachment.
GPIO6 keeps the ordinary interrupt-driven BUSY wait. A pull against a
driven pin can increase drain. Confirm pad bias persists through light
sleep before interpreting a null result.

Use the fixed calibrated guard, 2 s advertising and unchanged button
polling. Run control, MISO, control, BUSY, control. Reverse order on
the next discharge and compare overlapping voltage ranges. Test both
together only after the single-pin tests. Label each capture with build
hash, arm and card state using the collector's --firmware option.
For six hours per arm run from the repo root:

```sh
uv run tools/x4-sleep/collect.py --pairs 36 --trace --firmware "$label"
```

Use the same probe schedule in each arm. In a fresh DuckDB session
inside a capture directory, run tools/x4-sleep/leakage.sql. For the
card-removal run only, execute this first:

```sql
SET VARIABLE sd_removed_at = (SELECT host_utc FROM 'markers-sd-removed.parquet');
```

The report reconstructs device time, omits five minutes either side of
removal, skips the first ten minutes of each boot and uses five-minute
medians of the last battery reading per normal refresh window. It
withholds slopes below four hours or 80% bucket coverage. Check trace.sql
for overwritten rows and report.sql for link outcomes. Missing traces
can bias a comparison. Use HA for continuity, keeping its coarser 10 mV
steps separate from the pre-quantization samples.

### Further isolation, one change at a time

1. Verify panel sleep command completion and GPIO5 reset high, GPIO21
   deselected, GPIO4 low, GPIO8 clock idle low and GPIO10 MOSI idle
   level after boot and refresh. Compare a no-refresh boot against
   normal boot after checking the initial panel state.
2. Check GPIO20 USB sense and the USB wake lock on disconnect. Audit
   unconnected pads and USB D+/D− sleep settings before changing pulls.
   Preserve boot straps, flash, power latch and USB recovery.
3. Compare SPI/DMA retained versus released between refreshes. Test ADC
   lifetime separately while preserving wake cadence and battery reads.
   Check ladder idle levels and temperature sensor duty cycle.
4. Account separately for the battery divider, latch bias, regulator,
   charger reverse leakage and flash standby. Compare a radio-off
   light-sleep control against the same workload with BLE enabled.
   Deep sleep and light sleep have different retained domains. A voltage
   slope alone cannot assign a current to an individual rail.
