# Specification: Minimum-Roundtrip Incremental Update Solver for OpenDisplay Senders

**Status:** Draft  
**Target Scope:** Host/Sender Pipeline (`py-opendisplay` / Rust sender library)  
**Protocol Compatibility:** OpenDisplay Firmware 2.x (`0x0070`, `0x0076`, `0x0080`) & Firmware 3.0 Flex/Drive (`0x0085`, `0xB1` display descriptors)

---

## 1. Overview & Motivation

Minimizing pixel bounding-box area or raw uncompressed byte volume does not minimize transfer latency on OpenDisplay devices. Transport time and radio wake duration are governed by **quantized application-level roundtrips** (`START`/`END` framing + `PIPE_WRITE` selective-ACK windows) and **panel scan-order quirks** (`COLUMN_MAJOR`, `HALVES`, `FOLD`, `INTERLEAVE`, and multi-plane packing).

Because OpenDisplay caps compressed transfers at raw `zlib` with a **512-byte sliding window** (`wbits=9`, no preset dictionary), exact trial compression of candidate regions takes microseconds to <1 ms on a host CPU. This specification defines a deterministic, 4-stage host-side solver that partitions dirty screen regions—or selects a full-frame differential/hold-code upload—to minimize total BLE/LAN roundtrips while respecting controller RAM geometry and ghosting limits.

### Non-Goals
* Firmware-side changes or new wire opcodes (operates strictly within existing `0x0070`/`0x0076`/`0x0080`/`0x0085` contracts).
* Lossy pixel dropping (all dirty pixels outside dither-locked clean background must be rendered bit-accurately).

---

## 2. Inputs & State Contract

### 2.1 Transport Parameters (`TransportConfig`)
| Field | Type | Default (BLE) | Description |
|---|---|---|---|
| `frame_payload_bytes` ($F$) | `u16` | `244` | Max `PIPE_WRITE` (`0x0080`) data payload per packet (`MTU - 3 - header`). |
| `blocks_per_ack` ($N$) | `u8` | `8` | Negotiated packets per `0x0081` SACK window (typically `8..=32`). |
| `setup_roundtrips` ($R_{\text{setup}}$) | `u8` | `2` | Fixed control roundtrips per distinct write transaction (`START` + `END`). |
| `proxy_single_window_bias` ($\lambda_{\text{proxy}}$) | `u8` | `1` (`0` on LAN) | Soft roundtrip penalty applied when any single region exceeds 1 SACK window ($W = N \cdot F$), mitigating ESPHome BLE proxy SACK stalls. |
| `supports_zlib` | `bool` | `true` | Whether the target firmware build accepts `wbits=9` `zlib` streams. |

Derived window capacity:
$$W = N \cdot F \quad \text{(bytes per SACK roundtrip)}$$

### 2.2 Panel Descriptor (`PanelGeometry`)
Extracted from the device's Flex display configuration (`0xB1` / `DisplayConfig`):
* `width`, `height`: Logical panel dimensions in pixels.
* `color_scheme`: `MONO` (1 bpp), `BWR` / `BWY` / `GRAY4` (2× 1 bpp planes), `BWRY` (2 bpp packed), `SPECTRA6` (4 bpp packed), etc.
* `frame_scan`: Bitmask of `COLUMN_MAJOR (0x01)`, `MIRROR_X (0x02)`, `MIRROR_Y (0x04)`, `LSB_FIRST (0x08)`.
* `frame_split`: `NONE (0)` or `HALVES (1)` with `part_width` and `part_stride`.
* `row_order`: `LINEAR (0)`, `FOLD (1)`, or `INTERLEAVE (2)`.
* `partial_mode`:
  * `NONE`: Full-frame writes only (`0x0070` / `0x0085` full).
  * `FULL_FRAME_HOLD`: Full-frame differential write supporting a per-pixel `HOLD` / no-op code (`partial_update_support == 2` or `0x0085` hold-capable LUT).
  * `WINDOWED`: Arbitrary byte-aligned sub-rectangle writes (`0x0076` or windowed `0x0085`).
  * `WINDOWED_AND_HOLD`: Supports both sub-rectangle writes and full-frame hold-code writes.
* `gate_axis`: Physical gate-scan axis in panel coordinates (`U` or `V`), used as a refresh-time tie-breaker.

