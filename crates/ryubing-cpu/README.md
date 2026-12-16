# ryubing-cpu

A safe Rust 2024 interpreter for a subset of AArch64 instructions, ported from the Ryubing ARMeilleure
C# source.

The implementation translates decoder patterns and execution semantics
into direct Rust operations. It contains no JIT, executable memory,
host pointers or native guest-memory mappings.

## API

Implement `Memory` for your guest address space, initialize `Cpu`, and
call `step` or `run`.

```rust
use ryubing_cpu::{Cpu, Memory, Outcome};

fn execute<M: Memory>(memory: &mut M) -> Outcome<M::Error> {
    let mut cpu = Cpu::default();
    cpu.pc = 0x1000;
    cpu.sp = 0x8000;

    cpu.run(memory, 100_000)
}
```

`step` executes one instruction. `run` stops at an event or after the
specified number of instructions. A zero budget performs no fetch.

Outcomes distinguish normal completion, budget exhaustion, supervisor
calls, breaks, invalid opcodes, address faults and backend memory errors.

SVC advances PC by four. BRK retains the trapping PC. Invalid instructions
and memory errors retain the instruction PC. Branch targets are relative
to the current instruction where applicable.

Memory is little-endian. The backend must validate addresses and lengths
and return errors for inaccessible ranges. A backend should avoid partial
writes when returning an error.

Pair loads stage both values before committing registers. A pair store
uses one contiguous backend write. Guest address calculations use
architectural modulo-2^64 arithmetic. Accesses whose byte ranges cross
the end of the address space are rejected.

## Supported instructions

- ADD, ADDS, SUB, SUBS, ADC, ADCS, SBC, SBCS
- Immediate, shifted-register and extended-register arithmetic
- AND, ANDS, BIC, BICS, ORR, ORN, EOR, EON
- Logical immediates and replicated bitmask decoding
- SBFM, BFM, UBFM, EXTR
- MOVN, MOVZ, MOVK
- LSLV, LSRV, ASRV, RORV
- CLZ, CLS, RBIT, REV16, REV32, REV64
- CSEL, CSINC, CSINV, CSNEG, CCMP, CCMN
- SDIV, UDIV, including zero divisors and signed overflow
- MADD, MSUB, SMADDL, SMSUBL, UMADDL, UMSUBL, SMULH, UMULH
- ADR, ADRP
- B, BL, B.cond, BR, BLR, RET, CBZ, CBNZ, TBZ, TBNZ
- Integer LDR, STR and signed loads
- Unsigned scaled, signed unscaled, register-offset, pre-index,
  post-index and literal addressing
- Integer LDP, STP, LDPSW and non-temporal pair encodings
- NOP, SVC, BRK, DMB, DSB, ISB and user registers for thread state, status and timers

Aliases are handled through their underlying encodings.

## Missing and intentionally restricted behavior

The interpreter supports ordered and exclusive memory operations, common
SIMD loads and stores, register access for thread state and the system
counter, and ordering barriers on a single serialized CPU. The guest
scheduler clears exclusives on a context switch.

Missing features include AArch32, full floating point and SIMD arithmetic,
crypto, CRC, LSE atomics, privileged registers, cache maintenance, general hints,
prefetch operations, MMU, exception vectors, OS services or timing model.

Unsupported and reserved encodings return InvalidOpcode.

Unprivileged scalar memory forms use the ordinary Memory backend.
Privilege checks, data alignment policy and memory permissions belong
to the backend. Instruction fetch requires four-byte alignment.

Reserved register-offset extension options and ambiguous writeback
overlaps are rejected. Pair loads with identical destination registers
are rejected.

This is a partial interpreter port. It does not reproduce the original
translator, runtime synchronization or native exception callbacks.

## Source provenance

These files are under `src/ARMeilleure` in the [Ryubing reference source](https://github.com/skybuleli/Ryubing/tree/eb6b0e9adca0c2f010fa6ac093c806c4db199283/src/ARMeilleure).

| Reference | Purpose |
|---|---|
| Decoders/DecoderHelper.cs | Bitmasks and signed offsets |
| Decoders/OpCodeAdr.cs | PC-relative decoding |
| Decoders/OpCodeAlu*.cs | Arithmetic operand decoding |
| Decoders/OpCodeB*.cs | Branches and bitfields |
| Decoders/OpCodeC*.cs | Conditional operands |
| Decoders/OpCodeException.cs | Trap immediates |
| Decoders/OpCodeMem*.cs | Memory addressing |
| Decoders/OpCodeMov.cs | Wide immediate moves |
| Decoders/OpCodeTable.cs | A64 patterns and exclusions |
| Instructions/InstEmitAlu.cs | Integer operations |
| Instructions/InstEmitAluHelper.cs | Flags and operand selection |
| Instructions/InstEmitBfm.cs | Bitfield semantics |
| Instructions/InstEmitCcmp.cs and InstEmitCsel.cs | Conditional execution |
| Instructions/InstEmitDiv.cs | Integer division |
| Instructions/InstEmitException.cs | SVC and BRK |
| Instructions/InstEmitFlow*.cs | Branches and conditions |
| Instructions/InstEmitHelper.cs | Register extension |
| Instructions/InstEmitMemory.cs | Memory and writeback |
| Instructions/InstEmitMove.cs | Wide moves |
| Instructions/InstEmitMul.cs | Multiplication |

The decoder consolidates related table entries using masks and explicit
field validation. Rust wrapping operations represent intentional guest
integer overflow. Wider intermediates preserve carry and high products.

## Validation

Requires Rust 1.85 or newer.

    cargo fmt
    cargo check --all-targets -j1

Unit tests are included in src/tests.rs and remain deferred.

The local compile check covers the library and test targets. Execution is pending.

## License

MIT. See LICENSE for the original copyright and permission notice.
