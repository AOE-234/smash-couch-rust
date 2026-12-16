# ryubing-texture

Dependency-free Rust 2024 CPU port of the Ryubing texture sources.

Use `Texture::new(width, height, bytes_per_block)`, set public fields,
then call `layout()?`. Use `unswizzle` for Metal uploads and `swizzle`
for readback. The `_into` methods preserve untouched bytes. Allocating
methods zero padding.

Dimensions are in texels. Blocks round up at each mip. Supported block
sizes are 1, 2, 4, 8, 12 and 16 bytes. GOB Y/Z and tile X are positive
powers of two.

Guest storage is layer-major. Host order is mip, layer, Z, row with
four-byte pitches. Use `bases(level, layer, z)` and
`mip(level)?.stride()`.

Mip offsets are relative to the mip start at Z zero. Use `slices(n)`
for compact leading slices or `pitched(bytes)` for fixed-GOB 2D
transfers.

Linear helpers operate on one base plane. Pixel helpers take complete
four-byte-aligned little-endian rows and retain the source's
double-length output and unusual A1B5G5R5 masks.

Full declared buffers are required for tiled transfers. Linear row
copies need only the active bytes on the last row. Limits are 32
levels and i32::MAX bytes per allocated output. Set application memory
budgets before allocation. Invalid inputs return errors.

The port splits 12-byte blocks at lane boundaries, uses compact partial
depth mip offsets, and copies compressed rows by block count. These
avoid inconsistent shifts, pointer advances and row lengths in the
original layout conversions.

No Metal calls, compression codecs, SIMD paths or inverse packed pixel
helpers are included.

Run the layout checks from the workspace root.

    cargo test --locked -p ryubing-texture --jobs 1 -- --test-threads=1

See the [sampled texture reader](../ryubing-sampled/) for descriptor checks and the [test results](../../docs/CHECKS.md) for the current coverage.
