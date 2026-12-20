-- Run inside one --trace capture. If the card changed during the capture,
-- set sd_removed_at from the marker first (see X4 SLEEP-TRIAL.md).
-- Host time is the download. Reconstruct sample time from the device clock.
-- When single-image `leak-schedule` 'L' MSD frames are present, decode them
-- from raw `msd_hex` and segment windows per (run_id, boot_id, schedule_step,
-- schedule_arm) using device-relative time, excluding transition-crossing and
-- unobserved/ambiguous windows.
CREATE OR REPLACE TEMP VIEW leakage_intervals AS
WITH raw_events AS (
    SELECT * FROM read_parquet('events-*.parquet')
), unique_windows AS (
    SELECT *, (device_ms::BIGINT - end_ms + 4294967296) % 4294967296 AS age_ms,
           (end_ms::BIGINT - start_ms + 4294967296) % 4294967296 AS span_ms
    FROM raw_events
    WHERE event = 'window'
    QUALIFY row_number() OVER (PARTITION BY run_id, boot_id, seq ORDER BY elapsed_ms) = 1
), boots AS (
    SELECT DISTINCT run_id, boot_id, (boot_id & 65535) AS boot_lo16
    FROM unique_windows
), boot_suffix_counts AS (
    SELECT run_id, boot_lo16, count(*) AS boot_matches
    FROM boots
    GROUP BY run_id, boot_lo16
), raw_leak_frames AS (
    SELECT
        run_id,
        host_utc,
        ('0x' || substr(msd_hex, 5, 2))::INTEGER AS step,
        ('0x' || substr(msd_hex, 7, 2))::INTEGER AS arm_id,
        ('0x' || substr(msd_hex, 9, 2))::INTEGER AS gpio7_bits,
        ('0x' || substr(msd_hex, 11, 2))::INTEGER AS gpio6_bits,
        (
            ('0x' || substr(msd_hex, 13, 2))::BIGINT
            + ('0x' || substr(msd_hex, 15, 2))::BIGINT * 256
            + ('0x' || substr(msd_hex, 17, 2))::BIGINT * 65536
        ) * 1000 AS transition_ms,
        (
            ('0x' || substr(msd_hex, 19, 2))::INTEGER
            + ('0x' || substr(msd_hex, 21, 2))::INTEGER * 256
        ) AS boot_lo16
    FROM raw_events
    WHERE event = 'advert'
      AND msd_hex IS NOT NULL
      AND length(msd_hex) >= 22
      AND lower(substr(msd_hex, 3, 2)) = '4c'
), leak_steps_grouped AS (
    SELECT
        b.run_id,
        b.boot_id,
        f.step,
        max(bc.boot_matches) AS boot_matches,
        count(DISTINCT f.arm_id) AS arm_variants,
        count(DISTINCT f.transition_ms) AS trans_variants,
        count(DISTINCT f.gpio7_bits) AS g7_variants,
        count(DISTINCT f.gpio6_bits) AS g6_variants,
        min(f.arm_id) AS arm_id,
        min(f.gpio7_bits) AS gpio7_bits,
        min(f.gpio6_bits) AS gpio6_bits,
        min(f.transition_ms) AS step_start_ms,
        max(f.host_utc) AS last_advert_utc
    FROM raw_leak_frames f
    JOIN boots b ON b.run_id = f.run_id AND b.boot_lo16 = f.boot_lo16
    JOIN boot_suffix_counts bc ON bc.run_id = b.run_id AND bc.boot_lo16 = b.boot_lo16
    GROUP BY b.run_id, b.boot_id, f.step
), leak_steps AS (
    SELECT
        run_id,
        boot_id,
        step,
        CASE
            WHEN boot_matches > 1
              OR arm_variants > 1
              OR trans_variants > 1
              OR g7_variants > 1
              OR g6_variants > 1
              OR lead(step) OVER (PARTITION BY run_id, boot_id ORDER BY step) > step + 1
              OR lead(step_start_ms) OVER (PARTITION BY run_id, boot_id ORDER BY step) <= step_start_ms
            THEN 'ambiguous'
            WHEN arm_id NOT IN (0, 1, 2, 3) THEN 'unknown'
            WHEN (gpio7_bits & 3) <> (CASE WHEN arm_id IN (1, 3) THEN 1 ELSE 0 END)
              OR (gpio6_bits & 3) <> (CASE WHEN arm_id IN (2, 3) THEN 2 ELSE 0 END)
            THEN 'pull_mismatch'
            WHEN (gpio7_bits & 4) = 0
              OR (gpio6_bits & 4) = 0
              OR (
                  (gpio7_bits & 8) <> 0
                  AND (
                      ((gpio7_bits >> 4) & 3) <> (CASE WHEN arm_id IN (1, 3) THEN 1 ELSE 0 END)
                      OR (gpio7_bits & 64) = 0
                  )
              )
              OR (
                  (gpio6_bits & 8) <> 0
                  AND (
                      ((gpio6_bits >> 4) & 3) <> (CASE WHEN arm_id IN (2, 3) THEN 2 ELSE 0 END)
                      OR (gpio6_bits & 64) = 0
                  )
              )
            THEN 'pad_config_mismatch'
            WHEN arm_id = 0 THEN 'control'
            WHEN arm_id = 1 THEN 'miso_up'
            WHEN arm_id = 2 THEN 'busy_down'
            WHEN arm_id = 3 THEN 'both'
            ELSE 'unknown'
        END AS arm_name,
        gpio7_bits,
        gpio6_bits,
        step_start_ms,
        lead(step_start_ms) OVER (
            PARTITION BY run_id, boot_id ORDER BY step
        ) AS step_end_ms,
        last_advert_utc
    FROM leak_steps_grouped
), scheduled_runs AS (
    SELECT DISTINCT run_id FROM raw_leak_frames
), timed AS (
    SELECT w.*,
           w.host_utc - w.age_ms * INTERVAL 1 MILLISECOND AS sampled,
           getvariable('sd_removed_at')::TIMESTAMPTZ AS removed,
           (sr.run_id IS NOT NULL OR lower(coalesce(w.firmware, '')) LIKE '%leak-schedule%') AS has_schedule
    FROM unique_windows w
    LEFT JOIN scheduled_runs sr ON sr.run_id = w.run_id
), assigned AS (
    SELECT
        t.*,
        s.step AS matched_step,
        s.arm_name AS matched_arm,
        s.gpio7_bits,
        s.gpio6_bits,
        s.step_start_ms,
        s.step_end_ms,
        s.last_advert_utc,
        count(s.step) OVER (PARTITION BY t.run_id, t.boot_id, t.seq) AS match_count
    FROM timed t
    LEFT JOIN leak_steps s
      ON t.has_schedule
     AND s.run_id = t.run_id
     AND s.boot_id = t.boot_id
     AND t.end_ms > s.step_start_ms
     AND (s.step_end_ms IS NULL OR t.start_ms < s.step_end_ms)
)
SELECT
    *,
    CASE
        WHEN removed IS NULL THEN 'unchanged'
        WHEN sampled < removed - INTERVAL 5 MINUTE THEN 'card in'
        WHEN sampled - span_ms * INTERVAL 1 MILLISECOND >= removed + INTERVAL 5 MINUTE THEN 'card out'
        ELSE 'transition'
    END AS card,
    CASE
        WHEN NOT has_schedule THEN NULL
        WHEN match_count = 1
             AND start_ms >= step_start_ms + 1000
             AND (
                 (step_end_ms IS NOT NULL AND end_ms <= step_end_ms)
                 OR (step_end_ms IS NULL AND sampled <= last_advert_utc - INTERVAL 2 MINUTE)
             )
        THEN matched_step
        ELSE NULL
    END AS schedule_step,
    CASE
        WHEN NOT has_schedule THEN 'unscheduled'
        WHEN match_count = 0 THEN 'unobserved'
        WHEN match_count > 1 THEN 'transition'
        WHEN start_ms < step_start_ms + 1000
             OR (step_end_ms IS NOT NULL AND end_ms > step_end_ms)
        THEN 'transition'
        WHEN step_end_ms IS NULL AND sampled > last_advert_utc - INTERVAL 2 MINUTE
        THEN 'unobserved'
        ELSE matched_arm
    END AS schedule_arm
