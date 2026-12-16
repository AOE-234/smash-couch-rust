# ryubing-fifo

Standalone Rust 2024 port of the Ryubing Maxwell GPFIFO
processor and MME interpreter.

MIT licensed. Copyright (c) Ryujinx Team and Contributors.

The library uses the Rust standard library, has no external
dependencies and forbids unsafe code.

## Processing submitted words

```rust
use ryubing_fifo::{Bus, Engine, Processor, Result};

#[derive(Default)]
struct MyBus {
    writes: Vec<(Engine, u32, u32)>,
}

impl Bus for MyBus {
    fn read(
        &mut self,
        _engine: Engine,
        _offset: u32,
    ) -> Result<u32> {
        Ok(0)
    }

    fn write(
        &mut self,
        engine: Engine,
        offset: u32,
        value: u32,
    ) -> Result<()> {
        self.writes.push((engine, offset, value));
        Ok(())
    }
}

fn main() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = MyBus::default();

    // Incrementing packet, subchannel 0 (3D),
    // starting at method 0x100, with two payload words.
    let header = (1u32 << 29) | (2 << 16) | 0x100;

    processor.process(&mut bus, 0x1000, &[header, 0x12345678])?;

    // The packet remains active across submissions.
    processor.process(&mut bus, 0x2000, &[0xabcdef01])?;

    assert_eq!(
        bus.writes,
        vec![
            (Engine::ThreeD, 0x400, 0x12345678),
            (Engine::ThreeD, 0x404, 0xabcdef01),
        ]
    );

    Ok(())
}
```

All bus offsets are byte offsets. Submitted words are already
decoded into host `u32` values.

Use one `Processor` for each independent channel.

## Supported behavior

- Incrementing, non-incrementing, immediate and one-increment
  compressed methods.
- Persistent packet state across submissions.
- FIFO methods and 3D, compute, inline-memory, 2D and DMA routing.
- Inline-data and complete-packet uniform-buffer callbacks.
- 65,536 instruction words and 128 macro entries.
- Instruction and entry RAM upload with automatic pointer advancement.
- Macro start, argument accumulation and final-word execution.
- Eight registers, with register zero always reading as zero.
- Signed 18-bit immediates and all interpreter ALU operations.
- All eight assignment operations.
- Method address and increment handling.
- Conditional branches, optional branch delay slots and exit delay slots.
- Fallible bus accesses and bounded execution.

The arithmetic implementation preserves the interpreter's
signed `int` to unsigned `ulong` conversions before carry evaluation.

Guest ALU operations use explicit wrapping arithmetic where required
for the original fixed-width behavior. Structural arithmetic, program
counters, upload bounds and resource budgets are checked.

Secondary operations 0, 2, 6 and 7 are ignored in accordance with the
GPFIFO processor switch. Unused subchannels are ignored.

## Integration boundaries

The caller supplies the bus implementation.

The library does not fetch GPEntry descriptors from GPU memory or
schedule command buffers. It accepts their already submitted words.

FIFO semaphore operations, memory writes, syncpoints, host waits,
barriers, reference handling and shadow-RAM effects belong to the bus.
The library forwards their FIFO writes.

Rendering, textures, shader compilation, physical memory management,
draw execution, synchronization and GPU resource tracking are outside
the library.

Macro HLE recognition and specialized draw implementations are omitted.
The HLE function table, code hashing, indirect-draw optimizations,
parameter-buffer flush skipping and renderer-specific substitutions
are therefore absent.

MacroJit, MacroJitCompiler, MacroJitContext and executable-code
generation are omitted. Macro execution uses the interpreter only.

## Defensive behavior

| Resource | Limit |
|---|---:|
| Submitted words per call | 1,048,576 |
| Interpreter steps per macro | 65,536 |
| Interpreter steps per submission | 1,048,576 |
| Queued arguments across all macros | 8,192 |
| Macro entries | 128 |
| Instruction words | 65,536 |

Invalid uploads, invalid instructions, out-of-range fetches,
argument exhaustion and exceeded limits return errors.

The original interpreter logs missing arguments and substitutes zero.
This port returns `ArgumentUnderflow` for that malformed input.

A failed submission can have partially completed bus writes.
The processor does not provide transactional rollback.

Call `reset_stream()` to discard incomplete packets, pending calls
and queued arguments while retaining uploaded macro code and entry
positions.

Bus implementations are responsible for validating device-specific
register ranges and bounding their own callbacks.

## Validation

Run the command processor checks from the workspace root.

    cargo test --locked -p ryubing-fifo --jobs 1 -- --test-threads=1

The [workspace checks](../../docs/CHECKS.md) also pass a draw through guest memory, the command processor and a recording renderer.

## Source

The original [Ryubing GPU code](https://github.com/skybuleli/Ryubing/tree/eb6b0e9adca0c2f010fa6ac093c806c4db199283/src/Ryujinx.Graphics.Gpu/Engine) contains the GPFifo and MME implementations. See the [license](LICENSE).
