//! Small synthetic programs with explicit memory and register outcomes.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestError {
    Bounds,
    Denied,
}

struct Ram {
    bytes: [u8; 256],
    reads: usize,
    deny_writes: bool,
}

impl Ram {
    fn new() -> Self {
        Self {
            bytes: [0; 256],
            reads: 0,
            deny_writes: false,
        }
    }

    fn instruction(&mut self, address: usize, op: u32) {
        self.bytes[address..address + 4].copy_from_slice(&op.to_le_bytes());
    }

    fn range(address: u64, size: usize) -> Result<core::ops::Range<usize>, TestError> {
        let start = usize::try_from(address).map_err(|_| TestError::Bounds)?;

        let end = start.checked_add(size).ok_or(TestError::Bounds)?;

        if end > 256 {
            return Err(TestError::Bounds);
        }

        Ok(start..end)
    }
}

impl Memory for Ram {
    type Error = TestError;

    fn read(&mut self, address: u64, destination: &mut [u8]) -> Result<(), Self::Error> {
        self.reads = self.reads.saturating_add(1);
        let range = Self::range(address, destination.len())?;
        destination.copy_from_slice(&self.bytes[range]);
        Ok(())
    }

    fn write(&mut self, address: u64, source: &[u8]) -> Result<(), Self::Error> {
        if self.deny_writes {
            return Err(TestError::Denied);
        }

        let range = Self::range(address, source.len())?;
        self.bytes[range].copy_from_slice(source);
        Ok(())
    }
}

fn execute(cpu: &mut Cpu, op: u32) -> Outcome<TestError> {
    let mut ram = Ram::new();
    cpu.pc = 0;
    ram.instruction(0, op);
    cpu.step(&mut ram)
}

#[test]
fn zero_budget_has_no_side_effects() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    assert_eq!(cpu.run(&mut ram, 0), Outcome::BudgetExhausted);
    assert_eq!(ram.reads, 0);
    assert_eq!(cpu.pc, 0);
}

#[test]
fn self_branch_is_bounded() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    ram.instruction(0, 0x1400_0000);

    assert_eq!(cpu.run(&mut ram, 17), Outcome::BudgetExhausted);
    assert_eq!(ram.reads, 17);
    assert_eq!(cpu.pc, 0);
}

#[test]
fn svc_and_break_have_distinct_pc_behavior() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    ram.instruction(0, 0xd400_00e1);
    ram.instruction(4, 0xd420_00e0);

    assert_eq!(
        cpu.run(&mut ram, 10),
        Outcome::Svc {
            pc: 0,
            immediate: 7,
        }
    );

    assert_eq!(cpu.pc, 4);

    assert_eq!(
        cpu.step(&mut ram),
        Outcome::Break {
            pc: 4,
            immediate: 7,
        }
    );

    assert_eq!(cpu.pc, 4);
}

#[test]
fn w_write_clears_high_half_and_sets_carry() {
    let mut cpu = Cpu::new();

    cpu.x[0] = u64::MAX;
    cpu.x[1] = u64::MAX;

    // ADDS W0, W1, #1.
    assert_eq!(execute(&mut cpu, 0x3100_0420), Outcome::Continue);
    assert_eq!(cpu.x[0], 0);
    assert_eq!(cpu.nzcv.bits(), 0b0110);
}

#[test]
fn signed_overflow_and_unsigned_carry_are_distinct() {
    let mut cpu = Cpu::new();
    cpu.x[1] = i64::MAX as u64;

    // ADDS X0, X1, #1.
    assert_eq!(execute(&mut cpu, 0xb100_0420), Outcome::Continue);
    assert_eq!(cpu.x[0], 1u64 << 63);
    assert_eq!(cpu.nzcv.bits(), 0b1001);

    cpu.x[1] = u64::MAX;
    assert_eq!(execute(&mut cpu, 0xb100_0420), Outcome::Continue);
    assert_eq!(cpu.nzcv.bits(), 0b0110);
}

#[test]
fn adc_and_sbc_use_the_carry_input() {
    let mut cpu = Cpu::new();

    cpu.x[1] = 10;
    cpu.x[2] = 3;
    cpu.nzcv.c = true;

    // ADC X0, X1, X2.
    assert_eq!(execute(&mut cpu, 0x9a02_0020), Outcome::Continue);
    assert_eq!(cpu.x[0], 14);

    cpu.nzcv.c = false;

    // SBCS X0, X1, X2.
    assert_eq!(execute(&mut cpu, 0xfa02_0020), Outcome::Continue);
    assert_eq!(cpu.x[0], 6);
    assert!(cpu.nzcv.c);
}

