# Two-deck variant alignment

The test uses one click track at 48 kHz on both decks. The output-frame
limit is one frame for all codecs and events. Each block also compares
reported content frames. The pre-effect capture keeps the actual output
of each deck before gain and session mixing.

## Profile audit

Source audit for task 1.1, 2026-12-19:

| Ladder/profile | Delay source |
| --- | --- |
| Zvuk 112355726 plain: HE-AAC v2, AAC-LC at two rates | Undeclared; compare with FLAC |
| Zvuk 112355726 plain: FLAC | Lossless, zero delay |
| Other cached Zvuk master: HE-AAC v2, AAC-LC, FLAC | Same profiles; init declarations not inspected |
| Stage Zvuk | Source comment names HE-AAC v1; live stream not inspected |
| Generated long, tones and RSS: AAC-LC plus FLAC | Undeclared AAC compared with FLAC |
| Generated gapless: AAC-LC plus FLAC | Declared AAC; lossless FLAC |
| Variant catalog: AAC-LC, HE-AAC v1/v2, FLAC | Declared or compared, per input gapless encoding |
| Single-codec HE fixtures; product ladders with no FLAC | Profile estimate if no declared anchor is available |

`kithara-decode/src/delay/types.rs` owns the decoded profile bounds:
AAC-LC 2112, HE-AAC v1 4224, HE-AAC v2 6144, and FLAC 0 frames,
plus the backend decoder delay. No inspected product-ladder profile has
no estimate. Vorbis and ADPCM have no estimate and are not in these rows.
The declaration of encrypted init segments and live streams is unverified.

## Fixtures and rows

The fixture-media input list owns both ladders. The control ladder has
FLAC and two AAC-LC variants with the same chosen padding: one declares
its trim and one omits it. The native ladder has FLAC, two AAC-LC rates
and HE-AAC with native encoder priming and declared trims. Both use the
existing real encoder catalog. `hls_alignment_truth_click_track` stores
the common source PCM. Catalog generation runs when CI builds fixtures.

All unordered pairs run on each platform decoder. Each pair tests start,
seek, manual switches to every other variant and back, throttled Auto,
and +8 percent tempo. A manual command must reach the consumed source.
Auto must publish at least two transitions. Absent events fail the row.
The fixture server serves the prepared package bytes unchanged.

The oracle uses linear FFT cross-correlation with overlap-energy
normalisation. It measures the full take and event windows. Silence,
non-finite samples, missing frames and a peak at the search bound fail.
The search covers 8192 output frames in each direction and stays below
one click period. Offset failures name the window and suspected decoder
owner; position failures name the link/play owners.

## Acceptance

Local builds and matrix execution are prohibited for this worktree.
CI must generate the catalog, run `kithara-sync-tests` in its real-clock
lane, and run the Apple and Android platform targets. Static formatting
checks do not establish frame alignment. Do not mark task 3.3 complete
until the matrix report is available. Production fixes belong in a
separate change, based on the measured failing rows.