### 2.3 Persistent Tracker (`PartialState`)
Maintained per target device across frames:
* `committed_quantized_fb`: Exact palette-indexed `(width × height)` buffer currently latched in panel SRAM.
* `tile_partial_counts`: 2D grid (`16×16` px logical tiles) counting consecutive partial updates since the last full cleaning refresh.
* `max_partials_per_tile`: Threshold (default `12`) before forcing a full-frame clean pass to clear EPD ghosting and `OLD`/`NEW` SRAM drift.
* `fb_valid`: Boolean; if `false` (cold boot, reboot detected, or last transfer NACKed/timed out), solver MUST bypass incremental solving and emit a full clean frame.

---

## 3. Coordinate Spaces & Alignment Constraints

All candidate region extraction and merging MUST occur in **Panel Stream Space $(u, v)$**, never in raw logical $(x, y)$ image space.

### 3.1 Logical $(x, y) \to$ Panel $(u, v)$ Transform
1. Apply `MIRROR_X` ($x' = \text{width} - 1 - x$) and `MIRROR_Y` ($y' = \text{height} - 1 - y$).
2. Apply `COLUMN_MAJOR`:
   * If unset (`ROW_MAJOR`): $u = x'$, $v = y'$, $U_{\max} = \text{width}$, $V_{\max} = \text{height}$.
   * If set (`COLUMN_MAJOR`): $u = y'$, $v = x'$, $U_{\max} = \text{height}$, $V_{\max} = \text{width}$.

Here, **$u$ is always the fast-scan bit-packed axis** (contiguous bits/bytes in the stream) and **$v$ is always the slow scanline axis**.

### 3.2 Mandatory Lattice & Topology Rules
Every candidate box $r = [u_0, u_1) \times [v_0, v_1)$ in panel space MUST satisfy:

1. **Fast-Axis Byte Alignment:** Let $P_{\text{byte}} = 8 / \text{bpp\_per\_plane}$ (`8` for 1 bpp and 2-plane 1 bpp schemes; `4` for 2 bpp; `2` for 4 bpp). Snap $u_0$ down and $u_1$ up to integer multiples of $P_{\text{byte}}$:
   $$u_0 \leftarrow \left\lfloor \frac{u_0}{P_{\text{byte}}} \right\rfloor P_{\text{byte}}, \qquad u_1 \leftarrow \left\lceil \frac{u_1}{P_{\text{byte}}} \right\rceil P_{\text{byte}}$$
2. **`row_order: INTERLEAVE (2)` Alignment:** Snap $v_0$ down to an even index (`v0 & ~1`) and $v_1$ up to an even index (`(v1 + 1) & ~1`) so interleaved row pairs $(2k+1, 2k)$ are never split.
3. **`row_order: FOLD (1)` Restriction:** Folded gate order emits scanlines as $V_{\max}-1, 0, V_{\max}-2, 1, \dots$. Disjoint $v$ indices interleave in the stream, invalidating contiguous sub-rectangle addressing unless hardware windowing explicitly accepts physical gate ranges. When `row_order == FOLD`, disable `WINDOWED` candidates and restrict the solver to full-frame (`HOLD` or standard) encoding serialized in folded order.
4. **`frame_split: HALVES (1)` Seam Clipping:** When dual-CS master/slave split is active at seam $U_{\text{seam}} = \text{part\_width}$, a logical box spanning $u_0 < U_{\text{seam}} < u_1$ maps to two non-contiguous RAM segments.
   * Sub-rectangle candidates MUST be split at $U_{\text{seam}}$ and forbidden from merging across $U_{\text{seam}}$.
   * Only a full-frame transaction (`[0, U_max) × [0, V_max)`) may cross $U_{\text{seam}}$.

---

## 4. Cost Model & Lexicographic Objective

For a candidate plan $\mathcal{P} = \{r_1, \dots, r_k\}$ (where $k=1$ may be either a single sub-rectangle or a full-frame write), let $B(r_i)$ be the exact wire payload byte length of region $r_i$:
$$B(r_i) = \min\Big( B_{\text{raw}}(r_i), \; B_{\text{zlib}, w=9}(r_i) \Big) + H_{\text{cmd}}$$
where $H_{\text{cmd}}$ is the sub-command header overhead included in the data stream (if applicable) and compression is enabled per region only when $B_{\text{zlib}, w=9}(r_i) < B_{\text{raw}}(r_i)$ (if protocol flags permit per-write raw fallback).