#[test]
fn stack_pointer_and_zero_register_are_distinct() {
    let mut cpu = Cpu::new();

    cpu.sp = 32;

    // ADD SP, SP, #16.
    assert_eq!(execute(&mut cpu, 0x9100_43ff), Outcome::Continue);
    assert_eq!(cpu.sp, 48);

    // ORR X0, XZR, XZR.
    assert_eq!(execute(&mut cpu, 0xaa1f_03e0), Outcome::Continue);
    assert_eq!(cpu.x[0], 0);
    assert_eq!(cpu.sp, 48);

    // SUBS XZR, SP, #48.
    assert_eq!(execute(&mut cpu, 0xf100_c3ff), Outcome::Continue);
    assert!(cpu.nzcv.z);
    assert!(cpu.nzcv.c);
    assert_eq!(cpu.sp, 48);
}

#[test]
fn wide_moves_preserve_selected_halfwords() {
    let mut cpu = Cpu::new();

    // MOVZ X0, #0x1234.
    assert_eq!(execute(&mut cpu, 0xd282_4680), Outcome::Continue);
    assert_eq!(cpu.x[0], 0x1234);

    // MOVK X0, #0xabcd, LSL #16.
    assert_eq!(execute(&mut cpu, 0xf2b5_79a0), Outcome::Continue);
    assert_eq!(cpu.x[0], 0xabcd_1234);

    // MOVN W0, #0.
    assert_eq!(execute(&mut cpu, 0x1280_0000), Outcome::Continue);
    assert_eq!(cpu.x[0], 0xffff_ffff);
}

#[test]
fn bitfields_sign_extend_and_insert() {
    let mut cpu = Cpu::new();

    cpu.x[1] = 0x80;

    // SBFM X0, X1, #0, #7.
    assert_eq!(execute(&mut cpu, 0x9340_1c20), Outcome::Continue);
    assert_eq!(cpu.x[0], 0xffff_ffff_ffff_ff80);

    cpu.x[0] = 0x1122_3344;
    cpu.x[1] = 0xaa;

    // BFM X0, X1, #56, #7. Insert byte at bit eight.
    assert_eq!(execute(&mut cpu, 0xb378_1c20), Outcome::Continue);
    assert_eq!(cpu.x[0], 0x1122_aa44);
}

#[test]
fn logical_immediate_replicates_elements() {
    let mut cpu = Cpu::new();
    cpu.x[1] = u64::MAX;

    // AND X0, X1, #0x00ff00ff00ff00ff.
    // N=0, immr=0, imms=39.
    assert_eq!(execute(&mut cpu, 0x9200_9c20), Outcome::Continue);
    assert_eq!(cpu.x[0], 0x00ff_00ff_00ff_00ff);
}

#[test]
fn extr_zero_shift_and_nonzero_shift() {
    let mut cpu = Cpu::new();

    cpu.x[1] = 0x1234;
    cpu.x[2] = 0x5678;

    // EXTR X0, X1, X2, #0.
    assert_eq!(execute(&mut cpu, 0x93c2_0020), Outcome::Continue);
    assert_eq!(cpu.x[0], 0x5678);

    // EXTR X0, X1, X2, #8.
    assert_eq!(execute(&mut cpu, 0x93c2_2020), Outcome::Continue);
    assert_eq!(cpu.x[0], 0x3400_0000_0000_0056);
}

#[test]
fn division_handles_zero_and_signed_minimum() {
    let mut cpu = Cpu::new();

    cpu.x[1] = i64::MIN as u64;
    cpu.x[2] = u64::MAX;

    // SDIV X0, X1, X2.
    assert_eq!(execute(&mut cpu, 0x9ac2_0c20), Outcome::Continue);
    assert_eq!(cpu.x[0], i64::MIN as u64);

    cpu.x[2] = 0;
    assert_eq!(execute(&mut cpu, 0x9ac2_0c20), Outcome::Continue);
    assert_eq!(cpu.x[0], 0);

    // UDIV X0, X1, X2.
    assert_eq!(execute(&mut cpu, 0x9ac2_0820), Outcome::Continue);
    assert_eq!(cpu.x[0], 0);

    cpu.x[1] = 0x8000_0000;
    cpu.x[2] = 0xffff_ffff;

    // SDIV W0, W1, W2.
    assert_eq!(execute(&mut cpu, 0x1ac2_0c20), Outcome::Continue);
    assert_eq!(cpu.x[0], 0x8000_0000);
}

