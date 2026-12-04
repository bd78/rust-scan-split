# rust-scan-split

Watches a folder for flatbed scans holding several photos, then crops, straightens and saves each photo as its own file.

## Run

    cargo run --release

On the **Folders & Output** tab choose a source folder (where the scanner writes) and a different destination folder, then press **Start Process**. Inputs: TIFF, JPEG, PNG, BMP. Outputs: uncompressed TIFF, PNG or JPEG.

- Split scans are listed in `.scan-split-done` in the destination and skipped. Use **Reprocess all scans** to redo them.
- Existing photos are never overwritten; a clashing name gets `-2`, `-3`...
- Settings are stored in `scan-split/config.json` in your user config folder (`%APPDATA%` on Windows).

## Tuning (Parameters tab)

| Problem | Change |
|---|---|
| Two close prints come out as one | raise detection resolution or dust filter radius |
| Light photo edges are cut off | lower background tolerance |
| Lid texture or shadows detected | raise background tolerance or minimum photo size |
| Thin white line on an edge | raise edge trim |

## Limits

- Photos are straightened, not turned: a print scanned upside down stays upside down.
- Touching or overlapping prints are not separated; check the log for "review it manually".

## Test

    cargo test --release

The real-scan test runs only if `tests/source` and `tests/expected` hold the (git-ignored) scans.