### 4.1 Primary Cost: Quantized Roundtrips
$$R(\mathcal{P}) = \sum_{i=1}^{k} \left( R_{\text{setup}} + \left\lceil \frac{B(r_i)}{W} \right\rceil \right)$$

With optional single-window proxy cliff penalty:
$$R_{\text{eff}}(\mathcal{P}) = R(\mathcal{P}) + \lambda_{\text{proxy}} \cdot \sum_{i=1}^{k} \mathbb{I}\big[ B(r_i) > W \big]$$

### 4.2 Secondary Tie-Breakers
When two candidate partitions achieve identical $R_{\text{eff}}(\mathcal{P})$, break ties lexicographically by minimizing:
1. **Active Gate-Line Span ($G(\mathcal{P})$):** Sum of spans along the physical gate-clocked axis across transactions, plus per-refresh LUT startup overhead $G_{\text{lut}}$ if regions are not batched into one `REFRESH` trigger:
   $$G(\mathcal{P}) = \sum_{i=1}^{k} \Big( G_{\text{lut}} + \text{gate\_span}(r_i) \Big)$$
   *(Rationale: EPD source columns latch in parallel, whereas gate rows clock sequentially; merging boxes that share the same gate rows adds near-zero physical panel refresh latency).*
2. **Total Wire Bytes ($B_{\text{total}}(\mathcal{P})$):** $\sum_{i=1}^{k} B(r_i)$, minimizing radio airtime and `uzlib` CPU cycles on the MCU within the winning roundtrip tier.

Full minimization tuple:
$$\mathcal{J}(\mathcal{P}) = \Big( R_{\text{eff}}(\mathcal{P}), \; G(\mathcal{P}), \; B_{\text{total}}(\mathcal{P}) \Big)$$

---

## 5. Four-Stage Solver Pipeline

### Stage 0: Upstream Dither Isolation & Drift Check
1. **Validity & Ghosting Check:**
   * If `!state.fb_valid`, emit a full-frame clean update immediately.
   * Compute raw RGB/indexed pixel diff mask $M_{\text{raw}}(x, y) = \mathbb{I}[I_{\text{new}}(x,y) \neq I_{\text{prev\_src}}(x,y)]$.
   * Dilate $M_{\text{raw}}$ by a `1 px` Chebyshev radius ($3 \times 3$ kernel) to form active dither mask $M_{\text{dither}}$ (allows clean anti-aliased edge transitions without letting Floyd-Steinberg/Atkinson error ripple across static background).
2. **Locked Quantization:**
   * Run dithering/quantization on $I_{\text{new}}$, then overwrite all pixels where $M_{\text{dither}}(x,y) == 0$ with `state.committed_quantized_fb[x, y]`.
   * Compute exact quantized diff mask $M(x, y) = \mathbb{I}[Q_{\text{new}}(x,y) \neq \text{committed\_quantized\_fb}(x,y)]$.
   * If $M$ is empty, return `UpdatePlan::NoOp`.
   * If any dirty `16×16` tile has `tile_partial_counts[t] + 1 > max_partials_per_tile`, force a full-frame clean update and reset `tile_partial_counts` to `0`.