#[test]
fn multiply_accumulate_and_high_product() {
    let mut cpu = Cpu::new();

    cpu.x[1] = 6;
    cpu.x[2] = 7;
    cpu.x[3] = 5;

    // MADD X0, X1, X2, X3.
    assert_eq!(execute(&mut cpu, 0x9b02_0c20), Outcome::Continue);
    assert_eq!(cpu.x[0], 47);

    cpu.x[1] = u64::MAX;
    cpu.x[2] = 2;

    // SMULH X0, X1, X2.
    assert_eq!(execute(&mut cpu, 0x9b42_7c20), Outcome::Continue);
    assert_eq!(cpu.x[0], u64::MAX);

    // UMULH X0, X1, X2.
    assert_eq!(execute(&mut cpu, 0x9bc2_7c20), Outcome::Continue);
    assert_eq!(cpu.x[0], 1);
}

#[test]
fn all_condition_codes_follow_nzcv() {
    for bits in 0u8..16 {
        let f = Nzcv::from_bits(bits);

        assert_eq!(f.bits(), bits);
        assert_eq!(f.condition(0), f.z);
        assert_eq!(f.condition(2), f.c);
        assert_eq!(f.condition(4), f.n);
        assert_eq!(f.condition(6), f.v);
        assert_eq!(f.condition(8), f.c && !f.z);
        assert_eq!(f.condition(10), f.n == f.v);
        assert_eq!(f.condition(12), !f.z && f.n == f.v);

        for cond in (0u8..14).step_by(2) {
            assert_ne!(f.condition(cond), f.condition(cond + 1));
        }

        assert!(f.condition(14));
        assert!(f.condition(15));
    }
}

#[test]
fn conditional_select_and_compare() {
    let mut cpu = Cpu::new();

    cpu.x[1] = 10;
    cpu.x[2] = 20;
    cpu.nzcv.z = true;

    // CSEL X0, X1, X2, EQ.
    assert_eq!(execute(&mut cpu, 0x9a82_0020), Outcome::Continue);
    assert_eq!(cpu.x[0], 10);

    // CCMP X1, #2, #3, NE. Condition fails.
    assert_eq!(execute(&mut cpu, 0xfa42_1823), Outcome::Continue);
    assert_eq!(cpu.nzcv.bits(), 3);
}

#[test]
fn blr_uses_original_link_register() {
    let mut cpu = Cpu::new();
    cpu.x[30] = 100;

    // BLR X30.
    assert_eq!(execute(&mut cpu, 0xd63f_03c0), Outcome::Continue);
    assert_eq!(cpu.pc, 100);
    assert_eq!(cpu.x[30], 4);
}

#[test]
fn branch_offsets_and_bit_63() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.pc = 4;
    ram.instruction(4, 0x17ff_ffff);

    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.pc, 0);

    cpu.x[0] = 1u64 << 63;

    // TBNZ X0, #63, +8.
    assert_eq!(execute(&mut cpu, 0xb7f8_0040), Outcome::Continue);
    assert_eq!(cpu.pc, 8);
}

#[test]
fn conditional_branch_fallthrough_and_taken() {
    let mut cpu = Cpu::new();

    // B.EQ +8.
    assert_eq!(execute(&mut cpu, 0x5400_0040), Outcome::Continue);
    assert_eq!(cpu.pc, 4);

    cpu.nzcv.z = true;

    assert_eq!(execute(&mut cpu, 0x5400_0040), Outcome::Continue);
    assert_eq!(cpu.pc, 8);
}

#[test]
fn literal_load_uses_instruction_pc() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.pc = 16;

    // LDR X0, PC+8.
    ram.instruction(16, 0x5800_0040);
    ram.bytes[24..32].copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());

    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.x[0], 0x1234_5678_9abc_def0);
    assert_eq!(cpu.pc, 20);
}

#[test]
fn signed_loads_extend_to_the_correct_width() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.x[1] = 128;
    ram.bytes[128] = 0x80;

    // LDRSB X0, [X1].
    ram.instruction(0, 0x3980_0020);

    // LDRSB W0, [X1].
    ram.instruction(4, 0x39c0_0020);

    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.x[0], 0xffff_ffff_ffff_ff80);

    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.x[0], 0xffff_ff80);
}

