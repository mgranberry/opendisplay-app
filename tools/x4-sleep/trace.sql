-- Run in one --trace directory. host_utc timestamps the download, not the sleep.
CREATE OR REPLACE VIEW trace_events AS SELECT * FROM read_parquet('events-*.parquet');
CREATE OR REPLACE VIEW windows AS
SELECT * FROM trace_events WHERE event='window'
QUALIFY row_number() OVER (PARTITION BY run_id, boot_id, seq ORDER BY elapsed_ms)=1;

SELECT event, count(*) AS events, sum(overwritten) AS lost_windows,
       max(duration_ms) AS max_ms, max(detail) AS last_detail
FROM trace_events WHERE event LIKE 'trace_%' GROUP BY event;

-- Calibration observations, including failures. Dispersion includes quantization.
SELECT boot_id, count(*) AS attempts, count(new_q19) AS ready,
       min(calibration_us) AS min_conversion_us, max(calibration_us) AS max_conversion_us,
       median(adc_overlap_us) AS median_adc_us, min(adc_overlap_us) AS min_adc_us,
       round(avg(residual_ppm), 1) AS mean_ppm, round(stddev_samp(residual_ppm), 1) AS sd_ppm,
       round(max(abs(residual_ppm)), 1) AS peak_abs_ppm
FROM windows WHERE reason='refresh' GROUP BY boot_id;

-- Controller phase 3 completion is a proxy. Do not interpret negative lead
-- as a missed packet. Window extrema are not individual event percentiles.
SELECT boot_id, count(*) AS intervals, sum(samples) AS controller_sleeps,
       sum(short_guard) AS short_sleeps, sum(negative_lead) AS negative,
       sum(missing_restore) AS no_restore, sum(hci_wakes) AS hci,
       min(min_mac_gap_us) AS min_mac_gap_us, max(max_sync_us) AS max_sync_us,
       min(min_lead_us) AS min_lead_us, max(max_lead_us) AS max_lead_us
FROM windows GROUP BY boot_id;

SELECT boot_id, seq, start_ms, end_ms, reason, round(residual_ppm, 1) AS ppm,
       samples, short_guard, min_lead_us, worst_sleep_us, worst_guard_us, worst_age_ms,
       battery_count, battery_min_mv, battery_max_mv, battery_last_mv
FROM windows ORDER BY boot_id, seq;