FROM assigned
QUALIFY row_number() OVER (PARTITION BY run_id, boot_id, seq ORDER BY matched_step NULLS LAST) = 1;

-- Inspect exclusions, pad readbacks, and gaps before comparing slopes.
SELECT firmware, run_id, boot_id, card, schedule_step, schedule_arm,
       min(gpio7_bits) AS gpio7_bits, min(gpio6_bits) AS gpio6_bits,
       min(sampled) AS first_sampled, max(sampled) AS last_sampled,
       count(*) AS windows,
       countif(reason = 'refresh' AND battery_count > 0) AS battery_windows,
       max(seq) - min(seq) + 1 - count(*) AS missing_inside_segment
FROM leakage_intervals
GROUP BY firmware, run_id, boot_id, card, schedule_step, schedule_arm
ORDER BY run_id, boot_id, schedule_step NULLS LAST, min(sampled);

-- Equal weight per five-minute median. Suppress slopes for short or sparse arms,
-- and never pool across schedule steps, transitions, pull mismatches, or unobserved/ambiguous arms.
WITH buckets AS (
    SELECT firmware, run_id, boot_id, card, schedule_step, schedule_arm,
           time_bucket(INTERVAL 5 MINUTE, sampled) AS bucket,
           median(battery_last_mv) AS mv
    FROM leakage_intervals
    WHERE card <> 'transition'
      AND schedule_arm NOT IN ('transition', 'unobserved', 'ambiguous', 'pull_mismatch', 'pad_config_mismatch', 'unknown')
      AND reason = 'refresh'
      AND battery_count > 0
      AND span_ms BETWEEN 20000 AND 35000
      AND start_ms >= 600000
    GROUP BY ALL
), summary AS (
    SELECT firmware, run_id, boot_id, card, schedule_step, schedule_arm,
           count(*) AS buckets,
           date_diff('minute', min(bucket), max(bucket)) + 5 AS minutes,
           min(mv) AS low_mv, max(mv) AS high_mv,
           regr_slope(mv, epoch(bucket) / 3600) AS slope
    FROM buckets
    GROUP BY firmware, run_id, boot_id, card, schedule_step, schedule_arm
)
SELECT firmware, run_id, boot_id, card, schedule_step, schedule_arm,
       buckets, minutes, low_mv, high_mv,
       CASE WHEN minutes >= 240 AND buckets * 5 >= minutes * 0.8
            THEN round(slope, 2) END AS mv_per_hour
FROM summary
ORDER BY run_id, boot_id, schedule_step NULLS LAST, schedule_arm;