#[test]
fn scaled_register_offset_load() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.x[1] = 64;
    cpu.x[2] = 3;

    // LDR X0, [X1, X2, LSL #3].
    ram.instruction(0, 0xf862_7820);
    ram.bytes[88..96].copy_from_slice(&12345u64.to_le_bytes());

    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.x[0], 12345);
}

#[test]
fn pair_pre_and_post_index_round_trip() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.sp = 128;
    cpu.x[0] = 0x1122_3344_5566_7788;
    cpu.x[1] = 0x8877_6655_4433_2211;

    // STP X0, X1, [SP, #-16]!
    ram.instruction(0, 0xa9bf_07e0);

    // LDP X2, X3, [SP], #16.
    ram.instruction(4, 0xa8c1_0fe2);

    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.sp, 112);

    assert_eq!(&ram.bytes[112..120], &cpu.x[0].to_le_bytes());
    assert_eq!(&ram.bytes[120..128], &cpu.x[1].to_le_bytes());

    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.sp, 128);
    assert_eq!(cpu.x[2], cpu.x[0]);
    assert_eq!(cpu.x[3], cpu.x[1]);
}

#[test]
fn failed_post_index_load_preserves_state() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.x[0] = 0x1234;
    cpu.x[1] = 252;

    // LDR X0, [X1], #8.
    ram.instruction(0, 0xf840_8420);

    let before = cpu.clone();

    assert_eq!(
        cpu.step(&mut ram),
        Outcome::MemoryError {
            address: 252,
            access: Access::Read,
            size: 8,
            error: TestError::Bounds,
        }
    );

    assert_eq!(cpu, before);
}

#[test]
fn failed_pair_load_has_no_partial_register_commit() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.sp = 248;
    cpu.x[2] = 123;
    cpu.x[3] = 456;

    ram.instruction(0, 0xa8c1_0fe2);

    let before = cpu.clone();

    assert!(matches!(
        cpu.step(&mut ram),
        Outcome::MemoryError {
            access: Access::Read,
            size: 16,
            ..
        }
    ));

    assert_eq!(cpu, before);
}

#[test]
fn failed_store_does_not_write_back() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.sp = 128;
    ram.deny_writes = true;
    ram.instruction(0, 0xa9bf_07e0);

    let before = cpu.clone();

    assert_eq!(
        cpu.step(&mut ram),
        Outcome::MemoryError {
            address: 112,
            access: Access::Write,
            size: 16,
            error: TestError::Denied,
        }
    );

    assert_eq!(cpu, before);
}

#[test]
fn crossing_address_space_end_is_rejected() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.x[1] = u64::MAX - 3;

    // LDR X0, [X1].
    ram.instruction(0, 0xf940_0020);

    assert_eq!(
        cpu.step(&mut ram),
        Outcome::AddressFault {
            address: u64::MAX - 3,
            access: Access::Read,
            size: 8,
        }
    );

    // Only the instruction fetch reached the backend.
    assert_eq!(ram.reads, 1);
    assert_eq!(cpu.pc, 0);
}

#[test]
fn misaligned_instruction_pc_is_rejected_before_fetch() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.pc = 3;

    assert_eq!(
        cpu.step(&mut ram),
        Outcome::AddressFault {
            address: 3,
            access: Access::Fetch,
            size: 4,
        }
    );

    assert_eq!(ram.reads, 0);
}

#[test]
fn inaccessible_instruction_fetch_is_distinguishable() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();

    cpu.pc = 256;

    assert_eq!(
        cpu.step(&mut ram),
        Outcome::MemoryError {
            address: 256,
            access: Access::Fetch,
            size: 4,
            error: TestError::Bounds,
        }
    );

    assert_eq!(cpu.pc, 256);
}

