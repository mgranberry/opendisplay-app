-- Run from one capture directory. Do not combine different boots by minute byte.
CREATE OR REPLACE VIEW events AS
SELECT * FROM read_parquet('events-*.parquet');

-- Include discovery failures and partial blocks, even when no link was made.
SELECT block_id, arm, countif(event='advert') AS callbacks,
       median(rssi) AS median_rssi,
       max(duration_ms) FILTER (event='discovered') AS discovery_ms,
       countif(event='discovery_timeout') AS discovery_timeouts,
       min(elapsed_ms) FILTER (event='link_up') -
          min(elapsed_ms) FILTER (event='connect_start') AS link_ms,
       max(duration_ms) FILTER (event='connected') AS ready_ms,
       countif(event='held') AS held,
       max(detail) FILTER (event LIKE '%_error') AS failure,
       max(duration_ms) FILTER (event='rediscovered') AS rediscovery_ms,
       countif(event='block_end') AS finished
FROM events WHERE block_id >= 0 GROUP BY block_id, arm ORDER BY block_id;

-- Each M report describes the preceding device minute, not the block of reception.
-- Deduplicate repeated advertisements in this short, single-boot experiment.
SELECT minute, min(host_utc) AS first_seen,
       max(timer_ms+bt_ms+gpio_ms+other_ms) AS awake_ms,
       max(ble_refused) AS ble_refused, max(entries) AS sleeps,
       max(button_us) AS button_us, max(peak_mhz) AS peak_mhz
FROM events WHERE tag IN ('P','E','M') GROUP BY minute ORDER BY minute;

-- Preserve gaps. A reset, stale report or nonpositive delta needs manual review.
WITH samples AS (
    SELECT observed_s, sleep_s, connected_s, min(host_utc) AS first_seen
    FROM events WHERE tag='X' GROUP BY ALL
)
SELECT *, observed_s-lag(observed_s) OVER w AS elapsed_delta,
       sleep_s-lag(sleep_s) OVER w AS sleep_delta,
       connected_s-lag(connected_s) OVER w AS connected_delta
FROM samples WINDOW w AS (ORDER BY first_seen) ORDER BY first_seen;

-- Host observations only. The connection probe stops scanning. Split each
-- block at scan_start/stop, exclude the 3 s fast boost window after scan resumes,
-- and never bridge blocks, gaps in scanning or capture runs.
CREATE OR REPLACE VIEW advert_gaps AS
WITH boundaries AS (
    SELECT *,
           countif(event IN ('scan_start','scan_stop')) OVER w AS segment,
           max(elapsed_ms) FILTER (event='scan_start') OVER w AS started_ms,
           last_value(CASE WHEN event IN ('scan_start','scan_stop') THEN event END
                      IGNORE NULLS) OVER w AS boundary
    FROM events
    WINDOW w AS (PARTITION BY run_id, address ORDER BY elapsed_ms, host_utc
                 ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)
), intervals AS (
    SELECT run_id, firmware, address, block_id, arm, segment, host_utc, elapsed_ms,
           elapsed_ms - lag(elapsed_ms) OVER w AS gap_ms,
           msd_hex = lag(msd_hex) OVER w AS same_payload, rssi
    FROM boundaries
    WHERE event='advert' AND boundary='scan_start' AND elapsed_ms >= started_ms + 3000
    WINDOW w AS (PARTITION BY run_id, address, block_id, segment ORDER BY elapsed_ms, host_utc)
)
SELECT *, same_payload AND gap_ms BETWEEN 900 AND 1100 AS near_idle
FROM intervals WHERE gap_ms IS NOT NULL;

-- Include the complete observed distribution. A large gap is ambiguous:
-- missed callbacks, a remote link or a transmitter pause can all produce it.
SELECT run_id, arm, block_id, count(*) AS gaps,
       round(avg(gap_ms), 1) AS mean_ms, round(var_samp(gap_ms), 1) AS variance_ms2,
       round(stddev_samp(gap_ms), 1) AS sd_ms, median(gap_ms) AS median_ms,
       quantile_disc(gap_ms, 0.95) AS p95_ms, max(gap_ms) AS max_ms,
       countif(gap_ms < 100) AS close_callbacks, countif(gap_ms > 3000) AS long_gaps
FROM advert_gaps GROUP BY GROUPING SETS ((run_id, arm, block_id), (run_id))
ORDER BY run_id, block_id NULLS LAST;

-- Heuristic only. Restricting the range truncates the tails. Never use this
-- sample to estimate deadline miss rates, clock drift or confidence bounds.
SELECT run_id, count(*) AS same_payload_near_1s, min(gap_ms) AS min_ms,
       median(gap_ms) AS median_ms, max(gap_ms) AS max_ms,
       round(stddev_samp(gap_ms), 2) AS sd_ms
FROM advert_gaps WHERE near_idle GROUP BY run_id;