### Stage 1: Full-Frame Baseline & Optimal 1-Window Early Exit
1. Serialize full-frame payload(s) in exact panel stream order (`frame_scan`, `frame_split`, `row_order`, bitplanes) and compress with `zlib` (`wbits=9`, `level=6` or `9`, `Z_DEFAULT_STRATEGY`):
   * Always evaluate `Plan_FullStandard` (new pixel values everywhere) if full-frame partial LUT or standard refresh is valid.
   * If `partial_mode` supports `HOLD`, construct the hold-masked buffer (every pixel with $M(x,y) == 0$ replaced by the panel's `HOLD` symbol) and compress to obtain $B_{\text{hold}}$.
2. **Immediate Optimal Termination:**
   * Because any non-empty update requires at least $k=1$ transaction and at least 1 data window, $R_{\min} = R_{\text{setup}} + 1$ is the global theoretical lower bound.
   * If `partial_mode` supports `HOLD` and $B_{\text{hold}} \le W$:
     * If `partial_mode != WINDOWED_AND_HOLD`, return `Plan_FullHold` immediately.
     * Even when `WINDOWED_AND_HOLD` is available, `Plan_FullHold` already achieves the global minimum roundtrips $R_{\text{setup}} + 1$ with zero proxy cliff penalty; only proceed to Stages 2–3 if minimizing physical gate span $G(\mathcal{P})$ on sub-window controllers is prioritized.

### Stage 2: Stream-Space Tile Binning & Seed Extraction
*(Skipped if `partial_mode` does not support `WINDOWED`, or `row_order == FOLD`)*
1. Transform dirty pixels $M(x,y) == 1$ to $(u, v)$ and bin into coarse alignment-compatible tiles of size $\Delta_u = \max(P_{\text{byte}}, 8\text{ px})$ by $\Delta_v = 8\text{ rows}$ (never crossing $U_{\text{seam}}$ when `frame_split == HALVES`).
2. Extract 8-connected components of dirty tiles within each half-panel and compute tight lattice-snapped bounding boxes $\{r_1, \dots, r_m\}$.
3. **Seed Cap (`K_MAX = 16`):** If $m > 16$, repeatedly merge the pair of boxes within the same half-panel that minimizes dead-area addition $\text{Area}(r_i \sqcup r_j) - \text{Area}(r_i) - \text{Area}(r_j)$ until $m \le 16$.
4. Score each seed box $r_i$ with **exact** `zlib(wbits=9)` on its serialized stream slice (at most 16 tiny buffers; total CPU < 0.2 ms).

### Stage 3: Exact Agglomerative Merge Search
With $m \le 16$ lattice-aligned seed boxes:
1. Initialize current partition $\mathcal{P}^{(m)} = \{r_1, \dots, r_m\}$ and record $\mathcal{J}(\mathcal{P}^{(m)})$.
2. Maintain a pairwise merge cache `MergeCost[(i, j)]` for all valid same-half pairs $(r_i, r_j)$:
   * Candidate bounding box $r_{ij} = \text{bbox}(r_i, r_j)$ (already lattice-aligned by closure of min/max on multiples).
   * **Fast Lower-Bound Prune:** Before running `zlib` on $r_{ij}$, note that merging reduces transaction count by 1 (saving at most $R_{\text{setup}} + 1$ roundtrips if one box was 1 window, or more generally saving $R(\{r_i\}) + R(\{r_j\}) - R(\{r_{ij}\})$). Even without pruning, for $m \le 16$ there are at most $\binom{16}{2} = 120$ initial pairs and at most $14$ new pairs created per merge step ($\le 330$ small rect compressions worst-case, or $\le 30$ if pruned by dead-byte threshold).
   * **512-Byte Block Surrogate Prune (Optional Fast Gate):** If dead background bytes inside $r_{ij} \setminus (r_i \cup r_j)$ exceed $2 \cdot (R_{\text{setup}} + 1) \cdot W$ *and* the background buffer in $r_{ij}$ has mean 512-byte chunk byte-transition rate $> 0.35$ (dithered photographic background), skip exact `zlib` evaluation on $(r_i, r_j)$ unless forced at small $k$.
   * Otherwise, serialize $r_{ij}$ and run exact `zlib(wbits=9)` once to cache $B(r_{ij})$ and $\Delta \mathcal{J}(i, j) = \mathcal{J}\big(\mathcal{P} \setminus \{r_i, r_j\} \cup \{r_{ij}\}\big) - \mathcal{J}(\mathcal{P})$.
3. **Greedy Reduction Loop:** While $|\mathcal{P}| > 1$ (and merges within half-panels remain):
   * Select valid pair $(i^*, j^*)$ minimizing $\mathcal{J}\big(\mathcal{P} \setminus \{r_i, r_j\} \cup \{r_{ij}\}\big)$ (note: allow slightly non-monotonic intermediate merges so multi-way cluster collapses are still explored down to $k=1$).
   * Replace $r_{i^*}, r_{j^*}$ with $r_{i^*j^*}$, compute `MergeCost` from $r_{i^*j^*}$ to remaining boxes (at most $k-2$ evaluations), and record the new partition $\mathcal{P}^{(k-1)}$.
4. **Global Winner Selection:** Compare $\mathcal{J}$ across all recorded partitions $\{\mathcal{P}^{(m)}, \mathcal{P}^{(m-1)}, \dots\}$ **and** Stage 1's `Plan_FullHold` / `Plan_FullStandard`. Emit the plan with the minimum lexicographic $\mathcal{J}$.
5. **Execution Ordering & Commit:**
   * If the winning plan contains $k > 1$ windowed writes and the firmware supports deferred refresh (`refresh=false` on writes `1..k-1`, `refresh=true` on write `k`, or explicit refresh command), batch panel refresh to the final box.
   * Update `state.committed_quantized_fb` and increment `state.tile_partial_counts` for touched tiles **only after** transport ACK confirmation.

---

## 6. Reference Pseudocode

```python
def solve_incremental_update(
    new_rgb: ImageBuffer,
    panel: PanelGeometry,
    transport: TransportConfig,
    state: PartialState,
) -> UpdatePlan:
    if not state.fb_valid or panel.partial_mode == PartialMode.NONE:
        quantized = quantize_and_dither(new_rgb, panel)
        payload = compress_best(serialize_full(quantized, panel), transport)
        return UpdatePlan.full_clean(payload, quantized)

    # Stage 0: Dither lock & ghosting ceiling
    dither_mask = dilate_3x3(new_rgb != state.prev_rgb)
    quantized = quantize_and_dither(new_rgb, panel)
    quantized = where(dither_mask, quantized, state.committed_quantized_fb)

    diff_mask = quantized != state.committed_quantized_fb
    if not diff_mask.any():
        return UpdatePlan.noop()

    if state.would_exceed_ghosting_budget(diff_mask):
        payload = compress_best(serialize_full(quantized, panel), transport)
        return UpdatePlan.full_clean(payload, quantized)

    W = transport.blocks_per_ack * transport.frame_payload_bytes
    candidates: list[UpdatePlan] = []

    # Stage 1: Full-frame hold / differential baseline
    if panel.supports_full_hold():
        hold_buf = where(diff_mask, quantized, panel.HOLD_CODE)
        hold_payload = compress_best(serialize_full(hold_buf, panel), transport)
        hold_plan = UpdatePlan.full_partial(hold_payload, quantized, panel)
        candidates.append(hold_plan)

        # Theoretical global roundtrip minimum achieved (1 SACK window)
        if len(hold_payload.bytes) <= W and not panel.supports_windowed():
            return hold_plan

    # Stage 2: Windowed extraction in panel stream coordinates (u, v)
    if panel.supports_windowed() and panel.row_order != RowOrder.FOLD:
        uv_mask = transform_to_panel_uv(diff_mask, panel)
        boxes = extract_aligned_components(uv_mask, panel, max_seeds=16)

        scored_boxes = [
            score_box(b, quantized, panel, transport) for b in boxes
        ]
        partition = Partition(scored_boxes)
        candidates.append(UpdatePlan.from_partition(partition, quantized, panel, transport))

        # Stage 3: Agglomerative merge search
        while partition.has_valid_same_half_pairs(panel):
            best_next = None
            for i, j in partition.valid_pairs(panel):
                merged_rect = bbox_union(partition[i].rect, partition[j].rect)
                merged_box = score_box(merged_rect, quantized, panel, transport)
                trial = partition.replace_pair(i, j, merged_box)
                if best_next is None or trial.cost(panel, transport) < best_next.cost(panel, transport):
                    best_next = trial
            partition = best_next
            candidates.append(UpdatePlan.from_partition(partition, quantized, panel, transport))

    return min(candidates, key=lambda plan: plan.cost_tuple(panel, transport))
```

---

## 7. `zlib` Configuration Requirements

To guarantee wire compatibility with OpenDisplay's constrained `uzlib` / `tinfl` streaming decompressor (`512-byte` dictionary RAM cap):
* **`wbits`:** MUST be `9` (raw `zlib` wrapper with 512-byte LZ77 window; `CM=8`, `CINFO=1` in the 2-byte `zlib` header `0x18 ..`). Never emit `wbits=10..15`—firmware with a 512-byte ring buffer will either reject `CINFO > 1` or corrupt back-references > 512 bytes.
* **`level`:** `6` for sub-box search evaluations (`level=9` optional for the winning final payload(s); with a 512-byte window, hash chains are short so `level=9` adds negligible CPU).
* **Per-Plane Continuity:** For two-plane schemes (`BWR`, `BWY`, `GRAY4`), serialize Plane 0 followed immediately by Plane 1 into a **single** `zlib(wbits=9)` stream per write command (matching firmware expectation), rather than concatenating two separate `zlib` streams.

---

## 8. Verification & Test Matrix

| Test Case | Panel Config | Scene Update | Expected Solver Decision |
|---|---|---|---|
| **1. Clock Digit Tick** | `800×480` 1 bpp, `ROW_MAJOR`, `WINDOWED` | Single `64×48` region changes (`384 B` raw) | `k=1` sub-rectangle, `1` SACK window (`R = R_setup + 1`). |
| **2. Opposite Corners Over Dithered Photo** | `800×480` 1 bpp, `ROW_MAJOR`, `WINDOWED`, `N=8` (`W=1952 B`) | Two `64×64` badges at `(0,0)` and `(736,416)` over high-entropy dithered background (`~38 KB` incompressible merged box) | `k=2` separate sub-rectangles (`2 × (R_setup + 1) = 6` RTs) beats merged box (`R_setup + 20 = 22` RTs). |
| **3. Opposite Corners Over Solid White** | `800×480` 1 bpp, `ROW_MAJOR`, `WINDOWED`, `N=8` | Same two `64×64` badges over solid white background | `k=1` merged box (`zlib(wbits=9)` collapses white scanlines to `< 1.9 KB`, `R = 3` RTs vs `6` RTs split). |
| **4. Dual-CS Seam Straddle** | `960×680` `HALVES` (`part_width=480`), `WINDOWED_AND_HOLD` | Center modal `320×200` straddling `x=480` | Never emits a sub-rect crossing `u=480`; chooses between `k=2` seam-clipped sub-rects (`6` RTs) vs `k=1` full-frame `HOLD` (`3–4` RTs). |
| **5. Scan-Axis Anisotropy** | `800×480` `COLUMN_MAJOR` vs `ROW_MAJOR`, `FULL_FRAME_HOLD` | `800×24` horizontal status bar | `ROW_MAJOR` compresses full-frame hold to `1` window; `COLUMN_MAJOR` sees fragmented 24-px runs per column and prefers a `k=1` sub-rect if `WINDOWED` is available. |
| **6. Folded Gate Panel** | `row_order: FOLD` | Small corner icon | Windowed path disabled; emits `Plan_FullHold` (or `Plan_FullStandard`) serialized in folded row order. |
| **7. Dither Ripple Regression** | Any panel, Floyd-Steinberg enabled | `12×12` text char changes next to mid-gray gradient | `Stage 0` dither lock confines `diff_mask` to `14×14` box instead of cascading across entire gradient. |
| **8. Ghosting Ceiling Override** | `max_partials_per_tile = 12` | 13th consecutive tick on same clock digit | Solver overrides sub-rect with `Plan_FullClean` and resets tile counters to `0`. |
| **9. Transport NACK Recovery** | Any incremental plan | Packet timeout / NACK during `PIPE_WRITE` | `state.committed_quantized_fb` remains unmutated (or `fb_valid = false` if partial SRAM write occurred); next update forces clean recovery. |

---

## 9. Acceptance Criteria & Performance Targets

* **Solver Overhead:** `< 2.0 ms` p95 on desktop/server Python (using C `zlib.compressobj(wbits=9)`) and `< 0.5 ms` p95 in Rust (`flate2` / `zlib-rs`) for an `800×480` 2-plane frame with up to 16 dirty components.
* **Wire Validity:** Every emitted compressed payload MUST have `(zlib_header[0] >> 4) <= 1` (`CINFO <= 1`, i.e., window $\le 512$ B) and decompress via `uzlib` with a static 512-byte dictionary ring buffer with zero byte mismatches against a reference full framebuffer reconstruction.
* **Optimality Guarantee:** On synthetic and captured dashboard traces, total transport roundtrips $R(\mathcal{P})$ MUST always be $\le \min\big(R(\text{single\_bbox}), R(\text{full\_frame})\big)$.