#[test]
fn invalid_encodings_leave_cpu_unchanged() {
    let invalid = [
        0xffff_ffff, // Unsupported instruction.
        0x0000_0000, // Undefined encoding.
        0x9240_fc20, // Logical immediate with all-one element.
        0x5340_0020, // W bitfield with N set.
        0x0bc2_0020, // ADD with reserved ROR shift.
        0x52c0_0000, // MOVZ W with invalid halfword.
        0x1380_8000, // EXTR W with shift >= 32.
        0x0b20_1400, // Extended ADD shift greater than four.
        0x9ac0_4000, // Reserved CRC32B encoding with the 64-bit size flag.
        0xd503_30ff, // Reserved barrier operation.
    ];

    for op in invalid {
        let mut cpu = Cpu::new();

        cpu.sp = 64;
        cpu.nzcv = Nzcv::from_bits(9);
        cpu.x[0] = 0x1234_5678;

        let before = cpu.clone();

        assert_eq!(
            execute(&mut cpu, op),
            Outcome::InvalidOpcode { pc: 0, opcode: op },
            "opcode {op:08x}"
        );

        assert_eq!(cpu, before);
    }
}

#[test]
fn hostile_variable_shift_counts_are_masked() {
    let mut cpu = Cpu::new();

    cpu.x[1] = 1;
    cpu.x[2] = u64::MAX;

    // LSLV X0, X1, X2. The shift count becomes 63.
    assert_eq!(execute(&mut cpu, 0x9ac2_2020), Outcome::Continue);
    assert_eq!(cpu.x[0], 1u64 << 63);

    // LSLV W0, W1, W2. The shift count becomes 31.
    assert_eq!(execute(&mut cpu, 0x1ac2_2020), Outcome::Continue);
    assert_eq!(cpu.x[0], 1u64 << 31);
}

#[test]
fn exhaustive_logical_immediate_fields_are_fallible() {
    // This is deliberately deferred along with all other tests.
    // Exercise every N, immr and imms combination for W and X.
    for sf in 0u32..2 {
        for n in 0u32..2 {
            for r in 0u32..64 {
                for s in 0u32..64 {
                    let op = 0x1200_0020 | (sf << 31) | (n << 22) | (r << 16) | (s << 10);

                    let mut cpu = Cpu::new();
                    cpu.x[1] = u64::MAX;

                    let event = execute(&mut cpu, op);

                    match event {
                        Outcome::Continue => {
                            assert_eq!(cpu.pc, 4);

                            if sf == 0 {
                                assert_eq!(cpu.x[0] >> 32, 0);
                            }
                        }
                        Outcome::InvalidOpcode { opcode, .. } => {
                            assert_eq!(opcode, op);
                            assert_eq!(cpu.pc, 0);
                        }
                        other => panic!("unexpected outcome: {other:?}"),
                    }
                }
            }
        }
    }
}

#[test]
fn one_cpu_uses_the_same_memory_for_scalar_vector_and_exclusive_transfers() {
    let mut cpu = Cpu::new();
    let mut ram = Ram::new();
    cpu.x[1] = 64;
    let payload = [0x37u8; 16];
    ram.bytes[64..80].copy_from_slice(&payload);
    for (pc, op) in [
        (0, 0x3dc0_0020),
        (4, 0xc85f_7c22),
        (8, 0xd503_3fbf),
        (12, 0xd503_3f5f),
    ] {
        ram.instruction(pc, op);
    }
    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.vectors.v[0], u128::from_le_bytes(payload));
    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert_eq!(cpu.x[2], u64::from_le_bytes([0x37; 8]));
    assert!(cpu.vectors.has_exclusive());
    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert!(cpu.vectors.has_exclusive());
    assert_eq!(cpu.step(&mut ram), Outcome::Continue);
    assert!(!cpu.vectors.has_exclusive());
}
#[test]
fn scalar_arithmetic_and_flags_flow_through_the_dispatcher() {
    let mut m = Ram::new();
    // FADD S0,S1,S2. FCMP S0,S3. CSET W4,EQ. FMOV W5,S0.
    for (i, op) in [0x1e22_2820, 0x1e23_2000, 0x1a9f_17e4, 0x1e26_0005]
        .into_iter()
        .enumerate()
    {
        m.instruction(i * 4, op);
    }
    let mut c = Cpu::new();
    c.vectors.v[0] = u128::MAX;
    c.vectors.v[1] = 1.25f32.to_bits().into();
    c.vectors.v[2] = 2.75f32.to_bits().into();
    c.vectors.v[3] = 4.0f32.to_bits().into();
    for _ in 0..4 {
        assert!(matches!(c.step(&mut m), Outcome::Continue));
    }
    assert_eq!(c.pc, 16);
    assert_eq!(c.nzcv.bits(), 6);
    assert_eq!(c.x[4], 1);
    assert_eq!(c.x[5], u64::from(4f32.to_bits()));
    assert_eq!(c.vectors.v[0], u128::from(4f32.to_bits()));
}

