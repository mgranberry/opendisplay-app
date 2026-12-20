-- Run inside one --trace capture. If the card changed during the capture,
-- set sd_removed_at from the marker first (see X4 SLEEP-TRIAL.md).
-- Host time is the download. Reconstruct sample time from the device clock.
CREATE OR REPLACE TEMP VIEW leakage_intervals AS
WITH unique_windows AS (
    SELECT *, (device_ms::BIGINT - end_ms + 4294967296) % 4294967296 AS age_ms,
           (end_ms::BIGINT - start_ms + 4294967296) % 4294967296 AS span_ms
    FROM read_parquet('events-*.parquet')
    WHERE event = 'window'
    QUALIFY row_number() OVER (PARTITION BY run_id, boot_id, seq ORDER BY elapsed_ms) = 1
), timed AS (
    SELECT *, host_utc - age_ms * INTERVAL 1 MILLISECOND AS sampled,
           getvariable('sd_removed_at')::TIMESTAMPTZ AS removed
    FROM unique_windows
)
SELECT *, CASE
    WHEN removed IS NULL THEN 'unchanged'
    WHEN sampled < removed - INTERVAL 5 MINUTE THEN 'card in'
    WHEN sampled - span_ms * INTERVAL 1 MILLISECOND >= removed + INTERVAL 5 MINUTE THEN 'card out'
    ELSE 'transition'
END AS card
FROM timed;

-- Inspect exclusions and gaps before comparing slopes. The final battery
-- sample can precede the window end by one power sampling period.
SELECT firmware, boot_id, card, min(sampled), max(sampled), count(*) AS windows,
       countif(reason = 'refresh' AND battery_count > 0) AS battery_windows,
       max(seq) - min(seq) + 1 - count(*) AS missing_inside_segment
FROM leakage_intervals GROUP BY firmware, boot_id, card ORDER BY min(sampled);

-- Equal weight per five-minute median. Suppress slopes for short or sparse runs.
WITH buckets AS (
    SELECT firmware, boot_id, card, time_bucket(INTERVAL 5 MINUTE, sampled) AS bucket,
           median(battery_last_mv) AS mv
    FROM leakage_intervals
    WHERE card <> 'transition' AND reason = 'refresh' AND battery_count > 0
      AND span_ms BETWEEN 20000 AND 35000 AND start_ms >= 600000
    GROUP BY ALL
), summary AS (
    SELECT firmware, boot_id, card, count(*) AS buckets,
           date_diff('minute', min(bucket), max(bucket)) + 5 AS minutes,
           min(mv) AS low_mv, max(mv) AS high_mv,
           regr_slope(mv, epoch(bucket) / 3600) AS slope
    FROM buckets GROUP BY firmware, boot_id, card
)
SELECT firmware, boot_id, card, buckets, minutes, low_mv, high_mv,
       CASE WHEN minutes >= 240 AND buckets * 5 >= minutes * 0.8
            THEN round(slope, 2) END AS mv_per_hour
FROM summary ORDER BY firmware, boot_id, card;