#[test]
fn conversions_and_packed_add_use_the_same_architectural_registers() {
    let mut m = Ram::new();
    // SCVTF D1,X0. FCVTZS X2,D1. ADD V5.16B,V3.16B,V4.16B.
    for (i, op) in [0x9e620001, 0x9e780022, 0x4e248465].into_iter().enumerate() {
        m.instruction(i * 4, op);
    }
    let mut cpu = Cpu::new();
    cpu.x[0] = (-217i64) as u64;
    cpu.vectors.v[3] = u128::from_le_bytes([250u8; 16]);
    cpu.vectors.v[4] = u128::from_le_bytes([9u8; 16]);
    for _ in 0..3 {
        assert!(matches!(cpu.step(&mut m), Outcome::Continue))
    }
    assert_eq!(cpu.vectors.v[1], u128::from((-217.0f64).to_bits()));
    assert_eq!(cpu.x[2], cpu.x[0]);
    assert_eq!(cpu.vectors.v[5].to_le_bytes(), [3; 16]);
}

#[test]
fn real_shift_encodings_preserve_sticky_saturation_across_dispatch() {
    let mut ram = Ram::new();
    // Independent arm64 assembler output for SQSHL V0.16B,V1.16B,#2,
    // UQSHRN V2.8B,V3.8H,#8 and SQRSHL V4.4S,V5.4S,V6.4S.
    for (i, op) in [0x4f0a7420, 0x2f089462, 0x4ea65ca4].into_iter().enumerate() {
        ram.instruction(i * 4, op);
    }
    let mut cpu = Cpu::new();
    cpu.fpsr = 0x10;
    cpu.vectors.v[1] = u128::from_le_bytes([0x40; 16]);
    cpu.vectors.v[2] = u128::MAX;
    cpu.vectors.v[3] = 0x1234;
    cpu.vectors.v[5] = 7;
    cpu.vectors.v[6] = u32::MAX as u128;
    for _ in 0..3 {
        assert!(matches!(cpu.step(&mut ram), Outcome::Continue));
    }
    assert_eq!(cpu.vectors.v[0].to_le_bytes(), [127; 16]);
    assert_eq!(cpu.vectors.v[2], 0x12);
    assert_eq!(cpu.vectors.v[4], 4);
    assert_eq!(cpu.fpsr, 0x0800_0010);
}

#[test]
fn checksums_and_vector_rounds_use_their_intended_registers() {
    let mut ram = Ram::new();
    // Assembled independently for arm64. CRC32B W2,W0,W1, CRC32CX
    // W3,W0,X1, AESE V6.16B,V7.16B and SHA1H S10,S11.
    for (i, op) in [0x1ac14002, 0x9ac15c03, 0x4e2848e6, 0x5e28096a]
        .into_iter()
        .enumerate()
    {
        ram.instruction(i * 4, op);
    }
    let mut cpu = Cpu::new();
    cpu.x[1] = 1;
    cpu.vectors.v[6] = 0x123456;
    cpu.vectors.v[7] = 0x123456;
    cpu.vectors.v[10] = u128::MAX;
    cpu.vectors.v[11] = 1;
    for _ in 0..4 {
        assert!(matches!(cpu.step(&mut ram), Outcome::Continue));
    }
    assert_eq!(cpu.x[2], 0x7707_3096);
    assert_eq!(cpu.x[3], 0x493c_7d27);
    assert_eq!(cpu.vectors.v[6].to_le_bytes(), [0x63; 16]);
    assert_eq!(cpu.vectors.v[10], 0x4000_0000);
}

#[test]
fn crc32b_reads_the_source_before_it_updates_the_same_register() {
    let mut cpu = Cpu::new();
    // CRC32B W0,W0,W0. A nonzero upper byte of the accumulator remains
    // after the low accumulator byte cancels the input byte.
    cpu.x[0] = 0x1122_3344_ddee_ff99;
    let mut ram = Ram::new();
    ram.instruction(0, 0x1ac0_4000);
    assert!(matches!(cpu.step(&mut ram), Outcome::Continue));
    assert_eq!(cpu.x[0], 0x00dd_eeff);
}

#[test]
fn arithmetic_limits_and_upper_narrowing_survive_full_dispatch() {
    // clang AArch64 assembly with independent register numbers. The seeded
    // QC and exception flags have to survive later non-saturating operations.
    let ops = [
        0x4e22_0c20, // sqadd v0.16b, v1.16b, v2.16b
        0x4ea1_4883, // sqxtn2 v3.4s, v4.2d
        0x4fb7_d8c5, // sqrdmulh v5.4s, v6.4s, v23.s[3]
        0x7ee9_2d07, // uqsub d7, d8, d9
        0x5ee0_396a, // suqadd d10, d11
        0x7e20_79ac, // sqneg b12, b13
        0x5e70_b5ee, // sqdmulh h14, h15, h16
        0x7e21_4a51, // uqxtn b17, h18
        0x7ea1_2a93, // sqxtun s19, d20
    ];
    let mut ram = Ram::new();
    let mut cpu = Cpu::new();
    cpu.fpsr = 0x11;
    let v = &mut cpu.vectors.v;
    v[1] = u128::from_le_bytes([126; 16]);
    v[2] = u128::from_le_bytes([3; 16]);
    v[3] = 0x1234_5678_90ab_cdef;
    v[4] = (0xffff_ffff_ffff_fffdu128 << 64) | 0x1_0000_0000;
    v[6] = 0x00000007_00000005_00000003_00000001;
    v[23] = 0x4000_0000u128 << 96;
    v[8] = 7;
    v[9] = 11;
    v[10] = 1 << 63;
    v[11] = u64::MAX as u128;
    v[13] = 128;
    v[15] = 0x4000;
    v[16] = 0xc000;
    v[18] = 300;
    v[20] = u128::MAX;
    for (i, op) in ops.into_iter().enumerate() {
        ram.instruction(i * 4, op);
        assert!(matches!(cpu.step(&mut ram), Outcome::Continue), "{op:08x}");
        assert_eq!(cpu.fpsr, 0x0800_0011);
    }
    let v = &cpu.vectors.v;
    assert_eq!(v[0].to_le_bytes(), [127; 16]);
    assert_eq!(v[3], 0xffff_fffd_7fff_ffff_1234_5678_90ab_cdef);
    assert_eq!(v[5], 0x00000004_00000003_00000002_00000001);
    assert_eq!(v[7], 0);
    assert_eq!(v[10], i64::MAX as u128);
    assert_eq!(v[12], 127);
    assert_eq!(v[14], 0xe000);
    assert_eq!(v[17], 255);
    assert_eq!(v[19], 0);
}

#[test]
fn reciprocal_estimates_and_steps_take_the_correct_scalar_and_vector_paths() {
    let mut ram = Ram::new();
    let mut cpu = Cpu::new();
    cpu.fpsr = 0x10;
    let ops = [
        0x4ea1_d841, // frecpe v1.4s, v2.4s
        0x5e25_fc83, // frecps s3, s4, s5
        0x7ee1_d8e6, // frsqrte d6, d7
        0x4eea_fd28, // frsqrts v8.2d, v9.2d, v10.2d
        0x5ee1_f98b, // frecpx d11, d12
    ];
    let v = &mut cpu.vectors.v;
    v[2] = 0x8000_0000_0000_0000_bf80_0000_3f80_0000;
    v[4] = 0.25f32.to_bits() as u128;
    v[5] = 6f32.to_bits() as u128;
    v[7] = 1f64.to_bits() as u128;
    v[9] = 0x4000_0000_0000_0000_3ff0_0000_0000_0000;
    v[10] = 0x4000_0000_0000_0000_3ff0_0000_0000_0000;
    v[12] = (-1f64).to_bits() as u128;
    for (i, op) in ops.into_iter().enumerate() {
        ram.instruction(i * 4, op);
        assert!(matches!(cpu.step(&mut ram), Outcome::Continue), "{op:08x}");
    }
    let v = &cpu.vectors.v;
    assert_eq!(v[1], 0xff80_0000_7f80_0000_bf7f_8000_3f7f_8000);
    assert_eq!(v[3], 0.5f32.to_bits() as u128);
    assert_eq!(v[6], 0x3fef_f000_0000_0000);
    assert_eq!(v[8], 0xbfe0_0000_0000_0000_3ff0_0000_0000_0000);
    assert_eq!(v[11], (-2f64).to_bits() as u128);
    assert_eq!(cpu.fpsr, 0x12);
}
